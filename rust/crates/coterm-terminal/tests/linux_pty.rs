#![cfg(target_os = "linux")]

use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use coterm_contracts::dto::{ShellProfile, TerminalCreateInput};
use coterm_terminal::{
    PtyError, PtyEvent, PtyManager, SCROLLBACK_MAX_CHARS, strip_terminal_control,
};
use tempfile::TempDir;

const PROJECT_ID: &str = "project-linux-pty";
const TEST_TIMEOUT: Duration = Duration::from_secs(15);

struct Fixture {
    manager: PtyManager,
    events: Receiver<PtyEvent>,
    directory: TempDir,
}

struct Observation {
    events: Vec<PtyEvent>,
    output: String,
}

fn fixture() -> Fixture {
    let directory = TempDir::new().expect("create PTY working directory");
    let home = directory.path().join("home");
    std::fs::create_dir(&home).expect("create isolated shell home");
    let manager = PtyManager::with_environment([
        ("PATH", "/usr/bin:/bin".to_owned()),
        ("SHELL", "/bin/bash".to_owned()),
        // A temporary HOME keeps the interactive login shell away from
        // developer-specific rc files and secrets.
        ("HOME", home.to_string_lossy().into_owned()),
        ("TERM", "dumb".to_owned()),
    ]);
    let events = manager.subscribe();
    Fixture {
        manager,
        events,
        directory,
    }
}

fn input(fixture: &Fixture) -> TerminalCreateInput {
    TerminalCreateInput {
        project_id: PROJECT_ID.to_owned(),
        profile: ShellProfile::Bash,
        cwd: fixture.directory.path().to_string_lossy().into_owned(),
        ..TerminalCreateInput::default()
    }
}

fn collect_until(
    receiver: &Receiver<PtyEvent>,
    terminal_id: &str,
    timeout: Duration,
    predicate: impl Fn(&[PtyEvent], &str) -> bool,
) -> Observation {
    let deadline = Instant::now() + timeout;
    let mut events = Vec::new();
    let mut output = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "PTY observation timed out");
        match receiver.recv_timeout(remaining) {
            Ok(event) => {
                let matches_terminal = match &event {
                    PtyEvent::Output {
                        terminal_id: id, ..
                    }
                    | PtyEvent::GeometryChanged {
                        terminal_id: id, ..
                    }
                    | PtyEvent::CommandFinished {
                        terminal_id: id, ..
                    }
                    | PtyEvent::Exit {
                        terminal_id: id, ..
                    } => id == terminal_id,
                    PtyEvent::ListChanged { project_id } => project_id == PROJECT_ID,
                    PtyEvent::StateChanged(payload) => payload.terminal_id == terminal_id,
                };
                if !matches_terminal {
                    continue;
                }
                if let PtyEvent::Output { data, .. } = &event {
                    output.push_str(data);
                }
                events.push(event);
                if predicate(&events, &output) {
                    return Observation { events, output };
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                let tail_start = output
                    .char_indices()
                    .nth(output.chars().count().saturating_sub(500))
                    .map_or(0, |(index, _)| index);
                panic!(
                    "PTY observation timed out; received {} events, {} chars; output tail: {:?}",
                    events.len(),
                    output.chars().count(),
                    &output[tail_start..]
                );
            }
            Err(RecvTimeoutError::Disconnected) => panic!("PTY event channel disconnected"),
        }
    }
}

fn wait_for_output(fixture: &Fixture, terminal_id: &str, needle: &str) -> Observation {
    collect_until(&fixture.events, terminal_id, TEST_TIMEOUT, |_, output| {
        output.contains(needle)
    })
}

fn wait_for_mode(manager: &PtyManager, terminal_id: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while manager.get_scrollback_mode(terminal_id) != Some(expected) {
        assert!(
            Instant::now() < deadline,
            "terminal did not enter {expected} mode"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn linux_pty_input_unicode_and_natural_exit_are_lossless() {
    let fixture = fixture();
    let terminal = fixture
        .manager
        .create(input(&fixture))
        .expect("spawn real bash");

    fixture
        .manager
        .write(
            &terminal.id,
            "IFS= read -r coterm_value; printf '__P37_%s\\n' \"INPUT:$coterm_value\"\r",
        )
        .expect("start a real shell read");
    fixture
        .manager
        .write(&terminal.id, "測試-密碼-🙂-café\r")
        .expect("write Unicode to the PTY");
    let observation = wait_for_output(&fixture, &terminal.id, "__P37_INPUT:測試-密碼-🙂-café");
    assert!(!observation.output.contains('\u{fffd}'));
    assert!(
        fixture
            .manager
            .get_scrollback_tail(&terminal.id, 2_000)
            .is_some_and(|tail| tail.contains("__P37_INPUT:測試-密碼-🙂-café"))
    );

    fixture
        .manager
        .write(&terminal.id, "printf '__P37_%s\\n' BYE; exit 23\r")
        .expect("exit bash with an observable status");
    let observation = collect_until(&fixture.events, &terminal.id, TEST_TIMEOUT, |events, _| {
        events
            .iter()
            .any(|event| matches!(event, PtyEvent::Exit { exit_code: 23, .. }))
    });
    assert!(observation.output.contains("__P37_BYE"));
    assert!(fixture.manager.get(&terminal.id).is_none());
}

#[test]
fn linux_pty_resize_reaches_the_kernel_terminal() {
    let fixture = fixture();
    let terminal = fixture
        .manager
        .create(input(&fixture))
        .expect("spawn real bash");

    fixture
        .manager
        .resize(&terminal.id, 117, 37)
        .expect("schedule native resize");
    collect_until(&fixture.events, &terminal.id, TEST_TIMEOUT, |events, _| {
        events.iter().any(|event| {
            matches!(
                event,
                PtyEvent::GeometryChanged {
                    cols: 117,
                    rows: 37,
                    ..
                }
            )
        })
    });
    let current = fixture.manager.get(&terminal.id).expect("running terminal");
    assert_eq!((current.cols, current.rows), (117, 37));

    fixture
        .manager
        .write(
            &terminal.id,
            "stty size; printf '__P37_%s\\n' RESIZE_DONE\r",
        )
        .expect("query terminal geometry through bash");
    let observation = wait_for_output(&fixture, &terminal.id, "__P37_RESIZE_DONE");
    let visible_output = strip_terminal_control(&observation.output);
    assert!(
        visible_output
            .text
            .replace('\r', "\n")
            .lines()
            .any(|line| line.trim() == "37 117"),
        "stty did not observe the resized PTY: {:?}",
        observation.output
    );
}

#[test]
fn linux_pty_heavy_unicode_output_preserves_live_order_and_caps_recovery() {
    let fixture = fixture();
    let terminal = fixture
        .manager
        .create(input(&fixture))
        .expect("spawn real bash");

    fixture.manager.write(
        &terminal.id,
        "for ((i=0; i<12000; i++)); do printf 'P37-%05d-0123456789-abcdefghijklmnopqrstuvwxyz-🙂\\n' \"$i\"; done; printf '__P37_%s\\n' FLOOD_DONE\r",
    ).expect("generate output larger than the recovery budget");
    let observation = wait_for_output(&fixture, &terminal.id, "__P37_FLOOD_DONE");
    assert!(observation.output.contains("P37-00000-"));
    assert!(observation.output.contains("P37-11999-"));
    assert!(!observation.output.contains('\u{fffd}'));

    let revisions = observation
        .events
        .iter()
        .filter_map(|event| match event {
            PtyEvent::Output { revision, .. } => Some(*revision),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(revisions.len() > 1, "large output should stream in bursts");
    assert!(revisions.windows(2).all(|pair| pair[0] < pair[1]));

    let snapshots = fixture.manager.snapshots(PROJECT_ID);
    let snapshot = snapshots
        .iter()
        .find(|snapshot| snapshot.info.id == terminal.id)
        .expect("reconnect snapshot while bash remains alive");
    assert!(snapshot.scrollback.contains("__P37_FLOOD_DONE"));
    assert!(!snapshot.scrollback.contains("P37-00000-"));
    assert!(snapshot.scrollback.contains("P37-11999-"));
    assert!(snapshot.scrollback.chars().count() > 100_000);
    assert!(snapshot.scrollback.chars().count() <= SCROLLBACK_MAX_CHARS);
}

#[test]
fn linux_pty_alternate_screen_changes_recovery_mode_and_replay() {
    let fixture = fixture();
    let terminal = fixture
        .manager
        .create(input(&fixture))
        .expect("spawn real bash");

    fixture
        .manager
        .write(
            &terminal.id,
            "printf '\\033[?1049h\\033[H'; printf '__P37_%s\\n' 'ALT_🙂'\r",
        )
        .expect("enter the alternate screen");
    wait_for_output(&fixture, &terminal.id, "__P37_ALT_🙂");
    wait_for_mode(&fixture.manager, &terminal.id, "alternate-screen");
    let snapshot = fixture
        .manager
        .snapshots(PROJECT_ID)
        .into_iter()
        .find(|snapshot| snapshot.info.id == terminal.id)
        .expect("alternate-screen reconnect snapshot");
    assert!(snapshot.scrollback.contains("\u{1b}[?1049h"));
    assert!(snapshot.scrollback.contains("__P37_ALT_🙂"));

    fixture
        .manager
        .write(
            &terminal.id,
            "printf '\\033[?1049l'; printf '__P37_%s\\n' NORMAL\r",
        )
        .expect("return to the normal screen");
    wait_for_output(&fixture, &terminal.id, "__P37_NORMAL");
    wait_for_mode(&fixture.manager, &terminal.id, "normal");
    assert!(
        fixture
            .manager
            .get_scrollback_tail(&terminal.id, 10_000)
            .is_some_and(|tail| tail.contains("__P37_NORMAL"))
    );
}

#[test]
fn linux_pty_kill_publishes_one_exit_and_unregisters_terminal() {
    let fixture = fixture();
    let terminal = fixture
        .manager
        .create(input(&fixture))
        .expect("spawn real bash");
    fixture
        .manager
        .write(&terminal.id, "printf '__P37_%s\\n' BEFORE_KILL; sleep 30\r")
        .expect("keep bash busy before killing it");
    let before = wait_for_output(&fixture, &terminal.id, "__P37_BEFORE_KILL");
    assert!(before.output.contains("__P37_BEFORE_KILL"));

    fixture.manager.kill(&terminal.id).expect("kill native PTY");
    let observation = collect_until(&fixture.events, &terminal.id, TEST_TIMEOUT, |events, _| {
        events
            .iter()
            .any(|event| matches!(event, PtyEvent::Exit { exit_code: 0, .. }))
    });
    assert!(matches!(
        observation.events.last(),
        Some(PtyEvent::Exit { .. })
    ));
    assert!(matches!(
        fixture.manager.kill(&terminal.id),
        Err(PtyError::TerminalNotFound)
    ));

    let mut extra_exits = 0;
    while let Ok(event) = fixture.events.recv_timeout(Duration::from_millis(150)) {
        if matches!(
            event,
            PtyEvent::Exit { ref terminal_id, .. } if terminal_id == &terminal.id
        ) {
            extra_exits += 1;
        }
    }
    assert_eq!(extra_exits, 0, "kill must publish terminalExit once");
}

#[test]
fn linux_pty_injects_bash_markers_without_replacing_user_startup() {
    let directory = TempDir::new().expect("create shell integration directory");
    let home = directory.path().join("original home");
    let cwd = directory.path().join("working directory");
    std::fs::create_dir(&home).expect("create original home");
    std::fs::create_dir(&cwd).expect("create working directory");
    let profile = format!(
        "[[ \"$HOME\" == '{home}' ]] && export COTERM_U2_HOME_RESTORED=yes\n\
         source \"$HOME/.bashrc\"\n\
         PROMPT_COMMAND='COTERM_U2_PROMPT_PRESERVED=yes'\n\
         trap 'COTERM_U2_DEBUG_PRESERVED=yes' DEBUG\n",
        home = home.to_string_lossy()
    );
    let bashrc = concat!(
        "COTERM_U2_PROFILE_SOURCED=yes\n",
        "coterm_u2_show() { builtin printf '__U2_ALIAS:%s:%s:%s:%s\\n' \"$COTERM_U2_HOME_RESTORED\" \"$COTERM_U2_PROFILE_SOURCED\" \"$COTERM_U2_PROMPT_PRESERVED\" \"$COTERM_U2_DEBUG_PRESERVED\"; }\n",
        "alias coterm_u2_alias='coterm_u2_show'\n",
        "PS1='U2_USER_PROMPT '\n",
    );
    std::fs::write(home.join(".bash_profile"), &profile).expect("write original bash profile");
    std::fs::write(home.join(".bashrc"), bashrc).expect("write original bashrc");

    let manager = PtyManager::with_environment([
        ("PATH", "/usr/bin:/bin".to_owned()),
        ("SHELL", "/bin/bash".to_owned()),
        ("HOME", home.to_string_lossy().into_owned()),
        ("TERM", "dumb".to_owned()),
    ]);
    let events = manager.subscribe();
    let fixture = Fixture {
        manager,
        events,
        directory,
    };
    let terminal = fixture
        .manager
        .create(TerminalCreateInput {
            project_id: PROJECT_ID.to_owned(),
            profile: ShellProfile::Bash,
            cwd: cwd.to_string_lossy().into_owned(),
            ..TerminalCreateInput::default()
        })
        .expect("spawn bash with native integration");
    let initial = wait_for_output(&fixture, &terminal.id, "U2_USER_PROMPT");
    assert!(initial.output.contains("\u{1b}]633;A\u{7}"));
    assert!(initial.output.contains("\u{1b}]633;B\u{7}"));
    assert!(initial.output.contains("\u{1b}]633;P;Cwd="));

    fixture
        .manager
        .write(&terminal.id, "coterm_u2_alias 'a b;c'\r")
        .expect("run an alias defined by the original bashrc");
    let observation = collect_until(
        &fixture.events,
        &terminal.id,
        TEST_TIMEOUT,
        |events, output| {
            output.contains("__U2_ALIAS:yes:yes:yes:yes")
                && events.iter().any(|event| {
                    matches!(event, PtyEvent::CommandFinished { result, .. } if result.command == "coterm_u2_alias 'a b;c'")
                })
        },
    );
    assert!(
        observation
            .output
            .contains("\u{1b}]633;E;coterm_u2_alias\\x20'a\\x20b\\x3bc'\u{7}\u{1b}]633;C\u{7}"),
        "the command must come from bash's own pre-exec hook: {:?}",
        observation.output
    );
    assert!(observation.events.iter().any(|event| {
        matches!(event, PtyEvent::CommandFinished { result, .. }
            if result.command == "coterm_u2_alias 'a b;c'"
                && result.exit_code == Some(0)
                && result.cwd.as_deref() == cwd.to_str())
    }));

    fixture
        .manager
        .write(&terminal.id, "cd /; false\r")
        .expect("run a failing command and change cwd");
    collect_until(&fixture.events, &terminal.id, TEST_TIMEOUT, |events, _| {
        events.iter().any(|event| {
            matches!(event, PtyEvent::CommandFinished { result, .. }
                    if result.command == "cd /; false" && result.exit_code == Some(1))
        })
    });
    wait_for_output(&fixture, &terminal.id, "\u{1b}]633;P;Cwd=/\u{7}");
    assert_eq!(
        fixture.manager.get_live_cwd(&terminal.id).as_deref(),
        Some("/")
    );

    fixture
        .manager
        .write(&terminal.id, "exit 0\r")
        .expect("exit injected bash");
    collect_until(&fixture.events, &terminal.id, TEST_TIMEOUT, |events, _| {
        events.iter().any(|event| {
            matches!(event, PtyEvent::Exit { terminal_id, exit_code: 0, .. } if terminal_id == &terminal.id)
        })
    });
    assert_eq!(
        std::fs::read_to_string(home.join(".bash_profile")).expect("profile remains readable"),
        profile
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".bashrc")).expect("bashrc remains readable"),
        bashrc
    );
    drop(fixture);
}

#[test]
fn linux_pty_unavailable_shell_returns_typed_error_without_a_registry_entry() {
    let manager = PtyManager::with_environment([
        ("PATH", "/definitely/missing"),
        ("SHELL", "/definitely/missing-shell"),
        ("HOME", "/tmp"),
    ]);
    let directory = TempDir::new().expect("create PTY working directory");
    let create = TerminalCreateInput {
        project_id: PROJECT_ID.to_owned(),
        profile: ShellProfile::Zsh,
        cwd: directory.path().to_string_lossy().into_owned(),
        ..TerminalCreateInput::default()
    };

    let error = manager
        .create(create)
        .expect_err("missing zsh must fail synchronously");
    match error {
        PtyError::SpawnFailed(message) => {
            assert!(message.contains("zsh"), "unexpected error: {message}");
            assert!(message.contains("profile \"zsh\""));
        }
        other => panic!("expected spawn failure, got {other}"),
    }
    assert!(manager.list().is_empty());
}
