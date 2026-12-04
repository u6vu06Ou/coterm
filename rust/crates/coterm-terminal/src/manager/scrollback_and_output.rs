use coterm_contracts::dto::ShellProfile;
use tempfile::TempDir;

use super::*;
use crate::scrollback::SCROLLBACK_MAX_CHARS;

const SLOW_END: &str = "__P32_SLOW_END__";

fn manager_with_flush(flush_interval: Duration) -> (PtyManager, Receiver<PtyEvent>, TempDir) {
    let manager = PtyManager::with_environment_and_output_options(
        [
            ("PATH", "/usr/bin:/bin"),
            ("SHELL", "/bin/bash"),
            ("HOME", "/tmp"),
            ("COTERM_TEST_DISABLE_SHELL_INTEGRATION", "1"),
        ],
        PtyOutputOptions {
            flush_interval,
            pending_max_chars: OUTPUT_PENDING_MAX_CHARS,
            agent_quiet_interval: AGENT_QUIET_INTERVAL,
        },
    );
    let receiver = manager.subscribe();
    let directory = TempDir::new().expect("temporary cwd");
    (manager, receiver, directory)
}

fn create(manager: &PtyManager, directory: &TempDir) -> TerminalInfo {
    manager
        .create(TerminalCreateInput {
            project_id: "project-scrollback".to_owned(),
            profile: ShellProfile::Bash,
            cwd: directory.path().to_string_lossy().into_owned(),
            ..TerminalCreateInput::default()
        })
        .expect("spawn bash PTY")
}

fn drain(receiver: &Receiver<PtyEvent>) -> Vec<PtyEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
}

fn output_text(events: &[PtyEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            PtyEvent::Output { data, .. } => Some(data.as_str()),
            _ => None,
        })
        .collect()
}

fn receive_text_until(receiver: &Receiver<PtyEvent>, marker: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut output = String::new();
    while !output.contains(marker) {
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for {marker}");
        match receiver.recv_timeout(deadline.saturating_duration_since(now)) {
            Ok(PtyEvent::Output { data, .. }) => output.push_str(&data),
            Ok(_) => {}
            Err(error) => panic!("PTY event channel failed after {output:?}: {error}"),
        }
    }
    output
}

#[test]
fn scrollback_and_output_utf8_decoder_preserves_every_split() {
    let expected = "ASCII-前言-🙂-🚀-尾";
    for split in 0..=expected.len() {
        let mut carry = Vec::new();
        let mut decoded = decode_utf8_chunk(&mut carry, &expected.as_bytes()[..split], false);
        decoded.push_str(&decode_utf8_chunk(
            &mut carry,
            &expected.as_bytes()[split..],
            false,
        ));
        decoded.push_str(&decode_utf8_chunk(&mut carry, &[], true));
        assert_eq!(decoded, expected, "byte split={split}");
        assert!(carry.is_empty());
    }

    let mut carry = Vec::new();
    let mut decoded = String::new();
    for byte in expected.as_bytes() {
        decoded.push_str(&decode_utf8_chunk(&mut carry, &[*byte], false));
    }
    decoded.push_str(&decode_utf8_chunk(&mut carry, &[], true));
    assert_eq!(decoded, expected);
}

#[test]
fn scrollback_and_output_coalesces_flushes_snapshots_and_honors_size_cap() {
    let (manager, receiver, directory) = manager_with_flush(Duration::from_secs(10));
    let info = create(&manager, &directory);
    let terminal = manager.terminal(&info.id).expect("live terminal");
    thread::sleep(Duration::from_millis(150));
    drain(&receiver);
    let initial = manager.snapshots("project-scrollback");
    let initial_revision = initial[0].revision;
    drain(&receiver);

    for chunk in ["A1", "B2", "C3", "D4", "E5"] {
        ingest_output(&info.id, &terminal, &manager.runtime, chunk.to_owned());
    }
    assert!(
        drain(&receiver).is_empty(),
        "a flush must wait for its timer"
    );

    let snapshots = manager.snapshots("project-scrollback");
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].revision, initial_revision + 1);
    assert!(snapshots[0].scrollback.ends_with("A1B2C3D4E5"));
    let flushed = drain(&receiver);
    assert_eq!(output_text(&flushed), "A1B2C3D4E5");
    assert!(matches!(
        flushed.last(),
        Some(PtyEvent::Output { revision, .. }) if *revision == initial_revision + 1
    ));

    let chunk = "x".repeat(20_480);
    for _ in 0..3 {
        ingest_output(&info.id, &terminal, &manager.runtime, chunk.clone());
    }
    assert!(drain(&receiver).is_empty());
    ingest_output(&info.id, &terminal, &manager.runtime, chunk.clone());
    let capped = drain(&receiver);
    assert_eq!(output_text(&capped), chunk.repeat(4));
    assert!(matches!(
        capped.last(),
        Some(PtyEvent::Output { revision, .. }) if *revision == initial_revision + 2
    ));
}

#[test]
fn scrollback_and_output_shell_ready_preserves_fifo_and_timeout_fallback() {
    let (manager, receiver, directory) = manager_with_flush(Duration::from_millis(16));
    let info = create(&manager, &directory);
    thread::sleep(Duration::from_millis(150));
    drain(&receiver);
    manager
        .write_when_shell_ready_timeout(
            &info.id,
            "printf '__P32_FIRST__\\n'\r",
            Duration::from_secs(5),
        )
        .expect("queue first write");
    manager
        .write_when_shell_ready_timeout(
            &info.id,
            "printf '__P32_SECOND__\\n'\r",
            Duration::from_secs(5),
        )
        .expect("queue second write");
    thread::sleep(Duration::from_millis(350));
    let waiting = output_text(&drain(&receiver));
    assert!(!waiting.contains("__P32_FIRST__"), "{waiting:?}");
    manager
        .mark_shell_ready(&info.id)
        .expect("mark prompt ready");
    let output = receive_text_until(&receiver, "__P32_SECOND__", Duration::from_secs(3));
    assert!(output.find("__P32_FIRST__") < output.find("__P32_SECOND__"));

    let second = create(&manager, &directory);
    manager
        .write_when_shell_ready_timeout(
            &second.id,
            "printf '__P32_TIMEOUT__\\n'\r",
            Duration::from_millis(300),
        )
        .expect("queue timeout write");
    let output = receive_text_until(&receiver, "__P32_TIMEOUT__", Duration::from_secs(3));
    assert!(output.contains("__P32_TIMEOUT__"));
}

#[test]
fn scrollback_and_output_exit_flushes_pending_before_exit() {
    let (manager, receiver, directory) = manager_with_flush(Duration::from_secs(10));
    let info = create(&manager, &directory);
    let terminal = manager.terminal(&info.id).expect("live terminal");
    thread::sleep(Duration::from_millis(150));
    drain(&receiver);
    ingest_output(
        &info.id,
        &terminal,
        &manager.runtime,
        "final-partial-🙂".to_owned(),
    );
    assert!(drain(&receiver).is_empty());
    manager.kill(&info.id).expect("kill shell");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    loop {
        let event = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("exit after trailing output");
        let done = matches!(event, PtyEvent::Exit { .. });
        events.push(event);
        if done {
            break;
        }
        assert!(Instant::now() < deadline);
    }
    let final_output = events
        .iter()
        .position(|event| {
            matches!(event, PtyEvent::Output { data, .. } if data.contains("final-partial-🙂"))
        })
        .expect("final output event");
    assert!(final_output < events.len() - 1, "events={events:?}");
    assert!(matches!(
        events.last(),
        Some(PtyEvent::Exit { exit_code: 0, .. })
    ));
}

#[test]
fn scrollback_and_output_dispose_flushes_pending_before_stopping_the_flusher() {
    let (manager, receiver, directory) = manager_with_flush(Duration::from_secs(10));
    let info = create(&manager, &directory);
    let terminal = manager.terminal(&info.id).expect("live terminal");
    thread::sleep(Duration::from_millis(150));
    manager.snapshots("project-scrollback");
    drain(&receiver);

    ingest_output(
        &info.id,
        &terminal,
        &manager.runtime,
        "dispose-pending-中文".to_owned(),
    );
    assert!(drain(&receiver).is_empty());
    manager.dispose();

    let remaining = drain(&receiver);
    assert!(remaining.iter().any(|event| {
        matches!(event, PtyEvent::Output { data, .. } if data.contains("dispose-pending-中文"))
    }));
    assert!(
        !remaining
            .iter()
            .any(|event| matches!(event, PtyEvent::Exit { .. }))
    );
    assert!(!terminal.output_flusher_running.load(Ordering::SeqCst));
}

#[test]
fn scrollback_and_output_slow_consumer_is_lossless_and_snapshot_is_unicode_bounded() {
    let (manager, fast, directory) = manager_with_flush(Duration::from_millis(16));
    let slow = manager.subscribe();
    let info = create(&manager, &directory);
    thread::sleep(Duration::from_millis(100));
    manager
        .write(
            &info.id,
            "s='🙂'; for i in {1..18}; do s=\"$s$s\"; done; printf '%s' \"$s\"; printf '__P32_SLOW_%s__' END\r",
        )
        .expect("write large Unicode output");

    // Do not read `slow` until the independent fast receiver has crossed the
    // final marker. An unpolled receiver must not stall native ingest.
    let fast_output = receive_text_until(&fast, SLOW_END, Duration::from_secs(30));
    let slow_output = receive_text_until(&slow, SLOW_END, Duration::from_secs(30));
    assert_eq!(slow_output, fast_output);
    assert!(!slow_output.contains(char::REPLACEMENT_CHARACTER));

    let snapshots = manager.snapshots("project-scrollback");
    assert_eq!(snapshots.len(), 1);
    let raw = manager
        .terminal(&info.id)
        .expect("live terminal")
        .output
        .lock()
        .scrollback
        .snapshot();
    assert_eq!(raw.chars().count(), SCROLLBACK_MAX_CHARS);
    assert_eq!(
        snapshots[0].scrollback.chars().count(),
        SCROLLBACK_MAX_CHARS + "\u{1b}[?2004h".chars().count()
    );
    assert!(snapshots[0].scrollback.contains(SLOW_END));
    assert!(
        !snapshots[0]
            .scrollback
            .contains(char::REPLACEMENT_CHARACTER)
    );
    let tail = manager
        .get_scrollback_tail(&info.id, 100)
        .expect("bounded live tail");
    assert!(tail.chars().count() <= 100);
    assert!(tail.contains(SLOW_END));
}
