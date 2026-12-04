use std::collections::HashSet;
use std::fmt::Display;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::Value;
use url::Url;

// JavaScript regular-expression word boundaries are ASCII-based. The explicit
// `(?-u:\b)` boundaries below preserve that behavior around non-ASCII text.
static SECRET_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?-u:\b)sk-[A-Za-z0-9_-]{8,}(?-u:\b)",
        r"(?-u:\b)gsk_[A-Za-z0-9]{12,}(?-u:\b)",
        r"(?-u:\b)(?:ghp|github_pat)_[A-Za-z0-9_]{8,}(?-u:\b)",
        r"(?i)(?-u:\b)Bearer\s+[A-Za-z0-9._~+/=-]{12,}(?-u:\b)",
        r#"(?i)(?-u:\b)(?:[A-Za-z0-9]{1,32}[_-]){0,4}(?:api[_-]?key|auth[_-]?token|secret|password)\s*[=:]\s*["']?[^"'\s]{8,}"#,
        // Per-profile credentials also reach logs in camelCase/JSON form.
        r#"(?i)"?(?:authToken|auth_token|apiKey|api_key)"?\s*[:=]\s*"?[^"'\s]{4,}"#,
        r"(?-u:\b)\d{8,12}:[A-Za-z0-9_-]{20,}(?-u:\b)",
        r#"(?i)(?-u:\b)ANTHROPIC_AUTH_TOKEN\s*=\s*['"](?:ccr-local|coterm-local-dev)['"]"#,
        r"(?-u:\b)AIza[0-9A-Za-z_-]{20,}(?-u:\b)",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("secret redaction regex must compile"))
    .collect()
});

// Do not retain userinfo when ordinary proxy URLs cross a log boundary. A URL
// without userinfo is left untouched; replace the whole `scheme://user:pass@`
// prefix so neither the username nor the password survives.
static URL_USERINFO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?-u:\b)([a-z][a-z0-9+.-]{1,31}://)[^/\s:@]+:[^@/\s]*@"#)
        .expect("URL userinfo redaction regex must compile")
});

static POWERSHELL_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\$env:([A-Z][A-Z0-9_]{0,63})(\s*=\s*)(\"[^\"\r\n]*\"|'[^'\r\n]*'|[^\s;,\r\n]*)"#,
    )
    .expect("PowerShell assignment redaction regex must compile")
});

static UPPERCASE_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?-u:\b)([A-Z][A-Z0-9_]{0,63})(\s*=\s*)(\"[^\"\r\n]*\"|'[^'\r\n]*'|[^\s;,\r\n]*)"#,
    )
    .expect("uppercase assignment redaction regex must compile")
});

static WINDOWS_PROFILE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)[A-Za-z]:[\\/]+Users[\\/]+[^\\/\s\"]+"#)
        .expect("Windows profile redaction regex must compile")
});

static LINUX_HOME_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"/home/[^/\s\"]+"#).expect("Linux home redaction regex must compile")
});

static HOME_CANDIDATES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut candidates = Vec::new();
    for key in ["USERPROFILE", "HOME"] {
        if let Ok(candidate) = std::env::var(key)
            && !candidate.is_empty()
            && !candidates.contains(&candidate)
        {
            candidates.push(candidate);
        }
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.len()));
    candidates
});

/// Redact credentials from free-form logs and error messages.
pub fn redact_secrets(value: &str) -> String {
    let mut result = value.to_owned();
    for pattern in SECRET_PATTERNS.iter() {
        result = pattern.replace_all(&result, "[REDACTED]").into_owned();
    }

    result = URL_USERINFO
        .replace_all(&result, "$1[REDACTED]@")
        .into_owned();
    result = redact_assignments(&POWERSHELL_ASSIGNMENT, &result, true);
    redact_assignments(&UPPERCASE_ASSIGNMENT, &result, false)
}

fn redact_assignments(pattern: &Regex, value: &str, powershell: bool) -> String {
    pattern
        .replace_all(value, |captures: &Captures<'_>| {
            // Rust's regex engine intentionally has no lookahead. Inspecting
            // the captured value preserves JavaScript's `(?![=])` guard.
            if captures[3].starts_with('=') {
                return captures[0].to_owned();
            }
            if powershell {
                format!("$env:{}=[REDACTED]", &captures[1])
            } else {
                format!("{}=[REDACTED]", &captures[1])
            }
        })
        .into_owned()
}

/// Replace home-directory and profile paths with `~`.
pub fn redact_pii(value: &str) -> String {
    redact_pii_with_homes(value, &HOME_CANDIDATES)
}

fn redact_pii_with_homes(value: &str, home_candidates: &[String]) -> String {
    let mut result = value.to_owned();
    for candidate in home_candidates {
        if result.contains(candidate) {
            result = result.replace(candidate, "~");
        }
    }
    let result = WINDOWS_PROFILE_PATH.replace_all(&result, "~");
    LINUX_HOME_PATH.replace_all(&result, "~").into_owned()
}

/// Apply both PII and secret redaction before data leaves the main process.
pub fn redact_egress(value: &str) -> String {
    redact_secrets(&redact_pii(value))
}

/// Recursively redact every string in a JSON-shaped value.
pub fn redact_egress_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_egress(text)),
        Value::Array(items) => Value::Array(items.iter().map(redact_egress_value).collect()),
        Value::Object(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), redact_egress_value(item)))
                .collect(),
        ),
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
    }
}

/// Strip URL query values and fragments, retaining only redacted origin/path.
pub fn redact_url_query(value: &str) -> String {
    let Ok(mut url) = Url::parse(value) else {
        return redact_egress(value);
    };

    let mut seen = HashSet::new();
    let keys = url
        .query_pairs()
        .filter_map(|(key, _)| {
            let key = key.into_owned();
            seen.insert(key.clone()).then_some(key)
        })
        .collect::<Vec<_>>();
    {
        let mut query = url.query_pairs_mut();
        query.clear();
        for key in &keys {
            query.append_pair(key, "[REDACTED]");
        }
    }
    url.set_fragment(None);

    let origin_and_path = format!("{}{}", url.origin().ascii_serialization(), url.path());
    let safe_origin_and_path = redact_secrets(&redact_pii(&origin_and_path));
    match url.query() {
        Some(query) => format!("{safe_origin_and_path}?{query}"),
        None => safe_origin_and_path,
    }
}

/// Convert an error-like display value to an egress-safe message.
pub fn safe_error_message(error: impl Display) -> String {
    redact_egress(&error.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        redact_egress_value, redact_pii_with_homes, redact_secrets, redact_url_query,
        safe_error_message,
    };

    fn redaction_count(value: &str) -> usize {
        value.matches("[REDACTED]").count()
    }

    #[test]
    fn redacts_common_credentials_from_logs_and_errors() {
        let source = "sk-1234567890abcdefghijkl ghp_1234567890abcdefghijkl Bearer abcdefghijklmnop";
        let redacted = redact_secrets(source);

        assert!(!redacted.contains("1234567890abcdefghijkl"));
        assert_eq!(redaction_count(&redacted), 3);
        assert!(safe_error_message("auth_token=super-secret-value").contains("[REDACTED]"));
        assert!(
            !safe_error_message("ANTHROPIC_AUTH_TOKEN=super-secret-value")
                .contains("super-secret-value")
        );
        assert!(
            !safe_error_message("MY_CUSTOM_API_KEY=another-secret-value")
                .contains("another-secret-value")
        );
        assert!(
            !safe_error_message("profile {\"authToken\":\"opaque-token-Zx91QvLm7g2k\"} rejected")
                .contains("opaque-token-Zx91QvLm7g2k")
        );
        assert!(redact_secrets("authToken=orange-token-AA11BB22").contains("[REDACTED]"));
    }

    #[test]
    fn redacts_url_userinfo_without_rewriting_credential_free_urls() {
        assert_eq!(
            redact_secrets(
                "HTTP http://user:pass@proxy.example:8080 SOCKS socks5://u:p@proxy.example"
            ),
            "HTTP http://[REDACTED]@proxy.example:8080 SOCKS socks5://[REDACTED]@proxy.example"
        );
        assert_eq!(
            redact_secrets("http://proxy.example:8080 https://example.test/no-credentials"),
            "http://proxy.example:8080 https://example.test/no-credentials"
        );
    }

    #[test]
    fn preserves_non_credentials_and_redacts_uppercase_assignments() {
        assert_eq!(
            redact_secrets("my-file-name_status=healthy"),
            "my-file-name_status=healthy"
        );
        assert_eq!(
            redact_secrets("FOO=ordinary-private-value SHORT='x' $env:QUOTED=\"tiny\""),
            "FOO=[REDACTED] SHORT=[REDACTED] $env:QUOTED=[REDACTED]"
        );
        assert_eq!(redact_secrets("FOO==comparison"), "FOO==comparison");
        assert_eq!(
            redact_secrets("$ENV:mixed_case = 'secret'"),
            "$env:mixed_case=[REDACTED]"
        );
    }

    #[test]
    fn covers_the_remaining_secret_patterns() {
        let cases = [
            "gsk_123456789012345",
            "github_pat_12345678_ABCDEF",
            "bearer abcdefghijklmnop",
            "my-service_api-key: abcdefghijkl",
            "apiKey: short",
            "12345678:abcdefghijklmnopqrst",
            "AIza12345678901234567890",
        ];

        for case in cases {
            assert_eq!(redact_secrets(case), "[REDACTED]", "input: {case}");
        }
        // The generic credential pattern runs before the local-token pattern,
        // leaving the closing quote in the Electron implementation as well.
        assert_eq!(
            redact_secrets("ANTHROPIC_AUTH_TOKEN='ccr-local'"),
            "[REDACTED]'"
        );
    }

    #[test]
    fn redacts_home_aliases_and_windows_profile_aliases() {
        let homes = vec!["/home/long-user".to_owned(), "/home/u".to_owned()];
        assert_eq!(
            redact_pii_with_homes("/home/long-user/a /home/u/b", &homes),
            "~/a ~/b"
        );
        assert_eq!(
            redact_pii_with_homes("C:\\Users\\RUNNER~1\\file D:/Users/person/file", &[]),
            "~\\file ~/file"
        );
        assert_eq!(redact_pii_with_homes("/home/other/file", &[]), "~/file");
    }

    #[test]
    fn recursively_redacts_json_strings_without_changing_json_structure() {
        let input = json!({
            "value": "FOO=ordinary-private-value",
            "nested": ["/home/person/file", 42, true, null],
            "intact": "JSON syntax"
        });

        assert_eq!(
            redact_egress_value(&input),
            json!({
                "value": "FOO=[REDACTED]",
                "nested": ["~/file", 42, true, null],
                "intact": "JSON syntax"
            })
        );
    }

    #[test]
    fn strips_query_values_duplicate_keys_and_fragments() {
        assert_eq!(
            redact_url_query("https://a.example/x?api_key=secret123&q=hi#frag"),
            "https://a.example/x?api_key=%5BREDACTED%5D&q=%5BREDACTED%5D"
        );
        assert_eq!(
            redact_url_query("https://a.example/x?q=first&q=second"),
            "https://a.example/x?q=%5BREDACTED%5D"
        );
        assert_eq!(redact_url_query("not a url at all"), "not a url at all");
        assert_eq!(
            redact_url_query("https://user:password@a.example/home/person?q=secret"),
            "https://a.example~?q=%5BREDACTED%5D"
        );
    }
}
