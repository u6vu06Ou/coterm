use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use coterm_browser::{
    BrowserActionErrorCode, BrowserActionTransport, BrowserApprovalService,
    BrowserRuntimeTransport, BrowserSecretVault, BrowserSidecarConfig, BrowserSidecarProcess,
    BrowserSidecarResources, NativeBrowserSidecarHost, find_browser_action,
};
use serde_json::{Value, json};
use uuid::Uuid;

struct FixtureDirectory(PathBuf);

impl FixtureDirectory {
    fn new() -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../target/coterm-browser-sidecar-tests")
            .join(format!("node sidecar {}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn script(&self, name: &str, source: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, source).unwrap();
        path
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for FixtureDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn config(script: &Path) -> BrowserSidecarConfig {
    BrowserSidecarConfig::new("node", script)
        .with_working_directory(script.parent().unwrap())
        .with_shutdown_timeout(Duration::from_millis(500))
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

fn response_future(
    process: &BrowserSidecarProcess,
) -> impl Future<Output = Result<Value, coterm_browser::BrowserServiceError>> + '_ {
    process.execute(
        find_browser_action("listSessions", BrowserActionTransport::Http).unwrap(),
        json!({"fixture": "中文🙂"}),
    )
}

#[tokio::test]
async fn real_node_sidecar_executes_with_sanitized_environment_and_graceful_shutdown() {
    let fixture = FixtureDirectory::new();
    let exit_marker = fixture.path("stdin closed.txt");
    let script = fixture.script(
        "typed sidecar.mjs",
        r#"
import fs from "node:fs";
let pending = "";
process.stdin.on("data", (chunk) => {
  pending += chunk.toString("utf8");
  let newline;
  while ((newline = pending.indexOf("\n")) >= 0) {
    const line = pending.slice(0, newline);
    pending = pending.slice(newline + 1);
    const request = JSON.parse(line);
    const result = {
      action: request.action,
      input: request.input,
      secretAbsent: process.env.COTERM_BROWSER_TEST_SECRET === undefined,
      nodeOptionsAbsent: process.env.NODE_OPTIONS === undefined,
      nodePathAbsent: process.env.NODE_PATH === undefined,
    };
    process.stdout.write(JSON.stringify({ id: request.id, ok: true, result }) + "\n");
  }
});
process.stdin.on("end", () => {
  fs.writeFileSync(process.env.FIXTURE_EXIT_FILE, "closed", "utf8");
  process.exit(0);
});
"#,
    );
    let environment = vec![
        ("PATH".to_owned(), std::env::var("PATH").unwrap_or_default()),
        (
            "FIXTURE_EXIT_FILE".to_owned(),
            exit_marker.to_string_lossy().into_owned(),
        ),
        (
            "COTERM_BROWSER_TEST_SECRET".to_owned(),
            "do-not-forward".to_owned(),
        ),
        (
            "NODE_OPTIONS".to_owned(),
            "--require /definitely/not/allowed.cjs".to_owned(),
        ),
        ("NODE_PATH".to_owned(), "/definitely/not/allowed".to_owned()),
    ];
    #[cfg(windows)]
    let environment = with_windows_node_environment(environment);
    let process = BrowserSidecarProcess::spawn(config(&script).with_environment(environment))
        .await
        .unwrap();

    let result = response_future(&process).await.unwrap();
    assert_eq!(result["action"], "session.list");
    assert_eq!(result["input"]["fixture"], "中文🙂");
    assert_eq!(result["secretAbsent"], true);
    assert_eq!(result["nodeOptionsAbsent"], true);
    assert_eq!(result["nodePathAbsent"], true);
    let second = response_future(&process).await.unwrap();
    assert_eq!(second["action"], "session.list");
    assert!(process.id().is_some());

    let shutdown = process.shutdown().await;
    assert_eq!(shutdown.exit_code, Some(0));
    assert!(!shutdown.forced);
    assert_eq!(fs::read_to_string(exit_marker).unwrap(), "closed");
}

#[tokio::test]
async fn real_node_sidecar_uses_native_approval_and_non_consuming_secret_callbacks() {
    let fixture = FixtureDirectory::new();
    let script = fixture.script(
        "callback sidecar.mjs",
        r#"
import { randomUUID } from "node:crypto";
let execute;
let approvalId;
let pending = "";
const send = (message) => process.stdout.write(JSON.stringify(message) + "\n");
process.stdin.on("data", (chunk) => {
  pending += chunk.toString("utf8");
  let newline;
  while ((newline = pending.indexOf("\n")) >= 0) {
    const message = JSON.parse(pending.slice(0, newline));
    pending = pending.slice(newline + 1);
    if (message.op === "execute") {
      execute = message;
      approvalId = randomUUID();
      send({
        protocol: 2, op: "host.callback", id: approvalId, callId: execute.id,
        kind: "approval", input: {
          action: "fill", level: 3, sessionId: "session-1", pageId: "page-1",
          origin: "https://example.com", locatorStrategy: "css",
        },
      });
    } else if (message.op === "host.callback.result" && message.id === approvalId) {
      if (message.result.approved !== true || message.result.sessionGranted !== false) process.exit(11);
      send({
        protocol: 2, op: "host.callback", id: randomUUID(), callId: execute.id,
        kind: "secretResolve", input: { secretRef: execute.input.secretRef },
      });
    } else if (message.op === "host.callback.result") {
      if (message.result !== "resolved-inside-fixture") process.exit(12);
      send({ id: execute.id, ok: true, result: { filled: true } });
    }
  }
});
process.stdin.on("end", () => process.exit(0));
"#,
    );
    let vault = Arc::new(BrowserSecretVault::new());
    let reference = vault.issue_default("resolved-inside-fixture");
    let approvals = BrowserApprovalService::new().with_prompt(|_| async { true });
    let host = Arc::new(NativeBrowserSidecarHost::new(approvals, vault.clone()));
    let process = BrowserSidecarProcess::spawn(config(&script).with_host(host))
        .await
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        process.execute(
            find_browser_action("fill", BrowserActionTransport::Http).unwrap(),
            json!({
                "pageId": "page-1",
                "target": {"strategy": "css", "selector": "input"},
                "secretRef": reference,
            }),
        ),
    )
    .await
    .expect("callback fixture must not deadlock");
    let shutdown = process.shutdown().await;
    let result = result.unwrap_or_else(|error| {
        panic!(
            "callback fixture failed: {error:?}; stderr: {}",
            shutdown.stderr_tail
        )
    });
    assert_eq!(result, json!({"filled": true}));
    assert_eq!(
        vault.resolve(&reference).unwrap(),
        "resolved-inside-fixture"
    );
    assert_eq!(shutdown.exit_code, Some(0));
    assert!(!shutdown.forced);
}

#[tokio::test]
async fn hung_node_sidecar_is_killed_after_the_shutdown_deadline() {
    let fixture = FixtureDirectory::new();
    let script = fixture.script(
        "hung.mjs",
        r#"
process.stdin.once("data", () => {});
setInterval(() => {}, 1000);
"#,
    );
    let process = BrowserSidecarProcess::spawn(config(&script)).await.unwrap();
    let timed_out =
        tokio::time::timeout(Duration::from_millis(25), response_future(&process)).await;
    assert!(timed_out.is_err(), "fixture must hold the request open");

    let shutdown = process.shutdown().await;
    assert!(shutdown.forced);
    assert_ne!(shutdown.exit_code, Some(0));
}

#[tokio::test]
async fn crashed_sidecar_reports_typed_error_and_bounded_redacted_stderr() {
    let fixture = FixtureDirectory::new();
    let script = fixture.script(
        "crash.mjs",
        r#"
process.stdin.once("data", () => {
  process.stderr.write("Authorization: Bearer fixture-secret-do-not-return\n");
  process.stderr.write("x".repeat(20_000));
  process.exit(17);
});
"#,
    );
    let process = BrowserSidecarProcess::spawn(config(&script)).await.unwrap();
    let error = response_future(&process).await.unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::BrowserCrashed);

    let shutdown = process.shutdown().await;
    assert_eq!(shutdown.exit_code, Some(17));
    assert!(
        !shutdown
            .stderr_tail
            .contains("fixture-secret-do-not-return")
    );
    assert!(shutdown.stderr_tail.encode_utf16().count() <= 8_192);
}

#[tokio::test]
async fn missing_sidecar_resources_fail_closed_without_leaking_host_paths() {
    let fixture = FixtureDirectory::new();
    let missing_script = fixture.path("missing script.mjs");
    let error = BrowserSidecarProcess::spawn(config(&missing_script))
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::NotEnabled);
    assert!(!error.message.contains("missing script.mjs"));

    let script = fixture.script("present.mjs", "setInterval(() => {}, 1000);\n");
    let error =
        BrowserSidecarProcess::spawn(BrowserSidecarConfig::new(fixture.path("not-node"), &script))
            .await
            .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::NotEnabled);
    assert!(!error.message.contains("not-node"));
}

#[tokio::test]
#[ignore = "requires `npm run build:browser-sidecar` to create out/browser-sidecar.mjs"]
async fn production_bundle_uses_original_registry_without_launching_chromium() {
    let fixture = FixtureDirectory::new();
    let resources = BrowserSidecarResources::development(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."),
    );
    assert!(
        resources.script_path().is_file(),
        "run `npm run build:browser-sidecar` before this integration test"
    );
    let user_data = fixture.path("user data 中文🙂");
    let process =
        BrowserSidecarProcess::spawn(resources.config("node").unwrap().with_environment([
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("HOME", fixture.0.to_string_lossy().into_owned()),
            (
                "COTERM_BROWSER_USER_DATA_DIR",
                user_data.to_string_lossy().into_owned(),
            ),
            (
                "COTERM_BROWSER_WORKSPACE_ROOT",
                fixture.0.to_string_lossy().into_owned(),
            ),
        ]))
        .await
        .unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(10),
        process.execute(
            find_browser_action("listSessions", BrowserActionTransport::Http).unwrap(),
            json!({}),
        ),
    )
    .await
    .expect("production sidecar must answer before the test deadline")
    .unwrap();
    assert_eq!(result, json!([]));
    let shutdown = tokio::time::timeout(Duration::from_secs(10), process.shutdown())
        .await
        .expect("production sidecar must shut down before the test deadline");
    assert_eq!(shutdown.exit_code, Some(0));
    assert!(!shutdown.forced);
}
