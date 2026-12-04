use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use coterm_voice::worker_process::{
    LIVE_VOICE_NDJSON_PROTOCOL_VERSION, LiveVoiceExitListener, LiveVoiceManagedProcess,
    LiveVoiceRuntimeManager, LiveVoiceRuntimeState, LivekitWorkerProcess,
    LivekitWorkerProcessConfig,
};
use coterm_voice::worker_protocol::{HealthState, LiveVoiceWorkerCommand, LiveVoiceWorkerEvent};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

fn fixture(name: &str, source: &str) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target")
        .join("voice-worker-tests")
        .join(Uuid::new_v4().to_string());
    std::fs::create_dir_all(&directory).expect("fixture directory");
    let path = directory.join(name);
    std::fs::write(&path, source).expect("worker fixture");
    path
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
    timeout(Duration::from_secs(2), async {
        while !condition() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition deadline");
}

#[tokio::test]
async fn worker_forwards_non_health_events_before_ready_and_accepts_commands() {
    let entry = fixture(
        "ready.mjs",
        r#"
const emit = (value) => process.stdout.write(JSON.stringify(value) + "\n");
emit({type:"final-utterance",voiceSessionId:"vs-e",text:"early",atMs:1});
emit({type:"health",state:"degraded",atMs:2,reasonCode:"connecting"});
emit({type:"health",state:"ready",atMs:3});
let buffered = "";
process.stdin.on("data", (chunk) => {
  buffered += chunk.toString("utf8");
  let newline;
  while ((newline = buffered.indexOf("\n")) >= 0) {
    const line = buffered.slice(0, newline);
    buffered = buffered.slice(newline + 1);
    const command = JSON.parse(line);
    if (command.type === "speak") emit({type:"model-utterance",voiceSessionId:command.voiceSessionId,text:command.text,atMs:4});
    if (command.type === "stop-speaking") emit({type:"user-speech-started",voiceSessionId:"vs-e",atMs:5});
    if (command.type === "shutdown") process.exit(0);
  }
});
"#,
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    let worker = LivekitWorkerProcess::new(LivekitWorkerProcessConfig::new(&entry), move |event| {
        captured.lock().expect("events").push(event)
    });
    assert_eq!(LIVE_VOICE_NDJSON_PROTOCOL_VERSION, 1);
    worker.start().await.expect("ready handshake");
    assert!(worker.health());
    assert!(
        worker
            .send(LiveVoiceWorkerCommand::Speak {
                voice_session_id: "vs-e".to_owned(),
                text: "reply".to_owned(),
            })
            .await
    );
    assert!(worker.send(LiveVoiceWorkerCommand::StopSpeaking).await);
    let for_wait = Arc::clone(&events);
    wait_for(move || for_wait.lock().expect("events").len() >= 5).await;
    let events = events.lock().expect("events").clone();
    assert!(matches!(
        &events[0],
        LiveVoiceWorkerEvent::FinalUtterance { text, .. } if text == "early"
    ));
    assert!(matches!(
        &events[1],
        LiveVoiceWorkerEvent::Health {
            state: HealthState::Degraded,
            ..
        }
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        LiveVoiceWorkerEvent::ModelUtterance { text, .. } if text == "reply"
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, LiveVoiceWorkerEvent::UserSpeechStarted { .. }))
    );
    worker.stop().await;
    assert!(!worker.health());
    assert!(!worker.send(LiveVoiceWorkerCommand::StopSpeaking).await);
}

#[tokio::test]
async fn worker_drops_malformed_unknown_and_raw_media_ndjson() {
    let entry = fixture(
        "validation.mjs",
        r#"
process.stdout.write("not-json\n");
process.stdout.write(JSON.stringify({type:"final-utterance",voiceSessionId:"vs",text:"bad",audioBase64:"AAAA",atMs:1}) + "\n");
process.stdout.write(" ".repeat(256 * 1024 + 10) + JSON.stringify({type:"model-utterance",voiceSessionId:"vs",text:"oversized-suffix",atMs:2}) + "\n");
process.stdout.write(JSON.stringify({type:"unknown",voiceSessionId:"vs",atMs:3}) + "\n");
process.stdout.write(JSON.stringify({type:"model-utterance",voiceSessionId:"vs",text:"safe",atMs:4}) + "\n");
process.stdout.write(JSON.stringify({type:"health",state:"ready",atMs:5}) + "\n");
process.stdin.on("data", () => {});
"#,
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    let worker = LivekitWorkerProcess::new(LivekitWorkerProcessConfig::new(&entry), move |event| {
        captured.lock().expect("events").push(event)
    });
    worker.start().await.expect("valid ready still works");
    let events = events.lock().expect("events").clone();
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        LiveVoiceWorkerEvent::ModelUtterance { .. }
    ));
    assert!(matches!(events[1], LiveVoiceWorkerEvent::Health { .. }));
    worker.stop().await;
}

#[tokio::test]
#[ignore = "requires npm run build:live-voice-sidecar"]
async fn production_bundle_emits_typed_degraded_health_through_the_native_process_owner() {
    let entry = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("out")
        .join("live-voice-sidecar.mjs");
    assert!(entry.is_file(), "build the production voice sidecar first");
    let mut config = LivekitWorkerProcessConfig::new(entry);
    config.startup_timeout = Duration::from_secs(5);
    for (key, value) in [
        ("COTERM_LIVEKIT_URL", "ws://127.0.0.1:7880"),
        ("COTERM_LIVEKIT_API_KEY", "test-api-key"),
        ("COTERM_LIVEKIT_API_SECRET", "test-api-secret"),
        ("COTERM_LIVEKIT_ROOM", "test-room"),
        ("COTERM_LIVEKIT_VOICE_SESSION_ID", "test-session"),
    ] {
        config.env.insert(key.to_owned(), value.to_owned());
    }
    // STT_URL is deliberately absent. The bundle must load the real native
    // engine, reject configuration before opening a room, and report the same
    // typed health event over NDJSON rather than dying at module evaluation.
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    let worker = LivekitWorkerProcess::new(config, move |event| {
        captured.lock().expect("events").push(event);
    });
    let reason = worker
        .start()
        .await
        .expect_err("missing STT config is not ready");
    assert!(reason.contains("exited after fork"));
    assert!(!worker.health());
    let events = events.lock().expect("events").clone();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        LiveVoiceWorkerEvent::Health {
            state: HealthState::Degraded,
            reason_code: Some(code),
            ..
        } if code == "worker-start-failed"
    ));
    worker.stop().await;
}

#[tokio::test]
async fn worker_rejects_early_exit_and_reports_post_ready_death_once() {
    let entry = fixture(
        "death.mjs",
        r#"
const mode = process.env.COTERM_TEST_MODE;
if (mode === "early") process.exit(7);
process.stdout.write(JSON.stringify({type:"health",state:"ready",atMs:1}) + "\n");
if (mode === "crash") setTimeout(() => process.exit(9), 40);
process.stdin.on("data", () => {});
"#,
    );
    let mut config = LivekitWorkerProcessConfig::new(&entry);
    config
        .env
        .insert("COTERM_TEST_MODE".to_owned(), "early".to_owned());
    let early = LivekitWorkerProcess::new(config, |_| {});
    let reason = early.start().await.expect_err("early exit is not ready");
    assert!(reason.contains("exited after fork"));
    assert!(!early.health());
    early.stop().await;

    let mut config = LivekitWorkerProcessConfig::new(&entry);
    config
        .env
        .insert("COTERM_TEST_MODE".to_owned(), "crash".to_owned());
    let worker = LivekitWorkerProcess::new(config, |_| {});
    worker.start().await.expect("ready before crash");
    let exits = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&exits);
    worker.on_exit(move |reason| {
        assert_eq!(reason, "Live Voice worker ended.");
        captured.fetch_add(1, Ordering::SeqCst);
    });
    let for_wait = Arc::clone(&exits);
    wait_for(move || for_wait.load(Ordering::SeqCst) == 1).await;
    assert!(!worker.health());
    worker.stop().await;
    assert_eq!(exits.load(Ordering::SeqCst), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn startup_timeout_kills_and_reaps_the_owned_child() {
    let entry = fixture("timeout.mjs", "setInterval(() => {}, 1000);\n");
    let pid_file = entry.with_extension("pid");
    let mut config = LivekitWorkerProcessConfig::new(&entry);
    config.startup_timeout = Duration::from_millis(80);
    config.stop_timeout = Duration::from_millis(80);
    config.env.insert(
        "COTERM_TEST_PID_FILE".to_owned(),
        pid_file.to_string_lossy().into_owned(),
    );
    let pid_entry = fixture(
        "timeout-with-pid.mjs",
        r#"
import { writeFileSync } from "node:fs";
writeFileSync(process.env.COTERM_TEST_PID_FILE, String(process.pid));
setInterval(() => {}, 1000);
"#,
    );
    config.worker_entry_path = pid_entry;
    let worker = LivekitWorkerProcess::new(config, |_| {});
    let reason = worker
        .start()
        .await
        .expect_err("startup has a hard deadline");
    assert!(reason.contains("failed to report ready within 80 ms"));
    assert!(!worker.health());
    let pid = std::fs::read_to_string(pid_file).expect("child pid");
    let proc = PathBuf::from(format!("/proc/{}", pid.trim()));
    wait_for(move || !proc.exists()).await;
}

#[derive(Default)]
struct FakeProcess {
    healthy: AtomicBool,
    fail_start: AtomicBool,
    stops: AtomicUsize,
    listener: Mutex<Option<LiveVoiceExitListener>>,
}

impl FakeProcess {
    fn crash(&self) {
        self.healthy.store(false, Ordering::SeqCst);
        if let Some(listener) = self.listener.lock().expect("listener").as_ref() {
            listener("worker crashed".to_owned());
        }
    }
}

#[async_trait]
impl LiveVoiceManagedProcess for FakeProcess {
    async fn start(&self) -> Result<(), String> {
        if self.fail_start.load(Ordering::SeqCst) {
            return Err("missing dependency".to_owned());
        }
        self.healthy.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn stop(&self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
        self.healthy.store(false, Ordering::SeqCst);
    }

    async fn health(&self) -> bool {
        self.healthy.load(Ordering::SeqCst)
    }

    fn on_exit(&self, listener: LiveVoiceExitListener) -> Option<u64> {
        *self.listener.lock().expect("listener") = Some(listener);
        Some(1)
    }

    fn remove_exit_listener(&self, _id: u64) {
        *self.listener.lock().expect("listener") = None;
    }
}

#[tokio::test]
async fn runtime_contains_worker_crash_and_stops_both_processes() {
    let server = Arc::new(FakeProcess::default());
    let worker = Arc::new(FakeProcess::default());
    let changes = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&changes);
    let manager = LiveVoiceRuntimeManager::new(
        server.clone(),
        worker.clone(),
        Some(Arc::new(move |state, reason| {
            captured.lock().expect("changes").push((state, reason));
        })),
    );
    assert_eq!(manager.start().await, LiveVoiceRuntimeState::Ready);
    worker.crash();
    assert_eq!(manager.state(), LiveVoiceRuntimeState::Degraded);
    let changes = changes.lock().expect("changes").clone();
    assert!(changes.contains(&(
        LiveVoiceRuntimeState::Degraded,
        Some("worker crashed".to_owned())
    )));
    manager.stop().await;
    assert_eq!(manager.state(), LiveVoiceRuntimeState::Stopped);
    assert_eq!(server.stops.load(Ordering::SeqCst), 1);
    assert_eq!(worker.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn runtime_startup_failure_is_contained() {
    let server = Arc::new(FakeProcess::default());
    let worker = Arc::new(FakeProcess::default());
    worker.fail_start.store(true, Ordering::SeqCst);
    let manager = LiveVoiceRuntimeManager::new(server.clone(), worker.clone(), None);
    assert_eq!(manager.start().await, LiveVoiceRuntimeState::Degraded);
    manager.stop().await;
    assert_eq!(server.stops.load(Ordering::SeqCst), 1);
    assert_eq!(worker.stops.load(Ordering::SeqCst), 1);
}
