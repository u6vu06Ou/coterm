//! Secrets-free Codex profile wiring shared by options, shims and launchers.
//!
//! The parser counterpart is `src/shared/codex-profiles.ts`. Endpoint and token
//! overrides stay on `ClaudeProfile`; they are resolved separately from the
//! spec so picker/status DTOs never carry credentials.

use serde::{Deserialize, Serialize};

use crate::profiles_config::{DEFAULT_AUTH_TOKEN, MYQWEN_MODEL, ProfileTable, ReasoningEffort};

pub const MYGLMMAX_MODEL: &str = "my-glm-max";
pub const MYGLM_CODEX_CONTEXT_WINDOW: u64 = 170_000;
pub const MYGLM_CODEX_MAX_OUTPUT_TOKENS: u64 = 32_768;
pub const MYGLM_CODEX_AUTO_COMPACT_TOKEN_LIMIT: u64 = 150_000;
pub const MYQWEN_CODEX_CONTEXT_WINDOW: u64 = 190_000;
pub const MYQWEN_CODEX_MAX_OUTPUT_TOKENS: u64 = 32_768;
pub const MYQWEN_CODEX_AUTO_COMPACT_TOKEN_LIMIT: u64 = 170_000;
pub const CODEX_AUTO_COMPACT_SCOPE_TOTAL: &str = "total";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexHome {
    Private,
    Qwen,
    Official,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProfileSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_profile: Option<String>,
    pub provider: String,
    pub env_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher_env_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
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
    pub home: CodexHome,
}

impl CodexProfileSpec {
    fn private(provider: &str) -> Self {
        Self {
            config_profile: None,
            provider: provider.to_owned(),
            env_key: String::new(),
            launcher_env_key: None,
            provider_name: None,
            model: None,
            context_window: None,
            max_output_tokens: None,
            auto_compact_token_limit: None,
            auto_compact_scope: None,
            reasoning_effort: None,
            home: CodexHome::Private,
        }
    }

    fn with_model(
        mut self,
        model: &str,
        provider_name: &str,
        env_key: &str,
        context_window: u64,
        auto_compact_token_limit: u64,
    ) -> Self {
        self.model = Some(model.to_owned());
        self.provider_name = Some(provider_name.to_owned());
        self.env_key = env_key.to_owned();
        self.context_window = Some(context_window);
        self.max_output_tokens = Some(32_768);
        self.auto_compact_token_limit = Some(auto_compact_token_limit);
        self.auto_compact_scope = Some(CODEX_AUTO_COMPACT_SCOPE_TOTAL.to_owned());
        self.reasoning_effort = Some(ReasoningEffort::High);
        self
    }
}

pub fn builtin_codex_profile_spec(profile_id: &str) -> Option<CodexProfileSpec> {
    match profile_id {
        "codex-local-long2" => Some(CodexProfileSpec::private("myqwen").with_model(
            MYQWEN_MODEL,
            "Qwen Local",
            "MYQWEN_API_KEY",
            MYQWEN_CODEX_CONTEXT_WINDOW,
            MYQWEN_CODEX_AUTO_COMPACT_TOKEN_LIMIT,
        )),
        "codex-local-main" => Some(CodexProfileSpec::private("glm").with_model(
            "my-glm-flash",
            "GLM Local Flash",
            "GLM_API_KEY",
            MYGLM_CODEX_CONTEXT_WINDOW,
            MYGLM_CODEX_AUTO_COMPACT_TOKEN_LIMIT,
        )),
        "codex-local-max" => Some(CodexProfileSpec::private("my-glm-max").with_model(
            MYGLMMAX_MODEL,
            "GLM Local Max",
            "MYGLMMAX_API_KEY",
            MYGLM_CODEX_CONTEXT_WINDOW,
            MYGLM_CODEX_AUTO_COMPACT_TOKEN_LIMIT,
        )),
        "codex-local-long" => Some(CodexProfileSpec {
            provider: "qwen".to_owned(),
            env_key: "CODEX_QWEN_API_KEY".to_owned(),
            launcher_env_key: Some("QWEN_API_KEY".to_owned()),
            provider_name: Some("Qwen 3.6".to_owned()),
            model: Some("upstream-my-qwen-old-freeform".to_owned()),
            context_window: Some(262_144),
            max_output_tokens: Some(32_768),
            home: CodexHome::Qwen,
            ..CodexProfileSpec::private("qwen")
        }),
        "codex-local-kimi" => Some(CodexProfileSpec {
            provider: "kimi".to_owned(),
            provider_name: Some("my-kimi".to_owned()),
            model: Some("my-kimi".to_owned()),
            env_key: "KIMI_API_KEY".to_owned(),
            ..CodexProfileSpec::private("kimi")
        }),
        "codex-local-deepseek" => Some(CodexProfileSpec {
            provider: "deepseek".to_owned(),
            provider_name: Some("DeepSeek V4".to_owned()),
            model: Some("my-ds".to_owned()),
            env_key: "DEEPSEEK_API_KEY".to_owned(),
            ..CodexProfileSpec::private("deepseek")
        }),
        "codex-team" => Some(CodexProfileSpec {
            config_profile: Some("codex-team".to_owned()),
            provider: "openai".to_owned(),
            provider_name: Some("Codex Team".to_owned()),
            model: Some("gpt-6.1-sol".to_owned()),
            home: CodexHome::Official,
            ..CodexProfileSpec::private("openai")
        }),
        _ => None,
    }
}

pub fn codex_provider_slug(profile_id: &str) -> String {
    profile_id
        .strip_prefix("codex-")
        .unwrap_or(profile_id)
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

pub fn resolve_codex_profile_spec(
    profile_id: &str,
    profiles: Option<&ProfileTable>,
) -> Result<Option<CodexProfileSpec>, String> {
    let entry = profiles.and_then(|profiles| profiles.get(profile_id));
    if let Some(mut builtin) = builtin_codex_profile_spec(profile_id) {
        let Some(entry) = entry else {
            return Ok(Some(builtin));
        };
        if entry.model.is_some() {
            builtin.model.clone_from(&entry.model);
        }
        if entry.context_window.is_some() {
            builtin.context_window = entry.context_window;
        }
        if entry.max_output_tokens.is_some() {
            builtin.max_output_tokens = entry.max_output_tokens;
        }
        if entry.auto_compact_token_limit.is_some() {
            builtin.auto_compact_token_limit = entry.auto_compact_token_limit;
        }
        if entry.auto_compact_scope.is_some() {
            builtin
                .auto_compact_scope
                .clone_from(&entry.auto_compact_scope);
        }
        if entry.reasoning_effort.is_some() {
            builtin.reasoning_effort = entry.reasoning_effort;
        }
        if entry.label.is_some() {
            builtin.provider_name.clone_from(&entry.label);
        }
        if entry.config_profile.is_some() {
            builtin.config_profile.clone_from(&entry.config_profile);
        }
        return Ok(Some(builtin));
    }
    if !profile_id.starts_with("codex-") {
        return Ok(None);
    }
    let Some(entry) = entry else {
        return Ok(None);
    };
    derive_codex_profile_spec(profile_id, entry).map(Some)
}

pub fn derive_codex_profile_spec(
    profile_id: &str,
    entry: &crate::profiles_config::ClaudeProfile,
) -> Result<CodexProfileSpec, String> {
    if let Some(config_profile) = &entry.config_profile {
        if !valid_config_profile(config_profile) {
            return Err("Invalid Codex config profile".to_owned());
        }
        return Ok(CodexProfileSpec {
            config_profile: Some(config_profile.clone()),
            provider: "openai".to_owned(),
            home: CodexHome::Official,
            ..CodexProfileSpec::private("openai")
        });
    }
    let slug = codex_provider_slug(profile_id);
    Ok(CodexProfileSpec {
        provider_name: Some(entry.label.clone().unwrap_or_else(|| profile_id.to_owned())),
        model: Some(entry.model.clone().unwrap_or_else(|| slug.clone())),
        context_window: entry.context_window,
        max_output_tokens: entry.max_output_tokens,
        auto_compact_token_limit: entry.auto_compact_token_limit,
        auto_compact_scope: entry.auto_compact_scope.clone(),
        reasoning_effort: entry.reasoning_effort,
        env_key: format!("{}_API_KEY", slug.to_uppercase()),
        ..CodexProfileSpec::private(&slug)
    })
}

fn valid_config_profile(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

pub fn resolve_codex_auth_token(
    profile_id: &str,
    spec: Option<&CodexProfileSpec>,
    profiles: Option<&ProfileTable>,
    default_token: &str,
) -> String {
    let entry = profiles.and_then(|profiles| profiles.get(profile_id));
    let env_key = spec.map(|spec| {
        spec.launcher_env_key
            .as_deref()
            .unwrap_or(spec.env_key.as_str())
    });
    env_key
        .and_then(|key| entry.and_then(|entry| entry.env.get(key)))
        .and_then(Clone::clone)
        .or_else(|| entry.and_then(|entry| entry.auth_token.clone()))
        .unwrap_or_else(|| default_token.to_owned())
}

pub fn resolve_codex_base_url(
    profile_id: &str,
    fallback: &str,
    profiles: Option<&ProfileTable>,
) -> String {
    profiles
        .and_then(|profiles| profiles.get(profile_id))
        .and_then(|entry| entry.base_url.clone())
        .unwrap_or_else(|| fallback.to_owned())
}

pub fn default_codex_auth_token(profile_id: &str, spec: Option<&CodexProfileSpec>) -> String {
    resolve_codex_auth_token(profile_id, spec, None, DEFAULT_AUTH_TOKEN)
}

/// `-c` flag/value pairs shared by PowerShell and POSIX Codex launchers.
/// Values are returned without shell quoting; each dialect applies its own
/// argument quoting after this provider wiring has been assembled.
pub fn codex_provider_config_values(spec: &CodexProfileSpec, base_url: &str) -> Vec<String> {
    let mut values = vec![format!("model_provider=\"{}\"", spec.provider)];
    if let Some(model) = &spec.model {
        values.push(format!("model=\"{model}\""));
    }
    if let Some(context_window) = spec.context_window {
        values.push(format!("model_context_window={context_window}"));
    }
    if let Some(max_output_tokens) = spec.max_output_tokens {
        values.push(format!("model_max_output_tokens={max_output_tokens}"));
    }
    if let Some(limit) = spec.auto_compact_token_limit {
        values.push(format!("model_auto_compact_token_limit={limit}"));
    }
    if let Some(scope) = &spec.auto_compact_scope {
        values.push(format!("model_auto_compact_token_limit_scope=\"{scope}\""));
    }
    if let Some(effort) = spec.reasoning_effort {
        let effort = match effort {
            ReasoningEffort::Low => "low",
            ReasoningEffort::High => "high",
            ReasoningEffort::Max => "max",
        };
        values.push(format!("model_reasoning_effort=\"{effort}\""));
    }
    if let Some(provider_name) = &spec.provider_name {
        values.push(format!(
            "model_providers.{}.name=\"{provider_name}\"",
            spec.provider
        ));
    }
    values.extend([
        format!(
            "model_providers.{}.base_url=\"{}/v1\"",
            spec.provider,
            base_url.trim_end_matches('/')
        ),
        format!(
            "model_providers.{}.env_key=\"{}\"",
            spec.provider, spec.env_key
        ),
        format!("model_providers.{}.wire_api=\"responses\"", spec.provider),
    ]);
    values
}

#[cfg(test)]
mod tests {
    use crate::profiles_config::{ClaudeProfile, ProfileTable, ReasoningEffort, default_profiles};

    use super::{
        CODEX_AUTO_COMPACT_SCOPE_TOTAL, CodexHome, MYGLMMAX_MODEL, codex_provider_slug,
        default_codex_auth_token, resolve_codex_auth_token, resolve_codex_base_url,
        resolve_codex_profile_spec,
    };

    #[test]
    fn profiles_and_detection_codex_builtins_and_overlay_match_shared_spec() {
        let defaults = default_profiles();
        let long = resolve_codex_profile_spec("codex-local-long", Some(&defaults))
            .unwrap()
            .unwrap();
        assert_eq!(long.home, CodexHome::Qwen);
        assert_eq!(long.launcher_env_key.as_deref(), Some("QWEN_API_KEY"));
        assert_eq!(long.context_window, Some(262_144));
        assert_eq!(long.auto_compact_token_limit, None);

        let max = resolve_codex_profile_spec("codex-local-max", Some(&defaults))
            .unwrap()
            .unwrap();
        assert_eq!(max.model.as_deref(), Some(MYGLMMAX_MODEL));
        assert_eq!(max.context_window, Some(170_000));
        assert_eq!(max.max_output_tokens, Some(32_768));
        assert_eq!(max.auto_compact_token_limit, Some(150_000));
        assert_eq!(
            max.auto_compact_scope.as_deref(),
            Some(CODEX_AUTO_COMPACT_SCOPE_TOTAL)
        );
        assert_eq!(max.reasoning_effort, Some(ReasoningEffort::High));
    }

    #[test]
    fn profiles_and_detection_custom_codex_spec_and_credentials_stay_separate() {
        let mut custom = ClaudeProfile::new(true);
        custom.label = Some("Deep model".to_owned());
        custom.model = Some("my-ds".to_owned());
        custom.context_window = Some(180_000);
        custom.max_output_tokens = Some(12_000);
        custom.auto_compact_token_limit = Some(160_000);
        custom.auto_compact_scope = Some("input".to_owned());
        custom.base_url = Some("https://route.example/".to_owned());
        custom.auth_token = Some("field-token".to_owned());
        custom
            .env
            .insert("MYDS_API_KEY".to_owned(), Some("explicit-token".to_owned()));
        let profiles = ProfileTable::from([("codex-my.ds".to_owned(), custom)]);
        let spec = resolve_codex_profile_spec("codex-my.ds", Some(&profiles))
            .unwrap()
            .unwrap();
        assert_eq!(spec.provider, "myds");
        assert_eq!(spec.model.as_deref(), Some("my-ds"));
        assert_eq!(spec.env_key, "MYDS_API_KEY");
        assert_eq!(spec.home, CodexHome::Private);
        assert_eq!(spec.context_window, Some(180_000));
        assert_eq!(spec.max_output_tokens, Some(12_000));
        assert!(
            !serde_json::to_string(&spec)
                .unwrap()
                .contains("explicit-token")
        );
        assert_eq!(
            resolve_codex_auth_token("codex-my.ds", Some(&spec), Some(&profiles), "fallback"),
            "explicit-token"
        );
        assert_eq!(
            resolve_codex_base_url("codex-my.ds", "http://127.0.0.1:8787", Some(&profiles)),
            "https://route.example/"
        );
        assert_eq!(codex_provider_slug("codex-my.ds-test"), "mydstest");
    }

    #[test]
    fn profiles_and_detection_codex_config_profile_validation_is_fail_closed() {
        let mut invalid = ClaudeProfile::new(false);
        invalid.config_profile = Some("Bad profile!".to_owned());
        let profiles = ProfileTable::from([("codex-custom".to_owned(), invalid)]);
        assert!(resolve_codex_profile_spec("codex-custom", Some(&profiles)).is_err());
        assert!(
            resolve_codex_profile_spec("codex-official", None)
                .unwrap()
                .is_none()
        );
        assert!(
            resolve_codex_profile_spec("claude-local-main", None)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            default_codex_auth_token("unknown", None),
            "coterm-local-dev"
        );
    }
}
