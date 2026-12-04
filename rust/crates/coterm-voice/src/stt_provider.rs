//! Availability-only STT provider selection.
//!
//! Once a selected provider receives the audio, its result or error is final;
//! a local failure must never silently upload the same clip elsewhere.

use std::sync::Arc;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::transcribe::{VoiceTranscribeRequest, VoiceTranscriber, VoiceTranscriptionResult};

pub const MAX_VOICE_AGENT_BASE64_CHARS: usize = 8_500_000;

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VoiceSttSettings {
    #[serde(default)]
    pub stt_url: String,
    #[serde(default)]
    pub stt_model: String,
    #[serde(default)]
    pub stt_api_key: String,
    #[serde(default = "default_language_mode")]
    pub stt_language_mode: String,
}

fn default_language_mode() -> String {
    "auto".to_owned()
}

#[derive(Clone, Debug)]
pub struct VoiceSttProviderRequest {
    pub audio: Vec<u8>,
    pub mime_type: String,
    pub language: String,
    pub settings: VoiceSttSettings,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceSttProviderId {
    #[default]
    ExistingCloud,
    LocalTranscribeCpp,
}

#[async_trait]
pub trait VoiceSttProvider: Send + Sync {
    fn id(&self) -> VoiceSttProviderId;
    fn is_available(&self, request: &VoiceSttProviderRequest) -> bool;
    async fn transcribe(
        &self,
        request: &VoiceSttProviderRequest,
    ) -> Result<VoiceTranscriptionResult, String>;
}

#[derive(Default)]
pub struct ExistingCloudVoiceSttProvider {
    transcriber: VoiceTranscriber,
}

#[async_trait]
impl VoiceSttProvider for ExistingCloudVoiceSttProvider {
    fn id(&self) -> VoiceSttProviderId {
        VoiceSttProviderId::ExistingCloud
    }

    fn is_available(&self, request: &VoiceSttProviderRequest) -> bool {
        !request.settings.stt_url.trim().is_empty()
    }

    async fn transcribe(
        &self,
        request: &VoiceSttProviderRequest,
    ) -> Result<VoiceTranscriptionResult, String> {
        self.transcriber
            .transcribe(VoiceTranscribeRequest {
                audio: request.audio.clone(),
                mime_type: request.mime_type.clone(),
                lang: request.language.clone(),
                server_url: request.settings.stt_url.clone(),
                model: request.settings.stt_model.clone(),
                api_key: (!request.settings.stt_api_key.is_empty())
                    .then(|| request.settings.stt_api_key.clone()),
            })
            .await
    }
}

#[derive(Clone)]
pub struct VoiceSttProviderRegistry {
    providers: Vec<Arc<dyn VoiceSttProvider>>,
}

impl VoiceSttProviderRegistry {
    pub fn new(providers: Vec<Arc<dyn VoiceSttProvider>>) -> Self {
        Self { providers }
    }

    pub fn resolve(
        &self,
        request: &VoiceSttProviderRequest,
        preferred: VoiceSttProviderId,
    ) -> Result<Arc<dyn VoiceSttProvider>, String> {
        if let Some(provider) = self
            .providers
            .iter()
            .find(|provider| provider.id() == preferred && provider.is_available(request))
        {
            return Ok(provider.clone());
        }
        self.providers
            .iter()
            .find(|provider| provider.is_available(request))
            .cloned()
            .ok_or_else(|| "No Live Voice STT provider is available.".to_owned())
    }

    pub async fn transcribe(
        &self,
        request: &VoiceSttProviderRequest,
        preferred: VoiceSttProviderId,
    ) -> Result<VoiceTranscriptionResult, String> {
        self.resolve(request, preferred)?.transcribe(request).await
    }
}

impl Default for VoiceSttProviderRegistry {
    fn default() -> Self {
        Self::new(vec![Arc::new(ExistingCloudVoiceSttProvider::default())])
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedVoiceAgentClip {
    pub audio: Vec<u8>,
    pub mime_type: String,
    pub lang: Option<String>,
}

pub fn decode_voice_agent_clip(input: &Value) -> Result<DecodedVoiceAgentClip, String> {
    let clip = input
        .as_object()
        .ok_or_else(|| "Voice-agent transcription expects an audio payload.".to_owned())?;
    let encoded = clip
        .get("audioBase64")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            "Voice-agent transcription expects bounded canonical base64 audio.".to_owned()
        })?;
    if encoded.is_empty()
        || encoded.len() > MAX_VOICE_AGENT_BASE64_CHARS
        || encoded.len() % 4 != 0
        || !encoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
    {
        return Err("Voice-agent transcription expects bounded canonical base64 audio.".to_owned());
    }
    let audio = STANDARD.decode(encoded).map_err(|_| {
        "Voice-agent transcription expects bounded canonical base64 audio.".to_owned()
    })?;
    if STANDARD.encode(&audio) != encoded {
        return Err("Voice-agent transcription received malformed base64 audio.".to_owned());
    }
    if audio.is_empty() {
        return Err("Voice-agent transcription expects bounded canonical base64 audio.".to_owned());
    }
    let mime_type = clip
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("audio/webm")
        .to_owned();
    let lang = clip
        .get("lang")
        .and_then(Value::as_str)
        .and_then(|lang| (lang.encode_utf16().count() <= 35).then(|| lang.to_owned()));
    Ok(DecodedVoiceAgentClip {
        audio,
        mime_type,
        lang,
    })
}

pub async fn transcribe_voice_agent_clip(
    input: &Value,
    settings: VoiceSttSettings,
) -> Result<VoiceTranscriptionResult, String> {
    transcribe_voice_agent_clip_with_registry(
        input,
        settings,
        &VoiceSttProviderRegistry::default(),
        VoiceSttProviderId::ExistingCloud,
    )
    .await
}

pub async fn transcribe_voice_agent_clip_with_registry(
    input: &Value,
    settings: VoiceSttSettings,
    providers: &VoiceSttProviderRegistry,
    preferred: VoiceSttProviderId,
) -> Result<VoiceTranscriptionResult, String> {
    let clip = decode_voice_agent_clip(input)?;
    let request = VoiceSttProviderRequest {
        audio: clip.audio,
        mime_type: clip.mime_type,
        language: clip
            .lang
            .unwrap_or_else(|| settings.stt_language_mode.clone()),
        settings,
    };
    providers.transcribe(&request, preferred).await
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::transcribe::VoiceTranscriptionResult;

    struct MockProvider {
        id: VoiceSttProviderId,
        available: bool,
        fail: bool,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl VoiceSttProvider for MockProvider {
        fn id(&self) -> VoiceSttProviderId {
            self.id
        }

        fn is_available(&self, _request: &VoiceSttProviderRequest) -> bool {
            self.available
        }

        async fn transcribe(
            &self,
            _request: &VoiceSttProviderRequest,
        ) -> Result<VoiceTranscriptionResult, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err("local failed".to_owned())
            } else {
                Ok(VoiceTranscriptionResult {
                    text: format!("{:?}", self.id),
                    detected_language: None,
                })
            }
        }
    }

    fn request() -> VoiceSttProviderRequest {
        VoiceSttProviderRequest {
            audio: vec![1, 2, 3, 4],
            mime_type: "audio/webm".to_owned(),
            language: "auto".to_owned(),
            settings: VoiceSttSettings {
                stt_url: "https://example.invalid".to_owned(),
                stt_model: "whisper-1".to_owned(),
                ..VoiceSttSettings::default()
            },
        }
    }

    #[tokio::test]
    async fn transcribe_and_read_aloud_provider_never_falls_back_after_audio_error() {
        let cloud_calls = Arc::new(AtomicUsize::new(0));
        let local_calls = Arc::new(AtomicUsize::new(0));
        let registry = VoiceSttProviderRegistry::new(vec![
            Arc::new(MockProvider {
                id: VoiceSttProviderId::ExistingCloud,
                available: true,
                fail: false,
                calls: cloud_calls.clone(),
            }),
            Arc::new(MockProvider {
                id: VoiceSttProviderId::LocalTranscribeCpp,
                available: true,
                fail: true,
                calls: local_calls.clone(),
            }),
        ]);
        let error = registry
            .transcribe(&request(), VoiceSttProviderId::LocalTranscribeCpp)
            .await
            .unwrap_err();
        assert_eq!(error, "local failed");
        assert_eq!(local_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cloud_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn transcribe_and_read_aloud_agent_and_unavailable_provider_contracts() {
        let calls = Arc::new(AtomicUsize::new(0));
        let registry = VoiceSttProviderRegistry::new(vec![Arc::new(MockProvider {
            id: VoiceSttProviderId::ExistingCloud,
            available: true,
            fail: false,
            calls,
        })]);
        let result = transcribe_voice_agent_clip_with_registry(
            &json!({"audioBase64":"AAAA","apiKey":"untrusted"}),
            VoiceSttSettings {
                stt_language_mode: "zh-TW".to_owned(),
                stt_api_key: "host-owned-key".to_owned(),
                ..VoiceSttSettings::default()
            },
            &registry,
            VoiceSttProviderId::ExistingCloud,
        )
        .await
        .unwrap();
        assert!(result.detected_language.is_none());
        let error = VoiceSttProviderRegistry::default()
            .transcribe(
                &VoiceSttProviderRequest {
                    settings: VoiceSttSettings::default(),
                    ..request()
                },
                VoiceSttProviderId::ExistingCloud,
            )
            .await
            .unwrap_err();
        assert_eq!(error, "No Live Voice STT provider is available.");
    }
}
