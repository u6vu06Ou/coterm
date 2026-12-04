#![cfg(all(feature = "client", unix))]

use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child as StdChild, Command as StdCommand, Stdio},
    time::{Duration, Instant},
};

use coterm_remote::{
    AddMachineInput, RemoteEvent, RemoteHub, RemoteMachineStatus, RemoteTerminalState,
};
use tokio::{process::Command, sync::broadcast, time::timeout};

const WAIT: Duration = Duration::from_secs(30);
const HEADLESS: &str = env!("CARGO_BIN_EXE_coterm-headless");

struct Cleanup {
    _directory: tempfile::TempDir,
    daemon_dir: PathBuf,
    daemon: Option<StdChild>,
    hub: Option<RemoteHub>,
    machine_id: Option<String>,
    ssh_pids: Vec<u32>,
}

impl Cleanup {
    fn track_current_tunnel(&mut self) -> u32 {
        let process_id = self
            .hub
            .as_ref()
            .and_then(|hub| {
                hub.tunnel_child_id_for_test(
                    self.machine_id
                        .as_deref()
                        .expect("paired machine id is registered for cleanup"),
                )
            })
            .expect("ssh tunnel child id is available");
        self.track_tunnel(process_id);
        process_id
    }

    fn track_tunnel(&mut self, process_id: u32) {
        if !self.ssh_pids.contains(&process_id) {
            self.ssh_pids.push(process_id);
        }
    }

    fn kill_tunnels(&mut self) {
        if let (Some(hub), Some(machine_id)) = (&self.hub, &self.machine_id)
            && let Some(process_id) = hub.tunnel_child_id_for_test(machine_id)
        {
            self.track_tunnel(process_id);
        }
        for process_id in self.ssh_pids.drain(..) {
            let _ = kill_process(process_id);
        }
    }

    fn stop_daemon(&mut self) {
        let Some(mut daemon) = self.daemon.take() else {
            return;
        };
        let _ = StdCommand::new(HEADLESS)
            .arg("stop")
            .arg("--data-dir")
            .arg(&self.daemon_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match daemon.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) | Err(_) => {
                    let _ = daemon.kill();
                    let _ = daemon.wait();
                    break;
                }
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.kill_tunnels();
        self.stop_daemon();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_ssh_tunnel_terminal_reconnect_and_revoke() {
    let precheck = timeout(
        WAIT,
        Command::new("ssh")
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "localhost",
                "true",
            ])
            .stdin(Stdio::null())
            .output(),
    )
    .await;
    match precheck {
        Ok(Ok(output)) if output.status.success() => {}
        Ok(Ok(output)) => {
            println!(
                "SKIP: ssh localhost unavailable (status {}, {})",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return;
        }
        Ok(Err(error)) => {
            println!("SKIP: ssh localhost unavailable ({error})");
            return;
        }
        Err(_) => {
            println!("SKIP: ssh localhost unavailable (pre-check timed out)");
            return;
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let daemon_dir = directory.path().join("daemon");
    let desktop_dir = directory.path().join("desktop");
    let (port_listener, daemon_port) = reserve_daemon_port();
    drop(port_listener);
    let daemon = StdCommand::new(HEADLESS)
        .arg("serve")
        .arg("--port")
        .arg(daemon_port.to_string())
        .arg("--data-dir")
        .arg(&daemon_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut cleanup = Cleanup {
        _directory: directory,
        daemon_dir: daemon_dir.clone(),
        daemon: Some(daemon),
        hub: None,
        machine_id: None,
        ssh_pids: Vec::new(),
    };
    wait_for_direct_health(&mut cleanup, daemon_port).await;

    let pair_stdout = daemon_cli(&daemon_dir, &["pair"]).await;
    let code = pair_stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("Pairing code:"))
        .map(str::trim)
        .filter(|code| code.len() == 8)
        .unwrap_or_else(|| panic!("could not parse pairing CLI output: {pair_stdout:?}"))
        .to_owned();

    let hub = RemoteHub::with_ssh_executable(&desktop_dir, "ssh").unwrap();
    let mut events = hub.subscribe();
    let machine = hub
        .add_machine(AddMachineInput {
            name: "Real SSH localhost".to_owned(),
            ssh_alias: "localhost".to_owned(),
            remote_port: Some(daemon_port),
            code,
        })
        .await
        .unwrap();
    assert_eq!(machine.status, RemoteMachineStatus::Connected);
    cleanup.hub = Some(hub.clone());
    cleanup.machine_id = Some(machine.id.clone());
    let local_port = hub.connect_machine(&machine.id).await.unwrap();
    assert_ne!(
        local_port, daemon_port,
        "client requests must use the ssh -L local forwarding port"
    );
    assert!(
        desktop_dir
            .join(format!("remote-secrets/{}.token", machine.id))
            .is_file(),
        "Unix desktop test must use the isolated file-based secret store"
    );
    let first_ssh = cleanup.track_current_tunnel();

    let terminal = hub.open_terminal(&machine.id, 100, 30).await.unwrap();
    assert_eq!((terminal.cols, terminal.rows), (100, 30));
    hub.attach_terminal(&machine.id, &terminal.id)
        .await
        .unwrap();
    wait_for_output(&mut events, &machine.id, &terminal.id, true, None).await;
    wait_for_terminal_state(
        &mut events,
        &machine.id,
        &terminal.id,
        RemoteTerminalState::Attached,
    )
    .await;

    hub.write(&machine.id, &terminal.id, "echo hel\"\"lo\n".to_owned())
        .await
        .unwrap();
    wait_for_output(&mut events, &machine.id, &terminal.id, false, Some("hello")).await;

    hub.write(&machine.id, &terminal.id, "echo 中文測試\n".to_owned())
        .await
        .unwrap();
    wait_for_output(
        &mut events,
        &machine.id,
        &terminal.id,
        false,
        Some("中文測試"),
    )
    .await;

    hub.resize(&machine.id, &terminal.id, 120, 40)
        .await
        .unwrap();
    wait_for_terminal_size(&hub, &machine.id, &terminal.id, 120, 40).await;
    hub.write(&machine.id, &terminal.id, "stty size\n".to_owned())
        .await
        .unwrap();
    wait_for_output(
        &mut events,
        &machine.id,
        &terminal.id,
        false,
        Some("40 120"),
    )
    .await;

    kill_process(first_ssh).unwrap();
    wait_for_terminal_state(
        &mut events,
        &machine.id,
        &terminal.id,
        RemoteTerminalState::Detached,
    )
    .await;
    let recovery =
        wait_for_output(&mut events, &machine.id, &terminal.id, true, Some("hello")).await;
    assert!(
        has_vt_line(&recovery, "hello"),
        "recovery snapshot did not preserve the original PTY output"
    );
    wait_for_terminal_state(
        &mut events,
        &machine.id,
        &terminal.id,
        RemoteTerminalState::Attached,
    )
    .await;
    let second_ssh = cleanup.track_current_tunnel();
    assert_ne!(
        second_ssh, first_ssh,
        "ssh was not restarted after the drop"
    );
    assert_eq!(hub.connect_machine(&machine.id).await.unwrap(), local_port);

    hub.write(&machine.id, &terminal.id, "echo af\"\"ter\n".to_owned())
        .await
        .unwrap();
    wait_for_output(&mut events, &machine.id, &terminal.id, false, Some("after")).await;

    let devices_stdout = daemon_cli(&daemon_dir, &["devices", "list"]).await;
    let devices = devices_stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    assert_eq!(
        devices.len(),
        1,
        "unexpected devices output: {devices_stdout}"
    );
    let device_id = devices[0].split('\t').next().unwrap().to_owned();
    daemon_cli(&daemon_dir, &["devices", "revoke", &device_id]).await;
    wait_for_revoked_machine(&mut events, &machine.id).await;
    let machine = hub
        .list_machines()
        .await
        .into_iter()
        .find(|entry| entry.id == machine.id)
        .unwrap();
    assert_eq!(machine.status, RemoteMachineStatus::Offline);
    assert_eq!(
        machine.last_error.as_deref(),
        Some("pairing revoked — re-add the machine")
    );
    let rejected = hub.list_terminals(&machine.id).await.unwrap_err();
    assert!(rejected.is_pairing_revoked());
    assert_eq!(rejected.status(), Some(401));

    hub.shutdown().await;
    cleanup.stop_daemon();
    println!(
        "SSH E2E RAN: real ssh localhost, daemon port {daemon_port}, tunnel port {local_port}"
    );
}

fn reserve_daemon_port() -> (TcpListener, u16) {
    (18_000..=18_999)
        .filter(|port| ![8787, 4003, 7681, 8799, 8800].contains(port))
        .find_map(|port| {
            TcpListener::bind(("127.0.0.1", port))
                .ok()
                .map(|listener| (listener, port))
        })
        .expect("an available M1 daemon port")
}

async fn wait_for_direct_health(cleanup: &mut Cleanup, daemon_port: u16) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    timeout(WAIT, async {
        loop {
            if let Some(status) = cleanup.daemon.as_mut().unwrap().try_wait().unwrap() {
                panic!("coterm-headless exited before becoming healthy: {status}");
            }
            match client
                .get(format!("http://127.0.0.1:{daemon_port}/health"))
                .send()
                .await
            {
                Ok(response) if response.status().is_success() => {
                    let health: serde_json::Value = response.json().await.unwrap();
                    assert_eq!(health["ok"], true);
                    assert!(health["daemonId"].as_str().is_some());
                    return;
                }
                Ok(_) | Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    })
    .await
    .expect("timed out waiting for direct loopback /health");
}

async fn wait_for_terminal_size(
    hub: &RemoteHub,
    machine_id: &str,
    terminal_id: &str,
    cols: u16,
    rows: u16,
) {
    timeout(WAIT, async {
        loop {
            let terminals = hub.list_terminals(machine_id).await.unwrap();
            let terminal = terminals
                .iter()
                .find(|terminal| terminal.id == terminal_id)
                .unwrap();
            if (terminal.cols, terminal.rows) == (cols, rows) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed out waiting for the remote PTY geometry change");
}

async fn daemon_cli(data_dir: &Path, arguments: &[&str]) -> String {
    let output = timeout(
        WAIT,
        Command::new(HEADLESS)
            .args(arguments)
            .arg("--data-dir")
            .arg(data_dir)
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .expect("coterm-headless CLI timed out")
    .unwrap();
    assert!(
        output.status.success(),
        "CLI {arguments:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn kill_process(process_id: u32) -> std::io::Result<std::process::ExitStatus> {
    StdCommand::new("kill")
        .arg("-KILL")
        .arg(process_id.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

async fn next_event(
    events: &mut broadcast::Receiver<RemoteEvent>,
    description: &str,
) -> RemoteEvent {
    match events.recv().await {
        Ok(event) => event,
        Err(broadcast::error::RecvError::Lagged(skipped)) => {
            panic!("event receiver lagged by {skipped} while waiting for {description}")
        }
        Err(broadcast::error::RecvError::Closed) => {
            panic!("event stream closed while waiting for {description}")
        }
    }
}

async fn wait_for_terminal_state(
    events: &mut broadcast::Receiver<RemoteEvent>,
    machine_id: &str,
    terminal_id: &str,
    expected: RemoteTerminalState,
) {
    timeout(WAIT, async {
        loop {
            if let RemoteEvent::TerminalState { event } =
                next_event(events, "remote terminal state").await
                && event.machine_id == machine_id
                && event.terminal_id == terminal_id
                && event.state == expected
            {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for terminal state {expected:?}"));
}

async fn wait_for_output(
    events: &mut broadcast::Receiver<RemoteEvent>,
    machine_id: &str,
    terminal_id: &str,
    reset: bool,
    expected_line: Option<&str>,
) -> String {
    timeout(WAIT, async {
        let mut received = String::new();
        loop {
            if let RemoteEvent::TerminalOutput { event } =
                next_event(events, "remote terminal output").await
                && event.machine_id == machine_id
                && event.terminal_id == terminal_id
                && event.reset == reset
            {
                received.push_str(&event.data);
                if expected_line.is_none_or(|expected| has_vt_line(&received, expected)) {
                    return received;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for output line {expected_line:?}"))
}

async fn wait_for_revoked_machine(events: &mut broadcast::Receiver<RemoteEvent>, machine_id: &str) {
    timeout(WAIT, async {
        loop {
            if let RemoteEvent::MachineStatus { machine } =
                next_event(events, "revoked machine status").await
                && machine.id == machine_id
                && machine.status == RemoteMachineStatus::Offline
                && machine.last_error.as_deref() == Some("pairing revoked — re-add the machine")
            {
                return;
            }
        }
    })
    .await
    .expect("timed out waiting for revoked offline status");
}

fn has_vt_line(input: &str, expected: &str) -> bool {
    vt_text(input).lines().any(|line| line.trim() == expected)
}

fn vt_text(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            if character != '\r' && character != '\u{7}' && character != '\u{8}' {
                output.push(character);
            }
            continue;
        }
        match chars.next() {
            Some('[') => {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                let mut escaped = false;
                for next in chars.by_ref() {
                    if next == '\u{7}' || (escaped && next == '\\') {
                        break;
                    }
                    escaped = next == '\u{1b}';
                }
            }
            Some('(' | ')' | '*' | '+') => {
                chars.next();
            }
            Some(_) | None => {}
        }
    }
    output
}
