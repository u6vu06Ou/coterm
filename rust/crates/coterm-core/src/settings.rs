//! Application settings defaults and validation shared by desktop and web.
//!
//! The source of truth is `src/shared/schema.ts`. Settings stay as JSON because
//! custom profile IDs are user-defined and the renderer consumes this object as
//! a deep-partial patch. This module supplies the full defaults before passing
//! values to storage, while `Repository::update_settings` owns transactional
//! patch merging.

use std::sync::LazyLock;

use coterm_storage::{Result, StorageError};
use regex::Regex;
use serde_json::{Map, Value, json};
use url::Url;

static PROVIDER_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9.-]{1,40}$").expect("provider ID regex is valid"));
static CONFIG_PROFILE_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-z][a-z0-9_-]{0,63}$").expect("config profile regex is valid")
});

const INVALID_SETTINGS: &str = "Settings are invalid.";

pub(crate) fn default_settings() -> Value {
    json!({
        "theme": "dark",
        "readingPreset": "2-halves",
        "codeTheme": "auto",
        "terminalTheme": "auto",
        "locale": "zh-TW",
        "defaultProvider": "claude-official",
        "defaultShell": default_shell(),
        "terminalFontSize": 16,
        "terminalWheelScrollMultiplier": 0.6,
        "terminalFont": "default",
        "claudeKeepaliveHours": 2,
        "proxyUrl": "http://127.0.0.1:8787",
        "customProfiles": {},
        "permissionPreset": "ask",
        "onboardingCompleted": false,
        "defaultWorkspacePath": null,
        "telemetry": false,
        "searchIndexEnabled": true,
        "agentDoneToast": true,
        "restoreSessionOnLaunch": true,
        "agentApi": {
            "enabled": true,
            "token": "",
            "rateLimit": { "terminalPerMinute": 30, "browserPerMinute": 30 }
        },
        "retention": { "days": 30, "pruneOnStart": true },
        "browserNetwork": { "mode": "block", "allowHosts": [] },
        "browserApproval": { "mode": "ask" },
        "browser": { "superpowersP0": true, "superpowersP1": true },
        "agentBrowserWindow": "popout",
        "agentBrowserFullAccess": false,
        "voice": {
            "enabled": true,
            "lang": "zh-TW",
            "sttLanguageMode": "auto",
            "responseLanguage": "zh-TW",
            "sttUrl": "",
            "sttModel": "whisper-1",
            "sttApiKey": "",
            "streamingDictation": true,
            "live": {
                "enabled": true,
                "provider": "cascade",
                "serverUrl": "ws://127.0.0.1:7880",
                "apiKey": "",
                "apiSecret": "",
                "ttsVoice": "zh-TW-HsiaoChenNeural",
                "geminiApiKey": "",
                "geminiModel": "gemini-3.1-flash-live-preview"
            }
        },
        "jev": { "enabled": false, "apiKey": "" },
        "checkpoint": { "topbarButton": false },
        "readingMode": { "topbarButton": false },
        "agentapi": { "voiceAgent": false }
    })
}

/// Fill legacy omissions, apply Zod's string transforms, validate the complete
/// object, and preserve the platform-owned shell default.
pub(crate) fn normalize_settings(input: Value) -> Result<Value> {
    let Value::Object(supplied) = input else {
        return Err(invalid());
    };
    let mut settings = merge_defaults(default_settings(), supplied, false);
    let Some(root) = settings.as_object_mut() else {
        return Err(invalid());
    };

    enumeration(root, "theme", &["dark", "light"])?;
    enumeration(
        root,
        "readingPreset",
        &[
            "1-full",
            "2-halves",
            "2-stacked",
            "3-left-big",
            "4-left-big-tri",
            "4-grid",
            "6-grid",
        ],
    )?;
    enumeration(
        root,
        "codeTheme",
        &[
            "auto",
            "github-light",
            "github-dark",
            "solarized-light",
            "solarized-dark",
            "dracula",
            "monokai",
            "nord",
            "aurora-x",
        ],
    )?;
    enumeration(
        root,
        "terminalTheme",
        &[
            "auto",
            "github-light",
            "github-dark",
            "one-half-light",
            "one-half-dark",
            "solarized-light",
            "solarized-dark",
            "dracula",
            "monokai",
            "nord",
        ],
    )?;
    enumeration(root, "locale", &["zh-TW", "en-US"])?;
    if root
        .get("defaultProvider")
        .and_then(Value::as_str)
        .is_none_or(|value| !PROVIDER_ID.is_match(value))
    {
        // appSettingsSchema uses .catch for legacy provider IDs.
        root.insert(
            "defaultProvider".to_owned(),
            Value::String("claude-official".to_owned()),
        );
    }
    enumeration(
        root,
        "defaultShell",
        &["powershell", "cmd", "wsl", "pwsh", "zsh", "bash"],
    )?;
    integer(root, "terminalFontSize", 8, 48)?;
    number(root, "terminalWheelScrollMultiplier", 0.1, 3.0)?;
    if root
        .get("terminalFont")
        .and_then(Value::as_str)
        .is_none_or(|value| {
            ![
                "default",
                "cascadia-mono",
                "cascadia-code",
                "consolas",
                "jetbrains-mono",
                "fira-code",
                "source-code-pro",
                "geist-mono",
                "ibm-plex-mono",
                "roboto-mono",
                "lxgw-wenkai-mono",
                "sarasa-mono-tc",
                "mingliu",
            ]
            .contains(&value)
        })
    {
        root.insert(
            "terminalFont".to_owned(),
            Value::String("default".to_owned()),
        );
    }
    if root
        .get("claudeKeepaliveHours")
        .and_then(Value::as_i64)
        .is_none_or(|value| ![0, 2, 4, 6, 8].contains(&value))
    {
        return Err(invalid());
    }
    url_string(root, "proxyUrl", false, None)?;
    normalize_custom_profiles(root)?;
    enumeration(root, "permissionPreset", &["ask", "trusted"])?;
    for key in [
        "onboardingCompleted",
        "searchIndexEnabled",
        "agentDoneToast",
        "restoreSessionOnLaunch",
        "agentBrowserFullAccess",
    ] {
        boolean(root, key)?;
    }
    match root.get("defaultWorkspacePath") {
        Some(Value::Null) => {}
        Some(Value::String(_)) => {}
        _ => return Err(invalid()),
    }
    if root.get("telemetry") != Some(&Value::Bool(false)) {
        return Err(invalid());
    }
    enumeration(root, "agentBrowserWindow", &["popout", "embedded"])?;

    let agent_api = object(root, "agentApi")?;
    boolean(agent_api, "enabled")?;
    string(agent_api, "token", false, 0, usize::MAX)?;
    let rate_limit = object(agent_api, "rateLimit")?;
    integer(rate_limit, "terminalPerMinute", 1, 10_000)?;
    integer(rate_limit, "browserPerMinute", 1, 10_000)?;

    let retention = object(root, "retention")?;
    integer(retention, "days", 1, 3_650)?;
    boolean(retention, "pruneOnStart")?;

    let network = object(root, "browserNetwork")?;
    enumeration(network, "mode", &["block", "allow-private", "allow-hosts"])?;
    let hosts = network
        .get_mut("allowHosts")
        .and_then(Value::as_array_mut)
        .ok_or_else(invalid)?;
    for host in hosts {
        let value = host.as_str().ok_or_else(invalid)?;
        *host = Value::String(value.trim().to_lowercase());
    }
    let approval = object(root, "browserApproval")?;
    enumeration(approval, "mode", &["ask", "auto"])?;
    let browser = object(root, "browser")?;
    boolean(browser, "superpowersP0")?;
    boolean(browser, "superpowersP1")?;

    let voice = object(root, "voice")?;
    boolean(voice, "enabled")?;
    enumeration(voice, "lang", &["zh-TW", "zh-CN", "en-US"])?;
    enumeration(
        voice,
        "sttLanguageMode",
        &["auto", "zh-TW", "zh-CN", "en-US"],
    )?;
    enumeration(voice, "responseLanguage", &["zh-TW", "zh-CN", "en-US"])?;
    string(voice, "sttUrl", true, 0, usize::MAX)?;
    let stt_url = voice
        .get("sttUrl")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if !stt_url.is_empty() && !starts_with_scheme(stt_url, &["http://", "https://"]) {
        return Err(invalid());
    }
    string(voice, "sttModel", true, 1, 200)?;
    string(voice, "sttApiKey", true, 0, 500)?;
    boolean(voice, "streamingDictation")?;
    let live = object(voice, "live")?;
    boolean(live, "enabled")?;
    enumeration(live, "provider", &["cascade", "gemini"])?;
    string(live, "serverUrl", true, 0, usize::MAX)?;
    if live
        .get("serverUrl")
        .and_then(Value::as_str)
        .is_none_or(|value| !starts_with_scheme(value, &["ws://", "wss://"]))
    {
        return Err(invalid());
    }
    string(live, "apiKey", false, 0, 128)?;
    string(live, "apiSecret", false, 0, 256)?;
    string(live, "ttsVoice", true, 1, 100)?;
    string(live, "geminiApiKey", true, 0, 200)?;
    string(live, "geminiModel", true, 1, 100)?;

    let jev = object(root, "jev")?;
    boolean(jev, "enabled")?;
    string(jev, "apiKey", true, 0, 500)?;
    for section in ["checkpoint", "readingMode"] {
        let section = object(root, section)?;
        boolean(section, "topbarButton")?;
    }
    let agentapi = object(root, "agentapi")?;
    boolean(agentapi, "voiceAgent")?;

    root.insert(
        "defaultShell".to_owned(),
        Value::String(default_shell().to_owned()),
    );
    Ok(settings)
}

fn default_shell() -> &'static str {
    #[cfg(windows)]
    {
        "pwsh"
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "bash".to_owned());
        let name = std::path::Path::new(&shell)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&shell);
        match name {
            "zsh" => "zsh",
            "pwsh" => "pwsh",
            // The renderer accepts only ShellProfile IDs, not /bin/bash paths.
            _ => "bash",
        }
    }
}

fn merge_defaults(default: Value, supplied: Map<String, Value>, dynamic: bool) -> Value {
    if dynamic {
        return Value::Object(supplied);
    }
    let Value::Object(default) = default else {
        return Value::Object(supplied);
    };
    default
        .into_iter()
        .map(|(key, fallback)| {
            let dynamic = key == "customProfiles";
            let value = match (fallback, supplied.get(&key)) {
                (Value::Object(fallback), Some(Value::Object(value))) => {
                    merge_defaults(Value::Object(fallback), value.clone(), dynamic)
                }
                (Value::Object(fallback), None) if !dynamic => Value::Object(fallback),
                (_, Some(value)) => value.clone(),
                (fallback, None) => fallback,
            };
            (key, value)
        })
        .collect::<Map<_, _>>()
        .into()
}

fn normalize_custom_profiles(root: &mut Map<String, Value>) -> Result<()> {
    let profiles = root
        .get_mut("customProfiles")
        .and_then(Value::as_object_mut)
        .ok_or_else(invalid)?;
    for (id, value) in profiles.iter_mut() {
        if !PROVIDER_ID.is_match(id)
            || ["claude-official", "codex-official", "gemini", "council"].contains(&id.as_str())
        {
            return Err(invalid());
        }
        let entry = value.as_object_mut().ok_or_else(invalid)?;
        optional_string(entry, "configProfile", false, 1, 64)?;
        if entry
            .get("configProfile")
            .and_then(Value::as_str)
            .is_some_and(|value| !CONFIG_PROFILE_ID.is_match(value))
        {
            return Err(invalid());
        }
        optional_string(entry, "label", true, 1, 80)?;
        optional_string(entry, "model", true, 1, 200)?;
        optional_url(entry, "baseUrl", 500)?;
        optional_string(entry, "authToken", true, 1, 500)?;
        optional_integer(entry, "contextWindow", 1, 10_000_000)?;
        optional_integer(entry, "maxOutputTokens", 1, 1_000_000)?;
        optional_integer(entry, "autoCompactTokenLimit", 1, 10_000_000)?;
        optional_string(entry, "autoCompactScope", true, 1, 40)?;
        if entry.contains_key("reasoningEffort") {
            enumeration(entry, "reasoningEffort", &["low", "high", "max"])?;
        }
        boolean(entry, "local")?;
        let environment = entry
            .get("env")
            .and_then(Value::as_object)
            .ok_or_else(invalid)?;
        for (key, value) in environment {
            let key_length = key.trim().encode_utf16().count();
            let value = value.as_str().ok_or_else(invalid)?;
            if key.trim().is_empty() || key_length > 64 || value.encode_utf16().count() > 2_000 {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

fn object<'a>(root: &'a mut Map<String, Value>, key: &str) -> Result<&'a mut Map<String, Value>> {
    root.get_mut(key)
        .and_then(Value::as_object_mut)
        .ok_or_else(invalid)
}

fn invalid() -> StorageError {
    StorageError::InvalidInput(INVALID_SETTINGS)
}

fn boolean(root: &Map<String, Value>, key: &str) -> Result<()> {
    if root.get(key).and_then(Value::as_bool).is_some() {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn enumeration(root: &Map<String, Value>, key: &str, allowed: &[&str]) -> Result<()> {
    if root
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|value| allowed.contains(&value))
    {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn integer(root: &Map<String, Value>, key: &str, minimum: i64, maximum: i64) -> Result<()> {
    if root
        .get(key)
        .and_then(Value::as_i64)
        .is_some_and(|value| (minimum..=maximum).contains(&value))
    {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn number(root: &Map<String, Value>, key: &str, minimum: f64, maximum: f64) -> Result<()> {
    if root
        .get(key)
        .and_then(Value::as_f64)
        .is_some_and(|value| value.is_finite() && (minimum..=maximum).contains(&value))
    {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn optional_integer(
    root: &Map<String, Value>,
    key: &str,
    minimum: i64,
    maximum: i64,
) -> Result<()> {
    if root.contains_key(key) {
        integer(root, key, minimum, maximum)
    } else {
        Ok(())
    }
}

fn string(
    root: &mut Map<String, Value>,
    key: &str,
    trim: bool,
    minimum: usize,
    maximum: usize,
) -> Result<()> {
    let value = root.get(key).and_then(Value::as_str).ok_or_else(invalid)?;
    let normalized = if trim { value.trim() } else { value };
    let length = normalized.encode_utf16().count();
    if length < minimum || length > maximum {
        return Err(invalid());
    }
    let normalized = normalized.to_owned();
    root.insert(key.to_owned(), Value::String(normalized));
    Ok(())
}

fn optional_string(
    root: &mut Map<String, Value>,
    key: &str,
    trim: bool,
    minimum: usize,
    maximum: usize,
) -> Result<()> {
    if root.contains_key(key) {
        string(root, key, trim, minimum, maximum)
    } else {
        Ok(())
    }
}

fn url_string(
    root: &Map<String, Value>,
    key: &str,
    trim: bool,
    maximum: Option<usize>,
) -> Result<()> {
    let value = root.get(key).and_then(Value::as_str).ok_or_else(invalid)?;
    let value = if trim { value.trim() } else { value };
    if maximum.is_some_and(|maximum| value.encode_utf16().count() > maximum)
        || Url::parse(value).is_err()
    {
        Err(invalid())
    } else {
        Ok(())
    }
}

fn optional_url(root: &Map<String, Value>, key: &str, maximum: usize) -> Result<()> {
    if root.contains_key(key) {
        url_string(root, key, true, Some(maximum))
    } else {
        Ok(())
    }
}

fn starts_with_scheme(value: &str, schemes: &[&str]) -> bool {
    let lowercase = value.to_lowercase();
    schemes.iter().any(|scheme| lowercase.starts_with(scheme))
}

#[cfg(test)]
mod tests {
    use super::{default_settings, normalize_settings};
    use serde_json::json;

    #[test]
    fn terminal_wheel_multiplier_defaults_and_validates_linear_speed_range() {
        let defaults = normalize_settings(json!({})).expect("default settings are valid");
        assert_eq!(defaults["terminalWheelScrollMultiplier"], json!(0.6));

        let customized = normalize_settings(json!({ "terminalWheelScrollMultiplier": 1.2 }))
            .expect("fractional multiplier is valid");
        assert_eq!(customized["terminalWheelScrollMultiplier"], json!(1.2));
        assert_eq!(
            customized["terminalFontSize"],
            default_settings()["terminalFontSize"]
        );

        for invalid in [0.0, 0.09, 3.1] {
            assert!(
                normalize_settings(json!({
                    "terminalWheelScrollMultiplier": invalid
                }))
                .is_err()
            );
        }
    }
}
