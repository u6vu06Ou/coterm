//! Provider-owned trusted command construction for worktree session resume.
//!
//! The manager validates the persisted identity and live terminal binding. The
//! provider rebuilds the command from the current active profile table and its
//! generated launchers; persisted resume hints are never treated as shell text.

use serde_json::Value;

/// Keep provider/profile construction out of the core worktree lifecycle while
/// sharing the exact AgentApi active-profile launch builder and shim state.
pub trait WorktreeResumeCommands: Send + Sync {
    fn build_worktree_resume_command(
        &self,
        profile: &str,
        worktree_path: &str,
        session_id: &str,
        settings: &Value,
    ) -> Result<Option<String>, String>;
}
