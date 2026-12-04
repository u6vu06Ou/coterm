use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;

static SECRET_ENVIRONMENT_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|_)(?:TOKEN|API_KEY|AUTH_TOKEN|ACCESS_TOKEN|REFRESH_TOKEN|SECRET|PASSWORD|PASSWD|PRIVATE_KEY|CLIENT_SECRET|ACCESS_KEY)(?:$|_)",
    )
    .expect("secret environment key regex must compile")
});

// A trailing reference/count suffix does not make the variable itself secret.
static NON_SECRET_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:COUNT|PATH|DIR|SALT|ALIAS|URL)$")
        .expect("non-secret environment suffix regex must compile")
});

/// Remove credential-shaped variables before spawning a child process.
///
/// Keys ending in a derived/non-secret suffix are retained, matching the
/// Electron implementation (for example `TOKEN_COUNT` and `PASSWORD_HASH_SALT`).
pub fn sanitized_child_environment<I, K, V>(source: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    source
        .into_iter()
        .filter(|(key, _)| {
            let key = key.as_ref();
            !(SECRET_ENVIRONMENT_KEY.is_match(key) && !NON_SECRET_SUFFIX.is_match(key))
        })
        .map(|(key, value)| (key.as_ref().to_owned(), value.as_ref().to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::sanitized_child_environment;

    #[test]
    fn strips_credential_shaped_variables() {
        let source = HashMap::from([
            ("PATH", "C:\\Windows"),
            ("SESSIONNAME", "Console"),
            ("GITHUB_TOKEN", "secret"),
            ("OPENAI_API_KEY", "secret"),
            ("ANTHROPIC_AUTH_TOKEN", "secret"),
        ]);

        let sanitized = sanitized_child_environment(&source);

        assert_eq!(sanitized.len(), 2);
        assert_eq!(
            sanitized.get("PATH").map(String::as_str),
            Some("C:\\Windows")
        );
        assert_eq!(
            sanitized.get("SESSIONNAME").map(String::as_str),
            Some("Console")
        );
    }

    #[test]
    fn strips_each_supported_secret_key_shape_case_insensitively() {
        let source = [
            "TOKEN",
            "MY_TOKEN",
            "my_token_value",
            "API_KEY",
            "AUTH_TOKEN",
            "ACCESS_TOKEN",
            "REFRESH_TOKEN",
            "CLIENT_SECRET",
            "PASSWORD",
            "PASSWD",
            "PRIVATE_KEY",
            "ACCESS_KEY",
        ]
        .into_iter()
        .map(|key| (key, "do-not-forward"))
        .collect::<Vec<_>>();

        assert!(sanitized_child_environment(source).is_empty());
    }

    #[test]
    fn keeps_ordinary_and_derived_reference_variables() {
        let source = [
            ("PATH", "/bin"),
            ("SESSIONNAME", "Console"),
            ("TOKEN_COUNT", "12"),
            ("TOKEN_PATH", "/run/token"),
            ("TOKEN_DIR", "/run"),
            ("PASSWORD_HASH_SALT", "not-a-password"),
            ("TOKEN_ALIAS", "development"),
            ("TOKEN_URL", "https://example.invalid"),
            ("MONKEY", "ordinary"),
        ];

        assert_eq!(sanitized_child_environment(source).len(), 9);
    }
}
