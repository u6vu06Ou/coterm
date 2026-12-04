use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use coterm_browser::{
    BrowserActionErrorCode, BrowserActionTransport, BrowserDispatcher, BrowserFeatureGates,
    BrowserMutationQuota, BrowserRuntimeTransport, BrowserServiceError, BrowserSidecarClient,
    SIDECAR_PROTOCOL_VERSION, browser_action_registry, browser_locator_strategies,
    find_browser_action,
};
use serde_json::{Value, json};
use tokio::time::{advance, sleep};

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct FakeTransport {
    calls: Mutex<Vec<(String, Value)>>,
    delay_ms: Mutex<u64>,
    large_result: Mutex<bool>,
}

#[async_trait]
impl BrowserRuntimeTransport for FakeTransport {
    async fn execute(
        &self,
        action: &coterm_browser::BrowserActionDefinition,
        input: Value,
    ) -> Result<Value, BrowserServiceError> {
        lock(&self.calls).push((action.id.to_owned(), input.clone()));
        let delay = *lock(&self.delay_ms);
        if delay > 0 {
            sleep(Duration::from_millis(delay)).await;
        }
        if *lock(&self.large_result) {
            Ok(json!({"text": "x".repeat(9_000)}))
        } else {
            Ok(json!({"action": action.id, "input": input}))
        }
    }
}

#[derive(Default)]
struct FakeQuota(Mutex<usize>);

impl BrowserMutationQuota for FakeQuota {
    fn consume_mutation(&self) -> Result<(), BrowserServiceError> {
        let mut count = lock(&self.0);
        *count += 1;
        if *count > 2 {
            Err(BrowserServiceError::new(
                BrowserActionErrorCode::RateLimited,
                "Mutation budget exhausted; retry after 125ms.",
            ))
        } else {
            Ok(())
        }
    }
}

fn enabled_dispatcher(transport: Arc<FakeTransport>) -> BrowserDispatcher {
    BrowserDispatcher::new(transport).with_feature_gates(BrowserFeatureGates {
        runtime_enabled: true,
        ..BrowserFeatureGates::default()
    })
}

#[test]
fn registry_matches_all_41_original_actions_and_schema_contracts() {
    let registry = browser_action_registry();
    assert_eq!(registry.len(), 41);
    assert_eq!(browser_locator_strategies().len(), 8);
    for transport in [BrowserActionTransport::Http, BrowserActionTransport::Mcp] {
        let mut names = registry
            .iter()
            .map(|action| action.name(transport).to_owned())
            .collect::<Vec<_>>();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 41, "duplicate {transport:?} name");
        for action in registry {
            assert_eq!(
                find_browser_action(action.name(transport), transport),
                Some(action)
            );
            let schema = action.input_schema();
            assert_eq!(schema["type"], "object", "{}", action.id);
            assert_eq!(schema["additionalProperties"], false, "{}", action.id);
            assert!(action.timeout_ms > 0);
            assert!(action.risk <= 3);
        }
    }
    let batch = find_browser_action("batch", BrowserActionTransport::Http).unwrap();
    assert!(batch.is_batch());
    assert_eq!(batch.timeout_ms, 300_000);
    assert_eq!(batch.tier.as_str(), "p0");
    let evaluate = find_browser_action("evaluate", BrowserActionTransport::Http).unwrap();
    assert_eq!(evaluate.risk, 3);
    assert_eq!(evaluate.approval.as_str(), "per-request");
}

#[test]
fn input_validation_applies_zod_defaults_and_rejects_unknown_or_unsafe_shapes() {
    let dispatcher = enabled_dispatcher(Arc::new(FakeTransport::default()));
    let create = find_browser_action("createSession", BrowserActionTransport::Http).unwrap();
    let parsed = dispatcher
        .validate_input(create, json!({}))
        .expect("empty session options receive defaults");
    assert_eq!(parsed["mode"], "headless");
    assert_eq!(parsed["persistent"], false);
    let parsed = dispatcher
        .validate_input(create, json!({"unknown": true}))
        .expect("ordinary Zod objects strip unknown keys");
    assert!(!parsed.as_object().unwrap().contains_key("unknown"));
    let click = find_browser_action("click", BrowserActionTransport::Http).unwrap();
    let parsed = dispatcher
        .validate_input(
            click,
            json!({
                "pageId": uuid::Uuid::nil(),
                "target": {"strategy": "css", "selector": "a", "unknown": true},
                "unknown": true,
            }),
        )
        .expect("locators also strip extras");
    assert!(parsed.get("unknown").is_none());
    assert!(parsed["target"].get("unknown").is_none());
    assert_eq!(parsed["returnSnapshot"], true);

    for input in [
        json!({"profileId": "../private"}),
        json!({"persistent": "false"}),
        json!({"url": "not a URL"}),
    ] {
        assert_eq!(
            dispatcher.validate_input(create, input).unwrap_err().code,
            BrowserActionErrorCode::InvalidInput
        );
    }
    let batch = find_browser_action("batch", BrowserActionTransport::Http).unwrap();
    assert_eq!(
        dispatcher
            .validate_input(
                batch,
                json!({"steps": [{"action": "stop", "input": {"pageId": "bad"}}]})
            )
            .unwrap()["stopOnError"],
        true
    );
    let fill = find_browser_action("fill", BrowserActionTransport::Http).unwrap();
    let target = json!({"strategy": "css", "selector": "input"});
    for input in [
        json!({"pageId": uuid::Uuid::nil(), "target": target}),
        json!({"pageId": uuid::Uuid::nil(), "target": target, "value": "a", "secretRef": "secret://both"}),
        json!({"pageId": uuid::Uuid::nil(), "target": target, "secretRef": "plaintext"}),
    ] {
        assert_eq!(
            dispatcher.validate_input(fill, input).unwrap_err().code,
            BrowserActionErrorCode::InvalidInput
        );
    }
}

#[test]
fn registry_preserves_protocol_refinements_hidden_by_json_schema_export() {
    let dispatcher = enabled_dispatcher(Arc::new(FakeTransport::default()));
    let invalid_cases = [
        (
            "fetchToMarkdown",
            json!({"url": "ftp://example.com/secret-plan.txt"}),
        ),
        ("related", json!({})),
        (
            "click",
            json!({
                "pageId": uuid::Uuid::nil(),
                "target": {
                    "strategy": "ref",
                    "snapshotId": uuid::Uuid::nil(),
                    "ref": "e１２"
                }
            }),
        ),
    ];
    for (name, input) in invalid_cases {
        let action = find_browser_action(name, BrowserActionTransport::Http).unwrap();
        assert_eq!(
            dispatcher.validate_input(action, input).unwrap_err().code,
            BrowserActionErrorCode::InvalidInput,
            "{name} lost an original refinement"
        );
    }
}

#[tokio::test]
async fn default_off_never_dispatches_and_live_tier_gates_fail_closed() {
    let transport = Arc::new(FakeTransport::default());
    let dispatcher = BrowserDispatcher::new(transport.clone());
    assert_eq!(
        dispatcher
            .dispatch("listSessions", json!({}), BrowserActionTransport::Http)
            .await
            .unwrap_err()
            .code,
        BrowserActionErrorCode::PolicyDenied
    );
    assert!(lock(&transport.calls).is_empty());

    let p0 = Arc::new(Mutex::new(false));
    let dispatcher = BrowserDispatcher::new(transport.clone())
        .with_feature_gates(BrowserFeatureGates {
            runtime_enabled: true,
            p0: false,
            p1: true,
        })
        .with_live_feature_gates({
            let p0 = p0.clone();
            move || BrowserFeatureGates {
                runtime_enabled: true,
                p0: *lock(&p0),
                p1: true,
            }
        });
    let page_id = uuid::Uuid::nil();
    let error = dispatcher
        .dispatch(
            "stop",
            json!({"pageId": page_id}),
            BrowserActionTransport::Http,
        )
        .await;
    assert!(error.is_ok());
    assert_eq!(
        dispatcher
            .dispatch(
                "scroll",
                json!({"pageId": page_id, "deltaY": 1}),
                BrowserActionTransport::Http
            )
            .await
            .unwrap_err()
            .code,
        BrowserActionErrorCode::PolicyDenied
    );
    *lock(&p0) = true;
    assert!(
        dispatcher
            .dispatch(
                "scroll",
                json!({"pageId": page_id, "deltaY": 1}),
                BrowserActionTransport::Http
            )
            .await
            .is_ok()
    );
    assert_eq!(lock(&transport.calls).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn standalone_timeout_is_typed_and_stops_waiting_on_the_runtime() {
    let transport = Arc::new(FakeTransport::default());
    *lock(&transport.delay_ms) = 5_100;
    let dispatcher = enabled_dispatcher(transport);
    let work = tokio::spawn(async move {
        dispatcher
            .dispatch("listSessions", json!({}), BrowserActionTransport::Http)
            .await
    });
    tokio::task::yield_now().await;
    advance(Duration::from_millis(5_000)).await;
    sleep(Duration::ZERO).await;
    assert_eq!(
        work.await.unwrap().unwrap_err().code,
        BrowserActionErrorCode::Timeout
    );
}

#[tokio::test]
async fn batch_revalidates_each_step_and_charges_every_mutation() {
    let transport = Arc::new(FakeTransport::default());
    let quota = Arc::new(FakeQuota::default());
    let dispatcher = enabled_dispatcher(transport.clone()).with_mutation_quota(quota.clone());
    let result = dispatcher
        .dispatch(
            "batch",
            json!({"steps": [
                {"action": "stop", "input": {"pageId": uuid::Uuid::nil()}},
                {"action": "stop", "input": {"pageId": uuid::Uuid::nil()}},
                {"action": "listSessions", "input": {}},
                {"action": "stop", "input": {"pageId": uuid::Uuid::nil()}}
            ], "stopOnError": false}),
            BrowserActionTransport::Http,
        )
        .await
        .unwrap();
    assert_eq!(result["kind"], "batch");
    assert_eq!(result["ok"], false);
    assert_eq!(result["risk"], 0);
    assert_eq!(result["steps"][2]["ok"], true);
    assert_eq!(result["steps"][3]["code"], "rate_limited");
    assert_eq!(result["stoppedEarly"], false);
    assert_eq!(
        *lock(&quota.0),
        3,
        "batch bypassed the top-level quota; each mutation must pay"
    );
    assert_eq!(lock(&transport.calls).len(), 3);
}

#[tokio::test]
async fn mcp_batch_does_not_pay_an_extra_top_level_mutation_slot() {
    for transport in [BrowserActionTransport::Http, BrowserActionTransport::Mcp] {
        let quota = Arc::new(FakeQuota::default());
        let dispatcher = enabled_dispatcher(Arc::new(FakeTransport::default()))
            .with_mutation_quota(quota.clone());
        let (batch, stop) = match transport {
            BrowserActionTransport::Mcp => ("coterm_browser_batch", "coterm_browser_stop"),
            _ => ("batch", "stop"),
        };
        let result = dispatcher
            .dispatch(
                batch,
                json!({"steps": [
                    {"action": stop, "input": {"pageId": uuid::Uuid::nil()}},
                    {"action": stop, "input": {"pageId": uuid::Uuid::nil()}}
                ]}),
                transport,
            )
            .await
            .unwrap();
        assert_eq!(result["ok"], true, "{transport:?} double-charged the batch");
        assert_eq!(
            *lock(&quota.0),
            2,
            "{transport:?} must charge once per mutation step"
        );
    }
}

#[tokio::test]
async fn batch_nested_unknown_invalid_and_stop_semantics_are_per_step() {
    let transport = Arc::new(FakeTransport::default());
    let dispatcher = enabled_dispatcher(transport.clone());
    let result = dispatcher
        .dispatch(
            "batch",
            json!({"steps": [
                {"action": "batch", "input": {"steps": []}},
                {"action": "doesNotExist", "input": {}},
                {"action": "stop", "input": {"pageId": "bad"}},
                {"action": "stop", "input": {"pageId": uuid::Uuid::nil()}}
            ], "stopOnError": false}),
            BrowserActionTransport::Http,
        )
        .await
        .unwrap();
    let steps = result["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 4);
    assert_eq!(steps[0]["code"], "policy_denied");
    assert_eq!(steps[1]["code"], "invalid_input");
    assert_eq!(steps[2]["code"], "invalid_input");
    assert_eq!(steps[3]["ok"], true);
    assert_eq!(result["stoppedEarly"], false);
    assert_eq!(
        result["risk"], 0,
        "nested/unknown steps do not inflate aggregate risk"
    );
    assert_eq!(lock(&transport.calls).len(), 1);

    let action = find_browser_action("coterm_browser_batch", BrowserActionTransport::Mcp).unwrap();
    assert_eq!(action.http_name, "batch");
    assert_eq!(action.mcp_name, "coterm_browser_batch");

    let dispatcher = enabled_dispatcher(transport.clone());
    let result = dispatcher
        .dispatch(
            "batch",
            json!({"steps": [
                {"action": "stop", "input": {"pageId": "bad"}},
                {"action": "listSessions"}
            ]}),
            BrowserActionTransport::Http,
        )
        .await
        .unwrap();
    assert_eq!(result["stopOnError"], true);
    assert_eq!(result["stoppedEarly"], true);
    assert_eq!(result["steps"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn batch_caps_large_results_without_serializing_secret_values() {
    let transport = Arc::new(FakeTransport::default());
    *lock(&transport.large_result) = true;
    let dispatcher = enabled_dispatcher(transport);
    let result = dispatcher
        .dispatch(
            "batch",
            json!({"steps": [{"action": "listSessions"}]}),
            BrowserActionTransport::Http,
        )
        .await
        .unwrap();
    let step = &result["steps"][0];
    assert_eq!(step["resultTruncated"], true);
    assert_eq!(step["result"]["truncated"], true);
    assert_eq!(step["result"]["limit"], 8_192);
    assert_eq!(
        step["result"]["serializedChars"],
        serde_json::to_string(&json!({"text": "x".repeat(9_000)}))
            .unwrap()
            .encode_utf16()
            .count()
    );
}

#[tokio::test]
async fn ipc_does_not_consume_remote_mutation_quota_but_keeps_all_other_gates() {
    let quota = Arc::new(FakeQuota::default());
    let dispatcher =
        enabled_dispatcher(Arc::new(FakeTransport::default())).with_mutation_quota(quota.clone());
    dispatcher
        .dispatch(
            "stop",
            json!({"pageId": uuid::Uuid::nil()}),
            BrowserActionTransport::Ipc,
        )
        .await
        .unwrap();
    assert_eq!(*lock(&quota.0), 0);
}

#[tokio::test]
async fn sidecar_ndjson_is_typed_bounded_and_correlated_without_runtime_access() {
    let (mut host_input, client_input) = tokio::io::duplex(16_384);
    let (client_output, mut host_output) = tokio::io::duplex(16_384);
    let host = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut line = String::new();
        BufReader::new(&mut host_output)
            .read_line(&mut line)
            .await
            .unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["protocol"], SIDECAR_PROTOCOL_VERSION);
        assert_eq!(request["op"], "execute");
        assert_eq!(request["action"], "page.navigate");
        assert!(!line.contains("playwright"));
        host_input
            .write_all(
                serde_json::to_vec(&json!({
                    "id": request["id"], "ok": false,
                    "error": {"code": "policy_denied", "message": "Blocked by native policy."}
                }))
                .unwrap()
                .as_slice(),
            )
            .await
            .unwrap();
        host_input.write_all(b"\n").await.unwrap();
    });
    let client = BrowserSidecarClient::new(client_output, client_input);
    let error = client
        .execute(
            find_browser_action("navigate", BrowserActionTransport::Http).unwrap(),
            json!({"pageId": uuid::Uuid::nil(), "url": "https://example.com"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::PolicyDenied);
    assert_eq!(error.message, "Blocked by native policy.");
    host.await.unwrap();
}

#[tokio::test]
async fn sidecar_drains_the_previous_reply_after_a_caller_timeout() {
    let release_first = Arc::new(tokio::sync::Notify::new());
    let (mut host_input, client_input) = tokio::io::duplex(16_384);
    let (client_output, mut host_output) = tokio::io::duplex(16_384);
    let host = tokio::spawn({
        let release_first = release_first.clone();
        async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let mut reader = BufReader::new(&mut host_output);
            let mut first = String::new();
            reader.read_line(&mut first).await.unwrap();
            let first: Value = serde_json::from_str(&first).unwrap();
            release_first.notified().await;
            host_input
                .write_all(
                    format!(
                        "{}\n",
                        json!({"id": first["id"], "ok": true, "result": "late"})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut second = String::new();
            reader.read_line(&mut second).await.unwrap();
            let second: Value = serde_json::from_str(&second).unwrap();
            host_input
                .write_all(
                    format!(
                        "{}\n",
                        json!({"id": second["id"], "ok": true, "result": "current"})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
    });
    let client = Arc::new(BrowserSidecarClient::new(client_output, client_input));
    let first = tokio::time::timeout(
        Duration::from_millis(1),
        client.execute(
            find_browser_action("stop", BrowserActionTransport::Http).unwrap(),
            json!({}),
        ),
    )
    .await;
    assert!(
        first.is_err(),
        "fixture caller exceeded its own tiny timeout"
    );
    release_first.notify_one();
    let result = client
        .execute(
            find_browser_action("listSessions", BrowserActionTransport::Http).unwrap(),
            json!({}),
        )
        .await
        .unwrap();
    assert_eq!(result, "current");
    host.await.unwrap();
}

#[tokio::test]
async fn sidecar_rejects_crossed_ids_unknown_errors_and_truncated_lines() {
    for (line, expected_code) in [
        (
            format!(
                "{}\n",
                json!({"id": uuid::Uuid::new_v4(), "ok": true, "result": {}})
            ),
            BrowserActionErrorCode::InternalError,
        ),
        (
            format!(
                "{}\n",
                json!({"id": "not-a-uuid", "ok": false, "error": {"code": "bypass", "message": "do not trust"}})
            ),
            BrowserActionErrorCode::InternalError,
        ),
        (
            format!("{}\n", " ".repeat(1_000_001)),
            BrowserActionErrorCode::InternalError,
        ),
    ] {
        let (mut host_input, client_input) = tokio::io::duplex(2_000_000);
        let (client_output, host_output) = tokio::io::duplex(16_384);
        let host = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let mut request = String::new();
            BufReader::new(host_output)
                .read_line(&mut request)
                .await
                .unwrap();
            host_input.write_all(line.as_bytes()).await.unwrap();
        });
        let client = BrowserSidecarClient::new(client_output, client_input);
        let error = client
            .execute(
                find_browser_action("listSessions", BrowserActionTransport::Http).unwrap(),
                json!({}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, expected_code);
        host.await.unwrap();
    }
}
