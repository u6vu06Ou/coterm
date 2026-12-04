#![recursion_limit = "256"]

//! Application operations, run coordination, and shared events for Coterm.

pub mod artifact_previews;

mod agent_mailbox;
mod agentapi_orchestrator;
#[cfg(test)]
mod agentapi_orchestrator_tests;
mod agentapi_production_runtime;
mod agentapi_semantic;
mod agentapi_semantic_projector;
#[cfg(test)]
mod agentapi_semantic_projector_tests;
#[cfg(test)]
mod agentapi_semantic_tests;
mod agentapi_state_service;
mod agentapi_voice_orchestrator;
mod approvals_and_interactions;
mod attention_center;
mod checkpoint_manager;
#[cfg(test)]
mod checkpoint_manager_tests;
mod claude_history;
mod conversation_summarizer;
mod desktop_operations;
mod dock_session;
mod event_bus;
mod free_summary_pipeline;
mod handoff_manager;
mod logger;
mod office_preview;
mod provider_runtime;
mod run_coordinator;
#[cfg(test)]
mod run_coordinator_tests;
mod session_index;
mod session_wait;
mod settings;
mod terminal_handoff_service;
mod workspace_defaults;
mod workspace_files;
mod workspace_operations;
mod worktree_checkpoints;
mod worktree_manager;
mod worktree_resume;

pub use agent_mailbox::{
    AgentMailbox, MAIL_MESSAGE_MAX_CHARS, MAIL_PAIR_PAUSE_THRESHOLD, MAIL_PAIR_WINDOW_MS,
    MAIL_RATE_LIMIT_PER_MINUTE, MAIL_TTL_MS, MAIL_WAIT_DEFAULT_TIMEOUT_SECONDS, MailSendOutcome,
    MailboxBindings, MailboxControlError, MailboxName, MailboxScreen, MailboxSpawnIdentity,
    MailboxTerminalContext, MailboxWait, MailboxWho, MailboxWhoRow, profile_prefix,
    sanitize_mail_text,
};
pub use agentapi_orchestrator::{
    AGENTAPI_MAX_ACTIVE, AGENTAPI_MAX_REVIEW_LOOPS, AgentApiError, AgentApiHandoffContext,
    AgentApiImplementationContext, AgentApiOrchestrator, AgentApiReviewRunResult, AgentApiRuntime,
    AgentApiRuntimeWaitResult, AgentApiWaitOutcome, parse_strict_review_result,
};
pub use agentapi_production_runtime::{
    AgentApiGitDiff, AgentApiHandoffBuilder, AgentApiImplementerCommandInput,
    AgentApiImplementerCommands, AgentApiProductionDependencies, AgentApiProductionRuntime,
    AgentApiReviewer, AgentApiSettingsProvider, AgentApiTerminalHost, AgentApiWaitFuture,
    AgentApiWorkflowWaiter, AgentApiWorktreeHost, BoundedAgentApiGitDiff,
};
pub use agentapi_semantic::{
    AgentApiSemanticTurnStatus, PendingInteractionStore, SemanticObservedAt,
    SemanticProjectionMeta, SemanticTaskPatch, SemanticTurnPatch, SessionSemanticStore,
    semantic_source_rank,
};
pub use agentapi_semantic_projector::{
    AgentSemanticProjector, AgentSemanticProjectorHost, AgentSemanticSubscription,
    AgentSemanticTranscript, AgentSemanticTranscriptFuture, AgentSemanticTranscriptMessage,
    AgentSemanticTranscriptProvider, AgentSemanticWorldListener, SemanticTranscriptRole,
    SemanticTurnSummaryKind, identity_from_agent_profile, interaction_from_provider_event,
};
pub use agentapi_state_service::{
    AGENTAPI_LOCALE_EN_US, AGENTAPI_LOCALE_ZH_CN, AGENTAPI_LOCALE_ZH_TW, AgentApiAttentionRow,
    AgentApiAttentionSource, AgentApiDockLayoutFuture, AgentApiDockSource, AgentApiFastIntentKind,
    AgentApiLocale, AgentApiProjectRow, AgentApiProjectSource, AgentApiStateService,
    AgentApiStateServiceDeps, AgentApiSubscription, AgentApiTerminalSnapshot,
    AgentApiTerminalSource, AgentApiWorldListener, classify_agent_api_fast_intent,
};
pub use agentapi_voice_orchestrator::{
    AGENTAPI_VOICE_HISTORY_MAX_TURNS, AgentApiSendInput, AgentApiTargetCandidate,
    AgentApiTargetQuery, AgentApiTargetResolution, AgentApiVoiceError, AgentApiVoiceInterrupt,
    AgentApiVoiceOrchestrator, AgentApiVoiceOrchestratorDeps, AgentApiVoiceRecentTurn,
    AgentApiVoiceSend, AgentApiVoiceSettings, AgentApiVoiceSignal, AgentApiVoiceSupervisorSurface,
    AgentApiVoiceWorldState, ParsedRelay, ambiguous_pending_text, ambiguous_target_text,
    detect_summary_intent, is_contextual_pending_reply, parse_relay_intent,
    pending_reply_sent_text, relay_sent_text, resolve_agent_api_target, target_not_found_text,
};
pub use approvals_and_interactions::{
    ApprovalBroker, ApprovalContext, ApprovalRequest, ApprovalSignal, ApprovalSignalKind,
    ApprovalSignalState, BrowserInteractionContext, BrowserInteractionKind,
    DEFAULT_INTERACTION_TIMEOUT_MS, InteractionInputError, TerminalInteractionContext,
    UserInputRequest, broker_terminal_state, provider_terminal_state,
};
pub use attention_center::{AttentionCenter, AttentionNotification, is_attention_state};
pub use checkpoint_manager::{CheckpointManager, TurnCheckpointInput};
pub use claude_history::{
    ClaudeHistory, ClaudeHistoryError, ClaudeHistoryMessage, ClaudeHistoryResolution,
    ClaudeHistoryRole, ClaudeHistorySession, ClaudeHistoryTranscript, canonical_path,
    infer_profile_id, owning_project,
};
pub use conversation_summarizer::{
    ConversationSummarizer, SUMMARY_TRANSCRIPT_CHAR_LIMIT, SummarizeStaleResult,
};
pub use coterm_contracts::dto::{MessageInput, TerminalCommand, TerminalCommandInput};
pub use desktop_operations::{DesktopOperations, DesktopProviderDiagnostics};
pub use dock_session::{
    DockRestoreBatch, DockSessionManager, MAX_DOCK_TILES, RestoredPane, dock_shape_valid,
};
pub use event_bus::{AppEvent, AppEventBus, EventChannel};
pub use free_summary_pipeline::{
    FreeSummarySession, SUMMARY_FRAGMENT_LIMIT, SUMMARY_MERGE_INPUT_LIMIT, SUMMARY_PROMPT_LIMIT,
    SUMMARY_TIMEOUT, SUMMARY_TIMEOUT_MS, SummaryError, chunk_summary_text, group_summary_fragments,
    joined_summary_length,
};
pub use handoff_manager::HandoffManager;
pub use logger::{
    DesktopLogger, GlobalLogger, LogCategory, LogEntryFilter, LogLevel, LogSink, LoggerHealth,
    ProcessMemorySnapshot, RingEntry, get_log_file_path, get_logger_health, get_process_memory,
    get_recent_log_entries, init_logger, write_crash_log,
};
pub use provider_runtime::{
    ClaudeModel, EventType, ProviderAdapter, ProviderApprovalDecision, ProviderApprovalFuture,
    ProviderError, ProviderErrorCode, ProviderEvent, ProviderEventSink, ProviderInputFuture,
    ProviderInteractionBroker, ProviderPermissionPreset, ProviderResult, ProviderRunContext,
    ProviderRunMode, ProviderRunResult, ProviderTokenUsage, ProviderUserInputAnswers,
};
pub use run_coordinator::{
    RunCapabilityDetector, RunCheckpointer, RunCoordinator, RunCoordinatorError, RunHandoffManager,
    RunResult, TurnStart, format_handoff_prompt,
};
pub use session_index::{
    SessionIndex, SessionIndexError, SessionIndexStatus, SessionSearchHit, SessionSyncSummary,
    SessionTokenStats,
};
pub use session_wait::{
    DEFAULT_WAIT_LIMITS, SessionWaitCoordinator, SessionWaitError, SessionWaitHandle,
    SessionWaitOwner, SessionWaitSignal, WAIT_DEFAULT_TIMEOUT_SECONDS,
    WAIT_MAX_MATCH_PATTERN_CHARS, WAIT_MAX_STALE_SECONDS, WAIT_MAX_TIMEOUT_SECONDS,
    WAIT_MIN_STALE_SECONDS, WAIT_MIN_TIMEOUT_SECONDS, WaitCoordinatorLimits, WaitLimitReason,
    WaitLimitSnapshot, WaitMatch, WaitOptions, WaitOutcome, WaitResult, validate_match_pattern,
};
pub use terminal_handoff_service::{
    NativeTerminalHandoffGit, TERMINAL_HANDOFF_HARD_TOKEN_BUDGET, TerminalHandoffDataSource,
    TerminalHandoffError, TerminalHandoffErrorCode, TerminalHandoffExplanation, TerminalHandoffGit,
    TerminalHandoffGitSnapshot, TerminalHandoffLastCommand, TerminalHandoffOptions,
    TerminalHandoffRequest, TerminalHandoffResult, TerminalHandoffService,
    TerminalHandoffSummaryProvider, TerminalHandoffSummaryRequest, TerminalHandoffTranscript,
    TerminalHandoffTranscriptMessage, conservative_token_upper_bound, format_terminal_handoff,
    redact_summary_text,
};
pub use workspace_defaults::{
    DefaultWorkspaceOptions, platform_workspace_fallbacks, resolve_default_workspace_path,
    resolve_default_workspace_path_with,
};
pub use workspace_files::{
    PlatformWorkspaceShell, WorkspaceFiles, WorkspaceShell, assert_safe_entry_name,
};
pub use workspace_operations::{
    ProjectLifecycleHost, WorkspaceError, WorkspaceOperations, WorkspaceResult,
};
pub use worktree_manager::{WorktreeManager, WorktreeTerminalHost};
pub use worktree_resume::WorktreeResumeCommands;
