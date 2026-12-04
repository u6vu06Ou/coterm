//! General RPC adapter for one-shot semantic transcript hydration.
//!
//! Production composition wraps its existing operations with this decorator; all other RPC
//! methods retain exactly one dispatch to the original service.

use std::sync::Arc;

use async_trait::async_trait;
use coterm_core::AgentSemanticProjector;
use serde_json::Value;

use crate::server::{WebOperationError, WebOperationOutcome, WebOperations};

pub struct AgentSemanticWebOperations {
    operations: Arc<dyn WebOperations>,
    projector: Arc<AgentSemanticProjector>,
}

impl AgentSemanticWebOperations {
    pub fn new(operations: Arc<dyn WebOperations>, projector: Arc<AgentSemanticProjector>) -> Self {
        Self {
            operations,
            projector,
        }
    }
}

#[async_trait]
impl WebOperations for AgentSemanticWebOperations {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        if method != "getAgentApiSemanticState" {
            return self.operations.call(method, args).await;
        }
        let Some(terminal_id) = args
            .first()
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return Ok(WebOperationOutcome::Value(Value::Null));
        };
        self.projector.refresh_transcript(terminal_id).await;
        let state = self.projector.semantic_state(terminal_id);
        let value = serde_json::to_value(state)
            .map_err(|_| WebOperationError::new("Semantic state serialization failed."))?;
        Ok(WebOperationOutcome::Value(value))
    }
}
