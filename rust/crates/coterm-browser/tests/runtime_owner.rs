use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use coterm_browser::{
    BrowserActionErrorCode, BrowserActionTransport, BrowserApprovalService, BrowserArtifactStore,
    BrowserRuntime, BrowserRuntimeTransport, BrowserSidecarConfig, find_browser_action,
};
use serde_json::json;
use uuid::Uuid;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../target/coterm-browser-runtime-tests")
            .join(Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn script(&self) -> PathBuf {
        let path = self.0.join("sidecar.mjs");
        fs::write(
            &path,
            r#"
import fs from "node:fs";
let pending = "";
process.stdin.on("data", (chunk) => {
  pending += chunk.toString("utf8");
  let newline;
  while ((newline = pending.indexOf("\n")) >= 0) {
    const request = JSON.parse(pending.slice(0, newline));
    pending = pending.slice(newline + 1);
    const result = { pid: process.pid };
    fs.writeFileSync(process.env.FIXTURE_SPAWN_FILE, String(process.pid), "utf8");
    process.stdout.write(JSON.stringify({ id: request.id, ok: true, result }) + "\n");
  }
});
process.stdin.on("end", () => {
  fs.writeFileSync(process.env.FIXTURE_EXIT_FILE, "closed", "utf8");
  process.exit(0);
});
"#,
        )
        .unwrap();
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn config(fixture: &Fixture) -> BrowserSidecarConfig {
    let script = fixture.script();
    let environment = vec![
        ("PATH".to_owned(), std::env::var("PATH").unwrap_or_default()),
        (
            "FIXTURE_SPAWN_FILE".to_owned(),
            fixture.0.join("spawned.txt").to_string_lossy().into_owned(),
        ),
        (
            "FIXTURE_EXIT_FILE".to_owned(),
            fixture.0.join("closed.txt").to_string_lossy().into_owned(),
        ),
    ];
    #[cfg(windows)]
    let environment = with_windows_node_environment(environment);
    BrowserSidecarConfig::new("node", &script)
        .with_working_directory(script.parent().unwrap())
        .with_environment(environment)
        .with_shutdown_timeout(Duration::from_secs(1))
}

#[cfg(windows)]
fn with_windows_node_environment(mut environment: Vec<(String, String)>) -> Vec<(String, String)> {
    for key in ["SystemRoot", "ComSpec", "PATHEXT", "TEMP", "TMP"] {
        if let Ok(value) = std::env::var(key) {
            environment.push((key.to_owned(), value));
        }
    }
    environment
}

#[tokio::test]
async fn owner_is_lazy_reuses_one_process_and_shutdown_is_terminal() {
    let fixture = Fixture::new();
    let store = Arc::new(BrowserArtifactStore::new(fixture.0.join("data")));
    let runtime = Arc::new(BrowserRuntime::new(
        config(&fixture),
        store,
        BrowserApprovalService::new(),
    ));
    let secret = runtime.secrets().issue_default("owned-only-in-host");
    runtime.approvals().grant_session("session-owned");

    assert!(!fixture.0.join("spawned.txt").exists());
    let action = find_browser_action("listSessions", BrowserActionTransport::Http).unwrap();
    let first = runtime.execute(action, json!({})).await.unwrap();
    let second = runtime.execute(action, json!({})).await.unwrap();
    assert_eq!(first, second);
    assert!(first["pid"].as_u64().is_some());

    let shutdown = runtime.shutdown().await.unwrap();
    assert_eq!(shutdown.exit_code, Some(0));
    assert!(!shutdown.forced);
    assert_eq!(
        fs::read_to_string(fixture.0.join("closed.txt")).unwrap(),
        "closed"
    );
    assert_eq!(
        runtime.approvals().granted_session_ids(),
        Vec::<String>::new()
    );
    assert_eq!(
        runtime.secrets().resolve(&secret).unwrap_err().code,
        BrowserActionErrorCode::SecretUnavailable
    );
    assert!(runtime.shutdown().await.is_none());

    let error = runtime.execute(action, json!({})).await.unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::BrowserCrashed);
    assert_eq!(
        fs::read_to_string(fixture.0.join("spawned.txt")).unwrap(),
        first["pid"].as_u64().unwrap().to_string()
    );
}

#[tokio::test]
async fn config_factory_is_deferred_and_runs_once_for_the_first_action() {
    let fixture = Fixture::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = Arc::new(BrowserRuntime::with_artifact_host_factory(
        BrowserApprovalService::new(),
        Arc::new(coterm_browser::NativeBrowserArtifactHost::new(
            Arc::new(BrowserArtifactStore::new(fixture.0.join("data"))),
            Vec::new(),
            None,
        )),
        {
            let calls = Arc::clone(&calls);
            let config = config(&fixture);
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(config.clone())
            }
        },
    ));
    let action = find_browser_action("listSessions", BrowserActionTransport::Http).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    runtime.execute(action, json!({})).await.unwrap();
    runtime.execute(action, json!({})).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_config_factory_can_be_retried_without_a_process() {
    let fixture = Fixture::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = BrowserRuntime::with_artifact_host_factory(
        BrowserApprovalService::new(),
        Arc::new(coterm_browser::NativeBrowserArtifactHost::new(
            Arc::new(BrowserArtifactStore::new(fixture.0.join("data"))),
            Vec::new(),
            None,
        )),
        {
            let calls = Arc::clone(&calls);
            let config = config(&fixture);
            move || {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(coterm_browser::BrowserServiceError::new(
                        coterm_browser::BrowserActionErrorCode::NotEnabled,
                        "Browser resources are not ready.",
                    ))
                } else {
                    Ok(config.clone())
                }
            }
        },
    );
    let action = find_browser_action("listSessions", BrowserActionTransport::Http).unwrap();
    assert!(runtime.execute(action, json!({})).await.is_err());
    assert!(!fixture.0.join("spawned.txt").exists());
    runtime.execute(action, json!({})).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_without_first_action_never_spawns_sidecar() {
    let fixture = Fixture::new();
    let runtime = Arc::new(BrowserRuntime::new(
        config(&fixture),
        Arc::new(BrowserArtifactStore::new(fixture.0.join("data"))),
        BrowserApprovalService::new(),
    ));
    runtime.secrets().issue_default("clear-without-process");

    assert!(runtime.shutdown().await.is_none());
    assert!(!fixture.0.join("spawned.txt").exists());
    assert!(!fixture.0.join("closed.txt").exists());
}
