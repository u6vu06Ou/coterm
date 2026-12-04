#![cfg(all(feature = "client", unix))]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use coterm_remote::{
    AddMachineInput, DaemonConfig, RemoteEvent, RemoteMachineStatus, RemoteTerminalState,
    start_daemon,
};

const FORWARDER: &str = r#"
import os
import pathlib
import select
import socket
import sys
import threading

root = pathlib.Path(__file__).resolve().parent
local_port, remote_port = map(int, sys.argv[1:3])
server = socket.socket()
server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
server.bind(("127.0.0.1", local_port))
server.listen()
(root / "fake-ready").write_text(str(os.getpid()))


def pump(source, destination):
    try:
        while True:
            data = source.recv(65536)
            if not data:
                break
            destination.sendall(data)
    except OSError:
        pass
    try:
        destination.shutdown(socket.SHUT_WR)
    except OSError:
        pass


def handle(client):
    try:
        remote = socket.create_connection(("127.0.0.1", remote_port))
    except OSError:
        client.close()
        return
    thread = threading.Thread(target=pump, args=(remote, client), daemon=True)
    thread.start()
    pump(client, remote)
    thread.join(timeout=1)
    client.close()
    remote.close()


while True:
    trigger = root / "drop-tunnel"
    if trigger.exists():
        trigger.unlink()
        os._exit(23)
    readable, _, _ = select.select([server], [], [], 0.05)
    if readable:
        client, _ = server.accept()
        threading.Thread(target=handle, args=(client,), daemon=True).start()
"#;

struct Fixture {
    directory: tempfile::TempDir,
    daemon: coterm_remote::RunningDaemon,
    fake_ssh: PathBuf,
    remote_port: u16,
}

impl Fixture {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let remote_port = free_daemon_port();
        let daemon = start_daemon(DaemonConfig {
            port: remote_port,
            ..DaemonConfig::default()
        })
        .await
        .unwrap();
        fs::write(directory.path().join("forwarder.py"), FORWARDER).unwrap();
        let fake_ssh = directory.path().join("fake-ssh");
        fs::write(
            &fake_ssh,
            "#!/bin/sh\nforward=\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = -L ]; then forward=$2; shift 2; else shift; fi\ndone\nlocal_port=$(printf '%s' \"$forward\" | cut -d: -f2)\nremote_port=$(printf '%s' \"$forward\" | cut -d: -f4)\nexec python3 \"$(dirname \"$0\")/forwarder.py\" \"$local_port\" \"$remote_port\"\n",
        )
        .unwrap();
        fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            directory,
            daemon,
            fake_ssh,
            remote_port,
        }
    }

    fn user_data(&self) -> &Path {
        self.directory.path()
    }

    fn drop_tunnel(&self) {
        fs::write(self.directory.path().join("drop-tunnel"), "drop").unwrap();
    }

    async fn shutdown(self) {
        self.daemon.shutdown().await.unwrap();
    }
}

fn free_daemon_port() -> u16 {
    (18_000..=18_999)
        .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .expect("an available M1 daemon port")
}

async fn next_event<F>(
    events: &mut tokio::sync::broadcast::Receiver<RemoteEvent>,
    description: &str,
    predicate: F,
) -> RemoteEvent
where
    F: Fn(&RemoteEvent) -> bool + Copy,
{
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = events.recv().await.unwrap();
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {description}"))
}

fn output_matches<'a>(
    machine_id: &'a str,
    text: &'a str,
    reset: bool,
) -> impl Fn(&RemoteEvent) -> bool + Copy + 'a {
    move |event| match event {
        RemoteEvent::TerminalOutput { event } => {
            event.machine_id == machine_id && event.reset == reset && event.data.contains(text)
        }
        _ => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fake_ssh_pairs_attaches_reconnects_and_delivers_fresh_snapshots() {
    let fixture = Fixture::new().await;
    let hub = coterm_remote::RemoteHub::with_ssh_executable(
        fixture.user_data().join("desktop-data"),
        &fixture.fake_ssh,
    )
    .unwrap();
    let mut events = hub.subscribe();
    let pair = fixture.daemon.pairing_offer().clone();
    let machine = hub
        .add_machine(AddMachineInput {
            name: "Builder".to_owned(),
            ssh_alias: "fake-builder".to_owned(),
            remote_port: Some(fixture.remote_port),
            code: pair.code,
        })
        .await
        .unwrap();
    assert_eq!(machine.status, RemoteMachineStatus::Connected);
    assert!(
        fixture
            .user_data()
            .join("desktop-data/remote-machines.json")
            .is_file()
    );
    let machine_json = fs::read_to_string(
        fixture
            .user_data()
            .join("desktop-data/remote-machines.json"),
    )
    .unwrap();
    assert!(!machine_json.contains("token"));

    let terminal = hub.open_terminal(&machine.id, 120, 32).await.unwrap();
    hub.attach_terminal(&machine.id, &terminal.id)
        .await
        .unwrap();
    next_event(
        &mut events,
        "initial reset snapshot",
        output_matches(&machine.id, "", true),
    )
    .await;
    next_event(&mut events, "initial attach", |event| {
        matches!(
            event,
            RemoteEvent::TerminalState { event }
                if event.state == RemoteTerminalState::Attached
                    && event.machine_id == machine.id
        )
    })
    .await;

    hub.write(
        &machine.id,
        &terminal.id,
        "printf before-drop\\n\n".to_owned(),
    )
    .await
    .unwrap();
    next_event(
        &mut events,
        "ordinary PTY output before drop",
        output_matches(&machine.id, "before-drop", false),
    )
    .await;

    fixture.drop_tunnel();
    next_event(
        &mut events,
        "detached state after transport loss",
        |event| {
            matches!(
                event,
                RemoteEvent::TerminalState { event }
                    if event.state == RemoteTerminalState::Detached
                        && event.machine_id == machine.id
            )
        },
    )
    .await;
    next_event(&mut events, "machine reconnecting status", |event| {
        matches!(
            event,
            RemoteEvent::MachineStatus { machine: status }
                if status.id == machine.id && status.status == RemoteMachineStatus::Connecting
        )
    })
    .await;
    next_event(
        &mut events,
        "fresh recovery snapshot",
        output_matches(&machine.id, "before-drop", true),
    )
    .await;
    next_event(&mut events, "reattached state", |event| {
        matches!(
            event,
            RemoteEvent::TerminalState { event }
                if event.state == RemoteTerminalState::Attached
                    && event.machine_id == machine.id
        )
    })
    .await;

    hub.write(
        &machine.id,
        &terminal.id,
        "printf after-drop\\n\n".to_owned(),
    )
    .await
    .unwrap();
    next_event(
        &mut events,
        "ordinary PTY output after reconnect",
        output_matches(&machine.id, "after-drop", false),
    )
    .await;

    // Revoke using the raw bearer outside the hub, proving every future client
    // request follows the required offline/pairing-revoked state transition.
    let secret_path = fixture
        .user_data()
        .join(format!("desktop-data/remote-secrets/{}.token", machine.id));
    let token = fs::read_to_string(&secret_path).unwrap();
    let revoked = reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{}/devices/self/revoke",
            fixture.remote_port
        ))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), reqwest::StatusCode::NO_CONTENT);
    let error = hub.list_terminals(&machine.id).await.unwrap_err();
    assert!(error.is_pairing_revoked());
    // /health remains reachable after bearer revocation, but must never erase
    // the actionable offline status on its next poll.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let current = hub
        .list_machines()
        .await
        .into_iter()
        .find(|entry| entry.id == machine.id)
        .unwrap();
    assert_eq!(current.status, RemoteMachineStatus::Offline);
    assert_eq!(
        current.last_error.as_deref(),
        Some("pairing revoked — re-add the machine")
    );

    hub.remove_machine(&machine.id).await.unwrap();
    assert!(!secret_path.exists());
    assert!(hub.list_machines().await.is_empty());
    hub.shutdown().await;
    fixture.shutdown().await;
}
