//! Fixed desktop command surface for the main-owned interaction broker.

use std::sync::Arc;

use coterm_contracts::ErrorEnvelope;
use coterm_contracts::dto::NormalizedEvent;
use coterm_core::{AppEventBus, ApprovalBroker, EventChannel};

use crate::terminal_bridge::TerminalBridge;
use serde_json::Value;

use crate::CommandRouter;

pub(crate) fn install_interaction_terminal_routing(
    approvals: &Arc<ApprovalBroker>,
    terminals: &TerminalBridge,
    events: &AppEventBus,
) {
    let signal_terminals = terminals.clone();
    // The broker owns this listener for the desktop lifetime. Dropping the
    // unsubscribe closure is harmless; invoking it would unregister the hook.
    let _unsubscribe = approvals.on_signal(move |signal| {
        signal_terminals.apply_broker_signal(&signal);
    });

    let provider_terminals = terminals.clone();
    let mut provider_events = events.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            match provider_events.recv().await {
                Ok(event) if event.channel == EventChannel::Stream => {
                    if let Ok(event) = serde_json::from_value::<NormalizedEvent>(event.payload) {
                        provider_terminals.apply_provider_event(&event);
                    }
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

pub(crate) fn register_interaction_commands(
    router: &CommandRouter,
    approvals: Arc<ApprovalBroker>,
) -> Result<(), ErrorEnvelope> {
    let approval_broker = Arc::clone(&approvals);
    router.register("approval:resolve", move |input| {
        let approvals = Arc::clone(&approval_broker);
        async move {
            approvals
                .resolve_approval_command(field(input))
                .map(|()| Value::Null)
                .map_err(invalid_input)
        }
    })?;
    router.register("user-input:resolve", move |input| {
        let approvals = Arc::clone(&approvals);
        async move {
            approvals
                .resolve_user_input_command(field(input))
                .map(|()| Value::Null)
                .map_err(invalid_input)
        }
    })?;
    Ok(())
}

fn field(input: Value) -> Value {
    input
        .as_object()
        .and_then(|object| object.get("input"))
        .cloned()
        .unwrap_or(Value::Null)
}

fn invalid_input(error: coterm_core::InteractionInputError) -> ErrorEnvelope {
    ErrorEnvelope::new("INVALID_INPUT", error.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use coterm_core::ProviderApprovalDecision;

    #[tokio::test]
    async fn interaction_commands_resolve_desktop_provider_requests() {
        let router = CommandRouter::default();
        let approvals = Arc::new(ApprovalBroker::new());
        register_interaction_commands(&router, Arc::clone(&approvals)).unwrap();

        let approval = approvals.request();
        assert_eq!(
            router
                .invoke(
                    "approval:resolve",
                    json!({"input":{"requestId":approval.request_id,"decision":"acceptForSession"}}),
                )
                .await
                .unwrap(),
            Value::Null
        );
        assert_eq!(
            approval.decision.await,
            ProviderApprovalDecision::AcceptForSession
        );

        let input = approvals.request_input();
        assert_eq!(
            router
                .invoke(
                    "user-input:resolve",
                    json!({"input":{"requestId":input.request_id,"answers":{"q":["answer"]}}}),
                )
                .await
                .unwrap(),
            Value::Null
        );
        assert_eq!(
            input.answers.await,
            Some(BTreeMap::from([(
                "q".to_owned(),
                vec!["answer".to_owned()]
            )]))
        );
    }

    #[tokio::test]
    async fn interaction_commands_keep_duplicate_success_and_invalid_input_typed() {
        let router = CommandRouter::default();
        let approvals = Arc::new(ApprovalBroker::new());
        register_interaction_commands(&router, approvals).unwrap();

        assert_eq!(
            router
                .invoke(
                    "approval:resolve",
                    json!({"input":{"requestId":"already-resolved","decision":"cancel"}}),
                )
                .await
                .unwrap(),
            Value::Null
        );
        let error = router
            .invoke(
                "user-input:resolve",
                json!({"input":{"requestId":"bad","answers":null,"unexpected":true}}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.error.code, "INVALID_INPUT");
    }
}
