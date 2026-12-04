use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use coterm_web::{
    agent_api::{AgentApiService, AgentRemoteError, AgentRemoteOperation, AgentRemoteOperations},
    server::{
        AccessError, AccessIdentity, AccessRequest, AccessVerifier, WebOperationError,
        WebOperationOutcome, WebOperations, WebServerOptions, web_router,
    },
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const PORT: u16 = 18_137;
const BASE: &str = "/api/v1/agent/remote";

#[derive(Default)]
struct RemoteFixture {
    calls: Mutex<Vec<(AgentRemoteOperation, Value)>>,
}

#[async_trait]
impl AgentRemoteOperations for RemoteFixture {
    async fn invoke(
        &self,
        operation: AgentRemoteOperation,
        input: Value,
    ) -> Result<Value, AgentRemoteError> {
        self.calls.lock().unwrap().push((operation, input));
        Ok(match operation {
            AgentRemoteOperation::HostStatus
            | AgentRemoteOperation::HostStart
            | AgentRemoteOperation::HostStop => json!({
                "enabled": true,
                "running": !matches!(operation, AgentRemoteOperation::HostStop),
                "sshAlias": "my-server",
                "reversePort": 18421
            }),
            AgentRemoteOperation::HostPair => {
                json!({"code":"ABCDEFGH","expiresAt":1234567890})
            }
            AgentRemoteOperation::MachinesList => json!([{
                "id":"machine-1","name":"Work PC","status":"connected"
            }]),
            AgentRemoteOperation::MachineAdd => json!({
                "id":"machine-1","name":"Work PC","status":"connected"
            }),
            AgentRemoteOperation::MachineRemove => Value::Null,
        })
    }
}

struct TestAccess;
#[async_trait]
impl AccessVerifier for TestAccess {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        panic!("remote Agent API routes must not fall through to remote Access")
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

fn app(remote: Arc<RemoteFixture>) -> Router {
    web_router(WebServerOptions {
        port: PORT,
        allowed_origin: "self".to_owned(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(TestAccess),
        operations: Arc::new(NoOperations),
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: Some(Arc::new(
            || json!({"agentApi":{"enabled":true,"token":"route-test-token"}}),
        )),
        agent_api_port: Some(PORT),
        agent_api: Some(Arc::new(
            AgentApiService::new(|| Ok(json!({}))).with_remote_operations(remote),
        )),
        artifact_previews: None,
        agent_mailbox: None,
    })
}

async fn request(
    app: Router,
    method: Method,
    path: &str,
    body: Option<Value>,
    authenticated: bool,
) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"));
    if authenticated {
        request = request.header(header::AUTHORIZATION, "Bearer route-test-token");
    }
    app.oneshot(
        request
            .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn body(response: Response) -> Value {
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn every_remote_route_requires_the_agent_bearer_token() {
    for (method, path, payload) in [
        (Method::GET, format!("{BASE}/host"), None),
        (Method::POST, format!("{BASE}/host/start"), Some(json!({}))),
        (Method::POST, format!("{BASE}/host/stop"), Some(json!({}))),
        (Method::POST, format!("{BASE}/host/pair"), Some(json!({}))),
        (Method::GET, format!("{BASE}/machines"), None),
        (
            Method::POST,
            format!("{BASE}/machines"),
            Some(json!({
                "name":"Work PC","sshHost":"my-server","port":18421,"pairingCode":"ABCDEFGH"
            })),
        ),
        (Method::DELETE, format!("{BASE}/machines/machine-1"), None),
    ] {
        let remote = Arc::new(RemoteFixture::default());
        let response = request(app(remote.clone()), method, &path, payload, false).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert!(remote.calls.lock().unwrap().is_empty(), "{path}");
        assert_eq!(
            body(response).await,
            json!({"ok":false,"error":"Invalid agent token."})
        );
    }
}

#[tokio::test]
async fn remote_routes_call_the_shared_handler_with_ui_compatible_inputs() {
    let remote = Arc::new(RemoteFixture::default());
    let app = app(remote.clone());

    let status = request(
        app.clone(),
        Method::GET,
        &format!("{BASE}/host"),
        None,
        true,
    )
    .await;
    assert_eq!(status.status(), StatusCode::OK);
    assert_eq!(body(status).await["host"]["sshAlias"], "my-server");

    let started = request(
        app.clone(),
        Method::POST,
        &format!("{BASE}/host/start"),
        Some(json!({"sshHost":"my-server"})),
        true,
    )
    .await;
    assert_eq!(started.status(), StatusCode::OK);
    assert_eq!(body(started).await["host"]["reversePort"], 18421);

    let pairing = request(
        app.clone(),
        Method::POST,
        &format!("{BASE}/host/pair"),
        Some(json!({})),
        true,
    )
    .await;
    assert_eq!(pairing.status(), StatusCode::OK);
    let pairing = body(pairing).await;
    assert_eq!(pairing["pairing"]["code"], "ABCDEFGH");
    assert_eq!(pairing["pairing"]["expiresAt"], 1234567890);

    let listed = request(
        app.clone(),
        Method::GET,
        &format!("{BASE}/machines"),
        None,
        true,
    )
    .await;
    assert_eq!(listed.status(), StatusCode::OK);
    assert_eq!(body(listed).await["machines"][0]["status"], "connected");

    let added = request(
        app.clone(),
        Method::POST,
        &format!("{BASE}/machines"),
        Some(json!({
            "name":" Work PC ",
            "sshHost":" my-server ",
            "port":18421,
            "pairingCode":"abcdefgh"
        })),
        true,
    )
    .await;
    assert_eq!(added.status(), StatusCode::OK);
    assert_eq!(body(added).await["machine"]["name"], "Work PC");

    let removed = request(
        app.clone(),
        Method::DELETE,
        &format!("{BASE}/machines/machine-1"),
        None,
        true,
    )
    .await;
    assert_eq!(removed.status(), StatusCode::OK);
    assert_eq!(body(removed).await["machineId"], "machine-1");

    let stopped = request(
        app,
        Method::POST,
        &format!("{BASE}/host/stop"),
        Some(json!({})),
        true,
    )
    .await;
    assert_eq!(stopped.status(), StatusCode::OK);
    assert_eq!(body(stopped).await["host"]["running"], false);

    let calls = remote.calls.lock().unwrap();
    assert_eq!(calls.len(), 7);
    assert_eq!(calls[0].0, AgentRemoteOperation::HostStatus);
    assert_eq!(
        calls[1],
        (
            AgentRemoteOperation::HostStart,
            json!({"input":{"sshAlias":"my-server","reversePort":18421}})
        )
    );
    assert_eq!(calls[2].0, AgentRemoteOperation::HostPair);
    assert_eq!(calls[3].0, AgentRemoteOperation::MachinesList);
    assert_eq!(
        calls[4],
        (
            AgentRemoteOperation::MachineAdd,
            json!({"input":{
                "name":"Work PC","sshAlias":"my-server","remotePort":18421,"code":"ABCDEFGH"
            }})
        )
    );
    assert_eq!(
        calls[5],
        (
            AgentRemoteOperation::MachineRemove,
            json!({"machineId":"machine-1"})
        )
    );
    assert_eq!(calls[6].0, AgentRemoteOperation::HostStop);
}

#[tokio::test]
async fn malformed_remote_inputs_are_rejected_before_the_shared_handler() {
    for (method, path, payload) in [
        (Method::POST, "host/start", Some(json!({}))),
        (
            Method::POST,
            "host/start",
            Some(json!({"sshHost":"my-server","reversePort":"bad"})),
        ),
        (
            Method::POST,
            "host/start",
            Some(json!({"sshHost":"-oProxyCommand=x"})),
        ),
        (Method::POST, "host/start", Some(json!({"unexpected":true}))),
        (Method::POST, "host/stop", Some(json!({"unexpected":true}))),
        (Method::POST, "host/pair", Some(json!([]))),
        (Method::POST, "machines", Some(json!({"name":"Work PC"}))),
        (
            Method::POST,
            "machines",
            Some(json!({
                "name":"Work PC","sshHost":"my-server","port":18421,"pairingCode":"short"
            })),
        ),
        (
            Method::POST,
            "machines",
            Some(json!({
                "name":"Work PC","sshHost":"my-server","port":18421,"pairingCode":"ABCDEFG0"
            })),
        ),
        (
            Method::POST,
            "machines",
            Some(json!({
                "name":"Work PC","sshHost":"my-server","port":0,"pairingCode":"ABCDEFGH"
            })),
        ),
        (Method::DELETE, "machines/", None),
        (Method::DELETE, "machines/%20", None),
    ] {
        let remote = Arc::new(RemoteFixture::default());
        let response = request(
            app(remote.clone()),
            method,
            &format!("{BASE}/{path}"),
            payload,
            true,
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(body(response).await["error"]["code"], "INVALID_INPUT");
        assert!(remote.calls.lock().unwrap().is_empty(), "{path}");
    }
}

#[tokio::test]
async fn malformed_json_and_command_failures_have_typed_safe_errors() {
    let remote = Arc::new(RemoteFixture::default());
    let response = app(remote)
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("{BASE}/machines"))
                .header(header::HOST, format!("127.0.0.1:{PORT}"))
                .header(header::AUTHORIZATION, "Bearer route-test-token")
                .body(Body::from("{"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body(response).await["error"]["code"], "INVALID_INPUT");

    struct Failing;
    #[async_trait]
    impl AgentRemoteOperations for Failing {
        async fn invoke(
            &self,
            _operation: AgentRemoteOperation,
            _input: Value,
        ) -> Result<Value, AgentRemoteError> {
            Err(AgentRemoteError {
                code: "REMOTE_INVALID_INPUT".to_owned(),
                message: "Invalid remote input.".to_owned(),
            })
        }
    }
    let service = AgentApiService::new(|| Ok(json!({}))).with_remote_operations(Arc::new(Failing));
    let response = service
        .dispatch_with_body(
            &Method::POST,
            &format!("{BASE}/host/start"),
            r#"{"sshHost":"my-server"}"#,
            &json!({}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body(response).await["error"]["code"],
        "REMOTE_INVALID_INPUT"
    );
}
