//! SQLite schema, repository, and event-ledger services for Coterm.

mod agentapi_workflow_read;
mod backup;
pub use agentapi_workflow_read::CreateAgentApiStepInput;
pub use backup::{backup_read_only, reset_imported_agent_token};
mod database;
pub mod housekeeping;
mod ledger;
mod migrations;
mod query;
mod repository;
mod search_index;
mod terminal_handoffs;
mod terminal_workspace;
mod voice_sessions;
mod worktree_checkpoints;

pub use database::{AppDatabase, StorageError};
pub use ledger::{
    AppendTerminalEventInput, CONVERSATION_SUMMARY_EVENT_WINDOW, CONVERSATION_SUMMARY_TEXT_LIMIT,
    ConversationSummaryEvent, ConversationSummaryEvents, PruneOldDataResult, PruneOverflowResult,
    TERMINAL_EVENTS_MAX_PAYLOAD_BYTES, TERMINAL_EVENTS_MAX_ROWS, TerminalEventCaps,
    TerminalEventType, TerminalLedgerEvent,
};
pub use migrations::CURRENT_SCHEMA_VERSION;
pub use query::{SqlParams, SqlRow};
pub use repository::{
    AppendEventInput, ProviderSessionPatch, Repository, TurnCompletionStatus, TurnGroupMemberPatch,
    TurnGroupMemberStatus, TurnGroupStatus,
};
pub use search_index::{MAX_SEARCH_BODY_CHARS, MAX_SEARCH_INDEX_BYTES, SearchIndexStatus};
pub use terminal_handoffs::{
    TerminalHandoffLedgerEntry, TerminalHandoffLedgerInput, TerminalHandoffLedgerProvenance,
    validate_terminal_handoff_packet,
};
pub use terminal_workspace::{
    StoredTerminalWorkspace, TerminalPaneSnapshot, TerminalWorkspaceLayout, TerminalWorkspaceSplit,
};
pub use voice_sessions::{
    AppendVoiceTurnInput, CreateVoiceSessionInput, UpdateVoiceSessionContextInput,
    parse_response_language, parse_stt_mode,
};
pub use worktree_checkpoints::{
    AppendCheckpointRestoreInput, CheckpointFinalizeUpdate, CreateCheckpointRecord,
    CreateWorktreeRecord, TurnCheckpoints,
};

pub type Result<T> = std::result::Result<T, StorageError>;

#[cfg(test)]
mod backup_restore;
#[cfg(test)]
mod database_migrations;
#[cfg(test)]
mod ledger_and_housekeeping;
#[cfg(test)]
mod repository_crud;
#[cfg(test)]
mod search_index_tests;
#[cfg(test)]
mod worktree_checkpoint_crud;
