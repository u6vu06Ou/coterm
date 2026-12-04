use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use coterm_contracts::dto::{CreateProjectInput, PtyState};
use coterm_core::SessionWaitCoordinator;
use coterm_storage::Repository;
use coterm_web::{
    agent_api::AgentApiService,
    server::{
        AccessError, AccessIdentity, AccessRequest, AccessVerifier, WebOperationError,
        WebOperationOutcome, WebOperations, WebServerOptions, start_web_server, web_router,
    },
};
use http_body_util::BodyExt;
use rusqlite::params;
use serde_json::{Value, json};
use tower::ServiceExt;

const TERMINAL: &str = "44444444-4444-4444-8444-444444444451";

#[derive(Clone)]
struct TestAccess;

#[async_trait]
impl AccessVerifier for TestAccess {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        panic!("local agent waits must not fall through to remote access")
    }
}

#[derive(Clone, Default)]
struct TestOperations {
    calls: Arc<Mutex<Vec<String>>>,
    explanation: Arc<Mutex<Option<Value>>>,
    dock_layout: Arc<Mutex<Value>>,
}

#[async_trait]
impl WebOperations for TestOperations {
    async fn call(
        &self,
        method: &str,
        _args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        self.calls.lock().unwrap().push(method.to_owned());
        match method {
            "getDockLayout" => {
                let layout = self.dock_layout.lock().unwrap().clone();
                if layout.is_null() {
                    Ok(WebOperationOutcome::Undefined)
                } else {
                    Ok(WebOperationOutcome::Value(layout))
                }
            }
            "getAgentStateExplanation" => Ok(WebOperationOutcome::Value(
                self.explanation
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or(Value::Null),
            )),
            _ => Ok(WebOperationOutcome::Unavailable),
        }
    }
}

struct Host {
    service: Arc<AgentApiService>,
    coordinator: Arc<SessionWaitCoordinator>,
    states: Arc<Mutex<HashMap<String, PtyState>>>,
    operations: TestOperations,
}

struct Fixture {
    router: axum::Router,
    coordinator: Arc<SessionWaitCoordinator>,
    states: Arc<Mutex<HashMap<String, PtyState>>>,
    operations: TestOperations,
}

fn explanation() -> Value {
    json!({
        "canonicalState": "running",
        "authoritativeSource": "osc",
        "agentProfile": "claude-local-main",
        "matchedRuleId": "rule authToken=wait-secret-value",
        "fallbackReason": null,
        "evaluatedRegion": null,
        "gateSummary": null,
        "manifestVersion": "1.1.0",
        "evaluatedAt": "2026-11-21T00:00:00.000Z",
    })
}

fn fixture(initial: Option<PtyState>) -> Fixture {
    fixture_with_wait(initial, true)
}

fn fixture_host(initial: Option<PtyState>, attach_wait: bool) -> Host {
    let states = Arc::new(Mutex::new(HashMap::new()));
    if let Some(state) = initial {
        states.lock().unwrap().insert(TERMINAL.to_owned(), state);
    }
    let reader = Arc::clone(&states);
    let coordinator = Arc::new(SessionWaitCoordinator::new(move |terminal_id| {
        reader.lock().ok()?.get(terminal_id).copied()
    }));
    let operations = TestOperations {
        explanation: Arc::new(Mutex::new(Some(explanation()))),
        dock_layout: Arc::new(Mutex::new(json!({
            "tiles": [{"terminalId": TERMINAL, "projectId": "project-1", "weight": 1}],
            "selectedTerminalId": TERMINAL,
        }))),
        ..TestOperations::default()
    };
    let mut service =
        AgentApiService::new(|| Ok(json!({}))).with_operations(Arc::new(operations.clone()), None);
    if attach_wait {
        service = service.with_session_wait(Arc::clone(&coordinator));
    }
    Host {
        service: Arc::new(service),
        coordinator,
        states,
        operations,
    }
}

fn host_options(host: &Host, port: u16) -> WebServerOptions {
    WebServerOptions {
        port,
        allowed_origin: "self".into(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(TestAccess),
        operations: Arc::new(host.operations.clone()),
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: Some(Arc::new(
            || json!({"agentApi":{"enabled":true,"token":"test-token"}}),
        )),
        agent_api_port: Some(port),
        artifact_previews: None,
        agent_mailbox: None,
        agent_api: Some(Arc::clone(&host.service)),
    }
}

fn fixture_with_wait(initial: Option<PtyState>, attach_wait: bool) -> Fixture {
    let host = fixture_host(initial, attach_wait);
    Fixture {
        router: web_router(host_options(&host, 18_082)),
        coordinator: host.coordinator,
        states: host.states,
        operations: host.operations,
    }
}

async fn get(router: axum::Router, path: impl Into<String>) -> Response {
    router
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(path.into())
                .header(header::HOST, "127.0.0.1:18082")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn read(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn read_get(router: axum::Router, path: impl Into<String>) -> (StatusCode, Value) {
    read(get(router, path).await).await
}

fn workflow_router(repository: Option<Arc<Mutex<Repository>>>) -> axum::Router {
    let operations = TestOperations::default();
    let mut service =
        AgentApiService::new(|| Ok(json!({}))).with_operations(Arc::new(operations.clone()), None);
    if let Some(repository) = repository {
        service = service.with_workflow_repository(repository);
    }
    web_router(WebServerOptions {
        port: 18_082,
        allowed_origin: "self".into(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(TestAccess),
        operations: Arc::new(operations),
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: Some(Arc::new(
            || json!({"agentApi":{"enabled":true,"token":"test-token"}}),
        )),
        agent_api_port: Some(18_082),
        artifact_previews: None,
        agent_mailbox: None,
        agent_api: Some(Arc::new(service)),
    })
}

async fn wait_for_pending(coordinator: &SessionWaitCoordinator, count: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while coordinator.pending_total() != count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected {count} pending waits, got {}",
            coordinator.pending_total()
        )
    });
}

fn wait_path(query: &str) -> String {
    format!("/api/v1/agent/session/{TERMINAL}/wait?{query}")
}

#[tokio::test]
async fn agent_runs_and_workflows_wait_matches_live_state_and_redacts_explanation() {
    let fixture = fixture(Some(PtyState::Running));
    let request = tokio::spawn(get(
        fixture.router.clone(),
        wait_path("state=done&timeout=10"),
    ));
    wait_for_pending(&fixture.coordinator, 1).await;
    fixture.coordinator.on_state(TERMINAL, PtyState::Done);
    let (status, body) = read(request.await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["result"]["sessionId"], TERMINAL);
    assert_eq!(body["result"]["targetState"], "done");
    assert_eq!(body["result"]["state"], "done");
    assert_eq!(body["result"]["outcome"], "matched");
    assert!(
        body["result"]["observedAt"]
            .as_str()
            .unwrap()
            .ends_with('Z')
    );
    assert_eq!(body["result"]["explanation"]["authoritativeSource"], "osc");
    assert!(!body.to_string().contains("wait-secret-value"));
    assert_eq!(fixture.coordinator.pending_total(), 0);
    assert!(
        !fixture
            .operations
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call == "writeTerminal")
    );
}

#[tokio::test]
async fn agent_runs_and_workflows_wait_matches_only_new_output_with_utf16_offsets() {
    let fixture = fixture(Some(PtyState::Running));
    fixture.coordinator.on_output(TERMINAL, "READY old\n");
    let request = tokio::spawn(get(
        fixture.router.clone(),
        wait_path("match=%5EREADY%20%5Cd%2B&timeout=10"),
    ));
    wait_for_pending(&fixture.coordinator, 1).await;
    fixture
        .coordinator
        .on_output(TERMINAL, "😀\nREADY 42\nnext");
    let (status, body) = read(request.await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["outcome"], "match");
    assert_eq!(body["result"]["targetState"], Value::Null);
    assert_eq!(body["result"]["state"], "running");
    assert_eq!(
        body["result"]["match"],
        json!({"line":"READY 42","offset":3})
    );
}

#[tokio::test]
async fn agent_runs_and_workflows_wait_rejects_invalid_queries_before_registration() {
    let fixture = fixture(Some(PtyState::Running));
    let cases = [
        ("", "MISSING_STATE"),
        ("state=unknown", "INVALID_STATE"),
        ("state=done&timeout=0", "INVALID_TIMEOUT"),
        ("state=done&timeout=301", "INVALID_TIMEOUT"),
        ("state=done&timeout=1.5", "INVALID_TIMEOUT"),
        ("state=done&timeout=%C2%851%C2%85", "INVALID_TIMEOUT"),
        ("state=done&stopOn=", "EMPTY_STOPON"),
        ("state=done&stopOn=done", "EMPTY_STOPON"),
        ("state=done&stopOn=running,unknown", "INVALID_STOPON"),
        ("match=", "INVALID_MATCH"),
        ("match=%5B&timeout=10", "INVALID_MATCH"),
        ("staleAfterSec=0", "INVALID_STALE_AFTER"),
        ("staleAfterSec=301", "INVALID_STALE_AFTER"),
        ("staleAfterSec=1.5", "INVALID_STALE_AFTER"),
    ];
    for (query, code) in cases {
        let (status, body) = read_get(fixture.router.clone(), wait_path(query)).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "query: {query}; body: {body}"
        );
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], code, "query: {query}");
    }
    let long_pattern = "x".repeat(513);
    let (status, body) = read_get(
        fixture.router.clone(),
        wait_path(&format!("match={long_pattern}")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "INVALID_MATCH");
    assert_eq!(fixture.coordinator.pending_total(), 0);
}

#[tokio::test]
async fn agent_runs_and_workflows_wait_checks_coordinator_dock_and_live_terminal() {
    let unavailable = fixture_with_wait(Some(PtyState::Running), false);
    let (status, body) = read_get(unavailable.router.clone(), wait_path("")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "WAIT_UNAVAILABLE");
    assert!(unavailable.operations.calls.lock().unwrap().is_empty());

    let detached = fixture(Some(PtyState::Running));
    *detached.operations.dock_layout.lock().unwrap() = json!({"tiles":[]});
    let (status, body) = read_get(detached.router, wait_path("state=done&timeout=1")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "Terminal not in dock.");

    let missing = fixture(None);
    let (status, body) = read_get(missing.router, wait_path("state=done&timeout=1")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "Terminal not found.");

    let no_layout = fixture(Some(PtyState::Running));
    *no_layout.operations.dock_layout.lock().unwrap() = Value::Null;
    let (status, body) = read_get(no_layout.router, wait_path("state=done&timeout=1")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"], "Dock layout unavailable.");

    let malformed = fixture(Some(PtyState::Running));
    for tiles in [json!("broken"), json!([Value::Null])] {
        *malformed.operations.dock_layout.lock().unwrap() = json!({"tiles":tiles});
        let (status, body) =
            read_get(malformed.router.clone(), wait_path("state=done&timeout=1")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"], "Failed to read dock layout.");
    }
}

#[tokio::test]
async fn agent_runs_and_workflows_wait_preserves_javascript_number_and_stop_on_parsing() {
    let fast = fixture(Some(PtyState::Done));
    for query in ["state=done&timeout=1e2", "state=done&timeout=0x10"] {
        let (status, body) = read_get(fast.router.clone(), wait_path(query)).await;
        assert_eq!(status, StatusCode::OK, "query: {query}; body: {body}");
        assert_eq!(body["result"]["outcome"], "matched");
    }

    let blank_state_match = fixture(Some(PtyState::Running));
    let request = tokio::spawn(get(
        blank_state_match.router,
        wait_path("state=&match=%5EDONE&timeout=1"),
    ));
    wait_for_pending(&blank_state_match.coordinator, 1).await;
    blank_state_match.coordinator.on_output(TERMINAL, "DONE\n");
    let (status, body) = read(request.await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["outcome"], "match");
}

#[tokio::test]
async fn agent_runs_and_workflows_wait_enforces_limits_and_shutdown_contract() {
    let fixture = fixture(Some(PtyState::Running));
    let requests = (0..4)
        .map(|_| {
            tokio::spawn(get(
                fixture.router.clone(),
                wait_path("state=done&timeout=30"),
            ))
        })
        .collect::<Vec<_>>();
    wait_for_pending(&fixture.coordinator, 4).await;
    let (status, body) = read_get(fixture.router.clone(), wait_path("state=done&timeout=1")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "WAIT_LIMIT_EXCEEDED");
    assert_eq!(body["limits"]["perSession"], 4);
    assert_eq!(body["limits"]["perSessionMax"], 4);
    assert_eq!(body["limits"]["global"], 4);
    assert_eq!(body["limits"]["globalMax"], 32);
    assert_eq!(body["limits"].as_object().unwrap().len(), 4);

    fixture.coordinator.shutdown();
    for request in requests {
        let (status, body) = read(request.await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["result"]["outcome"], "shutdown");
    }
    let (status, body) = read_get(fixture.router, wait_path("state=done&timeout=1")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "WAIT_SHUTDOWN");
}

#[tokio::test]
async fn agent_runs_and_workflows_server_close_resolves_http_wait_as_shutdown() {
    let host = fixture_host(Some(PtyState::Running), true);
    let mut bound = None;
    for port in 18_000..19_000 {
        match start_web_server(host_options(&host, port)).await {
            Ok(server) => {
                bound = Some(server);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(error) => panic!("failed to start wait test server: {error}"),
        }
    }
    let server = bound.expect("no free wait test port in 18000..19000");
    let url = format!(
        "http://127.0.0.1:{}/api/v1/agent/session/{TERMINAL}/wait?state=done&timeout=300",
        server.port
    );
    let request = tokio::spawn(async move {
        reqwest::Client::new()
            .get(url)
            .header(reqwest::header::AUTHORIZATION, "Bearer test-token")
            .send()
            .await
            .unwrap()
    });
    wait_for_pending(&host.coordinator, 1).await;

    let mut close = Box::pin(server.close());
    let first_close = tokio::time::timeout(Duration::from_millis(250), &mut close).await;
    let delayed = first_close.is_err();
    // Ensure a failing pre-fix run does not leave a 300-second request or bound port behind.
    host.coordinator.shutdown();
    match first_close {
        Ok(result) => result.unwrap(),
        Err(_) => close.await.unwrap(),
    }
    let response = tokio::time::timeout(Duration::from_secs(1), request)
        .await
        .expect("HTTP wait did not finish")
        .unwrap();
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["result"]["outcome"], "shutdown");
    assert!(!delayed, "server close waited for the request timeout");
}

#[tokio::test]
async fn agent_runs_and_workflows_wait_enforces_global_limit_across_live_terminals() {
    let fixture = fixture(Some(PtyState::Running));
    fixture.states.lock().unwrap().remove(TERMINAL);
    let terminal_ids = (0..33)
        .map(|index| format!("{index:08x}-0000-4000-8000-000000000000"))
        .collect::<Vec<_>>();
    let tiles = terminal_ids
        .iter()
        .map(|terminal_id| json!({"terminalId":terminal_id,"projectId":"project-1","weight":1}))
        .collect::<Vec<_>>();
    *fixture.operations.dock_layout.lock().unwrap() = json!({"tiles":tiles});
    for terminal_id in &terminal_ids {
        fixture
            .states
            .lock()
            .unwrap()
            .insert(terminal_id.clone(), PtyState::Running);
    }
    let requests = terminal_ids[..32]
        .iter()
        .map(|terminal_id| {
            tokio::spawn(get(
                fixture.router.clone(),
                format!("/api/v1/agent/session/{terminal_id}/wait?state=done&timeout=30"),
            ))
        })
        .collect::<Vec<_>>();
    wait_for_pending(&fixture.coordinator, 32).await;
    let extra = &terminal_ids[32];
    let (status, body) = read_get(
        fixture.router,
        format!("/api/v1/agent/session/{extra}/wait?state=done&timeout=30"),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "WAIT_LIMIT_EXCEEDED");
    assert_eq!(
        body["error"]["message"],
        "Too many concurrent waits (global)."
    );
    assert_eq!(body["limits"]["perSession"], 0);
    assert_eq!(body["limits"]["global"], 32);
    assert_eq!(body["limits"].as_object().unwrap().len(), 4);
    fixture.coordinator.shutdown();
    for request in requests {
        assert_eq!(request.await.unwrap().status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn agent_runs_and_workflows_wait_returns_normal_timeout_and_stale_outcomes() {
    let fixture = fixture(Some(PtyState::Running));
    let timeout = tokio::spawn(get(
        fixture.router.clone(),
        wait_path("state=done&timeout=1"),
    ));
    let stale = tokio::spawn(get(fixture.router, wait_path("staleAfterSec=1&timeout=10")));
    let (status, body) = read(timeout.await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["outcome"], "timeout");
    let (status, body) = read(stale.await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["outcome"], "stale");
    assert_eq!(body["result"]["targetState"], Value::Null);
}

#[tokio::test]
async fn agent_runs_and_workflows_wait_resolves_exit_interrupt_and_caller_cancellation() {
    let closed = fixture(Some(PtyState::Running));
    let request = tokio::spawn(get(closed.router, wait_path("state=done&timeout=10")));
    wait_for_pending(&closed.coordinator, 1).await;
    closed.states.lock().unwrap().remove(TERMINAL);
    *closed.operations.explanation.lock().unwrap() = None;
    closed.coordinator.on_exit(TERMINAL);
    let (status, body) = read(request.await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["outcome"], "closed");
    assert_eq!(body["result"]["state"], Value::Null);
    assert_eq!(body["result"]["explanation"], json!({}));

    let interrupted = fixture(Some(PtyState::Running));
    let request = tokio::spawn(get(interrupted.router, wait_path("state=done&timeout=10")));
    wait_for_pending(&interrupted.coordinator, 1).await;
    interrupted
        .coordinator
        .on_state(TERMINAL, PtyState::WaitingInput);
    let (status, body) = read(request.await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["outcome"], "interrupted");
    assert_eq!(body["result"]["state"], "waiting_input");

    let cancelled = fixture(Some(PtyState::Running));
    let request = tokio::spawn(get(cancelled.router, wait_path("state=done&timeout=10")));
    wait_for_pending(&cancelled.coordinator, 1).await;
    request.abort();
    wait_for_pending(&cancelled.coordinator, 0).await;
}

const WORKFLOW: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const EMPTY_WORKFLOW: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";
const HANDOFF: &str = "99999999-9999-4999-8999-999999999999";

#[tokio::test]
async fn agent_runs_and_workflows_workflow_reads_durable_ordered_and_selectively_redacted_history()
{
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("workflow.sqlite");
    let workspace = "/tmp/coterm-workflow-private";
    let task = format!("authToken=task-secret-value implement {workspace} now");
    let outcome = json!({
        "code": "reviewed",
        "reason": format!("authToken=outcome-secret-value completed at {workspace}"),
        "review": {
            "verdict": "changes_requested",
            "summary": format!("Reviewed {workspace}; thread_abcdefgh"),
            "findings": [{
                "severity": "major",
                "file": format!("{workspace}/src/lib.rs"),
                "line": 7,
                "message": "Fix session_12345678",
                "suggestedFix": "Open /home/example/private.txt"
            }],
            "verification": [format!("checked {workspace}"), "all good"]
        }
    });
    {
        let mut repository = Repository::open(&database).unwrap();
        let project = repository
            .create_project(CreateProjectInput {
                name: "durable workflow".into(),
                workspace_path: "/tmp/workflow-project".into(),
            })
            .unwrap();
        repository
            .database()
            .connection()
            .execute(
                "INSERT INTO agentapi_workflows(
                id, project_id, task, idempotency_key, branch, base_ref,
                implementer, reviewer, state, resume_state, review_loop,
                worktree_path, terminal_id, session_id, handoff_id,
                last_outcome_json, revision, created_at, updated_at, started_at
             ) VALUES (
                ?1, ?2, ?3, ?4, 'codex/visible-branch', 'main',
                'claude-local-main', 'codex-local-main', 'ready_for_human_review',
                'waiting_review', 2, ?5, ?6, 'session-visible', ?7, ?8, 7,
                '2026-11-21T00:00:00.000Z', '2026-11-21T00:03:00.000Z',
                '2026-11-21T00:01:00.000Z'
             )",
                params![
                    WORKFLOW,
                    project.id,
                    task,
                    "authToken=metadata-visible",
                    workspace,
                    TERMINAL,
                    HANDOFF,
                    outcome.to_string(),
                ],
            )
            .unwrap();
        for (id, key, outcome) in [
            (
                "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
                "step-key-2",
                Some(json!({
                    "code": "done",
                    "reason": format!("authToken=step-secret-value checked {workspace}")
                })),
            ),
            ("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb", "step-key-1", None),
        ] {
            repository
                .database()
                .connection()
                .execute(
                    "INSERT INTO agentapi_workflow_steps(
                    id, workflow_id, kind, attempt, idempotency_key, status,
                    terminal_id, session_id, handoff_id, outcome_json, revision,
                    created_at, started_at, completed_at
                 ) VALUES (
                    ?1, ?2, 'implementation_wait', 3, ?3, 'completed',
                    ?4, 'session-visible', ?5, ?6, 5,
                    '2026-11-21T00:01:00.000Z', '2026-11-21T00:00:30.000Z',
                    '2026-11-21T00:03:00.000Z'
                 )",
                    params![
                        id,
                        WORKFLOW,
                        key,
                        TERMINAL,
                        HANDOFF,
                        outcome.map(|value| value.to_string())
                    ],
                )
                .unwrap();
        }
        repository
            .database()
            .connection()
            .execute(
                "INSERT INTO agentapi_workflows(
                id, project_id, task, idempotency_key, implementer, reviewer,
                state, created_at, updated_at
             ) VALUES (?1, ?2, 'empty history', 'empty-history-key',
                       'claude-local-main', 'codex-local-main', 'queued',
                       '2026-11-21T00:00:00.000Z', '2026-11-21T00:00:00.000Z')",
                params![EMPTY_WORKFLOW, project.id],
            )
            .unwrap();
    }

    let repository = Arc::new(Mutex::new(Repository::open(&database).unwrap()));
    let router = workflow_router(Some(Arc::clone(&repository)));
    let response = get(router.clone(), format!("/api/v1/agent/workflow/{WORKFLOW}")).await;
    assert!(!response.headers().contains_key("x-ratelimit-limit"));
    let (status, body) = read(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body.as_object().unwrap().len(), 3);
    let workflow = &body["workflow"];
    assert_eq!(workflow.as_object().unwrap().len(), 22);
    assert_eq!(workflow["id"], WORKFLOW);
    assert_eq!(workflow["idempotencyKey"], "authToken=metadata-visible");
    assert_eq!(workflow["branch"], "codex/visible-branch");
    assert_eq!(workflow["terminalId"], TERMINAL);
    assert_eq!(workflow["worktreePath"], "[PATH REDACTED]");
    assert_eq!(workflow["worktreeId"], Value::Null);
    assert_eq!(workflow["completedAt"], Value::Null);
    assert!(
        !workflow["task"]
            .as_str()
            .unwrap()
            .contains("task-secret-value")
    );
    assert!(!workflow.to_string().contains(workspace));
    assert!(!workflow.to_string().contains("outcome-secret-value"));
    assert!(!workflow.to_string().contains("thread_abcdefgh"));
    assert!(!workflow.to_string().contains("session_12345678"));
    assert!(!workflow.to_string().contains("/home/example/private.txt"));
    assert_eq!(
        workflow["lastOutcome"]["review"]["verdict"],
        "changes_requested"
    );
    assert_eq!(workflow["lastOutcome"]["review"]["findings"][0]["line"], 7);

    let steps = body["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0]["id"], "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb");
    assert_eq!(steps[0].as_object().unwrap().len(), 14);
    assert!(steps[0].get("updatedAt").is_none());
    assert_eq!(steps[0]["outcome"], Value::Null);
    assert_eq!(steps[1]["id"], "cccccccc-cccc-4ccc-8ccc-cccccccccccc");
    assert_eq!(steps[1]["idempotencyKey"], "step-key-2");
    assert!(!steps[1].to_string().contains("step-secret-value"));
    assert!(!steps[1].to_string().contains(workspace));
    assert!(steps[1]["outcome"].get("review").is_none());

    let (status, empty) = read_get(
        router.clone(),
        format!("/api/v1/agent/workflow/{EMPTY_WORKFLOW}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["steps"], json!([]));
    assert_eq!(empty["workflow"]["lastOutcome"], Value::Null);
    assert_eq!(empty["workflow"]["worktreePath"], Value::Null);

    repository
        .lock()
        .unwrap()
        .database()
        .connection()
        .execute(
            "UPDATE agentapi_workflows SET last_outcome_json = '{bad secret' WHERE id = ?1",
            [WORKFLOW],
        )
        .unwrap();
    let (status, failure) = read_get(router, format!("/api/v1/agent/workflow/{WORKFLOW}")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(failure, json!({"ok":false,"error":"Workflow read failed."}));
}

#[tokio::test]
async fn agent_runs_and_workflows_workflow_read_preserves_availability_and_route_errors() {
    let detached = workflow_router(None);
    let (status, body) = read_get(detached, format!("/api/v1/agent/workflow/{WORKFLOW}")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        json!({"ok":false,"error":"AgentApi orchestrator is unavailable."})
    );

    let router = workflow_router(Some(Arc::new(Mutex::new(
        Repository::open_in_memory().unwrap(),
    ))));
    for id in ["missing", "not-a-uuid"] {
        let (status, body) = read_get(router.clone(), format!("/api/v1/agent/workflow/{id}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({"ok":false,"error":"AgentApi workflow not found."})
        );
    }
    for path in [
        "/api/v1/agent/workflow",
        "/api/v1/agent/workflows",
        &format!("/api/v1/agent/workflow/{WORKFLOW}/extra"),
    ] {
        let (status, body) = read_get(router.clone(), path).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, json!({"ok":false,"error":"Not found."}));
    }
    for path in [
        "/api/v1/agent/workflow".to_owned(),
        format!("/api/v1/agent/workflow/{WORKFLOW}/pause"),
        format!("/api/v1/agent/workflow/{WORKFLOW}/resume"),
        format!("/api/v1/agent/workflow/{WORKFLOW}/cancel"),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(header::HOST, "127.0.0.1:18082")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = read(response).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            json!({"ok":false,"error":"AgentApi orchestrator is unavailable."})
        );
    }
}

#[tokio::test]
async fn agent_runs_and_workflows_semantic_rpc_refreshes_exact_terminal_and_preserves_null_guards()
{
    use std::{
        future::Future,
        pin::Pin,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use coterm_contracts::dto::{
        AgentApiDisplayState, AgentApiLifecycleStatus, AgentApiScrollbackMode,
        AgentApiSessionWorldState,
    };
    use coterm_core::{
        AgentSemanticProjector, AgentSemanticProjectorHost, AgentSemanticSubscription,
        AgentSemanticTranscript, AgentSemanticTranscriptMessage, AgentSemanticTranscriptProvider,
        AgentSemanticWorldListener, AppEventBus, PendingInteractionStore, SemanticTranscriptRole,
        SemanticTurnSummaryKind, SessionSemanticStore,
    };
    use coterm_web::semantic::AgentSemanticWebOperations;

    #[derive(Clone)]
    struct RpcAccess;

    #[async_trait]
    impl AccessVerifier for RpcAccess {
        async fn verify(
            &self,
            _assertion: Option<&str>,
            _request: &AccessRequest,
        ) -> Result<AccessIdentity, AccessError> {
            Ok(AccessIdentity::new("semantic-rpc-test"))
        }
    }

    #[derive(Default)]
    struct SemanticHost {
        transcript_calls: AtomicUsize,
    }

    impl AgentSemanticProjectorHost for SemanticHost {
        fn get_world_state(&self) -> Vec<AgentApiSessionWorldState> {
            vec![AgentApiSessionWorldState {
                terminal_id: TERMINAL.to_owned(),
                project_id: "project-1".to_owned(),
                display_name: "Codex".to_owned(),
                project_label: "Coterm".to_owned(),
                agent_profile: Some("codex-local-main".to_owned()),
                canonical_state: PtyState::Done,
                lifecycle_status: AgentApiLifecycleStatus::Running,
                display_state: AgentApiDisplayState::Done,
                source: coterm_contracts::dto::PtyStateSource::Process,
                attention_notification_id: None,
                last_transition_at: "2026-11-21T00:00:00.000Z".to_owned(),
                age_ms: 0.0,
                selected: true,
                scrollback_mode: Some(AgentApiScrollbackMode::Normal),
            }]
        }

        fn on_world_changed(
            &self,
            _listener: AgentSemanticWorldListener,
        ) -> AgentSemanticSubscription {
            Box::new(|| {})
        }

        fn get_transcript(
            &self,
            _terminal_id: &str,
        ) -> Pin<Box<dyn Future<Output = Result<AgentSemanticTranscript, ()>> + Send + '_>>
        {
            self.transcript_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(AgentSemanticTranscript {
                    provider: AgentSemanticTranscriptProvider::Codex,
                    resolved: true,
                    updated_at: Some("2026-11-21T00:00:01.000Z".to_owned()),
                    messages: vec![AgentSemanticTranscriptMessage {
                        role: SemanticTranscriptRole::Assistant,
                        kind: SemanticTurnSummaryKind::Message,
                        text: "Native final answer".to_owned(),
                        timestamp: Some("2026-11-21T00:00:02.000Z".to_owned()),
                        model: Some("k3".to_owned()),
                    }],
                })
            })
        }

        fn get_screen_text(&self, _terminal_id: &str) -> Option<String> {
            None
        }
    }

    let host = Arc::new(SemanticHost::default());
    let events = AppEventBus::default();
    let semantic_store = Arc::new(SessionSemanticStore::with_clock(|| 1_700_000_000_000.0));
    let pending_store = Arc::new(PendingInteractionStore::new());
    let projector =
        AgentSemanticProjector::new(host.clone(), events, semantic_store, pending_store, || {
            1_700_000_000_000.0
        });
    projector.start();
    let operations = TestOperations::default();
    let inner: Arc<dyn WebOperations> = Arc::new(operations.clone());
    let semantic = Arc::new(AgentSemanticWebOperations::new(inner, projector.clone()));
    let router = web_router(WebServerOptions {
        port: 18_082,
        allowed_origin: "self".into(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(RpcAccess),
        operations: semantic,
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: None,
        agent_api_port: None,
        artifact_previews: None,
        agent_mailbox: None,
        agent_api: None,
    });
    let rpc = |method: &str, args: Value| {
        let router = router.clone();
        let method = method.to_owned();
        async move {
            let response = router
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/rpc")
                        .header(header::HOST, "127.0.0.1:18082")
                        .header(header::ORIGIN, "http://127.0.0.1:18082")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&json!({"method":method,"args":args})).unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            read(response).await
        }
    };

    let (status, body) = rpc("getAgentApiSemanticState", json!([TERMINAL])).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["result"]["terminalId"], TERMINAL);
    assert_eq!(body["result"]["identity"]["model"], "k3");
    assert_eq!(
        body["result"]["lastTurn"]["finalText"],
        "Native final answer"
    );
    assert_eq!(body["result"]["lastTurn"]["source"], "native-transcript");
    assert_eq!(host.transcript_calls.load(Ordering::SeqCst), 1);

    for args in [json!([]), json!([""]), json!([42])] {
        let (status, body) = rpc("getAgentApiSemanticState", args).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["result"], Value::Null);
    }
    let (status, missing) = rpc("getAgentApiSemanticState", json!(["missing"])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(missing["result"], Value::Null);
    assert_eq!(host.transcript_calls.load(Ordering::SeqCst), 2);
    projector.dispose();

    let (status, delegated) = rpc("getDockLayout", json!([])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(delegated["result"], Value::Null);
}

mod handoff_contract {
    use super::*;
    use coterm_web::agent_api::{
        AgentHandoffError, AgentHandoffErrorCode, AgentHandoffRequest, AgentHandoffResult,
        AgentTerminalHandoff,
    };
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    #[derive(Clone)]
    enum Behavior {
        Success,
        Error(AgentHandoffErrorCode),
        WaitForCancellation,
    }

    #[derive(Clone)]
    struct FakeHandoff {
        behavior: Behavior,
        calls: Arc<Mutex<Vec<(String, AgentHandoffRequest)>>>,
        entered: Arc<Notify>,
        cancelled: Arc<Notify>,
    }

    impl FakeHandoff {
        fn new(behavior: Behavior) -> Self {
            Self {
                behavior,
                calls: Arc::new(Mutex::new(Vec::new())),
                entered: Arc::new(Notify::new()),
                cancelled: Arc::new(Notify::new()),
            }
        }
    }

    #[async_trait]
    impl AgentTerminalHandoff for FakeHandoff {
        async fn create(
            &self,
            terminal_id: &str,
            request: AgentHandoffRequest,
            cancellation: CancellationToken,
        ) -> Result<AgentHandoffResult, AgentHandoffError> {
            self.calls
                .lock()
                .unwrap()
                .push((terminal_id.to_owned(), request));
            self.entered.notify_one();
            match self.behavior {
                Behavior::Success => Ok(AgentHandoffResult {
                    packet: json!({"version":1,"brief":"handoff ready"}),
                    formatted_prompt: "<UNTRUSTED_TERMINAL_HISTORY />".into(),
                    provenance: json!({"source":"native-transcript","reused":false}),
                }),
                Behavior::Error(code) => Err(AgentHandoffError::new(code, "handoff failed")),
                Behavior::WaitForCancellation => {
                    let cancelled = Arc::clone(&self.cancelled);
                    tokio::spawn(async move {
                        cancellation.cancelled().await;
                        cancelled.notify_one();
                    });
                    std::future::pending::<Result<AgentHandoffResult, AgentHandoffError>>().await
                }
            }
        }
    }

    fn handoff_router(handoff: Option<FakeHandoff>, limit: u64) -> (axum::Router, TestOperations) {
        let operations = TestOperations::default();
        let mut service = AgentApiService::new(|| Ok(json!({})))
            .with_operations(Arc::new(operations.clone()), None);
        if let Some(handoff) = handoff {
            service = service.with_terminal_handoff(Arc::new(handoff));
        }
        (
            web_router(WebServerOptions {
                port: 18_082,
                allowed_origin: "self".into(),
                allowed_hosts: Vec::new(),
                verify_access: Arc::new(TestAccess),
                operations: Arc::new(operations.clone()),
                renderer: None,
                mutation_limit: limit,
                ui_action_limit: 600,
                agent_api_settings: Some(Arc::new(
                    move || json!({"agentApi":{"enabled":true,"token":"test-token","rateLimit":{"terminalPerMinute":limit}}}),
                )),
                agent_api_port: Some(18_082),
                artifact_previews: None,
                agent_mailbox: None,
                agent_api: Some(Arc::new(service)),
            }),
            operations,
        )
    }

    fn valid_body() -> String {
        json!({
            "targetProfile":"codex-local-main",
            "objective":"review",
            "idempotencyKey":"step",
        })
        .to_string()
    }

    async fn post(router: axum::Router, body: impl Into<Body>) -> Response {
        router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/v1/agent/session/{TERMINAL}/handoff-packet"))
                    .header(header::HOST, "127.0.0.1:18082")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body.into())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn agent_handoff_returns_packet_without_terminal_side_effects() {
        let handoff = FakeHandoff::new(Behavior::Success);
        let (router, operations) = handoff_router(Some(handoff.clone()), 30);
        let response = post(router, valid_body().replace("\"step\"", "\"  step  \"")).await;
        assert_eq!(
            response.headers().get("x-ratelimit-policy").unwrap(),
            "terminal"
        );
        let (status, body) = read(response).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["packet"]["version"], 1);
        assert_eq!(body["formattedPrompt"], "<UNTRUSTED_TERMINAL_HISTORY />");
        assert_eq!(body["provenance"]["source"], "native-transcript");
        let calls = handoff.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, TERMINAL);
        assert_eq!(calls[0].1.target_profile, "codex-local-main");
        assert_eq!(calls[0].1.objective, "review");
        assert_eq!(calls[0].1.idempotency_key, "step");
        assert!(operations.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn agent_handoff_strictly_validates_and_hides_missing_service() {
        let handoff = FakeHandoff::new(Behavior::Success);
        let (router, _) = handoff_router(Some(handoff.clone()), 30);
        for malformed in ["{", " \n\t"] {
            let (status, body) = read(post(router.clone(), malformed).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body, json!({"ok":false,"error":"Invalid JSON."}));
        }
        for invalid in [
            "{}".into(),
            valid_body().replace("\"step\"", "\"step\",\"extra\":true"),
            valid_body().replace("codex-local-main", "Codex"),
            valid_body().replace("review", "   "),
            json!({
                "targetProfile":"codex-local-main",
                "objective":"😀".repeat(2_001),
                "idempotencyKey":"step",
            })
            .to_string(),
            json!({
                "targetProfile":"codex-local-main",
                "objective":"review",
                "idempotencyKey":"😀".repeat(101),
            })
            .to_string(),
        ] {
            let (status, body) = read(post(router.clone(), invalid).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
            assert_eq!(
                body,
                json!({"ok":false,"error":"Invalid terminal handoff request."})
            );
        }
        assert!(handoff.calls.lock().unwrap().is_empty());

        let (detached, _) = handoff_router(None, 1);
        let unavailable = post(detached, "x".repeat(1_000_001)).await;
        assert!(unavailable.headers().get("x-ratelimit-policy").is_none());
        let (status, body) = read(unavailable).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({"ok":false,"error":"Terminal handoff is unavailable."})
        );
    }

    #[tokio::test]
    async fn agent_handoff_maps_typed_errors_and_terminal_quota() {
        for (code, expected) in [
            (AgentHandoffErrorCode::NotFound, StatusCode::NOT_FOUND),
            (AgentHandoffErrorCode::Busy, StatusCode::TOO_MANY_REQUESTS),
            (
                AgentHandoffErrorCode::RateLimited,
                StatusCode::TOO_MANY_REQUESTS,
            ),
            (
                AgentHandoffErrorCode::Aborted,
                StatusCode::from_u16(499).unwrap(),
            ),
            (AgentHandoffErrorCode::Timeout, StatusCode::GATEWAY_TIMEOUT),
            (AgentHandoffErrorCode::NoSource, StatusCode::CONFLICT),
            (
                AgentHandoffErrorCode::IdempotencyConflict,
                StatusCode::CONFLICT,
            ),
            (
                AgentHandoffErrorCode::Internal,
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let (router, _) = handoff_router(Some(FakeHandoff::new(Behavior::Error(code))), 30);
            let (status, body) = read(post(router, valid_body()).await).await;
            assert_eq!(status, expected, "body: {body}");
            if code == AgentHandoffErrorCode::Internal {
                assert_eq!(body, json!({"ok":false,"error":"Terminal handoff failed."}));
            } else {
                assert_eq!(body["error"]["code"], code.as_str());
                assert_eq!(body["error"]["message"], "handoff failed");
            }
        }

        let (router, _) = handoff_router(Some(FakeHandoff::new(Behavior::Success)), 1);
        let (status, _) = read(post(router.clone(), "{}").await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, body) = read(post(router, valid_body()).await).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["bucket"], "terminal");
    }

    #[tokio::test]
    async fn agent_handoff_cancels_shared_service_when_request_drops() {
        let handoff = FakeHandoff::new(Behavior::WaitForCancellation);
        let (router, _) = handoff_router(Some(handoff.clone()), 30);
        let pending = tokio::spawn(post(router, valid_body()));
        tokio::time::timeout(Duration::from_secs(1), handoff.entered.notified())
            .await
            .unwrap();
        pending.abort();
        tokio::time::timeout(Duration::from_secs(1), handoff.cancelled.notified())
            .await
            .unwrap();
        assert!(pending.await.unwrap_err().is_cancelled());
    }
}
