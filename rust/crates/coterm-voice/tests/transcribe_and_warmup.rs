use std::{
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::Request,
    response::Response,
    routing::any,
};
use coterm_voice::{
    VoiceSttSettings, VoiceTranscribeRequest, decode_voice_agent_clip, is_local_dictation_server,
    silent_wav, transcribe::VoiceTranscriber, transcribe_voice_agent_clip,
};
use serde_json::json;
use tokio::{net::TcpListener, task::JoinHandle};

fn request(origin: &str, lang: &str) -> VoiceTranscribeRequest {
    VoiceTranscribeRequest {
        audio: vec![1, 2, 3, 4],
        mime_type: "audio/webm;codecs=opus".to_owned(),
        lang: lang.to_owned(),
        server_url: format!("{origin}/v1"),
        model: "large-v3".to_owned(),
        api_key: None,
    }
}

async fn serve(app: Router) -> (String, JoinHandle<()>) {
    for port in 18000..19000 {
        let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await else {
            continue;
        };
        let origin = format!("http://127.0.0.1:{port}");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("test HTTP server");
        });
        return (origin, task);
    }
    panic!("no isolated voice test port available");
}

async fn body_string(request: Request) -> (String, String) {
    let path = request.uri().path().to_owned();
    let body = to_bytes(request.into_body(), 30 * 1024 * 1024)
        .await
        .expect("request body");
    (path, String::from_utf8_lossy(&body).into_owned())
}

fn json_response(status: u16, body: &'static str) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .expect("response")
}

#[tokio::test]
async fn transcribe_and_read_aloud_multipart_language_and_detected_metadata() {
    let received = Arc::new(Mutex::new(None));
    let capture = received.clone();
    let app = Router::new().fallback(any(move |request: Request| {
        let capture = capture.clone();
        async move {
            *capture.lock().expect("capture") = Some(body_string(request).await);
            json_response(
                200,
                r#"{"text":"  繁體中文結果  ","detected_language":" zh-TW "}"#,
            )
        }
    }));
    let (origin, server) = serve(app).await;

    let result = VoiceTranscriber::new()
        .transcribe(request(&origin, "zh-TW"))
        .await
        .expect("transcription");
    server.abort();

    assert_eq!(result.text, "繁體中文結果");
    assert_eq!(result.detected_language.as_deref(), Some("zh-TW"));
    let (path, body) = received.lock().expect("capture").clone().expect("request");
    assert_eq!(path, "/v1/audio/transcriptions");
    assert!(body.contains("name=\"file\"; filename=\"clip.webm\""));
    assert!(body.contains("name=\"model\""));
    assert!(body.contains("name=\"model_name\""));
    assert!(body.contains("\r\nzh\r\n"));
    assert!(body.contains("name=\"prompt\""));
    assert!(body.contains("以下是繁體中文的口述內容。"));
}

#[tokio::test]
async fn transcribe_and_read_aloud_five_xx_retries_once_without_prompt() {
    let calls = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let app = {
        let calls = calls.clone();
        let bodies = bodies.clone();
        Router::new().fallback(any(move |request: Request| {
            let calls = calls.clone();
            let bodies = bodies.clone();
            async move {
                let (_, body) = body_string(request).await;
                bodies.lock().expect("bodies").push(body);
                match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => json_response(500, r#"{"error":"failed"}"#),
                    _ => json_response(200, r#"{"text":"重試成功"}"#),
                }
            }
        }))
    };
    let (origin, server) = serve(app).await;
    let result = VoiceTranscriber::new()
        .transcribe(request(&origin, "zh-TW"))
        .await
        .expect("no-prompt retry");
    server.abort();

    assert_eq!(result.text, "重試成功");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let bodies = bodies.lock().expect("bodies");
    assert!(bodies[0].contains("name=\"prompt\""));
    assert!(!bodies[1].contains("name=\"prompt\""));
}

#[tokio::test]
async fn transcribe_and_read_aloud_timeout_uses_three_attempts() {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = {
        let calls = calls.clone();
        Router::new().fallback(any(move |_request: Request| {
            let attempt = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt < 2 {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                json_response(200, r#"{"text":"空窗後的補射"}"#)
            }
        }))
    };
    let (origin, server) = serve(app).await;
    let result = VoiceTranscriber::with_timing(Duration::from_millis(25), Duration::from_millis(1))
        .transcribe(request(&origin, "zh-TW"))
        .await
        .expect("later attempt succeeds");
    server.abort();

    assert_eq!(result.text, "空窗後的補射");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn transcribe_and_read_aloud_rejects_invalid_and_oversized_responses() {
    for (status, response, expected) in [
        (200, "not-json", "invalid response"),
        (400, r#"{"text":"not a transcript"}"#, "returned 400"),
    ] {
        let app = Router::new().fallback(any(move |_request: Request| async move {
            json_response(status, response)
        }));
        let (origin, server) = serve(app).await;
        let error = VoiceTranscriber::new()
            .transcribe(request(&origin, "en-US"))
            .await
            .expect_err("invalid response must fail");
        server.abort();
        assert!(error.contains(expected), "{error}");
    }

    let large = format!(r#"{{"text":"{}"}}"#, "x".repeat(1_000_100));
    let app = Router::new().fallback(any(move |_request: Request| {
        let large = large.clone();
        async move { Response::new(Body::from(large)) }
    }));
    let (origin, server) = serve(app).await;
    let error = VoiceTranscriber::new()
        .transcribe(request(&origin, "en-US"))
        .await
        .expect_err("oversized response must fail");
    server.abort();
    assert!(error.contains("response too large"), "{error}");
}

#[test]
fn transcribe_and_read_aloud_agent_clip_requires_canonical_bounded_base64() {
    let decoded = decode_voice_agent_clip(&json!({
        "audioBase64": "AQIDBA==",
        "mimeType": "audio/webm;codecs=opus",
        "lang": "zh-TW",
        "apiKey": "renderer-must-not-own-this"
    }))
    .expect("valid clip");
    assert_eq!(decoded.audio, Bytes::from_static(&[1, 2, 3, 4]));
    assert_eq!(decoded.mime_type, "audio/webm;codecs=opus");
    assert_eq!(decoded.lang.as_deref(), Some("zh-TW"));

    for invalid in ["", "AAAAA", "AQIDBA=", "AQIDBA==\n", "AQIDBA$="] {
        assert!(
            decode_voice_agent_clip(&json!({"audioBase64":invalid})).is_err(),
            "{invalid:?}"
        );
    }
    assert!(decode_voice_agent_clip(&json!({"audioBase64":"AAAA"})).is_ok());
}

#[tokio::test]
async fn transcribe_and_read_aloud_mobile_uses_only_host_credentials_and_language_default() {
    let authorization = Arc::new(Mutex::new(None));
    let capture = authorization.clone();
    let app = Router::new().fallback(any(move |request: Request| {
        let capture = capture.clone();
        async move {
            *capture.lock().expect("authorization") = request
                .headers()
                .get("authorization")
                .map(|value| value.to_str().expect("ASCII bearer").to_owned());
            let (_, body) = body_string(request).await;
            assert!(body.contains("\r\nzh\r\n"));
            json_response(200, r#"{"text":"mobile"}"#)
        }
    }));
    let (origin, server) = serve(app).await;
    let result = transcribe_voice_agent_clip(
        &json!({"audioBase64":"AAAA","apiKey":"renderer-secret"}),
        VoiceSttSettings {
            stt_url: origin,
            stt_model: "host-model".to_owned(),
            stt_api_key: "host-secret".to_owned(),
            stt_language_mode: "zh-TW".to_owned(),
        },
    )
    .await
    .expect("mobile transcription");
    server.abort();
    assert_eq!(result.text, "mobile");
    assert_eq!(
        authorization.lock().expect("authorization").as_deref(),
        Some("Bearer host-secret")
    );
}

#[test]
fn transcribe_and_read_aloud_warmup_is_exact_loopback_and_silent_wav() {
    assert!(is_local_dictation_server("http://127.0.0.1:8766/v1"));
    for denied in [
        "https://127.0.0.1:8766/v1",
        "http://localhost:8766/v1",
        "http://127.0.0.1:8765/v1",
        "http://192.168.1.2:8766/v1",
        "not a url",
    ] {
        assert!(!is_local_dictation_server(denied), "{denied}");
    }

    let wav = silent_wav();
    assert_eq!(wav.len(), 44 + 3_200);
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(&wav[8..12], b"WAVE");
    assert_eq!(
        u32::from_le_bytes(wav[24..28].try_into().expect("rate")),
        16_000
    );
    assert!(wav[44..].iter().all(|byte| *byte == 0));
}
