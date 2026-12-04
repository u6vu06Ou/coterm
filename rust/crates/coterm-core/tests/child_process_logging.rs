use std::{
    sync::mpsc::RecvTimeoutError,
    time::{Duration, Instant},
};

use coterm_contracts::dto::{ShellProfile, TerminalCreateInput};
use coterm_core::{GlobalLogger, LogEntryFilter, get_recent_log_entries, init_logger};
use coterm_security::redact_egress;
use coterm_terminal::{PtyEvent, PtyManager, strip_terminal_control};
use tempfile::TempDir;
use tracing_subscriber::prelude::*;

const HELPER_MARKER: &str = "COTERM_RUN_PTY_LOGGING_HELPER";
const INHERITED_TOKEN: &str = "sk-test-coterm-trace-23f09b741ac658de";
const GITHUB_TOKEN: &str = "ghp_cotermTrace74e21a05bc936f";
const PROXY_URL_WITH_CREDENTIALS: &str = "http://proxy-user:proxy-password@proxy.example:8080";
const STARTUP_TIMEOUT: Duration = if cfg!(windows) {
    Duration::from_secs(60)
} else {
    Duration::from_secs(10)
};
const EXIT_TIMEOUT: Duration = if cfg!(windows) {
    Duration::from_secs(60)
} else {
    Duration::from_secs(30)
};

#[test]
fn proxy_url_credentials_are_redacted_from_log_text() {
    assert_eq!(
        redact_egress(&format!("connect through {PROXY_URL_WITH_CREDENTIALS}")),
        "connect through http://[REDACTED]@proxy.example:8080"
    );
}

#[test]
fn windows_probe_uses_crlf_and_checks_secrets_without_echoing_values() {
    let script = windows_probe();
    assert!(script.starts_with("@echo off\r\nsetlocal EnableDelayedExpansion\r\n"));
    assert!(script.ends_with("endlocal\r\nexit /b 0\r\n"));
    assert_eq!(script.matches('\r').count(), script.matches("\r\n").count());
    assert_eq!(script.matches('\n').count(), script.matches("\r\n").count());
    assert_eq!(script.matches('!').count(), 4);
    assert!(script.contains("!COTERM_RESULT_SECRET!"));
    assert!(script.contains("!COTERM_RESULT_GITHUB!"));
    for variable in ["COTERM_TEST_SECRET_TOKEN", "GITHUB_TOKEN"] {
        assert!(script.contains(&format!("if defined {variable} ")));
        assert!(!script.contains(&format!("%{variable}%")));
        assert!(!script.contains(&format!("!{variable}!")));
    }
    assert!(!script.contains(INHERITED_TOKEN));
    assert!(!script.contains(GITHUB_TOKEN));
}

#[test]
fn portable_pty_trace_and_real_child_never_expose_inherited_secrets() {
    // Re-exec libtest to supply a real parent environment without unsafe global
    // environment mutation. The helper uses Coterm's production subscriber.
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", "portable_pty_logging_helper", "--nocapture"])
        .env(HELPER_MARKER, "1")
        .env("RUST_LOG", "trace")
        .env("COTERM_TEST_SECRET_TOKEN", INHERITED_TOKEN)
        .env("GITHUB_TOKEN", GITHUB_TOKEN)
        .output()
        .expect("run PTY logging helper");
    let captured = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{captured}");
    assert!(!captured.contains(INHERITED_TOKEN), "{captured}");
    assert!(!captured.contains(GITHUB_TOKEN), "{captured}");
}

#[test]
fn portable_pty_logging_helper() {
    if std::env::var_os(HELPER_MARKER).is_none() {
        return;
    }
    tracing_subscriber::registry()
        .with(GlobalLogger)
        .try_init()
        .expect("install production Coterm tracing subscriber");
    log::set_max_level(log::LevelFilter::Trace);
    let logs = TempDir::new().expect("log directory");
    init_logger(logs.path(), Some(coterm_core::LogLevel::Debug));

    log::trace!(
        target: "portable_pty::cmdbuilder",
        "adding USER env: \"COTERM_TEST_SECRET_TOKEN\" {INHERITED_TOKEN:?}"
    );
    // Match the CommandBuilder-shaped diagnostic Windows portable-pty 0.9
    // emits while constructing ConPTY's inherited registry environment.
    let command_debug =
        format!("CommandBuilder {{ GITHUB_TOKEN: EnvEntry {{ value: {GITHUB_TOKEN:?} }} }}");
    log::trace!(target: "portable_pty::cmdbuilder", "{command_debug}");
    tracing::trace!(
        target: "portable_pty::cmdbuilder",
        environment = ?format!("GITHUB_TOKEN={GITHUB_TOKEN}"),
        "direct tracing record"
    );
    log::trace!(target: "coterm::terminal", "spawn KEY={INHERITED_TOKEN}");
    log::warn!(target: "coterm::terminal", "proxy endpoint {PROXY_URL_WITH_CREDENTIALS}");

    spawn_real_pty_and_assert_environment_is_stripped();

    let mut captured = serde_json::to_string(&get_recent_log_entries(&LogEntryFilter::default()))
        .expect("serialize captured ring");
    captured.push_str(
        &std::fs::read_to_string(logs.path().join("logs/coterm.log")).expect("read captured log"),
    );
    assert!(!captured.contains(INHERITED_TOKEN), "{captured}");
    assert!(!captured.contains(GITHUB_TOKEN), "{captured}");
    assert!(!captured.contains("proxy-user"), "{captured}");
    assert!(!captured.contains("proxy-password"), "{captured}");
    assert!(!captured.contains("adding USER env"), "{captured}");
    assert!(!captured.contains("CommandBuilder"), "{captured}");
    assert!(captured.contains("[REDACTED]"), "{captured}");
}

fn wait_for_startup_output(
    events: &std::sync::mpsc::Receiver<PtyEvent>,
    terminal_id: &str,
) -> String {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "PTY startup timed out");
        match events.recv_timeout(remaining) {
            Ok(PtyEvent::Output {
                terminal_id: id,
                data,
                ..
            }) if id == terminal_id && !data.is_empty() => return data,
            Ok(PtyEvent::Exit {
                terminal_id: id,
                exit_code,
                ..
            }) if id == terminal_id => panic!("PTY exited during startup with {exit_code}"),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => panic!("PTY startup timed out"),
            Err(RecvTimeoutError::Disconnected) => {
                panic!("PTY event channel closed during startup")
            }
        }
    }
}

fn windows_probe() -> &'static str {
    concat!(
        "@echo off\r\n",
        "setlocal EnableDelayedExpansion\r\n",
        "set \"COTERM_RESULT_SECRET=stripped\"\r\n",
        "if defined COTERM_TEST_SECRET_TOKEN set \"COTERM_RESULT_SECRET=present\"\r\n",
        "set \"COTERM_RESULT_GITHUB=stripped\"\r\n",
        "if defined GITHUB_TOKEN set \"COTERM_RESULT_GITHUB=present\"\r\n",
        "echo __COTERM_ENV__:!COTERM_RESULT_SECRET!:!COTERM_RESULT_GITHUB!:%COTERM_TEST_VISIBLE_VALUE%\r\n",
        "endlocal\r\n",
        "exit /b 0\r\n",
    )
}

fn spawn_real_pty_and_assert_environment_is_stripped() {
    let directory = TempDir::new().expect("temporary cwd");
    let mut environment = vec![
        ("COTERM_TEST_DISABLE_SHELL_INTEGRATION", "1"),
        ("COTERM_TEST_VISIBLE_VALUE", "child-visible"),
    ];
    #[cfg(unix)]
    environment.extend([
        ("PATH", "/usr/bin:/bin"),
        ("SHELL", "/bin/sh"),
        ("ComSpec", "/bin/sh"),
    ]);
    #[cfg(windows)]
    environment.extend([("ComSpec", "cmd.exe"), ("SystemRoot", r"C:\Windows")]);
    let manager = PtyManager::with_environment(
        std::env::vars().chain(
            environment
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned())),
        ),
    );
    let events = manager.subscribe();
    let terminal = manager
        .create(TerminalCreateInput {
            project_id: "child-process-logging-test".to_owned(),
            profile: ShellProfile::Cmd,
            cwd: directory.path().to_string_lossy().into_owned(),
            ..TerminalCreateInput::default()
        })
        .expect("spawn real PTY child");
    let mut output = wait_for_startup_output(&events, &terminal.id);
    #[cfg(unix)]
    manager
        .write(
            &terminal.id,
            "printf '__COTERM_ENV__:%s:%s:%s\\n' \"${COTERM_TEST_SECRET_TOKEN:-stripped}\" \"${GITHUB_TOKEN:-stripped}\" \"$COTERM_TEST_VISIBLE_VALUE\"; exit\r",
        )
        .expect("inspect child environment");
    #[cfg(windows)]
    {
        let probe_path = directory.path().join("probe.cmd");
        std::fs::write(&probe_path, windows_probe()).expect("write Windows environment probe");
        manager
            .write(
                &terminal.id,
                &format!("call \"{}\" & exit\r", probe_path.display()),
            )
            .expect("inspect child environment");
    }

    let deadline = Instant::now() + EXIT_TIMEOUT;
    let exit_code = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "PTY timed out: {output:?}");
        let event = match events.recv_timeout(remaining) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => panic!("PTY timed out: {output:?}"),
            Err(RecvTimeoutError::Disconnected) => {
                panic!("PTY event channel closed: {output:?}")
            }
        };
        match event {
            PtyEvent::Output {
                terminal_id: id,
                data,
                ..
            } if id == terminal.id => output.push_str(&data),
            PtyEvent::Exit {
                terminal_id: id,
                exit_code,
                ..
            } if id == terminal.id => break exit_code,
            _ => {}
        }
    };
    assert!(!output.contains(INHERITED_TOKEN), "{output:?}");
    assert!(!output.contains(GITHUB_TOKEN), "{output:?}");
    assert_eq!(exit_code, 0, "{output:?}");
    let visible = strip_terminal_control(&output).text;
    assert!(
        visible.lines().any(|line| {
            line.trim()
                .ends_with("__COTERM_ENV__:stripped:stripped:child-visible")
        }),
        "{visible:?}"
    );
    assert!(!visible.contains("secret-present"), "{visible:?}");
    assert!(!visible.contains("github-present"), "{visible:?}");
}
