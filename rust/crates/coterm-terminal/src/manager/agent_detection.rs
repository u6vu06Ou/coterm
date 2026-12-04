use coterm_contracts::dto::ShellProfile;
use tempfile::TempDir;

use super::*;

fn manager(quiet: Duration) -> (PtyManager, Receiver<PtyEvent>, TempDir) {
    let manager = PtyManager::with_detection_options(
        [
            ("PATH", "/usr/bin:/bin"),
            ("SHELL", "/bin/bash"),
            ("HOME", "/tmp"),
            ("COTERM_TEST_DISABLE_SHELL_INTEGRATION", "1"),
        ],
        PtyOutputOptions {
            flush_interval: Duration::ZERO,
            pending_max_chars: OUTPUT_PENDING_MAX_CHARS,
            agent_quiet_interval: quiet,
        },
        AgentDetectionEngineOptions {
            evaluation_delay: Duration::ZERO,
            ..AgentDetectionEngineOptions::default()
        },
    );
    let receiver = manager.subscribe();
    let directory = TempDir::new().expect("temporary cwd");
    (manager, receiver, directory)
}

fn create(manager: &PtyManager, directory: &TempDir) -> TerminalInfo {
    manager
        .create(TerminalCreateInput {
            project_id: "project-detection".to_owned(),
            profile: ShellProfile::Bash,
            cwd: directory.path().to_string_lossy().into_owned(),
            is_agent: true,
            agent_profile: Some("claude-local-main".to_owned()),
            ..TerminalCreateInput::default()
        })
        .expect("spawn bash PTY")
}

fn ingest(manager: &PtyManager, terminal_id: &str, data: &str) {
    let terminal = manager.terminal(terminal_id).expect("live terminal");
    ingest_output(terminal_id, &terminal, &manager.runtime, data.to_owned());
}

#[test]
fn agent_detection_manager_routes_screen_candidates_and_human_ack_through_writer() {
    let (manager, receiver, directory) = manager(Duration::from_secs(30));
    let id = create(&manager, &directory).id;
    let panel = "────────\r\nDo you want to run this?\r\nYes  No\r\nesc to cancel";
    manager
        .terminal(&id)
        .unwrap()
        .state
        .lock()
        .unwrap()
        .awaiting_reply = true;
    ingest(&manager, &id, panel);
    assert_eq!(manager.get_pty_state(&id), Some(PtyState::ApprovalRequired));
    assert_eq!(
        manager.get_pty_state_source(&id),
        Some(PtyStateSource::Screen)
    );
    assert_eq!(
        manager.get_screen_rule_id(&id).as_deref(),
        Some("claude_approval_panel")
    );
    let explanation = manager.get_agent_state_explanation(&id).unwrap();
    assert_eq!(explanation.canonical_state, PtyState::ApprovalRequired);
    assert_eq!(
        explanation.authoritative_source,
        Some(PtyStateSource::Screen)
    );
    assert_eq!(
        explanation.matched_rule_id.as_deref(),
        Some("claude_approval_panel")
    );
    assert_eq!(explanation.fallback_reason, None);
    assert!(explanation.gate_summary.is_some());
    let metadata = serde_json::to_value(&explanation).unwrap();
    let fields = metadata.as_object().unwrap();
    assert_eq!(fields.len(), 9);
    for forbidden in ["screenText", "raw", "evidence", "regionText", "command"] {
        assert!(!fields.contains_key(forbidden));
    }

    manager.write(&id, "\r").unwrap();
    assert_eq!(manager.get_pty_state(&id), Some(PtyState::Running));
    assert_eq!(manager.get_screen_rule_id(&id), None);
    let explanation = manager.get_agent_state_explanation(&id).unwrap();
    assert_eq!(explanation.matched_rule_id, None);
    assert_eq!(
        explanation.fallback_reason.as_deref(),
        Some("process:running")
    );

    // A still-visible acknowledged prompt cannot refile. A fresh alternate
    // buffer provides a true no-match interval before the next identical panel.
    ingest(&manager, &id, "\u{1b}[?1049h\u{1b}[Hordinary output");
    ingest(&manager, &id, panel);
    manager
        .terminal(&id)
        .unwrap()
        .state
        .lock()
        .unwrap()
        .awaiting_reply = true;
    ingest(&manager, &id, "\u{1b}[2J\u{1b}[Hordinary output");
    ingest(&manager, &id, format!("\u{1b}[2J\u{1b}[H{panel}").as_str());
    let approval_events = receiver
        .try_iter()
        .filter(|event| {
            matches!(
                event,
                PtyEvent::StateChanged(PtyStateChangedPayload {
                    state: PtyState::ApprovalRequired,
                    source: PtyStateSource::Screen,
                    ..
                })
            )
        })
        .count();
    assert_eq!(approval_events, 2);
    assert!(manager.get_agent_state_explanation("missing").is_none());
}

#[test]
fn agent_detection_manager_background_work_vetoes_quiet_until_repaint() {
    let (manager, _receiver, directory) = manager(Duration::from_millis(30));
    let id = create(&manager, &directory).id;
    manager.set_pty_state(&id, PtyState::Running, PtyStateSource::Process);
    ingest(
        &manager,
        &id,
        "✻ Waiting for 8 background agents to finish\r\n> ",
    );
    arm_agent_quiet(&id, &manager.terminal(&id).unwrap(), &manager.runtime);
    thread::sleep(Duration::from_millis(110));
    assert_eq!(manager.get_pty_state(&id), Some(PtyState::Running));
    assert!(manager.agent_detection.has_background_work(&id));

    ingest(&manager, &id, "\u{1b}[?1049h\u{1b}[Hordinary output");
    thread::sleep(Duration::from_millis(90));
    assert_eq!(manager.get_pty_state(&id), Some(PtyState::Done));
    assert_eq!(
        manager.get_pty_state_source(&id),
        Some(PtyStateSource::Heuristic)
    );
}

#[test]
fn agent_detection_manager_running_screen_vetoes_long_remote_quiet_gap() {
    let (manager, _receiver, directory) = manager(Duration::from_millis(30));
    let info = create(&manager, &directory);
    ingest(
        &manager,
        &info.id,
        "\u{1b}]0;✳ Claude Code\u{7}\u{1b}[?1049h\u{1b}[HClaude Code\r\n> ready",
    );
    manager.set_pty_state(&info.id, PtyState::Running, PtyStateSource::Process);
    ingest(
        &manager,
        &info.id,
        "\u{1b}]0;⠋ Working\u{7}Working on the request...\r\n",
    );
    assert!(manager.agent_detection.has_running_work_signal(&info.id));
    arm_agent_quiet(
        &info.id,
        &manager.terminal(&info.id).unwrap(),
        &manager.runtime,
    );
    thread::sleep(Duration::from_millis(150));
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Running));

    ingest(
        &manager,
        &info.id,
        "\u{1b}]0;bash\u{7}\u{1b}[2J\u{1b}[Hordinary output",
    );
    thread::sleep(Duration::from_millis(120));
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Done));
}

#[test]
fn agent_detection_manager_promotes_alt_screen_remote_claude_and_keeps_screen_text() {
    let (manager, _receiver, directory) = manager(Duration::from_secs(30));
    let info = manager
        .create(TerminalCreateInput {
            project_id: "project-detection".to_owned(),
            profile: ShellProfile::Bash,
            cwd: directory.path().to_string_lossy().into_owned(),
            is_agent: false,
            agent_profile: None,
            ..TerminalCreateInput::default()
        })
        .expect("spawn plain ssh-like PTY");
    let detected = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let detected_sink = detected.clone();
    manager.on_detected_agent(move |terminal_id, profile| {
        detected_sink
            .lock()
            .unwrap()
            .push((terminal_id.to_owned(), profile.to_owned()));
    });
    ingest(
        &manager,
        &info.id,
        "\u{1b}]0;✳ Claude Code\u{7}\u{1b}[?1049h\u{1b}[HClaude Code\r\nREMOTE_LINUX_REPLY",
    );
    let info = manager.get(&info.id).expect("promoted terminal");
    assert!(info.is_agent);
    assert_eq!(info.agent_profile.as_deref(), Some("claude-remote"));
    assert_eq!(
        detected.lock().unwrap().as_slice(),
        &[(info.id.clone(), "claude-remote".to_owned())]
    );
    assert!(
        manager
            .get_screen_snapshot(&info.id)
            .is_some_and(|screen| screen.contains("REMOTE_LINUX_REPLY"))
    );
    assert_eq!(
        manager.get_scrollback_mode(&info.id),
        Some("alternate-screen")
    );
}
