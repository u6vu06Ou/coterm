use coterm_contracts::dto::ShellProfile;
use tempfile::TempDir;

use super::*;

fn manager(quiet: Duration) -> (PtyManager, Receiver<PtyEvent>, TempDir) {
    let manager = PtyManager::with_environment_and_output_options(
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
    );
    let receiver = manager.subscribe();
    let directory = TempDir::new().expect("temporary cwd");
    (manager, receiver, directory)
}

fn create(manager: &PtyManager, directory: &TempDir, is_agent: bool) -> TerminalInfo {
    let info = manager
        .create(TerminalCreateInput {
            project_id: "project-state".to_owned(),
            profile: ShellProfile::Bash,
            cwd: directory.path().to_string_lossy().into_owned(),
            is_agent,
            ..TerminalCreateInput::default()
        })
        .expect("spawn bash PTY");
    thread::sleep(Duration::from_millis(100));
    info
}

fn drain(receiver: &Receiver<PtyEvent>) -> Vec<PtyEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
}

fn ingest(manager: &PtyManager, terminal_id: &str, data: &str) {
    let terminal = manager.terminal(terminal_id).expect("live terminal");
    ingest_output(terminal_id, &terminal, &manager.runtime, data.to_owned());
}

fn states(events: &[PtyEvent]) -> Vec<PtyStateChangedPayload> {
    events
        .iter()
        .filter_map(|event| match event {
            PtyEvent::StateChanged(payload) => Some(payload.clone()),
            _ => None,
        })
        .collect()
}

fn commands(events: &[PtyEvent]) -> Vec<TerminalCommandResult> {
    events
        .iter()
        .filter_map(|event| match event {
            PtyEvent::CommandFinished { result, .. } => Some(result.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn osc_state_activity_command_lifecycle_is_rich_exactly_once_and_sanitized() {
    let (manager, receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, false);
    drain(&receiver);
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Starting));
    assert_eq!(
        manager.get_pty_state_source(&info.id),
        Some(PtyStateSource::Process)
    );

    ingest(
        &manager,
        &info.id,
        concat!(
            "\u{1b}]633;A\u{7}",
            "\u{1b}]633;P;Cwd=/tmp/latest\\x20cwd\u{7}",
            "\u{1b}]633;E;deploy\\x20--api_key=secret-value\\x3becho\\x20done;nonce\u{7}",
            "\u{1b}]633;C\u{7}",
            "\u{1b}]633;D;0\u{7}",
        ),
    );
    let events = drain(&receiver);
    let results = commands(&events);
    assert_eq!(results.len(), 1, "{events:?}");
    assert_eq!(results[0].cwd.as_deref(), Some("/tmp/latest cwd"));
    assert!(!results[0].command.contains("secret-value"));
    assert_eq!(results[0].exit_code, Some(0));
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Done));
    assert_eq!(
        manager.get_live_cwd(&info.id).as_deref(),
        Some("/tmp/latest cwd")
    );
    assert_eq!(manager.get(&info.id).expect("metadata").cwd, info.cwd);
    assert_eq!(manager.get_last_command(&info.id), Some(results[0].clone()));
    let output_index = events
        .iter()
        .position(|event| matches!(event, PtyEvent::Output { .. }))
        .expect("raw output event");
    assert!(
        events[..output_index]
            .iter()
            .any(|event| { matches!(event, PtyEvent::CommandFinished { .. }) }),
        "command must precede terminalData: {events:?}"
    );

    ingest(
        &manager,
        &info.id,
        "\u{1b}]633;A\u{7}\u{1b}]633;E;false\u{7}\u{1b}]633;C\u{7}\u{1b}]633;D;7\u{7}",
    );
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Error));
    ingest(
        &manager,
        &info.id,
        "\u{1b}]633;A\u{7}\u{1b}]633;E;missing\u{7}\u{1b}]633;C\u{7}\u{1b}]633;D\u{7}",
    );
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Error));

    drain(&receiver);
    // Missing E, missing C, empty E, and D alone never create ledger entries or
    // change state. A clears an orphaned lifecycle without manufacturing one.
    ingest(
        &manager,
        &info.id,
        "\u{1b}]633;A\u{7}\u{1b}]633;C\u{7}\u{1b}]633;D;0\u{7}\u{1b}]633;E;orphan\u{7}\u{1b}]633;D;0\u{7}\u{1b}]633;E;orphan\u{7}\u{1b}]633;A\u{7}\u{1b}]633;E;\\x20\\x20\u{7}\u{1b}]633;C\u{7}\u{1b}]633;D;0\u{7}",
    );
    let events = drain(&receiver);
    assert!(commands(&events).is_empty(), "{events:?}");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Done));
}

#[test]
fn osc_state_activity_canonical_writer_upgrades_sources_and_guards_attention() {
    let (manager, receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, true);
    drain(&receiver);
    assert!(!manager.set_pty_state("missing", PtyState::Done, PtyStateSource::Process));
    assert!(manager.set_pty_state(
        &info.id,
        PtyState::ApprovalRequired,
        PtyStateSource::Heuristic
    ));
    assert!(!manager.set_pty_state(&info.id, PtyState::Running, PtyStateSource::Heuristic));
    assert!(manager.set_pty_state(&info.id, PtyState::ApprovalRequired, PtyStateSource::Osc));
    let upgrade = states(&drain(&receiver))
        .into_iter()
        .last()
        .expect("same-state authority upgrade event");
    assert_eq!(upgrade.state, PtyState::ApprovalRequired);
    assert_eq!(upgrade.previous_state, Some(PtyState::ApprovalRequired));
    assert_eq!(upgrade.source, PtyStateSource::Osc);
    assert!(!manager.set_pty_state(&info.id, PtyState::Done, PtyStateSource::Screen));
    assert!(manager.set_pty_state(&info.id, PtyState::Error, PtyStateSource::Provider));
    assert!(!manager.set_pty_state(&info.id, PtyState::Done, PtyStateSource::Osc));
    assert!(manager.set_pty_state(&info.id, PtyState::Done, PtyStateSource::Process));
}

#[test]
fn osc_state_activity_notifications_and_enter_acknowledgement_follow_owner_rules() {
    let (manager, receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, true);
    drain(&receiver);
    for (kind, expected) in [
        ("approval required", PtyState::ApprovalRequired),
        ("waiting for input", PtyState::WaitingInput),
        ("blocked", PtyState::Blocked),
        ("fatal error", PtyState::Error),
        ("completed", PtyState::Done),
    ] {
        manager.set_pty_state(&info.id, PtyState::Running, PtyStateSource::Osc);
        ingest(&manager, &info.id, &format!("\u{1b}]9;{kind}\u{7}"));
        assert_eq!(manager.get_pty_state(&info.id), Some(expected), "{kind}");
        assert_eq!(
            manager.get_pty_state_source(&info.id),
            Some(PtyStateSource::Osc)
        );
        assert!(
            states(&drain(&receiver)).iter().all(|event| {
                event.terminal_id == info.id && !format!("{event:?}").contains(kind)
            })
        );
    }
    ingest(&manager, &info.id, "\u{1b}]9;ordinary progress\u{7}");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Done));

    manager.set_pty_state(
        &info.id,
        PtyState::ApprovalRequired,
        PtyStateSource::Heuristic,
    );
    manager
        .write(&info.id, "\r")
        .expect("bare Enter acknowledgement");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Running));
    assert_eq!(
        manager.get_pty_state_source(&info.id),
        Some(PtyStateSource::Process)
    );
    assert!(manager.get_last_human_submit_at(&info.id).is_some());

    manager.set_pty_state(&info.id, PtyState::Error, PtyStateSource::Provider);
    manager
        .write(&info.id, "yes\r")
        .expect("hard error stays locked");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Error));
    manager.set_pty_state(&info.id, PtyState::Running, PtyStateSource::Provider);
    manager.set_pty_state(&info.id, PtyState::Error, PtyStateSource::Screen);
    manager
        .write(&info.id, "first\rsecond\r")
        .expect("multiline is not ack");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Error));

    manager.set_pty_state(&info.id, PtyState::WaitingInput, PtyStateSource::Osc);
    let terminal = manager.terminal(&info.id).expect("terminal");
    PtyManager::write_to(&terminal, "yes\r", false, &manager.runtime)
        .expect("automation may acknowledge");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Running));
    assert!(!terminal.state.lock().expect("state").awaiting_reply);
}

#[test]
fn osc_state_activity_automation_agent_message_arms_reply_wait() {
    let (manager, _receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, true);
    manager.set_pty_state(&info.id, PtyState::Done, PtyStateSource::Heuristic);
    let terminal = manager.terminal(&info.id).expect("terminal");
    PtyManager::write_to(
        &terminal,
        "[@claude-1] please reply\r",
        false,
        &manager.runtime,
    )
    .expect("automation agent message");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Running));
    assert!(terminal.state.lock().expect("state").awaiting_reply);
}

#[test]
fn osc_state_activity_visible_output_rearms_quiet_and_hard_errors_survive() {
    // Leave headroom after create(): its real bash startup output also arms the
    // quiet timer, and a 100ms deadline can legitimately fire before set_state.
    let (manager, receiver, directory) = manager(Duration::from_millis(250));
    let info = create(&manager, &directory, true);
    drain(&receiver);
    manager.set_pty_state(&info.id, PtyState::Starting, PtyStateSource::Process);
    drain(&receiver);
    ingest(&manager, &info.id, "\u{1b}]0;Title only\u{7}\u{1b}[2J");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Starting));
    assert_eq!(
        manager.get(&info.id).expect("title metadata").title,
        "Title only"
    );

    ingest(&manager, &info.id, "working");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Running));
    thread::sleep(Duration::from_millis(70));
    ingest(&manager, &info.id, " still working");
    thread::sleep(Duration::from_millis(70));
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Running));
    let deadline = Instant::now() + Duration::from_secs(2);
    while manager.get_pty_state(&info.id) != Some(PtyState::Done) {
        assert!(Instant::now() < deadline, "quiet timer did not resolve");
        thread::sleep(Duration::from_millis(10));
    }

    manager.set_pty_state(&info.id, PtyState::Error, PtyStateSource::Heuristic);
    ingest(&manager, &info.id, "retrying");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Running));
    manager.set_pty_state(&info.id, PtyState::Error, PtyStateSource::Provider);
    ingest(&manager, &info.id, "more output");
    assert_eq!(manager.get_pty_state(&info.id), Some(PtyState::Error));
    manager.kill(&info.id).expect("kill");
    let quiet_events = drain(&receiver);
    thread::sleep(Duration::from_millis(150));
    assert!(drain(&receiver).iter().all(|event| {
        !matches!(event, PtyEvent::StateChanged(payload) if payload.source == PtyStateSource::Heuristic)
    }), "late quiet event after kill: {quiet_events:?}");
}

#[test]
fn osc_state_activity_restored_title_survives_shell_startup_title() {
    let (manager, _receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, false);
    manager.rename(&info.id, "Saved 中文").expect("saved title");
    ingest(
        &manager,
        &info.id,
        "\u{1b}]0;C:\\Program Files\\PowerShell\\7\\pwsh.exe\u{7}",
    );
    assert_eq!(
        manager.get(&info.id).expect("title metadata").title,
        "Saved 中文"
    );
    ingest(&manager, &info.id, "\u{1b}]0;Real work summary\u{7}");
    assert_eq!(
        manager.get(&info.id).expect("title metadata").title,
        "Real work summary"
    );
}

#[test]
fn osc_state_activity_dec_snapshot_replay_and_mode_are_persistent() {
    let (manager, receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, false);
    drain(&receiver);
    ingest(
        &manager,
        &info.id,
        "\u{1b}[?25l\u{1b}[?1049h\u{1b}[?1000h tail",
    );
    assert_eq!(
        manager.get_scrollback_mode(&info.id),
        Some("alternate-screen")
    );
    let snapshot = manager
        .snapshots("project-state")
        .into_iter()
        .find(|snapshot| snapshot.info.id == info.id)
        .expect("snapshot");
    assert!(
        snapshot
            .scrollback
            .starts_with("\u{1b}[?25l\u{1b}[?1000h\u{1b}[?1049h"),
        "{:?}",
        snapshot.scrollback
    );
    assert!(snapshot.scrollback.contains("tail"));
    ingest(&manager, &info.id, "\u{1b}[?1049l");
    assert_eq!(manager.get_scrollback_mode(&info.id), Some("normal"));
    assert_eq!(manager.get_scrollback_mode("missing"), None);
}

#[test]
fn shell_prompt_disarms_leaked_tui_input_modes_without_extra_state_events() {
    let (manager, receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, true);
    drain(&receiver);
    // The TUI enables every supported input protocol, then exits without any
    // corresponding `l` cleanup. The next bytes are the parent shell prompt.
    ingest(
        &manager,
        &info.id,
        "\u{1b}[?1000;1002;1003;1004;1005;1006;1015;2004h",
    );
    manager.set_pty_state(&info.id, PtyState::Running, PtyStateSource::Heuristic);
    drain(&receiver);
    ingest(&manager, &info.id, "\u{1b}]133;A\u{7}PS D:\\repo> ");

    let events = drain(&receiver);
    let changed = states(&events);
    assert_eq!(
        changed.len(),
        1,
        "state counts must stay stable: {events:?}"
    );
    assert_eq!(changed[0].state, PtyState::Done);
    let output = events
        .iter()
        .find_map(|event| match event {
            PtyEvent::Output { data, .. } => Some(data),
            _ => None,
        })
        .expect("prompt output");
    assert!(output.contains("PS D:\\repo> "));
    assert!(output.ends_with(SHELL_INPUT_MODES_RESET), "{output:?}");

    let terminal = manager.terminal(&info.id).expect("live terminal");
    let preamble = terminal.state.lock().expect("state").dec_modes.preamble();
    for mode in [1000, 1002, 1003, 1004, 1005, 1006, 1015, 2004] {
        assert!(!preamble.contains(&format!("{mode}h")), "{preamble:?}");
    }
    let snapshot = manager
        .snapshots("project-state")
        .into_iter()
        .find(|snapshot| snapshot.info.id == info.id)
        .expect("snapshot");
    assert!(snapshot.scrollback.ends_with(SHELL_INPUT_MODES_RESET));
}

#[test]
fn powershell_prompt_fallback_disarms_agent_pane_without_state_count_changes() {
    let (manager, receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, true);
    drain(&receiver);
    ingest(&manager, &info.id, "\u{1b}[?1003h\u{1b}[?1006h");
    manager.set_pty_state(&info.id, PtyState::Running, PtyStateSource::Heuristic);
    drain(&receiver);
    // No OSC integration is required for the Windows incident's pwsh fallback.
    ingest(&manager, &info.id, "PS D:\\repo> ");
    let events = drain(&receiver);
    assert!(states(&events).is_empty(), "{events:?}");
    assert!(events.iter().any(|event| matches!(
        event,
        PtyEvent::Output { data, .. } if data.ends_with(SHELL_INPUT_MODES_RESET)
    )));
    let terminal = manager.terminal(&info.id).expect("live terminal");
    let preamble = terminal.state.lock().expect("state").dec_modes.preamble();
    assert_eq!(preamble, "");
}

#[test]
fn osc_state_activity_real_pty_prompt_marker_releases_shell_ready_queue() {
    let (manager, receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, false);
    drain(&receiver);
    manager
        .write(&info.id, "printf '\\033]133;A\\007'\r")
        .expect("emit prompt marker through native bash");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if manager.get_pty_state(&info.id) == Some(PtyState::Done)
            && manager.get_pty_state_source(&info.id) == Some(PtyStateSource::Osc)
        {
            break;
        }
        assert!(Instant::now() < deadline, "real PTY OSC was not applied");
        thread::sleep(Duration::from_millis(10));
    }
    manager
        .write_when_shell_ready_timeout(
            &info.id,
            "printf '__P33_READY__\\n'\r",
            Duration::from_millis(300),
        )
        .expect("queue ready write");
    let mut output = String::new();
    while !output.contains("__P33_READY__") {
        if let PtyEvent::Output { data, .. } = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("ready output")
        {
            output.push_str(&data);
        }
    }
}

#[test]
fn active_alt_screen_tui_keeps_mouse_modes_across_snapshots_and_ps_text() {
    let (manager, receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, true);
    drain(&receiver);
    // Claude Code enters alt screen and enables mouse, focus, and paste modes.
    ingest(
        &manager,
        &info.id,
        "\u{1b}[?1049h\u{1b}[?1002h\u{1b}[?1006h\u{1b}[?1004h\u{1b}[?2004hClaude frame",
    );
    // Even if the TUI displays a line mentioning a Windows pwsh prompt, it is
    // still in the alternate screen and must not have its mouse modes disarmed.
    ingest(&manager, &info.id, "\r\nPS D:\\repo> ");
    let events = drain(&receiver);
    assert!(
        events.iter().all(|event| !matches!(
            event,
            PtyEvent::Output { data, .. } if data.ends_with(SHELL_INPUT_MODES_RESET)
        )),
        "active alt-screen TUI must not receive shell input reset: {events:?}"
    );
    let snapshot = manager
        .snapshots("project-state")
        .into_iter()
        .find(|snapshot| snapshot.info.id == info.id)
        .expect("snapshot");
    assert!(
        !snapshot.scrollback.ends_with(SHELL_INPUT_MODES_RESET),
        "snapshot for active TUI must not append shell reset"
    );
    let terminal = manager.terminal(&info.id).expect("live terminal");
    let dec = &terminal.state.lock().expect("state").dec_modes;
    assert!(dec.is_enabled(1049));
    assert!(dec.is_enabled(1002));
    assert!(dec.is_enabled(1006));
    assert!(dec.is_enabled(1004));
    assert!(dec.is_enabled(2004));
}

#[test]
fn prompt_followed_by_tui_launch_in_same_burst_preserves_tui_modes() {
    let (manager, receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, true);
    drain(&receiver);
    ingest(
        &manager,
        &info.id,
        "\u{1b}]133;A\u{7}PS D:\\repo> claude\r\n\u{1b}]133;C\u{7}\u{1b}[?1049h\u{1b}[?1002h\u{1b}[?1006h",
    );
    let events = drain(&receiver);
    assert!(events.iter().all(|event| !matches!(
        event,
        PtyEvent::Output { data, .. } if data.ends_with(SHELL_INPUT_MODES_RESET)
    )));
    let terminal = manager.terminal(&info.id).expect("live terminal");
    let dec = &terminal.state.lock().expect("state").dec_modes;
    assert!(dec.is_enabled(1049));
    assert!(dec.is_enabled(1002));
    assert!(dec.is_enabled(1006));
}

#[test]
fn real_pty_tui_child_exit_then_prompt_emits_renderer_only_input_reset() {
    let (manager, receiver, directory) = manager(Duration::from_secs(10));
    let info = create(&manager, &directory, false);
    drain(&receiver);
    manager
        .write(
            &info.id,
            "sh -c 'printf \"\\033[?1049h\\033[?1003h\\033[?1006h\"'\r",
        )
        .expect("run TUI child without DEC cleanup");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let terminal = manager.terminal(&info.id).expect("live terminal");
        let enabled = {
            let state = terminal.state.lock().expect("state");
            state.dec_modes.is_enabled(1049)
                && state.dec_modes.is_enabled(1003)
                && state.dec_modes.is_enabled(1006)
        };
        if enabled {
            break;
        }
        assert!(Instant::now() < deadline, "TUI mouse mode was not observed");
        thread::sleep(Duration::from_millis(10));
    }
    // While the TUI owns the screen, an authoritative snapshot must preserve
    // its mouse reporting modes (never strip them with SHELL_INPUT_MODES_RESET).
    let active_snapshot = manager
        .snapshots("project-state")
        .into_iter()
        .find(|snapshot| snapshot.info.id == info.id)
        .expect("active TUI snapshot");
    assert!(!active_snapshot.scrollback.ends_with(SHELL_INPUT_MODES_RESET));
    assert!(active_snapshot.scrollback.contains("\u{1b}[?1003h"));
    assert!(active_snapshot.scrollback.contains("\u{1b}[?1006h"));
    drain(&receiver);
    // The child has exited; Coterm's OSC shell integration emits A at the next
    // parent-shell prompt. A real pwsh pane uses the exact same parser path.
    manager
        .write(&info.id, "printf '\\033]133;A\\007PS D:\\\\repo> '\r")
        .expect("emit post-exit shell prompt");
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut prompt_reset = false;
    while !prompt_reset {
        let event = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("prompt output after TUI child exit");
        prompt_reset = matches!(
            event,
            PtyEvent::Output { data, .. } if data.ends_with(SHELL_INPUT_MODES_RESET)
        );
        assert!(Instant::now() < deadline);
    }
    let terminal = manager.terminal(&info.id).expect("live terminal");
    assert!(
        !terminal
            .state
            .lock()
            .expect("state")
            .dec_modes
            .is_enabled(1003)
    );
    assert!(
        !terminal
            .state
            .lock()
            .expect("state")
            .dec_modes
            .is_enabled(1006)
    );
}

#[test]
fn osc_state_activity_sanitize_command_redacts_then_caps_utf16() {
    let command = sanitize_command("run --api_key=secret-value now");
    assert!(!command.contains("secret-value"));
    let long = sanitize_command(&"a".repeat(4_100));
    assert_eq!(long.encode_utf16().count(), 4_001);
    assert!(long.ends_with('…'));
    let unicode = sanitize_command(&"🙂".repeat(2_100));
    assert_eq!(unicode.encode_utf16().count(), 4_001);
    assert!(unicode.ends_with('…'));
}
