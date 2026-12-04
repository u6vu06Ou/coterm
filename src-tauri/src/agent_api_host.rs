//! Desktop composition for native AgentApi workflows.
//!
//! The fixed Claude implementer, terminal-handoff packet builder, and read-only
//! Codex reviewer are native; everything else is the real desktop host: shared
//! settings, SQLite worktrees, dock PTYs, native session binding, and the
//! existing session-wait coordinator. Provider-backed free summarization is
//! supplied through the same handoff port when P6.2 makes it available.

use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU16, Ordering},
    },
};

use async_trait::async_trait;
use coterm_core::{
    AgentApiHandoffBuilder, AgentApiImplementerCommands, AgentApiOrchestrator,
    AgentApiProductionDependencies, AgentApiProductionRuntime, AgentApiReviewer,
    AgentApiSettingsProvider, AgentApiStateService, AgentApiVoiceOrchestrator,
    AgentSemanticProjector, ApprovalBroker, TerminalHandoffDataSource, TerminalHandoffService,
    TerminalHandoffSummaryProvider, WorkspaceError, WorkspaceFiles, WorkspaceOperations,
    WorktreeManager,
};
use coterm_providers::{
    ClaudeAgentApiImplementerCommands, CodexAgentApiReviewer, agent_shims::CodexTeamShimOptions,
};
use coterm_web::{
    access::{self, AccessError, AccessIdentity, AccessRequest, AccessVerifier},
    agent_api::{AgentApiService, AgentTerminalViews, agent_state_snapshot},
    config::{self, WebEnvironment},
    live_socket::{AttentionAccessor, DockLayoutAccessor, LiveSocketOptions, UsageAccessor},
    orchestration::AgentOrchestrationWebOperations,
    semantic::AgentSemanticWebOperations,
    server::{
        RunningWebServer, WebOperationError, WebOperationOutcome, WebOperations, WebServerOptions,
        start_web_server_with_live,
    },
};
use serde_json::{Value, json};

use crate::{
    browser_commands::{BrowserDesktopRuntime, web_error as browser_web_error},
    live_voice::{NativePersistentVoice, PersistentVoiceWebOperations},
    provider_commands::NativeAgentLaunchProvider,
    provider_runs::NativeProviderRuns,
    terminal_bridge::TerminalBridge,
    voice_commands::{NativeVoiceService, NativeVoiceWebOperations},
};

/// The HTTP and renderer layers never receive provider authorities or construct
/// provider commands themselves.
#[derive(Clone)]
pub struct AgentApiProviderPorts {
    pub commands: Arc<dyn AgentApiImplementerCommands>,
    pub handoffs: Arc<dyn AgentApiHandoffBuilder>,
    pub reviewer: Arc<dyn AgentApiReviewer>,
}

pub struct AgentApiWebOptions {
    pub port: u16,
    pub allowed_origin: String,
    pub allowed_hosts: Vec<String>,
    pub verify_access: Arc<dyn AccessVerifier>,
    /// Served to authenticated remote browsers (phone) only; None keeps the
    /// local loopback surface API-only.
    pub renderer: Option<coterm_web::server::RendererAssets>,
}

#[derive(Clone)]
struct DesktopAgentOperations {
    terminals: TerminalBridge,
    artifacts: WorkspaceFiles,
    workspace: WorkspaceOperations,
    approvals: Arc<ApprovalBroker>,
    provider_runs: Option<Arc<NativeProviderRuns>>,
    browser: Option<Arc<BrowserDesktopRuntime>>,
    /// Desktop command handlers reused for whitelisted RPC methods that have
    /// no dedicated web arm (see `web_command_bridge`).
    commands: Option<crate::CommandRouter>,
}

fn workspace_web_error(error: WorkspaceError) -> WebOperationError {
    let error = coterm_contracts::ErrorEnvelope::from(error);
    WebOperationError::with_code(error.error.code, error.error.message)
}

fn terminal_web_error(error: coterm_contracts::ErrorEnvelope) -> WebOperationError {
    WebOperationError::with_code(error.error.code, error.error.message)
}

#[async_trait]
impl WebOperations for DesktopAgentOperations {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        match method {
            method if BrowserDesktopRuntime::handles_web_method(method) => {
                let Some(browser) = &self.browser else {
                    return Ok(WebOperationOutcome::Unavailable);
                };
                match browser.call_web(method, args).await {
                    Some(result) => result.map_err(browser_web_error),
                    None => Ok(WebOperationOutcome::Unavailable),
                }
            }
            method @ ("sendMessage" | "cancelMessage" | "runTerminalCommand" | "startCouncil"
            | "cancelCouncil") => {
                let Some(provider_runs) = &self.provider_runs else {
                    return Ok(WebOperationOutcome::Unavailable);
                };
                match provider_runs.call(method, args).await {
                    Some(result) => result
                        .map(|value| {
                            if value.is_null() {
                                WebOperationOutcome::Undefined
                            } else {
                                WebOperationOutcome::Value(value)
                            }
                        })
                        .map_err(terminal_web_error),
                    None => Ok(WebOperationOutcome::Unavailable),
                }
            }
            "resolveApproval" => self
                .approvals
                .resolve_approval_command(args.into_iter().next().unwrap_or(Value::Null))
                .map(|()| WebOperationOutcome::Undefined)
                .map_err(|error| WebOperationError::new(error.to_string())),
            "resolveUserInput" => self
                .approvals
                .resolve_user_input_command(args.into_iter().next().unwrap_or(Value::Null))
                .map(|()| WebOperationOutcome::Undefined)
                .map_err(|error| WebOperationError::new(error.to_string())),
            "summarizeConversation" => self
                .workspace
                .summarize_conversation(args.into_iter().next().unwrap_or(Value::Null))
                .await
                .map(WebOperationOutcome::Value)
                .map_err(workspace_web_error),
            "listClaudeHistory" => self
                .workspace
                .list_claude_history(args.into_iter().next().unwrap_or(Value::Null))
                .await
                .map(WebOperationOutcome::Value)
                .map_err(workspace_web_error),
            "readClaudeHistory" => self
                .workspace
                .read_claude_history(args.into_iter().next().unwrap_or(Value::Null))
                .await
                .map(WebOperationOutcome::Value)
                .map_err(workspace_web_error),
            "adoptClaudeHistory" => self
                .workspace
                .adopt_claude_history(args.into_iter().next().unwrap_or(Value::Null))
                .await
                .map(WebOperationOutcome::Value)
                .map_err(workspace_web_error),
            "bootstrap" => self
                .workspace
                .bootstrap()
                .map(WebOperationOutcome::Value)
                .map_err(workspace_web_error),
            "listEvents" => {
                let conversation_id = args
                    .first()
                    .and_then(Value::as_str)
                    .ok_or_else(|| WebOperationError::new("Invalid conversation ID."))?;
                self.workspace
                    .list_events(conversation_id)
                    .map(WebOperationOutcome::Value)
                    .map_err(workspace_web_error)
            }
            "getTerminalWorkspace" => {
                let project_id = args
                    .first()
                    .and_then(Value::as_str)
                    .ok_or_else(|| WebOperationError::new("Invalid project ID."))?;
                self.terminals
                    .workspace(project_id.to_owned())
                    .await
                    .map(WebOperationOutcome::Value)
                    .map_err(terminal_web_error)
            }
            "requestReadAloud" => Ok(WebOperationOutcome::Value(
                self.terminals
                    .read_aloud(args.into_iter().next().unwrap_or(Value::Null))
                    .await,
            )),
            "getAgentApiWorldSnapshot" => {
                let layout = self.terminals.dock_layout().map_err(terminal_web_error)?;
                let settings = self.workspace.get_settings().map_err(workspace_web_error)?;
                Ok(WebOperationOutcome::Value(agent_state_snapshot(
                    self.terminals.live_terminal_count(),
                    &layout,
                    &settings,
                )))
            }
            "getDockLayout" => self
                .terminals
                .dock_layout()
                .map(WebOperationOutcome::Value)
                .map_err(|error| {
                    WebOperationError::with_code(error.error.code, error.error.message)
                }),
            "getAgentStateExplanation" => {
                let terminal_id = args
                    .first()
                    .and_then(|input| {
                        input
                            .as_str()
                            .or_else(|| input.get("terminalId").and_then(Value::as_str))
                    })
                    .ok_or_else(|| WebOperationError::new("Invalid terminal ID."))?;
                self.terminals
                    .agent_state_explanation(terminal_id)
                    .map(WebOperationOutcome::Value)
                    .map_err(|error| {
                        WebOperationError::with_code(error.error.code, error.error.message)
                    })
            }
            "listTerminals" => {
                let project_id = args
                    .first()
                    .and_then(Value::as_str)
                    .ok_or_else(|| WebOperationError::new("Invalid project ID."))?;
                self.terminals
                    .list(project_id.to_owned())
                    .map(WebOperationOutcome::Value)
                    .map_err(terminal_web_error)
            }
            "openTile" => self
                .terminals
                .open_tile(args.into_iter().next().unwrap_or(Value::Null))
                .await
                .map(WebOperationOutcome::Value)
                .map_err(terminal_web_error),
            "closeTile" => self
                .terminals
                .close_tile(args.into_iter().next().unwrap_or(Value::Null))
                .map(WebOperationOutcome::Value)
                .map_err(terminal_web_error),
            "markTerminalAgentOwned" => self
                .terminals
                .mark_agent_owned(args.into_iter().next().unwrap_or(Value::Null))
                .map(WebOperationOutcome::Value)
                .map_err(terminal_web_error),
            "markTerminalAgent" => self
                .terminals
                .mark_agent(args.into_iter().next().unwrap_or(Value::Null))
                .map(WebOperationOutcome::Value)
                .map_err(terminal_web_error),
            "writeTerminal" => self
                .terminals
                .write(args.into_iter().next().unwrap_or(Value::Null))
                .map(WebOperationOutcome::Value)
                .map_err(terminal_web_error),
            "readArtifact" => self
                .artifacts
                .read_artifact(args.into_iter().next().unwrap_or(Value::Null))
                .await
                .map(WebOperationOutcome::Value)
                .map_err(workspace_web_error),
            "readArtifactWorkbook" => self
                .artifacts
                .read_artifact_workbook(args.into_iter().next().unwrap_or(Value::Null))
                .await
                .map(WebOperationOutcome::Value)
                .map_err(workspace_web_error),
            "readArtifactPresentation" => self
                .artifacts
                .read_artifact_presentation(args.into_iter().next().unwrap_or(Value::Null))
                .await
                .map(WebOperationOutcome::Value)
                .map_err(workspace_web_error),
            method => match &self.commands {
                Some(commands) => {
                    crate::web_command_bridge::call_desktop_command(commands, method, args)
                        .await
                        .unwrap_or(Ok(WebOperationOutcome::Unavailable))
                }
                None => Ok(WebOperationOutcome::Unavailable),
            },
        }
    }
}

struct RemoteAccessUnavailable;

#[async_trait]
impl AccessVerifier for RemoteAccessUnavailable {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        Err(AccessError::AuthenticationRequired)
    }
}

pub struct AgentApiWebServer {
    server: Mutex<Option<RunningWebServer>>,
    web_port: Arc<AtomicU16>,
    approvals: Arc<ApprovalBroker>,
}

impl AgentApiWebServer {
    pub fn new(
        server: RunningWebServer,
        web_port: Arc<AtomicU16>,
        approvals: Arc<ApprovalBroker>,
    ) -> Self {
        Self {
            server: Mutex::new(Some(server)),
            web_port,
            approvals,
        }
    }

    pub fn close(&self) {
        self.web_port.store(0, Ordering::Release);
        self.approvals.cancel_all();
        let server = self
            .server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(server) = server {
            tauri::async_runtime::block_on(async move {
                if let Err(error) = server.close().await {
                    tracing::warn!(
                        target = "coterm::web",
                        %error,
                        "Agent API server shutdown did not complete"
                    );
                }
            });
        }
    }
}

/// Reusable native composition root for desktop and web startup. Calling
/// `start` recovers the shared durable ledger before returning an orchestrator
/// that can accept more work, matching Electron's `recover()` startup ordering.
type SharedOrchestrationServices =
    Arc<RwLock<Option<(Arc<AgentApiStateService>, Arc<AgentApiVoiceOrchestrator>)>>>;

pub struct AgentApiDesktopHost {
    operations: WorkspaceOperations,
    worktrees: WorktreeManager,
    terminals: TerminalBridge,
    launch_provider: Arc<NativeAgentLaunchProvider>,
    approvals: Arc<ApprovalBroker>,
    web_port: Arc<AtomicU16>,
    summary_adapters: Arc<RwLock<Vec<Arc<dyn TerminalHandoffSummaryProvider>>>>,
    semantic_projector: Arc<RwLock<Option<Arc<AgentSemanticProjector>>>>,
    orchestration: SharedOrchestrationServices,
    provider_runs: Arc<RwLock<Option<Arc<NativeProviderRuns>>>>,
    browser: Arc<RwLock<Option<Arc<BrowserDesktopRuntime>>>>,
    persistent_voice: Arc<RwLock<Option<NativePersistentVoice>>>,
    voice: NativeVoiceService,
    commands: Arc<RwLock<Option<crate::CommandRouter>>>,
    usage: Arc<RwLock<Option<Arc<dyn UsageAccessor>>>>,
}

impl AgentApiDesktopHost {
    pub fn new(operations: &WorkspaceOperations, terminals: &TerminalBridge) -> Self {
        Self::with_codex_team(operations, terminals, None)
    }

    pub fn with_codex_team(
        operations: &WorkspaceOperations,
        terminals: &TerminalBridge,
        codex_team: Option<CodexTeamShimOptions>,
    ) -> Self {
        Self::with_codex_team_and_persistent_path(operations, terminals, codex_team, false)
    }

    pub fn with_codex_team_and_persistent_path(
        operations: &WorkspaceOperations,
        terminals: &TerminalBridge,
        codex_team: Option<CodexTeamShimOptions>,
        persistent_user_path: bool,
    ) -> Self {
        let launch_provider = Arc::new(
            NativeAgentLaunchProvider::with_codex_team_and_persistent_path(
                operations,
                codex_team,
                persistent_user_path,
            ),
        );
        terminals.set_agent_launch_provider(Arc::downgrade(&launch_provider));
        Self {
            operations: operations.clone(),
            worktrees: WorktreeManager::new(operations),
            terminals: terminals.clone(),
            launch_provider,
            approvals: Arc::new(ApprovalBroker::new()),
            web_port: Arc::new(AtomicU16::new(0)),
            summary_adapters: Arc::new(RwLock::new(Vec::new())),
            semantic_projector: Arc::new(RwLock::new(None)),
            orchestration: Arc::new(RwLock::new(None)),
            provider_runs: Arc::new(RwLock::new(None)),
            browser: Arc::new(RwLock::new(None)),
            persistent_voice: Arc::new(RwLock::new(None)),
            voice: NativeVoiceService::new(operations),
            commands: Arc::new(RwLock::new(None)),
            usage: Arc::new(RwLock::new(None)),
        }
    }

    pub fn approvals(&self) -> Arc<ApprovalBroker> {
        Arc::clone(&self.approvals)
    }

    pub(crate) fn set_provider_runs(&self, provider_runs: Arc<NativeProviderRuns>) {
        *self
            .provider_runs
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(provider_runs);
    }

    fn provider_runs(&self) -> Option<Arc<NativeProviderRuns>> {
        self.provider_runs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Let the remote web transport reach the same desktop command handlers.
    pub(crate) fn set_command_router(&self, router: crate::CommandRouter) {
        *self
            .commands
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(router);
    }

    fn command_router(&self) -> Option<crate::CommandRouter> {
        self.commands
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Shares the desktop usage monitor with the `/live` socket so browsers
    /// hydrate on connect and receive the same 10s `usageChanged` pushes.
    pub(crate) fn set_usage(&self, usage: Arc<dyn UsageAccessor>) {
        *self
            .usage
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(usage);
    }

    fn usage(&self) -> Option<Arc<dyn UsageAccessor>> {
        self.usage
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn set_browser(&self, browser: Arc<BrowserDesktopRuntime>) {
        *self
            .browser
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(browser);
    }

    fn browser(&self) -> Option<Arc<BrowserDesktopRuntime>> {
        self.browser
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_summary_adapters(&self, adapters: Vec<Arc<dyn TerminalHandoffSummaryProvider>>) {
        *self
            .summary_adapters
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = adapters;
    }

    pub fn semantic_projector(&self) -> Option<Arc<AgentSemanticProjector>> {
        self.semantic_projector
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_semantic_projector(&self, projector: Arc<AgentSemanticProjector>) {
        *self
            .semantic_projector
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(projector);
    }

    pub fn set_orchestration(
        &self,
        world_state: Arc<AgentApiStateService>,
        voice: Arc<AgentApiVoiceOrchestrator>,
    ) {
        *self
            .orchestration
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((world_state, voice));
    }

    pub(crate) fn set_persistent_voice(&self, voice: NativePersistentVoice) {
        *self
            .persistent_voice
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(voice);
    }

    fn persistent_voice(&self) -> Option<NativePersistentVoice> {
        self.persistent_voice
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn summary_adapters(&self) -> Vec<Arc<dyn TerminalHandoffSummaryProvider>> {
        self.summary_adapters
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn launch_provider(&self) -> Arc<NativeAgentLaunchProvider> {
        Arc::clone(&self.launch_provider)
    }

    pub(crate) fn native_voice(&self) -> NativeVoiceService {
        self.voice.clone()
    }

    /// Workspace commands mint URLs only after the owning web server has bound.
    pub fn web_port(&self) -> Arc<AtomicU16> {
        Arc::clone(&self.web_port)
    }

    /// Build the real handoff service at the desktop composition root. Startup
    /// supplies free-summary providers when the general Claude adapter lands;
    /// an empty list explicitly selects deterministic extraction.
    pub fn terminal_handoffs(
        &self,
        summarizers: Vec<Arc<dyn TerminalHandoffSummaryProvider>>,
    ) -> Arc<TerminalHandoffService> {
        Arc::new(TerminalHandoffService::new(
            self.operations.repository_handle(),
            summarizers,
            Arc::new(self.terminals.clone()),
        ))
    }

    /// Standard production provider composition; callers cannot satisfy the
    /// handoff requirement with a fixture. Tests may replace only the reviewer
    /// transport on the returned ports with a scripted executable adapter.
    pub fn native_provider_ports(
        &self,
        summarizers: Vec<Arc<dyn TerminalHandoffSummaryProvider>>,
        settings: Arc<dyn AgentApiSettingsProvider>,
    ) -> AgentApiProviderPorts {
        AgentApiProviderPorts {
            commands: Arc::new(ClaudeAgentApiImplementerCommands),
            handoffs: self.terminal_handoffs(summarizers),
            reviewer: Arc::new(CodexAgentApiReviewer::new(settings)),
        }
    }

    fn build_orchestrator(&self, providers: AgentApiProviderPorts) -> Arc<AgentApiOrchestrator> {
        let runtime = Arc::new(AgentApiProductionRuntime::new(
            AgentApiProductionDependencies {
                settings: Arc::new(self.operations.clone()),
                terminals: Arc::new(self.terminals.clone()),
                worktrees: Arc::new(self.worktrees.clone()),
                waits: self.terminals.session_wait(),
                handoffs: providers.handoffs,
                reviewer: providers.reviewer,
                commands: providers.commands,
            },
        ));
        Arc::new(AgentApiOrchestrator::new(
            self.operations.repository_handle(),
            runtime,
        ))
    }

    pub async fn start(
        &self,
        providers: AgentApiProviderPorts,
    ) -> Result<Arc<AgentApiOrchestrator>, String> {
        let orchestrator = self.build_orchestrator(providers);
        orchestrator
            .recover()
            .await
            .map_err(|error| error.to_string())?;
        Ok(orchestrator)
    }

    fn web_service(
        &self,
        orchestrator: Arc<AgentApiOrchestrator>,
    ) -> (Arc<AgentApiService>, Arc<dyn WebOperations>) {
        let artifact_web_port = self.web_port();
        let operations: Arc<dyn WebOperations> = Arc::new(DesktopAgentOperations {
            terminals: self.terminals.clone(),
            artifacts: WorkspaceFiles::new(&self.operations).with_web_port(move || {
                let port = artifact_web_port.load(Ordering::Acquire);
                (port != 0).then_some(port)
            }),
            workspace: self.operations.clone(),
            approvals: self.approvals(),
            provider_runs: self.provider_runs(),
            browser: self.browser(),
            commands: self.command_router(),
        });
        let operations: Arc<dyn WebOperations> = Arc::new(NativeVoiceWebOperations::new(
            operations,
            self.native_voice(),
        ));
        let operations: Arc<dyn WebOperations> = match self.persistent_voice() {
            Some(voice) => Arc::new(PersistentVoiceWebOperations::new(operations, voice)),
            None => operations,
        };
        let operations: Arc<dyn WebOperations> = match self.semantic_projector() {
            Some(projector) => Arc::new(AgentSemanticWebOperations::new(operations, projector)),
            None => operations,
        };
        let operations: Arc<dyn WebOperations> = match self
            .orchestration
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            Some((world_state, voice)) => Arc::new(AgentOrchestrationWebOperations::new(
                operations,
                world_state,
                voice,
            )),
            None => operations,
        };
        let state_terminals = self.terminals.clone();
        let state_workspace = self.operations.clone();
        let service = AgentApiService::new(move || {
            let layout = state_terminals.dock_layout().map_err(|_| ())?;
            let settings = state_workspace.get_settings().map_err(|_| ())?;
            Ok(agent_state_snapshot(
                state_terminals.live_terminal_count(),
                &layout,
                &settings,
            ))
        })
        .with_operations(operations.clone(), Some(Arc::new(self.terminals.clone())))
        .with_launch_provider(self.launch_provider())
        .with_session_wait(self.terminals.session_wait())
        .with_terminal_handoff(self.terminal_handoffs(self.summary_adapters()))
        .with_workflow_orchestrator(orchestrator);
        let service = match self.browser() {
            Some(browser) => service.with_browser(browser.agent_host()),
            None => service,
        };
        let service = match self.command_router() {
            Some(router) => service.with_remote_operations(Arc::new(
                crate::remote_commands::RemoteAgentCommandApi::new(router),
            )),
            None => service,
        };
        (Arc::new(service), operations)
    }

    /// Start the real loopback HTTP surface against the same desktop runtime.
    /// Recovery still completes before bind; general RPC methods not owned by
    /// this slice remain explicitly unavailable rather than fixture-backed.
    pub async fn start_web(
        &self,
        providers: AgentApiProviderPorts,
        options: AgentApiWebOptions,
    ) -> io::Result<RunningWebServer> {
        self.web_port.store(0, Ordering::Release);
        // The web server owns pre-bind recovery so optional workflow failures can
        // degrade that feature without preventing the loopback listener.
        let orchestrator = self.build_orchestrator(providers);
        let (service, operations) = self.web_service(orchestrator);
        let workspace = self.operations.clone();
        let agent_mailbox = self.terminals.agent_mailbox();
        // Startup restores and pasted launches can spawn before bind finishes.
        // The port is deterministic; a bind failure never silently re-ports.
        agent_mailbox.set_base_url(&format!("http://127.0.0.1:{}", options.port));
        let server = start_web_server_with_live(
            WebServerOptions {
                port: options.port,
                allowed_origin: options.allowed_origin,
                allowed_hosts: options.allowed_hosts,
                verify_access: options.verify_access,
                operations,
                renderer: options.renderer,
                mutation_limit: 120,
                ui_action_limit: 600,
                agent_api_settings: Some(Arc::new(move || {
                    workspace.get_settings().unwrap_or(Value::Null)
                })),
                agent_api_port: Some(options.port),
                artifact_previews: Some(self.operations.artifact_previews()),
                agent_mailbox: Some(Arc::clone(&agent_mailbox)),
                agent_api: Some(service),
            },
            LiveSocketOptions {
                dock_layout: Some(Arc::new(self.terminals.clone())),
                attention: Some(Arc::new(self.terminals.clone())),
                usage: self.usage(),
                ..LiveSocketOptions::new(self.terminals.event_bus())
            },
        )
        .await?;
        agent_mailbox.set_base_url(&format!("http://127.0.0.1:{}", server.port));
        self.web_port.store(server.port, Ordering::Release);
        Ok(server)
    }

    /// Electron-compatible local AgentApi startup: generate and persist the
    /// bearer token before bind, load remote config when enabled, and never
    /// expose remote RPC without an actual Access verifier. With a remote
    /// config the phone/web renderer is served behind the same Access gate.
    pub async fn start_configured_web(
        &self,
        default_port: u16,
        renderer: Option<coterm_web::server::RendererAssets>,
    ) -> io::Result<RunningWebServer> {
        let environment = WebEnvironment {
            team_domain: std::env::var("COTERM_ACCESS_TEAM_DOMAIN").ok(),
            audience: std::env::var("COTERM_ACCESS_AUD").ok(),
            port: std::env::var("COTERM_WEB_PORT").ok(),
            origin: std::env::var("COTERM_ALLOWED_ORIGIN").ok(),
            auth_mode: std::env::var("COTERM_AUTH_MODE").ok(),
            allowed_login: std::env::var("COTERM_ALLOWED_LOGIN").ok(),
            allowed_hosts: std::env::var("COTERM_ALLOWED_HOSTS").ok(),
        };
        let stored_config = std::env::var_os("COTERM_USER_DATA_DIR")
            .is_none()
            .then(|| self.operations.user_data_path().join("remote-config.json"));
        self.start_configured_web_from(stored_config, &environment, default_port, renderer)
            .await
    }

    async fn start_configured_web_from(
        &self,
        stored_config: Option<PathBuf>,
        environment: &WebEnvironment,
        default_port: u16,
        renderer: Option<coterm_web::server::RendererAssets>,
    ) -> io::Result<RunningWebServer> {
        self.ensure_agent_token().map_err(io::Error::other)?;
        let stored = match stored_config {
            Some(path) => config::read_stored_web_config(path, environment, default_port).await,
            None => None,
        };
        let web_config = match stored {
            Some(config) => Some(config),
            None => config::read_web_config(environment, default_port)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?,
        };
        let options = match web_config {
            Some(config) => {
                let verify_access = if config.auth_mode() == "tailscale" {
                    Arc::new(access::TailscaleAccessVerifier::new(
                        config.allowed_login().map(ToOwned::to_owned),
                    )) as Arc<dyn AccessVerifier>
                } else {
                    access::cloudflare_access_verifier(
                        config.team_domain().unwrap_or_default(),
                        config.audience().unwrap_or_default(),
                    )
                };
                AgentApiWebOptions {
                    port: config.port,
                    allowed_origin: config.origin,
                    allowed_hosts: config.allowed_hosts,
                    verify_access,
                    renderer,
                }
            }
            None => AgentApiWebOptions {
                port: default_port,
                allowed_origin: "self".to_owned(),
                allowed_hosts: Vec::new(),
                verify_access: Arc::new(RemoteAccessUnavailable),
                renderer: None,
            },
        };
        let providers = self.native_provider_ports(
            self.summary_adapters(),
            Arc::new(self.operations.clone()) as Arc<dyn AgentApiSettingsProvider>,
        );
        self.start_web(providers, options).await
    }

    fn ensure_agent_token(&self) -> Result<(), String> {
        let settings = self
            .operations
            .get_settings()
            .map_err(|error| error.to_string())?;
        let configured = settings
            .pointer("/agentApi/token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let settings = if configured.is_empty() {
            self.operations
                .set_settings(json!({"agentApi": {"token": uuid::Uuid::new_v4().to_string()}}))
                .map_err(|error| error.to_string())?
        } else {
            settings
        };
        let token = settings
            .pointer("/agentApi/token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| "Agent API token could not be initialized.".to_owned())?;
        let path = self.operations.user_data_path().join("agent-api-token.txt");
        if let Err(error) = std::fs::write(path, token) {
            tracing::warn!(
                target = "coterm::web",
                code = "agentApi.tokenFile",
                %error,
                "Failed to write agent API token file"
            );
        }
        Ok(())
    }
}

#[async_trait]
impl DockLayoutAccessor for TerminalBridge {
    async fn get(&self) -> Result<Value, ()> {
        self.dock_layout().map_err(|_| ())
    }
}

impl AttentionAccessor for TerminalBridge {
    fn list(&self) -> Vec<Value> {
        self.attention_list()
            .ok()
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default()
    }
}

impl AgentTerminalViews for TerminalBridge {
    fn scrollback_mode(&self, terminal_id: &str) -> Option<&'static str> {
        TerminalHandoffDataSource::alternate_screen(self, terminal_id).map(|alternate| {
            if alternate {
                "alternate-screen"
            } else {
                "normal"
            }
        })
    }

    fn screen_snapshot(&self, terminal_id: &str) -> Option<String> {
        TerminalHandoffDataSource::screen_text(self, terminal_id)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        process::Command,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use async_trait::async_trait;
    use coterm_contracts::dto::{
        AgentApiWorkflowCreate, AgentApiWorkflowState, CreateConversationInput, CreateProjectInput,
        WorktreePermissionsPreset,
    };
    #[cfg(unix)]
    use coterm_core::ProviderApprovalDecision;
    use coterm_core::{
        AgentApiHandoffBuilder, AgentApiHandoffContext, AgentApiImplementerCommandInput,
        AgentApiImplementerCommands, AgentApiReviewRunResult, AgentApiReviewer, WorkspaceFiles,
        WorktreeTerminalHost,
    };
    use coterm_providers::{ClaudeAgentApiImplementerCommands, CodexAgentApiReviewer};
    use coterm_storage::Repository;
    use coterm_terminal::PtyManager;
    use coterm_web::server::{WebOperationOutcome, WebOperations};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{AgentApiDesktopHost, AgentApiProviderPorts, AgentApiWebOptions};
    use crate::terminal_bridge::TerminalBridge;

    struct ProviderFixture {
        commands: Mutex<Vec<AgentApiImplementerCommandInput>>,
    }

    impl ProviderFixture {
        fn new() -> Self {
            Self {
                commands: Mutex::new(Vec::new()),
            }
        }

        fn ports(self: &Arc<Self>) -> AgentApiProviderPorts {
            AgentApiProviderPorts {
                commands: self.clone(),
                handoffs: self.clone(),
                reviewer: self.clone(),
            }
        }

        fn command_count(&self) -> usize {
            self.commands.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl AgentApiImplementerCommands for ProviderFixture {
        async fn implementer_command(
            &self,
            input: AgentApiImplementerCommandInput,
        ) -> Result<String, String> {
            self.commands.lock().unwrap().push(input);
            Ok("printf '\\033]133;A\\007WORKFLOW_HOST_READY\\n'".to_owned())
        }
    }

    #[async_trait]
    impl AgentApiHandoffBuilder for ProviderFixture {
        async fn build_workflow_handoff(
            &self,
            _terminal_id: &str,
            target_profile: &str,
            _objective: &str,
            _idempotency_key: &str,
            _cancellation: CancellationToken,
        ) -> Result<AgentApiHandoffContext, String> {
            assert_eq!(target_profile, "codex-local-main");
            Ok(AgentApiHandoffContext {
                handoff_id: "77777777-7777-4777-8777-777777777777".to_owned(),
                packet: json!({"version": 1}),
                formatted_prompt: "review handoff".to_owned(),
            })
        }
    }

    #[async_trait]
    impl AgentApiReviewer for ProviderFixture {
        async fn run_workflow_review(
            &self,
            _workspace_path: &str,
            prompt: &str,
            _cancellation: CancellationToken,
        ) -> Result<AgentApiReviewRunResult, String> {
            assert!(prompt.contains("review handoff"));
            Ok(AgentApiReviewRunResult {
                raw: r#"{"verdict":"approved","summary":"ok","findings":[],"verification":[]}"#
                    .to_owned(),
                session_id: "host-test-review-session".to_owned(),
            })
        }
    }

    #[derive(Default)]
    struct RecordingImplementerCommands {
        commands: Mutex<Vec<String>>,
        prompts: Mutex<Vec<String>>,
    }

    impl RecordingImplementerCommands {
        fn commands(&self) -> Vec<String> {
            self.commands.lock().unwrap().clone()
        }

        fn prompts(&self) -> Vec<String> {
            self.prompts.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AgentApiImplementerCommands for RecordingImplementerCommands {
        async fn implementer_command(
            &self,
            input: AgentApiImplementerCommandInput,
        ) -> Result<String, String> {
            self.prompts.lock().unwrap().push(input.prompt.clone());
            let command = ClaudeAgentApiImplementerCommands
                .implementer_command(input)
                .await?;
            self.commands.lock().unwrap().push(command.clone());
            Ok(command)
        }
    }

    struct HostFixture {
        project_id: String,
        project_path: String,
        host: AgentApiDesktopHost,
        bridge: TerminalBridge,
        operations: coterm_core::WorkspaceOperations,
        claude_log: std::path::PathBuf,
        codex_executable: std::path::PathBuf,
        _root: TempDir,
    }

    impl HostFixture {
        fn new() -> Self {
            let root = TempDir::new().expect("host tempdir");
            let project_path = root.path().join("workspace");
            let home = root.path().join("home");
            std::fs::create_dir(&project_path).unwrap();
            std::fs::create_dir(&home).unwrap();
            let claude_log = root.path().join("claude-arguments.log");
            let bin = root.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            #[cfg(unix)]
            let codex_executable = {
                use std::os::unix::fs::PermissionsExt;

                let claude = bin.join("claude");
                std::fs::write(
                    &claude,
                    r#"#!/bin/sh
lock_dir="$COTERM_TEST_CLAUDE_LOG.lock"
while ! mkdir "$lock_dir" 2>/dev/null; do sleep 0.01; done
previous=$(grep -c '^COTERM_FAKE_CLAUDE_BEGIN$' "$COTERM_TEST_CLAUDE_LOG" 2>/dev/null || :)
invocation=$((previous + 1))
{
  printf 'COTERM_FAKE_CLAUDE_BEGIN\n'
  printf 'invocation=%s\n' "$invocation"
  printf 'timestamp=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%S.%NZ)"
  printf 'pid=%s\n' "$$"
  printf 'process_command_line=%s\n' "$(ps -p $$ -o args= 2>/dev/null)"
  printf 'my_invocation_line=%s\n' "$0 $*"
  printf 'resolved_claude=%s\n' "$(command -v claude 2>&1)"
  printf 'PATH=%s\n' "$PATH"
  printf 'cwd=%s\n' "$PWD"
  printf 'proxy=%s\n' "$ANTHROPIC_BASE_URL"
  printf 'token=%s\n' "$ANTHROPIC_AUTH_TOKEN"
  printf 'telemetry=%s\n' "$DISABLE_TELEMETRY"
  printf 'mail_url=%s\n' "$COTERM_MAIL_URL"
  printf 'mail_handle=%s\n' "$COTERM_AGENT_HANDLE"
  printf 'mail_token=%s\n' "$COTERM_MAIL_TOKEN"
  printf 'args='
  printf '<%s>' "$@"
  printf '\nCOTERM_FAKE_CLAUDE_END\n'
} >> "$COTERM_TEST_CLAUDE_LOG"
previous_arg=
for arg in "$@"; do
  if [ "$previous_arg" = '-p' ]; then
    printf '%s' "$arg" > "$COTERM_TEST_CLAUDE_LOG.prompt-$invocation"
    break
  fi
  previous_arg=$arg
done
rmdir "$lock_dir"
printf '\033]133;A\007WORKFLOW_HOST_READY\n'
"#,
                )
                .unwrap();
                let mut permissions = std::fs::metadata(&claude).unwrap().permissions();
                permissions.set_mode(0o755);
                std::fs::set_permissions(&claude, permissions).unwrap();

                let codex = bin.join("codex");
                let codex_log = root.path().join("codex-review.log");
                let codex_script = r#"#!/bin/sh
printf 'cwd=%s\nargs=%s\ntoken=%s\n' "$PWD" "$*" "$GLM_API_KEY" > __CODEX_LOG__
trap 'exit 0' TERM INT
while IFS= read -r line; do
  printf '%s\n' "$line" >> __CODEX_LOG__
  case "$line" in
    *'"method":"initialize"'*)
      rest=${line#*\"id\":}; id=${rest%%,*}
      printf '{"id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"thread/start"'*)
      rest=${line#*\"id\":}; id=${rest%%,*}
      printf '{"id":%s,"result":{"thread":{"id":"33333333-3333-4333-8333-333333333333"}}}\n' "$id"
      ;;
    *'"method":"turn/start"'*)
      rest=${line#*\"id\":}; id=${rest%%,*}
      printf '{"id":%s,"result":{"turn":{"id":"review-turn"}}}\n' "$id"
      printf '%s\n' '{"method":"item/completed","params":{"threadId":"33333333-3333-4333-8333-333333333333","turnId":"review-turn","item":{"type":"agentMessage","id":"answer","phase":"final_answer","text":"{\"verdict\":\"approved\",\"summary\":\"approved by native reviewer\",\"findings\":[],\"verification\":[\"fake protocol only\"]}"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"threadId":"33333333-3333-4333-8333-333333333333","turn":{"id":"review-turn","status":"completed","error":null}}}'
      ;;
  esac
done
while :; do sleep 1; done
"#
                .replace(
                    "__CODEX_LOG__",
                    &format!("'{}'", codex_log.to_string_lossy().replace('\'', "'\\''")),
                );
                std::fs::write(&codex, codex_script).unwrap();
                let mut permissions = std::fs::metadata(&codex).unwrap().permissions();
                permissions.set_mode(0o755);
                std::fs::set_permissions(&codex, permissions).unwrap();
                codex
            };
            #[cfg(windows)]
            let codex_executable = {
                let claude = bin.join("claude.ps1");
                std::fs::write(
                    &claude,
                    r#"# Append one complete record per invocation under a cross-process file lock.
$launchArgs = @($args | ForEach-Object { [string]$_ })
$stream = $null
for ($attempt = 0; $attempt -lt 200; $attempt++) {
  try {
    $stream = [IO.File]::Open($env:COTERM_TEST_CLAUDE_LOG, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::Read)
    break
  } catch [IO.IOException] {
    Start-Sleep -Milliseconds 10
  }
}
if ($null -eq $stream) { throw 'Could not lock COTERM_TEST_CLAUDE_LOG' }
try {
  $reader = [IO.StreamReader]::new($stream, [Text.Encoding]::UTF8, $true, 1024, $true)
  $existing = $reader.ReadToEnd()
  $reader.Dispose()
  $invocation = ([regex]::Matches($existing, '(?m)^COTERM_FAKE_CLAUDE_BEGIN\r?$')).Count + 1
  $resolvedClaude = @((Get-Command claude -All -ErrorAction SilentlyContinue | ForEach-Object { [string]$_.Source })) -join ';'
  $myInvocationLine = [string]$MyInvocation.Line
  if (-not $myInvocationLine) { $myInvocationLine = [string]$MyInvocation.Statement }
  $lines = [string[]]@(
    'COTERM_FAKE_CLAUDE_BEGIN'
    "invocation=$invocation"
    "timestamp=$([DateTimeOffset]::UtcNow.ToString('o'))"
    "pid=$PID"
    "process_command_line=$([Environment]::CommandLine)"
    "my_invocation_line=$myInvocationLine"
    "resolved_claude=$resolvedClaude"
    "PATH=$env:PATH"
    "cwd=$($PWD.ProviderPath)"
    "proxy=$env:ANTHROPIC_BASE_URL"
    "token=$env:ANTHROPIC_AUTH_TOKEN"
    "telemetry=$env:DISABLE_TELEMETRY"
    "mail_url=$env:COTERM_MAIL_URL"
    "mail_handle=$env:COTERM_AGENT_HANDLE"
    "mail_token=$env:COTERM_MAIL_TOKEN"
    "args=$(($launchArgs | ForEach-Object { '<' + ($_ -replace "`r", '\r' -replace "`n", '\n') + '>' }) -join '')"
    'COTERM_FAKE_CLAUDE_END'
  )
  $stream.Position = $stream.Length
  $writer = [IO.StreamWriter]::new($stream, [Text.UTF8Encoding]::new($false), 1024, $true)
  $writer.Write(($lines -join "`n") + "`n")
  $writer.Flush()
  $writer.Dispose()
} finally {
  $stream.Dispose()
}
$promptIndex = [Array]::IndexOf($launchArgs, '-p')
if ($promptIndex -ge 0 -and $promptIndex + 1 -lt $launchArgs.Count) {
  [IO.File]::WriteAllText("$env:COTERM_TEST_CLAUDE_LOG.prompt-$invocation", $launchArgs[$promptIndex + 1], [Text.UTF8Encoding]::new($false))
}
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
[Console]::Write([char]27 + ']133;A' + [char]7)
[Console]::WriteLine('WORKFLOW_HOST_READY')
"#,
                )
                .unwrap();
                std::fs::write(
                    bin.join("claude.cmd"),
                    "@echo off\r\n@pwsh.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File \"%~dp0claude.ps1\" %*\r\n",
                )
                .unwrap();

                let codex = bin.join("codex.cmd");
                std::fs::write(
                    &codex,
                    "@echo off\r\n@pwsh.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File \"%~dp0codex.ps1\" %*\r\n",
                )
                .unwrap();
                std::fs::write(
                    bin.join("codex.ps1"),
                    r#"$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$log = Join-Path $PSScriptRoot '..\codex-review.log'
$lines = [string[]]@(
  "cwd=$($PWD.ProviderPath)"
  "args=$($args -join ' ')"
  "token=$env:GLM_API_KEY"
)
[IO.File]::WriteAllLines($log, $lines, [Text.UTF8Encoding]::new($false))
while ($null -ne ($line = [Console]::In.ReadLine())) {
  [IO.File]::AppendAllText($log, $line + [Environment]::NewLine, [Text.UTF8Encoding]::new($false))
  $message = $line | ConvertFrom-Json
  if ($message.method -eq 'initialize') {
    $response = @{ id = $message.id; result = @{} }
  } elseif ($message.method -eq 'thread/start') {
    $response = @{ id = $message.id; result = @{ thread = @{ id = '33333333-3333-4333-8333-333333333333' } } }
  } elseif ($message.method -eq 'turn/start') {
    $response = @{ id = $message.id; result = @{ turn = @{ id = 'review-turn' } } }
  } else {
    continue
  }
  [Console]::WriteLine(($response | ConvertTo-Json -Compress -Depth 12))
  if ($message.method -eq 'turn/start') {
    $item = @{ method = 'item/completed'; params = @{ threadId = '33333333-3333-4333-8333-333333333333'; turnId = 'review-turn'; item = @{ type = 'agentMessage'; id = 'answer'; phase = 'final_answer'; text = '{"verdict":"approved","summary":"approved by native reviewer","findings":[],"verification":["fake protocol only"]}' } } }
    $completed = @{ method = 'turn/completed'; params = @{ threadId = '33333333-3333-4333-8333-333333333333'; turn = @{ id = 'review-turn'; status = 'completed'; error = $null } } }
    [Console]::WriteLine(($item | ConvertTo-Json -Compress -Depth 12))
    [Console]::WriteLine(($completed | ConvertTo-Json -Compress -Depth 12))
  }
  [Console]::Out.Flush()
  if ($message.method -eq 'turn/start') { break }
}
"#,
                )
                .unwrap();
                codex
            };
            git(&project_path, &["init", "--quiet"]);
            git(&project_path, &["config", "user.name", "Coterm Test"]);
            git(
                &project_path,
                &["config", "user.email", "coterm-test@localhost"],
            );
            std::fs::write(project_path.join("tracked.txt"), "initial\n").unwrap();
            git(&project_path, &["add", "tracked.txt"]);
            git(&project_path, &["commit", "--quiet", "-m", "initial"]);

            let mut repository = Repository::open(root.path().join("ledger.sqlite")).unwrap();
            let project = repository
                .create_project(CreateProjectInput {
                    name: "AgentApi host".to_owned(),
                    workspace_path: project_path.to_string_lossy().into_owned(),
                })
                .unwrap();
            let events = coterm_core::AppEventBus::default();
            let operations = coterm_core::WorkspaceOperations::new(
                repository,
                "1.5.80-test",
                root.path().join("user-data"),
                events.clone(),
            );
            operations
                .set_settings(json!({
                    "proxyUrl": "http://127.0.0.1:18444",
                    "defaultShell": crate::test_support::SHELL_PROFILE,
                    "agentApi": {"enabled": true, "token": "desktop-host-test-token"}
                }))
                .unwrap();
            let mut environment = crate::test_support::isolated_pty_environment(&home);
            // The workflow intentionally types the public `claude` command into
            // a real shell. Keep a machine-level PowerShell function/alias from
            // shadowing this test's PATH executable with a persistent launcher.
            #[cfg(windows)]
            environment.insert(
                "COTERM_TEST_DISABLE_PWSH_PROFILE".to_owned(),
                "1".to_owned(),
            );
            crate::test_support::prepend_path(&mut environment, &bin);
            environment.insert(
                "COTERM_TEST_CLAUDE_LOG".to_owned(),
                claude_log.to_string_lossy().into_owned(),
            );
            let manager = PtyManager::with_environment(environment);
            let bridge = TerminalBridge::with_manager(&operations, events, manager).unwrap();
            let query_bridge = bridge.clone();
            operations
                .set_worktree_terminal_query(move |project_id, worktree_id| {
                    if let Some(worktree_id) = worktree_id {
                        query_bridge.has_running_worktree_terminal(project_id, worktree_id)
                    } else {
                        query_bridge.has_running_project_terminal(project_id)
                    }
                })
                .unwrap();
            operations
                .set_worktree_terminal_session_host(Arc::new(bridge.clone()))
                .unwrap();
            operations
                .set_project_lifecycle_host(Arc::new(bridge.clone()))
                .unwrap();
            let host = AgentApiDesktopHost::new(&operations, &bridge);
            Self {
                project_id: project.id,
                project_path: project_path.to_string_lossy().into_owned(),
                host,
                bridge,
                operations,
                claude_log,
                codex_executable,
                _root: root,
            }
        }

        async fn claude_launch(&self, session_id: &str) -> Option<String> {
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if let Ok(log) = std::fs::read_to_string(&self.claude_log)
                        && let Some(record) = latest_workflow_record(&log, session_id)
                    {
                        return record;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .ok()
        }

        async fn claude_prompt(&self, launch: &str) -> Option<Vec<u8>> {
            let invocation = launch
                .lines()
                .find_map(|line| line.strip_prefix("invocation="))?;
            let path = std::path::PathBuf::from(format!(
                "{}.prompt-{invocation}",
                self.claude_log.to_string_lossy()
            ));
            debug_assert_ne!(path, self.claude_log);
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(prompt) = std::fs::read(&path) {
                        return prompt;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .ok()
        }

        async fn workflow_diagnostics(
            &self,
            project_id: &str,
            terminal_id: &str,
            commands: &[String],
        ) -> String {
            let records = std::fs::read_to_string(&self.claude_log)
                .unwrap_or_else(|error| format!("<unable to read fake Claude log: {error}>"));
            let transcript = self
                .bridge
                .workspace(project_id.to_owned())
                .await
                .ok()
                .and_then(|workspace| {
                    workspace["scrollback"][terminal_id]
                        .as_str()
                        .map(coterm_voice::read_aloud::strip_ansi)
                })
                .unwrap_or_else(|| "<scrollback unavailable>".to_owned());
            let built = if commands.is_empty() {
                "<none>".to_owned()
            } else {
                commands
                    .iter()
                    .enumerate()
                    .map(|(index, command)| format!("command[{}]={command}", index + 1))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            redact_workflow_diagnostics(&format!(
                "expected workflow terminal={terminal_id}\nbuilt implementer commands:\n{built}\nresolved executable and PATH order: see every fake record\nall fake Claude records:\n{records}\nVT-stripped pane scrollback:\n{transcript}"
            ))
        }
    }

    fn latest_workflow_record(log: &str, session_id: &str) -> Option<String> {
        let session_arguments = format!("<--session-id><{session_id}>");
        log.split("COTERM_FAKE_CLAUDE_BEGIN")
            .skip(1)
            .filter(|record| {
                record
                    .lines()
                    .any(|line| line.starts_with("args=") && line.contains(&session_arguments))
            })
            .last()
            .map(|record| format!("COTERM_FAKE_CLAUDE_BEGIN{record}"))
    }

    fn redact_workflow_diagnostics(value: &str) -> String {
        let mut redacted = value.to_owned();
        for (prefix, variable) in [
            ("token=", "ANTHROPIC_AUTH_TOKEN"),
            ("mail_token=", "COTERM_MAIL_TOKEN"),
        ] {
            for token in value.lines().filter_map(|line| line.strip_prefix(prefix)) {
                if token.is_empty() {
                    continue;
                }
                let redacted_assignment =
                    coterm_security::redact_egress(&format!("{variable}={token}"));
                assert!(!redacted_assignment.contains(token));
                redacted = redacted.replace(token, "[REDACTED]");
            }
        }
        coterm_security::redact_pii(&redacted)
    }

    #[test]
    fn workflow_launch_selection_uses_the_last_session_record() {
        let first = "COTERM_FAKE_CLAUDE_BEGIN\ninvocation=1\nargs=<--model><my-glm-flash><--dangerously-skip-permissions>\nCOTERM_FAKE_CLAUDE_END\n";
        let launch = |invocation, session| {
            format!(
                "COTERM_FAKE_CLAUDE_BEGIN\ninvocation={invocation}\nargs=<--model><my-glm-flash><--session-id><{session}><-p><task>\nCOTERM_FAKE_CLAUDE_END\n"
            )
        };
        let old = launch(2, "old-session");
        let expected = launch(3, "expected-session");
        let latest = launch(4, "expected-session");
        let log = format!("{first}{old}{expected}{latest}");
        assert_eq!(
            latest_workflow_record(&log, "expected-session"),
            Some(latest)
        );
    }

    #[test]
    fn workflow_diagnostics_redacts_tokens_without_hiding_path() {
        let redacted = redact_workflow_diagnostics(
            "PATH=C:\\tools;C:\\Windows\\System32\ntoken=coterm-local-dev\nmail_token=fake-secret\nargs=<--session-id><abc>",
        );
        assert!(redacted.contains("PATH=C:\\tools;C:\\Windows\\System32"));
        assert!(!redacted.contains("coterm-local-dev"));
        assert!(!redacted.contains("fake-secret"));
        assert!(redacted.contains("<--session-id><abc>"));
    }

    impl Drop for HostFixture {
        fn drop(&mut self) {
            self.bridge.shutdown();
        }
    }

    fn git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    const TRICKY_WORKFLOW_TASK: &str = "Implement through the real desktop terminal host.\nPreserve 'single', \"double\", <TAG>nested</TAG>, $var, `backticks`, %PATH%, and 中文。\nEnd with another ' quote and </TAG>.";

    fn create_input(project_id: &str, key: &str) -> AgentApiWorkflowCreate {
        AgentApiWorkflowCreate {
            project_id: project_id.to_owned(),
            task: "Implement through the real desktop terminal host.".to_owned(),
            idempotency_key: key.to_owned(),
            branch: None,
            base_ref: None,
            implementer: "claude-local-main".to_owned(),
            reviewer: "codex-local-main".to_owned(),
        }
    }

    #[tokio::test]
    async fn desktop_web_operations_bind_native_agent_transcription() {
        let fixture = HostFixture::new();
        let provider = Arc::new(ProviderFixture::new());
        let orchestrator = fixture.host.start(provider.ports()).await.unwrap();
        let (_service, operations) = fixture.host.web_service(orchestrator);

        let error = operations
            .call("transcribeVoiceAgent", vec![json!({"audioBase64":"AAAA"})])
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "No Live Voice STT provider is available."
        );
    }

    #[tokio::test]
    async fn phone_remote_rpc_shares_pane_operations_but_never_machine_administration() {
        const LOGIN: &str = "phone-owner@example.invalid";
        let fixture = HostFixture::new();
        let hub = coterm_remote::RemoteHub::new(fixture._root.path().join("remote-home"))
            .expect("isolated remote hub");
        let mailbox = crate::remote_mailbox::RemoteMailbox::new(hub.clone());
        let host =
            crate::remote_host::RemoteHost::new(fixture._root.path().join("remote-host").as_path());
        let router = crate::CommandRouter::default();
        crate::remote_commands::register_remote_commands(&router, &hub, &mailbox, &host)
            .expect("remote command surface");
        fixture.host.set_command_router(router);

        let server = fixture
            .host
            .start_web(
                Arc::new(ProviderFixture::new()).ports(),
                AgentApiWebOptions {
                    port: 0,
                    allowed_origin: "self".to_owned(),
                    allowed_hosts: Vec::new(),
                    verify_access: Arc::new(coterm_web::access::TailscaleAccessVerifier::new(
                        Some(LOGIN.to_owned()),
                    )),
                    renderer: None,
                },
            )
            .await
            .expect("real phone HTTP router");
        let origin = format!("http://127.0.0.1:{}", server.port);
        let base = format!("{origin}/api/rpc");
        let client = reqwest::Client::new();
        let rpc = |method: &str, args: serde_json::Value, login: Option<&str>| {
            let mut request = client
                .post(&base)
                .header(reqwest::header::ORIGIN, &origin)
                .json(&json!({"method": method, "args": args}));
            if let Some(login) = login {
                request = request.header("Tailscale-User-Login", login);
            }
            request.send()
        };

        let unauthenticated = rpc("remoteListMachines", json!([]), None)
            .await
            .expect("unauthenticated response");
        assert_eq!(unauthenticated.status(), 401);
        let body = unauthenticated.json::<Value>().await.unwrap();
        assert_eq!(body["error"], "Access authentication required.");
        println!("unauthenticated remoteListMachines: 401 {body}");

        let allowed = rpc("remoteListMachines", json!([]), Some(LOGIN))
            .await
            .expect("authenticated response");
        let status = allowed.status();
        let body = allowed.json::<Value>().await.unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(body, json!({"ok": true, "result": []}));
        println!("authenticated remoteListMachines: 200 {body}");

        for method in [
            "remoteAddMachine",
            "remoteRemoveMachine",
            "remotePairHost",
            "remoteHostStatus",
            "remoteStartHost",
            "remoteStopHost",
        ] {
            let forbidden = rpc(method, json!([]), Some(LOGIN))
                .await
                .expect("admin rejection response");
            assert_eq!(forbidden.status(), 400, "{method}");
            let body = forbidden.json::<Value>().await.unwrap();
            assert_eq!(body, json!({"ok": false, "error": "Invalid request."}));
            println!("authenticated {method}: 400 {body}");
        }

        server.close().await.unwrap();
        hub.shutdown().await;
    }

    /// Phone regression: with a Tailscale remote-config.json the web server
    /// answered 401 then 404 for `/` because no renderer was ever attached.
    /// This drives the production config path the way `tailscale serve`
    /// forwards a phone: loopback peer, Tailscale-User-Login and ts.net host.
    #[tokio::test]
    async fn tailscale_remote_config_serves_the_phone_renderer_rpc_and_live_socket() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        const HOST: &str = "desktop.example.ts.net";
        const ORIGIN: &str = "https://desktop.example.ts.net:8443";
        const LOGIN: &str = "phone-owner@example.invalid";
        let fixture = HostFixture::new();
        let config_path = fixture._root.path().join("remote-config.json");
        std::fs::write(
            &config_path,
            serde_json::to_vec(&json!({
                "authMode": "tailscale",
                "allowedLogin": LOGIN,
                "allowedHosts": [HOST],
            }))
            .unwrap(),
        )
        .unwrap();
        // The embedded bundle as Tauri compiles it into the release executable.
        let index = br#"<!doctype html><script type="module" src="/assets/index-ABCD1234.js"></script><div id="root"></div>"#;
        let app = crate::web_renderer::tests::app_with_assets(&[
            ("index.html", index),
            (
                "assets/index-ABCD1234.js",
                b"window.aiTerminal = 'browser';",
            ),
        ]);
        let renderer = crate::web_renderer::renderer_assets(app.handle());
        // Production wires the desktop command router into the web transport.
        let router = crate::CommandRouter::default();
        crate::workspace_commands::register_workspace_commands(&router, &fixture.operations)
            .unwrap();
        crate::terminal_bridge::register_terminal_commands(&router, &fixture.bridge).unwrap();
        fixture.host.set_command_router(router);

        // Configured web ports must sit in 20000-49151 (never 43127 here).
        let base_port = 44_000 + (std::process::id() % 1_000) as u16;
        let mut server = None;
        for offset in 0..20 {
            let port = 44_000 + (base_port - 44_000 + offset) % 1_000;
            match fixture
                .host
                .start_configured_web_from(
                    Some(config_path.clone()),
                    &coterm_web::config::WebEnvironment::default(),
                    port,
                    Some(renderer.clone()),
                )
                .await
            {
                Ok(started) => {
                    server = Some(started);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(error) => panic!("remote web startup failed: {error}"),
            }
        }
        let server = server.expect("an available loopback test port");
        let base = format!("http://127.0.0.1:{}", server.port);
        let client = reqwest::Client::new();
        let page = |path: &str, login: Option<&str>| {
            let mut request = client
                .get(format!("{base}{path}"))
                .header(reqwest::header::HOST, HOST);
            if let Some(login) = login {
                request = request.header("Tailscale-User-Login", login);
            }
            request.send()
        };

        // Same Access gate as RPC: no identity, or the wrong tailnet user, is 401.
        assert_eq!(page("/", None).await.unwrap().status(), 401);
        assert_eq!(
            page("/", Some("someone-else@example.invalid"))
                .await
                .unwrap()
                .status(),
            401
        );
        let loaded = page("/", Some(LOGIN)).await.unwrap();
        assert_eq!(loaded.status(), 200);
        assert!(
            loaded.headers()[reqwest::header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
        assert_eq!(loaded.bytes().await.unwrap().as_ref(), index);
        let script = page("/assets/index-ABCD1234.js", Some(LOGIN))
            .await
            .unwrap();
        assert_eq!(script.status(), 200);
        assert_eq!(
            script.text().await.unwrap(),
            "window.aiTerminal = 'browser';"
        );
        assert_eq!(
            page("/assets/missing.js", Some(LOGIN))
                .await
                .unwrap()
                .status(),
            404
        );

        // The web transport the bundle uses in a browser: POST /api/rpc ...
        let rpc = client
            .post(format!("{base}/api/rpc"))
            .header(reqwest::header::HOST, HOST)
            .header(reqwest::header::ORIGIN, ORIGIN)
            .header("Tailscale-User-Login", LOGIN)
            .json(&json!({"method": "getSettings", "args": []}))
            .send()
            .await
            .unwrap();
        let status = rpc.status();
        let settings = rpc.json::<serde_json::Value>().await.unwrap();
        assert_eq!(status, 200, "{settings}");
        assert_eq!(settings["ok"], true, "{settings}");
        assert!(settings["result"].is_object(), "{settings}");

        // Phone camera attach: the top bar uploads a downscaled JPEG and pastes
        // the returned local path into the terminal.
        let jpeg = [
            0xFF_u8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0xFF, 0xD9,
        ];
        let upload = client
            .post(format!("{base}/api/rpc"))
            .header(reqwest::header::HOST, HOST)
            .header(reqwest::header::ORIGIN, ORIGIN)
            .header("Tailscale-User-Login", LOGIN)
            .json(&json!({"method": "saveUpload", "args": [{
                "name": "IMG_0001.jpg",
                "mimeType": "image/jpeg",
                "dataBase64": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, jpeg),
            }]}))
            .send()
            .await
            .unwrap();
        let status = upload.status();
        let upload = upload.json::<serde_json::Value>().await.unwrap();
        assert_eq!(status, 200, "{upload}");
        let local_path = std::path::PathBuf::from(upload["result"]["localPath"].as_str().unwrap());
        assert_eq!(std::fs::read(&local_path).unwrap(), jpeg);
        assert_eq!(local_path.extension().unwrap(), "jpg");
        assert!(
            local_path.parent().unwrap().ends_with("uploads"),
            "{upload}"
        );

        // ... and the /live socket, through the same identity gate.
        let socket_request = |login: Option<&str>| {
            let mut request = format!("ws://127.0.0.1:{}/live", server.port)
                .into_client_request()
                .unwrap();
            let headers = request.headers_mut();
            headers.insert("host", HOST.parse().unwrap());
            headers.insert("origin", ORIGIN.parse().unwrap());
            if let Some(login) = login {
                headers.insert("tailscale-user-login", login.parse().unwrap());
            }
            request
        };
        assert!(
            tokio_tungstenite::connect_async(socket_request(None))
                .await
                .is_err()
        );
        let (socket, response) = tokio_tungstenite::connect_async(socket_request(Some(LOGIN)))
            .await
            .expect("authenticated phone live socket");
        assert_eq!(response.status(), 101);

        // A real phone session: open a shell through the bridged RPC, type into
        // it over the socket and receive its output as live terminalData.
        #[cfg(unix)]
        {
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message;
            let mut socket = socket;

            let created = client
                .post(format!("{base}/api/rpc"))
                .header(reqwest::header::HOST, HOST)
                .header(reqwest::header::ORIGIN, ORIGIN)
                .header("Tailscale-User-Login", LOGIN)
                .json(&json!({"method": "createTerminal", "args": [{
                    "projectId": fixture.project_id,
                    "profile": crate::test_support::SHELL_PROFILE,
                    "cwd": fixture.project_path,
                    "title": "phone",
                }]}))
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap();
            assert_eq!(created["ok"], true, "{created}");
            let terminal_id = created["result"]["id"].as_str().unwrap().to_owned();
            // Output "phone-ok" never appears verbatim in the typed command.
            let rpc = json!({"type": "rpc", "id": "w1", "method": "writeTerminal", "args": [{
                "terminalId": terminal_id,
                "data": "printf '%s%s\\n' phone -ok\r",
            }]});
            socket.send(Message::text(rpc.to_string())).await.unwrap();
            let layout_rpc =
                json!({"type": "rpc", "id": "d1", "method": "getDockLayout", "args": []});
            socket
                .send(Message::text(layout_rpc.to_string()))
                .await
                .unwrap();
            let mut saw_layout_reply = false;
            let mut saw_terminal_output = false;
            let saw_output = tokio::time::timeout(Duration::from_secs(30), async {
                while let Some(message) = socket.next().await {
                    let Ok(Message::Text(text)) = message else {
                        continue;
                    };
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if value["type"] == "rpc" && value["id"] == "d1" {
                        assert_eq!(value["ok"], true, "{value}");
                        saw_layout_reply = true;
                    }
                    if value["type"] == "terminalData"
                        && value["payload"]["terminalId"] == terminal_id.as_str()
                        && value["payload"].to_string().contains("phone-ok")
                    {
                        saw_terminal_output = true;
                    }
                    if saw_layout_reply && saw_terminal_output {
                        return true;
                    }
                }
                false
            })
            .await;
            assert_eq!(
                saw_output,
                Ok(true),
                "no terminal output reached the phone socket"
            );
            fixture.bridge.shutdown();
            drop(socket);
        }
        #[cfg(not(unix))]
        drop(socket);
        server.close().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_api_host_returns_alt_screen_text_for_plain_remote_pty_over_http() {
        let fixture = HostFixture::new();
        let providers = Arc::new(ProviderFixture::new()).ports();
        fixture
            .operations
            .set_settings(json!({"agentApi":{"token":"desktop-host-test-token"}}))
            .unwrap();
        let server = fixture
            .host
            .start_web(
                providers,
                AgentApiWebOptions {
                    port: 0,
                    allowed_origin: "self".to_owned(),
                    allowed_hosts: Vec::new(),
                    verify_access: Arc::new(coterm_web::access::TailscaleAccessVerifier::new(None)),
                    renderer: None,
                },
            )
            .await
            .unwrap();
        let token = "desktop-host-test-token";
        let layout = fixture
            .bridge
            .open_tile(json!({"projectId":fixture.project_id}))
            .await
            .unwrap();
        let terminal_id = layout["selectedTerminalId"].as_str().unwrap().to_owned();
        fixture
            .bridge
            .write(json!({
                "terminalId":terminal_id,
                "data":"printf '\\033]0;✳ Claude Code\\007\\033[?1049h\\033[HClaude Code\\r\\nREMOTE_ALT_SCREEN_HTTP\\n'\r",
                "source":"automation"
            }))
            .unwrap();
        let client = reqwest::Client::new();
        let mut latest = serde_json::Value::Null;
        for _ in 0..100 {
            let response = client
                .get(format!(
                    "http://127.0.0.1:{}/api/v1/agent/session/{terminal_id}",
                    server.port
                ))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            latest = response.json::<Value>().await.unwrap();
            if latest["screenText"]
                .as_str()
                .is_some_and(|screen| screen.contains("REMOTE_ALT_SCREEN_HTTP"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(latest["scrollbackMode"], "alternate-screen");
        assert_eq!(latest["scrollback"], "");
        assert!(
            latest["screenText"]
                .as_str()
                .is_some_and(|screen| screen.contains("REMOTE_ALT_SCREEN_HTTP")),
            "{latest}"
        );
        let info = fixture.bridge.terminal_info(&terminal_id).unwrap();
        assert!(info.is_agent);
        assert_eq!(info.agent_profile.as_deref(), Some("claude-remote"));
        assert!(info.agent_handle.is_some());
        server.close().await.unwrap();
        fixture.bridge.shutdown();
    }

    #[tokio::test]
    async fn desktop_and_authenticated_web_share_persistent_live_voice_surface() {
        let fixture = HostFixture::new();
        struct AgentFixture;
        #[async_trait]
        impl coterm_voice::live_control::PersistentVoiceAgent for AgentFixture {
            async fn turn(
                &self,
                _utterance: &str,
            ) -> Result<Option<coterm_contracts::dto::AgentApiVoiceTurnResult>, String>
            {
                Ok(None)
            }

            fn interrupt(&self) {}
        }
        let persistent_voice = crate::live_voice::NativePersistentVoice::for_test(
            &fixture.operations,
            Arc::new(AgentFixture),
        );
        fixture.host.set_persistent_voice(persistent_voice.clone());
        let router = crate::CommandRouter::default();
        crate::voice_boundary::register_voice_boundary_commands(
            &router,
            None,
            Some(persistent_voice.clone()),
        )
        .unwrap();

        let base_port = 18_000 + (std::process::id() % 1_000) as u16;
        let mut server = None;
        for offset in 0..20 {
            let port = 18_000 + (base_port - 18_000 + offset) % 1_000;
            let options = AgentApiWebOptions {
                port,
                allowed_origin: "self".to_owned(),
                allowed_hosts: Vec::new(),
                verify_access: Arc::new(coterm_web::access::TailscaleAccessVerifier::new(None)),
                renderer: None,
            };
            match fixture
                .host
                .start_web(Arc::new(ProviderFixture::new()).ports(), options)
                .await
            {
                Ok(started) => {
                    server = Some(started);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(error) => panic!("persistent voice web startup failed: {error}"),
            }
        }
        let server = server.expect("an available loopback test port");
        let client = reqwest::Client::new();
        let rpc_url = format!("http://127.0.0.1:{}/api/rpc", server.port);
        let unauthenticated = client
            .post(&rpc_url)
            .header(
                reqwest::header::ORIGIN,
                format!("http://127.0.0.1:{}", server.port),
            )
            .json(&json!({"method":"liveVoiceSession","args":[{"action":"start"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), reqwest::StatusCode::UNAUTHORIZED);

        let response = client
            .post(&rpc_url)
            .header(
                reqwest::header::ORIGIN,
                format!("http://127.0.0.1:{}", server.port),
            )
            .header("tailscale-user-login", "voice-test@example.invalid")
            .json(&json!({"method":"liveVoiceSession","args":[{"action":"start"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let started = response.json::<serde_json::Value>().await.unwrap();
        assert!(started["ok"].as_bool().unwrap());
        let voice_session_id = started["result"]["session"]["id"].as_str().unwrap();
        assert_eq!(started["result"]["session"]["transport"], "chunked");
        assert!(started["result"]["live"].is_null());

        let desktop = router
            .invoke(
                "voice:live-session",
                json!({"input":{"action":"get","voiceSessionId":voice_session_id}}),
            )
            .await
            .unwrap();
        assert_eq!(desktop["session"]["id"], voice_session_id);
        assert_eq!(desktop["session"]["transport"], "chunked");

        persistent_voice.shutdown().await;
        server.close().await.unwrap();
    }

    #[tokio::test]
    async fn desktop_web_operations_share_workspace_and_terminal_replay() {
        let root = tempfile::tempdir().unwrap();
        let mut repository = Repository::open(root.path().join("workspace.sqlite")).unwrap();
        let project = repository
            .create_project(CreateProjectInput {
                name: "Packaged web workspace".to_owned(),
                workspace_path: root.path().to_string_lossy().into_owned(),
            })
            .unwrap();
        let conversation = repository
            .create_conversation(CreateConversationInput {
                project_id: project.id.clone(),
                name: "Packaged web conversation".to_owned(),
                provider: "claude-official".to_owned(),
            })
            .unwrap();
        let events = coterm_core::AppEventBus::default();
        let workspace = coterm_core::WorkspaceOperations::new(
            repository,
            "1.5.80".to_owned(),
            root.path().join("user-data"),
            events.clone(),
        );
        let bridge = TerminalBridge::new(&workspace, events).unwrap();
        let operations = super::DesktopAgentOperations {
            terminals: bridge.clone(),
            artifacts: WorkspaceFiles::new(&workspace),
            workspace,
            approvals: Arc::new(coterm_core::ApprovalBroker::new()),
            provider_runs: None,
            browser: None,
            commands: None,
        };
        let value = |outcome| match outcome {
            WebOperationOutcome::Value(value) => value,
            other => panic!("expected a web value, got {other:?}"),
        };

        let bootstrap = value(operations.call("bootstrap", vec![]).await.unwrap());
        assert_eq!(bootstrap["projects"][0]["id"], project.id);
        assert!(
            value(
                operations
                    .call("listEvents", vec![json!(conversation.id)])
                    .await
                    .unwrap()
            )
            .as_array()
            .unwrap()
            .is_empty()
        );
        let replay = value(
            operations
                .call("getTerminalWorkspace", vec![json!(project.id)])
                .await
                .unwrap(),
        );
        assert!(replay["terminals"].as_array().unwrap().is_empty());
        assert!(replay["scrollback"].as_object().unwrap().is_empty());
        assert_eq!(
            value(
                operations
                    .call("requestReadAloud", vec![json!("not-a-uuid")])
                    .await
                    .unwrap(),
            ),
            json!({"ok":false,"error":"invalid_input"})
        );
        bridge.shutdown();
    }

    #[tokio::test]
    async fn agent_state_explanation_accepts_string_and_object_terminal_ids() {
        let root = tempfile::tempdir().unwrap();
        let repository = Repository::open(root.path().join("workspace.sqlite")).unwrap();
        let events = coterm_core::AppEventBus::default();
        let workspace = coterm_core::WorkspaceOperations::new(
            repository,
            "test".to_owned(),
            root.path().join("user-data"),
            events.clone(),
        );
        let bridge = TerminalBridge::new(&workspace, events).unwrap();
        let operations = super::DesktopAgentOperations {
            terminals: bridge.clone(),
            artifacts: WorkspaceFiles::new(&workspace),
            workspace,
            approvals: Arc::new(coterm_core::ApprovalBroker::new()),
            provider_runs: None,
            browser: None,
            commands: None,
        };
        let terminal_id = "00000000-0000-4000-8000-000000000000";
        let mut responses = Vec::new();
        for argument in [json!(terminal_id), json!({"terminalId": terminal_id})] {
            let outcome = operations
                .call("getAgentStateExplanation", vec![argument])
                .await
                .expect("both terminal ID forms dispatch successfully");
            let WebOperationOutcome::Value(value) = outcome else {
                panic!("expected the terminal service response");
            };
            responses.push(value);
        }
        assert_eq!(responses[0], responses[1]);
        bridge.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_api_web_interactions_resolve_the_shared_provider_broker() {
        let fixture = HostFixture::new();
        let operations = super::DesktopAgentOperations {
            terminals: fixture.bridge.clone(),
            artifacts: WorkspaceFiles::new(&fixture.operations),
            workspace: fixture.operations.clone(),
            approvals: fixture.host.approvals(),
            provider_runs: None,
            browser: None,
            commands: None,
        };
        let approval = fixture.host.approvals().request();
        let outcome = operations
            .call(
                "resolveApproval",
                vec![json!({"requestId":approval.request_id,"decision":"accept"})],
            )
            .await
            .unwrap();
        assert!(matches!(outcome, WebOperationOutcome::Undefined));
        assert_eq!(approval.decision.await, ProviderApprovalDecision::Accept);

        let input = fixture.host.approvals().request_input();
        let outcome = operations
            .call(
                "resolveUserInput",
                vec![json!({"requestId":input.request_id,"answers":{"q":["web answer"]}})],
            )
            .await
            .unwrap();
        assert!(matches!(outcome, WebOperationOutcome::Undefined));
        assert_eq!(
            input.answers.await.unwrap().get("q").unwrap(),
            &vec!["web answer".to_owned()]
        );

        // Resolving an already completed request remains a successful void RPC.
        let duplicate = operations
            .call(
                "resolveApproval",
                vec![json!({"requestId":"unknown","decision":"cancel"})],
            )
            .await
            .unwrap();
        assert!(matches!(duplicate, WebOperationOutcome::Undefined));
        fixture.bridge.shutdown();
    }

    #[tokio::test]
    async fn agent_api_host_runs_workflow_on_real_worktree_and_pty() {
        let fixture = HostFixture::new();
        let reviewer = CodexAgentApiReviewer::with_executable(
            Arc::new(fixture.operations.clone()),
            fixture.codex_executable.clone(),
        );
        let mut providers = fixture
            .host
            .native_provider_ports(Vec::new(), Arc::new(fixture.operations.clone()));
        providers.reviewer = Arc::new(reviewer);
        let recording_commands = Arc::new(RecordingImplementerCommands::default());
        providers.commands = recording_commands.clone();
        let orchestrator = fixture.host.start(providers).await.unwrap();
        let mut input = create_input(&fixture.project_id, "real-host");
        input.task = TRICKY_WORKFLOW_TASK.to_owned();
        let created = orchestrator.create(input).await.unwrap();
        let workflow = tokio::time::timeout(
            Duration::from_secs(20),
            orchestrator.wait_for_idle(&created.id),
        )
        .await
        .expect("real host workflow timed out")
        .unwrap();
        assert_eq!(
            workflow.state,
            AgentApiWorkflowState::ReadyForHumanReview,
            "{workflow:?}"
        );
        let terminal_id = workflow.terminal_id.as_deref().unwrap();
        let launch = fixture
            .claude_launch(workflow.session_id.as_deref().unwrap())
            .await;
        let diagnostics = fixture
            .workflow_diagnostics(
                &fixture.project_id,
                terminal_id,
                &recording_commands.commands(),
            )
            .await;
        let launch = launch.unwrap_or_default();
        assert!(!launch.is_empty(), "{diagnostics}");
        let prompts = recording_commands.prompts();
        let expected_prompt = prompts.last().expect("recorded implementer prompt");
        let actual_prompt = fixture
            .claude_prompt(&launch)
            .await
            .unwrap_or_else(|| panic!("missing byte-exact prompt recording\n{diagnostics}"));
        assert_eq!(
            actual_prompt,
            expected_prompt.as_bytes(),
            "multiline prompt must survive PTY injection byte-exactly\n{diagnostics}"
        );
        assert!(
            launch.contains("proxy=http://127.0.0.1:18444\n"),
            "{diagnostics}"
        );
        assert!(launch.contains("token=coterm-local-dev\n"), "{diagnostics}");
        assert!(launch.contains("telemetry=1\n"), "{diagnostics}");
        assert!(
            launch.contains(&format!("<{}>", workflow.session_id.as_deref().unwrap())),
            "{diagnostics}"
        );
        assert!(
            launch.contains("Implement through the real desktop terminal host."),
            "{diagnostics}"
        );
        assert!(!launch.contains("<--resume>"), "{diagnostics}");
        let review = std::fs::read_to_string(fixture._root.path().join("codex-review.log"))
            .unwrap()
            .replace("\r\n", "\n");
        assert!(
            review.contains("model_providers.glm.base_url=\"http://127.0.0.1:18444/v1\""),
            "{review}"
        );
        assert!(review.contains("token=coterm-local-dev\n"), "{review}");
        assert!(review.contains(r#""approvalPolicy":"never""#), "{review}");
        assert!(review.contains(r#""sandbox":"read-only""#), "{review}");
        assert!(review.contains("UNTRUSTED_TERMINAL_HISTORY"), "{review}");
        let handoff_id = workflow
            .handoff_id
            .as_deref()
            .expect("native handoff ledger id");
        let (packet_json, summarizer_profile): (String, String) = fixture
            .operations
            .repository_handle()
            .lock()
            .unwrap()
            .database()
            .connection()
            .query_row(
                "SELECT packet_json, summarizer_profile FROM terminal_handoffs WHERE id = ?1",
                [handoff_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("persisted native handoff packet");
        assert!(
            packet_json.contains("sanitized-scrollback"),
            "{packet_json}"
        );
        assert_eq!(summarizer_profile, "deterministic");
        assert!(!packet_json.contains(terminal_id), "{packet_json}");
        let terminal = fixture
            .bridge
            .terminal(terminal_id)
            .expect("live workflow PTY");
        assert_eq!(terminal.project_id, fixture.project_id);
        assert_eq!(terminal.worktree_id, workflow.worktree_id);
        assert_eq!(terminal.agent_profile.as_deref(), Some("claude-local-main"));
        assert_eq!(terminal.native_session_id, workflow.session_id);
        let worktree = coterm_core::WorktreeManager::new(&fixture.operations)
            .get(workflow.worktree_id.as_deref().unwrap())
            .unwrap()
            .expect("persisted workflow worktree");
        assert_eq!(worktree.native_session_id, workflow.session_id);
        assert_eq!(worktree.permissions_preset, WorktreePermissionsPreset::Ask);
        assert!(
            worktree.worktree_path.starts_with(
                &fixture
                    .operations
                    .user_data_path()
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert_ne!(worktree.worktree_path, fixture.project_path);
        let launch_cwd = launch
            .lines()
            .find_map(|line| line.strip_prefix("cwd="))
            .unwrap_or_else(|| panic!("{diagnostics}"));
        assert_eq!(
            Path::new(launch_cwd).canonicalize().unwrap(),
            Path::new(&worktree.worktree_path).canonicalize().unwrap(),
            "{diagnostics}"
        );
        let workspace = fixture
            .bridge
            .workspace(fixture.project_id.clone())
            .await
            .unwrap();
        let pane_text = workspace["scrollback"][terminal_id]
            .as_str()
            .expect("workflow pane scrollback");
        assert!(pane_text.contains("WORKFLOW_HOST_READY"), "{diagnostics}");
        assert!(
            !pane_text.contains("coterm-local-dev"),
            "the auth token must not echo into the pane\n{diagnostics}"
        );
        orchestrator.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_api_web_terminal_launch_uses_active_profile_shim() {
        let fixture = HostFixture::new();
        let base_port = 18_000 + (std::process::id() % 1_000) as u16;
        let mut server = None;
        for offset in 0..20 {
            let port = 18_000 + (base_port - 18_000 + offset) % 1_000;
            let providers = fixture
                .host
                .native_provider_ports(Vec::new(), Arc::new(fixture.operations.clone()));
            let options = AgentApiWebOptions {
                port,
                allowed_origin: "self".to_owned(),
                allowed_hosts: Vec::new(),
                verify_access: Arc::new(coterm_web::access::TailscaleAccessVerifier::new(None)),
                renderer: None,
            };
            match fixture.host.start_web(providers, options).await {
                Ok(started) => {
                    server = Some(started);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(error) => panic!("native desktop terminal launch startup failed: {error}"),
            }
        }
        let server = server.expect("an available loopback test port");
        let response = reqwest::Client::new()
            .post(format!(
                "http://127.0.0.1:{}/api/v1/agent/terminals",
                server.port
            ))
            .bearer_auth("desktop-host-test-token")
            .json(&json!({
                "projectId": fixture.project_id,
                "agentProfile": "claude-local-main",
                "task": "launch 'quoted' $(literal)",
                "resumeSessionId": "native-session-1"
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let created = response.json::<serde_json::Value>().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::OK, "{created}");
        assert_eq!(created["launched"], true);
        assert_eq!(created["terminal"]["agentProfile"], "claude-local-main");
        assert!(
            created["supportedAgentProfiles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|profile| profile == "codex-local-main")
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let launch = loop {
            let contents = std::fs::read_to_string(&fixture.claude_log).unwrap_or_default();
            if contents.contains("launch 'quoted' $(literal)") {
                break contents;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "generic agent CLI did not launch"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert!(launch.contains("proxy=http://127.0.0.1:18444\n"));
        assert!(launch.contains("token=coterm-local-dev\n"));
        assert!(launch.contains("<--model><my-glm-flash>"));
        assert!(launch.contains("<--resume><native-session-1>"));
        assert!(launch.contains("<-p><launch 'quoted' $(literal)>"));
        server.close().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_api_web_startup_serves_native_workflow_and_handoff() {
        let fixture = HostFixture::new();
        let base_port = 18_000 + (std::process::id() % 1_000) as u16;
        let mut server = None;
        for offset in 0..20 {
            let port = 18_000 + (base_port - 18_000 + offset) % 1_000;
            let reviewer = CodexAgentApiReviewer::with_executable(
                Arc::new(fixture.operations.clone()),
                fixture.codex_executable.clone(),
            );
            let mut providers = fixture
                .host
                .native_provider_ports(Vec::new(), Arc::new(fixture.operations.clone()));
            providers.reviewer = Arc::new(reviewer);
            let options = AgentApiWebOptions {
                port,
                allowed_origin: "self".to_owned(),
                allowed_hosts: Vec::new(),
                verify_access: Arc::new(coterm_web::access::TailscaleAccessVerifier::new(None)),
                renderer: None,
            };
            match fixture.host.start_web(providers, options).await {
                Ok(started) => {
                    server = Some(started);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(error) => panic!("native desktop web startup failed: {error}"),
            }
        }
        let server = server.expect("an available loopback test port");
        let client = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{}", server.port);
        let create = client
            .post(format!("{base}/api/v1/agent/workflow"))
            .bearer_auth("desktop-host-test-token")
            .json(&create_input(&fixture.project_id, "real-web-startup"))
            .send()
            .await
            .unwrap();
        assert_eq!(create.status(), reqwest::StatusCode::ACCEPTED);
        let created = create.json::<serde_json::Value>().await.unwrap();
        let workflow_id = created["workflow"]["id"].as_str().unwrap().to_owned();
        let workflow = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let current = fixture
                    .operations
                    .repository_handle()
                    .lock()
                    .unwrap()
                    .get_agent_api_workflow(&workflow_id)
                    .unwrap()
                    .unwrap();
                if matches!(
                    current.state,
                    AgentApiWorkflowState::ReadyForHumanReview
                        | AgentApiWorkflowState::NeedsHuman
                        | AgentApiWorkflowState::Failed
                        | AgentApiWorkflowState::Canceled
                ) {
                    break current;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("web-started workflow timed out");
        assert_eq!(workflow.state, AgentApiWorkflowState::ReadyForHumanReview);
        let terminal_id = workflow.terminal_id.as_deref().unwrap();
        let launch = std::fs::read_to_string(&fixture.claude_log).unwrap();
        let mail_url = launch
            .lines()
            .find_map(|line| line.strip_prefix("mail_url="))
            .expect("agent inherited the configured pane-mail base URL");
        let mail_handle = launch
            .lines()
            .find_map(|line| line.strip_prefix("mail_handle="))
            .expect("agent inherited its stable mail handle");
        let mail_token = launch
            .lines()
            .find_map(|line| line.strip_prefix("mail_token="))
            .expect("agent inherited its pane-specific mail token");
        assert_eq!(mail_url, format!("{base}/api/v1/mail"));
        assert_eq!(mail_handle, "claude-1");
        assert_eq!(mail_token.len(), 48);
        assert!(mail_token.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(
            fixture
                .bridge
                .terminal(terminal_id)
                .unwrap()
                .agent_handle
                .as_deref(),
            Some(mail_handle)
        );
        let who = client
            .post(format!("{mail_url}/who"))
            .bearer_auth(mail_token)
            .send()
            .await
            .unwrap();
        assert_eq!(who.status(), reqwest::StatusCode::OK);
        let who = who.json::<serde_json::Value>().await.unwrap();
        assert_eq!(who["selfHandle"], mail_handle);
        assert_eq!(who["rows"][0]["handle"], mail_handle);
        assert_eq!(who["rows"][0]["profile"], "claude-local-main");

        let handoff = client
            .post(format!(
                "{base}/api/v1/agent/session/{terminal_id}/handoff-packet"
            ))
            .bearer_auth("desktop-host-test-token")
            .json(&json!({
                "targetProfile": "codex-local-main",
                "objective": "Review the real terminal through the production HTTP adapter.",
                "idempotencyKey": "real-web-handoff"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(handoff.status(), reqwest::StatusCode::OK);
        let handoff = handoff.json::<serde_json::Value>().await.unwrap();
        assert_eq!(handoff["provenance"]["reused"], false);
        assert_eq!(handoff["provenance"]["summarizerProfile"], "deterministic");
        assert!(
            handoff["packet"]["sourceSessionId"]
                .as_str()
                .is_some_and(|id| id.starts_with("ref-") && id.len() == 28)
        );
        assert!(!handoff["packet"].to_string().contains(terminal_id));
        assert!(
            handoff["formattedPrompt"]
                .as_str()
                .unwrap()
                .contains("UNTRUSTED_TERMINAL_HISTORY")
        );

        let reused = client
            .post(format!(
                "{base}/api/v1/agent/session/{terminal_id}/handoff-packet"
            ))
            .bearer_auth("desktop-host-test-token")
            .json(&json!({
                "targetProfile": "codex-local-main",
                "objective": "Review the real terminal through the production HTTP adapter.",
                "idempotencyKey": "real-web-handoff"
            }))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        assert_eq!(reused["provenance"]["reused"], true);
        let read = client
            .get(format!("{base}/api/v1/agent/workflow/{workflow_id}"))
            .bearer_auth("desktop-host-test-token")
            .send()
            .await
            .unwrap();
        assert_eq!(read.status(), reqwest::StatusCode::OK);
        assert_eq!(
            read.json::<serde_json::Value>().await.unwrap()["workflow"]["state"],
            "ready_for_human_review"
        );
        server.close().await.unwrap();
    }

    #[tokio::test]
    async fn agent_api_web_startup_serves_workspace_artifact_preview() {
        let fixture = HostFixture::new();
        let base_port = 18_000 + (std::process::id() % 1_000) as u16;
        let mut server = None;
        for offset in 0..20 {
            let port = 18_000 + (base_port - 18_000 + offset) % 1_000;
            let options = AgentApiWebOptions {
                port,
                allowed_origin: "self".to_owned(),
                allowed_hosts: Vec::new(),
                verify_access: Arc::new(coterm_web::access::TailscaleAccessVerifier::new(None)),
                renderer: None,
            };
            match fixture
                .host
                .start_web(Arc::new(ProviderFixture::new()).ports(), options)
                .await
            {
                Ok(started) => {
                    server = Some(started);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(error) => panic!("artifact preview web startup failed: {error}"),
            }
        }
        let server = server.expect("an available loopback test port");
        let html_path = Path::new(&fixture.project_path).join("preview #.html");
        std::fs::write(
            &html_path,
            "<!doctype html><div>native desktop preview</div>",
        )
        .unwrap();
        std::fs::write(
            Path::new(&fixture.project_path).join("relative #.js"),
            "globalThis.nativePreviewAsset = true;",
        )
        .unwrap();
        let router = crate::CommandRouter::default();
        crate::workspace_commands::register_workspace_commands_with_web_port(
            &router,
            &fixture.operations,
            fixture.host.web_port(),
            fixture.host.launch_provider(),
        )
        .unwrap();
        let preview = router
            .invoke(
                "artifact:read",
                json!({"input":{"projectId":fixture.project_id,"path":html_path}}),
            )
            .await
            .expect("production workspace command returns the live preview URL");
        let preview_url = preview["previewUrl"]
            .as_str()
            .expect("HTML artifact preview URL");
        assert!(preview_url.starts_with(&format!(
            "http://127.0.0.1:{}/artifact-preview/",
            server.port
        )));

        let client = reqwest::Client::new();
        let response = client.get(preview_url).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response.headers()[reqwest::header::CONTENT_SECURITY_POLICY],
            "sandbox allow-scripts allow-popups allow-popups-to-escape-sandbox allow-forms allow-modals allow-downloads"
        );
        assert_eq!(
            response.text().await.unwrap(),
            "<!doctype html><div>native desktop preview</div>"
        );
        let asset_url = reqwest::Url::parse(preview_url)
            .unwrap()
            .join("relative%20%23.js")
            .unwrap();
        let asset = client.get(asset_url).send().await.unwrap();
        assert_eq!(asset.status(), reqwest::StatusCode::OK);
        assert_eq!(
            asset.text().await.unwrap(),
            "globalThis.nativePreviewAsset = true;"
        );

        let rpc = client
            .post(format!("http://127.0.0.1:{}/api/rpc", server.port))
            .header(
                reqwest::header::ORIGIN,
                format!("http://127.0.0.1:{}", server.port),
            )
            .header("tailscale-user-login", "artifact-preview@example.invalid")
            .json(&json!({"method":"readArtifact","args":[{
                "projectId":fixture.project_id,"path":html_path
            }]}))
            .send()
            .await
            .unwrap();
        assert_eq!(rpc.status(), reqwest::StatusCode::OK);
        let rpc = rpc.json::<serde_json::Value>().await.unwrap();
        let web_preview_url = rpc["result"]["previewUrl"]
            .as_str()
            .expect("authenticated web RPC uses the same live preview host");
        assert!(web_preview_url.starts_with(&format!(
            "http://127.0.0.1:{}/artifact-preview/",
            server.port
        )));
        assert_eq!(
            client.get(web_preview_url).send().await.unwrap().status(),
            reqwest::StatusCode::OK
        );
        server.close().await.unwrap();
    }

    #[tokio::test]
    async fn agent_api_host_recovers_before_resuming_work_and_never_replays_dispatch() {
        let fixture = HostFixture::new();
        let created = fixture
            .operations
            .repository_handle()
            .lock()
            .unwrap()
            .create_agent_api_workflow(create_input(&fixture.project_id, "recover-host"))
            .unwrap();
        fixture
            .operations
            .repository_handle()
            .lock()
            .unwrap()
            .save_agent_api_workflow(
                coterm_contracts::dto::AgentApiWorkflow {
                    state: AgentApiWorkflowState::DispatchingImplementation,
                    ..created.clone()
                },
                created.revision,
            )
            .unwrap();
        let provider = Arc::new(ProviderFixture::new());
        let orchestrator = fixture.host.start(provider.ports()).await.unwrap();
        let (recovered, _) = orchestrator.get(&created.id).unwrap();
        assert_eq!(recovered.state, AgentApiWorkflowState::NeedsHuman);
        assert_eq!(
            recovered.last_outcome.unwrap().code,
            "restart_ambiguous_dispatch"
        );
        assert_eq!(provider.command_count(), 0);
        orchestrator.shutdown().await;
    }
}
