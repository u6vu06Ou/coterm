//! Desktop/mobile RPC adapter for the shared metadata-only world state and
//! typed voice orchestrator. All unrelated methods retain exactly one dispatch.

use std::sync::Arc;

use async_trait::async_trait;
use coterm_core::{AgentApiStateService, AgentApiVoiceOrchestrator};
use serde_json::Value;

use crate::server::{WebOperationError, WebOperationOutcome, WebOperations};

pub struct AgentOrchestrationWebOperations {
    operations: Arc<dyn WebOperations>,
    world_state: Arc<AgentApiStateService>,
    voice: Arc<AgentApiVoiceOrchestrator>,
}

impl AgentOrchestrationWebOperations {
    pub fn new(
        operations: Arc<dyn WebOperations>,
        world_state: Arc<AgentApiStateService>,
        voice: Arc<AgentApiVoiceOrchestrator>,
    ) -> Self {
        Self {
            operations,
            world_state,
            voice,
        }
    }
}

fn serialized<T: serde::Serialize>(value: T) -> Result<WebOperationOutcome, WebOperationError> {
    serde_json::to_value(value)
        .map(WebOperationOutcome::Value)
        .map_err(|_| WebOperationError::new("Agent orchestration serialization failed."))
}

#[async_trait]
impl WebOperations for AgentOrchestrationWebOperations {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        match method {
            "getAgentApiWorldSnapshot" => serialized(self.world_state.get_world_state()),
            "agentapiVoiceTurn" => {
                let utterance = args
                    .first()
                    .and_then(Value::as_object)
                    .and_then(|input| input.get("utterance"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| WebOperationError::new("Invalid voice utterance."))?;
                let result = self
                    .voice
                    .turn(utterance)
                    .await
                    .map_err(|error| WebOperationError::new(error.to_string()))?;
                serialized(result)
            }
            "interruptAgentApiVoice" => serialized(self.voice.interrupt()),
            _ => self.operations.call(method, args).await,
        }
    }
}
