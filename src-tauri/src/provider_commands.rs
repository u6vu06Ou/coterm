//! Provider detection against the persisted active profile configuration.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use coterm_contracts::ErrorEnvelope;
use coterm_core::{
    DesktopProviderDiagnostics, WorkspaceError, WorkspaceOperations, WorkspaceResult,
    WorktreeResumeCommands,
};
use coterm_providers::{
    agent_launch::{
        LaunchDialect, build_agent_launch_command_for_dialect,
        build_session_resume_command_for_dialect,
    },
    agent_options::derive_agent_options,
    agent_shims::{
        AgentShimPaths, CodexTeamShimOptions, ensure_agent_shims, persist_agent_launcher_dir,
        supported_agent_profiles_for,
    },
    capability_detector::{DetectProvidersInput, ProviderDetector},
    profiles_config::{
        DEFAULT_PROXY_URL, ProfileTable, build_active_profiles, local_route_auth_token,
    },
};
use coterm_web::agent_api::AgentLaunchProvider;
use serde_json::{Value, json};

use crate::CommandRouter;

#[derive(PartialEq)]
struct ShimGeneration {
    profiles: ProfileTable,
    proxy_url: String,
}

#[derive(Default)]
struct LauncherState {
    directory: Option<PathBuf>,
    generation: Option<ShimGeneration>,
}

/// Production AgentApi launch boundary. Settings are the sole profile source;
/// renderer and HTTP inputs never carry a shell command or environment wall.
pub struct NativeAgentLaunchProvider {
    user_data_path: PathBuf,
    codex_team: Option<CodexTeamShimOptions>,
    persistent_user_path: bool,
    state: Arc<Mutex<LauncherState>>,
}

impl NativeAgentLaunchProvider {
    pub fn new(workspace: &WorkspaceOperations) -> Self {
        Self::with_codex_team(workspace, None)
    }

    pub fn with_codex_team(
        workspace: &WorkspaceOperations,
        codex_team: Option<CodexTeamShimOptions>,
    ) -> Self {
        Self::with_codex_team_and_persistent_path(workspace, codex_team, false)
    }

    pub fn with_codex_team_and_persistent_path(
        workspace: &WorkspaceOperations,
        codex_team: Option<CodexTeamShimOptions>,
        persistent_user_path: bool,
    ) -> Self {
        let provider = Self {
            user_data_path: workspace.user_data_path().to_path_buf(),
            codex_team,
            persistent_user_path,
            state: Arc::new(Mutex::new(LauncherState::default())),
        };
        if let Ok(settings) = workspace.get_settings()
            && let Ok((profiles, proxy_url)) = launch_configuration(&settings)
        {
            provider.refresh_shims(&profiles, &proxy_url);
        }
        let state = Arc::clone(&provider.state);
        let user_data_path = provider.user_data_path.clone();
        let codex_team = provider.codex_team.clone();
        let persistent_user_path = provider.persistent_user_path;
        workspace.set_profiles_changed_handler(move |settings| {
            let (profiles, proxy_url) = launch_configuration(settings)
                .map_err(|_| WorkspaceError::InvalidInput("Invalid custom provider profiles."))?;
            refresh_shims(
                &state,
                &user_data_path,
                codex_team.as_ref(),
                &profiles,
                &proxy_url,
                persistent_user_path,
            );
            profile_options_event(settings)
        });
        provider
    }

    pub fn launcher_dir(&self) -> Option<String> {
        self.current_launcher_dir()
            .map(|path| path.to_string_lossy().into_owned())
    }

    fn current_launcher_dir(&self) -> Option<PathBuf> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .directory
            .clone()
    }

    /// Resolve the directory from live settings immediately before a PTY spawn.
    /// This exposes only a trusted host path, never generated command text.
    pub(crate) fn launcher_dir_for_settings(&self, settings: &Value) -> Option<PathBuf> {
        let (profiles, proxy_url) = launch_configuration(settings).ok()?;
        self.refresh_shims(&profiles, &proxy_url);
        self.current_launcher_dir()
    }

    /// Cold restore covers user-launched paid/official profiles as well as the
    /// narrower AgentApi allowlist. The caller chooses the persisted pane's
    /// actual shell dialect; settings remain the only profile/credential source.
    pub fn resume_command(
        &self,
        profile: &str,
        cwd: &str,
        session_id: Option<&str>,
        settings: &Value,
        dialect: LaunchDialect,
    ) -> Result<Option<String>, String> {
        let (profiles, proxy_url) = launch_configuration(settings)?;
        self.refresh_shims(&profiles, &proxy_url);
        let directory = self.current_launcher_dir();
        build_session_resume_command_for_dialect(
            profile,
            cwd,
            session_id,
            &profiles,
            &proxy_url,
            directory.as_deref(),
            &AgentShimPaths::from_process(),
            dialect,
        )
    }

    fn refresh_shims(&self, profiles: &ProfileTable, proxy_url: &str) {
        refresh_shims(
            &self.state,
            &self.user_data_path,
            self.codex_team.as_ref(),
            profiles,
            proxy_url,
            self.persistent_user_path,
        );
    }
}

fn refresh_shims(
    state: &Mutex<LauncherState>,
    user_data_path: &Path,
    codex_team: Option<&CodexTeamShimOptions>,
    profiles: &ProfileTable,
    proxy_url: &str,
    persistent_user_path: bool,
) {
    let mut state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.generation.as_ref().is_some_and(|generation| {
        generation.profiles == *profiles && generation.proxy_url == proxy_url
    }) {
        return;
    }
    let paths = AgentShimPaths {
        codex_team: codex_team.cloned(),
        ..AgentShimPaths::from_process()
    };
    match ensure_agent_shims(user_data_path, proxy_url, profiles, &paths) {
        Ok(directory) => {
            if let Err(error) = persist_agent_launcher_dir(&directory, persistent_user_path) {
                // External-shell PATH registration is best-effort; generated
                // launchers and per-PTY PATH injection remain available.
                tracing::warn!(
                    target = "coterm::providers",
                    code = "agent.shims.path_failed",
                    %error,
                    "Could not add launcher dir to the Windows user PATH"
                );
            }
            state.directory = Some(directory);
            state.generation = Some(ShimGeneration {
                profiles: profiles.clone(),
                proxy_url: proxy_url.to_owned(),
            });
        }
        Err(error) => {
            // Inline launch fallback stays available on read-only/full media.
            state.directory = None;
            state.generation = None;
            tracing::warn!(
                target = "coterm::providers",
                code = "agent.shims.failed",
                %error,
                "Agent launcher shims could not be refreshed"
            );
        }
    }
}

impl AgentLaunchProvider for NativeAgentLaunchProvider {
    fn supported_profiles(&self, settings: &Value) -> Vec<String> {
        launch_configuration(settings)
            .map(|(profiles, _)| supported_agent_profiles_for(&profiles))
            .unwrap_or_default()
    }

    fn build_command(
        &self,
        profile: &str,
        cwd: &str,
        task: Option<&str>,
        resume_session_id: Option<&str>,
        settings: &Value,
    ) -> Result<Option<String>, String> {
        let (profiles, proxy_url) = launch_configuration(settings)?;
        self.refresh_shims(&profiles, &proxy_url);
        let directory = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .directory
            .clone();
        let dialect = match settings.get("defaultShell").and_then(Value::as_str) {
            Some("pwsh" | "powershell") => LaunchDialect::PowerShell,
            Some("bash" | "zsh" | "fish" | "wsl") => LaunchDialect::Posix,
            _ => LaunchDialect::platform(),
        };
        let paths = AgentShimPaths::from_process();
        build_agent_launch_command_for_dialect(
            profile,
            cwd,
            task,
            resume_session_id,
            &profiles,
            &proxy_url,
            directory.as_deref(),
            &paths,
            dialect,
        )
    }
}

impl WorktreeResumeCommands for NativeAgentLaunchProvider {
    fn build_worktree_resume_command(
        &self,
        profile: &str,
        worktree_path: &str,
        session_id: &str,
        settings: &Value,
    ) -> Result<Option<String>, String> {
        <Self as AgentLaunchProvider>::build_command(
            self,
            profile,
            worktree_path,
            None,
            Some(session_id),
            settings,
        )
    }
}

fn profile_options_event(settings: &Value) -> WorkspaceResult<Value> {
    let invalid = || WorkspaceError::InvalidInput("Invalid custom provider profiles.");
    let custom_profiles =
        parse_custom_profiles(settings.get("customProfiles")).map_err(|_| invalid())?;
    let options = derive_agent_options(custom_profiles.as_ref()).map_err(|_| invalid())?;
    serde_json::to_value(options).map_err(|_| {
        WorkspaceError::FileOperation("Agent profile options could not be encoded.".to_owned())
    })
}

pub(crate) fn launch_configuration(settings: &Value) -> Result<(ProfileTable, String), String> {
    let custom_profiles = parse_custom_profiles(settings.get("customProfiles"))?;
    let profiles = build_active_profiles(custom_profiles.as_ref());
    let proxy_url = settings
        .get("proxyUrl")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PROXY_URL)
        .to_owned();
    Ok((profiles, proxy_url))
}

pub fn register_launcher_dir_command(
    router: &CommandRouter,
    provider: &Arc<NativeAgentLaunchProvider>,
) -> Result<(), ErrorEnvelope> {
    let provider = Arc::clone(provider);
    router.register("agent:launcher-dir", move |_| {
        let directory = provider.launcher_dir();
        async move { Ok(json!(directory)) }
    })
}

pub fn register_provider_commands(
    router: &CommandRouter,
    workspace: &WorkspaceOperations,
    detector: Arc<ProviderDetector>,
) -> Result<(), ErrorEnvelope> {
    let refresh_workspace = workspace.clone();
    router.register("providers:refresh", move |input| {
        let detector = Arc::clone(&detector);
        let settings = refresh_workspace.get_settings();
        async move {
            let refresh = parse_refresh(input)?;
            let settings = settings.map_err(ErrorEnvelope::from)?;
            let statuses = detect_from_settings(&detector, &settings, refresh.force, refresh.focus)
                .await
                .map_err(|_| {
                    ErrorEnvelope::new("PROVIDER_PROFILE_INVALID", "Provider profiles are invalid.")
                })?;
            serde_json::to_value(statuses).map_err(|_| {
                ErrorEnvelope::new(
                    "PROVIDER_SERIALIZE_FAILED",
                    "Provider status could not be encoded.",
                )
            })
        }
    })
}

#[derive(Default)]
struct ProviderRefresh {
    force: bool,
    focus: Option<Vec<String>>,
}

fn parse_refresh(input: Value) -> Result<ProviderRefresh, ErrorEnvelope> {
    if input.is_null() {
        return Ok(ProviderRefresh::default());
    }
    let invalid = || {
        ErrorEnvelope::from(WorkspaceError::InvalidInput(
            "Provider refresh input is invalid.",
        ))
    };
    let Value::Object(input) = input else {
        return Err(invalid());
    };
    match input.get("force") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(_)) => {}
        Some(_) => return Err(invalid()),
    }
    let force = input.get("force").and_then(Value::as_bool).unwrap_or(false);
    let focus = match input.get("focus") {
        None | Some(Value::Null) => None,
        Some(Value::Array(focus)) if focus.len() <= 24 => Some(
            focus
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|id| valid_profile_id(id))
                        .map(str::to_owned)
                        .ok_or_else(invalid)
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err(invalid()),
    };
    Ok(ProviderRefresh { force, focus })
}

fn valid_profile_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    (2..=41).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
}

pub(crate) async fn detect_from_settings(
    detector: &ProviderDetector,
    settings: &Value,
    force: bool,
    focus: Option<Vec<String>>,
) -> Result<Vec<coterm_providers::capability_detector::ProviderStatus>, String> {
    let custom_profiles = parse_custom_profiles(settings.get("customProfiles"))?;
    let active_profiles = build_active_profiles(custom_profiles.as_ref());
    let options = derive_agent_options(custom_profiles.as_ref())?;
    let proxy_url = settings
        .get("proxyUrl")
        .and_then(Value::as_str)
        .unwrap_or(coterm_providers::profiles_config::DEFAULT_PROXY_URL);
    let auth_token = local_route_auth_token(Some(&active_profiles));
    detector
        .detect_providers(DetectProvidersInput {
            proxy_url: proxy_url.to_owned(),
            auth_token,
            profiles: Some(active_profiles),
            custom_profiles,
            options: Some(options),
            force,
            focus,
            now_ms: None,
            cli_cooldown_ms: None,
        })
        .await
}

pub struct NativeProviderDiagnostics {
    workspace: WorkspaceOperations,
    detector: Arc<ProviderDetector>,
}

impl NativeProviderDiagnostics {
    pub fn new(workspace: WorkspaceOperations, detector: Arc<ProviderDetector>) -> Self {
        Self {
            workspace,
            detector,
        }
    }
}

#[async_trait::async_trait]
impl DesktopProviderDiagnostics for NativeProviderDiagnostics {
    async fn detect_providers(&self) -> WorkspaceResult<Value> {
        let settings = self.workspace.get_settings()?;
        let statuses = detect_from_settings(&self.detector, &settings, false, None)
            .await
            .map_err(|_| WorkspaceError::InvalidInput("Provider profiles are invalid."))?;
        serde_json::to_value(statuses).map_err(|_| {
            WorkspaceError::FileOperation("Provider status could not be encoded.".to_owned())
        })
    }
}

fn parse_custom_profiles(value: Option<&Value>) -> Result<Option<ProfileTable>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(profiles)) if profiles.is_empty() => Ok(None),
        Some(Value::Object(_)) => serde_json::from_value(value.cloned().unwrap())
            .map(Some)
            .map_err(|_| "Invalid custom provider profiles".to_owned()),
        Some(_) => Err("Invalid custom provider profiles".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc};

    use axum::{Json, Router, routing::get};
    use coterm_core::{AppEventBus, EventChannel, WorkspaceOperations, WorktreeResumeCommands};
    use coterm_providers::capability_detector::ProviderDetector;
    use coterm_storage::Repository;
    use coterm_web::agent_api::AgentLaunchProvider;
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    use super::{
        NativeAgentLaunchProvider, parse_refresh, register_launcher_dir_command,
        register_provider_commands,
    };
    use crate::CommandRouter;

    async fn catalog() -> Json<Value> {
        Json(json!({"data": [{"id": "hot-model"}]}))
    }

    #[tokio::test]
    async fn provider_commands_refresh_uses_persisted_active_profiles_and_loopback_probe() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/v1/models", get(catalog)))
                .await
                .unwrap();
        });
        let temp = TempDir::new().unwrap();
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "test",
            temp.path(),
            AppEventBus::default(),
        );
        workspace
            .set_settings(json!({
                "proxyUrl": format!("http://{address}"),
                "customProfiles": {
                    "claude-hot.model": {"local": true, "model": "hot-model", "env": {}},
                    "claude-official.model": {"local": true, "model": "other-model", "env": {}}
                }
            }))
            .unwrap();
        let router = CommandRouter::default();
        register_provider_commands(&router, &workspace, Arc::new(ProviderDetector::new())).unwrap();
        let result = router
            .invoke(
                "providers:refresh",
                json!({"input": {"focus": ["claude-hot.model"]}}),
            )
            .await
            .unwrap();
        let rows = result.as_array().unwrap();
        let hot = rows
            .iter()
            .find(|row| row["id"] == "claude-hot.model")
            .unwrap();
        assert_eq!(hot["state"], "online");
        assert_eq!(hot["source"], "proxy");
        assert_eq!(hot["backend"], "hot-model");
        assert!(!hot.to_string().contains("test-token"));
        server.abort();
    }

    #[test]
    fn provider_commands_refresh_input_is_bounded_and_typed() {
        assert!(!parse_refresh(json!({})).unwrap().force);
        assert!(parse_refresh(json!({"force": true})).unwrap().force);
        assert_eq!(
            parse_refresh(json!({"focus": ["claude-local-main"]}))
                .unwrap()
                .focus
                .unwrap()
                .len(),
            1
        );
        for invalid in [
            json!([]),
            json!({"force": 1}),
            json!({"focus": [1]}),
            json!({"focus": ["BAD"]}),
        ] {
            assert!(parse_refresh(invalid).is_err());
        }
        assert!(parse_refresh(json!({"focus": vec!["claude-valid"; 25]})).is_err());
    }

    #[tokio::test]
    async fn provider_commands_native_launch_tracks_active_profiles_and_fails_closed() {
        let temp = TempDir::new().unwrap();
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "test",
            temp.path(),
            AppEventBus::default(),
        );
        let custom = |model: &str| {
            json!({
                "claude-hot": {"local": true, "model": model, "env": {"ANTHROPIC_MODEL": model}},
                "claude-paid": {"local": false, "model": "paid-model", "env": {}}
            })
        };
        let settings = workspace
            .set_settings(json!({
                "proxyUrl": "http://127.0.0.1:18099",
                "customProfiles": custom("hot-model")
            }))
            .unwrap();
        let provider = Arc::new(NativeAgentLaunchProvider::new(&workspace));
        let supported = provider.supported_profiles(&settings);
        assert!(supported.iter().any(|profile| profile == "claude-hot"));
        assert!(!supported.iter().any(|profile| profile == "claude-paid"));
        let directory = std::path::PathBuf::from(provider.launcher_dir().unwrap());
        let launcher = directory.join(if cfg!(windows) {
            "claude-hot.ps1"
        } else {
            "claude-hot"
        });
        let command = provider
            .build_command(
                "claude-hot",
                temp.path().to_str().unwrap(),
                Some("quoted 'task'"),
                Some("stable-session"),
                &settings,
            )
            .unwrap()
            .unwrap();
        assert!(command.contains(launcher.to_str().unwrap()));
        assert!(command.contains("quoted"));
        assert!(!command.contains("ANTHROPIC_AUTH_TOKEN"));
        let shared_resume = provider
            .build_command(
                "claude-hot",
                temp.path().to_str().unwrap(),
                None,
                Some("stable-session"),
                &settings,
            )
            .unwrap()
            .unwrap();
        let worktree_resume = provider
            .build_worktree_resume_command(
                "claude-hot",
                temp.path().to_str().unwrap(),
                "stable-session",
                &settings,
            )
            .unwrap()
            .unwrap();
        assert_eq!(shared_resume, worktree_resume);
        let contents = std::fs::read_to_string(&launcher).unwrap();
        assert!(contents.contains("hot-model"));
        assert!(contents.contains("http://127.0.0.1:18099"));
        assert!(
            provider
                .build_command(
                    "claude-paid",
                    temp.path().to_str().unwrap(),
                    None,
                    None,
                    &settings
                )
                .unwrap()
                .is_none()
        );

        let changed = workspace
            .set_settings(json!({"customProfiles": custom("hot-model-v2")}))
            .unwrap();
        let _ = provider
            .build_command(
                "claude-hot",
                temp.path().to_str().unwrap(),
                None,
                None,
                &changed,
            )
            .unwrap();
        let contents = std::fs::read_to_string(&launcher).unwrap();
        assert!(contents.contains("hot-model-v2"));
        assert!(!contents.contains("'hot-model'"));
        let mut pwsh_settings = changed.clone();
        pwsh_settings["defaultShell"] = json!("pwsh");
        let pwsh_command = provider
            .build_command(
                "claude-hot",
                temp.path().to_str().unwrap(),
                None,
                None,
                &pwsh_settings,
            )
            .unwrap()
            .unwrap();
        assert!(pwsh_command.contains("claude-hot.ps1"));
        let invalid = json!({"customProfiles": []});
        assert!(provider.supported_profiles(&invalid).is_empty());
        assert!(
            provider
                .build_command("claude-hot", "", None, None, &invalid)
                .is_err()
        );

        let router = CommandRouter::default();
        register_launcher_dir_command(&router, &provider).unwrap();
        let value = router
            .invoke("agent:launcher-dir", json!({}))
            .await
            .unwrap();
        assert_eq!(value, json!(directory.to_string_lossy()));
    }

    #[test]
    fn provider_commands_settings_publish_hot_profile_options_to_every_window() {
        let temp = TempDir::new().unwrap();
        let events = AppEventBus::default();
        let mut changes = events.subscribe();
        let mut other_window = events.subscribe();
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "test",
            temp.path(),
            events,
        );
        let provider = NativeAgentLaunchProvider::new(&workspace);
        let patch = json!({"customProfiles": {
            "claude-hot": {
                "local": true,
                "label": "Hot Claude",
                "model": "my-qwen-flash",
                "env": {"ANTHROPIC_AUTH_TOKEN": "must-not-enter-events"}
            }
        }});

        workspace.set_settings(patch.clone()).unwrap();

        let event = changes.try_recv().unwrap();
        assert_eq!(other_window.try_recv().unwrap(), event);
        assert_eq!(event.channel, EventChannel::ProfilesChanged);
        let options = event.payload.as_array().unwrap();
        assert_eq!(options.len(), 21);
        let hot = options
            .iter()
            .find(|option| option["id"] == "claude-hot")
            .unwrap();
        assert_eq!(hot["label"], "Hot Claude");
        assert_eq!(hot["title"], "Hot Claude");
        assert_eq!(hot["model"], "my-qwen-flash");
        assert_ne!(hot["hidden"], true);
        assert!(
            options
                .iter()
                .any(|option| { option["id"] == "agy" && option["model"].is_null() })
        );
        assert!(
            options
                .iter()
                .any(|option| option["id"] == "agy-claude-opus")
        );
        assert!(!options.iter().any(|option| option["id"] == "gemini"));
        assert!(!event.payload.to_string().contains("must-not-enter-events"));
        assert!(changes.try_recv().is_err());
        assert!(other_window.try_recv().is_err());

        let launcher_dir = PathBuf::from(provider.launcher_dir().unwrap());
        let launcher = launcher_dir.join(if cfg!(windows) {
            "claude-hot.ps1"
        } else {
            "claude-hot"
        });
        let shim = std::fs::read_to_string(launcher).unwrap();
        assert!(shim.contains("my-qwen-flash"));
        assert!(shim.contains("must-not-enter-events"));

        workspace.set_settings(patch).unwrap();
        workspace.set_settings(json!({"locale": "en-US"})).unwrap();
        assert!(changes.try_recv().is_err());
        assert!(other_window.try_recv().is_err());

        workspace
            .set_settings(json!({"customProfiles": {}}))
            .unwrap();
        let removal = changes.try_recv().unwrap();
        assert_eq!(other_window.try_recv().unwrap(), removal);
        assert!(
            !removal
                .payload
                .as_array()
                .unwrap()
                .iter()
                .any(|option| option["id"] == "claude-hot")
        );
        assert!(
            !removal
                .payload
                .to_string()
                .contains("must-not-enter-events")
        );
    }
}
