//! Shared Coterm security boundaries.
//!
//! These modules preserve the Electron main process behavior for redacting
//! output, constructing child environments, containing filesystem access, and
//! invoking git without a shell.

pub mod environment;
pub mod git_helper;
pub mod path_policy;
pub mod process;
pub mod redaction;

pub use environment::sanitized_child_environment;
pub use git_helper::{GitError, GitHelperOptions, GitResult, git};
pub use path_policy::{
    PathPolicyError, PathPolicyOptions, assert_allowed_path, assert_existing_path, canonical_path,
    expand_home_alias,
};
pub use process::NoConsoleWindow;
pub use redaction::{
    redact_egress, redact_egress_value, redact_pii, redact_secrets, redact_url_query,
    safe_error_message,
};
