use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use coterm_contracts::dto::{
    AgentApiReviewResult, AgentApiWorkflow, AgentApiWorkflowCreate, CreateProjectInput, PtyState,
    WorktreePermissionsPreset,
};
use coterm_core::{
    AgentApiHandoffContext, AgentApiImplementationContext, AgentApiOrchestrator,
    AgentApiReviewRunResult, AgentApiRuntime, AgentApiRuntimeWaitResult, AgentApiWaitOutcome,
};
use coterm_storage::{CreateWorktreeRecord, Repository};
use coterm_web::{
    agent_api::AgentApiService,
    server::{
        AccessError, AccessIdentity, AccessRequest, AccessVerifier, WebOperationError,
        WebOperationOutcome, WebOperations, WebServerOptions, start_web_server, web_router,
    },
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Clone)]
struct TestAccess;

#[async_trait]
impl AccessVerifier for TestAccess {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        panic!("agent workflow routes must not use remote access")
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

struct BlockingRuntime {
    repository: Arc<Mutex<Repository>>,
    wait_started: Notify,
    cancel_count: AtomicUsize,
    prepare_count: AtomicUsize,
    state: Mutex<PtyState>,
}

#[async_trait]
impl AgentApiRuntime for BlockingRuntime {
    async fn prepare_and_dispatch_implementation(
        &self,
        workflow: &AgentApiWorkflow,
        _idempotency_key: &str,
        _cancellation: CancellationToken,
    ) -> Result<AgentApiImplementationContext, String> {
        self.prepare_count.fetch_add(1, Ordering::SeqCst);
        let worktree_id = Uuid::new_v4().to_string();
        let terminal_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let worktree_path = format!("/tmp/agent-workflow/{worktree_id}");
        self.repository
            .lock()
            .unwrap()
            .create_worktree(CreateWorktreeRecord {
                id: worktree_id.clone(),
                project_id: workflow.project_id.clone(),
                branch: format!("codex/workflow-{}", &worktree_id[..8]),
                worktree_path: worktree_path.clone(),
                base_ref: "main".into(),
                permissions_preset: WorktreePermissionsPreset::Ask,
            })
            .unwrap();
        Ok(AgentApiImplementationContext {
            worktree_id,
            worktree_path,
            terminal_id,
            session_id,
        })
    }

    async fn wait_for_implementation(
        &self,
        _workflow: &AgentApiWorkflow,
        cancellation: CancellationToken,
    ) -> Result<AgentApiRuntimeWaitResult, String> {
        self.wait_started.notify_one();
        cancellation.cancelled().await;
        Ok(AgentApiRuntimeWaitResult {
            outcome: AgentApiWaitOutcome::Interrupted,
            state: Some(self.get_agent_state("fixture").unwrap_or(PtyState::Running)),
            reason: None,
        })
    }

    async fn build_review_handoff(
        &self,
        _workflow: &AgentApiWorkflow,
        _idempotency_key: &str,
        _cancellation: CancellationToken,
    ) -> Result<AgentApiHandoffContext, String> {
        Err("review is not expected in the blocking HTTP fixture".into())
    }

    async fn run_read_only_review(
        &self,
        _workflow: &AgentApiWorkflow,
        _handoff: &AgentApiHandoffContext,
        _idempotency_key: &str,
        _cancellation: CancellationToken,
    ) -> Result<AgentApiReviewRunResult, String> {
        Err("review is not expected in the blocking HTTP fixture".into())
    }

    async fn dispatch_correction(
        &self,
        _workflow: &AgentApiWorkflow,
        _review: &AgentApiReviewResult,
        _idempotency_key: &str,
        _cancellation: CancellationToken,
    ) -> Result<AgentApiRuntimeWaitResult, String> {
        Err("correction is not expected in the blocking HTTP fixture".into())
    }

    fn get_agent_state(&self, _terminal_id: &str) -> Option<PtyState> {
        Some(*self.state.lock().unwrap())
    }

    async fn cancel(&self, _workflow: &AgentApiWorkflow) -> Result<(), String> {
        self.cancel_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Fixture {
    router: axum::Router,
    repository: Arc<Mutex<Repository>>,
    runtime: Arc<BlockingRuntime>,
    orchestrator: Arc<AgentApiOrchestrator>,
    project_id: String,
}

fn fixture(attach_orchestrator: bool) -> Fixture {
    let mut repository = Repository::open_in_memory().unwrap();
    let project = repository
        .create_project(CreateProjectInput {
            name: "workflow HTTP".into(),
            workspace_path: "/tmp/workflow-http".into(),
        })
        .unwrap();
    let repository = Arc::new(Mutex::new(repository));
    let runtime = Arc::new(BlockingRuntime {
        repository: repository.clone(),
        wait_started: Notify::new(),
        cancel_count: AtomicUsize::new(0),
        prepare_count: AtomicUsize::new(0),
        state: Mutex::new(PtyState::Running),
    });
    let orchestrator = Arc::new(AgentApiOrchestrator::new(
        repository.clone(),
        runtime.clone(),
    ));
    let operations = Arc::new(NoOperations);
    let mut service =
        AgentApiService::new(|| Ok(json!({}))).with_operations(operations.clone(), None);
    if attach_orchestrator {
        service = service.with_workflow_orchestrator(orchestrator.clone());
    }
    let router = web_router(WebServerOptions {
        port: 18_082,
        allowed_origin: "self".into(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(TestAccess),
        operations,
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
    });
    Fixture {
        router,
        repository,
        runtime,
        orchestrator,
        project_id: project.id,
    }
}

async fn request(
    router: axum::Router,
    method: Method,
    path: impl Into<String>,
    body: impl Into<Body>,
) -> Response {
    router
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path.into())
                .header(header::HOST, "127.0.0.1:18082")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.into())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn read(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn create_body(project_id: &str, key: &str, task: &str) -> String {
    json!({"projectId":project_id,"task":task,"idempotencyKey":key}).to_string()
}

#[tokio::test]
async fn agent_runs_and_workflows_http_create_pause_resume_cancel_share_durable_orchestrator() {
    let fixture = fixture(true);
    let response = request(
        fixture.router.clone(),
        Method::POST,
        "/api/v1/agent/workflow",
        create_body(
            &fixture.project_id,
            "workflow-key",
            "Implement authToken=private-task",
        ),
    )
    .await;
    assert_eq!(
        response.headers().get("x-ratelimit-policy").unwrap(),
        "terminal"
    );
    let (status, created) = read(response).await;
    assert_eq!(status, StatusCode::ACCEPTED, "body: {created}");
    let id = created["workflow"]["id"].as_str().unwrap().to_owned();
    assert!(!created.to_string().contains("private-task"));
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        fixture.runtime.wait_started.notified(),
    )
    .await
    .unwrap();

    let retry = request(
        fixture.router.clone(),
        Method::POST,
        "/api/v1/agent/workflow",
        create_body(
            &fixture.project_id,
            "  workflow-key  ",
            "Implement authToken=private-task",
        ),
    )
    .await;
    let (status, duplicate) = read(retry).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(duplicate["workflow"]["id"], id);

    let (status, conflict) = read(
        request(
            fixture.router.clone(),
            Method::POST,
            "/api/v1/agent/workflow",
            create_body(&fixture.project_id, "workflow-key", "A different request"),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(conflict["error"].as_str().unwrap().contains("idempotency"));

    let (status, paused) = read(
        request(
            fixture.router.clone(),
            Method::POST,
            format!("/api/v1/agent/workflow/{id}/pause"),
            " \n\t",
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {paused}");
    assert_eq!(paused["workflow"]["state"], "needs_human");
    assert_eq!(paused["workflow"]["resumeState"], "waiting_implementation");
    assert_eq!(paused["workflow"]["worktreePath"], "[PATH REDACTED]");
    fixture.orchestrator.wait_for_idle(&id).await.unwrap();

    let (status, resumed) = read(
        request(
            fixture.router.clone(),
            Method::POST,
            format!("/api/v1/agent/workflow/{id}/resume"),
            "null",
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {resumed}");
    assert_eq!(resumed["workflow"]["state"], "waiting_implementation");
    assert_eq!(resumed["workflow"]["lastOutcome"]["code"], "resumed");

    let (status, history) = read(
        request(
            fixture.router.clone(),
            Method::GET,
            format!("/api/v1/agent/workflow/{id}"),
            Body::empty(),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(history["workflow"]["id"], id);
    assert!(!history.to_string().contains("private-task"));
    assert!(!history.to_string().contains("/tmp/agent-workflow"));

    let (status, canceled) = read(
        request(
            fixture.router.clone(),
            Method::POST,
            format!("/api/v1/agent/workflow/{id}/cancel"),
            "{}",
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {canceled}");
    assert_eq!(canceled["workflow"]["state"], "canceled");
    assert!(canceled["workflow"]["terminalId"].as_str().is_some());
    fixture.orchestrator.wait_for_idle(&id).await.unwrap();
    assert_eq!(fixture.runtime.cancel_count.load(Ordering::SeqCst), 1);
    assert!(
        fixture
            .repository
            .lock()
            .unwrap()
            .get_agent_api_workflow(&id)
            .unwrap()
            .is_some()
    );
    fixture.orchestrator.shutdown().await;
}

#[tokio::test]
async fn agent_runs_and_workflows_http_validates_body_and_maps_conflicts() {
    let fixture = fixture(true);
    for invalid in [
        "{".into(),
        create_body(&fixture.project_id, "bad-schema", "  \n"),
        create_body("not-a-uuid", "bad-schema", "task"),
        create_body("123e4567e89b42d3a456426614174000", "bad-schema", "task"),
        create_body("{123e4567-e89b-42d3-a456-426614174000}", "bad-schema", "task"),
        create_body(
            "urn:uuid:123e4567-e89b-42d3-a456-426614174000",
            "bad-schema",
            "task",
        ),
        create_body(&fixture.project_id, "", "task"),
        json!({"projectId":fixture.project_id,"task":"task","idempotencyKey":"bad","branch":null}).to_string(),
        json!({"projectId":fixture.project_id,"task":"task","idempotencyKey":"bad","extra":true}).to_string(),
        json!({"projectId":fixture.project_id,"task":"task","idempotencyKey":"bad","implementer":"other"}).to_string(),
    ] {
        let (status, body) = read(request(
            fixture.router.clone(),
            Method::POST,
            "/api/v1/agent/workflow",
            invalid,
        )
        .await)
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(body, json!({"ok":false,"error":"Invalid workflow request."}));
    }
    for path in ["pause", "resume", "cancel"] {
        let (status, body) = read(
            request(
                fixture.router.clone(),
                Method::POST,
                format!("/api/v1/agent/workflow/missing/{path}"),
                "{}",
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "AgentApi workflow not found.");
    }
    for (body, expected) in [("{", "Invalid JSON."), (" \n\t", "")] {
        let (status, response) = read(
            request(
                fixture.router.clone(),
                Method::POST,
                "/api/v1/agent/workflow/missing/pause",
                body,
            )
            .await,
        )
        .await;
        if expected.is_empty() {
            assert_eq!(status, StatusCode::NOT_FOUND);
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(response["error"], expected);
        }
    }
    fixture.orchestrator.shutdown().await;
}

#[tokio::test]
async fn agent_runs_and_workflows_http_resume_maps_unresolved_attention_to_conflict() {
    let fixture = fixture(true);
    let workflow = fixture
        .repository
        .lock()
        .unwrap()
        .create_agent_api_workflow(AgentApiWorkflowCreate {
            project_id: fixture.project_id.clone(),
            task: "resume after attention".into(),
            idempotency_key: "attention-key".into(),
            branch: None,
            base_ref: None,
            implementer: "claude-local-main".into(),
            reviewer: "codex-local-main".into(),
        })
        .unwrap();
    fixture
        .repository
        .lock()
        .unwrap()
        .save_agent_api_workflow(
            AgentApiWorkflow {
                state: coterm_contracts::dto::AgentApiWorkflowState::NeedsHuman,
                resume_state: Some(
                    coterm_contracts::dto::AgentApiWorkflowState::WaitingImplementation,
                ),
                terminal_id: Some(Uuid::new_v4().to_string()),
                ..workflow.clone()
            },
            workflow.revision,
        )
        .unwrap();
    *fixture.runtime.state.lock().unwrap() = PtyState::WaitingInput;
    let (status, body) = read(
        request(
            fixture.router,
            Method::POST,
            format!("/api/v1/agent/workflow/{}/resume", workflow.id),
            "{}",
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["error"],
        "Agent attention remains unresolved (waiting_input)."
    );
    fixture.orchestrator.shutdown().await;
}

#[tokio::test]
async fn agent_runs_and_workflows_http_unavailable_precedes_quota_and_oversized_body() {
    let fixture = fixture(false);
    let response = request(
        fixture.router,
        Method::POST,
        "/api/v1/agent/workflow",
        "x".repeat(1_000_001),
    )
    .await;
    assert!(response.headers().get("x-ratelimit-policy").is_none());
    let (status, body) = read(response).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        json!({"ok":false,"error":"AgentApi orchestrator is unavailable."})
    );
    fixture.orchestrator.shutdown().await;
}

#[tokio::test]
async fn agent_runs_and_workflows_server_startup_recovers_without_replaying_dispatch() {
    let fixture = fixture(true);
    let created = fixture
        .repository
        .lock()
        .unwrap()
        .create_agent_api_workflow(AgentApiWorkflowCreate {
            project_id: fixture.project_id.clone(),
            task: "recover at server startup".into(),
            idempotency_key: "startup-recovery".into(),
            branch: None,
            base_ref: None,
            implementer: "claude-local-main".into(),
            reviewer: "codex-local-main".into(),
        })
        .unwrap();
    fixture
        .repository
        .lock()
        .unwrap()
        .save_agent_api_workflow(
            AgentApiWorkflow {
                state: coterm_contracts::dto::AgentApiWorkflowState::DispatchingImplementation,
                ..created.clone()
            },
            created.revision,
        )
        .unwrap();
    let operations = Arc::new(NoOperations);
    let service = AgentApiService::new(|| Ok(json!({})))
        .with_operations(operations.clone(), None)
        .with_workflow_runtime(fixture.repository.clone(), fixture.runtime.clone());
    let base_port = 18_000 + (std::process::id() % 1_000) as u16;
    let mut server = None;
    for offset in 0..20 {
        let port = 18_000 + (base_port - 18_000 + offset) % 1_000;
        match start_web_server(WebServerOptions {
            port,
            allowed_origin: "self".into(),
            allowed_hosts: Vec::new(),
            verify_access: Arc::new(TestAccess),
            operations: operations.clone(),
            renderer: None,
            mutation_limit: 120,
            ui_action_limit: 600,
            agent_api_settings: None,
            agent_api_port: None,
            artifact_previews: None,
            agent_mailbox: None,
            agent_api: Some(Arc::new(service.clone())),
        })
        .await
        {
            Ok(started) => {
                server = Some(started);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(error) => panic!("workflow recovery server failed: {error}"),
        }
    }
    server
        .expect("an available test port")
        .close()
        .await
        .unwrap();
    let recovered = fixture
        .repository
        .lock()
        .unwrap()
        .get_agent_api_workflow(&created.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        recovered.state,
        coterm_contracts::dto::AgentApiWorkflowState::NeedsHuman
    );
    assert_eq!(
        recovered.last_outcome.unwrap().code,
        "restart_ambiguous_dispatch"
    );
    assert_eq!(fixture.runtime.prepare_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn real_http_startup_repairs_legacy_electron_workflows_and_serves_read() {
    let temporary = tempfile::tempdir().unwrap();
    let database_path = temporary.path().join("legacy-electron.sqlite");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/fixtures/storage/ts-v17.sqlite"),
        &database_path,
    )
    .unwrap();
    // First use the TS fixture to materialize the identical v18 schema, then restore
    // the old Electron names while leaving schema_migrations 1..18 recorded.
    drop(Repository::open(&database_path).unwrap());
    let legacy = rusqlite::Connection::open(&database_path).unwrap();
    legacy
        .execute_batch(
            "ALTER TABLE agentapi_workflows RENAME TO agentapi_workflows;
             ALTER TABLE agentapi_workflow_steps RENAME TO agentapi_workflow_steps;
             DROP INDEX agentapi_workflows_state;
             DROP INDEX agentapi_steps_workflow;
             CREATE INDEX agentapi_workflows_state ON agentapi_workflows(state, updated_at);
             CREATE INDEX agentapi_steps_workflow ON agentapi_workflow_steps(workflow_id, created_at);
             INSERT INTO projects(id, name, workspace_path, created_at, updated_at)
               VALUES ('123e4567-e89b-42d3-a456-426614174100', 'legacy project', '/workspace/legacy', '2024-01-03T00:00:00.000Z', '2024-01-03T00:00:00.000Z');
             INSERT INTO agentapi_workflows(
               id, project_id, task, idempotency_key, implementer, reviewer, state, created_at, updated_at
             ) VALUES (
               '123e4567-e89b-42d3-a456-426614174000', '123e4567-e89b-42d3-a456-426614174100', 'legacy task', 'legacy-http-key',
               'claude-local-main', 'codex-local-main', 'ready_for_human_review', '2024-01-03T00:00:00.000Z', '2024-01-03T00:00:00.000Z'
             );
             INSERT INTO agentapi_workflow_steps(
               id, workflow_id, kind, attempt, idempotency_key, status, created_at
             ) VALUES (
               '123e4567-e89b-42d3-a456-426614174001', '123e4567-e89b-42d3-a456-426614174000', 'review_wait', 1,
               '123e4567-e89b-42d3-a456-426614174001-key', 'completed', '2024-01-03T00:00:00.000Z'
             );",
        )
        .unwrap();
    drop(legacy);
    let repository = Arc::new(Mutex::new(Repository::open(&database_path).unwrap()));
    repository
        .lock()
        .unwrap()
        .get_agent_api_workflow("123e4567-e89b-42d3-a456-426614174000")
        .expect("read repaired workflow")
        .expect("legacy workflow row");
    let server = start_test_workflow_server(repository).await;

    let response = reqwest::Client::new()
        .get(format!(
            "http://127.0.0.1:{}/api/v1/agent/workflow/123e4567-e89b-42d3-a456-426614174000",
            server.port
        ))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["workflow"]["id"],
        "123e4567-e89b-42d3-a456-426614174000"
    );
    assert_eq!(body["workflow"]["task"], "legacy task");
    assert_eq!(
        body["steps"][0]["id"],
        "123e4567-e89b-42d3-a456-426614174001"
    );
    server.close().await.unwrap();
}

#[tokio::test]
async fn missing_workflow_tables_degrade_routes_without_blocking_real_http_listen() {
    let temporary = tempfile::tempdir().unwrap();
    let repository = Repository::open(temporary.path().join("missing-workflows.sqlite")).unwrap();
    repository
        .database()
        .connection()
        .execute_batch(
            "DROP TABLE agentapi_workflow_steps;
             DROP TABLE agentapi_workflows;",
        )
        .unwrap();
    let repository = Arc::new(Mutex::new(repository));
    let server = start_test_workflow_server(repository).await;
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{}", server.port);

    let health = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(health.status(), reqwest::StatusCode::OK);
    let read = client
        .get(format!("{base}/api/v1/agent/workflow/any-id"))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = read.json().await.unwrap();
    assert_eq!(
        body,
        json!({"ok":false,"error":"AgentApi orchestrator is unavailable."})
    );

    let create = client
        .post(format!("{base}/api/v1/agent/workflow"))
        .bearer_auth("test-token")
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = create.json().await.unwrap();
    assert_eq!(
        body,
        json!({"ok":false,"error":"AgentApi orchestrator is unavailable."})
    );
    server.close().await.unwrap();
}

async fn start_test_workflow_server(
    repository: Arc<Mutex<Repository>>,
) -> coterm_web::server::RunningWebServer {
    let runtime = Arc::new(BlockingRuntime {
        repository: repository.clone(),
        wait_started: Notify::new(),
        cancel_count: AtomicUsize::new(0),
        prepare_count: AtomicUsize::new(0),
        state: Mutex::new(PtyState::Running),
    });
    let operations = Arc::new(NoOperations);
    let service = AgentApiService::new(|| Ok(json!({})))
        .with_operations(operations.clone(), None)
        .with_workflow_runtime(repository, runtime);
    start_web_server(WebServerOptions {
        port: 0,
        allowed_origin: "self".into(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(TestAccess),
        operations,
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: Some(Arc::new(
            || json!({"agentApi":{"enabled":true,"token":"test-token"}}),
        )),
        agent_api_port: None,
        artifact_previews: None,
        agent_mailbox: None,
        agent_api: Some(Arc::new(service)),
    })
    .await
    .expect("optional workflow failure must not prevent listening")
}
