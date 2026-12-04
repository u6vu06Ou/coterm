//! Claude profile configuration and child-process environment selection.
//!
//! This is the native counterpart of `src/main/providers/profiles-config.ts`.
//! Credentials stay in the returned per-child environment map and are never
//! included in validation or I/O log messages.

use std::{collections::BTreeMap, fs, path::Path};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use url::Url;

pub const DEFAULT_PROXY_URL: &str = "http://127.0.0.1:8787";
pub const DEFAULT_AUTH_TOKEN: &str = "coterm-local-dev";
pub const PROFILES_FILE: &str = "profiles.json";

pub const MYGLM_MODEL: &str = "my-glm-flash";
pub const MYGLM_CLAUDE_CONTEXT_WINDOW: u64 = 200_000;
pub const MYGLM_CLAUDE_AUTO_COMPACT_WINDOW: u64 = 200_000;
pub const MYGLM_CLAUDE_AUTO_COMPACT_PERCENT: u64 = 85;
pub const MYQWEN_MODEL: &str = "my-qwen";
pub const MYQWEN_CLAUDE_CONTEXT_WINDOW: u64 = 255_000;
pub const MYQWEN_CLAUDE_AUTO_COMPACT_WINDOW: u64 = 255_000;
pub const MYQWEN_CLAUDE_AUTO_COMPACT_PERCENT: u64 = 85;

pub type ProfileTable = BTreeMap<String, ClaudeProfile>;
type OptionalEnvironment = BTreeMap<String, Option<String>>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    High,
    Max,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub local: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_token_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    #[serde(
        deserialize_with = "deserialize_environment",
        serialize_with = "serialize_environment"
    )]
    pub env: OptionalEnvironment,
}

impl ClaudeProfile {
    pub fn new(local: bool) -> Self {
        Self {
            config_profile: None,
            label: None,
            model: None,
            local,
            context_window: None,
            max_output_tokens: None,
            auto_compact_token_limit: None,
            auto_compact_scope: None,
            reasoning_effort: None,
            base_url: None,
            auth_token: None,
            env: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilesConfig {
    #[serde(default = "default_proxy_url")]
    pub proxy_url: String,
    #[serde(default = "default_auth_token")]
    pub auth_token: String,
    #[serde(default = "default_profiles")]
    pub profiles: ProfileTable,
}

fn default_proxy_url() -> String {
    DEFAULT_PROXY_URL.to_owned()
}

fn default_auth_token() -> String {
    DEFAULT_AUTH_TOKEN.to_owned()
}

/// Return a fresh table so callers cannot mutate the process-wide defaults.
pub fn default_profiles() -> ProfileTable {
    let mut profiles = ProfileTable::new();

    let mut official = ClaudeProfile::new(false);
    for key in [
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_MODEL",
        "ANTHROPIC_SMALL_FAST_MODEL",
    ] {
        official.env.insert(key.to_owned(), None);
    }
    profiles.insert("claude-official".to_owned(), official);

    profiles.insert(
        "claude-local-long".to_owned(),
        local_claude_profile("claude-3-5-sonnet-latest", None),
    );
    profiles.insert(
        "claude-local-freeform".to_owned(),
        local_claude_profile("my-qwen-freeform", None),
    );
    profiles.insert(
        "claude-local-main".to_owned(),
        local_claude_profile(
            MYGLM_MODEL,
            Some((
                MYGLM_CLAUDE_CONTEXT_WINDOW,
                MYGLM_CLAUDE_AUTO_COMPACT_WINDOW,
                MYGLM_CLAUDE_AUTO_COMPACT_PERCENT,
            )),
        ),
    );
    profiles.insert(
        "claude-local-long2".to_owned(),
        local_claude_profile(
            MYQWEN_MODEL,
            Some((
                MYQWEN_CLAUDE_CONTEXT_WINDOW,
                MYQWEN_CLAUDE_AUTO_COMPACT_WINDOW,
                MYQWEN_CLAUDE_AUTO_COMPACT_PERCENT,
            )),
        ),
    );

    profiles.insert(
        "claude-local-kimi".to_owned(),
        local_claude_profile("my-kimi", None),
    );
    profiles.insert(
        "claude-local-deepseek".to_owned(),
        local_claude_profile("my-ds", None),
    );

    let mut team = ClaudeProfile::new(false);
    team.label = Some("Codex Team".to_owned());
    team.model = Some("gpt-6.1-sol".to_owned());
    team.config_profile = Some("codex-team".to_owned());
    profiles.insert("codex-team".to_owned(), team);

    profiles
}

fn local_claude_profile(model: &str, context: Option<(u64, u64, u64)>) -> ClaudeProfile {
    let mut profile = ClaudeProfile::new(true);
    profile.model = Some(model.to_owned());
    for (key, value) in [
        (
            "ANTHROPIC_SMALL_FAST_MODEL",
            "claude-3-5-haiku-latest".to_owned(),
        ),
        ("DISABLE_TELEMETRY", "1".to_owned()),
        ("DISABLE_COST_WARNINGS", "1".to_owned()),
        ("CLAUDE_CODE_ATTRIBUTION_HEADER", "0".to_owned()),
        ("CLAUDE_CODE_WORKFLOWS", "1".to_owned()),
        ("DISABLE_GROWTHBOOK", "1".to_owned()),
        ("ANTHROPIC_MODEL", model.to_owned()),
    ] {
        profile.env.insert(key.to_owned(), Some(value));
    }
    if let Some((context_window, compact_window, compact_percent)) = context {
        profile.context_window = Some(context_window);
        profile.reasoning_effort = Some(ReasoningEffort::High);
        for (key, value) in [
            ("CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP", "1".to_owned()),
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", context_window.to_string()),
            (
                "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
                compact_window.to_string(),
            ),
            (
                "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE",
                compact_percent.to_string(),
            ),
        ] {
            profile.env.insert(key.to_owned(), Some(value));
        }
    }
    profile
}

pub fn default_config() -> ProfilesConfig {
    ProfilesConfig {
        proxy_url: default_proxy_url(),
        auth_token: default_auth_token(),
        profiles: default_profiles(),
    }
}

/// Read `profiles.json`, creating a best-effort default only when absent.
/// Invalid JSON, schema violations, and I/O errors fall back without throwing.
pub fn load_profiles_config(user_data_path: &Path) -> ProfilesConfig {
    let file_path = user_data_path.join(PROFILES_FILE);
    let raw = match fs::read_to_string(&file_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let fresh = default_config();
            let serialized = serde_json::to_string_pretty(&fresh)
                .expect("the built-in profile configuration must serialize");
            if let Err(error) = fs::write(&file_path, serialized) {
                tracing::warn!(
                    target: "provider",
                    event = "profiles.config.write_failed",
                    %error,
                    "Failed to write default profiles.json"
                );
            }
            return fresh;
        }
        Err(error) => {
            warn_invalid(&error.to_string());
            return default_config();
        }
    };

    match serde_json::from_str::<ProfilesConfig>(&raw) {
        Ok(parsed) => match validate_config(&parsed) {
            Ok(()) => ProfilesConfig {
                proxy_url: parsed.proxy_url,
                auth_token: parsed.auth_token,
                profiles: build_active_profiles(Some(&parsed.profiles)),
            },
            Err(error) => {
                warn_invalid(&error);
                default_config()
            }
        },
        Err(error) => {
            warn_invalid(&error.to_string());
            default_config()
        }
    }
}

fn warn_invalid(error: &str) {
    tracing::warn!(
        target: "provider",
        event = "profiles.config.invalid",
        error,
        "profiles.json failed validation; falling back to built-in defaults"
    );
}

fn validate_config(config: &ProfilesConfig) -> Result<(), String> {
    for profile in config.profiles.values() {
        if let Some(config_profile) = &profile.config_profile {
            let bytes = config_profile.as_bytes();
            let valid = (1..=64).contains(&bytes.len())
                && bytes[0].is_ascii_lowercase()
                && bytes[1..].iter().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'_' | b'-')
                });
            if !valid {
                return Err("configProfile must match ^[a-z][a-z0-9_-]{0,63}$".to_owned());
            }
        }
        if profile.context_window == Some(0) {
            return Err("contextWindow must be positive".to_owned());
        }
        if profile.max_output_tokens == Some(0) {
            return Err("maxOutputTokens must be positive".to_owned());
        }
        if profile.auto_compact_token_limit == Some(0) {
            return Err("autoCompactTokenLimit must be positive".to_owned());
        }
        if let Some(base_url) = &profile.base_url {
            Url::parse(base_url).map_err(|error| format!("invalid baseUrl: {error}"))?;
        }
    }
    Ok(())
}

/// Overlay custom entries by ID without changing the built-in table.
pub fn build_active_profiles(custom_profiles: Option<&ProfileTable>) -> ProfileTable {
    let mut active = default_profiles();
    if let Some(custom_profiles) = custom_profiles {
        active.extend(custom_profiles.clone());
    }
    active
}

/// Build only the environment required by this profile. Explicit `None`
/// entries strip credentials and prevent field/global fallback resurrection.
pub fn build_profile_env(
    profile_id: &str,
    proxy_url: &str,
    profile_table: Option<&ProfileTable>,
    auth_token: Option<&str>,
) -> BTreeMap<String, String> {
    let owned_defaults;
    let profiles = match profile_table {
        Some(profiles) => profiles,
        None => {
            owned_defaults = default_profiles();
            &owned_defaults
        }
    };
    let Some(profile) = profiles.get(profile_id) else {
        return BTreeMap::new();
    };

    let mut env = BTreeMap::new();
    for (key, value) in &profile.env {
        if let Some(value) = value {
            env.insert(key.clone(), value.clone());
        }
    }
    if profile.local {
        if !profile.env.contains_key("ANTHROPIC_BASE_URL") {
            env.insert(
                "ANTHROPIC_BASE_URL".to_owned(),
                profile
                    .base_url
                    .clone()
                    .unwrap_or_else(|| proxy_url.to_owned()),
            );
        }
        if !profile.env.contains_key("ANTHROPIC_AUTH_TOKEN") {
            env.insert(
                "ANTHROPIC_AUTH_TOKEN".to_owned(),
                profile
                    .auth_token
                    .clone()
                    .unwrap_or_else(|| auth_token.unwrap_or(DEFAULT_AUTH_TOKEN).to_owned()),
            );
        }
    }
    env
}

pub fn local_route_auth_token(profile_table: Option<&ProfileTable>) -> String {
    let owned_defaults;
    let profiles = match profile_table {
        Some(profiles) => profiles,
        None => {
            owned_defaults = default_profiles();
            &owned_defaults
        }
    };
    profiles
        .get("claude-local-main")
        .and_then(|profile| profile.auth_token.clone())
        .unwrap_or_else(default_auth_token)
}

fn serialize_environment<S>(
    environment: &OptionalEnvironment,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    use serde::ser::SerializeMap;
    let mut map = serializer.serialize_map(Some(
        environment.values().filter(|value| value.is_some()).count(),
    ))?;
    for (key, value) in environment {
        if let Some(value) = value {
            map.serialize_entry(key, value)?;
        }
    }
    map.end()
}

fn deserialize_environment<'de, D>(deserializer: D) -> Result<OptionalEnvironment, D::Error>
where
    D: Deserializer<'de>,
{
    let input = BTreeMap::<String, serde_json::Value>::deserialize(deserializer)?;
    input
        .into_iter()
        .map(|(key, value)| match value {
            serde_json::Value::String(value) => Ok((key, Some(value))),
            _ => Err(de::Error::custom("profile env values must be strings")),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::{
        ClaudeProfile, DEFAULT_AUTH_TOKEN, DEFAULT_PROXY_URL, MYGLM_MODEL, MYQWEN_MODEL,
        PROFILES_FILE, ProfileTable, ReasoningEffort, build_active_profiles, build_profile_env,
        default_config, default_profiles, load_profiles_config, local_route_auth_token,
    };

    #[test]
    fn profiles_and_detection_absent_file_writes_exact_builtin_defaults() {
        let dir = TempDir::new().unwrap();
        let loaded = load_profiles_config(dir.path());
        assert_eq!(loaded, default_config());

        let raw = fs::read_to_string(dir.path().join(PROFILES_FILE)).unwrap();
        let written: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(written["proxyUrl"], DEFAULT_PROXY_URL);
        assert_eq!(written["authToken"], DEFAULT_AUTH_TOKEN);
        assert_eq!(
            written["profiles"],
            serde_json::to_value(default_profiles()).unwrap()
        );
        assert_eq!(
            written["profiles"]["claude-official"]["env"],
            serde_json::json!({})
        );
        assert_eq!(
            written["profiles"]["claude-local-main"]["model"],
            MYGLM_MODEL
        );
        assert_eq!(
            written["profiles"]["claude-local-main"]["contextWindow"],
            200_000
        );
        assert_eq!(
            written["profiles"]["claude-local-main"]["reasoningEffort"],
            "high"
        );
        assert!(!raw.ends_with('\n'));
    }

    #[test]
    fn profiles_and_detection_valid_file_overlays_custom_values_on_defaults() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join(PROFILES_FILE),
            serde_json::json!({
                "proxyUrl": "http://my-proxy:8080",
                "authToken": "custom-token-xyz",
                "profiles": {
                    "claude-local-main": {
                        "model": "claude-sonnet-4-6",
                        "local": true,
                        "env": {
                            "ANTHROPIC_MODEL": "claude-sonnet-4-6",
                            "ANTHROPIC_AUTH_TOKEN": "custom-token-xyz"
                        },
                        "unknownField": "ignored like zod object"
                    }
                },
                "unknownTopLevel": true
            })
            .to_string(),
        )
        .unwrap();

        let loaded = load_profiles_config(dir.path());
        assert_eq!(loaded.proxy_url, "http://my-proxy:8080");
        assert_eq!(loaded.auth_token, "custom-token-xyz");
        let main = &loaded.profiles["claude-local-main"];
        assert_eq!(main.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(
            main.env["ANTHROPIC_AUTH_TOKEN"].as_deref(),
            Some("custom-token-xyz")
        );
        assert!(loaded.profiles.contains_key("claude-local-long2"));
        assert_eq!(loaded.profiles.len(), default_profiles().len());
    }

    #[test]
    fn profiles_and_detection_invalid_configs_fail_without_overwriting_file() {
        let invalid = [
            "{".to_owned(),
            serde_json::json!({"profiles": "not-an-object"}).to_string(),
            serde_json::json!({"profiles": {"x": {"env": {}}}}).to_string(),
            serde_json::json!({"profiles": {"x": {"local": true, "configProfile": "Bad!", "env": {}}}}).to_string(),
            serde_json::json!({"profiles": {"x": {"local": true, "baseUrl": "not a url", "env": {}}}}).to_string(),
            serde_json::json!({"profiles": {"x": {"local": true, "contextWindow": 0, "env": {}}}}).to_string(),
            serde_json::json!({"profiles": {"x": {"local": true, "env": {"TOKEN": null}}}}).to_string(),
        ];
        for raw in invalid {
            let dir = TempDir::new().unwrap();
            fs::write(dir.path().join(PROFILES_FILE), &raw).unwrap();
            assert_eq!(
                load_profiles_config(dir.path()),
                default_config(),
                "input: {raw}"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join(PROFILES_FILE)).unwrap(),
                raw
            );
        }
    }

    #[test]
    fn profiles_and_detection_active_profiles_overlay_without_mutating_defaults() {
        let mut custom = ClaudeProfile::new(true);
        custom.model = Some("test-model-x".to_owned());
        custom.env.insert(
            "ANTHROPIC_MODEL".to_owned(),
            Some("test-model-x".to_owned()),
        );
        let table = ProfileTable::from([("claude-testx".to_owned(), custom.clone())]);
        let mut active = build_active_profiles(Some(&table));
        assert_eq!(active["claude-testx"], custom);
        assert_eq!(
            active["claude-local-main"],
            default_profiles()["claude-local-main"]
        );
        active.remove("claude-local-main");
        assert!(!build_active_profiles(None).contains_key("claude-testx"));
        assert!(default_profiles().contains_key("claude-local-main"));
    }

    #[test]
    fn profiles_and_detection_profile_env_preserves_credential_precedence() {
        let mut custom = ClaudeProfile::new(true);
        custom.model = Some("routed-model".to_owned());
        custom.base_url = Some("https://field.example".to_owned());
        custom.auth_token = Some("field-token-AAAA".to_owned());
        custom.env.insert(
            "ANTHROPIC_BASE_URL".to_owned(),
            Some("https://explicit-env.example".to_owned()),
        );
        custom.env.insert(
            "ANTHROPIC_AUTH_TOKEN".to_owned(),
            Some("explicit-env-token-BBBB".to_owned()),
        );
        let table = ProfileTable::from([("claude-routed".to_owned(), custom.clone())]);
        let env = build_profile_env(
            "claude-routed",
            "http://127.0.0.1:8787",
            Some(&table),
            Some("global-token"),
        );
        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://explicit-env.example");
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], "explicit-env-token-BBBB");

        custom.env.insert("ANTHROPIC_BASE_URL".to_owned(), None);
        custom.env.insert("ANTHROPIC_AUTH_TOKEN".to_owned(), None);
        let table = ProfileTable::from([("claude-routed".to_owned(), custom)]);
        let env = build_profile_env("claude-routed", "http://proxy", Some(&table), None);
        assert!(!env.contains_key("ANTHROPIC_BASE_URL"));
        assert!(!env.contains_key("ANTHROPIC_AUTH_TOKEN"));
        assert!(build_profile_env("missing", "http://proxy", Some(&table), None).is_empty());
    }

    #[test]
    fn profiles_and_detection_local_env_uses_fields_then_global_fallback() {
        let mut routed = ClaudeProfile::new(true);
        routed.base_url = Some("https://openrouter.example/api".to_owned());
        routed.auth_token = Some("opaque-token-Zx91QvLm7g2k".to_owned());
        let table = build_active_profiles(Some(&ProfileTable::from([(
            "claude-openroute".to_owned(),
            routed,
        )])));
        let env = build_profile_env(
            "claude-openroute",
            "http://127.0.0.1:8787",
            Some(&table),
            Some("global-token-AAAA"),
        );
        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://openrouter.example/api");
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], "opaque-token-Zx91QvLm7g2k");

        let defaults = build_profile_env("claude-local-main", "http://proxy", None, None);
        assert_eq!(defaults["ANTHROPIC_BASE_URL"], "http://proxy");
        assert_eq!(defaults["ANTHROPIC_AUTH_TOKEN"], DEFAULT_AUTH_TOKEN);
        assert!(build_profile_env("claude-official", "http://proxy", None, None).is_empty());
    }

    #[test]
    fn profiles_and_detection_builtin_qwen_and_glm_context_contract_is_exact() {
        for (id, model, window) in [
            ("claude-local-main", MYGLM_MODEL, "200000"),
            ("claude-local-long2", MYQWEN_MODEL, "255000"),
        ] {
            let env = build_profile_env(id, DEFAULT_PROXY_URL, None, None);
            assert_eq!(env["ANTHROPIC_MODEL"], model);
            assert_eq!(env["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], window);
            assert_eq!(env["CLAUDE_CODE_AUTO_COMPACT_WINDOW"], window);
            assert_eq!(env["CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"], "85");
            assert_eq!(env["CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP"], "1");
            assert_eq!(env["DISABLE_TELEMETRY"], "1");
        }
        let profiles = default_profiles();
        assert_eq!(
            profiles["claude-local-main"].reasoning_effort,
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            profiles["codex-team"].config_profile.as_deref(),
            Some("codex-team")
        );
        assert!(!profiles["codex-team"].local);
    }

    #[test]
    fn profiles_and_detection_local_route_token_uses_only_main_profile_override() {
        assert_eq!(local_route_auth_token(None), DEFAULT_AUTH_TOKEN);
        let mut main = ClaudeProfile::new(true);
        main.auth_token = Some("probe-token-CCCC".to_owned());
        let mut other = ClaudeProfile::new(true);
        other.auth_token = Some("other-token".to_owned());
        let table = ProfileTable::from([
            ("claude-local-main".to_owned(), main),
            ("claude-other".to_owned(), other),
        ]);
        assert_eq!(local_route_auth_token(Some(&table)), "probe-token-CCCC");
    }
}
