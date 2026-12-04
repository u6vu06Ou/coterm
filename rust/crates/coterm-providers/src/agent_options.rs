//! Active agent picker roster, including hot-registered custom profiles.

use serde::{Deserialize, Serialize};

use crate::{
    codex_profiles::{CodexProfileSpec, resolve_codex_profile_spec},
    model_families::is_live_proxy_model,
    profiles_config::{MYGLM_MODEL, MYQWEN_MODEL, ProfileTable},
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentHarness {
    Claude,
    Codex,
    Other,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub local: bool,
    pub harness: AgentHarness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<CodexProfileSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
}

impl AgentOption {
    pub fn custom(
        id: impl Into<String>,
        model: Option<String>,
        harness: AgentHarness,
        local: bool,
    ) -> Self {
        let id = id.into();
        Self {
            label: id.clone(),
            title: None,
            model,
            local,
            harness,
            id,
            codex: None,
            hidden: None,
        }
    }

    pub fn model(&self) -> Option<&str> {
        self.model
            .as_deref()
            .or_else(|| self.codex.as_ref().and_then(|spec| spec.model.as_deref()))
    }
}

fn option(
    id: &str,
    title: Option<&str>,
    model: Option<&str>,
    local: bool,
    harness: AgentHarness,
    hidden: bool,
) -> AgentOption {
    AgentOption {
        id: id.to_owned(),
        label: id.to_owned(),
        title: title.map(str::to_owned),
        model: model.map(str::to_owned),
        local,
        harness,
        codex: None,
        hidden: hidden.then_some(true),
    }
}

pub fn builtin_agent_options() -> Result<Vec<AgentOption>, String> {
    derive_agent_options(None)
}

pub fn derive_agent_options(
    custom_profiles: Option<&ProfileTable>,
) -> Result<Vec<AgentOption>, String> {
    let mut options = vec![
        option(
            "claude-local-long2",
            Some("Qwen Local"),
            Some(MYQWEN_MODEL),
            true,
            AgentHarness::Claude,
            false,
        ),
        option(
            "codex-local-long2",
            None,
            None,
            true,
            AgentHarness::Codex,
            false,
        ),
        option(
            "claude-local-main",
            Some("GLM Local Flash"),
            Some(MYGLM_MODEL),
            true,
            AgentHarness::Claude,
            false,
        ),
        option(
            "claude-local-long",
            Some("Qwen"),
            Some("claude-3-5-sonnet-latest"),
            true,
            AgentHarness::Claude,
            true,
        ),
        option(
            "claude-local-freeform",
            Some("Qwen uncensored"),
            Some("my-qwen-freeform"),
            true,
            AgentHarness::Claude,
            false,
        ),
        option(
            "codex-local-main",
            None,
            None,
            true,
            AgentHarness::Codex,
            false,
        ),
        option(
            "claude-local-kimi",
            Some("my-kimi"),
            Some("my-kimi"),
            true,
            AgentHarness::Claude,
            false,
        ),
        option(
            "codex-local-kimi",
            None,
            None,
            true,
            AgentHarness::Codex,
            false,
        ),
        option(
            "claude-local-deepseek",
            Some("DeepSeek V4"),
            Some("my-ds"),
            true,
            AgentHarness::Claude,
            false,
        ),
        option(
            "codex-local-deepseek",
            None,
            None,
            true,
            AgentHarness::Codex,
            false,
        ),
        option(
            "codex-local-long",
            None,
            None,
            true,
            AgentHarness::Codex,
            true,
        ),
        option(
            "claude-official",
            None,
            None,
            false,
            AgentHarness::Claude,
            false,
        ),
        option(
            "codex-official",
            None,
            None,
            false,
            AgentHarness::Codex,
            false,
        ),
        option(
            "codex-team",
            Some("Codex Team"),
            None,
            false,
            AgentHarness::Codex,
            false,
        ),
        option("agy", Some("AGY"), None, false, AgentHarness::Other, false),
        option(
            "agy-gemini-neon",
            Some("AGY · Gemini 4 Neon (High)"),
            Some("gemini-4-neon-high"),
            false,
            AgentHarness::Other,
            false,
        ),
        option(
            "agy-gemini-carbon",
            Some("AGY · Gemini 4 Carbon (High)"),
            Some("gemini-4-carbon-high"),
            false,
            AgentHarness::Other,
            false,
        ),
        option(
            "agy-gemini-hydrogen",
            Some("AGY · Gemini 4 Hydrogen (High)"),
            Some("gemini-4-hydrogen-high"),
            false,
            AgentHarness::Other,
            false,
        ),
        option(
            "agy-claude-opus",
            Some("AGY · Claude Opus 5.5 (High)"),
            Some("claude-opus-5-5-high"),
            false,
            AgentHarness::Other,
            false,
        ),
        option(
            "agy-claude-sonnet",
            Some("AGY · Claude Sonnet 5.5 (High)"),
            Some("claude-sonnet-5-5-high"),
            false,
            AgentHarness::Other,
            false,
        ),
    ];
    for option in &mut options {
        let label = match option.id.as_str() {
            "claude-local-freeform" => Some("claude-local-long uncensored"),
            "claude-official" => Some("Claude"),
            "codex-official" => Some("Codex"),
            "codex-team" => Some("Codex Team"),
            "agy" => Some("AGY"),
            "agy-gemini-neon" => Some("AGY · Gemini 4 Neon (High)"),
            "agy-gemini-carbon" => Some("AGY · Gemini 4 Carbon (High)"),
            "agy-gemini-hydrogen" => Some("AGY · Gemini 4 Hydrogen (High)"),
            "agy-claude-opus" => Some("AGY · Claude Opus 5.5 (High)"),
            "agy-claude-sonnet" => Some("AGY · Claude Sonnet 5.5 (High)"),
            _ => None,
        };
        if let Some(label) = label {
            option.label = label.to_owned();
        }
        if option.id.starts_with("codex-") {
            option.codex = resolve_codex_profile_spec(&option.id, custom_profiles)?;
        }
    }
    let Some(custom_profiles) = custom_profiles else {
        hide_dead_default_proxy_profiles(&mut options, None);
        return Ok(options);
    };
    for (id, entry) in custom_profiles {
        let codex = id
            .starts_with("codex-")
            .then(|| resolve_codex_profile_spec(id, Some(custom_profiles)))
            .transpose()?
            .flatten();
        if let Some(existing) = options.iter_mut().find(|option| &option.id == id) {
            if let Some(label) = &entry.label {
                existing.label.clone_from(label);
                existing.title = Some(label.clone());
            }
            if entry.model.is_some() {
                existing.model.clone_from(&entry.model);
            }
            existing.local = entry.local;
            if codex.is_some() {
                existing.codex = codex;
            }
        } else {
            let mut custom = AgentOption::custom(
                id,
                entry.model.clone(),
                if id.starts_with("codex-") {
                    AgentHarness::Codex
                } else {
                    AgentHarness::Claude
                },
                entry.local,
            );
            custom.title = Some(entry.label.clone().unwrap_or_else(|| id.clone()));
            custom.label.clone_from(custom.title.as_ref().unwrap());
            custom.codex = codex;
            options.push(custom);
        }
    }
    hide_dead_default_proxy_profiles(&mut options, Some(custom_profiles));
    Ok(options)
}

fn hide_dead_default_proxy_profiles(options: &mut [AgentOption], profiles: Option<&ProfileTable>) {
    for option in options {
        let external_route = profiles
            .and_then(|profiles| profiles.get(&option.id))
            .and_then(|profile| profile.base_url.as_deref())
            .is_some_and(|url| !url.trim().is_empty());
        if option.local
            && !external_route
            && option
                .model()
                .is_some_and(|model| !is_live_proxy_model(Some(model)))
        {
            option.hidden = Some(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::profiles_config::{ClaudeProfile, ProfileTable};

    use super::{AgentHarness, builtin_agent_options, derive_agent_options};

    #[test]
    fn profiles_and_detection_agent_options_preserve_order_overlay_and_hot_profiles() {
        let builtins = builtin_agent_options().unwrap();
        assert_eq!(builtins.len(), 20);
        assert_eq!(builtins[0].id, "claude-local-long2");
        assert_eq!(
            builtins[1].codex.as_ref().unwrap().model.as_deref(),
            Some("my-qwen")
        );
        assert_eq!(
            builtins
                .iter()
                .find(|option| option.id == "codex-official")
                .unwrap()
                .label,
            "Codex"
        );
        assert_eq!(
            builtins
                .iter()
                .find(|option| option.id == "codex-team")
                .unwrap()
                .codex
                .as_ref()
                .unwrap()
                .config_profile
                .as_deref(),
            Some("codex-team")
        );
        for id in [
            "agy",
            "agy-gemini-neon",
            "agy-gemini-carbon",
            "agy-gemini-hydrogen",
            "agy-claude-opus",
            "agy-claude-sonnet",
        ] {
            let option = builtins.iter().find(|option| option.id == id).unwrap();
            assert!(!option.local);
            assert_eq!(option.harness, AgentHarness::Other);
        }

        assert_eq!(
            builtins
                .iter()
                .find(|option| option.id == "agy")
                .unwrap()
                .model(),
            None
        );

        let mut custom = ClaudeProfile::new(true);
        custom.label = Some("Deep Seek".to_owned());
        custom.model = Some("my-ds".to_owned());
        let profiles = ProfileTable::from([
            ("codex-local-deep".to_owned(), custom.clone()),
            ("claude-local-main".to_owned(), {
                let mut overlay = ClaudeProfile::new(false);
                overlay.model = Some("custom-main".to_owned());
                overlay
            }),
        ]);
        let options = derive_agent_options(Some(&profiles)).unwrap();
        let hot = options
            .iter()
            .find(|option| option.id == "codex-local-deep")
            .unwrap();
        assert_eq!(hot.harness, AgentHarness::Codex);
        assert_eq!(hot.label, "Deep Seek");
        assert_eq!(hot.model(), Some("my-ds"));
        assert_eq!(hot.codex.as_ref().unwrap().provider, "localdeep");
        let main = options
            .iter()
            .find(|option| option.id == "claude-local-main")
            .unwrap();
        assert_eq!(main.model(), Some("custom-main"));
        assert!(!main.local);
        assert_eq!(options.len(), 21);
    }

    #[test]
    fn dead_default_proxy_entries_are_hidden_but_direct_custom_routes_survive() {
        let profiles = ProfileTable::from([
            ("claude-old".to_owned(), {
                let mut profile = ClaudeProfile::new(true);
                profile.model = Some("my-glm-flash".to_owned());
                profile
            }),
            ("claude-direct".to_owned(), {
                let mut profile = ClaudeProfile::new(true);
                profile.model = Some("direct-free-model".to_owned());
                profile.base_url = Some("https://free.example/v1".to_owned());
                profile
            }),
        ]);
        let options = derive_agent_options(Some(&profiles)).unwrap();
        assert_eq!(
            options
                .iter()
                .find(|option| option.id == "claude-old")
                .unwrap()
                .hidden,
            Some(true)
        );
        assert_ne!(
            options
                .iter()
                .find(|option| option.id == "claude-direct")
                .unwrap()
                .hidden,
            Some(true)
        );
    }
}
