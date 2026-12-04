#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use coterm_voice::duplex_service::{
    LiveVoiceRuntimeFactory, LiveVoiceRuntimeRequest, LiveVoiceValidatedEventListener,
};
use coterm_voice::native_runtime::NativeLiveVoiceRuntimeFactory;
use coterm_voice::server_process::{LivekitServerProcess, LivekitServerProcessConfig};
use coterm_voice::worker_process::{LiveVoiceRuntimeState, LiveVoiceRuntimeStateListener};
use coterm_voice::worker_protocol::{LiveVoiceWorkerCommand, LiveVoiceWorkerEvent};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

fn fixture_dir() -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target")
        .join("voice-runtime-tests")
        .join(Uuid::new_v4().to_string());
    std::fs::create_dir_all(&directory).expect("fixture directory");
    directory
}

fn executable_fixture(directory: &Path, name: &str, source: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = directory.join(name);
    std::fs::write(&path, source).expect("fixture source");
    let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).expect("executable fixture");
    path
}

fn fake_server(directory: &Path) -> PathBuf {
    executable_fixture(
        directory,
        "fake-livekit-server.mjs",
        r#"#!/usr/bin/env node
import net from "node:net";
import { writeFileSync } from "node:fs";
const args = process.argv.slice(2);
const read = (name) => args[args.indexOf(name) + 1];
const server = net.createServer((socket) => socket.end());
if (process.env.COTERM_TEST_PID_FILE) writeFileSync(process.env.COTERM_TEST_PID_FILE, String(process.pid));
server.listen(Number(read("--port")), read("--bind"));
process.on("SIGTERM", () => {
  if (process.env.COTERM_TEST_IGNORE_TERM) return;
  server.close(() => process.exit(0));
});
if (process.env.COTERM_TEST_CRASH) setTimeout(() => process.exit(9), 350);
if (process.env.COTERM_TEST_CLEAN_EXIT) setTimeout(() => process.exit(0), 350);
"#,
    )
}

fn fake_worker(directory: &Path) -> PathBuf {
    executable_fixture(
        directory,
        "fake-worker.mjs",
        r#"#!/usr/bin/env node
import net from "node:net";
const emit = (value) => process.stdout.write(JSON.stringify(value) + "\n");
const url = new URL(process.env.COTERM_LIVEKIT_URL);
const connection = net.connect({host:url.hostname, port:Number(url.port)});
connection.once("connect", () => {
  connection.end();
  emit({type:"health",state:"ready",atMs:1});
});
connection.once("error", () => {
  emit({type:"health",state:"degraded",atMs:2,reasonCode:"worker-start-failed"});
  process.exit(1);
});
let buffered = "";
process.stdin.on("data", (chunk) => {
  buffered += chunk.toString("utf8");
  let newline;
  while ((newline = buffered.indexOf("\n")) >= 0) {
    const command = JSON.parse(buffered.slice(0, newline));
    buffered = buffered.slice(newline + 1);
    if (command.type === "speak") emit({type:"model-utterance",voiceSessionId:command.voiceSessionId,text:command.text,atMs:2});
    if (command.type === "shutdown") process.exit(0);
  }
});
"#,
    )
}

fn free_test_port() -> u16 {
    static NEXT_PORT: AtomicU16 = AtomicU16::new(18000);
    loop {
        let allocated = NEXT_PORT.fetch_add(1, Ordering::SeqCst);
        let port = 18000 + (allocated - 18000) % 1000;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

fn request(artifact: PathBuf, env: BTreeMap<String, String>) -> LiveVoiceRuntimeRequest {
    LiveVoiceRuntimeRequest {
        env,
        server_artifact_path: Some(artifact),
        on_event: Arc::new(|_| {}) as LiveVoiceValidatedEventListener,
        on_state_changed: Arc::new(|_, _| {}) as LiveVoiceRuntimeStateListener,
    }
}

fn credentials() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "COTERM_LIVEKIT_API_KEY".to_owned(),
            "test-api-key".to_owned(),
        ),
        (
            "COTERM_LIVEKIT_API_SECRET".to_owned(),
            "test-api-secret".to_owned(),
        ),
    ])
}

async fn wait_for(mut predicate: impl FnMut() -> bool) {
    timeout(Duration::from_secs(3), async {
        while !predicate() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition deadline");
}

#[tokio::test]
async fn native_factory_runs_server_worker_commands_and_bounded_shutdown() {
    let directory = fixture_dir();
    let server = fake_server(&directory);
    let worker = fake_worker(&directory);
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured_events = Arc::clone(&events);
    let states = Arc::new(Mutex::new(Vec::new()));
    let captured_states = Arc::clone(&states);
    let mut request = request(server, credentials());
    request.on_event = Arc::new(move |event| {
        captured_events.lock().expect("events").push(event);
    });
    request.on_state_changed = Arc::new(move |state, _| {
        captured_states.lock().expect("states").push(state);
    });
    let factory = NativeLiveVoiceRuntimeFactory::new(worker).with_server_port(free_test_port());
    let runtime = factory.create(request).await.expect("production factory");
    assert_eq!(runtime.start().await, LiveVoiceRuntimeState::Ready);
    assert!(
        runtime
            .send(LiveVoiceWorkerCommand::Speak {
                voice_session_id: "vs-native".to_owned(),
                text: "native reply".to_owned(),
            })
            .await
    );
    let for_wait = Arc::clone(&events);
    wait_for(move || for_wait.lock().expect("events").len() >= 2).await;
    let events = events.lock().expect("events").clone();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, LiveVoiceWorkerEvent::Health { .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        LiveVoiceWorkerEvent::ModelUtterance { voice_session_id, text, .. }
            if voice_session_id == "vs-native" && text == "native reply"
    )));
    runtime.stop().await;
    assert_eq!(
        states.lock().expect("states").last(),
        Some(&LiveVoiceRuntimeState::Stopped)
    );
    assert!(!runtime.send(LiveVoiceWorkerCommand::StopSpeaking).await);
}

#[tokio::test]
async fn factory_rejects_missing_targeted_resources_without_starting_processes() {
    let directory = fixture_dir();
    let server = fake_server(&directory);
    let factory = NativeLiveVoiceRuntimeFactory::new(directory.join("missing-worker.mjs"))
        .with_server_port(free_test_port());
    let reason = factory
        .create(request(server, credentials()))
        .await
        .err()
        .expect("missing worker");
    assert!(reason.contains("worker entry"));

    let worker = fake_worker(&directory);
    let factory = NativeLiveVoiceRuntimeFactory::new(worker).with_server_port(free_test_port());
    let mut missing_artifact = request(directory.join("missing-server"), credentials());
    missing_artifact.server_artifact_path = Some(directory.join("missing-server"));
    let reason = factory
        .create(missing_artifact)
        .await
        .err()
        .expect("missing artifact");
    assert!(reason.contains("artifact"));

    let server = fake_server(&directory);
    let worker = fake_worker(&directory);
    let factory = NativeLiveVoiceRuntimeFactory::new(worker).with_server_port(free_test_port());
    let reason = factory
        .create(request(server, BTreeMap::new()))
        .await
        .err()
        .expect("missing credentials");
    assert!(reason.contains("credentials"));
}

#[tokio::test]
async fn server_health_crash_and_graceful_stop_are_owned_and_reaped() {
    let directory = fixture_dir();
    let executable = fake_server(&directory);
    let pid_file = directory.join("server.pid");
    let mut config = LivekitServerProcessConfig::new(executable, "key", "secret");
    config.port = free_test_port();
    config.startup_delay = Duration::from_millis(20);
    config.env.insert(
        "COTERM_TEST_PID_FILE".to_owned(),
        pid_file.to_string_lossy().into_owned(),
    );
    let server = LivekitServerProcess::new(config);
    server.start().await.expect("server starts");
    timeout(Duration::from_secs(3), async {
        while !server.health().await {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("server health deadline");
    assert!(server.health().await);
    server.stop().await;
    assert!(!server.health().await);
    let pid = std::fs::read_to_string(&pid_file).expect("server pid");
    wait_for(|| !PathBuf::from(format!("/proc/{}", pid.trim())).exists()).await;

    let mut config = LivekitServerProcessConfig::new(fake_server(&directory), "key", "secret");
    config.port = free_test_port();
    config.startup_delay = Duration::from_millis(20);
    config
        .env
        .insert("COTERM_TEST_CRASH".to_owned(), "1".to_owned());
    let server = LivekitServerProcess::new(config);
    let crashes = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&crashes);
    server.on_exit(move |_| {
        captured.fetch_add(1, Ordering::SeqCst);
    });
    server.start().await.expect("running before crash");
    let for_wait = Arc::clone(&crashes);
    wait_for(move || for_wait.load(Ordering::SeqCst) == 1).await;
    assert!(!server.health().await);
    server.stop().await;
    assert_eq!(crashes.load(Ordering::SeqCst), 1);

    let mut config = LivekitServerProcessConfig::new(fake_server(&directory), "key", "secret");
    config.port = free_test_port();
    config.startup_delay = Duration::from_millis(20);
    config
        .env
        .insert("COTERM_TEST_CLEAN_EXIT".to_owned(), "1".to_owned());
    let server = LivekitServerProcess::new(config);
    let exits = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&exits);
    server.on_exit(move |_| {
        captured.fetch_add(1, Ordering::SeqCst);
    });
    server.start().await.expect("running before clean exit");
    let for_wait = Arc::clone(&exits);
    wait_for(move || for_wait.load(Ordering::SeqCst) == 1).await;
    assert!(!server.health().await);
    server.stop().await;
    assert_eq!(exits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn server_forced_stop_and_missing_executable_fail_closed() {
    let directory = fixture_dir();
    let pid_file = directory.join("stuck.pid");
    let mut config = LivekitServerProcessConfig::new(fake_server(&directory), "key", "secret");
    config.port = free_test_port();
    config.startup_delay = Duration::from_millis(20);
    config.stop_timeout = Duration::from_millis(80);
    config.env.insert(
        "COTERM_TEST_PID_FILE".to_owned(),
        pid_file.to_string_lossy().into_owned(),
    );
    config
        .env
        .insert("COTERM_TEST_IGNORE_TERM".to_owned(), "1".to_owned());
    let server = LivekitServerProcess::new(config);
    server.start().await.expect("stuck process starts");
    wait_for(|| pid_file.exists()).await;
    server.stop().await;
    let pid = std::fs::read_to_string(pid_file).expect("stuck pid");
    wait_for(|| !PathBuf::from(format!("/proc/{}", pid.trim())).exists()).await;

    let config = LivekitServerProcessConfig::new(directory.join("missing"), "key", "secret");
    let missing = LivekitServerProcess::new(config);
    let reason = missing.start().await.expect_err("missing executable");
    assert!(reason.contains("failed to start"));
    assert!(!reason.contains("missing"));
    assert!(!missing.health().await);
}
