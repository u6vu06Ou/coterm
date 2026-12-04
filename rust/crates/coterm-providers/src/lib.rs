//! Coding-agent provider subprocess adapters for Coterm.

pub mod agent_launch;
pub mod agent_options;
pub mod agent_shims;
pub mod capability_detector;
pub mod claude_adapter;
pub mod codex_app_server;
pub mod codex_profiles;
pub mod codex_review;
pub mod codex_team_setup;
pub mod cot_shims;
pub mod coterm_at_setup;
pub mod council_scheduler;
pub mod executables;
pub mod model_families;
pub mod profiles_config;
mod provider_terminal_handoff;

pub use agent_launch::{
    ClaudeAgentApiImplementerCommands, build_agent_api_implementer_command,
    build_agent_launch_command, codex_local_config_args, codex_local_env, custom_profile_env_lines,
};
pub use claude_adapter::ClaudeAdapter;
pub use codex_app_server::CodexAppServer;
pub use codex_review::CodexAgentApiReviewer;
pub use codex_team_setup::{
    CodexTeamSetupOptions, CodexTeamSetupStatus, ensure_codex_team_config,
    resolve_codex_team_template_dir,
};
pub use coterm_at_setup::{
    CotermAtBlockStatus, CotermAtSetupStatuses, CotermAtSkillStatus, ensure_coterm_at_setup,
    resolve_coterm_at_template_dir,
};
pub use council_scheduler::CouncilScheduler;
