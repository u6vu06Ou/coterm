//! Production composition for memory-only session semantics.

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use coterm_contracts::{
    ErrorEnvelope,
    dto::{
        AgentApiLifecycleStatus, AgentApiScrollbackMode, AgentApiSessionWorldState, DockLayout,
        PtyState, PtyStateSource, TerminalStatus,
    },
};
use coterm_core::{
    AgentApiAttentionRow, AgentApiAttentionSource, AgentApiDockLayoutFuture, AgentApiDockSource,
    AgentApiProjectRow, AgentApiProjectSource, AgentApiSendInput, AgentApiStateService,
    AgentApiStateServiceDeps, AgentApiSubscription, AgentApiTerminalSnapshot,
    AgentApiTerminalSource, AgentApiVoiceOrchestrator, AgentApiVoiceOrchestratorDeps,
    AgentApiVoiceSend, AgentApiVoiceSettings, AgentSemanticProjector, AgentSemanticProjectorHost,
    AgentSemanticSubscription, AgentSemanticTranscript, AgentSemanticTranscriptFuture,
    AgentSemanticTranscriptMessage, AgentSemanticTranscriptProvider, AgentSemanticWorldListener,
    AppEventBus, AttentionCenter, DockSessionManager, EventChannel, PendingInteractionStore,
    SemanticTranscriptRole, SemanticTurnSummaryKind, SessionSemanticStore,
    TerminalHandoffDataSource, WorkspaceOperations,
};
use coterm_storage::Repository;
use coterm_terminal::{PtyManager, TranscriptMessageKind, TranscriptRole};
use serde_json::{Value, json};

use crate::{CommandRouter, terminal_bridge::TerminalBridge};

struct DesktopStateSources {
    manager: Arc<PtyManager>,
    attention: AttentionCenter,
    dock: DockSessionManager,
    repository: Arc<std::sync::Mutex<Repository>>,
    events: AppEventBus,
}

impl AgentApiTerminalSource for DesktopStateSources {
    fn dashboard_snapshot(&self) -> Vec<AgentApiTerminalSnapshot> {
        self.manager
            .dashboard_snapshot()
            .into_iter()
            .map(|info| {
                let pty_state = self
                    .manager
                    .get_pty_state(&info.id)
                    .unwrap_or(PtyState::Starting);
                AgentApiTerminalSnapshot {
                    id: info.id,
                    project_id: info.project_id,
                    title: info.title,
                    status: match info.status {
                        TerminalStatus::Running => AgentApiLifecycleStatus::Running,
                        TerminalStatus::Exited => AgentApiLifecycleStatus::Exited,
                    },
                    agent_profile: info.agent_profile,
                    started_at: info.started_at,
                    pty_state,
                }
            })
            .collect()
    }

    fn get_pty_state_source(&self, terminal_id: &str) -> Option<PtyStateSource> {
        self.manager.get_pty_state_source(terminal_id)
    }

    fn get_scrollback_mode(&self, terminal_id: &str) -> Option<AgentApiScrollbackMode> {
        self.manager
            .get_scrollback_mode(terminal_id)
            .map(|mode| match mode {
                "alternate-screen" => AgentApiScrollbackMode::AlternateScreen,
                _ => AgentApiScrollbackMode::Normal,
            })
    }
}

impl AgentApiAttentionSource for DesktopStateSources {
    fn list(&self) -> Vec<AgentApiAttentionRow> {
        self.attention
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|entry| AgentApiAttentionRow {
                id: entry.id,
                terminal_id: entry.terminal_id,
            })
            .collect()
    }

    fn on_attention_changed(&self, callback: Arc<dyn Fn() + Send + Sync>) -> AgentApiSubscription {
        subscribe_event(self.events.clone(), move |channel, _| {
            if channel == EventChannel::AttentionChanged {
                callback();
            }
        })
    }
}

impl AgentApiDockSource for DesktopStateSources {
    fn get_dock_layout(&self) -> AgentApiDockLayoutFuture<'_> {
        let layout = self.dock.layout().unwrap_or_default();
        Box::pin(std::future::ready(layout))
    }

    fn on_layout_changed(
        &self,
        callback: Arc<dyn Fn(DockLayout) + Send + Sync>,
    ) -> AgentApiSubscription {
        subscribe_event(self.events.clone(), move |channel, payload| {
            if channel != EventChannel::DockLayoutChanged {
                return;
            }
            if let Ok(layout) = serde_json::from_value::<DockLayout>(payload.clone()) {
                callback(layout);
            }
        })
    }
}

impl AgentApiProjectSource for DesktopStateSources {
    fn list_projects(&self) -> Vec<AgentApiProjectRow> {
        let repository = self
            .repository
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        repository
            .list_projects()
            .unwrap_or_default()
            .into_iter()
            .map(|project| AgentApiProjectRow {
                id: project.id,
                name: project.name,
            })
            .collect()
    }
}

fn subscribe_event(
    events: AppEventBus,
    callback: impl Fn(EventChannel, &serde_json::Value) + Send + Sync + 'static,
) -> AgentApiSubscription {
    let mut receiver = events.subscribe();
    let worker = tauri::async_runtime::spawn(async move {
        loop {
            match receiver.recv().await {
                Ok(event) => callback(event.channel, &event.payload),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    Box::new(move || worker.abort())
}

struct TerminalVoiceSender {
    terminals: TerminalBridge,
}

impl AgentApiVoiceSend for TerminalVoiceSender {
    fn send_to_session(&self, input: AgentApiSendInput) -> Result<(), String> {
        self.terminals
            .write(serde_json::json!({
                "terminalId": input.terminal_id,
                "data": format!("{}\r", input.message),
                "source": "automation",
                "clientMutationId": input.client_mutation_id,
            }))
            .map(|_| ())
            .map_err(|error| error.error.message)
    }
}

struct DesktopSemanticHost {
    terminals: TerminalBridge,
    state: Arc<AgentApiStateService>,
    events: AppEventBus,
}

impl DesktopSemanticHost {
    fn world_snapshot(&self) -> Vec<AgentApiSessionWorldState> {
        self.state.get_world_state()
    }
}

impl AgentSemanticProjectorHost for DesktopSemanticHost {
    fn get_world_state(&self) -> Vec<AgentApiSessionWorldState> {
        self.world_snapshot()
    }

    fn on_world_changed(&self, listener: AgentSemanticWorldListener) -> AgentSemanticSubscription {
        let events = self.events.clone();
        self.state.subscribe_world(Arc::new(move |snapshot| {
            listener(snapshot.clone());
            events.emit(EventChannel::AgentApiWorldChanged, json!(snapshot));
        }))
    }

    fn get_transcript(&self, terminal_id: &str) -> AgentSemanticTranscriptFuture<'_> {
        let terminals = self.terminals.clone();
        let terminal_id = terminal_id.to_owned();
        Box::pin(async move {
            let transcript = terminals
                .native_transcript(&terminal_id)
                .await
                .map_err(|_| ())?;
            Ok(AgentSemanticTranscript {
                provider: semantic_transcript_provider(transcript.provider),
                resolved: matches!(
                    transcript.status,
                    coterm_terminal::SessionStatus::Ready | coterm_terminal::SessionStatus::Empty
                ),
                updated_at: Some(transcript.updated_at),
                messages: transcript
                    .messages
                    .into_iter()
                    .map(|message| AgentSemanticTranscriptMessage {
                        role: match message.role {
                            TranscriptRole::User => SemanticTranscriptRole::User,
                            TranscriptRole::Assistant => SemanticTranscriptRole::Assistant,
                        },
                        kind: match message.kind {
                            TranscriptMessageKind::Message => SemanticTurnSummaryKind::Message,
                            TranscriptMessageKind::TurnSummary => {
                                SemanticTurnSummaryKind::TurnSummary
                            }
                        },
                        text: message.text,
                        timestamp: message.timestamp,
                        model: message.model,
                    })
                    .collect(),
            })
        })
    }

    fn get_screen_text(&self, terminal_id: &str) -> Option<String> {
        self.terminals.screen_text(terminal_id)
    }
}

pub struct SemanticDesktopServices {
    projector: Arc<AgentSemanticProjector>,
    host: Arc<DesktopSemanticHost>,
    state: Arc<AgentApiStateService>,
    voice: Arc<AgentApiVoiceOrchestrator>,
}

impl SemanticDesktopServices {
    pub fn start(
        operations: WorkspaceOperations,
        terminals: TerminalBridge,
        events: AppEventBus,
    ) -> Arc<Self> {
        let (manager, attention, dock) = terminals.agent_api_state_parts();
        let sources = Arc::new(DesktopStateSources {
            manager,
            attention,
            dock,
            repository: operations.repository_handle(),
            events: events.clone(),
        });
        let state = AgentApiStateService::new(AgentApiStateServiceDeps::new(
            events.clone(),
            sources.clone(),
            sources.clone(),
            sources.clone(),
            sources,
        ));
        tauri::async_runtime::block_on(state.start());

        let host = Arc::new(DesktopSemanticHost {
            terminals: terminals.clone(),
            state: state.clone(),
            events: events.clone(),
        });
        let semantic_store = Arc::new(SessionSemanticStore::new());
        let pending_store = Arc::new(PendingInteractionStore::default());
        let voice = Arc::new(AgentApiVoiceOrchestrator::new(
            AgentApiVoiceOrchestratorDeps::new(
                state.clone(),
                pending_store.clone(),
                Arc::new(TerminalVoiceSender {
                    terminals: terminals.clone(),
                }),
                {
                    let operations = operations.clone();
                    Arc::new(move || {
                        AgentApiVoiceSettings::from_settings(
                            &operations.get_settings().unwrap_or(Value::Null),
                        )
                    })
                },
            ),
        ));
        let projector = AgentSemanticProjector::new(
            host.clone(),
            events,
            semantic_store,
            pending_store,
            system_millis,
        );
        // Tauri's synchronous setup callback is outside Tokio's thread-local
        // context. Enter its runtime for core-owned subscriptions and tasks.
        tauri::async_runtime::block_on(async { projector.start() });
        Arc::new(Self {
            projector,
            host,
            state,
            voice,
        })
    }

    pub fn projector(&self) -> Arc<AgentSemanticProjector> {
        self.projector.clone()
    }

    pub fn world_state(&self) -> Arc<AgentApiStateService> {
        self.state.clone()
    }

    pub fn voice(&self) -> Arc<AgentApiVoiceOrchestrator> {
        self.voice.clone()
    }
}

impl Drop for SemanticDesktopServices {
    fn drop(&mut self) {
        self.projector.dispose();
        self.state.dispose();
    }
}

pub fn register_semantic_commands(
    router: &CommandRouter,
    services: Arc<SemanticDesktopServices>,
) -> Result<(), ErrorEnvelope> {
    let world_services = services.clone();
    router.register("agentapi:world-snapshot", move |_| {
        let services = world_services.clone();
        std::future::ready(
            serde_json::to_value(services.host.world_snapshot()).map_err(|_| {
                ErrorEnvelope::new("SERIALIZATION_FAILED", "World-state serialization failed.")
            }),
        )
    })?;
    router.register("agentapi:semantic-state", move |input| {
        let services = services.clone();
        async move {
            let value = match input.get("terminalId").and_then(Value::as_str) {
                Some(terminal_id) if !terminal_id.is_empty() => {
                    services.projector.refresh_transcript(terminal_id).await;
                    serde_json::to_value(services.projector.semantic_state(terminal_id))
                }
                _ => Ok(Value::Null),
            };
            value.map_err(|_| {
                ErrorEnvelope::new(
                    "SERIALIZATION_FAILED",
                    "Semantic-state serialization failed.",
                )
            })
        }
    })?;
    Ok(())
}

fn semantic_transcript_provider(
    provider: coterm_terminal::SessionProvider,
) -> AgentSemanticTranscriptProvider {
    match provider {
        coterm_terminal::SessionProvider::Claude => AgentSemanticTranscriptProvider::Claude,
        coterm_terminal::SessionProvider::Codex => AgentSemanticTranscriptProvider::Codex,
        coterm_terminal::SessionProvider::Agy => AgentSemanticTranscriptProvider::Agy,
        coterm_terminal::SessionProvider::Unsupported => AgentSemanticTranscriptProvider::Unknown,
    }
}

fn system_millis() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_host_maps_every_transcript_provider_including_agy() {
        for (input, expected) in [
            (
                coterm_terminal::SessionProvider::Claude,
                AgentSemanticTranscriptProvider::Claude,
            ),
            (
                coterm_terminal::SessionProvider::Codex,
                AgentSemanticTranscriptProvider::Codex,
            ),
            (
                coterm_terminal::SessionProvider::Agy,
                AgentSemanticTranscriptProvider::Agy,
            ),
            (
                coterm_terminal::SessionProvider::Unsupported,
                AgentSemanticTranscriptProvider::Unknown,
            ),
        ] {
            assert_eq!(semantic_transcript_provider(input), expected);
        }
    }

    #[test]
    fn semantic_services_start_from_tauri_setup_without_a_tokio_context() {
        let temporary = tempfile::tempdir().unwrap();
        let events = AppEventBus::default();
        let repository = Repository::open(temporary.path().join("workspace.sqlite")).unwrap();
        let operations = WorkspaceOperations::new(
            repository,
            "1.5.80".to_owned(),
            temporary.path().to_path_buf(),
            events.clone(),
        );
        let terminals = TerminalBridge::new(&operations, events.clone()).unwrap();

        let services = SemanticDesktopServices::start(operations, terminals, events);

        assert!(services.host.world_snapshot().is_empty());
    }
}
