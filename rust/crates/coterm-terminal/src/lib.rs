//! Portable PTY lifecycle and terminal-state services for Coterm.
//!
//! Windows process/shell behavior stays behind `cfg(windows)` in this crate;
//! Linux uses the login shell selected by `$SHELL`, passwd, then bash.

mod activity;
pub mod activity_monitor;
pub mod agent_detection;
mod command_injection;
pub mod context_meter;
mod dec_modes;
pub mod disk_overview;
pub mod handoff_exporter;
pub mod jev_verifier;
mod keepalive;
pub mod live_session;
mod manager;
mod osc;
mod scrollback;
mod session_files;
mod session_summary;
pub mod shell;
#[cfg(unix)]
mod shell_integration;
#[cfg(any(windows, test))]
mod startup_cursor_query;
mod state;
pub mod transcripts;
pub mod usage_monitor;
mod vt_screen;
pub mod worktree_registry;

use thiserror::Error;

pub use activity::{
    StrippedTerminalOutput, has_visible_activity, is_powershell_prompt,
    match_agent_fallback_attention, strip_terminal_control,
};
pub use agent_detection::*;
pub use dec_modes::{DecModeTracker, extract_tail};
pub use keepalive::*;
pub use manager::{
    PtyEvent, PtyManager, PtyOutputOptions, TerminalCommandResult, sanitize_command,
};
pub use osc::{
    NotificationKind, OscMarker, OscParser, classify_notification_message, decode_escaped_command,
    parse_osc_body, parse_osc_chunk,
};
pub use scrollback::{SCROLLBACK_MAX_CHARS, trim_scrollback_chunks, truncate_scrollback};
pub use session_files::*;
pub use session_summary::*;
pub use shell::{ShellKind, ShellResolution, pwsh_bootstrap_command, resolve_shell, shell_title};
pub use state::{
    LegacyPtyState, can_transition_to, is_agent_working, is_attention_state, is_interruptible,
    pty_state_source_authority, to_legacy_pty_state,
};
pub use transcripts::*;
pub use vt_screen::{VtScreen, VtSnapshot};

#[derive(Debug, Error)]
pub enum PtyError {
    #[error("{0}")]
    ShellUnavailable(String),
    #[error("{0}")]
    SpawnFailed(String),
    #[error("Terminal not found.")]
    TerminalNotFound,
    #[error("Terminal has exited.")]
    TerminalExited,
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    PortablePty(#[from] anyhow::Error),
}
