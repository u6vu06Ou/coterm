//! Remote web-server configuration with Electron-compatible environment rules.

use std::path::Path;

use serde_json::{Map, Value};
use thiserror::Error;

pub const DEFAULT_WEB_PORT: u16 = 43_127;
pub const MIN_WEB_PORT: u32 = 20_000;
pub const MAX_WEB_PORT: u32 = 49_151;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WebEnvironment {
    pub team_domain: Option<String>,
    pub audience: Option<String>,
    pub port: Option<String>,
    pub origin: Option<String>,
    pub auth_mode: Option<String>,
    pub allowed_login: Option<String>,
    pub allowed_hosts: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Authentication {
    Cloudflare {
        team_domain: String,
        audience: String,
    },
    Tailscale {
        allowed_login: Option<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebConfig {
    pub origin: String,
    pub port: u16,
    pub allowed_hosts: Vec<String>,
    pub remote_roots: Vec<String>,
    authentication: Authentication,
}

impl WebConfig {
    pub fn auth_mode(&self) -> &'static str {
        match self.authentication {
            Authentication::Cloudflare { .. } => "cloudflare",
            Authentication::Tailscale { .. } => "tailscale",
        }
    }

    pub fn team_domain(&self) -> Option<&str> {
        match &self.authentication {
            Authentication::Cloudflare { team_domain, .. } => Some(team_domain),
            Authentication::Tailscale { .. } => None,
        }
    }

    pub fn audience(&self) -> Option<&str> {
        match &self.authentication {
            Authentication::Cloudflare { audience, .. } => Some(audience),
            Authentication::Tailscale { .. } => None,
        }
    }

    pub fn allowed_login(&self) -> Option<&str> {
        match &self.authentication {
            Authentication::Tailscale { allowed_login } => allowed_login.as_deref(),
            Authentication::Cloudflare { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum WebConfigError {
    #[error("Invalid Coterm web port.")]
    InvalidPort,
}

pub fn read_web_config(
    environment: &WebEnvironment,
    default_port: u16,
) -> Result<Option<WebConfig>, WebConfigError> {
    // The original parses the port before deciding whether remote access is enabled.
    let port = parse_port(environment.port.as_deref(), default_port)?;
    let origin = non_empty_trimmed(environment.origin.as_deref()).unwrap_or("self");
    let allowed_hosts = parse_allowed_hosts(environment.allowed_hosts.as_deref());
    let common = |authentication| WebConfig {
        origin: origin.to_owned(),
        port,
        allowed_hosts,
        remote_roots: Vec::new(),
        authentication,
    };

    if environment
        .auth_mode
        .as_deref()
        .map(str::trim)
        .is_some_and(|mode| mode.eq_ignore_ascii_case("tailscale"))
    {
        return Ok(Some(common(Authentication::Tailscale {
            allowed_login: non_empty_trimmed(environment.allowed_login.as_deref())
                .map(str::to_owned),
        })));
    }

    let Some(team_domain) = non_empty_trimmed(environment.team_domain.as_deref()) else {
        return Ok(None);
    };
    let Some(audience) = non_empty_trimmed(environment.audience.as_deref()) else {
        return Ok(None);
    };
    Ok(Some(common(Authentication::Cloudflare {
        team_domain: team_domain.to_owned(),
        audience: audience.to_owned(),
    })))
}

/// Read the user-managed remote-access JSON file. Every read/parse/config error
/// intentionally disables remote access, just like the Electron startup path.
pub async fn read_stored_web_config(
    path: impl AsRef<Path>,
    environment: &WebEnvironment,
    default_port: u16,
) -> Option<WebConfig> {
    let source = tokio::fs::read_to_string(path).await.ok()?;
    let value: Value = serde_json::from_str(&source).ok()?;
    if value.is_null() {
        return None;
    }

    let mut stored = WebEnvironment {
        port: Some(default_port.to_string()),
        ..WebEnvironment::default()
    };
    if let Some(object) = value.as_object() {
        stored.team_domain = string_field(object, "teamDomain").map(str::to_owned);
        stored.audience = string_field(object, "audience").map(str::to_owned);
        stored.auth_mode = string_field(object, "authMode").map(str::to_owned);
        stored.origin = string_field(object, "allowedOrigin").map(str::to_owned);
        stored.allowed_login = string_field(object, "allowedLogin").map(str::to_owned);
        stored.allowed_hosts = non_empty_array(object, "allowedHosts").map(|items| items.join(";"));
    }
    let mut overlays = stored.clone();
    overlay(&mut overlays, environment);
    let mut config = read_web_config(&overlays, default_port).ok()??;
    config.remote_roots = if let Some(object) = value.as_object() {
        non_empty_array(object, "remoteRoots").unwrap_or_default()
    } else {
        Vec::new()
    };
    Some(config)
}

fn overlay(target: &mut WebEnvironment, source: &WebEnvironment) {
    macro_rules! replace {
        ($($field:ident),+ $(,)?) => {
            $(if source.$field.is_some() {
                target.$field.clone_from(&source.$field);
            })+
        };
    }
    replace!(
        team_domain,
        audience,
        port,
        origin,
        auth_mode,
        allowed_login,
        allowed_hosts
    );
}

fn string_field<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

fn non_empty_array(object: &Map<String, Value>, key: &str) -> Option<Vec<String>> {
    object.get(key).and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

fn parse_allowed_hosts(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split([',', ';'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

fn parse_port(raw: Option<&str>, default_port: u16) -> Result<u16, WebConfigError> {
    let number = match raw {
        None | Some("") => f64::from(default_port),
        Some(raw) => javascript_number(raw).ok_or(WebConfigError::InvalidPort)?,
    };
    if !number.is_finite()
        || number.fract() != 0.0
        || !(f64::from(MIN_WEB_PORT)..=f64::from(MAX_WEB_PORT)).contains(&number)
    {
        return Err(WebConfigError::InvalidPort);
    }
    Ok(number as u16)
}

/// Cover the numeric string forms accepted by JavaScript's `Number()` that can
/// result in an integer port, including decimal exponents and radix prefixes.
fn javascript_number(raw: &str) -> Option<f64> {
    let value = raw.trim();
    if value.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(digits) = value.strip_prefix(prefix) {
            return u128::from_str_radix(digits, radix)
                .ok()
                .map(|number| number as f64);
        }
    }
    value.parse::<f64>().ok()
}
