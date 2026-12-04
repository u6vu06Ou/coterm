use std::{collections::BTreeSet, net::IpAddr, sync::LazyLock};

use regex::Regex;
use url::Url;

use crate::BrowserServiceError;

static PROFILE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$").unwrap());
static SENSITIVE_FILL_TARGET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)password|passcode|secret|mfa|verification").unwrap());

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BrowserNetworkPolicy {
    pub allow_private_network: bool,
    pub allow_hosts: BTreeSet<String>,
}

pub type BrowserRiskLevel = u8;

pub fn parse_allowed_hosts(value: Option<&str>) -> BTreeSet<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn normalize_host(hostname: &str) -> String {
    hostname
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_lowercase()
}

fn host_allowed(url: &Url, options: &BrowserNetworkPolicy) -> bool {
    if options.allow_private_network {
        return true;
    }
    let Some(host) = url.host_str().map(normalize_host) else {
        return false;
    };
    options.allow_hosts.contains(&host)
        || url
            .port()
            .is_some_and(|port| options.allow_hosts.contains(&format!("{host}:{port}")))
}

pub fn validate_browser_url(
    value: &str,
    options: &BrowserNetworkPolicy,
) -> Result<Url, BrowserServiceError> {
    let url = Url::parse(value)
        .map_err(|_| BrowserServiceError::policy_denied("Browser URL is invalid."))?;
    match url.scheme().to_ascii_lowercase().as_str() {
        "file" | "javascript" | "data" | "vbscript" => {
            return Err(BrowserServiceError::policy_denied(
                "This URL scheme is blocked.",
            ));
        }
        "http" | "https" | "about" => {}
        _ => {
            return Err(BrowserServiceError::policy_denied(
                "Only HTTP(S) browser URLs are allowed.",
            ));
        }
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(BrowserServiceError::policy_denied(
            "Browser URLs may not contain credentials.",
        ));
    }
    if !host_allowed(&url, options) && url.host_str().is_some_and(is_private_hostname) {
        return Err(BrowserServiceError::policy_denied(
            "Private-network browser navigation is disabled by policy.",
        ));
    }
    Ok(url)
}

/// DNS answers are checked on every navigation and every redirect. A failed
/// lookup fails closed; no renderer or sidecar may bypass this validation.
pub async fn validate_browser_request_url(
    value: &str,
    options: &BrowserNetworkPolicy,
) -> Result<Url, BrowserServiceError> {
    let url = validate_browser_url(value, options)?;
    if host_allowed(&url, options) || !matches!(url.scheme(), "http" | "https") {
        return Ok(url);
    }
    let Some(host) = url.host_str() else {
        return Ok(url);
    };
    if is_private_hostname(host) {
        return Ok(url);
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let addresses = tokio::net::lookup_host((normalize_host(host), port))
        .await
        .map_err(|_| {
            BrowserServiceError::policy_denied("Browser hostname could not be verified.")
        })?;
    let mut saw_address = false;
    for address in addresses {
        saw_address = true;
        if is_private_hostname(&address.ip().to_string()) {
            return Err(BrowserServiceError::policy_denied(
                "Browser navigation resolved to a private network.",
            ));
        }
    }
    if !saw_address {
        return Err(BrowserServiceError::policy_denied(
            "Browser hostname could not be verified.",
        ));
    }
    Ok(url)
}

pub fn is_private_hostname(hostname: &str) -> bool {
    let host = normalize_host(hostname);
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return true;
    }
    let Ok(address) = host.parse::<IpAddr>() else {
        return false;
    };
    match address {
        IpAddr::V4(ip) => {
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]))
        }
        IpAddr::V6(ip) => {
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.to_ipv4_mapped().is_some_and(|mapped| {
                    mapped.is_unspecified()
                        || mapped.is_loopback()
                        || mapped.is_private()
                        || mapped.is_link_local()
                        || (mapped.octets()[0] == 100 && (64..=127).contains(&mapped.octets()[1]))
                })
        }
    }
}

pub fn validate_profile_id(profile_id: &str) -> Result<&str, BrowserServiceError> {
    if !PROFILE_ID.is_match(profile_id) {
        return Err(BrowserServiceError::policy_denied(
            "Browser profile ID is invalid.",
        ));
    }
    Ok(profile_id)
}

pub fn browser_risk(action: &str, target: Option<(&str, &str)>) -> BrowserRiskLevel {
    if [
        "snapshot",
        "screenshot",
        "extract",
        "list",
        "search_index",
        "wait",
    ]
    .contains(&action)
    {
        return 0;
    }
    if [
        "upload",
        "download",
        "submit",
        "login",
        "clipboard",
        "permission",
    ]
    .contains(&action)
    {
        return 2;
    }
    if action == "fill" {
        let (role, name) = target.unwrap_or_default();
        if SENSITIVE_FILL_TARGET.is_match(&format!("{role} {name}")) {
            return 3;
        }
    }
    if action == "evaluate" {
        return 3;
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allows(value: &str) -> bool {
        validate_browser_url(value, &BrowserNetworkPolicy::default()).is_ok()
    }

    #[test]
    fn url_policy_blocks_private_networks_credentials_and_active_schemes() {
        assert!(allows("https://example.com/path"));
        for value in [
            "http://127.0.0.1:3000",
            "http://169.254.169.254/latest/meta-data",
            "http://100.64.0.1:8188",
            "http://100.127.255.254/",
            "http://[::1]/",
            "file:///C:/secret.txt",
            "javascript:alert(1)",
            "https://user:pass@example.com",
        ] {
            assert!(!allows(value), "unexpectedly allowed {value}");
        }
        assert!(allows("http://100.128.0.1/"));
        assert!(allows("about:blank"));
        assert!(is_private_hostname("::ffff:0.0.0.0"));
        assert_eq!(
            validate_browser_url("http://127.0.0.1/", &BrowserNetworkPolicy::default())
                .unwrap_err()
                .code,
            crate::BrowserActionErrorCode::PolicyDenied
        );
    }

    #[test]
    fn host_allowlist_can_open_exactly_one_loopback_port() {
        let mut policy = BrowserNetworkPolicy {
            allow_hosts: parse_allowed_hosts(Some("100.64.0.1, EXAMPLE.local, 127.0.0.1:43127")),
            ..BrowserNetworkPolicy::default()
        };
        for value in [
            "http://100.64.0.1:8188",
            "http://example.local/",
            "http://127.0.0.1:43127/artifact-preview/t/i.html",
        ] {
            assert!(validate_browser_url(value, &policy).is_ok(), "{value}");
        }
        for value in [
            "http://100.64.0.2/",
            "http://127.0.0.1:8787/v1/messages",
            "http://127.0.0.1/",
        ] {
            assert!(validate_browser_url(value, &policy).is_err(), "{value}");
        }
        policy.allow_private_network = true;
        assert!(validate_browser_url("http://127.0.0.1/", &policy).is_ok());
    }

    #[test]
    fn validates_profile_and_risk_without_target_leaks() {
        assert_eq!(validate_profile_id("default_1").unwrap(), "default_1");
        for invalid in ["", "../escape", "-leading", &"a".repeat(65)] {
            assert!(validate_profile_id(invalid).is_err());
        }
        assert_eq!(browser_risk("snapshot", None), 0);
        assert_eq!(browser_risk("upload", None), 2);
        assert_eq!(browser_risk("evaluate", None), 3);
        assert_eq!(browser_risk("fill", Some(("textbox", "Password"))), 3);
        assert_eq!(browser_risk("click", None), 1);
    }

    #[tokio::test]
    async fn request_policy_short_circuits_explicit_allowlist_without_dns() {
        let policy = BrowserNetworkPolicy {
            allow_hosts: parse_allowed_hosts(Some("127.0.0.1:43127")),
            ..BrowserNetworkPolicy::default()
        };
        let url = validate_browser_request_url("http://127.0.0.1:43127/x", &policy)
            .await
            .unwrap();
        assert_eq!(url.port(), Some(43127));
        let error = validate_browser_request_url("http://does-not-exist.invalid/", &policy)
            .await
            .unwrap_err();
        assert_eq!(error.code, crate::BrowserActionErrorCode::PolicyDenied);
    }
}
