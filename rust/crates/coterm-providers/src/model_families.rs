//! Canonical provider-model families used for grouping and bounded probing.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModelFamily {
    pub canonical: &'static str,
    pub label: &'static str,
    pub retired: bool,
    pub note: Option<&'static str>,
    pub aliases: &'static [&'static str],
}

const fn family(canonical: &'static str, aliases: &'static [&'static str]) -> ModelFamily {
    ModelFamily {
        canonical,
        label: canonical,
        retired: false,
        note: None,
        aliases,
    }
}

const fn retired(
    canonical: &'static str,
    note: &'static str,
    aliases: &'static [&'static str],
) -> ModelFamily {
    ModelFamily {
        canonical,
        label: canonical,
        retired: true,
        note: Some(note),
        aliases,
    }
}

const fn named_family(canonical: &'static str, label: &'static str) -> ModelFamily {
    ModelFamily {
        canonical,
        label,
        retired: false,
        note: None,
        aliases: &[],
    }
}

pub const LIVE_PROXY_MODEL_IDS: &[&str] = &[
    "claude-3-5-sonnet-20241022",
    "claude-3-5-sonnet-latest",
    "claude-3-opus-20240229",
    "claude-3-5-haiku-20241022",
    "claude-3-5-haiku-latest",
    "claude-3-haiku-20240307",
    "claude-3-haiku-latest",
    "claude-haiku-4-5-20251001",
    "my-qwen-freeform",
    "upstream-my-qwen-freeform",
    "claude-sonnet-4-6",
    "claude-opus-4-20250514",
    "claude-opus-4-8",
    "my-glm-flash",
    "my-glm-flash",
    "my-glm",
    "my-glm",
    "my-glm-max",
    "my-glm-max",
    "my-kimi",
    "claude-opus-4-1-20250805",
    "claude-opus-5",
    "my-qwen",
    "upstream-my-qwen",
    "my-qwen-flash",
    "my-ds",
    "my-ds-alt",
    "upstream-my-ds-legacy",
    "my-ds-flash",
];

pub const MODEL_FAMILIES: &[ModelFamily] = &[
    ModelFamily {
        canonical: "my-glm-flash",
        label: "my-glm-flash",
        retired: false,
        note: None,
        aliases: &[
            "my-glm-flash",
            "claude-sonnet-4-6",
            "claude-opus-4-20250514",
            "claude-opus-4-8",
        ],
    },
    ModelFamily {
        canonical: "my-glm",
        label: "my-glm",
        retired: false,
        note: None,
        aliases: &["my-glm", "my-glm-max", "my-glm-max"],
    },
    ModelFamily {
        canonical: "my-qwen",
        label: "Qwen Local",
        retired: false,
        note: None,
        aliases: &[
            "upstream-my-qwen",
            "claude-3-5-sonnet-20241022",
            "claude-3-5-sonnet-latest",
            "claude-3-opus-20240229",
            "claude-3-5-haiku-20241022",
            "claude-3-5-haiku-latest",
            "claude-3-haiku-20240307",
            "claude-3-haiku-latest",
        ],
    },
    ModelFamily {
        canonical: "my-qwen-freeform",
        label: "Qwen Local Uncensored",
        retired: false,
        note: None,
        aliases: &["upstream-my-qwen-freeform", "claude-haiku-4-5-20251001"],
    },
    named_family("my-qwen-flash", "Qwen Local Flash Next"),
    ModelFamily {
        canonical: "my-kimi",
        label: "my-kimi",
        retired: false,
        note: None,
        aliases: &["claude-opus-4-1-20250805", "claude-opus-5"],
    },
    ModelFamily {
        canonical: "my-ds",
        label: "DeepSeek V4",
        retired: false,
        note: None,
        aliases: &["my-ds-alt", "upstream-my-ds-legacy", "my-ds-flash"],
    },
    family("my-glm-flash", &["my-glm", "my-glm-flash"]),
    family(
        "my-qwen",
        &[
            "my-qwen",
            "my-qwen-flash",
            "upstream-my-qwen",
            "upstream-my-qwen-flash",
        ],
    ),
    family(
        "my-qwen-freeform",
        &[
            "my-qwen-freeform",
            "upstream-my-qwen-freeform",
            "upstream-my-qwen-old-freeform",
            "my-qwen-old-freeform",
        ],
    ),
    family(
        "my-ds-flash",
        &["my-ds", "my-ds-alt", "my-ds-flash", "upstream-my-ds-legacy"],
    ),
    family("my-kimi", &["my-kimi", "kimi"]),
    retired(
        "my-glm-max",
        "744B 主機已停機：proxy 的別名表還列得到它，但打了不會有回應。請改用 my-glm-flash。",
        &["my-glm-max"],
    ),
    retired(
        "my-glm-legacy",
        "my-glm-legacy 已自上游下架，三種寫法都不認。請改用 my-glm-flash。",
        &["my-glm-legacy"],
    ),
    retired(
        "my-legacy-model",
        "my-legacy-model 兩台已退役，不會再回來。請改用 my-glm-flash。",
        &[
            "my-legacy-model",
            "claude-local-legacy",
            "codex-local-legacy",
        ],
    ),
    retired(
        "my-legacy-hy",
        "混元-4 主機已關閉，不會再回來。",
        &["my-legacy-hy"],
    ),
    retired(
        "my-qwen-27b",
        "my-qwen-27b 已下架，換成 my-qwen-flash（別名 my-qwen）。",
        &["my-qwen-27b"],
    ),
    retired(
        "my-ds-legacy",
        "舊名字已換代成 my-ds-flash，請改用 my-ds。",
        &["my-ds-legacy"],
    ),
];

pub fn normalize_model_name(name: Option<&str>) -> String {
    name.unwrap_or_default().trim().to_lowercase()
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedModelFamily {
    pub canonical: String,
    pub label: String,
    pub retired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub known: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

pub fn resolve_model_family(model: Option<&str>) -> ResolvedModelFamily {
    let alias = normalize_model_name(model);
    let known = if alias.is_empty() {
        None
    } else {
        MODEL_FAMILIES.iter().find(|family| {
            family.canonical == alias || family.aliases.iter().any(|known| *known == alias)
        })
    };
    if let Some(family) = known {
        return ResolvedModelFamily {
            canonical: family.canonical.to_owned(),
            label: family.label.to_owned(),
            retired: family.retired,
            note: family.note.map(str::to_owned),
            known: true,
            alias: Some(alias),
        };
    }
    ResolvedModelFamily {
        canonical: if alias.is_empty() {
            "unknown".to_owned()
        } else {
            alias.clone()
        },
        label: model
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .unwrap_or("unknown")
            .to_owned(),
        retired: false,
        note: None,
        known: false,
        alias: (!alias.is_empty()).then_some(alias),
    }
}

pub fn is_live_proxy_model(model: Option<&str>) -> bool {
    let model = normalize_model_name(model);
    LIVE_PROXY_MODEL_IDS.contains(&model.as_str())
}

pub fn is_retired_model(model: Option<&str>) -> bool {
    resolve_model_family(model).retired
}

#[cfg(test)]
mod tests {
    use super::{is_retired_model, resolve_model_family};

    #[test]
    fn profiles_and_detection_model_aliases_and_unknown_families_resolve_independently() {
        // Dead model IDs remain resolvable for restore/history; live routing
        // aliases resolve to the replacement backend instead of being retired.
        for alias in ["my-glm", " MY-GLM-FLASH "] {
            let family = resolve_model_family(Some(alias));
            assert_eq!(family.canonical, "my-glm-flash");
            assert!(family.known);
            assert!(!family.retired);
        }
        for (alias, canonical) in [
            ("claude-sonnet-4-6", "my-glm-flash"),
            ("claude-3-5-sonnet-latest", "my-qwen"),
            ("claude-haiku-4-5-20251001", "my-qwen-freeform"),
            ("claude-opus-5", "my-kimi"),
            ("my-ds-flash", "my-ds"),
        ] {
            let family = resolve_model_family(Some(alias));
            assert_eq!(family.canonical, canonical);
            assert!(family.known);
            assert!(!family.retired);
        }
        let unknown = resolve_model_family(Some(" Brand-New-Model "));
        assert_eq!(unknown.canonical, "brand-new-model");
        assert_eq!(unknown.label, "Brand-New-Model");
        assert!(!unknown.known);
        assert!(!unknown.retired);
        assert_eq!(resolve_model_family(None).canonical, "unknown");
        assert!(is_retired_model(Some("my-glm-max")));
        assert!(!is_retired_model(Some("my-glm-flash")));
    }
}
