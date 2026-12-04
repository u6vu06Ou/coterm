use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use coterm_browser::{
    BrowserActionErrorCode, BrowserActionTransport, BrowserApprovalOutcome, BrowserApprovalRequest,
    BrowserApprovalService, BrowserRuntimePolicy, BrowserRuntimeTransport, BrowserSecretVault,
    BrowserServiceError, BrowserSidecarClient, BrowserSidecarHost, NativeBrowserSidecarHost,
    SIDECAR_PROTOCOL_VERSION, find_browser_action,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream},
    sync::oneshot,
};
use uuid::Uuid;

#[derive(Default)]
struct RecordingHost {
    approvals: Mutex<Vec<BrowserApprovalRequest>>,
    resolves: Mutex<Vec<String>>,
    consumes: Mutex<Vec<String>>,
    closed: Mutex<Vec<String>>,
    granted: Mutex<Vec<String>>,
}

#[async_trait]
impl BrowserSidecarHost for RecordingHost {
    async fn request_approval(
        &self,
        request: BrowserApprovalRequest,
    ) -> Result<BrowserApprovalOutcome, BrowserServiceError> {
        lock(&self.approvals).push(request);
        Ok(BrowserApprovalOutcome {
            approved: true,
            session_granted: true,
        })
    }

    async fn resolve_secret(&self, secret_ref: &str) -> Result<String, BrowserServiceError> {
        lock(&self.resolves).push(secret_ref.to_owned());
        Ok("sidecar-only-resolved-secret".to_owned())
    }

    async fn consume_secret(&self, secret_ref: &str) -> Result<String, BrowserServiceError> {
        lock(&self.consumes).push(secret_ref.to_owned());
        Ok("sidecar-only-consumed-secret".to_owned())
    }

    async fn session_closed(&self, session_id: &str) -> Result<(), BrowserServiceError> {
        lock(&self.closed).push(session_id.to_owned());
        Ok(())
    }

    async fn grant_new_session(&self, session_id: &str) -> Result<(), BrowserServiceError> {
        lock(&self.granted).push(session_id.to_owned());
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn read(reader: &mut BufReader<DuplexStream>) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

async fn send(writer: &mut DuplexStream, message: Value) {
    writer
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
}

fn callback(call_id: &Value, kind: &str, input: Value) -> Value {
    json!({
        "protocol": SIDECAR_PROTOCOL_VERSION,
        "op": "host.callback",
        "id": Uuid::new_v4(),
        "callId": call_id,
        "kind": kind,
        "input": input,
    })
}

#[tokio::test]
async fn runtime_policy_callback_returns_current_bounded_loopback_authority() {
    let (mut host_input, client_input) = tokio::io::duplex(16_384);
    let (client_output, host_output) = tokio::io::duplex(16_384);
    let host = Arc::new(
        NativeBrowserSidecarHost::new(
            BrowserApprovalService::new(),
            Arc::new(BrowserSecretVault::new()),
        )
        .with_runtime_policy_provider(|| BrowserRuntimePolicy {
            allow_private_network: true,
            allow_hosts: vec!["127.0.0.1:18090".to_owned()],
            loopback_port: Some(18_090),
            popout_window: true,
            new_session_auto_grant: true,
            window_placement: Some(coterm_browser::BrowserWindowPlacement {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1042,
            }),
        }),
    );
    let script = tokio::spawn(async move {
        let mut reader = BufReader::new(host_output);
        let execute = read(&mut reader).await;
        let policy = callback(&execute["id"], "runtimePolicy", json!({}));
        send(&mut host_input, policy.clone()).await;
        let response = read(&mut reader).await;
        assert_eq!(response["id"], policy["id"]);
        assert_eq!(response["ok"], true);
        assert_eq!(
            response["result"],
            json!({
                "allowPrivateNetwork":true,
                "allowHosts":["127.0.0.1:18090"],
                "loopbackPort":18090,
                "popoutWindow":true,
                "newSessionAutoGrant":true,
                "windowPlacement":{"x":1920,"y":0,"width":1920,"height":1042},
            })
        );
        send(
            &mut host_input,
            json!({"id":execute["id"],"ok":true,"result":[]}),
        )
        .await;
    });
    let client = BrowserSidecarClient::new_with_host(client_output, client_input, host);
    let result = client
        .execute(
            find_browser_action("listSessions", BrowserActionTransport::Http).unwrap(),
            json!({}),
        )
        .await
        .unwrap();
    assert_eq!(result, json!([]));
    script.await.unwrap();
}

#[tokio::test]
async fn new_session_auto_grant_is_host_only_and_bound_to_session_create() {
    let session_id = Uuid::new_v4().to_string();
    let (mut host_input, client_input) = tokio::io::duplex(16_384);
    let (client_output, host_output) = tokio::io::duplex(16_384);
    let host = Arc::new(RecordingHost::default());
    let script = tokio::spawn({
        let session_id = session_id.clone();
        async move {
            let mut reader = BufReader::new(host_output);
            let execute = read(&mut reader).await;
            assert_eq!(execute["action"], "session.create");
            let grant = callback(
                &execute["id"],
                "sessionAutoGrant",
                json!({"sessionId": session_id}),
            );
            send(&mut host_input, grant.clone()).await;
            let accepted = read(&mut reader).await;
            assert_eq!(accepted["id"], grant["id"]);
            assert_eq!(accepted["ok"], true);
            assert_eq!(accepted["result"], Value::Null);
            send(
                &mut host_input,
                json!({"id":execute["id"],"ok":true,"result":{"id":session_id}}),
            )
            .await;
        }
    });
    let client = BrowserSidecarClient::new_with_host(client_output, client_input, host.clone());
    client
        .execute(
            find_browser_action("createSession", BrowserActionTransport::Ipc).unwrap(),
            json!({}),
        )
        .await
        .unwrap();
    script.await.unwrap();
    assert_eq!(lock(&host.granted).as_slice(), [session_id]);

    let (mut host_input, client_input) = tokio::io::duplex(16_384);
    let (client_output, host_output) = tokio::io::duplex(16_384);
    let script = tokio::spawn(async move {
        let mut reader = BufReader::new(host_output);
        let execute = read(&mut reader).await;
        assert_eq!(execute["action"], "session.list");
        let grant = callback(
            &execute["id"],
            "sessionAutoGrant",
            json!({"sessionId": Uuid::new_v4()}),
        );
        send(&mut host_input, grant.clone()).await;
        let rejected = read(&mut reader).await;
        assert_eq!(rejected["id"], grant["id"]);
        assert_eq!(rejected["ok"], false);
        send(
            &mut host_input,
            json!({"id":execute["id"],"ok":true,"result":[]}),
        )
        .await;
    });
    let client = BrowserSidecarClient::new_with_host(client_output, client_input, host.clone());
    client
        .execute(
            find_browser_action("listSessions", BrowserActionTransport::Ipc).unwrap(),
            json!({}),
        )
        .await
        .unwrap();
    script.await.unwrap();
    assert_eq!(lock(&host.granted).len(), 1);
}

#[tokio::test]
async fn approval_and_fill_secret_resolution_stay_inside_their_execute_call() {
    let (host_input, client_input) = tokio::io::duplex(16_384);
    let (client_output, host_output) = tokio::io::duplex(16_384);
    let host = Arc::new(RecordingHost::default());
    let expected_secret = format!("secret://{}", Uuid::new_v4());
    let (script_done, script_result) = oneshot::channel();
    let script = tokio::spawn({
        let expected_secret = expected_secret.clone();
        async move {
            let mut host_input = host_input;
            let mut reader = BufReader::new(host_output);
            let execute = read(&mut reader).await;
            assert_eq!(execute["protocol"], 2);
            assert_eq!(execute["op"], "execute");
            assert_eq!(execute["action"], "page.fill");

            let approval = callback(
                &execute["id"],
                "approval",
                json!({
                    "action": "fill", "level": 2, "sessionId": "session-1", "pageId": "page-1",
                    "origin": "https://example.com", "locatorStrategy": "css",
                    "previewScript": "document.activeElement.type",
                    "previewTruncated": false
                }),
            );
            send(&mut host_input, approval.clone()).await;
            let decision = read(&mut reader).await;
            assert_eq!(decision["protocol"], SIDECAR_PROTOCOL_VERSION);
            assert_eq!(decision["op"], "host.callback.result");
            assert_eq!(decision["id"], approval["id"]);
            assert_eq!(decision["ok"], true);
            assert_eq!(
                decision["result"],
                json!({"approved": true, "sessionGranted": true})
            );

            let secret = callback(
                &execute["id"],
                "secretResolve",
                json!({"secretRef": expected_secret}),
            );
            send(&mut host_input, secret.clone()).await;
            let resolved = read(&mut reader).await;
            assert_eq!(resolved["id"], secret["id"]);
            assert_eq!(resolved["ok"], true);
            assert_eq!(resolved["result"], "sidecar-only-resolved-secret");
            assert!(resolved.get("error").is_none());

            send(
                &mut host_input,
                json!({"id": execute["id"], "ok": true, "result": {"filled": true}}),
            )
            .await;
            script_done.send(()).unwrap();
        }
    });
    let client = BrowserSidecarClient::new_with_host(client_output, client_input, host.clone());
    let result = client
        .execute(
            find_browser_action("fill", BrowserActionTransport::Http).unwrap(),
            json!({"pageId": "page-1", "target": {"strategy": "css", "selector": "input"}, "secretRef": expected_secret}),
        )
        .await
        .unwrap();
    assert_eq!(result, json!({"filled": true}));
    script_result.await.unwrap();
    script.await.unwrap();

    let approvals = lock(&host.approvals);
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].action, "fill");
    assert_eq!(approvals[0].session_id, "session-1");
    assert_eq!(
        approvals[0].preview_script.as_deref(),
        Some("document.activeElement.type")
    );
    assert_eq!(lock(&host.resolves).as_slice(), [expected_secret]);
    assert!(lock(&host.consumes).is_empty());
}

#[tokio::test]
async fn batch_fill_consumes_only_a_reference_present_in_that_batch() {
    let (mut host_input, client_input) = tokio::io::duplex(16_384);
    let (client_output, host_output) = tokio::io::duplex(16_384);
    let host = Arc::new(RecordingHost::default());
    let reference = format!("secret://{}", Uuid::new_v4());
    let script = tokio::spawn({
        let reference = reference.clone();
        async move {
            let mut reader = BufReader::new(host_output);
            let execute = read(&mut reader).await;
            let secret = callback(
                &execute["id"],
                "secretConsume",
                json!({"secretRef": reference}),
            );
            send(&mut host_input, secret.clone()).await;
            let resolved = read(&mut reader).await;
            assert_eq!(resolved["id"], secret["id"]);
            assert_eq!(resolved["result"], "sidecar-only-consumed-secret");
            send(
                &mut host_input,
                json!({"id": execute["id"], "ok": true, "result": {"ok": true}}),
            )
            .await;
        }
    });
    let client = BrowserSidecarClient::new_with_host(client_output, client_input, host.clone());
    client
        .execute(
            find_browser_action("batchFill", BrowserActionTransport::Http).unwrap(),
            json!({"pageId": "page-1", "fields": [{"target": {"strategy": "css", "selector": "input"}, "secretRef": reference}]}),
        )
        .await
        .unwrap();
    script.await.unwrap();
    assert_eq!(lock(&host.consumes).len(), 1);
    assert!(lock(&host.resolves).is_empty());
}

#[tokio::test]
async fn an_unrelated_action_cannot_resolve_an_arbitrary_secret_reference() {
    let (mut host_input, client_input) = tokio::io::duplex(16_384);
    let (client_output, host_output) = tokio::io::duplex(16_384);
    let host = Arc::new(RecordingHost::default());
    let script = tokio::spawn(async move {
        let mut reader = BufReader::new(host_output);
        let execute = read(&mut reader).await;
        let secret = callback(
            &execute["id"],
            "secretResolve",
            json!({"secretRef": format!("secret://{}", Uuid::new_v4())}),
        );
        send(&mut host_input, secret.clone()).await;
        let rejected = read(&mut reader).await;
        assert_eq!(rejected["id"], secret["id"]);
        assert_eq!(rejected["ok"], false);
        assert_eq!(rejected["error"]["code"], "invalid_input");
        send(
            &mut host_input,
            json!({"id": execute["id"], "ok": true, "result": []}),
        )
        .await;
    });
    let client = BrowserSidecarClient::new_with_host(client_output, client_input, host.clone());
    client
        .execute(
            find_browser_action("listSessions", BrowserActionTransport::Http).unwrap(),
            json!({}),
        )
        .await
        .unwrap();
    script.await.unwrap();
    assert!(lock(&host.resolves).is_empty());
    assert!(lock(&host.consumes).is_empty());
}

#[tokio::test]
async fn crossed_callback_call_ids_fail_the_connection_before_touching_the_host() {
    let (mut host_input, client_input) = tokio::io::duplex(16_384);
    let (client_output, host_output) = tokio::io::duplex(16_384);
    let host = Arc::new(RecordingHost::default());
    let script = tokio::spawn(async move {
        let mut reader = BufReader::new(host_output);
        let _execute = read(&mut reader).await;
        send(
            &mut host_input,
            callback(
                &json!(Uuid::new_v4()),
                "approval",
                json!({
                    "action": "fill", "level": 2, "sessionId": "session-1", "pageId": "page-1",
                    "origin": "https://example.com"
                }),
            ),
        )
        .await;
        drop(reader);
    });
    let client = BrowserSidecarClient::new_with_host(client_output, client_input, host.clone());
    let error = client
        .execute(
            find_browser_action("fill", BrowserActionTransport::Http).unwrap(),
            json!({}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::InternalError);
    script.await.unwrap();
    assert!(lock(&host.approvals).is_empty());
    assert!(lock(&host.consumes).is_empty());
}

#[tokio::test]
async fn native_host_preserves_resolve_consume_replay_and_grant_revocation() {
    let approvals = BrowserApprovalService::new();
    approvals.grant_session("session-1");
    let vault = Arc::new(BrowserSecretVault::new());
    let reference = vault.issue_default("host-only-secret");
    let host = NativeBrowserSidecarHost::new(approvals.clone(), vault);

    assert_eq!(
        host.resolve_secret(&reference).await.unwrap(),
        "host-only-secret"
    );
    assert_eq!(
        host.consume_secret(&reference).await.unwrap(),
        "host-only-secret"
    );
    assert_eq!(
        host.consume_secret(&reference).await.unwrap_err().code,
        BrowserActionErrorCode::SecretUnavailable
    );
    host.session_closed("session-1").await.unwrap();
    assert!(!approvals.is_session_granted("session-1"));
}
