use coterm_web::config::{
    DEFAULT_WEB_PORT, WebConfigError, WebEnvironment, read_stored_web_config, read_web_config,
};
use std::{
    net::{IpAddr, Ipv4Addr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
};

use async_trait::async_trait;
use axum::{
    body::{Body, Bytes},
    http::{Method, Request, StatusCode, header},
};
use coterm_web::rpc::{RPC_METHODS, is_rpc_method};
use coterm_web::server::{
    AccessError, AccessIdentity, AccessRequest, AccessVerifier, MAX_BODY_BYTES, WebOperationError,
    WebOperationOutcome, WebOperations, WebServerOptions, origin_allowed, start_web_server,
    web_router,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

#[test]
fn http_rpc_whitelist_matches_typescript_exactly() {
    let source = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../src/main/web/routes.ts"),
    )
    .expect("TypeScript RPC whitelist fixture must be readable");
    let list = source
        .split("export const rpcMethods = [")
        .nth(1)
        .and_then(|tail| tail.split("] as const;").next())
        .expect("TypeScript rpcMethods declaration");
    let expected = list.split('"').skip(1).step_by(2).collect::<Vec<_>>();

    assert_eq!(expected.len(), 145);
    assert_eq!(
        expected
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        expected.len()
    );
    assert_eq!(RPC_METHODS, expected);
    assert!(expected.iter().all(|method| is_rpc_method(method)));
    assert!(!is_rpc_method("notInTheWhitelist"));
}

#[test]
fn web_config_matches_remote_modes_and_validation() {
    let disabled = read_web_config(&WebEnvironment::default(), DEFAULT_WEB_PORT).unwrap();
    assert!(disabled.is_none());

    let cloudflare = read_web_config(
        &WebEnvironment {
            auth_mode: Some(" CloudFlare ".into()),
            team_domain: Some(" example.team ".into()),
            audience: Some(" audience ".into()),
            port: Some("2.0e4".into()),
            origin: Some("".into()),
            allowed_hosts: Some(" phone.example;tab.example, , TV.example ".into()),
            ..WebEnvironment::default()
        },
        DEFAULT_WEB_PORT,
    )
    .unwrap()
    .unwrap();
    assert_eq!(cloudflare.port, 20_000);
    assert_eq!(cloudflare.origin, "self");
    assert_eq!(
        cloudflare.allowed_hosts,
        ["phone.example", "tab.example", "TV.example"]
    );
    assert_eq!(cloudflare.auth_mode(), "cloudflare");

    let tailscale = read_web_config(
        &WebEnvironment {
            auth_mode: Some("TAILSCALE".into()),
            allowed_login: Some(" user@example.com ".into()),
            ..WebEnvironment::default()
        },
        DEFAULT_WEB_PORT,
    )
    .unwrap()
    .unwrap();
    assert_eq!(tailscale.port, DEFAULT_WEB_PORT);
    assert_eq!(tailscale.auth_mode(), "tailscale");
    assert_eq!(tailscale.allowed_login(), Some("user@example.com"));

    for invalid in ["19999", "49152", "20000.5", "not-a-number", " "] {
        assert_eq!(
            read_web_config(
                &WebEnvironment {
                    port: Some(invalid.into()),
                    ..WebEnvironment::default()
                },
                DEFAULT_WEB_PORT,
            ),
            Err(WebConfigError::InvalidPort)
        );
    }
    assert_eq!(
        read_web_config(&WebEnvironment::default(), 19_999),
        Err(WebConfigError::InvalidPort)
    );
}

#[tokio::test]
async fn stored_web_config_overlays_environment_and_sanitizes_roots() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("web.json");
    tokio::fs::write(
        &path,
        r#"{
          "authMode":"cloudflare",
          "teamDomain":"stored.team",
          "audience":"stored-audience",
          "allowedOrigin":"https://phone.example",
          "allowedHosts":["one.example", "", 7, "two.example"],
          "remoteRoots":["/safe/project", "", 42, "/第二個專案"]
        }"#,
    )
    .await
    .unwrap();
    let stored = read_stored_web_config(
        &path,
        &WebEnvironment {
            audience: Some("override-audience".into()),
            ..WebEnvironment::default()
        },
        24_000,
    )
    .await
    .unwrap();
    assert_eq!(stored.port, 24_000);
    assert_eq!(stored.origin, "https://phone.example");
    assert_eq!(stored.audience(), Some("override-audience"));
    assert_eq!(stored.allowed_hosts, ["one.example", "two.example"]);
    assert_eq!(stored.remote_roots, ["/safe/project", "/第二個專案"]);

    tokio::fs::write(&path, "{broken").await.unwrap();
    assert!(
        read_stored_web_config(&path, &WebEnvironment::default(), 24_000)
            .await
            .is_none()
    );
    assert!(
        read_stored_web_config(
            &directory.path().join("missing.json"),
            &WebEnvironment::default(),
            24_000,
        )
        .await
        .is_none()
    );
}

#[derive(Clone)]
struct TestAccess;

#[async_trait]
impl AccessVerifier for TestAccess {
    async fn verify(
        &self,
        assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        if assertion == Some("valid") {
            Ok(AccessIdentity::new("test@example.com"))
        } else {
            Err(AccessError::AuthenticationRequired)
        }
    }
}

type RecordedCalls = Arc<Mutex<Vec<(String, Vec<Value>)>>>;

#[derive(Clone, Default)]
struct TestOperations {
    calls: RecordedCalls,
}

#[async_trait]
impl WebOperations for TestOperations {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_owned(), args.clone()));
        match method {
            "bootstrap" => Ok(WebOperationOutcome::Value(json!({"source":"rust"}))),
            "createProject" | "getSettings" | "selectTile" | "recordUiAction" => Ok(
                WebOperationOutcome::Value(json!({"method":method,"args":args})),
            ),
            "setExclusive" => Ok(WebOperationOutcome::Undefined),
            "cancelMessage" => Ok(WebOperationOutcome::Value(Value::Null)),
            "setSettings" if args.first() == Some(&json!({"explode":true})) => Err(
                WebOperationError::new("private database path must not leak"),
            ),
            _ => Ok(WebOperationOutcome::Unavailable),
        }
    }
}

fn options(renderer_path: Option<std::path::PathBuf>) -> WebServerOptions {
    WebServerOptions {
        port: 0,
        allowed_origin: "self".into(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(TestAccess),
        operations: Arc::new(TestOperations::default()),
        renderer: renderer_path.map(coterm_web::server::RendererAssets::Directory),
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: None,
        agent_api_port: None,
        artifact_previews: None,
        agent_mailbox: None,
        agent_api: None,
    }
}

fn rpc(method: &str, args: Value) -> Request<Body> {
    Request::post("/api/rpc")
        .header(header::HOST, "127.0.0.1:18081")
        .header(header::ORIGIN, "http://127.0.0.1:18081")
        .header("cf-access-jwt-assertion", "valid")
        .body(Body::from(
            serde_json::to_vec(&json!({"method":method,"args":args})).unwrap(),
        ))
        .unwrap()
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn http_rpc_envelope_errors_and_argument_forwarding_match_electron() {
    let app = web_router(options(None));
    let response = app
        .clone()
        .oneshot(rpc("createProject", json!(["📁", {"nested":true}])))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/json; charset=utf-8"
    );
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(response.headers()["x-frame-options"], "DENY");
    assert_eq!(
        body_json(response).await,
        json!({"ok":true,"result":{"method":"createProject","args":["📁",{"nested":true}]}})
    );

    let undefined = app
        .clone()
        .oneshot(rpc("setExclusive", json!([{"exclusive":true}])))
        .await
        .unwrap();
    assert_eq!(undefined.status(), StatusCode::OK);
    assert_eq!(body_json(undefined).await, json!({"ok":true}));

    let null = app
        .clone()
        .oneshot(rpc("cancelMessage", json!([])))
        .await
        .unwrap();
    assert_eq!(null.status(), StatusCode::OK);
    assert_eq!(body_json(null).await, json!({"ok":true,"result":null}));

    for request in [
        rpc("notInTheWhitelist", json!([])),
        rpc("bootstrap", json!({})),
    ] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await,
            json!({"ok":false,"error":"Invalid request."})
        );
    }
    let unavailable = app
        .clone()
        .oneshot(rpc("createTerminal", json!([])))
        .await
        .unwrap();
    assert_eq!(unavailable.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(unavailable).await,
        json!({"ok":false,"error":"Method unavailable."})
    );

    for malformed in ["{broken", "null"] {
        let request = Request::post("/api/rpc")
            .header(header::HOST, "localhost:18081")
            .header(header::ORIGIN, "https://localhost:18081")
            .header("cf-access-jwt-assertion", "valid")
            .body(Body::from(malformed))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body_json(response).await,
            json!({"ok":false,"error":"Coterm request failed."})
        );
    }

    let mut replacement_body = br#"{"method":"createProject","args":[""#.to_vec();
    replacement_body.push(0xff);
    replacement_body.extend_from_slice(br#""]}"#);
    let replacement = app
        .clone()
        .oneshot(
            Request::post("/api/rpc")
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .header("cf-access-jwt-assertion", "valid")
                .body(Body::from(replacement_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replacement.status(), StatusCode::OK);
    assert_eq!(
        body_json(replacement).await,
        json!({"ok":true,"result":{"method":"createProject","args":["�"]}})
    );

    let overflow_number = app
        .clone()
        .oneshot(
            Request::post("/api/rpc")
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .header("cf-access-jwt-assertion", "valid")
                .body(Body::from(
                    r#"{"method":"createProject","args":[1e400,2,3]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(overflow_number.status(), StatusCode::OK);
    assert_eq!(
        body_json(overflow_number).await,
        json!({"ok":true,"result":{"method":"createProject","args":[null,2,3]}})
    );

    let large_integer = app
        .clone()
        .oneshot(
            Request::post("/api/rpc")
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .header("cf-access-jwt-assertion", "valid")
                .body(Body::from(
                    r#"{"method":"createProject","args":[12345678901234567890]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(large_integer.status(), StatusCode::OK);
    let bytes = large_integer
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("12345678901234567000"), "{text}");
    assert!(!text.contains("12345678901234567890"), "{text}");

    let failure = app
        .oneshot(rpc("setSettings", json!([{"explode":true}])))
        .await
        .unwrap();
    assert_eq!(failure.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_json(failure).await,
        json!({"ok":false,"error":"Coterm request failed."})
    );
}

#[tokio::test]
async fn http_rpc_gate_order_body_cap_and_health_match_electron() {
    let app = web_router(options(None));
    let health = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(body_json(health).await, json!({"status":"ok"}));

    for target in ["http://example.com/health", "http://example.com/api/rpc"] {
        let method = if target.ends_with("/health") {
            Method::GET
        } else {
            Method::POST
        };
        let mut builder = Request::builder()
            .method(&method)
            .uri(target)
            .header(header::HOST, "example.com")
            .header("cf-access-jwt-assertion", "valid");
        if method == Method::POST {
            builder = builder.header(header::ORIGIN, "https://example.com");
        }
        let response = app
            .clone()
            .oneshot(
                builder
                    .body(Body::from(r#"{"method":"createProject","args":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{target}");
        assert_eq!(
            body_json(response).await,
            json!({"ok":false,"error":"Not found."})
        );
    }

    let wrong_route = app
        .clone()
        .oneshot(
            Request::post("/api/rpc?ignored=true")
                .header("cf-access-jwt-assertion", "valid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_route.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(wrong_route).await,
        json!({"ok":false,"error":"Not found."})
    );

    let no_origin = app
        .clone()
        .oneshot(
            Request::post("/api/rpc")
                .header(header::HOST, "localhost")
                .header("cf-access-jwt-assertion", "valid")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_origin.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(no_origin).await,
        json!({"ok":false,"error":"Origin rejected."})
    );

    let no_access = app
        .clone()
        .oneshot(
            Request::post("/api/rpc")
                .header(header::HOST, "localhost")
                .header(header::ORIGIN, "http://localhost")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_access.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        body_json(no_access).await,
        json!({"ok":false,"error":"Access authentication required."})
    );

    let oversized = Request::post("/api/rpc")
        .header(header::HOST, "localhost")
        .header(header::ORIGIN, "http://localhost")
        .header("cf-access-jwt-assertion", "valid")
        .body(Body::from(vec![b' '; MAX_BODY_BYTES + 1]))
        .unwrap();
    let response = app.clone().oneshot(oversized).await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        body_json(response).await,
        json!({"ok":false,"error":"Request too large."})
    );

    let poll_count = Arc::new(AtomicUsize::new(0));
    let stream_polls = poll_count.clone();
    let mut frame_index = 0;
    let stream = futures_util::stream::poll_fn(move |_context| {
        frame_index += 1;
        stream_polls.fetch_add(1, Ordering::Relaxed);
        if frame_index <= 4 {
            Poll::Ready(Some(Ok::<Bytes, axum::Error>(Bytes::from(vec![
                b' ';
                300_000
            ]))))
        } else {
            Poll::Ready(None)
        }
    });
    let streamed = Request::post("/api/rpc")
        .header(header::HOST, "localhost")
        .header(header::ORIGIN, "http://localhost")
        .header("cf-access-jwt-assertion", "valid")
        .body(Body::from_stream(stream))
        .unwrap();
    let response = app.clone().oneshot(streamed).await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(poll_count.load(Ordering::Relaxed), 5);

    let exactly_at_cap = Request::post("/api/rpc")
        .header(header::HOST, "localhost")
        .header(header::ORIGIN, "http://localhost")
        .header("cf-access-jwt-assertion", "valid")
        .body(Body::from(vec![b' '; MAX_BODY_BYTES]))
        .unwrap();
    let response = app.oneshot(exactly_at_cap).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn http_rpc_rate_limits_are_independent_and_preserve_exemptions() {
    let operations = Arc::new(TestOperations::default());
    let app = web_router(WebServerOptions {
        operations: operations.clone(),
        mutation_limit: 1,
        ui_action_limit: 2,
        ..options(None)
    });
    let first = app
        .clone()
        .oneshot(rpc("createProject", json!([])))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let second = app
        .clone()
        .oneshot(rpc("createProject", json!([])))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body_json(second).await,
        json!({"ok":false,"error":"Too many requests."})
    );

    for _ in 0..4 {
        let exempt = app
            .clone()
            .oneshot(rpc("selectTile", json!([])))
            .await
            .unwrap();
        assert_eq!(exempt.status(), StatusCode::OK);
    }
    for (index, expected) in [
        StatusCode::OK,
        StatusCode::OK,
        StatusCode::TOO_MANY_REQUESTS,
    ]
    .into_iter()
    .enumerate()
    {
        let action = app
            .clone()
            .oneshot(rpc("recordUiAction", json!([index])))
            .await
            .unwrap();
        assert_eq!(action.status(), expected);
    }
    let calls = operations.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|(method, _)| method == "createProject")
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|(method, _)| method == "selectTile")
            .count(),
        4
    );
    assert_eq!(
        calls
            .iter()
            .filter(|(method, _)| method == "recordUiAction")
            .count(),
        2
    );
}

#[tokio::test]
async fn http_renderer_static_files_mime_cache_and_containment_match_electron() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("assets")).unwrap();
    std::fs::write(directory.path().join("index.html"), "<h1>Coterm 繁中</h1>").unwrap();
    std::fs::write(
        directory.path().join("assets/app-ABCD1234.js"),
        "globalThis.coterm = true;",
    )
    .unwrap();
    std::fs::write(directory.path().join("plain.js"), "plain").unwrap();
    std::fs::write(directory.path().join("outside.txt"), "outside").unwrap();
    let app = web_router(options(Some(directory.path().into())));

    let index = app
        .clone()
        .oneshot(
            Request::get("/")
                .header(header::HOST, "localhost")
                .header("cf-access-jwt-assertion", "valid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(index.status(), StatusCode::OK);
    assert_eq!(
        index.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(index.headers()[header::CACHE_CONTROL], "no-cache");
    assert_eq!(
        index.headers()[header::CONTENT_SECURITY_POLICY],
        "default-src 'self'; object-src 'none'; frame-ancestors 'none'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data: blob:; media-src 'self' data: blob:; connect-src 'self' ws://127.0.0.1:* http://127.0.0.1:*"
    );

    for target in ["///a", "////a"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(target)
                    .header(header::HOST, "localhost")
                    .header("cf-access-jwt-assertion", "valid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{target}");
    }

    for (path, content_type, cache) in [
        (
            "/assets/app-ABCD1234.js",
            "text/javascript; charset=utf-8",
            "public, max-age=31536000, immutable",
        ),
        ("/plain.js", "text/javascript; charset=utf-8", "no-cache"),
        (
            "/missing/client/route",
            "application/json; charset=utf-8",
            "",
        ),
        ("/..%2Foutside.txt", "application/json; charset=utf-8", ""),
        (
            "/%2e%2e%2foutside.txt",
            "application/json; charset=utf-8",
            "",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "localhost")
                    .header("cf-access-jwt-assertion", "valid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.headers()[header::CONTENT_TYPE], content_type);
        if !cache.is_empty() {
            assert_eq!(response.headers()[header::CACHE_CONTROL], cache);
        } else {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(
                body_json(response).await,
                json!({"ok":false,"error":"Not found."})
            );
        }
    }
}

#[test]
fn http_rpc_origin_and_host_normalization_match_electron() {
    assert!(origin_allowed(
        Some("https://desktop.example.ts.net:8443"),
        "127.0.0.1:18081",
        "self",
        &["https://DESKTOP.example.ts.net:9443".into()],
    ));
    assert!(origin_allowed(
        Some("https://localhost:18081"),
        "localhost:18081",
        "self",
        &[],
    ));
    assert!(origin_allowed(
        Some("https://[::1]:18081"),
        "[::1]:18081",
        "self",
        &[],
    ));
    assert!(!origin_allowed(None, "localhost", "self", &[]));
    assert!(!origin_allowed(
        Some("https://wrong.example"),
        "localhost:18081",
        "self",
        &[],
    ));
    assert!(origin_allowed(
        Some("https://exact.example/base"),
        "ignored",
        "https://exact.example/base",
        &[],
    ));
}

#[tokio::test]
async fn http_rpc_host_allowlist_precedes_access_authentication() {
    let app = web_router(WebServerOptions {
        allowed_hosts: vec!["phone.example:444".into()],
        ..options(None)
    });
    let rejected = app
        .clone()
        .oneshot(
            Request::post("/api/rpc")
                .header(header::HOST, "wrong.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(rejected).await,
        json!({"ok":false,"error":"Host rejected."})
    );

    let allowed = app
        .oneshot(
            Request::post("/api/rpc")
                .header(header::HOST, "PHONE.EXAMPLE:999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn http_rpc_real_server_binds_only_loopback_and_closes_cleanly() {
    let server = start_web_server(options(None)).await.unwrap();
    assert_eq!(server.host, IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_ne!(server.port, 0);
    match start_web_server(WebServerOptions {
        port: server.port,
        ..options(None)
    })
    .await
    {
        Ok(conflicting_server) => {
            conflicting_server.close().await.unwrap();
            panic!("a busy port must not trigger a fallback bind");
        }
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse),
    }
    let address = std::net::SocketAddr::new(server.host, server.port);
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: ignored.example\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("{\"status\":\"ok\"}"));
    server.close().await.unwrap();
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
}

/// The desktop serves the renderer compiled into its executable to phones.
/// Embedded lookup must match the directory server: same MIME/cache headers,
/// 404 for unknown routes, and no escape from the renderer root.
#[tokio::test]
async fn http_embedded_renderer_serves_bundle_files_with_directory_semantics() {
    struct Bundle(std::collections::HashMap<&'static str, &'static str>);
    impl coterm_web::server::EmbeddedRenderer for Bundle {
        fn asset(&self, relative_path: &str) -> Option<Vec<u8>> {
            self.0
                .get(relative_path)
                .map(|text| text.as_bytes().to_vec())
        }
    }
    let bundle = Bundle(std::collections::HashMap::from([
        ("index.html", "<h1>Coterm 繁中</h1>"),
        ("assets/app-ABCD1234.js", "globalThis.coterm = true;"),
        ("outside.txt", "only reachable by its own name"),
        // Encoded `..` must not resolve to a bundle file above the request path.
    ]));
    let mut options = options(None);
    options.renderer = Some(coterm_web::server::RendererAssets::Embedded(Arc::new(
        bundle,
    )));
    let app = web_router(options);
    let get = |path: &str| {
        Request::get(path)
            .header(header::HOST, "localhost")
            .header("cf-access-jwt-assertion", "valid")
            .body(Body::empty())
            .unwrap()
    };

    let index = app.clone().oneshot(get("/")).await.unwrap();
    assert_eq!(index.status(), StatusCode::OK);
    assert_eq!(
        index.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(index.headers()[header::CACHE_CONTROL], "no-cache");
    assert!(
        index
            .headers()
            .contains_key(header::CONTENT_SECURITY_POLICY)
    );

    let script = app
        .clone()
        .oneshot(get("/assets/app-ABCD1234.js"))
        .await
        .unwrap();
    assert_eq!(script.status(), StatusCode::OK);
    assert_eq!(
        script.headers()[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(
        script.headers()[header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );

    for path in [
        "/missing/client/route",
        "/..%2Foutside.txt",
        "/%2e%2e%2foutside.txt",
    ] {
        let response = app.clone().oneshot(get(path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }

    let unauthenticated = app
        .clone()
        .oneshot(
            Request::get("/")
                .header(header::HOST, "localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
}
