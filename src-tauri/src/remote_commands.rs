//! Desktop-owned remote machine commands and direct Tauri/web event forwarding.
//! The Web bridge allowlists only machine listing and pane operations; machine
//! administration stays desktop-only. Token-gated Agent API routes reuse these
//! same handlers through `RemoteAgentCommandApi`.

use std::path::Path;

use async_trait::async_trait;
use coterm_contracts::ErrorEnvelope;
use coterm_core::{AppEventBus, EventChannel};
use coterm_remote::{AddMachineInput, RemoteError, RemoteEvent, RemoteHub};
use coterm_web::agent_api::{AgentRemoteError, AgentRemoteOperation, AgentRemoteOperations};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tauri::{AppHandle, Emitter, Runtime};

use crate::command_surface::CommandRouter;
use crate::remote_host::{RemoteHost, RemoteHostStartInput};
use crate::remote_mailbox::{RemoteMailbox, pane_id};
use crate::terminal_bridge::TerminalBridge;

#[derive(Clone)]
pub struct RemoteDesktopRuntime {
    hub: RemoteHub,
    mailbox: std::sync::Arc<RemoteMailbox>,
    host: std::sync::Arc<RemoteHost>,
}

impl RemoteDesktopRuntime {
    pub async fn production<R: Runtime>(
        app: AppHandle<R>,
        router: &CommandRouter,
        user_data_dir: &Path,
        events: AppEventBus,
    ) -> Result<Self, RemoteError> {
        let hub = RemoteHub::new(user_data_dir)?;
        hub.start_saved().await?;
        let mailbox = RemoteMailbox::new(hub.clone());
        let host = RemoteHost::new(user_data_dir);
        register_remote_commands(router, &hub, &mailbox, &host)?;
        install_remote_event_forwarding(app, &hub, events);
        Ok(Self { hub, mailbox, host })
    }

    pub fn install_agent_mail(&self, bridge: &TerminalBridge) {
        self.mailbox.install(bridge);
        self.host.set_desktop_manager(bridge.pty_manager());
        self.host.start_saved();
    }

    pub async fn shutdown(&self) {
        self.host.shutdown().await;
        self.hub.shutdown().await;
    }
}

/// Agent API transport adapter. Every remote HTTP route enters the same
/// registered handlers as the fixed Tauri command surface.
pub struct RemoteAgentCommandApi {
    router: CommandRouter,
}

impl RemoteAgentCommandApi {
    pub fn new(router: CommandRouter) -> Self {
        Self { router }
    }
}

#[async_trait]
impl AgentRemoteOperations for RemoteAgentCommandApi {
    async fn invoke(
        &self,
        operation: AgentRemoteOperation,
        input: Value,
    ) -> Result<Value, AgentRemoteError> {
        self.router
            .invoke(operation.command_name(), input)
            .await
            .map_err(|error| AgentRemoteError {
                code: error.error.code,
                message: error.error.message,
            })
    }
}

pub fn register_remote_commands(
    router: &CommandRouter,
    hub: &RemoteHub,
    mailbox: &std::sync::Arc<RemoteMailbox>,
    host: &std::sync::Arc<RemoteHost>,
) -> Result<(), RemoteError> {
    register(router, "remote:machines:list", {
        let hub = hub.clone();
        move |_| {
            let hub = hub.clone();
            async move { to_value(hub.list_machines().await) }
        }
    })?;
    register(router, "remote:machine:add", {
        let hub = hub.clone();
        let mailbox = std::sync::Arc::clone(mailbox);
        move |input| {
            let hub = hub.clone();
            let mailbox = std::sync::Arc::clone(&mailbox);
            async move {
                let input: AddMachineInput = parse(input, "input")?;
                let machine = hub.add_machine(input).await.map_err(remote_error)?;
                mailbox.note_machine(&machine);
                to_value(machine)
            }
        }
    })?;
    register(router, "remote:machine:remove", {
        let hub = hub.clone();
        let mailbox = std::sync::Arc::clone(mailbox);
        move |input| {
            let hub = hub.clone();
            let mailbox = std::sync::Arc::clone(&mailbox);
            async move {
                let machine_id = string_arg(&input, "machineId")?;
                hub.remove_machine(machine_id).await.map_err(remote_error)?;
                mailbox.forget_machine(machine_id);
                Ok(Value::Null)
            }
        }
    })?;
    register(router, "remote:terminals:list", {
        let hub = hub.clone();
        let mailbox = std::sync::Arc::clone(mailbox);
        move |input| {
            let hub = hub.clone();
            let mailbox = std::sync::Arc::clone(&mailbox);
            async move {
                let machine_id = string_arg(&input, "machineId")?;
                let terminals = hub.list_terminals(machine_id).await.map_err(remote_error)?;
                for info in &terminals {
                    mailbox.register(info.clone());
                }
                to_value(terminals)
            }
        }
    })?;
    register(router, "remote:terminal:open", {
        let hub = hub.clone();
        let mailbox = std::sync::Arc::clone(mailbox);
        move |input| {
            let hub = hub.clone();
            let mailbox = std::sync::Arc::clone(&mailbox);
            async move {
                let input: OpenInput = parse(input, "input")?;
                let info = hub
                    .open_terminal(&input.machine_id, input.cols, input.rows)
                    .await
                    .map_err(remote_error)?;
                mailbox.register(info.clone());
                to_value(info)
            }
        }
    })?;
    register(router, "remote:terminal:attach", {
        let hub = hub.clone();
        let mailbox = std::sync::Arc::clone(mailbox);
        move |input| {
            let hub = hub.clone();
            let mailbox = std::sync::Arc::clone(&mailbox);
            async move {
                let input: TerminalInput = parse(input, "input")?;
                if mailbox
                    .state(&pane_id(&input.machine_id, &input.terminal_id))
                    .is_none()
                {
                    mailbox
                        .sync_machine(&input.machine_id)
                        .await
                        .map_err(remote_error)?;
                } else {
                    hub.attach_terminal(&input.machine_id, &input.terminal_id)
                        .await
                        .map_err(remote_error)?;
                }
                Ok(Value::Null)
            }
        }
    })?;
    register(router, "remote:terminal:write", {
        let hub = hub.clone();
        move |input| {
            let hub = hub.clone();
            async move {
                let input: WriteInput = parse(input, "input")?;
                hub.write(&input.base.machine_id, &input.base.terminal_id, input.data)
                    .await
                    .map_err(remote_error)?;
                Ok(Value::Null)
            }
        }
    })?;
    register(router, "remote:terminal:resize", {
        let hub = hub.clone();
        move |input| {
            let hub = hub.clone();
            async move {
                let input: ResizeInput = parse(input, "input")?;
                hub.resize(
                    &input.base.machine_id,
                    &input.base.terminal_id,
                    input.cols,
                    input.rows,
                )
                .await
                .map_err(remote_error)?;
                Ok(Value::Null)
            }
        }
    })?;
    register(router, "remote:terminal:detach", {
        let hub = hub.clone();
        move |input| {
            let hub = hub.clone();
            async move {
                let input: TerminalInput = parse(input, "input")?;
                hub.detach_terminal(&input.machine_id, &input.terminal_id)
                    .await
                    .map_err(remote_error)?;
                Ok(Value::Null)
            }
        }
    })?;
    register(router, "remote:terminal:close", {
        let hub = hub.clone();
        move |input| {
            let hub = hub.clone();
            async move {
                let input: TerminalInput = parse(input, "input")?;
                hub.close_terminal(&input.machine_id, &input.terminal_id)
                    .await
                    .map_err(remote_error)?;
                Ok(Value::Null)
            }
        }
    })?;
    register(router, "remote:host:status", {
        let host = std::sync::Arc::clone(host);
        move |_| {
            let host = std::sync::Arc::clone(&host);
            async move { to_value(host.status().await) }
        }
    })?;
    register(router, "remote:host:start", {
        let host = std::sync::Arc::clone(host);
        move |input| {
            let host = std::sync::Arc::clone(&host);
            async move {
                let input: RemoteHostStartInput = parse(input, "input")?;
                to_value(host.start(input).await.map_err(remote_error)?)
            }
        }
    })?;
    register(router, "remote:host:stop", {
        let host = std::sync::Arc::clone(host);
        move |_| {
            let host = std::sync::Arc::clone(&host);
            async move { to_value(host.stop().await.map_err(remote_error)?) }
        }
    })?;
    register(router, "remote:host:pair", {
        let host = std::sync::Arc::clone(host);
        move |_| {
            let host = std::sync::Arc::clone(&host);
            async move { to_value(host.pair().await.map_err(remote_error)?) }
        }
    })?;
    Ok(())
}

fn register<F, Fut>(
    router: &CommandRouter,
    command: &'static str,
    handler: F,
) -> Result<(), RemoteError>
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Value, ErrorEnvelope>> + Send + 'static,
{
    router
        .register(command, handler)
        .map_err(|error| RemoteError::Unavailable(error.error.message))
}

fn install_remote_event_forwarding<R: Runtime>(
    app: AppHandle<R>,
    hub: &RemoteHub,
    events: AppEventBus,
) {
    let mut remote_events = hub.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            match remote_events.recv().await {
                Ok(event) => {
                    let (name, channel, payload) = match event {
                        RemoteEvent::MachineStatus { machine } => (
                            "remote:machine-status",
                            EventChannel::RemoteMachineStatus,
                            to_event_value(machine),
                        ),
                        RemoteEvent::TerminalOpened { terminal } => (
                            "remote:terminal-opened",
                            EventChannel::RemoteTerminalOpened,
                            to_event_value(terminal),
                        ),
                        RemoteEvent::TerminalOutput { event } => (
                            "remote:terminal-output",
                            EventChannel::RemoteTerminalOutput,
                            to_event_value(event),
                        ),
                        RemoteEvent::TerminalState { event } => (
                            "remote:terminal-state",
                            EventChannel::RemoteTerminalState,
                            to_event_value(event),
                        ),
                        RemoteEvent::TerminalPtyState { .. } | RemoteEvent::RemoteMail { .. } => {
                            continue;
                        }
                    };
                    events.emit(channel, payload.clone());
                    if let Err(error) = app.emit(name, payload) {
                        tracing::warn!(
                            target = "coterm::remote",
                            %error,
                            event = name,
                            "Could not forward a remote-machine event"
                        );
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        target = "coterm::remote",
                        skipped,
                        "Remote event receiver lagged"
                    );
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

fn to_event_value(value: impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or_else(|_| Value::Null)
}

fn to_value(value: impl serde::Serialize) -> Result<Value, ErrorEnvelope> {
    serde_json::to_value(value)
        .map_err(|error| ErrorEnvelope::new("REMOTE_SERIALIZATION_FAILED", error.to_string()))
}

fn parse<T: DeserializeOwned>(mut outer: Value, name: &str) -> Result<T, ErrorEnvelope> {
    let input = outer
        .as_object_mut()
        .and_then(|outer| outer.remove(name))
        .unwrap_or(Value::Null);
    serde_json::from_value(input).map_err(|error| invalid_arguments(error.to_string()))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenInput {
    machine_id: String,
    cols: u16,
    rows: u16,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalInput {
    machine_id: String,
    terminal_id: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteInput {
    #[serde(flatten)]
    base: TerminalInput,
    data: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResizeInput {
    #[serde(flatten)]
    base: TerminalInput,
    cols: u16,
    rows: u16,
}

fn string_arg<'a>(input: &'a Value, name: &str) -> Result<&'a str, ErrorEnvelope> {
    input
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_arguments(format!("Missing {name}.")))
}

fn invalid_arguments(message: String) -> ErrorEnvelope {
    ErrorEnvelope::new("INVALID_COMMAND_ARGUMENTS", message)
}

fn remote_error(error: RemoteError) -> ErrorEnvelope {
    let code = if error.is_pairing_revoked() {
        "REMOTE_PAIRING_REVOKED"
    } else {
        match &error {
            RemoteError::InvalidInput(_) => "REMOTE_INVALID_INPUT",
            RemoteError::Unavailable(_) => "REMOTE_UNAVAILABLE",
            RemoteError::Http {
                status: 400..=499, ..
            } => "REMOTE_REQUEST_REJECTED",
            _ => "REMOTE_OPERATION_FAILED",
        }
    };
    ErrorEnvelope::new(code, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::remote_error;
    use coterm_remote::RemoteError;

    #[test]
    fn revoked_tokens_have_a_stable_typed_ipc_error() {
        let envelope = remote_error(RemoteError::PairingRevoked);
        assert_eq!(envelope.error.code, "REMOTE_PAIRING_REVOKED");
        assert_eq!(
            envelope.error.message,
            "pairing revoked — re-add the machine"
        );
    }
}
