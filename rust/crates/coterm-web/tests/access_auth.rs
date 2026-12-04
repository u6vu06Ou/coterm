use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use axum::{
    Json, Router,
    body::Body,
    extract::ConnectInfo,
    http::{HeaderMap, Request, StatusCode, header},
    response::{IntoResponse, Redirect},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use coterm_core::artifact_previews::ArtifactPreviewStore;
use coterm_web::{
    access::{
        AccessError, AccessIdentity, AccessRequest, AccessVerifier, JwtAccessVerifier,
        LocalJwkKeySet, RemoteJwkKeySet, TailscaleAccessVerifier,
    },
    server::{
        WebOperationError, WebOperationOutcome, WebOperations, WebServerOptions, start_web_server,
        web_router,
    },
};
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode, jwk::JwkSet};
use rsa::{
    RsaPrivateKey, RsaPublicKey,
    pkcs8::{EncodePrivateKey, LineEnding},
    traits::PublicKeyParts,
};
use serde_json::{Value, json};
use tower::ServiceExt;

const ISSUER: &str = "https://example.cloudflareaccess.com";
const AUDIENCE: &str = "coterm-audience";

struct TestKeys {
    private: RsaPrivateKey,
    jwks: JwkSet,
}

fn generate_keys(kid: &str) -> TestKeys {
    let private = RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).unwrap();
    let public = RsaPublicKey::from(&private);
    let jwks = serde_json::from_value(json!({
        "keys": [{
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": kid,
            "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
            "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
        }]
    }))
    .unwrap();
    TestKeys { private, jwks }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn token(
    keys: &TestKeys,
    issuer: &str,
    audience: &str,
    expires_at: i64,
    email: Option<&str>,
) -> String {
    let mut claims: HashMap<String, Value> = HashMap::from_iter([
        ("iss".to_owned(), json!(issuer)),
        ("aud".to_owned(), json!(audience)),
        ("iat".to_owned(), json!(now())),
        ("exp".to_owned(), json!(expires_at)),
        ("custom".to_owned(), json!({"preserved":true})),
    ]);
    if let Some(email) = email {
        claims.insert("email".to_owned(), json!(email));
    }
    signed_claims(keys, &claims)
}

fn signed_claims<T: serde::Serialize>(keys: &TestKeys, claims: &T) -> String {
    let private = keys.private.to_pkcs8_pem(LineEnding::LF).unwrap();
    encode(
        &Header {
            alg: Algorithm::RS256,
            kid: Some("test-key".to_owned()),
            ..Header::default()
        },
        claims,
        &EncodingKey::from_rsa_pem(private.as_bytes()).unwrap(),
    )
    .unwrap()
}

fn local_verifier(keys: &TestKeys) -> JwtAccessVerifier {
    JwtAccessVerifier::new(
        ISSUER.to_owned(),
        AUDIENCE.to_owned(),
        Arc::new(LocalJwkKeySet::new(keys.jwks.clone())),
    )
}

fn request() -> AccessRequest {
    AccessRequest {
        headers: HeaderMap::new(),
        remote_addr: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
    }
}

fn scoped_access_request(remote: IpAddr, login: Option<&str>) -> AccessRequest {
    let request = scoped_request(remote, login);
    AccessRequest::from_http(&request)
}

#[tokio::test]
async fn access_auth_cloudflare_jwt_validates_claims_signature_and_email() {
    let keys = generate_keys("test-key");
    let verifier = local_verifier(&keys);
    let valid = token(
        &keys,
        ISSUER,
        AUDIENCE,
        now() as i64 + 300,
        Some("owner@example.com"),
    );
    let identity = verifier.verify(Some(&valid), &request()).await.unwrap();
    assert_eq!(identity.email, "owner@example.com");
    assert_eq!(identity.claims["custom"], json!({"preserved":true}));
    assert_eq!(
        verifier.verify(None, &request()).await.unwrap_err(),
        AccessError::AuthenticationRequired
    );
    assert_eq!(
        verifier.verify(Some(""), &request()).await.unwrap_err(),
        AccessError::AuthenticationRequired
    );

    let expired = token(
        &keys,
        ISSUER,
        AUDIENCE,
        now() as i64 - 1,
        Some("owner@example.com"),
    );
    let wrong_issuer = token(
        &keys,
        "https://attacker.invalid",
        AUDIENCE,
        now() as i64 + 300,
        Some("owner@example.com"),
    );
    let wrong_audience = token(
        &keys,
        ISSUER,
        "other-app",
        now() as i64 + 300,
        Some("owner@example.com"),
    );
    let missing_email = token(&keys, ISSUER, AUDIENCE, now() as i64 + 300, None);
    let missing_issuer = signed_claims(
        &keys,
        &json!({"aud":AUDIENCE,"exp":now()+300,"email":"owner@example.com"}),
    );
    let array_issuer = signed_claims(
        &keys,
        &json!({"iss":[ISSUER],"aud":AUDIENCE,"exp":now()+300,"email":"owner@example.com"}),
    );
    let missing_audience = signed_claims(
        &keys,
        &json!({"iss":ISSUER,"exp":now()+300,"email":"owner@example.com"}),
    );
    let mixed_audience = signed_claims(
        &keys,
        &json!({"iss":ISSUER,"aud":[AUDIENCE,7],"exp":now()+300,"email":"owner@example.com"}),
    );
    let string_exp = signed_claims(
        &keys,
        &json!({"iss":ISSUER,"aud":AUDIENCE,"exp":"1000000000","email":"owner@example.com"}),
    );
    let string_nbf = signed_claims(
        &keys,
        &json!({"iss":ISSUER,"aud":AUDIENCE,"nbf":"1000000000","email":"owner@example.com"}),
    );
    let future_nbf = signed_claims(
        &keys,
        &json!({"iss":ISSUER,"aud":AUDIENCE,"nbf":now()+300,"email":"owner@example.com"}),
    );
    let exp_now = signed_claims(
        &keys,
        &json!({"iss":ISSUER,"aud":AUDIENCE,"exp":now(),"email":"owner@example.com"}),
    );
    for invalid in [
        expired,
        wrong_issuer,
        wrong_audience,
        missing_email,
        missing_issuer,
        array_issuer,
        missing_audience,
        mixed_audience,
        string_exp,
        string_nbf,
        future_nbf,
        exp_now,
    ] {
        assert_eq!(
            verifier
                .verify(Some(&invalid), &request())
                .await
                .unwrap_err(),
            AccessError::AuthenticationFailed
        );
    }

    let missing_exp = signed_claims(
        &keys,
        &json!({"iss":ISSUER,"aud":["other-app",AUDIENCE],"email":"owner@example.com"}),
    );
    assert!(
        verifier
            .verify(Some(&missing_exp), &request())
            .await
            .is_ok()
    );

    let forged = generate_keys("test-key");
    let forged_token = token(
        &forged,
        ISSUER,
        AUDIENCE,
        now() as i64 + 300,
        Some("attacker@example.com"),
    );
    assert_eq!(
        verifier
            .verify(Some(&forged_token), &request())
            .await
            .unwrap_err(),
        AccessError::AuthenticationFailed
    );
}

#[tokio::test]
async fn access_auth_jwks_rejects_ambiguous_or_non_verify_keys() {
    let keys = generate_keys("test-key");
    let assertion = token(
        &keys,
        ISSUER,
        AUDIENCE,
        now() as i64 + 300,
        Some("owner@example.com"),
    );
    let original = serde_json::to_value(&keys.jwks).unwrap();
    let mut duplicate = original.clone();
    duplicate["keys"]
        .as_array_mut()
        .unwrap()
        .push(original["keys"][0].clone());
    let mut encrypt_only = original.clone();
    encrypt_only["keys"][0]["key_ops"] = json!(["encrypt"]);

    for invalid in [duplicate, encrypt_only] {
        let verifier = JwtAccessVerifier::new(
            ISSUER.to_owned(),
            AUDIENCE.to_owned(),
            Arc::new(LocalJwkKeySet::new(
                serde_json::from_value(invalid).unwrap(),
            )),
        );
        assert_eq!(
            verifier
                .verify(Some(&assertion), &request())
                .await
                .unwrap_err(),
            AccessError::AuthenticationFailed
        );
    }

    let mut verify_only = original;
    verify_only["keys"][0]["key_ops"] = json!(["verify"]);
    let verifier = JwtAccessVerifier::new(
        ISSUER.to_owned(),
        AUDIENCE.to_owned(),
        Arc::new(LocalJwkKeySet::new(
            serde_json::from_value(verify_only).unwrap(),
        )),
    );
    assert!(verifier.verify(Some(&assertion), &request()).await.is_ok());
}

fn scoped_request(remote: IpAddr, login: Option<&str>) -> Request<Body> {
    let mut request = Request::get("/").body(Body::empty()).unwrap();
    if let Some(login) = login {
        request
            .headers_mut()
            .insert("tailscale-user-login", login.parse().unwrap());
    }
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(remote, 18_081)));
    request
}

#[tokio::test]
async fn access_auth_tailscale_requires_serve_loopback_and_allowed_login() {
    let verifier = TailscaleAccessVerifier::new(Some("owner@example.com".to_owned()));
    for remote in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
    ] {
        let identity = verifier
            .verify(
                None,
                &scoped_access_request(remote, Some("owner@example.com")),
            )
            .await
            .unwrap();
        assert_eq!(identity.email, "owner@example.com");
        assert_eq!(identity.claims.len(), 1);
    }
    assert_eq!(
        verifier
            .verify(
                None,
                &scoped_access_request(IpAddr::V4(Ipv4Addr::LOCALHOST), None)
            )
            .await
            .unwrap_err()
            .to_string(),
        "Missing Tailscale user login."
    );
    assert_eq!(
        verifier
            .verify(
                None,
                &scoped_access_request(
                    IpAddr::V4(Ipv4Addr::new(100, 64, 0, 10)),
                    Some("owner@example.com"),
                ),
            )
            .await
            .unwrap_err()
            .to_string(),
        "Tailscale authentication requires a loopback source."
    );
    assert_eq!(
        verifier
            .verify(
                None,
                &scoped_access_request(IpAddr::V4(Ipv4Addr::LOCALHOST), Some("other@example.com")),
            )
            .await
            .unwrap_err()
            .to_string(),
        "Tailscale user login not allowed."
    );
    // 127.0.0.2 is accepted by artifact preview's /8 rule, not by Tailscale.
    assert_eq!(
        verifier
            .verify(
                None,
                &scoped_access_request(
                    IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
                    Some("owner@example.com"),
                ),
            )
            .await
            .unwrap_err(),
        AccessError::TailscaleLoopbackRequired
    );
}

#[tokio::test]
async fn access_auth_remote_jwks_caches_fresh_keys_and_cools_down_refreshes() {
    let keys = generate_keys("test-key");
    let fetches = Arc::new(AtomicUsize::new(0));
    let server_fetches = fetches.clone();
    let served = Arc::new(Mutex::new(serde_json::to_value(&keys.jwks).unwrap()));
    let served_router = served.clone();
    let app = Router::new().route(
        "/cdn-cgi/access/certs",
        get(move || {
            let fetch_count = server_fetches.clone();
            let served = served_router.clone();
            async move {
                fetch_count.fetch_add(1, Ordering::SeqCst);
                Json(served.lock().unwrap().clone())
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let worker = tokio::spawn(async move { axum::serve(listener, app).await });
    let issuer = format!("http://{address}");
    let verifier = JwtAccessVerifier::new(
        issuer.clone(),
        AUDIENCE.to_owned(),
        Arc::new(RemoteJwkKeySet::new(format!(
            "{issuer}/cdn-cgi/access/certs"
        ))),
    );
    let valid = token(
        &keys,
        &issuer,
        AUDIENCE,
        now() as i64 + 300,
        Some("owner@example.com"),
    );
    for _ in 0..2 {
        assert!(verifier.verify(Some(&valid), &request()).await.is_ok());
    }
    assert_eq!(fetches.load(Ordering::SeqCst), 1);

    let mut segments = valid.split('.').map(str::to_owned).collect::<Vec<_>>();
    let mut header =
        serde_json::from_slice::<Value>(&URL_SAFE_NO_PAD.decode(segments[0].as_bytes()).unwrap())
            .unwrap();
    header["kid"] = json!("not-in-cache");
    segments[0] = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
    let unknown_kid = segments.join(".");
    for _ in 0..2 {
        assert_eq!(
            verifier
                .verify(Some(&unknown_kid), &request())
                .await
                .unwrap_err(),
            AccessError::AuthenticationFailed
        );
    }
    // The successful fetch also starts jose's 30s cooldown, so an unknown kid
    // immediately after startup cannot trigger a refresh stampede.
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
    assert!(verifier.verify(Some(&valid), &request()).await.is_ok());
    worker.abort();
}

#[tokio::test]
async fn access_auth_remote_jwks_retries_failures_and_rejects_redirects() {
    let keys = generate_keys("test-key");
    let healthy = Arc::new(AtomicBool::new(false));
    let fetches = Arc::new(AtomicUsize::new(0));
    let jwks = serde_json::to_value(&keys.jwks).unwrap();
    let app = Router::new()
        .route(
            "/cdn-cgi/access/certs",
            get({
                let healthy = healthy.clone();
                let fetches = fetches.clone();
                let jwks = jwks.clone();
                move || {
                    let healthy = healthy.clone();
                    let fetches = fetches.clone();
                    let jwks = jwks.clone();
                    async move {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        if healthy.load(Ordering::SeqCst) {
                            Json(jwks).into_response()
                        } else {
                            StatusCode::SERVICE_UNAVAILABLE.into_response()
                        }
                    }
                }
            }),
        )
        .route(
            "/redirect",
            get(|| async { Redirect::temporary("/cdn-cgi/access/certs") }),
        );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let worker = tokio::spawn(async move { axum::serve(listener, app).await });
    let issuer = format!("http://{address}");
    let verifier = JwtAccessVerifier::new(
        issuer.clone(),
        AUDIENCE.to_owned(),
        Arc::new(RemoteJwkKeySet::new(format!(
            "{issuer}/cdn-cgi/access/certs"
        ))),
    );
    let valid = token(
        &keys,
        &issuer,
        AUDIENCE,
        now() as i64 + 300,
        Some("owner@example.com"),
    );
    assert_eq!(
        verifier.verify(Some(&valid), &request()).await.unwrap_err(),
        AccessError::AuthenticationFailed
    );
    healthy.store(true, Ordering::SeqCst);
    // No artificial cooldown follows an unsuccessful fetch.
    assert!(verifier.verify(Some(&valid), &request()).await.is_ok());
    assert!(verifier.verify(Some(&valid), &request()).await.is_ok());
    assert_eq!(fetches.load(Ordering::SeqCst), 2);

    let redirected = JwtAccessVerifier::new(
        issuer.clone(),
        AUDIENCE.to_owned(),
        Arc::new(RemoteJwkKeySet::new(format!("{issuer}/redirect"))),
    );
    assert_eq!(
        redirected
            .verify(Some(&valid), &request())
            .await
            .unwrap_err(),
        AccessError::AuthenticationFailed
    );
    // Manual redirect handling never reaches the otherwise-valid JWKS target.
    assert_eq!(fetches.load(Ordering::SeqCst), 2);
    worker.abort();
}

#[derive(Clone, Default)]
struct CountingAccess(Arc<AtomicUsize>);

#[async_trait]
impl AccessVerifier for CountingAccess {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(AccessError::AuthenticationRequired)
    }
}

struct NoOperations;

#[async_trait]
impl WebOperations for NoOperations {
    async fn call(
        &self,
        _method: &str,
        _args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        Ok(WebOperationOutcome::Unavailable)
    }
}

struct AuthWorld {
    access_calls: Arc<AtomicUsize>,
    previews: Arc<ArtifactPreviewStore>,
    options: WebServerOptions,
}

fn auth_world(settings: Value) -> AuthWorld {
    let access_calls = Arc::new(AtomicUsize::new(0));
    let previews = Arc::new(ArtifactPreviewStore::default());
    let settings = Arc::new(Mutex::new(settings));
    AuthWorld {
        access_calls: access_calls.clone(),
        previews: previews.clone(),
        options: WebServerOptions {
            port: 0,
            allowed_origin: "self".to_owned(),
            allowed_hosts: Vec::new(),
            verify_access: Arc::new(CountingAccess(access_calls)),
            operations: Arc::new(NoOperations),
            renderer: None,
            mutation_limit: 120,
            ui_action_limit: 600,
            agent_api_settings: Some(Arc::new(move || settings.lock().unwrap().clone())),
            agent_api_port: Some(18_081),
            artifact_previews: Some(previews),
            agent_mailbox: None,
            agent_api: None,
        },
    }
}

async fn body(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn access_auth_agent_health_enabled_host_and_bearer_order_bypass_access() {
    let world = auth_world(json!({"agentApi":{"enabled":true,"token":"secret"}}));
    let app = web_router(world.options);
    let health = app
        .clone()
        .oneshot(
            Request::get("/api/v1/agent/health")
                .header(header::HOST, "unlisted.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(body(health).await, json!({"ok":true,"enabled":true}));

    let disabled = auth_world(json!({"agentApi":{"enabled":false,"token":"secret"}}));
    let disabled_app = web_router(disabled.options);
    let hidden = disabled_app
        .clone()
        .oneshot(
            Request::get("/api/v1/agent/resources")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    assert_eq!(body(hidden).await, json!({"ok":false,"error":"Not found."}));
    let disabled_health = disabled_app
        .oneshot(
            Request::get("/api/v1/agent/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        body(disabled_health).await,
        json!({"ok":true,"enabled":false})
    );

    let legacy = auth_world(json!({"agentApi":{"token":"secret"}}));
    let legacy_app = web_router(legacy.options);
    let legacy_health = legacy_app
        .clone()
        .oneshot(
            Request::get("/api/v1/agent/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(legacy_health.status(), StatusCode::OK);
    assert_eq!(body(legacy_health).await, json!({"ok":true}));
    let legacy_protected = legacy_app
        .oneshot(
            Request::get("/api/v1/agent/resources")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(legacy_protected.status(), StatusCode::NOT_FOUND);

    let wrong_host = app
        .clone()
        .oneshot(
            Request::get("/api/v1/agent/resources")
                .header(header::HOST, "127.0.0.1:9999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_host.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body(wrong_host).await,
        json!({"ok":false,"error":"Host rejected."})
    );

    for authorization in [
        None,
        Some("Basic secret"),
        Some("Bearer "),
        Some("Bearer wrong"),
    ] {
        let mut request = Request::get("/api/v1/agent/resources")
            .header(header::HOST, "localhost:18081")
            .body(Body::empty())
            .unwrap();
        if let Some(authorization) = authorization {
            request
                .headers_mut()
                .insert(header::AUTHORIZATION, authorization.parse().unwrap());
        }
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            body(response).await,
            json!({"ok":false,"error":"Invalid agent token."})
        );
    }

    let duplicate = app
        .clone()
        .oneshot(
            Request::get("/api/v1/agent/resources")
                .header(header::HOST, "localhost:18081")
                .header(header::AUTHORIZATION, "Bearer secret")
                .header(header::AUTHORIZATION, "Bearer junk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(duplicate.status(), StatusCode::UNAUTHORIZED);

    let accepted = app
        .oneshot(
            Request::get("/api/v1/agent/not-yet-routed")
                .header(header::HOST, "127.0.0.1:18081")
                .header(header::AUTHORIZATION, "Bearer secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::NOT_FOUND);
    assert_eq!(world.access_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn access_auth_real_agent_gate_uses_actual_bound_port() {
    let world = auth_world(json!({"agentApi":{"enabled":true,"token":"secret"}}));
    let server = start_web_server(world.options).await.unwrap();
    let port = server.port;
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    let response = client
        .get(format!("{base}/api/v1/agent/resources"))
        .header(header::HOST, format!("127.0.0.1:{port}"))
        .bearer_auth("secret")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(world.access_calls.load(Ordering::SeqCst), 0);
    server.close().await.unwrap();
}

#[tokio::test]
async fn access_auth_artifact_preview_uses_loopback_capability_and_sandbox_headers() {
    let directory = tempfile::tempdir().unwrap();
    let grant_directory = directory.path().join("grant");
    std::fs::create_dir(&grant_directory).unwrap();
    // '?' is not legal in Windows file names. The Windows fixture still
    // exercises percent-decoding for spaces and literal URL fragments.
    #[cfg(windows)]
    let (special_name, encoded_name) = ("x #.html", "x%20%23.html");
    #[cfg(not(windows))]
    let (special_name, encoded_name) = ("x #?.html", "x%20%23%3F.html");
    std::fs::write(
        grant_directory.join(special_name),
        "<!doctype html><div>preview</div><script>globalThis.ran=1</script>",
    )
    .unwrap();
    std::fs::write(grant_directory.join("index.html"), "default preview").unwrap();
    std::fs::write(
        directory.path().join("outside-secret.txt"),
        "must not be served",
    )
    .unwrap();
    let world = auth_world(json!({"agentApi":{"enabled":true,"token":"secret"}}));
    let token = world.previews.mint_html_grant(grant_directory);
    let app = web_router(world.options);
    let target = format!("/artifact-preview/{token}/{encoded_name}");
    // Replace the scoped request's URI without losing its real-source extension.
    let mut accepted_request = scoped_request(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), None);
    *accepted_request.uri_mut() = target.parse().unwrap();
    let accepted = app.clone().oneshot(accepted_request).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(
        accepted.headers()[header::CONTENT_SECURITY_POLICY],
        "sandbox allow-scripts allow-popups allow-popups-to-escape-sandbox allow-forms allow-modals allow-downloads"
    );
    assert!(!accepted.headers().contains_key("x-frame-options"));
    assert_eq!(
        accepted.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    let bytes = accepted.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&bytes).contains("preview"));

    let mut index = scoped_request(IpAddr::V4(Ipv4Addr::LOCALHOST), None);
    *index.uri_mut() = format!("/artifact-preview/{token}/").parse().unwrap();
    let index = app.clone().oneshot(index).await.unwrap();
    assert_eq!(index.status(), StatusCode::OK);
    let index_body = index.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(index_body.as_ref(), b"default preview");

    let mut malformed = scoped_request(IpAddr::V4(Ipv4Addr::LOCALHOST), None);
    *malformed.uri_mut() = format!("/artifact-preview/{token}/%ZZ.html")
        .parse()
        .unwrap();
    let malformed = app.clone().oneshot(malformed).await.unwrap();
    assert_eq!(malformed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body(malformed).await,
        json!({"ok":false,"error":"Coterm request failed."})
    );

    let mut traversal = scoped_request(IpAddr::V4(Ipv4Addr::LOCALHOST), None);
    *traversal.uri_mut() = format!("/artifact-preview/{token}/%2e%2e%2foutside-secret.txt")
        .parse()
        .unwrap();
    let traversal = app.clone().oneshot(traversal).await.unwrap();
    assert_eq!(traversal.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body(traversal).await,
        json!({"ok":false,"error":"Not found."})
    );

    let mut expired = scoped_request(IpAddr::V4(Ipv4Addr::LOCALHOST), None);
    *expired.uri_mut() = "/artifact-preview/not-a-token/x.html".parse().unwrap();
    let expired = app.clone().oneshot(expired).await.unwrap();
    assert_eq!(expired.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body(expired).await,
        json!({"ok":false,"error":"Preview expired."})
    );
    assert_eq!(world.access_calls.load(Ordering::SeqCst), 0);

    for source in [
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2)),
        IpAddr::V6("2001:db8::1".parse().unwrap()),
    ] {
        let mut remote = scoped_request(source, None);
        *remote.uri_mut() = target.parse().unwrap();
        let remote = app.clone().oneshot(remote).await.unwrap();
        assert_eq!(remote.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            body(remote).await,
            json!({"ok":false,"error":"Artifact preview is loopback-only."})
        );
    }
}
