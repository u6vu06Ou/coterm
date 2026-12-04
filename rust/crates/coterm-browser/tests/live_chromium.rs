//! Opt-in acceptance through the production Rust-owned sidecar and real Chromium.
//!
//! Run after `npm run build:browser-sidecar` with PLAYWRIGHT_BROWSERS_PATH set
//! to an isolated Playwright installation. The loopback server is deliberately
//! enabled by the same trusted host policy provider used by production; action
//! input cannot override it.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use coterm_browser::{
    BrowserActionErrorCode, BrowserActionTransport, BrowserApprovalRequest, BrowserApprovalService,
    BrowserArtifactSaved, BrowserArtifactStore, BrowserDispatcher, BrowserFeatureGates,
    BrowserRuntime, BrowserRuntimePolicy, BrowserRuntimeTransport, BrowserServiceError,
    BrowserSidecarResources, NativeBrowserArtifactHost,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use uuid::Uuid;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../target/coterm-browser-live-tests")
            .join(Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct FixtureServer {
    base_url: String,
    task: JoinHandle<()>,
}

impl FixtureServer {
    async fn start() -> Self {
        let mut listener = None;
        for port in 18_000..=18_999 {
            if let Ok(candidate) = TcpListener::bind(("127.0.0.1", port)).await {
                listener = Some(candidate);
                break;
            }
        }
        let listener = listener.expect("a loopback fixture port in 18000..=18999 must be free");
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(serve(stream));
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            task,
        }
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(mut stream: TcpStream) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    while request.len() < 16_384 && !request.windows(4).any(|part| part == b"\r\n\r\n") {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }
    let request = String::from_utf8_lossy(&request);
    let path = request
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");
    let (body, status) = match path {
        "/" => (PAGE, "200 OK"),
        "/next" => (NEXT_PAGE, "200 OK"),
        _ => ("not found", "404 Not Found"),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

const PAGE: &str = r#"<!doctype html><html><head><title>Native Chromium fixture</title></head><body>
<h1>coterm native browser live acceptance</h1>
<button id="advance">Advance</button><span id="state">before</span>
<label>Password <input id="password" type="password" aria-label="Password" /></label>
<a href="/next">Next document</a>
<script>
document.getElementById("advance").addEventListener("click", () => {
  document.getElementById("state").textContent = "after-native-click";
});
</script>
</body></html>"#;
const NEXT_PAGE: &str = "<!doctype html><html><head><title>Next native document</title></head><body><p>linked native result</p></body></html>";

async fn dispatch(
    dispatcher: &BrowserDispatcher,
    action: &str,
    input: Value,
) -> Result<Value, BrowserServiceError> {
    dispatcher
        .dispatch(action, input, BrowserActionTransport::Http)
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an isolated Chromium and the generated production sidecar"]
async fn production_sidecar_p0_p1_artifacts_secrets_and_active_shutdown() {
    tokio::time::timeout(Duration::from_secs(90), run_live_acceptance())
        .await
        .expect("production Chromium acceptance exceeded its 90-second deadline");
}

#[cfg(target_os = "linux")]
fn descendant_processes() -> Vec<u32> {
    use std::collections::{HashSet, VecDeque};

    let mut pending = VecDeque::from([std::process::id()]);
    let mut visited = HashSet::new();
    let mut descendants = Vec::new();
    while let Some(parent) = pending.pop_front() {
        if !visited.insert(parent) {
            continue;
        }
        let tasks = match fs::read_dir(if parent == std::process::id() {
            "/proc/self/task".to_owned()
        } else {
            format!("/proc/{parent}/task")
        }) {
            Ok(tasks) => tasks,
            Err(_) => continue,
        };
        for task in tasks.flatten() {
            let Ok(children) = fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in children
                .split_whitespace()
                .filter_map(|pid| pid.parse().ok())
            {
                pending.push_back(child);
                descendants.push(child);
            }
        }
    }
    descendants
}

#[cfg(target_os = "linux")]
fn kill_owned_chromium(browser_root: &Path) {
    use std::process::Command;

    let browser = descendant_processes().into_iter().find(|pid| {
        let Ok(executable) = fs::read_link(format!("/proc/{pid}/exe")) else {
            return false;
        };
        if !executable.starts_with(browser_root)
            || !executable
                .file_name()
                .is_some_and(|name| name == "chrome" || name == "chrome-headless-shell")
        {
            return false;
        }
        let Ok(command) = fs::read(format!("/proc/{pid}/cmdline")) else {
            return false;
        };
        !command.windows(7).any(|part| part == b"--type=")
    });
    let browser = browser.expect("the acceptance sidecar must own a root Chromium process");
    let status = Command::new("/bin/kill")
        .arg("-KILL")
        .arg(browser.to_string())
        .status()
        .expect("run the fixed kill executable without a shell");
    assert!(status.success(), "terminate only Chromium PID {browser}");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an isolated Chromium and the generated production sidecar"]
async fn production_chromium_crash_is_typed_closable_and_replaceable() {
    tokio::time::timeout(Duration::from_secs(90), run_chromium_crash_acceptance())
        .await
        .expect("production Chromium crash acceptance exceeded its 90-second deadline");
}

#[cfg(target_os = "linux")]
async fn run_chromium_crash_acceptance() {
    let browser_root = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .expect("set PLAYWRIGHT_BROWSERS_PATH to an absolute, isolated browser installation");
    let fixture = Fixture::new();
    let user_data = fixture.0.join("crash recovery 中文🙂");
    fs::create_dir_all(&user_data).unwrap();
    let resources = BrowserSidecarResources::development(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."),
    );
    let config = resources
        .config("node")
        .unwrap()
        .with_environment(std::env::vars().chain([
            (
                "COTERM_BROWSER_USER_DATA_DIR".to_owned(),
                user_data.to_string_lossy().into_owned(),
            ),
            ("COTERM_BROWSER_ALLOW_PRIVATE".to_owned(), "0".to_owned()),
            (
                "COTERM_BROWSER_ALLOW_HOSTS".to_owned(),
                "127.0.0.1:1".to_owned(),
            ),
            ("COTERM_BROWSER_PORT".to_owned(), "0".to_owned()),
        ]))
        .with_shutdown_timeout(Duration::from_secs(5));
    let store = Arc::new(BrowserArtifactStore::new(&user_data));
    let runtime = Arc::new(BrowserRuntime::new(
        config,
        store,
        BrowserApprovalService::new(),
    ));
    let dispatcher =
        BrowserDispatcher::new(runtime.clone()).with_feature_gates(BrowserFeatureGates {
            runtime_enabled: true,
            p0: true,
            p1: true,
        });
    let session = dispatch(
        &dispatcher,
        "createSession",
        json!({"mode": "headless", "persistent": false}),
    )
    .await
    .unwrap();
    let session_id = session["id"].as_str().unwrap().to_owned();

    kill_owned_chromium(&browser_root);

    let mut crashed = false;
    for _ in 0..100 {
        let sessions = dispatch(&dispatcher, "listSessions", json!({}))
            .await
            .unwrap();
        if sessions
            .as_array()
            .unwrap()
            .iter()
            .any(|session| session["id"] == session_id && session["status"] == "crashed")
        {
            crashed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        crashed,
        "the public session list must expose the real crash"
    );
    let error = dispatch(&dispatcher, "listPages", json!({"sessionId": session_id}))
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::BrowserCrashed);
    assert_eq!(error.message, "Browser sidecar action failed.");
    dispatch(
        &dispatcher,
        "closeSession",
        json!({"sessionId": session_id}),
    )
    .await
    .unwrap();
    let sessions = dispatch(&dispatcher, "listSessions", json!({}))
        .await
        .unwrap();
    assert_eq!(sessions.as_array().unwrap(), &Vec::<Value>::new());

    let replacement = dispatch(
        &dispatcher,
        "createSession",
        json!({"mode": "headless", "persistent": false}),
    )
    .await
    .unwrap();
    assert_eq!(replacement["status"], "ready");
    assert_ne!(replacement["id"], session_id);
    dispatch(
        &dispatcher,
        "closeSession",
        json!({"sessionId": replacement["id"]}),
    )
    .await
    .unwrap();
    let shutdown = runtime.shutdown().await.unwrap();
    assert_eq!(shutdown.exit_code, Some(0));
    assert!(!shutdown.forced);
}

async fn run_live_acceptance() {
    assert!(
        std::env::var_os("PLAYWRIGHT_BROWSERS_PATH")
            .is_some_and(|path| PathBuf::from(path).is_absolute()),
        "set PLAYWRIGHT_BROWSERS_PATH to an absolute, isolated browser installation"
    );
    let fixture = Fixture::new();
    let server = FixtureServer::start().await;
    let user_data = fixture.0.join("user data 中文🙂");
    fs::create_dir_all(&user_data).unwrap();
    let resources = BrowserSidecarResources::development(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."),
    );
    assert!(
        resources.script_path().is_file(),
        "run `npm run build:browser-sidecar` before the live Chromium test"
    );
    let config = resources
        .config("node")
        .unwrap()
        .with_environment(std::env::vars().chain([
            (
                "COTERM_BROWSER_USER_DATA_DIR".to_owned(),
                user_data.to_string_lossy().into_owned(),
            ),
            (
                "COTERM_BROWSER_WORKSPACE_ROOT".to_owned(),
                user_data.to_string_lossy().into_owned(),
            ),
            ("COTERM_BROWSER_ALLOW_PRIVATE".to_owned(), "0".to_owned()),
            (
                "COTERM_BROWSER_ALLOW_HOSTS".to_owned(),
                format!("127.0.0.1:{}", server.base_url.rsplit(':').next().unwrap()),
            ),
            ("COTERM_BROWSER_PORT".to_owned(), "0".to_owned()),
        ]))
        .with_shutdown_timeout(Duration::from_secs(5));
    let requests = Arc::new(Mutex::new(Vec::<BrowserApprovalRequest>::new()));
    let approvals = BrowserApprovalService::new().with_prompt({
        let requests = Arc::clone(&requests);
        move |request| {
            requests.lock().unwrap().push(request);
            async { true }
        }
    });
    let store = Arc::new(BrowserArtifactStore::new(&user_data));
    let artifact_events = Arc::new(Mutex::new(Vec::<BrowserArtifactSaved>::new()));
    let artifacts = Arc::new(
        NativeBrowserArtifactHost::new(store, vec![user_data.clone()], None)
            .with_artifact_saved_listener(Arc::new({
                let artifact_events = Arc::clone(&artifact_events);
                move |artifact| artifact_events.lock().unwrap().push(artifact)
            })),
    );
    let policy: Arc<dyn Fn() -> BrowserRuntimePolicy + Send + Sync> = Arc::new({
        let allow_host = format!("127.0.0.1:{}", server.base_url.rsplit(':').next().unwrap());
        move || BrowserRuntimePolicy {
            allow_private_network: false,
            allow_hosts: vec![allow_host.clone()],
            ..BrowserRuntimePolicy::default()
        }
    });
    let runtime = Arc::new(BrowserRuntime::with_artifact_host_factory_and_policy(
        approvals,
        artifacts,
        policy,
        move || Ok(config.clone()),
    ));
    let dispatcher =
        BrowserDispatcher::new(runtime.clone()).with_feature_gates(BrowserFeatureGates {
            runtime_enabled: true,
            p0: true,
            p1: true,
        });

    let runtime_disabled = BrowserDispatcher::new(runtime.clone());
    let error = dispatch(
        &runtime_disabled,
        "click",
        json!({"pageId": Uuid::new_v4(), "target": {"strategy": "css", "selector": "#advance"}}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::PolicyDenied);
    let p1_disabled =
        BrowserDispatcher::new(runtime.clone()).with_feature_gates(BrowserFeatureGates {
            runtime_enabled: true,
            p0: true,
            p1: false,
        });
    let error = dispatch(
        &p1_disabled,
        "assert",
        json!({"pageId": Uuid::new_v4(), "kind": "text", "text": "must not run"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::PolicyDenied);

    // Host allowHosts permits only this approved fixture, not arbitrary private network access.
    let outside = dispatch(
        &dispatcher,
        "fetchToMarkdown",
        json!({"url": "http://127.0.0.1:1", "maxChars": 100}),
    )
    .await
    .unwrap_err();
    assert_eq!(outside.code, BrowserActionErrorCode::PolicyDenied);

    let session = dispatch(
        &dispatcher,
        "createSession",
        json!({"mode": "headless", "persistent": false}),
    )
    .await
    .unwrap();
    let session_id = session["id"].as_str().unwrap().to_owned();
    let page_id = session["pages"][0]["id"].as_str().unwrap().to_owned();
    dispatch(
        &dispatcher,
        "navigate",
        json!({"pageId": page_id, "url": format!("{}/", server.base_url)}),
    )
    .await
    .unwrap();
    dispatch(
        &dispatcher,
        "click",
        json!({
            "pageId": page_id,
            "target": {"strategy": "css", "selector": "#advance"},
            "returnSnapshot": false,
        }),
    )
    .await
    .unwrap();
    let clicked = dispatch(
        &dispatcher,
        "assert",
        json!({"pageId": page_id, "kind": "text", "text": "after-native-click"}),
    )
    .await
    .unwrap();
    assert_eq!(clicked["passed"], true);

    let secret = runtime
        .secrets()
        .issue_default("native-live-secret-never-print");
    let filled = dispatch(
        &dispatcher,
        "batchFill",
        json!({
            "pageId": page_id,
            "fields": [{
                "target": {"strategy": "css", "selector": "#password"},
                "secretRef": secret,
            }],
        }),
    )
    .await
    .unwrap();
    assert_eq!(filled["ok"], true);
    assert!(!filled.to_string().contains("native-live-secret"));
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.action == "fill" && request.level == 3)
    );
    let secret_value = dispatch(
        &dispatcher,
        "assert",
        json!({
            "pageId": page_id,
            "kind": "value",
            "target": {"strategy": "css", "selector": "#password"},
            "expected": "native-live-secret-never-print",
        }),
    )
    .await
    .unwrap();
    assert_eq!(secret_value["passed"], true);
    let replay = dispatch(
        &dispatcher,
        "batchFill",
        json!({
            "pageId": page_id,
            "fields": [{
                "target": {"strategy": "css", "selector": "#password"},
                "secretRef": secret,
            }],
        }),
    )
    .await
    .unwrap();
    assert_eq!(replay["ok"], false);
    assert_eq!(replay["fields"][0]["code"], "secret_unavailable");

    let extracted = dispatch(
        &dispatcher,
        "saveExtraction",
        json!({"pageId": page_id, "format": "markdown"}),
    )
    .await
    .unwrap()
    .as_str()
    .unwrap()
    .to_owned();
    assert!(Path::new(&extracted).starts_with(&user_data));
    let markdown = fs::read_to_string(&extracted).unwrap();
    assert!(markdown.contains("coterm native browser live acceptance"));
    let indexed = dispatch(
        &dispatcher,
        "searchIndex",
        json!({"query": "native browser live", "limit": 10}),
    )
    .await
    .unwrap();
    assert!(indexed.as_array().is_some_and(|rows| !rows.is_empty()));

    let screenshot = dispatch(
        &dispatcher,
        "screenshot",
        json!({"pageId": page_id, "artifactOnly": false, "format": "png"}),
    )
    .await
    .unwrap();
    assert!(
        screenshot
            .as_str()
            .is_some_and(|url| url.starts_with("data:image/png;base64,"))
    );
    let screenshot_path = {
        let events = artifact_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        PathBuf::from(&events[0].path)
    };
    assert!(screenshot_path.starts_with(&user_data));
    assert!(fs::metadata(&screenshot_path).unwrap().len() > 0);

    if let Ok(directory) = std::env::var("COTERM_BROWSER_LIVE_EVIDENCE_DIR") {
        let directory = PathBuf::from(directory);
        fs::create_dir_all(&directory).unwrap();
        fs::copy(screenshot_path, directory.join("p8-native-chromium.png")).unwrap();
        fs::copy(extracted, directory.join("p8-native-chromium.md")).unwrap();
    }

    let sessions = dispatch(&dispatcher, "listSessions", json!({}))
        .await
        .unwrap();
    assert_eq!(sessions.as_array().unwrap().len(), 1);
    assert_eq!(sessions[0]["id"], session_id);
    // Leave Chromium active: BrowserRuntime must drain, close Node, dispose Chromium,
    // close the native index, and clear in-memory secret/session state.
    let shutdown = runtime.shutdown().await.unwrap();
    assert_eq!(shutdown.exit_code, Some(0));
    assert!(!shutdown.forced);
    let closed = runtime
        .execute(
            coterm_browser::find_browser_action("listSessions", BrowserActionTransport::Http)
                .unwrap(),
            json!({}),
        )
        .await
        .unwrap_err();
    assert_eq!(closed.code, BrowserActionErrorCode::BrowserCrashed);
    assert_eq!(
        runtime.secrets().resolve(&secret).unwrap_err().code,
        BrowserActionErrorCode::SecretUnavailable
    );
    assert!(runtime.shutdown().await.is_none());
}
