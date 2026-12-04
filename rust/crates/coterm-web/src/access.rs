//! Cloudflare Access JWT and Tailscale Serve identity verification.
//!
//! Remote identity is an assertion about the browser/client. The per-server
//! loopback Agent API token gate lives in `server` and deliberately does not
//! reuse these verifiers.

use std::{
    collections::HashSet,
    fmt::{Display, Formatter},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{HeaderMap, Request},
};
use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header,
    jwk::{Jwk, JwkSet},
};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

const JWKS_CACHE_MAX_AGE: Duration = Duration::from_secs(60 * 60);
const JWKS_COOLDOWN: Duration = Duration::from_secs(30);
const JWKS_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq)]
pub struct AccessIdentity {
    pub email: String,
    /// Preserve all standard and provider-specific JWT claims exposed by jose.
    pub claims: Map<String, Value>,
}

impl AccessIdentity {
    pub fn new(email: impl Into<String>) -> Self {
        Self::from_claims(Map::from_iter([(
            "email".to_owned(),
            Value::String(email.into()),
        )]))
        .expect("an identity constructed from a non-empty email has an email claim")
    }

    fn from_claims(claims: Map<String, Value>) -> Result<Self, AccessError> {
        let Some(email) = claims
            .get("email")
            .and_then(Value::as_str)
            .filter(|email| !email.is_empty())
        else {
            return Err(AccessError::AuthenticationFailed);
        };
        Ok(Self {
            email: email.to_owned(),
            claims,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessError {
    AuthenticationRequired,
    AuthenticationFailed,
    TailscaleRequestRequired,
    TailscaleLoopbackRequired,
    TailscaleLoginRequired,
    TailscaleLoginNotAllowed,
}

impl Display for AccessError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::AuthenticationRequired => "Access authentication required.",
            Self::AuthenticationFailed => "Access authentication failed.",
            Self::TailscaleRequestRequired => "Tailscale authentication requires the request.",
            Self::TailscaleLoopbackRequired => {
                "Tailscale authentication requires a loopback source."
            }
            Self::TailscaleLoginRequired => "Missing Tailscale user login.",
            Self::TailscaleLoginNotAllowed => "Tailscale user login not allowed.",
        })
    }
}

impl std::error::Error for AccessError {}

/// The only request-local inputs used by identity verifiers. Owning these
/// values avoids tying provider futures to the non-Sync streaming HTTP body.
#[derive(Clone, Debug)]
pub struct AccessRequest {
    pub headers: HeaderMap,
    pub remote_addr: Option<IpAddr>,
}

impl AccessRequest {
    pub fn from_http(request: &Request<Body>) -> Self {
        Self {
            headers: request.headers().clone(),
            remote_addr: request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|address| address.ip()),
        }
    }
}

#[async_trait]
pub trait AccessVerifier: Send + Sync + 'static {
    async fn verify(
        &self,
        assertion: Option<&str>,
        request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError>;
}

/// Resolve verification keys locally (tests) or through the provider's bounded,
/// cached remote JWKS endpoint. Key-selection and decoding failures never expose
/// JWT contents or network errors to the client.
#[async_trait]
pub trait JwkKeySet: Send + Sync + 'static {
    async fn decoding_key(&self, kid: Option<&str>) -> Option<DecodingKey>;
}

pub struct LocalJwkKeySet {
    keys: JwkSet,
}

impl LocalJwkKeySet {
    pub fn new(keys: JwkSet) -> Self {
        Self { keys }
    }
}

#[async_trait]
impl JwkKeySet for LocalJwkKeySet {
    async fn decoding_key(&self, kid: Option<&str>) -> Option<DecodingKey> {
        select_jwk(&self.keys, kid).and_then(decoding_key)
    }
}

struct CachedJwks {
    keys: Option<JwkSet>,
    /// jose starts cooldown only after a successful fetch, not a transient
    /// network or parse failure.
    fetched_at: Option<Instant>,
}

pub struct RemoteJwkKeySet {
    url: String,
    client: reqwest::Client,
    cache: Mutex<CachedJwks>,
}

impl RemoteJwkKeySet {
    pub fn new(url: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(JWKS_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("default bounded JWKS HTTP client configuration");
        Self {
            url,
            client,
            cache: Mutex::new(CachedJwks {
                keys: None,
                fetched_at: None,
            }),
        }
    }

    async fn fetch(&self) -> Option<JwkSet> {
        self.client
            .get(&self.url)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json::<JwkSet>()
            .await
            .ok()
    }
}

#[async_trait]
impl JwkKeySet for RemoteJwkKeySet {
    async fn decoding_key(&self, kid: Option<&str>) -> Option<DecodingKey> {
        // Serialize refresh attempts so a burst of tokens with an unknown kid
        // cannot stampede Cloudflare. This lock is intentionally not held by
        // fresh-cache lookups, the overwhelmingly common request path.
        let mut cache = self.cache.lock().await;
        let now = Instant::now();
        if cache
            .fetched_at
            .is_some_and(|fetched| now.duration_since(fetched) < JWKS_CACHE_MAX_AGE)
            && let Some(key) = cache
                .keys
                .as_ref()
                .and_then(|keys| select_jwk(keys, kid))
                .and_then(decoding_key)
        {
            return Some(key);
        }
        if cache
            .fetched_at
            .is_some_and(|fetched| now.duration_since(fetched) < JWKS_COOLDOWN)
        {
            return None;
        }
        // A failed fetch leaves fetched_at untouched, so the next request can
        // recover immediately instead of inheriting a 30-second outage.
        let fetched = self.fetch().await?;
        cache.keys = Some(fetched);
        cache.fetched_at = Some(Instant::now());
        cache
            .keys
            .as_ref()
            .and_then(|keys| select_jwk(keys, kid))
            .and_then(decoding_key)
    }
}

pub struct JwtAccessVerifier {
    issuer: String,
    audience: String,
    key_set: Arc<dyn JwkKeySet>,
}

impl JwtAccessVerifier {
    pub fn new(issuer: String, audience: String, key_set: Arc<dyn JwkKeySet>) -> Self {
        Self {
            issuer,
            audience,
            key_set,
        }
    }
}

#[async_trait]
impl AccessVerifier for JwtAccessVerifier {
    async fn verify(
        &self,
        assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        let assertion = assertion.filter(|assertion| !assertion.is_empty());
        let Some(assertion) = assertion else {
            return Err(AccessError::AuthenticationRequired);
        };
        self.verify_assertion(assertion)
            .await
            .map_err(|()| AccessError::AuthenticationFailed)
    }
}

impl JwtAccessVerifier {
    async fn verify_assertion(&self, assertion: &str) -> Result<AccessIdentity, ()> {
        let header = decode_header(assertion).map_err(|_| ())?;
        let key = self
            .key_set
            .decoding_key(header.kid.as_deref())
            .await
            .ok_or(())?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.algorithms = vec![Algorithm::RS256];
        validation.leeway = 0;
        // Temporal rules are checked explicitly below so wrong JSON types and
        // the exp == now boundary follow jose rather than jsonwebtoken defaults.
        validation.validate_exp = false;
        validation.validate_nbf = false;
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.audience]);
        // jose validates exp/nbf/aud/iss when applicable. exp is optional, but
        // supplying issuer/audience options requires those two claims.
        validation.required_spec_claims = HashSet::from(["iss".to_owned(), "aud".to_owned()]);
        let token = decode::<Value>(assertion, &key, &validation).map_err(|_| ())?;
        let claims = token.claims.as_object().cloned().ok_or(())?;
        if claims.get("iss") != Some(&Value::String(self.issuer.clone())) {
            return Err(());
        }
        let valid_audience = match claims.get("aud") {
            Some(Value::String(audience)) => audience == &self.audience,
            Some(Value::Array(audiences)) => {
                audiences.iter().all(Value::is_string)
                    && audiences
                        .iter()
                        .any(|audience| audience.as_str() == Some(&self.audience))
            }
            _ => false,
        };
        if !valid_audience {
            return Err(());
        }
        validate_temporal_claims(&claims)?;
        AccessIdentity::from_claims(claims).map_err(|_| ())
    }
}

fn validate_temporal_claims(claims: &Map<String, Value>) -> Result<(), ()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64().floor())
        .unwrap_or(0.0);
    for (name, value) in [("exp", claims.get("exp")), ("nbf", claims.get("nbf"))] {
        let Some(value) = value else {
            continue;
        };
        let Value::Number(number) = value else {
            return Err(());
        };
        // JSON.parse turns overflowing numeric literals into infinities; they
        // are still numbers. Parsing the JSON lexical form preserves that rule.
        let timestamp = number.to_string().parse::<f64>().map_err(|_| ())?;
        if (name == "exp" && timestamp <= now) || (name == "nbf" && timestamp > now) {
            return Err(());
        }
    }
    Ok(())
}

pub fn cloudflare_access_verifier(team_domain: &str, audience: &str) -> Arc<dyn AccessVerifier> {
    let issuer = format!("https://{team_domain}");
    let key_set = Arc::new(RemoteJwkKeySet::new(format!(
        "{issuer}/cdn-cgi/access/certs"
    )));
    Arc::new(JwtAccessVerifier::new(issuer, audience.to_owned(), key_set))
}

pub struct TailscaleAccessVerifier {
    allowed_login: Option<String>,
}

impl TailscaleAccessVerifier {
    pub fn new(allowed_login: Option<String>) -> Self {
        Self { allowed_login }
    }
}

#[async_trait]
impl AccessVerifier for TailscaleAccessVerifier {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        let Some(remote) = request.remote_addr else {
            return Err(AccessError::TailscaleLoopbackRequired);
        };
        if !is_exact_loopback(remote) {
            return Err(AccessError::TailscaleLoopbackRequired);
        }
        let login = request
            .headers
            .get("tailscale-user-login")
            .and_then(|value| value.to_str().ok())
            .filter(|login| !login.is_empty())
            .ok_or(AccessError::TailscaleLoginRequired)?;
        if self
            .allowed_login
            .as_deref()
            .is_some_and(|allowed| allowed != login)
        {
            return Err(AccessError::TailscaleLoginNotAllowed);
        }
        Ok(AccessIdentity::new(login))
    }
}

fn is_exact_loopback(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address == std::net::Ipv4Addr::LOCALHOST,
        IpAddr::V6(address) => {
            address == std::net::Ipv6Addr::LOCALHOST
                || address.to_ipv4_mapped() == Some(std::net::Ipv4Addr::LOCALHOST)
        }
    }
}

fn select_jwk<'a>(keys: &'a JwkSet, kid: Option<&str>) -> Option<&'a Jwk> {
    // jose never iterates through same-kid alternatives: zero or multiple
    // matching signing keys is a verification failure, not a reason to use the
    // first entry that happens to appear in the JWKS document.
    let mut candidates = keys.keys.iter().filter(|key| {
        kid.is_none_or(|kid| key.common.key_id.as_deref() == Some(kid)) && rsa_signing_key(key)
    });
    let only = candidates.next()?;
    if candidates.next().is_none() {
        Some(only)
    } else {
        None
    }
}

fn rsa_signing_key(key: &Jwk) -> bool {
    let algorithm_ok = key
        .common
        .key_algorithm
        .is_none_or(|algorithm| algorithm == jsonwebtoken::jwk::KeyAlgorithm::RS256);
    let use_ok = key
        .common
        .public_key_use
        .as_ref()
        .is_none_or(|usage| *usage == jsonwebtoken::jwk::PublicKeyUse::Signature);
    let operations_ok =
        key.common.key_operations.as_ref().is_none_or(|operations| {
            operations.contains(&jsonwebtoken::jwk::KeyOperations::Verify)
        });
    algorithm_ok
        && use_ok
        && operations_ok
        && matches!(
            key.algorithm,
            jsonwebtoken::jwk::AlgorithmParameters::RSA(_)
        )
}

fn decoding_key(key: &Jwk) -> Option<DecodingKey> {
    DecodingKey::from_jwk(key).ok()
}

#[cfg(test)]
mod tests {
    use super::{cloudflare_access_verifier, is_exact_loopback};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn cloudflare_url_and_loopback_rules_match_electron() {
        let verifier = cloudflare_access_verifier("example.team", "audience");
        // Constructing is side-effect free: no JWKS request occurs until a JWT
        // is actually verified.
        drop(verifier);
        assert!(is_exact_loopback(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!is_exact_loopback(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))));
        assert!(is_exact_loopback(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_exact_loopback(IpAddr::V6(
            Ipv4Addr::LOCALHOST.to_ipv6_mapped()
        )));
    }
}
