use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
};

use coterm_contracts::dto::PtyState;
use coterm_core::{
    AgentMailbox, MAIL_MESSAGE_MAX_CHARS, MAIL_TTL_MS, MailboxBindings, MailboxTerminalContext,
    profile_prefix, sanitize_mail_text,
};

#[derive(Default)]
struct TestBindings {
    states: Mutex<HashMap<String, PtyState>>,
    rules: Mutex<HashMap<String, String>>,
    writes: Mutex<Vec<(String, String)>>,
    screens: Mutex<HashMap<String, String>>,
    assignments: Mutex<Vec<(String, String, String)>>,
}

impl MailboxBindings for TestBindings {
    fn get_state(&self, terminal_id: &str) -> Option<PtyState> {
        self.states.lock().unwrap().get(terminal_id).copied()
    }

    fn get_context(&self, terminal_id: &str) -> Option<MailboxTerminalContext> {
        Some(MailboxTerminalContext {
            agent_profile: Some(format!("profile-{terminal_id}")),
            cwd: format!("/workspace/{terminal_id}"),
            project_id: "project-1".to_owned(),
        })
    }

    fn get_screen_rule_id(&self, terminal_id: &str) -> Option<String> {
        self.rules.lock().unwrap().get(terminal_id).cloned()
    }

    fn screen_text(&self, terminal_id: &str) -> Option<String> {
        self.screens
            .lock()
            .unwrap()
            .get(terminal_id)
            .cloned()
            .or_else(|| Some(format!("visible screen for {terminal_id}")))
    }

    fn assign_agent(
        &self,
        terminal_id: &str,
        agent_profile: &str,
        handle: &str,
    ) -> Result<(), String> {
        self.assignments.lock().unwrap().push((
            terminal_id.to_owned(),
            agent_profile.to_owned(),
            handle.to_owned(),
        ));
        Ok(())
    }

    fn remote_machine_name(&self, terminal_id: &str) -> Option<String> {
        terminal_id
            .starts_with("remote:")
            .then(|| "工作機 A".to_owned())
    }

    fn deliver(&self, terminal_id: &str, data: &str) -> bool {
        self.writes
            .lock()
            .unwrap()
            .push((terminal_id.to_owned(), data.to_owned()));
        true
    }
}

fn mailbox(bindings: Arc<TestBindings>, now: Arc<AtomicI64>) -> AgentMailbox {
    let clock = Arc::clone(&now);
    let mailbox = AgentMailbox::with_clock(Arc::new(move || clock.load(Ordering::SeqCst)), None);
    mailbox.bind(bindings);
    mailbox.set_base_url("http://127.0.0.1:18123///");
    mailbox
}

fn spawn(
    mailbox: &AgentMailbox,
    id: &str,
    agent_profile: Option<&str>,
) -> (String, Option<String>) {
    let identity = mailbox.on_spawn(id, agent_profile);
    (
        identity.env.get("COTERM_MAIL_TOKEN").unwrap().clone(),
        identity.handle,
    )
}

#[test]
fn agent_mail_identity_delivery_and_who_match_pane_contract() {
    let bindings = Arc::new(TestBindings::default());
    for id in ["a", "b"] {
        bindings
            .states
            .lock()
            .unwrap()
            .insert(id.to_owned(), PtyState::Running);
    }
    let mailbox = mailbox(Arc::clone(&bindings), Arc::new(AtomicI64::new(1_000)));
    assert_eq!(
        mailbox.send("missing", "any", "").code.as_deref(),
        Some("unknown_target")
    );
    let (a_token, a_handle) = spawn(&mailbox, "a", Some("Claude-local-main"));
    let (_b_token, b_handle) = spawn(&mailbox, "b", Some("codex:main"));
    assert_eq!(a_handle.as_deref(), Some("claude-1"));
    assert_eq!(b_handle.as_deref(), Some("codex-1"));
    assert_eq!(profile_prefix(None), "pane");
    assert_eq!(profile_prefix(Some("---")), "pane");
    assert!(mailbox.authenticate("").is_none());
    assert!(mailbox.authenticate("not-a-pane-token").is_none());
    assert_eq!(mailbox.authenticate(&a_token).as_deref(), Some("a"));
    let identity = mailbox.on_spawn("plain", None);
    assert_eq!(identity.handle, None);
    assert_eq!(identity.env.get("COTERM_TERMINAL_ID").unwrap(), "plain");
    assert_eq!(
        identity.env.get("COTERM_MAIL_URL").unwrap(),
        "http://127.0.0.1:18123/api/v1/mail"
    );

    let raw = " hello\u{1b}]0;secret\u{7}\tthere\u{1b}[2J \n world ";
    let sent = mailbox.send("a", " @CODEX-1 ", raw);
    assert!(sent.ok);
    assert_eq!(sent.status.as_deref(), Some("delivered"));
    assert_eq!(sent.to.as_deref(), Some("codex-1"));
    assert_eq!(
        bindings.writes.lock().unwrap().as_slice(),
        &[("b".to_owned(), "[@claude-1] hello there world\r".to_owned())]
    );
    assert_eq!(
        mailbox.send("a", "claude-1", "same").code.as_deref(),
        Some("self_send")
    );
    assert_eq!(
        mailbox.send("a", "nobody", "x").code.as_deref(),
        Some("unknown_target")
    );
    assert_eq!(
        mailbox.send("a", "codex-1", "\u{1b}[2J\n").code.as_deref(),
        Some("empty_message")
    );

    let plain_token = spawn(&mailbox, "plain", None).0;
    assert_eq!(mailbox.authenticate(&plain_token).as_deref(), Some("plain"));
    let lazy = mailbox.send("plain", "codex-1", "from shell");
    assert_eq!(lazy.to.as_deref(), Some("codex-1"));
    let who = mailbox.who("plain");
    assert_eq!(who.self_handle.as_deref(), Some("pane-1"));
    assert_eq!(who.rows.len(), 3);
    assert_eq!(who.rows[0].handle, "claude-1");
    assert_eq!(who.rows[0].cwd, "a");
    assert_eq!(who.rows[0].state, Some(PtyState::Running));

    mailbox.release("b");
    assert!(mailbox.send("a", "codex-1", "closed").code.as_deref() == Some("unknown_target"));
    assert_eq!(mailbox.on_marked_agent("a", "ignored"), a_handle);
    assert_eq!(mailbox.on_marked_agent("missing", "claude"), None);
}

#[test]
fn agent_mail_manual_handle_assignment_and_screen_read_cover_plain_panes() {
    let bindings = Arc::new(TestBindings::default());
    let mailbox = mailbox(Arc::clone(&bindings), Arc::new(AtomicI64::new(1_000)));
    let _ = spawn(&mailbox, "local", Some("claude-local-main"));
    let (_, remote_handle) = spawn(&mailbox, "ssh-terminal", None);
    assert_eq!(remote_handle, None);
    let named = mailbox
        .assign_handle("local", "ssh-terminal", "@Linux-VM")
        .expect("assign remote pane handle");
    assert_eq!(named.terminal_id, "ssh-terminal");
    assert_eq!(named.handle, "linux-vm");
    assert_eq!(
        bindings.assignments.lock().unwrap().as_slice(),
        &[(
            "ssh-terminal".to_owned(),
            "profile-ssh-terminal".to_owned(),
            "linux-vm".to_owned(),
        )]
    );
    assert!(
        mailbox
            .who("local")
            .rows
            .iter()
            .any(|row| row.handle == "linux-vm")
    );
    assert_eq!(
        mailbox
            .read_screen("@LINUX-VM")
            .expect("read remote screen")
            .screen_text,
        "visible screen for ssh-terminal"
    );
    assert_eq!(
        mailbox
            .assign_handle("local", "self", "linux-vm")
            .map_err(|error| error.code()),
        Err("handle_in_use")
    );
    assert_eq!(
        mailbox
            .assign_handle("local", "ssh-terminal", "not valid!")
            .map_err(|error| error.code()),
        Err("invalid_handle")
    );
}

#[test]
fn agent_mail_queue_coalesces_sanitizes_and_reports_drops() {
    let bindings = Arc::new(TestBindings::default());
    bindings
        .states
        .lock()
        .unwrap()
        .insert("target".to_owned(), PtyState::ApprovalRequired);
    let now = Arc::new(AtomicI64::new(10_000));
    let mailbox = mailbox(Arc::clone(&bindings), Arc::clone(&now));
    let _ = spawn(&mailbox, "target", Some("claude"));
    let _ = spawn(&mailbox, "one", Some("codex"));
    let _ = spawn(&mailbox, "two", Some("gemini"));
    let long = "界".repeat(MAIL_MESSAGE_MAX_CHARS + 10);
    let sanitized = sanitize_mail_text(&long);
    assert_eq!(sanitized.chars().count(), MAIL_MESSAGE_MAX_CHARS);
    assert_eq!(
        mailbox.send("one", "claude-1", &long).status.as_deref(),
        Some("queued")
    );
    assert_eq!(
        mailbox.send("one", "claude-1", "second").status.as_deref(),
        Some("queued")
    );
    assert_eq!(
        mailbox.send("two", "claude-1", "other").status.as_deref(),
        Some("queued")
    );

    bindings
        .states
        .lock()
        .unwrap()
        .insert("target".to_owned(), PtyState::WaitingInput);
    bindings
        .rules
        .lock()
        .unwrap()
        .insert("target".to_owned(), "claude_waiting_input".to_owned());
    mailbox.refresh("target");
    assert!(bindings.writes.lock().unwrap().is_empty());
    bindings.rules.lock().unwrap().clear();
    mailbox.refresh("target");
    assert_eq!(
        bindings.writes.lock().unwrap().as_slice(),
        &[
            (
                "target".to_owned(),
                format!("[@codex-1] {} | second\r", sanitized)
            ),
            ("target".to_owned(), "[@gemini-1] other\r".to_owned()),
        ]
    );

    bindings
        .states
        .lock()
        .unwrap()
        .insert("target".to_owned(), PtyState::Starting);
    mailbox.send("one", "claude-1", "expires");
    now.fetch_add(MAIL_TTL_MS, Ordering::SeqCst);
    mailbox.sweep_expired();
    assert_eq!(
        mailbox.take_notices("one"),
        vec!["1 message to claude-1 dropped (ttl)."]
    );
    assert!(mailbox.take_notices("one").is_empty());

    mailbox.send("one", "claude-1", "dropped on exit");
    mailbox.release("target");
    assert_eq!(
        mailbox.take_notices("one"),
        vec!["1 message to claude-1 dropped (target exited)."]
    );
}

#[test]
fn agent_mail_windows_pause_pairs_without_recycling_handles() {
    let bindings = Arc::new(TestBindings::default());
    let now = Arc::new(AtomicI64::new(100_000));
    let clock = Arc::clone(&now);
    let paused = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let paused_sink = Arc::clone(&paused);
    let mailbox = AgentMailbox::with_clock(
        Arc::new(move || clock.load(Ordering::SeqCst)),
        Some(Arc::new(move |a, b| {
            paused_sink
                .lock()
                .unwrap()
                .push((a.to_owned(), b.to_owned()))
        })),
    );
    mailbox.bind(bindings.clone() as Arc<dyn coterm_core::MailboxBindings>);
    let _ = spawn(&mailbox, "a", Some("claude"));
    let _ = spawn(&mailbox, "b", Some("codex"));
    for id in ["a", "b"] {
        bindings
            .states
            .lock()
            .unwrap()
            .insert(id.to_owned(), PtyState::Done);
    }

    for index in 0..10 {
        assert!(mailbox.send("a", "codex-1", &format!("m{index}")).ok);
    }
    assert_eq!(
        mailbox.send("a", "codex-1", "limited").code.as_deref(),
        Some("rate_limited")
    );
    now.fetch_add(60_001, Ordering::SeqCst);
    for index in 0..10 {
        assert!(mailbox.send("a", "codex-1", &format!("n{index}")).ok);
    }
    now.fetch_add(60_001, Ordering::SeqCst);
    assert!(mailbox.send("a", "codex-1", "pause-trigger").ok);
    assert_eq!(paused.lock().unwrap().len(), 1);
    assert_eq!(
        mailbox.send("a", "codex-1", "pause").code.as_deref(),
        Some("pair_paused")
    );
    assert_eq!(paused.lock().unwrap().len(), 1);
    now.fetch_add(10 * 60_000 + 1, Ordering::SeqCst);
    assert!(mailbox.send("a", "codex-1", "unpaused").ok);

    let _ = spawn(&mailbox, "replacement", Some("claude"));
    mailbox.release("a");
    let (_, handle) = spawn(&mailbox, "another", Some("claude"));
    assert_eq!(handle.as_deref(), Some("claude-3"));
}

#[test]
fn agent_mail_additional_bindings_read_and_deliver_to_remote_panes() {
    let local = Arc::new(TestBindings::default());
    local
        .states
        .lock()
        .unwrap()
        .insert("local".to_owned(), PtyState::Done);
    let remote = Arc::new(TestBindings::default());
    remote
        .states
        .lock()
        .unwrap()
        .insert("remote:company:pane".to_owned(), PtyState::Done);
    let mailbox = AgentMailbox::new();
    mailbox.bind(Arc::clone(&local) as Arc<dyn MailboxBindings>);
    mailbox.add_bindings(Arc::clone(&remote) as Arc<dyn MailboxBindings>);
    let _ = spawn(&mailbox, "local", Some("claude"));
    let (_, remote_handle) = spawn(&mailbox, "remote:company:pane", Some("claude"));
    assert_eq!(remote_handle.as_deref(), Some("claude-2"));
    assert_eq!(
        mailbox
            .send("local", "@claude-2", "reply please")
            .status
            .as_deref(),
        Some("delivered")
    );
    assert_eq!(
        remote.writes.lock().unwrap().as_slice(),
        &[(
            "remote:company:pane".to_owned(),
            "[@claude-1] reply please\r".to_owned()
        )]
    );
    assert_eq!(
        mailbox
            .read_screen("claude-2")
            .expect("remote screen")
            .screen_text,
        "visible screen for remote:company:pane"
    );
    assert!(
        mailbox
            .who("local")
            .rows
            .iter()
            .any(|row| row.handle == "claude-2")
    );
    assert_eq!(
        mailbox
            .send("remote:company:pane", "claude-1", "home reply")
            .status
            .as_deref(),
        Some("delivered")
    );
    assert_eq!(
        local.writes.lock().unwrap().as_slice(),
        &[(
            "local".to_owned(),
            "[@claude-2 remote: 工作機 A] home reply\r".to_owned()
        )]
    );
}

#[test]
fn agent_mail_sanitizer_preserves_javascript_malformed_sequence_behavior() {
    assert_eq!(sanitize_mail_text("a\u{1b}界\u{1b}7b"), "a界7b");
    assert_eq!(sanitize_mail_text("x\u{1b}]unterminated"), "xunterminated");
    assert_eq!(sanitize_mail_text("x\u{1b}[not-a-csi"), "xot-a-csi");
    assert_eq!(sanitize_mail_text("x\u{90}private"), "x");
    assert_eq!(sanitize_mail_text("x\u{9d}private\u{9c}y"), "xy");
    assert_eq!(sanitize_mail_text("a\u{7f}\u{85}b"), "a b");
}
