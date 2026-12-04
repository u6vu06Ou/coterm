use std::time::Duration;

use coterm_remote::{DaemonConfig, daemon::ADMIN_SECRET_HEADER, start_daemon};
use futures_util::{SinkExt, StreamExt};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

type TestSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RedeemedDevice {
    device_id: String,
    token: String,
}

enum Received {
    Frame(Value),
    Closed(Option<u16>),
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_create_stream_reattach_revoke_and_401() {
    let daemon = start_daemon(DaemonConfig {
        port: 0,
        ..DaemonConfig::default()
    })
    .await
    .unwrap();
    let base = format!("http://{}", daemon.address());
    let client = reqwest::Client::new();
    assert_eq!(
        client
            .get(format!("{base}/terminals"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let device = pair(&client, &base, &daemon.pairing_offer().code, "home-pc").await;
    let terminal = create_terminal(&client, &base, &device.token).await;
    let terminal_id = terminal["id"].as_str().unwrap();

    let mut socket = connect(&daemon.address().to_string(), terminal_id, &device.token).await;
    let initial = expect_snapshot(&mut socket).await;
    assert!(initial["seq"].as_u64().is_some());
    send_json(
        &mut socket,
        json!({ "type": "input", "data": platform_command("echo hello") }),
    )
    .await;
    let (output, last_seq) = output_until(&mut socket, "hello", 2).await;
    assert!(
        output.matches("hello").count() >= 2,
        "output was {output:?}"
    );
    assert!(last_seq > 0);
    send_json(
        &mut socket,
        json!({ "type": "resize", "cols": 100, "rows": 30 }),
    )
    .await;
    wait_for_size(&client, &base, &device.token, terminal_id, 100, 30).await;
    assert!(terminal["alive"].as_bool().unwrap());
    assert_eq!(terminal["cols"], 120);
    assert_eq!(terminal["rows"], 32);
    assert!(terminal["createdAt"].as_str().unwrap().contains('T'));
    assert!(terminal["cwd"].is_string());
    assert!(terminal["agentProfile"].is_null());
    assert_eq!(terminal["ptyState"], "starting");
    assert!(terminal["screenRuleId"].is_null());

    socket.close(None).await.unwrap();
    drop(socket);
    let mut reattached = connect(&daemon.address().to_string(), terminal_id, &device.token).await;
    let snapshot = expect_snapshot(&mut reattached).await;
    assert!(snapshot["seq"].as_u64().unwrap() >= last_seq);
    assert!(snapshot["data"].as_str().unwrap().contains("hello"));

    assert!(daemon.revoke_device(&device.device_id).unwrap());
    timeout(Duration::from_secs(10), async {
        loop {
            match next_received_inner(&mut reattached).await {
                Received::Frame(frame) if frame["type"] == "state" => {}
                Received::Frame(frame) => panic!("unexpected frame before revocation: {frame}"),
                Received::Closed(code) => {
                    assert_eq!(code, Some(4_401));
                    break;
                }
            }
        }
    })
    .await
    .expect("token revocation did not close the socket");
    let revoked = client
        .get(format!("{base}/terminals"))
        .bearer_auth(&device.token)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_mail_is_per_pane_reply_only_and_uses_the_paired_stream() {
    let directory = tempfile::tempdir().unwrap();
    let daemon = start_daemon(DaemonConfig {
        port: 0,
        data_dir: Some(directory.path().to_path_buf()),
        ..DaemonConfig::default()
    })
    .await
    .unwrap();
    let base = format!("http://{}", daemon.address());
    let client = reqwest::Client::new();
    let device = pair(&client, &base, &daemon.pairing_offer().code, "mail-home").await;
    let terminal = create_terminal(&client, &base, &device.token).await;
    let terminal_id = terminal["id"].as_str().unwrap();
    let mut socket = connect(&daemon.address().to_string(), terminal_id, &device.token).await;
    expect_snapshot(&mut socket).await;
    #[cfg(unix)]
    let token_command =
        platform_command("printf '\\nTOKEN_71345=%s\\nDONE_71345\\n' \"$COTERM_MAIL_TOKEN\"");
    #[cfg(windows)]
    let token_command = "Write-Output \"TOKEN_71345=$env:COTERM_MAIL_TOKEN\"\r".to_owned();
    send_json(
        &mut socket,
        json!({
            "type": "input",
            "data": token_command
        }),
    )
    .await;
    // Wait for the command's output as well as its terminal echoes.
    let (output, _) = output_until(&mut socket, "DONE_71345", 3).await;
    let token = output
        .split("TOKEN_71345=")
        .skip(1)
        .map(|tail| tail.chars().take(64).collect::<String>())
        .find(|candidate| candidate.len() == 64 && candidate.chars().all(|c| c.is_ascii_hexdigit()))
        .unwrap_or_else(|| panic!("pane mail token not found in {output:?}"));
    let send = |target, text| {
        client
            .post(format!("{base}/api/v1/mail/send"))
            .bearer_auth(&token)
            .json(&json!({"to": target, "text": text}))
    };
    let denied = send("home-1", "not allowed").send().await.unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    send_json(
        &mut socket,
        json!({"type": "input", "data": "[@home-1] please reply\r"}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let pasted = send("home-1", "pasted text must not grant access")
        .send()
        .await
        .unwrap();
    assert_eq!(pasted.status(), StatusCode::FORBIDDEN);
    send_json(
        &mut socket,
        json!({"type": "agentMail", "data": "[@home-1] please reply\r"}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let who = client
        .post(format!("{base}/api/v1/mail/who"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(who.text().await.unwrap().trim(), "home-1");
    for action in ["read", "name", "wait"] {
        let response = client
            .post(format!("{base}/api/v1/mail/{action}"))
            .bearer_auth(&token)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.text().await.unwrap().contains("reply-only"));
    }
    let sent = send("home-1", "\u{1b}[31m home reply \r\n")
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), StatusCode::OK);
    let mut reply = None;
    timeout(Duration::from_secs(10), async {
        loop {
            match next_received_inner(&mut socket).await {
                Received::Frame(frame) if frame["type"] == "agentMail" => {
                    reply = Some(frame);
                    break;
                }
                Received::Frame(_) => {}
                Received::Closed(_) => panic!("socket closed before the remote reply"),
            }
        }
    })
    .await
    .expect("daemon did not relay loopback mail to its paired socket");
    assert_eq!(reply.unwrap()["text"], "home reply");
    socket.close(None).await.unwrap();
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_revoke_immediately_disables_calling_token() {
    let daemon = start_daemon(DaemonConfig {
        port: 0,
        ..DaemonConfig::default()
    })
    .await
    .unwrap();
    let base = format!("http://{}", daemon.address());
    let client = reqwest::Client::new();
    let device = pair(&client, &base, &daemon.pairing_offer().code, "self-revoke").await;
    let response = client
        .post(format!("{base}/devices/self/revoke"))
        .bearer_auth(&device.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        client
            .get(format!("{base}/terminals"))
            .bearer_auth(device.token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exited_terminal_retains_info_and_replays_snapshot_then_exit() {
    let daemon = start_daemon(DaemonConfig {
        port: 0,
        ..DaemonConfig::default()
    })
    .await
    .unwrap();
    let base = format!("http://{}", daemon.address());
    let client = reqwest::Client::new();
    let device = pair(&client, &base, &daemon.pairing_offer().code, "exit-test").await;
    let terminal = create_terminal(&client, &base, &device.token).await;
    let terminal_id = terminal["id"].as_str().unwrap();
    let mut socket = connect(&daemon.address().to_string(), terminal_id, &device.token).await;
    expect_snapshot(&mut socket).await;
    send_json(
        &mut socket,
        json!({ "type": "input", "data": platform_command("exit 7") }),
    )
    .await;
    let exit = wait_for_frame(&mut socket, "exit").await;
    assert_eq!(exit["exitCode"], 7);

    let info = wait_for_exit_info(&client, &base, &device.token, terminal_id).await;
    assert_eq!(info["alive"], false);
    assert_eq!(info["exitCode"], 7);
    let mut exited = connect(&daemon.address().to_string(), terminal_id, &device.token).await;
    expect_snapshot(&mut exited).await;
    assert_eq!(wait_for_frame(&mut exited, "exit").await["exitCode"], 7);

    let deleted = client
        .delete(format!("{base}/terminals/{terminal_id}"))
        .bearer_auth(&device.token)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        client
            .delete(format!("{base}/terminals/{terminal_id}"))
            .bearer_auth(&device.token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_secret_is_required_and_runtime_files_are_cleaned_up() {
    let directory = tempfile::tempdir().unwrap();
    let data_dir = directory.path().to_path_buf();
    let daemon = start_daemon(DaemonConfig {
        port: 0,
        data_dir: Some(data_dir.clone()),
        ..DaemonConfig::default()
    })
    .await
    .unwrap();
    let base = format!("http://{}", daemon.address());
    let client = reqwest::Client::new();
    let secret = std::fs::read_to_string(data_dir.join("admin-secret")).unwrap();
    assert_eq!(secret.trim().len(), 64);

    let wrong = client
        .post(format!("{base}/__admin/pair"))
        .header(ADMIN_SECRET_HEADER, "wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    let health: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["daemonId"], daemon.daemon_id());
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    let status: Value = client
        .get(format!("{base}/__admin/status"))
        .header(ADMIN_SECRET_HEADER, secret.trim())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["ok"], true);
    assert_eq!(status["port"], daemon.address().port());
    assert_eq!(status["daemonId"], daemon.daemon_id());
    assert!(status["reverseTunnel"].is_null());

    let pair_response = client
        .post(format!("{base}/__admin/pair"))
        .header(ADMIN_SECRET_HEADER, secret.trim())
        .send()
        .await
        .unwrap();
    assert_eq!(pair_response.status(), StatusCode::OK);
    let offer: Value = pair_response.json().await.unwrap();
    assert_eq!(offer["code"].as_str().unwrap().len(), 8);
    assert!(offer["expiresAt"].as_i64().unwrap() > 0);
    let device = pair(
        &client,
        &base,
        offer["code"].as_str().unwrap(),
        "admin-test",
    )
    .await;
    let devices = client
        .get(format!("{base}/__admin/devices"))
        .header(ADMIN_SECRET_HEADER, secret.trim())
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(devices[0]["id"], device.device_id);
    assert!(devices[0].get("token").is_none());
    assert!(devices[0].get("tokenHash").is_none());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&data_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for name in [
            "admin-secret",
            "devices.json",
            "daemon.json",
            "coterm-headless.pid",
        ] {
            assert_eq!(
                std::fs::metadata(data_dir.join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
                "{name}"
            );
        }
    }
    let expected_id = daemon.daemon_id().to_owned();
    let first_secret = secret;
    daemon.shutdown().await.unwrap();
    for name in ["admin-secret", "daemon.json", "coterm-headless.pid"] {
        assert!(!data_dir.join(name).exists(), "{name} was not removed");
    }
    assert!(data_dir.join("daemon-id").exists());
    assert!(data_dir.join("devices.json").exists());

    let second = start_daemon(DaemonConfig {
        port: 0,
        data_dir: Some(data_dir.clone()),
        ..DaemonConfig::default()
    })
    .await
    .unwrap();
    assert_eq!(second.daemon_id(), expected_id);
    assert_ne!(
        std::fs::read_to_string(data_dir.join("admin-secret")).unwrap(),
        first_secret
    );
    second.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_sessions_mirror_snapshot_input_detach_and_sharing_shutdown() {
    use std::sync::Arc;

    use coterm_contracts::dto::TerminalCreateInput;
    use coterm_remote::start_daemon_with_manager;
    use coterm_terminal::PtyManager;

    let directory = tempfile::tempdir().unwrap();
    let manager = Arc::new(PtyManager::with_environment([
        ("PATH", "/usr/bin:/bin"),
        ("SHELL", "/bin/bash"),
        ("HOME", directory.path().to_str().unwrap()),
        ("COTERM_TEST_DISABLE_SHELL_INTEGRATION", "1"),
    ]));
    let desktop = manager
        .create(TerminalCreateInput {
            project_id: "desktop-r32".to_owned(),
            cwd: directory.path().to_string_lossy().into_owned(),
            title: Some("Desktop <unsafe>".to_owned()),
            ..TerminalCreateInput::default()
        })
        .unwrap();
    manager.resize(&desktop.id, 97, 29).unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let current = manager.get(&desktop.id).unwrap();
            if (current.cols, current.rows) == (97, 29) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    manager
        .write(&desktop.id, "printf 'BEFORE_R32\\n'\n")
        .unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            if manager
                .snapshots("desktop-r32")
                .iter()
                .any(|snapshot| snapshot.scrollback.contains("BEFORE_R32"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();

    let daemon = start_daemon_with_manager(
        DaemonConfig {
            port: 0,
            ..DaemonConfig::default()
        },
        Arc::clone(&manager),
    )
    .await
    .unwrap();
    let base = format!("http://{}", daemon.address());
    let client = reqwest::Client::new();
    assert_eq!(
        client
            .get(format!("{base}/terminals"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let device = pair(&client, &base, &daemon.pairing_offer().code, "home-r32").await;
    let terminals = client
        .get(format!("{base}/terminals"))
        .bearer_auth(&device.token)
        .send()
        .await
        .unwrap()
        .json::<Vec<Value>>()
        .await
        .unwrap();
    let listed = terminals
        .iter()
        .find(|terminal| terminal["id"] == desktop.id)
        .expect("desktop terminal was not listed");
    assert_eq!(listed["desktop"], true);
    assert_eq!(listed["profile"], "bash");
    assert_eq!(listed["title"], "Desktop <unsafe>");
    assert_eq!(listed["cols"], 97);
    assert_eq!(listed["rows"], 29);
    assert_eq!(listed["alive"], true);
    assert!(listed["cwd"].is_string());
    assert!(listed["ptyState"].is_string());

    let spawned = create_terminal(&client, &base, &device.token).await;
    assert_eq!(spawned["desktop"], false);

    let mut socket = connect(&daemon.address().to_string(), &desktop.id, &device.token).await;
    let snapshot = expect_snapshot(&mut socket).await;
    assert!(snapshot["data"].as_str().unwrap().contains("BEFORE_R32"));

    // Input from the desktop and from home reaches the same underlying PTY.
    manager
        .write(&desktop.id, "printf 'DESKTOP_R32\\n'\n")
        .unwrap();
    let (desktop_output, _) = output_until(&mut socket, "DESKTOP_R32", 2).await;
    assert!(desktop_output.contains("DESKTOP_R32"));
    send_json(
        &mut socket,
        json!({"type":"input", "data":"printf 'HOME_R32\\n'\n"}),
    )
    .await;
    let (home_output, _) = output_until(&mut socket, "HOME_R32", 2).await;
    assert!(home_output.contains("HOME_R32"));

    // Home has no resize or close authority. Both operations leave the desktop
    // PTY with its original dimensions and running shell.
    send_json(&mut socket, json!({"type":"resize", "cols":140, "rows":42})).await;
    tokio::time::sleep(Duration::from_millis(350)).await;
    let current = manager.get(&desktop.id).unwrap();
    assert_eq!((current.cols, current.rows), (97, 29));
    let forbidden = client
        .delete(format!("{base}/terminals/{}", desktop.id))
        .bearer_auth(&device.token)
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    socket.close(None).await.unwrap();
    drop(socket);
    manager
        .write(&desktop.id, "printf 'AFTER_DETACH_R32\\n'\n")
        .unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            if manager
                .snapshots("desktop-r32")
                .iter()
                .any(|snapshot| snapshot.scrollback.contains("AFTER_DETACH_R32"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();

    let closed_spawned = client
        .delete(format!(
            "{base}/terminals/{}",
            spawned["id"].as_str().unwrap()
        ))
        .bearer_auth(&device.token)
        .send()
        .await
        .unwrap();
    assert_eq!(closed_spawned.status(), StatusCode::NO_CONTENT);

    let mut attached = connect(&daemon.address().to_string(), &desktop.id, &device.token).await;
    let recovered = expect_snapshot(&mut attached).await;
    assert!(
        recovered["data"]
            .as_str()
            .unwrap()
            .contains("AFTER_DETACH_R32")
    );
    daemon.shutdown().await.unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            if let Received::Closed(_) = next_received_inner(&mut attached).await {
                break;
            }
        }
    })
    .await
    .expect("desktop attachment survived remote-host shutdown");
    manager
        .write(&desktop.id, "printf 'AFTER_SHARING_R32\\n'\n")
        .unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            if manager
                .snapshots("desktop-r32")
                .iter()
                .any(|snapshot| snapshot.scrollback.contains("AFTER_SHARING_R32"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        manager.get(&desktop.id).unwrap().status,
        coterm_contracts::dto::TerminalStatus::Running
    );
    manager.dispose();
}

async fn pair(client: &reqwest::Client, base: &str, code: &str, name: &str) -> RedeemedDevice {
    let response = client
        .post(format!("{base}/pair/redeem"))
        .json(&json!({ "code": code, "deviceName": name }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    response.json().await.unwrap()
}

async fn create_terminal(client: &reqwest::Client, base: &str, token: &str) -> Value {
    let directory = tempfile::tempdir().unwrap();
    let response = client
        .post(format!("{base}/terminals"))
        .bearer_auth(token)
        .json(&json!({
            "cols": 120,
            "rows": 32,
            "cwd": directory.path().to_string_lossy(),
            "title": "remote integration"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    response.json().await.unwrap()
}

async fn connect(address: &str, terminal_id: &str, token: &str) -> TestSocket {
    let url = format!("ws://{address}/terminals/{terminal_id}/stream");
    assert!(!url.contains(token));
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let (socket, response) = connect_async(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    socket
}

async fn send_json(socket: &mut TestSocket, frame: Value) {
    socket
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

async fn expect_snapshot(socket: &mut TestSocket) -> Value {
    let frame = next_received(socket).await;
    let Received::Frame(frame) = frame else {
        panic!("socket closed before initial snapshot");
    };
    assert_eq!(frame["type"], "snapshot", "first frame was {frame}");
    assert!(frame["seq"].is_u64());
    assert!(frame["data"].is_string());
    frame
}

async fn output_until(socket: &mut TestSocket, needle: &str, count: usize) -> (String, u64) {
    timeout(Duration::from_secs(15), async {
        let mut output = String::new();
        let mut previous_seq = 0;
        loop {
            match next_received_inner(socket).await {
                Received::Frame(frame) if frame["type"] == "output" => {
                    let seq = frame["seq"].as_u64().unwrap();
                    assert!(seq > previous_seq, "output seq did not increase");
                    previous_seq = seq;
                    output.push_str(frame["data"].as_str().unwrap());
                    if output.matches(needle).count() >= count {
                        return (output, previous_seq);
                    }
                }
                Received::Frame(_) => {}
                Received::Closed(code) => panic!("socket closed early: {code:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for terminal output")
}

async fn wait_for_frame(socket: &mut TestSocket, kind: &str) -> Value {
    timeout(Duration::from_secs(15), async {
        loop {
            match next_received_inner(socket).await {
                Received::Frame(frame) if frame["type"] == kind => return frame,
                Received::Frame(_) => {}
                Received::Closed(code) => panic!("socket closed before {kind}: {code:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for WebSocket frame")
}

async fn next_received(socket: &mut TestSocket) -> Received {
    timeout(Duration::from_secs(10), next_received_inner(socket))
        .await
        .expect("timed out waiting for WebSocket")
}

async fn next_received_inner(socket: &mut TestSocket) -> Received {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return Received::Frame(serde_json::from_str(&text).unwrap());
            }
            Some(Ok(Message::Close(frame))) => {
                return Received::Closed(frame.map(|frame| u16::from(frame.code)));
            }
            Some(Ok(Message::Ping(payload))) => {
                let _ = socket.send(Message::Pong(payload)).await;
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => panic!("WebSocket failed: {error}"),
            None => return Received::Closed(None),
        }
    }
}

async fn wait_for_size(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    id: &str,
    cols: u16,
    rows: u16,
) {
    timeout(Duration::from_secs(10), async {
        loop {
            let info = terminal_info(client, base, token, id).await;
            if info["cols"] == cols && info["rows"] == rows {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("resize was not reflected in TerminalInfo");
}

async fn wait_for_exit_info(client: &reqwest::Client, base: &str, token: &str, id: &str) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let info = terminal_info(client, base, token, id).await;
            if info["alive"] == false {
                return info;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("exit was not reflected in TerminalInfo")
}

async fn terminal_info(client: &reqwest::Client, base: &str, token: &str, id: &str) -> Value {
    let response = client
        .get(format!("{base}/terminals"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response
        .json::<Value>()
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|info| info["id"] == id)
        .cloned()
        .unwrap()
}

#[cfg(unix)]
fn platform_command(command: &str) -> String {
    format!("{command}\n")
}

#[cfg(windows)]
fn platform_command(command: &str) -> String {
    format!("{command}\r\n")
}

impl PartialEq for Received {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Closed(left), Self::Closed(right)) => left == right,
            (Self::Frame(left), Self::Frame(right)) => left == right,
            _ => false,
        }
    }
}

impl std::fmt::Debug for Received {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Frame(frame) => formatter.debug_tuple("Frame").field(frame).finish(),
            Self::Closed(code) => formatter.debug_tuple("Closed").field(code).finish(),
        }
    }
}
