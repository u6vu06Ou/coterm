//! Production dictation, local warmup, and bounded renderer diagnostics.
//!
//! Provider URL/model/credentials always come from the shared SQLite settings.
//! Renderer and mobile payloads supply only audio and optional recording metadata.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use coterm_contracts::ErrorEnvelope;
use coterm_core::{GlobalLogger, LogCategory, LogSink, WorkspaceOperations};
use coterm_voice::{
    LocalVoiceWarmup, VoiceKeepalive, VoiceKeepaliveTarget, VoiceSttSettings,
    VoiceTranscribeRequest, VoiceTranscriber, transcribe_voice_agent_clip,
};
use coterm_web::server::{WebOperationError, WebOperationOutcome, WebOperations};
use serde_json::{Map, Value};

use crate::CommandRouter;

const MAX_DESKTOP_VOICE_BASE64_CHARS: usize = 34_952_536;

#[derive(Clone)]
pub(crate) struct NativeVoiceService {
    workspace: WorkspaceOperations,
    warmup: Arc<LocalVoiceWarmup>,
    keepalive: Arc<Mutex<Option<VoiceKeepalive>>>,
}

impl NativeVoiceService {
    pub(crate) fn new(workspace: &WorkspaceOperations) -> Self {
        Self {
            workspace: workspace.clone(),
            warmup: Arc::new(LocalVoiceWarmup::default()),
            keepalive: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(test)]
    fn with_warmup(workspace: &WorkspaceOperations, warmup: Arc<LocalVoiceWarmup>) -> Self {
        Self {
            workspace: workspace.clone(),
            warmup,
            keepalive: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn start_keepalive(&self) {
        let mut current = self
            .keepalive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if current.is_some() {
            return;
        }
        let workspace = self.workspace.clone();
        *current = Some(self.warmup.start_keepalive(
            move || {
                let settings = workspace.get_settings().unwrap_or(Value::Null);
                let voice = settings.get("voice").cloned().unwrap_or(Value::Null);
                VoiceKeepaliveTarget {
                    server_url: voice
                        .get("sttUrl")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    model: voice
                        .get("sttModel")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                }
            },
            None,
            None,
        ));
    }

    async fn transcribe(&self, input: Value) -> Result<Value, ErrorEnvelope> {
        let audio_base64 = input
            .get("audioBase64")
            .and_then(Value::as_str)
            .ok_or_else(|| voice_input_error("voice:transcribe expects an audio buffer."))?;
        if audio_base64.len() > MAX_DESKTOP_VOICE_BASE64_CHARS {
            return Err(voice_input_error("Recording too long."));
        }
        if audio_base64.len() % 4 != 0
            || !audio_base64
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
        {
            return Err(voice_input_error(
                "voice:transcribe expects an audio buffer.",
            ));
        }
        let audio = STANDARD
            .decode(audio_base64)
            .ok()
            .filter(|audio| STANDARD.encode(audio) == audio_base64)
            .ok_or_else(|| voice_input_error("voice:transcribe expects an audio buffer."))?;
        let settings = self.workspace.get_settings().map_err(ErrorEnvelope::from)?;
        let voice = settings.get("voice").cloned().unwrap_or(Value::Null);
        let stt: VoiceSttSettings = serde_json::from_value(voice.clone())
            .map_err(|_| voice_input_error("Invalid voice settings."))?;
        let mime_type = input
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("audio/webm")
            .to_owned();
        let lang = input
            .get("lang")
            .and_then(Value::as_str)
            .or_else(|| voice.get("lang").and_then(Value::as_str))
            .unwrap_or("zh-TW")
            .to_owned();
        let result = VoiceTranscriber::new()
            .transcribe(VoiceTranscribeRequest {
                audio,
                mime_type,
                lang,
                server_url: stt.stt_url,
                model: stt.stt_model,
                api_key: (!stt.stt_api_key.is_empty()).then_some(stt.stt_api_key),
            })
            .await
            .map_err(voice_failure)?;
        serde_json::to_value(result).map_err(|_| {
            ErrorEnvelope::new(
                "VOICE_SERIALIZATION_FAILED",
                "Voice transcription serialization failed.",
            )
        })
    }

    async fn transcribe_agent(&self, input: Value) -> Result<Value, ErrorEnvelope> {
        let settings = self.workspace.get_settings().map_err(ErrorEnvelope::from)?;
        let voice = settings.get("voice").cloned().unwrap_or(Value::Null);
        let stt: VoiceSttSettings = serde_json::from_value(voice)
            .map_err(|_| voice_input_error("Invalid voice settings."))?;
        let result = transcribe_voice_agent_clip(&input, stt)
            .await
            .map_err(voice_failure)?;
        serde_json::to_value(result).map_err(|_| {
            ErrorEnvelope::new(
                "VOICE_SERIALIZATION_FAILED",
                "Voice transcription serialization failed.",
            )
        })
    }

    async fn warm(&self) -> Value {
        let server_url = self
            .workspace
            .get_settings()
            .ok()
            .and_then(|settings| {
                settings
                    .get("voice")
                    .and_then(|voice| voice.get("sttUrl"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_default();
        self.warmup.warm(&server_url).await;
        Value::Null
    }

    fn diagnostic(input: Value) -> Value {
        let input = input.get("input").cloned().unwrap_or(Value::Null);
        let stage = input
            .get("stage")
            .and_then(Value::as_str)
            .map(|stage| utf16_prefix(stage, 64))
            .unwrap_or_else(|| "unknown".to_owned());
        let detail = input
            .get("detail")
            .and_then(Value::as_str)
            .map(|detail| utf16_prefix(detail, 160));
        let mut context = Map::from_iter([("stage".to_owned(), Value::String(stage))]);
        if let Some(detail) = detail.filter(|detail| !detail.is_empty()) {
            context.insert("detail".to_owned(), Value::String(detail));
        }
        GlobalLogger.warn(
            LogCategory::Voice,
            "renderer.diag",
            "Renderer voice diagnostics event.",
            Some(context),
        );
        Value::Null
    }
}

fn voice_input_error(message: &str) -> ErrorEnvelope {
    ErrorEnvelope::new("VOICE_INPUT_INVALID", message)
}

fn voice_failure(error: String) -> ErrorEnvelope {
    ErrorEnvelope::new("VOICE_TRANSCRIBE_FAILED", error)
}

fn utf16_prefix(value: &str, maximum: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (index, character) in value.char_indices() {
        if units + character.len_utf16() > maximum {
            break;
        }
        units += character.len_utf16();
        end = index + character.len_utf8();
    }
    value[..end].to_owned()
}

pub(crate) fn register_native_voice_commands(
    router: &CommandRouter,
    voice: NativeVoiceService,
) -> Result<(), ErrorEnvelope> {
    let transcribe = voice.clone();
    router.register("voice:transcribe", move |input| {
        let voice = transcribe.clone();
        async move { voice.transcribe(input).await }
    })?;
    let warm = voice.clone();
    router.register("voice:warmup", move |_| {
        let voice = warm.clone();
        async move { Ok(voice.warm().await) }
    })?;
    router.register("voice:diag", move |input| async move {
        Ok(NativeVoiceService::diagnostic(input))
    })?;
    router.register("voice:agent-transcribe", move |input| {
        let voice = voice.clone();
        async move {
            voice
                .transcribe_agent(input.get("input").cloned().unwrap_or(Value::Null))
                .await
        }
    })?;
    Ok(())
}

pub(crate) struct NativeVoiceWebOperations {
    operations: Arc<dyn WebOperations>,
    voice: NativeVoiceService,
}

impl NativeVoiceWebOperations {
    pub(crate) fn new(operations: Arc<dyn WebOperations>, voice: NativeVoiceService) -> Self {
        Self { operations, voice }
    }
}

#[async_trait]
impl WebOperations for NativeVoiceWebOperations {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        if method != "transcribeVoiceAgent" {
            return self.operations.call(method, args).await;
        }
        self.voice
            .transcribe_agent(args.into_iter().next().unwrap_or(Value::Null))
            .await
            .map(WebOperationOutcome::Value)
            .map_err(|error| WebOperationError::with_code(error.error.code, error.error.message))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use axum::{
        Router, body::Bytes, extract::State, http::HeaderMap, response::Json, routing::post,
    };
    use coterm_core::{AppEventBus, WorkspaceOperations};
    use coterm_storage::Repository;
    use coterm_voice::{VoiceServerHealth, VoiceWarmupTransport};
    use coterm_web::server::{WebOperationError, WebOperationOutcome, WebOperations};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::{net::TcpListener, sync::mpsc};

    use super::{
        NativeVoiceService, NativeVoiceWebOperations, register_native_voice_commands, utf16_prefix,
    };
    use crate::CommandRouter;

    #[derive(Debug)]
    struct RecordedRequest {
        authorization: Option<String>,
        body: String,
    }

    struct Harness {
        _temp: TempDir,
        router: CommandRouter,
        requests: mpsc::UnboundedReceiver<RecordedRequest>,
        _server: tokio::task::JoinHandle<()>,
    }

    async fn transcription(
        State(requests): State<mpsc::UnboundedSender<RecordedRequest>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Json<Value> {
        requests
            .send(RecordedRequest {
                authorization: headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .map(ToOwned::to_owned),
                body: String::from_utf8_lossy(&body).into_owned(),
            })
            .unwrap();
        Json(json!({"text":"逐字稿","detectedLanguage":"zh"}))
    }

    async fn harness() -> Harness {
        let temp = TempDir::new().unwrap();
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "1.5.80-test",
            temp.path(),
            AppEventBus::default(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, requests) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/v1/audio/transcriptions", post(transcription))
                    .with_state(sender),
            )
            .await
            .unwrap();
        });
        workspace
            .set_settings(json!({"voice":{
                "sttUrl":format!("http://{address}"),
                "sttModel":"host-model",
                "sttApiKey":"host-secret",
                "sttLanguageMode":"zh-TW"
            }}))
            .unwrap();
        let router = CommandRouter::default();
        register_native_voice_commands(&router, NativeVoiceService::new(&workspace)).unwrap();
        Harness {
            _temp: temp,
            router,
            requests,
            _server: server,
        }
    }

    #[tokio::test]
    async fn voice_commands_desktop_and_mobile_share_host_owned_stt_settings() {
        let mut harness = harness().await;
        let desktop = harness
            .router
            .invoke(
                "voice:transcribe",
                json!({"audioBase64":"AQID","mimeType":"audio/webm","lang":"zh-TW"}),
            )
            .await
            .unwrap();
        assert_eq!(desktop, json!({"text":"逐字稿","detectedLanguage":"zh"}));
        let request = harness.requests.recv().await.unwrap();
        assert_eq!(request.authorization.as_deref(), Some("Bearer host-secret"));
        assert!(request.body.contains("host-model"));
        assert!(request.body.contains("以下是繁體中文的口述內容。"));
        assert!(!request.body.contains("client-secret"));

        let mobile = harness
            .router
            .invoke(
                "voice:agent-transcribe",
                json!({"input":{
                    "audioBase64":"BAUG",
                    "mimeType":"audio/wav",
                    "apiKey":"client-secret",
                    "serverUrl":"http://attacker.invalid"
                }}),
            )
            .await
            .unwrap();
        assert_eq!(mobile["text"], "逐字稿");
        let request = harness.requests.recv().await.unwrap();
        assert_eq!(request.authorization.as_deref(), Some("Bearer host-secret"));
        assert!(request.body.contains("host-model"));
        assert!(!request.body.contains("attacker.invalid"));
        assert!(!request.body.contains("client-secret"));
    }

    #[tokio::test]
    async fn voice_commands_optional_metadata_and_malformed_mobile_audio_match_contract() {
        let mut harness = harness().await;
        harness
            .router
            .invoke("voice:transcribe", json!({"audioBase64":"AQID"}))
            .await
            .unwrap();
        let request = harness.requests.recv().await.unwrap();
        assert!(request.body.contains("audio/webm"));
        assert!(request.body.contains("以下是繁體中文的口述內容。"));

        let error = harness
            .router
            .invoke(
                "voice:agent-transcribe",
                json!({"input":{"audioBase64":"not canonical!"}}),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.error.message,
            "Voice-agent transcription expects bounded canonical base64 audio."
        );
        assert!(harness.requests.try_recv().is_err());

        let error = harness
            .router
            .invoke(
                "voice:transcribe",
                json!({
                    "audioBase64":"A".repeat(super::MAX_DESKTOP_VOICE_BASE64_CHARS + 1)
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(error.error.message, "Recording too long.");
        assert!(harness.requests.try_recv().is_err());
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

    #[tokio::test]
    async fn voice_commands_mobile_web_rpc_uses_the_same_native_service() {
        let temp = TempDir::new().unwrap();
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "1.5.80-test",
            temp.path(),
            AppEventBus::default(),
        );
        let operations = NativeVoiceWebOperations::new(
            Arc::new(NoOperations),
            NativeVoiceService::new(&workspace),
        );
        let error = operations
            .call("transcribeVoiceAgent", vec![json!({"audioBase64":"AAAA"})])
            .await
            .unwrap_err();
        let message = error.to_string();
        assert_eq!(message, "No Live Voice STT provider is available.");
        let unrelated = operations.call("getSettings", vec![]).await.unwrap();
        assert!(matches!(unrelated, WebOperationOutcome::Unavailable));
    }

    struct WarmupTransport {
        posts: Arc<tokio::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl VoiceWarmupTransport for WarmupTransport {
        async fn health(&self, _url: &url::Url) -> Result<VoiceServerHealth, String> {
            Ok(VoiceServerHealth {
                loaded: false,
                model: Some("warm-model".to_owned()),
            })
        }

        async fn post_silence(
            &self,
            _url: &url::Url,
            model: &str,
            _wav: Vec<u8>,
        ) -> Result<(), String> {
            self.posts.lock().await.push(model.to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn voice_commands_warmup_is_loopback_only_and_diag_is_bounded() {
        let temp = TempDir::new().unwrap();
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "1.5.80-test",
            temp.path(),
            AppEventBus::default(),
        );
        let posts = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let warmup = Arc::new(coterm_voice::LocalVoiceWarmup::with_transport(Arc::new(
            WarmupTransport {
                posts: posts.clone(),
            },
        )));
        let router = CommandRouter::default();
        register_native_voice_commands(
            &router,
            NativeVoiceService::with_warmup(&workspace, warmup),
        )
        .unwrap();
        router.invoke("voice:warmup", json!({})).await.unwrap();
        assert!(posts.lock().await.is_empty());
        workspace
            .set_settings(json!({"voice":{"sttUrl":"http://127.0.0.1:8766"}}))
            .unwrap();
        router.invoke("voice:warmup", json!({})).await.unwrap();
        assert_eq!(posts.lock().await.as_slice(), ["warm-model"]);
        assert_eq!(
            router
                .invoke(
                    "voice:diag",
                    json!({"input":{"stage":"🙂".repeat(40),"detail":"🙂".repeat(100)}})
                )
                .await
                .unwrap(),
            Value::Null
        );
        assert_eq!(
            utf16_prefix(&"🙂".repeat(40), 64).encode_utf16().count(),
            64
        );
        assert_eq!(
            utf16_prefix(&"🙂".repeat(100), 160).encode_utf16().count(),
            160
        );
    }
}
