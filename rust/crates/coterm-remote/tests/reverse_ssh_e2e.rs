#![cfg(unix)]

use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

const WAIT: Duration = Duration::from_secs(30);
const HEADLESS: &str = env!("CARGO_BIN_EXE_coterm-headless");
type TestSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct Cleanup {
    _directory: tempfile::TempDir,
    daemon_dir: PathBuf,
    daemon: Option<Child>,
    reverse_pids: Vec<u32>,
}

impl Cleanup {
    fn stop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = Command::new(HEADLESS)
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
        for pid in self.reverse_pids.drain(..) {
            let _ = kill_process(pid);
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.stop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_reverse_tunnel_streams_and_restarts_after_ssh_death() {
    let precheck = timeout(
        Duration::from_secs(15),
        tokio::process::Command::new("ssh")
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
            println!("SKIP: ssh localhost unavailable ({})", output.status);
            return;
        }
        Ok(Err(error)) => {
            println!("SKIP: ssh localhost unavailable ({error})");
            return;
        }
        Err(_) => {
            println!("SKIP: ssh localhost pre-check timed out");
            return;
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let daemon_dir = directory.path().join("daemon");
    let daemon_port = reserve_port(18_420);
    let reverse_port = reserve_port(daemon_port);
    let daemon = Command::new(HEADLESS)
        .args(["serve", "--reverse-ssh", "localhost", "--reverse-port"])
        .arg(reverse_port.to_string())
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
        reverse_pids: Vec::new(),
    };
    let daemon_base = format!("http://127.0.0.1:{daemon_port}");
    let reverse_base = format!("http://127.0.0.1:{reverse_port}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    wait_for_health(&client, &daemon_base).await;
    wait_for_health(&client, &reverse_base).await;

    let pair_output = daemon_cli(&daemon_dir, &["pair"]);
    let code = pair_output
        .lines()
        .find_map(|line| line.trim().strip_prefix("Pairing code:"))
        .map(str::trim)
        .filter(|code| code.len() == 8)
        .expect("pairing code");
    let redeemed = client
        .post(format!("{reverse_base}/pair/redeem"))
        .json(&json!({ "code": code, "deviceName": "reverse-e2e" }))
        .send()
        .await
        .unwrap();
    assert_eq!(redeemed.status(), StatusCode::CREATED);
    let redeemed: Value = redeemed.json().await.unwrap();
    let token = redeemed["token"].as_str().unwrap();
    let terminal = client
        .post(format!("{reverse_base}/terminals"))
        .bearer_auth(token)
        .json(&json!({ "cols": 100, "rows": 30, "title": "reverse tunnel" }))
        .send()
        .await
        .unwrap();
    assert_eq!(terminal.status(), StatusCode::CREATED);
    let terminal: Value = terminal.json().await.unwrap();
    let terminal_id = terminal["id"].as_str().unwrap();
    let mut socket = connect(reverse_port, terminal_id, token).await;
    assert_eq!(next_json(&mut socket).await["type"], "snapshot");
    send_input(&mut socket, "echo hello").await;
    wait_for_output(&mut socket, "hello").await;
    socket.close(None).await.unwrap();

    let first_status = admin_status(&client, &daemon_base, &daemon_dir).await;
    let first_pid = first_status["reverseTunnel"]["pid"]
        .as_u64()
        .expect("reverse ssh pid") as u32;
    cleanup.reverse_pids.push(first_pid);
    assert_eq!(first_status["reverseTunnel"]["remotePort"], reverse_port);
    kill_process(first_pid).unwrap();

    let second_pid = timeout(WAIT, async {
        loop {
            let status = admin_status(&client, &daemon_base, &daemon_dir).await;
            if status["reverseTunnel"]["phase"] == "running"
                && status["reverseTunnel"]["pid"]
                    .as_u64()
                    .is_some_and(|pid| pid != u64::from(first_pid))
            {
                return status["reverseTunnel"]["pid"].as_u64().unwrap() as u32;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("reverse ssh was not restarted");
    cleanup.reverse_pids.push(second_pid);
    wait_for_health(&client, &reverse_base).await;

    let mut reattached = connect(reverse_port, terminal_id, token).await;
    let snapshot = next_json(&mut reattached).await;
    assert_eq!(snapshot["type"], "snapshot");
    assert!(snapshot["data"].as_str().unwrap().contains("hello"));
    send_input(&mut reattached, "echo after").await;
    wait_for_output(&mut reattached, "after").await;
    reattached.close(None).await.unwrap();

    cleanup.stop();
    assert!(!daemon_dir.join("daemon.json").exists());
    println!(
        "REVERSE SSH E2E RAN: daemon {daemon_port}, remote forward {reverse_port}, ssh {first_pid} -> {second_pid}"
    );
}

fn reserve_port(other: u16) -> u16 {
    (18_000..=18_999)
        .filter(|port| *port != 18_420 && *port != other)
        .find_map(|port| {
            TcpListener::bind(("127.0.0.1", port)).ok().map(|listener| {
                let port = listener.local_addr().unwrap().port();
                drop(listener);
                port
            })
        })
        .expect("available reverse test port")
}

async fn wait_for_health(client: &reqwest::Client, base: &str) {
    timeout(WAIT, async {
        loop {
            match client.get(format!("{base}/health")).send().await {
                Ok(response) if response.status().is_success() => return,
                Ok(_) | Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("health endpoint did not become ready: {base}"));
}

async fn admin_status(client: &reqwest::Client, base: &str, data_dir: &Path) -> Value {
    let secret = std::fs::read_to_string(data_dir.join("admin-secret")).unwrap();
    let response = client
        .get(format!("{base}/__admin/status"))
        .header("x-coterm-admin-secret", secret.trim())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.json().await.unwrap()
}

fn daemon_cli(data_dir: &Path, arguments: &[&str]) -> String {
    let output = Command::new(HEADLESS)
        .args(arguments)
        .arg("--data-dir")
        .arg(data_dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "daemon CLI failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

async fn connect(port: u16, terminal_id: &str, token: &str) -> TestSocket {
    let mut request = format!("ws://127.0.0.1:{port}/terminals/{terminal_id}/stream")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let (socket, response) = timeout(WAIT, connect_async(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    socket
}

async fn send_input(socket: &mut TestSocket, command: &str) {
    socket
        .send(Message::Text(
            json!({ "type": "input", "data": format!("{command}\n") })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
}

async fn next_json(socket: &mut TestSocket) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => return serde_json::from_str(&text).unwrap(),
                Some(Ok(Message::Ping(payload))) => {
                    let _ = socket.send(Message::Pong(payload)).await;
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => panic!("WebSocket failed: {error}"),
                None => panic!("WebSocket closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for WebSocket JSON")
}

async fn wait_for_output(socket: &mut TestSocket, expected: &str) {
    timeout(WAIT, async {
        let mut output = String::new();
        loop {
            let frame = next_json(socket).await;
            if frame["type"] == "output" {
                output.push_str(frame["data"].as_str().unwrap());
                if output.matches(expected).count() >= 2 {
                    return;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("did not receive {expected:?} through reverse tunnel"));
}

fn kill_process(process_id: u32) -> std::io::Result<std::process::ExitStatus> {
    Command::new("kill")
        .arg("-KILL")
        .arg(process_id.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}
