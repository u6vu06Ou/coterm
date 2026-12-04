use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use coterm_contracts::dto::{AgentApiScrollbackMode, DockLayout, PtyStateSource};
use coterm_core::{
    AgentApiAttentionRow, AgentApiAttentionSource, AgentApiDockLayoutFuture, AgentApiDockSource,
    AgentApiProjectRow, AgentApiProjectSource, AgentApiSendInput, AgentApiStateService,
    AgentApiStateServiceDeps, AgentApiSubscription, AgentApiTerminalSnapshot,
    AgentApiTerminalSource, AgentApiVoiceOrchestrator, AgentApiVoiceOrchestratorDeps,
    AgentApiVoiceSend, AgentApiVoiceSettings, AppEventBus, EventChannel, PendingInteractionStore,
};
use coterm_web::{
    orchestration::AgentOrchestrationWebOperations,
    server::{WebOperationError, WebOperationOutcome, WebOperations},
};
use serde_json::{Value, json};

struct EmptySources;

impl AgentApiTerminalSource for EmptySources {
    fn dashboard_snapshot(&self) -> Vec<AgentApiTerminalSnapshot> {
        Vec::new()
    }

    fn get_pty_state_source(&self, _terminal_id: &str) -> Option<PtyStateSource> {
        None
    }

    fn get_scrollback_mode(&self, _terminal_id: &str) -> Option<AgentApiScrollbackMode> {
        None
    }
}

impl AgentApiAttentionSource for EmptySources {
    fn list(&self) -> Vec<AgentApiAttentionRow> {
        Vec::new()
    }

    fn on_attention_changed(&self, _callback: Arc<dyn Fn() + Send + Sync>) -> AgentApiSubscription {
        Box::new(|| {})
    }
}

impl AgentApiDockSource for EmptySources {
    fn get_dock_layout(&self) -> AgentApiDockLayoutFuture<'_> {
        Box::pin(std::future::ready(DockLayout::default()))
    }

    fn on_layout_changed(
        &self,
        _callback: Arc<dyn Fn(DockLayout) + Send + Sync>,
    ) -> AgentApiSubscription {
        Box::new(|| {})
    }
}

impl AgentApiProjectSource for EmptySources {
    fn list_projects(&self) -> Vec<AgentApiProjectRow> {
        Vec::new()
    }
}

struct NeverSend;
impl AgentApiVoiceSend for NeverSend {
    fn send_to_session(&self, _input: AgentApiSendInput) -> Result<(), String> {
        panic!("fast intent must not write to a terminal")
    }
}

struct DelegatedOperations(AtomicUsize);

#[async_trait]
impl WebOperations for DelegatedOperations {
    async fn call(
        &self,
        method: &str,
        _args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(WebOperationOutcome::Value(json!({ "method": method })))
    }
}

#[tokio::test]
async fn agent_orchestration_rpc_shares_world_state_voice_and_single_delegate() {
    let events = AppEventBus::default();
    let sources = Arc::new(EmptySources);
    let world_state = AgentApiStateService::new(AgentApiStateServiceDeps::new(
        events.clone(),
        sources.clone(),
        sources.clone(),
        sources.clone(),
        sources,
    ));
    world_state.start().await;
    let voice = Arc::new(AgentApiVoiceOrchestrator::new(
        AgentApiVoiceOrchestratorDeps::new(
            world_state.clone(),
            Arc::new(PendingInteractionStore::new()),
            Arc::new(NeverSend),
            Arc::new(|| AgentApiVoiceSettings {
                voice_agent: false,
                response_language: "zh-TW".to_owned(),
            }),
        ),
    ));
    let delegated = Arc::new(DelegatedOperations(AtomicUsize::new(0)));
    let operations =
        AgentOrchestrationWebOperations::new(delegated.clone(), world_state.clone(), voice);

    let terminal_id = uuid::Uuid::new_v4().to_string();
    events.emit(
        EventChannel::PtyStateChanged,
        json!({
            "terminalId": terminal_id,
            "projectId": uuid::Uuid::new_v4().to_string(),
            "previousState": "starting",
            "state": "running",
            "source": "process"
        }),
    );
    for _ in 0..100 {
        if world_state.get_world_state().len() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let WebOperationOutcome::Value(world) = operations
        .call("getAgentApiWorldSnapshot", Vec::new())
        .await
        .unwrap()
    else {
        panic!("world snapshot must be defined")
    };
    let rows = world.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["terminalId"], Value::String(terminal_id));
    assert_eq!(rows[0]["displayState"], "running");

    let WebOperationOutcome::Value(turn) = operations
        .call(
            "agentapiVoiceTurn",
            vec![json!({ "utterance": "有幾個在跑" })],
        )
        .await
        .unwrap()
    else {
        panic!("voice turn must be defined")
    };
    assert_eq!(turn["source"], "fast");
    assert!(turn["text"].as_str().unwrap().contains("1 個視窗"));

    let WebOperationOutcome::Value(interruption) = operations
        .call("interruptAgentApiVoice", Vec::new())
        .await
        .unwrap()
    else {
        panic!("interrupt must be defined")
    };
    assert_eq!(interruption["epoch"], 2);
    assert_eq!(interruption["aborted"], false);

    let WebOperationOutcome::Value(other) =
        operations.call("getDockLayout", Vec::new()).await.unwrap()
    else {
        panic!("delegate must be defined")
    };
    assert_eq!(other, json!({ "method": "getDockLayout" }));
    assert_eq!(delegated.0.load(Ordering::SeqCst), 1);
}
