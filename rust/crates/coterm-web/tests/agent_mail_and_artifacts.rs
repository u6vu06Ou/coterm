use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use coterm_contracts::dto::PtyState;
use coterm_core::{AgentMailbox, MailboxBindings, MailboxTerminalContext, SessionWaitCoordinator};
#[cfg(target_os = "linux")]
use coterm_web::server::start_web_server;
use coterm_web::server::{
    AccessError, AccessIdentity, AccessRequest, AccessVerifier, WebOperationError,
    WebOperationOutcome, WebOperations, WebServerOptions, web_router,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

struct RejectAccess(Arc<AtomicUsize>);

#[async_trait]
impl AccessVerifier for RejectAccess {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(AccessError::AuthenticationRequired)
    }
}

struct AllowAccess;

#[async_trait]
impl AccessVerifier for AllowAccess {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        Ok(AccessIdentity::new("voice-contract@example.invalid"))
    }
}

struct NoOperations;

#[async_trait]
impl WebOperations for NoOperations {
    async fn call(
        &self,
        _method: &str,
        _args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        Ok(WebOperationOutcome::Unavailable)
    }
}

struct Bindings {
    states: Mutex<std::collections::HashMap<String, PtyState>>,
    writes: Mutex<Vec<(String, String)>>,
    screens: Mutex<std::collections::HashMap<String, String>>,
    assignments: Mutex<Vec<(String, String, String)>>,
}

impl MailboxBindings for Bindings {
    fn get_state(&self, terminal_id: &str) -> Option<PtyState> {
        self.states.lock().unwrap().get(terminal_id).copied()
    }

    fn get_context(&self, _terminal_id: &str) -> Option<MailboxTerminalContext> {
        None
    }

    fn screen_text(&self, terminal_id: &str) -> Option<String> {
        self.screens
            .lock()
            .unwrap()
            .get(terminal_id)
            .cloned()
            .or_else(|| Some(format!("visible screen for {terminal_id}")))
    }

    fn assign_agent(
        &self,
        terminal_id: &str,
        agent_profile: &str,
        handle: &str,
    ) -> Result<(), String> {
        self.assignments.lock().unwrap().push((
            terminal_id.to_owned(),
            agent_profile.to_owned(),
            handle.to_owned(),
        ));
        Ok(())
    }

    fn deliver(&self, terminal_id: &str, data: &str) -> bool {
        self.writes
            .lock()
            .unwrap()
            .push((terminal_id.to_owned(), data.to_owned()));
        true
    }
}

struct Fixture {
    app: Router,
    mailbox: Arc<AgentMailbox>,
    bindings: Arc<Bindings>,
    session_wait: Arc<SessionWaitCoordinator>,
    a_token: String,
    access_calls: Arc<AtomicUsize>,
}

fn fixture() -> Fixture {
    fixture_with_hosts(Vec::new())
}

fn fixture_with_hosts(allowed_hosts: Vec<String>) -> Fixture {
    let mailbox = Arc::new(AgentMailbox::new());
    let bindings = Arc::new(Bindings {
        states: Mutex::new(
            ["a", "b"]
                .into_iter()
                .map(|id| (id.to_owned(), PtyState::Done))
                .collect(),
        ),
        writes: Mutex::new(Vec::new()),
        screens: Mutex::new(std::collections::HashMap::new()),
        assignments: Mutex::new(Vec::new()),
    });
    mailbox.bind(bindings.clone() as Arc<dyn MailboxBindings>);
    let wait_bindings = bindings.clone();
    let session_wait = Arc::new(SessionWaitCoordinator::new(move |terminal_id| {
        wait_bindings
            .states
            .lock()
            .unwrap()
            .get(terminal_id)
            .copied()
    }));
    mailbox.set_session_wait(session_wait.clone());
    let a = mailbox.on_spawn("a", Some("claude-local-main"));
    let _b = mailbox.on_spawn("b", Some("codex-main"));
    let a_token = a.env.get("COTERM_MAIL_TOKEN").unwrap().clone();
    let access_calls = Arc::new(AtomicUsize::new(0));
    let app = web_router(WebServerOptions {
        port: 18_123,
        allowed_origin: "self".to_owned(),
        allowed_hosts,
        verify_access: Arc::new(RejectAccess(Arc::clone(&access_calls))),
        operations: Arc::new(NoOperations),
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: None,
        agent_api_port: Some(18_123),
        agent_api: None,
        artifact_previews: None,
        agent_mailbox: Some(Arc::clone(&mailbox)),
    });
    Fixture {
        app,
        mailbox,
        bindings,
        session_wait,
        a_token,
        access_calls,
    }
}

fn request(method: Method, path: &str, token: Option<&str>, body: Body) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "127.0.0.1:18123");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(body).unwrap()
}

async fn response(app: &Router, mut request: Request<Body>) -> Response {
    if request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .is_none()
    {
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:18123".parse::<std::net::SocketAddr>().unwrap(),
        ));
    }
    app.clone().oneshot(request).await.unwrap()
}

async fn bytes(response: Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

#[tokio::test]
async fn agent_mail_and_artifacts_mail_bypasses_agent_toggle_and_remote_access() {
    let fixture = fixture();
    let missing = response(
        &fixture.app,
        request(Method::POST, "/api/v1/mail/who", None, Body::empty()),
    )
    .await;
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes(missing).await).unwrap(),
        json!({"ok":false,"error":"Invalid pane token."})
    );

    let who = response(
        &fixture.app,
        request(
            Method::POST,
            "/api/v1/mail/who?plain=ignored",
            Some(&fixture.a_token),
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(who.status(), StatusCode::OK);
    let who = serde_json::from_slice::<Value>(&bytes(who).await).unwrap();
    assert_eq!(who["ok"], true);
    assert_eq!(who["selfHandle"], "claude-1");
    assert_eq!(who["rows"][0]["state"], "done");
    assert_eq!(who["rows"][0]["profile"], "claude");
    assert_eq!(who["rows"][0]["cwd"], "");
    assert_eq!(who["notices"], json!([]));

    let text_request = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/mail/who")
        .header(header::HOST, "127.0.0.1:18123")
        .header(header::AUTHORIZATION, format!("Bearer {}", fixture.a_token))
        .header(header::ACCEPT, "text/plain, application/json")
        .body(Body::empty())
        .unwrap();
    let text = response(&fixture.app, text_request).await;
    assert_eq!(text.status(), StatusCode::OK);
    assert_eq!(
        text.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        String::from_utf8(bytes(text).await).unwrap(),
        "you: claude-1\nclaude-1\tclaude\tdone\t\ncodex-1\tcodex\tdone\t\n"
    );
    assert_eq!(fixture.access_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn agent_mail_and_artifacts_send_validates_body_and_returns_text_outcomes() {
    let fixture = fixture();
    for body in ["not-json", "[]", "{}", "{\"to\":7,\"text\":\"x\"}"] {
        let invalid = response(
            &fixture.app,
            request(
                Method::POST,
                "/api/v1/mail/send",
                Some(&fixture.a_token),
                Body::from(body),
            ),
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST, "body: {body}");
    }
    let null_body = response(
        &fixture.app,
        request(
            Method::POST,
            "/api/v1/mail/send",
            Some(&fixture.a_token),
            Body::from("null"),
        ),
    )
    .await;
    assert_eq!(null_body.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let oversized = response(
        &fixture.app,
        request(
            Method::POST,
            "/api/v1/mail/send",
            Some(&fixture.a_token),
            Body::from(vec![b' '; 1_000_001]),
        ),
    )
    .await;
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let delivered = response(
        &fixture.app,
        request(
            Method::POST,
            "/api/v1/mail/send",
            Some(&fixture.a_token),
            Body::from(r#"{"to":"@codex-1","text":"  hello\nthere  "}"#),
        ),
    )
    .await;
    assert_eq!(delivered.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes(delivered).await).unwrap(),
        json!({"ok":true,"status":"delivered","to":"codex-1","notices":[]})
    );
    assert_eq!(
        fixture.bindings.writes.lock().unwrap().as_slice(),
        &[("b".to_owned(), "[@claude-1] hello there\r".to_owned())]
    );

    let self_send = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/mail/send")
        .header(header::HOST, "127.0.0.1:18123")
        .header(header::AUTHORIZATION, format!("Bearer {}", fixture.a_token))
        .header(header::ACCEPT, "text/plain")
        .body(Body::from(r#"{"to":"claude-1","text":"self"}"#))
        .unwrap();
    let self_send = response(&fixture.app, self_send).await;
    assert_eq!(self_send.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        String::from_utf8(bytes(self_send).await).unwrap(),
        "error: cannot mail yourself\n"
    );
    let unknown = response(
        &fixture.app,
        request(
            Method::POST,
            "/api/v1/mail/send",
            Some(&fixture.a_token),
            Body::from(r#"{"to":"nobody","text":"x"}"#),
        ),
    )
    .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn agent_mail_wait_returns_the_new_screen_after_idle_transition() {
    let fixture = fixture();
    fixture
        .bindings
        .states
        .lock()
        .unwrap()
        .insert("b".to_owned(), PtyState::Running);
    let state_bindings = fixture.bindings.clone();
    let session_wait = fixture.session_wait.clone();
    let transition = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        state_bindings
            .screens
            .lock()
            .unwrap()
            .insert("b".to_owned(), "remote Claude reply".to_owned());
        state_bindings
            .states
            .lock()
            .unwrap()
            .insert("b".to_owned(), PtyState::Done);
        session_wait.on_state("b", PtyState::Done);
    });
    let response = response(
        &fixture.app,
        request(
            Method::POST,
            "/api/v1/mail/wait",
            Some(&fixture.a_token),
            Body::from(json!({"to":"codex-1","text":"please reply","timeoutSec":2}).to_string()),
        ),
    )
    .await;
    transition.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = serde_json::from_slice::<Value>(&bytes(response).await).unwrap();
    assert_eq!(body["result"]["outcome"], "matched");
    assert_eq!(body["result"]["state"], "done");
    assert_eq!(body["handle"], "codex-1");
    assert_eq!(body["screenText"], "remote Claude reply");
    assert_eq!(
        fixture.bindings.writes.lock().unwrap().as_slice(),
        &[("b".to_owned(), "[@claude-1] please reply\r".to_owned())]
    );
}

#[tokio::test]
async fn agent_mail_wait_idle_before_send_returns_only_the_new_reply() {
    let fixture = fixture();
    fixture
        .bindings
        .screens
        .lock()
        .unwrap()
        .insert("b".to_owned(), "old completed turn".to_owned());
    assert_eq!(
        fixture.bindings.states.lock().unwrap().get("b"),
        Some(&PtyState::Done)
    );

    let app = fixture.app.clone();
    let token = fixture.a_token.clone();
    let pending = tokio::spawn(async move {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/mail/wait")
            .header(header::HOST, "127.0.0.1:18123")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::ACCEPT, "text/plain")
            .body(Body::from(
                json!({"to":"codex-1","text":"new question","timeoutSec":2}).to_string(),
            ))
            .unwrap();
        response(&app, request).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    assert_eq!(
        fixture.session_wait.pending_for("b"),
        1,
        "the old done state must not immediately return the old screen"
    );

    fixture
        .bindings
        .states
        .lock()
        .unwrap()
        .insert("b".to_owned(), PtyState::Running);
    fixture.session_wait.on_state("b", PtyState::Running);
    fixture.bindings.screens.lock().unwrap().insert(
        "b".to_owned(),
        "old completed turn\nremote Claude new reply".to_owned(),
    );
    fixture
        .bindings
        .states
        .lock()
        .unwrap()
        .insert("b".to_owned(), PtyState::Done);
    fixture.session_wait.on_state("b", PtyState::Done);

    let response = pending.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        String::from_utf8(bytes(response).await).unwrap(),
        "remote Claude new reply\n"
    );
    assert!(
        fixture.bindings.writes.lock().unwrap()[0]
            .1
            .contains("new question")
    );
}

#[tokio::test]
async fn agent_mail_and_artifacts_mail_requires_loopback_and_allowed_host() {
    let fixture = fixture_with_hosts(vec!["allowed.example".to_owned()]);
    let mut remote = request(
        Method::POST,
        "/api/v1/mail/who",
        Some(&fixture.a_token),
        Body::empty(),
    );
    remote.extensions_mut().insert(ConnectInfo(
        "192.0.2.10:50000".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let remote = response(&fixture.app, remote).await;
    assert_eq!(remote.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes(remote).await).unwrap(),
        json!({"ok":false,"error":"Agent mail is loopback-only."})
    );

    let rejected_host = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/mail/who")
        .header(header::HOST, "evil.invalid")
        .header(header::AUTHORIZATION, format!("Bearer {}", fixture.a_token))
        .body(Body::empty())
        .unwrap();
    let rejected_host = response(&fixture.app, rejected_host).await;
    assert_eq!(rejected_host.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes(rejected_host).await).unwrap(),
        json!({"ok":false,"error":"Host not allowed."})
    );

    let mut mapped_loopback = request(
        Method::POST,
        "/api/v1/mail/who",
        Some(&fixture.a_token),
        Body::empty(),
    );
    mapped_loopback.extensions_mut().insert(ConnectInfo(
        "[::ffff:127.0.0.2]:50000"
            .parse::<std::net::SocketAddr>()
            .unwrap(),
    ));
    let mapped_loopback = response(&fixture.app, mapped_loopback).await;
    assert_eq!(mapped_loopback.status(), StatusCode::OK);
    assert!(
        mapped_loopback
            .headers()
            .contains_key("x-content-type-options")
    );
    assert_eq!(fixture.access_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn agent_mail_and_artifacts_dispatch_order_handles_methods_and_unknown_paths() {
    let fixture = fixture();
    let get = response(
        &fixture.app,
        request(Method::GET, "/api/v1/mail/who", None, Body::empty()),
    )
    .await;
    assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes(get).await).unwrap(),
        json!({"ok":false,"error":"POST only."})
    );
    let unknown = response(
        &fixture.app,
        request(
            Method::POST,
            "/api/v1/mail/other",
            Some(&fixture.a_token),
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let invalid = response(
        &fixture.app,
        request(
            Method::POST,
            "/api/v1/mail/other",
            Some("wrong"),
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);
    fixture.mailbox.release("a");
    let released = response(
        &fixture.app,
        request(
            Method::POST,
            "/api/v1/mail/who",
            Some(&fixture.a_token),
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(released.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn agent_mail_and_artifacts_absent_voice_surface_never_returns_mock_results() {
    let app = web_router(WebServerOptions {
        port: 18_123,
        allowed_origin: "self".to_owned(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(AllowAccess),
        operations: Arc::new(NoOperations),
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: None,
        agent_api_port: Some(18_123),
        agent_api: None,
        artifact_previews: None,
        agent_mailbox: None,
    });

    for (method, args) in [
        ("agentapiVoiceTurn", json!([{"utterance":"status"}])),
        ("interruptAgentApiVoice", json!([])),
        ("liveVoiceSession", json!([{"action":"start"}])),
        (
            "transcribeVoiceAgent",
            json!([{"audioBase64":"AAAA","mimeType":"audio/webm","lang":"zh-TW"}]),
        ),
    ] {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/rpc")
            .header(header::HOST, "127.0.0.1:18123")
            .header(header::ORIGIN, "http://127.0.0.1:18123")
            .header("cf-access-jwt-assertion", "valid")
            .body(Body::from(
                serde_json::to_vec(&json!({"method":method,"args":args})).unwrap(),
            ))
            .unwrap();
        let response = response(&app, request).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method}");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes(response).await).unwrap(),
            json!({"ok":false,"error":"Method unavailable."}),
            "{method}"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn agent_mail_and_artifacts_generated_cot_cli_uses_the_live_loopback_contract() {
    use std::net::TcpListener;

    use coterm_providers::cot_shims::ensure_cot_shims;
    use tokio::process::Command;

    let fixture = fixture();
    let port = (18_000..19_000)
        .find(|port| TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .expect("a development-range loopback port");
    let server = start_web_server(WebServerOptions {
        port,
        allowed_origin: "self".to_owned(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(RejectAccess(Arc::clone(&fixture.access_calls))),
        operations: Arc::new(NoOperations),
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: None,
        agent_api_port: Some(port),
        artifact_previews: None,
        agent_mailbox: Some(Arc::clone(&fixture.mailbox)),
        agent_api: None,
    })
    .await
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let launcher = ensure_cot_shims(temp.path()).unwrap();
    let cot = launcher.join("cot");
    let syntax = Command::new("bash")
        .arg("-n")
        .arg(&cot)
        .output()
        .await
        .unwrap();
    assert!(
        syntax.status.success(),
        "{}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    async fn run(
        cot: &std::path::Path,
        port: u16,
        token: &str,
        args: &[&str],
    ) -> std::process::Output {
        Command::new(cot)
            .args(args)
            .env(
                "COTERM_MAIL_URL",
                format!("http://127.0.0.1:{port}/api/v1/mail"),
            )
            .env("COTERM_MAIL_TOKEN", token)
            // Prove generated output cannot inherit a proxy for pane credentials.
            .env("HTTPS_PROXY", "http://192.0.2.1:9")
            .env("HTTP_PROXY", "http://192.0.2.1:9")
            .output()
            .await
            .unwrap()
    }
    let who = run(&cot, port, &fixture.a_token, &["who"]).await;
    assert!(
        who.status.success(),
        "{}",
        String::from_utf8_lossy(&who.stdout)
    );
    assert_eq!(
        String::from_utf8(who.stdout).unwrap(),
        "you: claude-1\nclaude-1\tclaude\tdone\t\ncodex-1\tcodex\tdone\t\n"
    );

    let message = "  hello \"世界\" \\ literal $(not-run)\nsecond\tline  ";
    let sent = run(&cot, port, &fixture.a_token, &["@codex-1", message]).await;
    assert!(
        sent.status.success(),
        "{}",
        String::from_utf8_lossy(&sent.stdout)
    );
    let delivered = {
        let writes = fixture.bindings.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        writes[0].clone()
    };
    assert_eq!(delivered.0, "b");
    assert!(
        delivered
            .1
            .contains("hello \"世界\" \\ literal $(not-run) second line")
    );
    assert!(!delivered.1.contains('\n'));

    let named = run(&cot, port, &fixture.a_token, &["name", "b", "linux-vm"]).await;
    assert!(
        named.status.success(),
        "{}",
        String::from_utf8_lossy(&named.stdout)
    );
    assert_eq!(
        String::from_utf8(named.stdout).unwrap(),
        "named b -> @linux-vm\n"
    );
    let read = run(&cot, port, &fixture.a_token, &["read", "@linux-vm"]).await;
    assert!(read.status.success());
    assert_eq!(
        String::from_utf8(read.stdout).unwrap(),
        "visible screen for b\n"
    );

    let unknown = run(&cot, port, &fixture.a_token, &["@missing", "message"]).await;
    assert_eq!(unknown.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(unknown.stdout).unwrap(),
        "error: unknown handle (run: cot who)\n"
    );
    let state_bindings = fixture.bindings.clone();
    let session_wait = fixture.session_wait.clone();
    let transition = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        state_bindings
            .states
            .lock()
            .unwrap()
            .insert("b".to_owned(), PtyState::Running);
        session_wait.on_state("b", PtyState::Running);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        state_bindings
            .screens
            .lock()
            .unwrap()
            .insert("b".to_owned(), "generated cot new reply".to_owned());
        state_bindings
            .states
            .lock()
            .unwrap()
            .insert("b".to_owned(), PtyState::Done);
        session_wait.on_state("b", PtyState::Done);
    });
    let waited = run(
        &cot,
        port,
        &fixture.a_token,
        &["@linux-vm", "--wait", "--timeout", "2", "reply over ssh"],
    )
    .await;
    assert!(
        waited.status.success(),
        "{}",
        String::from_utf8_lossy(&waited.stdout)
    );
    assert_eq!(
        String::from_utf8(waited.stdout).unwrap(),
        "generated cot new reply\n"
    );
    transition.await.unwrap();
    {
        let writes = fixture.bindings.writes.lock().unwrap();
        assert_eq!(writes.len(), 2);
        assert!(writes[1].1.ends_with("reply over ssh\r"));
    }

    let no_identity = Command::new(&cot)
        .arg("who")
        .env_remove("COTERM_MAIL_URL")
        .env_remove("COTERM_MAIL_TOKEN")
        .output()
        .await
        .unwrap();
    assert_eq!(no_identity.status.code(), Some(2));
    assert_eq!(fixture.access_calls.load(Ordering::SeqCst), 0);
    server.close().await.unwrap();
}
