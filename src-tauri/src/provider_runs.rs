//! Native message, terminal-agent and council lifecycle composition.
//!
//! Tauri commands and web RPC own no provider state. Both call this service,
//! which shares the canonical repository, event bus, approval broker, settings
//! resolvers and provider detector with the rest of the desktop host.

use std::{
    fmt::Display,
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use coterm_contracts::{
    ErrorEnvelope,
    dto::{CouncilInput, MessageInput, TerminalCommandInput},
};
use coterm_core::{
    AppEventBus, ApprovalBroker, CheckpointManager, HandoffManager, ProviderAdapter,
    RunCapabilityDetector, RunCoordinator, RunCoordinatorError, WorkspaceOperations,
};
use coterm_providers::{
    ClaudeAdapter, CodexAppServer, CouncilScheduler,
    capability_detector::ProviderDetector,
    profiles_config::{DEFAULT_PROXY_URL, ProfileTable, build_active_profiles},
};
use serde_json::Value;

use crate::{
    CommandRouter,
    provider_commands::{detect_from_settings, launch_configuration},
};

pub(crate) fn agent_sdk_script_path(
    packaged: bool,
    resource_dir: &Path,
    application_root: &Path,
) -> PathBuf {
    if packaged {
        resource_dir
            .join("claude-agent-sdk")
            .join("claude-agent-sdk-sidecar.mjs")
    } else {
        application_root.join("tools/claude-agent-sdk-sidecar.mjs")
    }
}

pub(crate) struct NativeProviderRuns {
    workspace: WorkspaceOperations,
    runs: Arc<RunCoordinator>,
    council: Arc<CouncilScheduler>,
}

impl NativeProviderRuns {
    pub fn new(
        workspace: &WorkspaceOperations,
        events: AppEventBus,
        approvals: Arc<ApprovalBroker>,
        detector: Arc<ProviderDetector>,
        agent_sdk_script_path: &Path,
    ) -> Self {
        let claude = Arc::new(
            ClaudeAdapter::new(
                {
                    let workspace = workspace.clone();
                    move || profile_configuration(&workspace).1
                },
                {
                    let workspace = workspace.clone();
                    move || profile_configuration(&workspace).0
                },
            )
            .with_agent_sdk_runtime(
                approvals.clone(),
                PathBuf::from("node"),
                agent_sdk_script_path,
            ),
        );
        let mut adapters = vec![claude.clone() as Arc<dyn ProviderAdapter>];
        for profile_id in [
            "codex-official",
            "codex-local-main",
            "codex-local-long",
            "codex-local-long2",
            "codex-local-max",
        ] {
            let adapter = CodexAppServer::new(profile_id, approvals.clone());
            let adapter = if profile_id == "codex-official" {
                adapter
            } else {
                adapter.with_profile_resolvers(
                    {
                        let workspace = workspace.clone();
                        move || profile_configuration(&workspace).1
                    },
                    {
                        let workspace = workspace.clone();
                        move || profile_configuration(&workspace).0
                    },
                )
            };
            adapters.push(Arc::new(adapter) as Arc<dyn ProviderAdapter>);
        }
        let repository = workspace.repository_handle();
        let runs = Arc::new(
            RunCoordinator::new(
                repository.clone(),
                events.clone(),
                adapters,
                Arc::new(HandoffManager::new(repository.clone())),
            )
            .with_checkpointer(Arc::new(CheckpointManager::new(workspace)))
            .with_capability_detector(Arc::new(NativeRunCapabilities { detector })),
        );
        let council = Arc::new(CouncilScheduler::new(
            repository,
            events,
            claude as Arc<dyn ProviderAdapter>,
        ));
        Self {
            workspace: workspace.clone(),
            runs,
            council,
        }
    }

    #[cfg(test)]
    fn with_adapters(
        workspace: &WorkspaceOperations,
        events: AppEventBus,
        claude: Arc<dyn ProviderAdapter>,
        adapters: Vec<Arc<dyn ProviderAdapter>>,
    ) -> Self {
        let repository = workspace.repository_handle();
        Self {
            workspace: workspace.clone(),
            runs: Arc::new(RunCoordinator::new(
                repository.clone(),
                events.clone(),
                adapters,
                Arc::new(HandoffManager::new(repository.clone())),
            )),
            council: Arc::new(CouncilScheduler::new(repository, events, claude)),
        }
    }

    pub async fn dispose(&self) {
        self.council.dispose().await;
        self.runs.dispose().await;
    }

    /// Shared web-RPC entry point. Unknown methods remain available to the
    /// other WebOperations decorators; returning None is not a provider error.
    pub async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Option<Result<Value, ErrorEnvelope>> {
        let input = args.into_iter().next().unwrap_or(Value::Null);
        let result = match method {
            "sendMessage" => self.send(input).await,
            "cancelMessage" => self.cancel_message(input),
            "runTerminalCommand" => self.run_terminal_command(input).await,
            "startCouncil" => self.start_council(input).await,
            "cancelCouncil" => self.cancel_council(input),
            _ => return None,
        };
        Some(result)
    }

    async fn send(&self, input: Value) -> Result<Value, ErrorEnvelope> {
        if matches!(input.get("nativeWorkflow"), Some(Value::Null)) {
            return Err(ErrorEnvelope::new(
                "INVALID_PROVIDER_INPUT",
                "nativeWorkflow must be a boolean when provided.",
            ));
        }
        let input = parse::<MessageInput>(input)?;
        let result = self.runs.send(input).await.map_err(provider_failure)?;
        serialized(result)
    }

    fn cancel_message(&self, input: Value) -> Result<Value, ErrorEnvelope> {
        let turn_id = identifier(input, "turnId")?;
        self.runs.cancel(&turn_id);
        Ok(Value::Null)
    }

    async fn run_terminal_command(&self, input: Value) -> Result<Value, ErrorEnvelope> {
        let input = parse::<TerminalCommandInput>(input)?;
        self.runs.command(input).await.map_err(provider_failure)?;
        Ok(Value::Null)
    }

    async fn start_council(&self, input: Value) -> Result<Value, ErrorEnvelope> {
        let input = parse::<CouncilInput>(input)?;
        let workspace_path = {
            let repository = self.workspace.repository_handle();
            let repository = repository
                .lock()
                .map_err(|_| provider_failure("Workspace repository unavailable."))?;
            let conversation = repository
                .get_conversation(&input.conversation_id)
                .map_err(provider_failure)?
                .ok_or_else(|| provider_failure("Conversation not found."))?;
            repository
                .get_project(&conversation.project_id)
                .map_err(provider_failure)?
                .ok_or_else(|| provider_failure("Project not found."))?
                .workspace_path
        };
        let result = self
            .council
            .start(input, workspace_path)
            .await
            .map_err(provider_failure)?;
        serialized(result)
    }

    fn cancel_council(&self, input: Value) -> Result<Value, ErrorEnvelope> {
        let turn_group_id = identifier(input, "turnGroupId")?;
        self.council.cancel(&turn_group_id);
        Ok(Value::Null)
    }
}

pub(crate) fn register_provider_run_commands(
    router: &CommandRouter,
    provider_runs: Arc<NativeProviderRuns>,
) -> Result<(), ErrorEnvelope> {
    for (command, method, field) in [
        ("message:send", "sendMessage", "input"),
        ("message:cancel", "cancelMessage", "turnId"),
        ("terminal:command", "runTerminalCommand", "input"),
        ("council:start", "startCouncil", "input"),
        ("council:cancel", "cancelCouncil", "turnGroupId"),
    ] {
        let provider_runs = provider_runs.clone();
        router.register(command, move |input| {
            let provider_runs = provider_runs.clone();
            let input = input.get(field).cloned().unwrap_or(Value::Null);
            async move {
                match provider_runs.call(method, vec![input]).await {
                    Some(result) => result,
                    None => Err(provider_failure("Unknown native provider command.")),
                }
            }
        })?;
    }
    Ok(())
}

fn profile_configuration(workspace: &WorkspaceOperations) -> (ProfileTable, String) {
    workspace
        .get_settings()
        .ok()
        .and_then(|settings| launch_configuration(&settings).ok())
        .unwrap_or_else(|| (build_active_profiles(None), DEFAULT_PROXY_URL.to_owned()))
}

fn parse<T: serde::de::DeserializeOwned>(input: Value) -> Result<T, ErrorEnvelope> {
    serde_json::from_value(input)
        .map_err(|error| ErrorEnvelope::new("INVALID_PROVIDER_INPUT", error.to_string()))
}

fn identifier(input: Value, field: &str) -> Result<String, ErrorEnvelope> {
    let identifier = match input {
        Value::String(identifier) => Some(identifier),
        Value::Object(mut input) => input
            .remove(field)
            .and_then(|value| value.as_str().map(str::to_owned)),
        _ => None,
    }
    .filter(|identifier| uuid::Uuid::parse_str(identifier).is_ok())
    .ok_or_else(|| {
        ErrorEnvelope::new(
            "INVALID_PROVIDER_INPUT",
            format!("{field} must be a valid UUID."),
        )
    })?;
    Ok(identifier)
}

fn provider_failure(error: impl Display) -> ErrorEnvelope {
    ErrorEnvelope::new("PROVIDER_RUN_FAILED", error.to_string())
}

fn serialized(value: impl serde::Serialize) -> Result<Value, ErrorEnvelope> {
    serde_json::to_value(value).map_err(provider_failure)
}

struct NativeRunCapabilities {
    detector: Arc<ProviderDetector>,
}

#[async_trait]
impl RunCapabilityDetector for NativeRunCapabilities {
    async fn detect(&self, settings: &Value) -> coterm_core::RunResult<Vec<Value>> {
        let statuses = detect_from_settings(&self.detector, settings, false, None)
            .await
            .map_err(RunCoordinatorError::new)?;
        statuses
            .into_iter()
            .map(|status| {
                serde_json::to_value(status)
                    .map_err(|error| RunCoordinatorError::new(error.to_string()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use async_trait::async_trait;
    use coterm_contracts::dto::{CreateConversationInput, CreateProjectInput, EventType};
    use coterm_core::{
        ProviderPermissionPreset, ProviderResult, ProviderRunContext, ProviderRunResult,
        ProviderTokenUsage,
    };
    use coterm_storage::Repository;
    use serde_json::json;

    use super::*;

    struct Adapter {
        profile_id: String,
        runs: AtomicUsize,
    }

    #[async_trait]
    impl ProviderAdapter for Adapter {
        fn profiles(&self) -> Vec<String> {
            vec![self.profile_id.clone()]
        }

        async fn run(&self, context: ProviderRunContext) -> ProviderResult<ProviderRunResult> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            assert_eq!(context.mode, coterm_core::ProviderRunMode::Agent);
            assert_eq!(context.permission_preset, ProviderPermissionPreset::Ask);
            Ok(ProviderRunResult {
                native_session_id: Some(format!("session-{}", self.profile_id)),
                final_text: format!("finished: {}", context.prompt),
                token_usage: Some(ProviderTokenUsage {
                    input: 1.0,
                    output: 2.0,
                    context_window: None,
                }),
            })
        }
    }

    fn workspace(root: &Path) -> (WorkspaceOperations, AppEventBus, String) {
        let mut repository = Repository::open_in_memory().unwrap();
        let project = repository
            .create_project(CreateProjectInput {
                name: "native provider commands".to_owned(),
                workspace_path: root.to_string_lossy().into_owned(),
            })
            .unwrap();
        let conversation = repository
            .create_conversation(CreateConversationInput {
                project_id: project.id,
                name: "shared host".to_owned(),
                provider: "claude-official".to_owned(),
            })
            .unwrap();
        let user_data = root.join("user-data");
        std::fs::create_dir_all(&user_data).unwrap();
        let events = AppEventBus::default();
        let workspace =
            WorkspaceOperations::new(repository, "1.5.80".to_owned(), user_data, events.clone());
        (workspace, events, conversation.id)
    }

    async fn wait_for_finals(
        workspace: &WorkspaceOperations,
        conversation_id: &str,
        expected: usize,
    ) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let count = workspace
                    .repository_handle()
                    .lock()
                    .unwrap()
                    .list_events(conversation_id, u32::MAX)
                    .unwrap()
                    .into_iter()
                    .filter(|event| event.event_type == EventType::AssistantFinal)
                    .count();
                if count == expected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn agent_sdk_sidecar_uses_packaged_resource_instead_of_build_tree() {
        assert_eq!(
            agent_sdk_script_path(
                false,
                Path::new("/unused-resources"),
                Path::new("/work/coterm")
            ),
            Path::new("/work/coterm/tools/claude-agent-sdk-sidecar.mjs")
        );
        assert_eq!(
            agent_sdk_script_path(
                true,
                Path::new("/opt/coterm/resources"),
                Path::new("/builder-only")
            ),
            Path::new("/opt/coterm/resources/claude-agent-sdk/claude-agent-sdk-sidecar.mjs")
        );
    }

    #[tokio::test]
    async fn desktop_and_web_share_one_native_run_coordinator() {
        let root = tempfile::tempdir().unwrap();
        let (workspace, events, conversation_id) = workspace(root.path());
        let adapter = Arc::new(Adapter {
            profile_id: "claude-official".to_owned(),
            runs: AtomicUsize::new(0),
        });
        let services = Arc::new(NativeProviderRuns::with_adapters(
            &workspace,
            events,
            adapter.clone(),
            vec![adapter.clone()],
        ));
        let router = CommandRouter::default();
        register_provider_run_commands(&router, services.clone()).unwrap();
        let input = json!({
            "conversationId": conversation_id,
            "profileId": "claude-official",
            "text": "from both transports"
        });

        let desktop = router
            .invoke("message:send", json!({"input": input}))
            .await
            .unwrap();
        let desktop_id = desktop["turnId"].as_str().unwrap().to_owned();
        wait_for_finals(&workspace, &conversation_id, 1).await;

        let web = services
            .call("sendMessage", vec![input])
            .await
            .unwrap()
            .unwrap();
        let web_id = web["turnId"].as_str().unwrap().to_owned();
        assert_ne!(desktop_id, web_id);
        wait_for_finals(&workspace, &conversation_id, 2).await;
        assert_eq!(adapter.runs.load(Ordering::SeqCst), 2);
        assert!(
            router
                .invoke("message:cancel", json!({"turnId": desktop_id}))
                .await
                .unwrap()
                .is_null()
        );
        assert!(
            services
                .call("cancelMessage", vec![json!(web_id)])
                .await
                .unwrap()
                .unwrap()
                .is_null()
        );

        let error = services
            .call("cancelCouncil", vec![json!("not-a-uuid")])
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.error.code, "INVALID_PROVIDER_INPUT");
        let null_workflow = services
            .call(
                "sendMessage",
                vec![json!({
                    "conversationId": conversation_id,
                    "profileId": "claude-official",
                    "text": "invalid optional value",
                    "nativeWorkflow": null
                })],
            )
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(null_workflow.error.code, "INVALID_PROVIDER_INPUT");
        services.dispose().await;
    }
}
