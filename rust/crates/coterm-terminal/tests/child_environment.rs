use std::{
    process::Command,
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

use coterm_contracts::dto::{ShellProfile, TerminalCreateInput};
use coterm_terminal::{PtyEvent, PtyManager, strip_terminal_control};
use tempfile::TempDir;

const HELPER_MARKER: &str = "COTERM_RUN_PTY_ENVIRONMENT_HELPER";
const INHERITED_TOKEN: &str = "sk-test-coterm-inherited-7f3a91c52bd840e6";
const GITHUB_TOKEN: &str = "ghp_cotermInherited81f4c26a9d03";
const HTTP_PROXY_VALUE: &str = "http://proxy-user:proxy-password@upper-http.example:8080";
const HTTPS_PROXY_VALUE: &str = "http://upper-https.example:8081";
const NO_PROXY_VALUE: &str = "upper-no-proxy.example,127.0.0.1";
const LOWER_HTTP_PROXY_VALUE: &str = "http://lower-http.example:8082";
const LOWER_HTTPS_PROXY_VALUE: &str = "http://lower-https.example:8083";
const LOWER_NO_PROXY_VALUE: &str = "lower-no-proxy.example,localhost";
const ALL_PROXY_VALUE: &str = "socks5://all-proxy.example:1080";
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
    for variable in [
        "COTERM_TEST_VISIBLE_VALUE",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "ALL_PROXY",
    ] {
        assert!(script.contains(&format!("%{variable}%")));
    }
    assert!(!script.contains(INHERITED_TOKEN));
    assert!(!script.contains(GITHUB_TOKEN));
}

#[test]
fn pty_child_does_not_inherit_credential_shaped_environment() {
    // Re-exec libtest so the parent environment genuinely contains the fake
    // credentials without mutating this test runner's process-global state.
    let output = Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", "pty_child_environment_helper", "--nocapture"])
        .env(HELPER_MARKER, "1")
        .env("COTERM_TEST_SECRET_TOKEN", INHERITED_TOKEN)
        .env("GITHUB_TOKEN", GITHUB_TOKEN)
        .env("HTTP_PROXY", HTTP_PROXY_VALUE)
        .env("HTTPS_PROXY", HTTPS_PROXY_VALUE)
        .env("NO_PROXY", NO_PROXY_VALUE)
        .env("http_proxy", LOWER_HTTP_PROXY_VALUE)
        .env("https_proxy", LOWER_HTTPS_PROXY_VALUE)
        .env("no_proxy", LOWER_NO_PROXY_VALUE)
        .env("ALL_PROXY", ALL_PROXY_VALUE)
        .output()
        .expect("run PTY environment helper");
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{diagnostic}");
    assert!(!diagnostic.contains(INHERITED_TOKEN), "{diagnostic}");
    assert!(!diagnostic.contains(GITHUB_TOKEN), "{diagnostic}");
}

#[test]
fn pty_child_environment_helper() {
    if std::env::var_os(HELPER_MARKER).is_none() {
        return;
    }
    assert_eq!(
        std::env::var("COTERM_TEST_SECRET_TOKEN"),
        Ok(INHERITED_TOKEN.to_owned())
    );
    assert_eq!(std::env::var("GITHUB_TOKEN"), Ok(GITHUB_TOKEN.to_owned()));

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

    // Retain the complete parent environment just as PtyManager::new does;
    // with_environment still applies the real sanitizer at construction.
    let environment = std::env::vars().chain(
        environment
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned())),
    );
    let manager = PtyManager::with_environment(environment);
    let events = manager.subscribe();
    let terminal = manager
        .create(TerminalCreateInput {
            project_id: "child-environment-test".to_owned(),
            profile: ShellProfile::Cmd,
            cwd: directory.path().to_string_lossy().into_owned(),
            ..TerminalCreateInput::default()
        })
        .expect("spawn real PTY child");
    let startup_output = wait_for_startup_output(&events, &terminal.id);

    #[cfg(unix)]
    manager
        .write(
            &terminal.id,
            "printf '__COTERM_SECRET__:%s\\n__COTERM_GITHUB__:%s\\n__COTERM_VISIBLE__:%s\\n__COTERM_HTTP_PROXY__:%s\\n__COTERM_HTTPS_PROXY__:%s\\n__COTERM_NO_PROXY__:%s\\n__COTERM_lower_http_proxy__:%s\\n__COTERM_lower_https_proxy__:%s\\n__COTERM_lower_no_proxy__:%s\\n__COTERM_ALL_PROXY__:%s\\n' \"${COTERM_TEST_SECRET_TOKEN:-stripped}\" \"${GITHUB_TOKEN:-stripped}\" \"$COTERM_TEST_VISIBLE_VALUE\" \"$HTTP_PROXY\" \"$HTTPS_PROXY\" \"$NO_PROXY\" \"$http_proxy\" \"$https_proxy\" \"$no_proxy\" \"$ALL_PROXY\"; exit\r",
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

    let (output, exit_code) = wait_for_exit(&events, &terminal.id, startup_output);
    assert!(!output.contains(INHERITED_TOKEN), "{output:?}");
    assert!(!output.contains(GITHUB_TOKEN), "{output:?}");
    assert_eq!(exit_code, 0, "{output:?}");
    let visible = strip_terminal_control(&output).text;
    for expected in expected_environment_lines() {
        assert_output_line(&visible, &expected);
    }
    assert!(!visible.contains("secret-present"), "{visible:?}");
    assert!(!visible.contains("github-present"), "{visible:?}");
}

fn windows_probe() -> &'static str {
    concat!(
        "@echo off\r\n",
        "setlocal EnableDelayedExpansion\r\n",
        "set \"COTERM_RESULT_SECRET=stripped\"\r\n",
        "if defined COTERM_TEST_SECRET_TOKEN set \"COTERM_RESULT_SECRET=present\"\r\n",
        "set \"COTERM_RESULT_GITHUB=stripped\"\r\n",
        "if defined GITHUB_TOKEN set \"COTERM_RESULT_GITHUB=present\"\r\n",
        "echo __COTERM_SECRET__:!COTERM_RESULT_SECRET!\r\n",
        "echo __COTERM_GITHUB__:!COTERM_RESULT_GITHUB!\r\n",
        "echo __COTERM_VISIBLE__:%COTERM_TEST_VISIBLE_VALUE%\r\n",
        "echo __COTERM_HTTP_PROXY__:%HTTP_PROXY%\r\n",
        "echo __COTERM_HTTPS_PROXY__:%HTTPS_PROXY%\r\n",
        "echo __COTERM_NO_PROXY__:%NO_PROXY%\r\n",
        "echo __COTERM_lower_http_proxy__:%http_proxy%\r\n",
        "echo __COTERM_lower_https_proxy__:%https_proxy%\r\n",
        "echo __COTERM_lower_no_proxy__:%no_proxy%\r\n",
        "echo __COTERM_ALL_PROXY__:%ALL_PROXY%\r\n",
        "endlocal\r\n",
        "exit /b 0\r\n",
    )
}

fn expected_environment_lines() -> [String; 10] {
    // Windows environment keys are case-insensitive: the later lowercase
    // Command::env entries replace the uppercase aliases in the parent, and
    // cmd resolves both spellings to that same value. Unix keeps all seven.
    #[cfg(windows)]
    let (http_proxy, https_proxy, no_proxy) = (
        LOWER_HTTP_PROXY_VALUE,
        LOWER_HTTPS_PROXY_VALUE,
        LOWER_NO_PROXY_VALUE,
    );
    #[cfg(not(windows))]
    let (http_proxy, https_proxy, no_proxy) = (HTTP_PROXY_VALUE, HTTPS_PROXY_VALUE, NO_PROXY_VALUE);
    [
        "__COTERM_SECRET__:stripped".to_owned(),
        "__COTERM_GITHUB__:stripped".to_owned(),
        "__COTERM_VISIBLE__:child-visible".to_owned(),
        format!("__COTERM_HTTP_PROXY__:{http_proxy}"),
        format!("__COTERM_HTTPS_PROXY__:{https_proxy}"),
        format!("__COTERM_NO_PROXY__:{no_proxy}"),
        format!("__COTERM_lower_http_proxy__:{LOWER_HTTP_PROXY_VALUE}"),
        format!("__COTERM_lower_https_proxy__:{LOWER_HTTPS_PROXY_VALUE}"),
        format!("__COTERM_lower_no_proxy__:{LOWER_NO_PROXY_VALUE}"),
        format!("__COTERM_ALL_PROXY__:{ALL_PROXY_VALUE}"),
    ]
}

fn assert_output_line(output: &str, expected: &str) {
    assert!(
        output.lines().any(|line| line.trim().ends_with(expected)),
        "missing child result line {expected:?}; output: {output:?}"
    );
}

fn wait_for_startup_output(events: &Receiver<PtyEvent>, terminal_id: &str) -> String {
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

fn wait_for_exit(
    events: &Receiver<PtyEvent>,
    terminal_id: &str,
    mut output: String,
) -> (String, i32) {
    let deadline = Instant::now() + EXIT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "PTY timed out; output: {output:?}");
        let event = match events.recv_timeout(remaining) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => panic!("PTY timed out; output: {output:?}"),
            Err(RecvTimeoutError::Disconnected) => {
                panic!("PTY event channel closed; output: {output:?}")
            }
        };
        match event {
            PtyEvent::Output {
                terminal_id: id,
                data,
                ..
            } if id == terminal_id => output.push_str(&data),
            PtyEvent::Exit {
                terminal_id: id,
                exit_code,
                ..
            } if id == terminal_id => return (output, exit_code),
            _ => {}
        }
    }
}
