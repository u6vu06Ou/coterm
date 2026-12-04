//! OpenAI-compatible chunked dictation, with no alternate-provider fallback.
//!
//! Only the host supplies the endpoint and credentials. The transcript itself
//! is returned to the caller and is never logged.

use std::time::Duration;

use reqwest::{Client, StatusCode, multipart};
use serde::{Deserialize, Serialize};
use url::Url;

pub const MAX_CLIP_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 1_000_000;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(90);
pub const DEFAULT_RETRY_DELAY: Duration = Duration::from_millis(2_500);
pub const TIMEOUT_RETRY_LIMIT: usize = 2;

#[derive(Clone, Debug)]
pub struct VoiceTranscribeRequest {
    pub audio: Vec<u8>,
    pub mime_type: String,
    pub lang: String,
    pub server_url: String,
    pub model: String,
    /// Main-owned settings credential; never copied from a mobile envelope.
    pub api_key: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VoiceTranscriptionResult {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_language: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct VoiceTranscriptionTiming {
    pub per_attempt: Duration,
    pub retry_delay: Duration,
}

impl Default for VoiceTranscriptionTiming {
    fn default() -> Self {
        Self {
            per_attempt: env_duration("COTERM_STT_TIMEOUT_MS", DEFAULT_TIMEOUT, 1_000),
            retry_delay: env_duration("COTERM_STT_RETRY_DELAY_MS", DEFAULT_RETRY_DELAY, 1),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VoiceTranscriber {
    timing: VoiceTranscriptionTiming,
}

impl VoiceTranscriber {
    pub fn new() -> Self {
        Self::default()
    }

    /// Explicit timing is intended for deterministic native tests and host
    /// policy. The normal production constructor applies the original env
    /// overrides and their lower bounds.
    pub fn with_timing(per_attempt: Duration, retry_delay: Duration) -> Self {
        Self {
            timing: VoiceTranscriptionTiming {
                per_attempt,
                retry_delay,
            },
        }
    }

    pub async fn transcribe(
        &self,
        request: VoiceTranscribeRequest,
    ) -> Result<VoiceTranscriptionResult, String> {
        let prepared = PreparedRequest::new(request)?;
        let client = Client::builder()
            .timeout(self.timing.per_attempt)
            .build()
            .map_err(|error| format!("Speech-to-text client initialization failed: {error}"))?;

        let prompt = prompt_for(&prepared.lang);
        let mut response = self
            .post_with_transport_retry(&client, &prepared, prompt)
            .await;
        match response {
            Ok(ref value) if value.status().is_server_error() && prompt.is_some() => {
                tracing::warn!(
                    target: "coterm::voice",
                    host = %prepared.url.host_str().unwrap_or(""),
                    status = value.status().as_u16(),
                    "STT prompt rejected; retrying without prompt"
                );
                response = self
                    .post_with_transport_retry(&client, &prepared, None)
                    .await;
            }
            _ => {}
        }
        let mut response = response.map_err(|error| {
            format!(
                "Speech-to-text server unreachable ({}): {error}",
                prepared.authority
            )
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(http_status_error(status));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err("Speech-to-text response too large.".to_owned());
        }

        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("Speech-to-text response could not be read: {error}"))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err("Speech-to-text response too large.".to_owned());
            }
            bytes.extend_from_slice(&chunk);
        }
        let body: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|_| "Speech-to-text server returned an invalid response.".to_owned())?;
        let text = body
            .get("text")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "Speech-to-text server returned an invalid response.".to_owned())?
            .trim()
            .to_owned();
        let detected_language = ["detectedLanguage", "detected_language", "language"]
            .into_iter()
            .filter_map(|key| body.get(key))
            .find(|value| !value.is_null())
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|language| !language.is_empty())
            .map(|language| utf16_prefix(language, 35));
        Ok(VoiceTranscriptionResult {
            text,
            detected_language,
        })
    }

    async fn post_with_transport_retry(
        &self,
        client: &Client,
        request: &PreparedRequest,
        prompt: Option<&'static str>,
    ) -> Result<reqwest::Response, reqwest::Error> {
        for attempt in 0..=TIMEOUT_RETRY_LIMIT {
            match post_once(client, request, prompt).await {
                Ok(response) => return Ok(response),
                Err(error) if is_retryable_transport(&error) && attempt < TIMEOUT_RETRY_LIMIT => {
                    tracing::warn!(
                        target: "coterm::voice",
                        host = %request.authority,
                        attempt = attempt + 1,
                        timeout = error.is_timeout(),
                        "STT transport failed; resending clip"
                    );
                    tokio::time::sleep(self.timing.retry_delay).await;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("the bounded STT retry loop always returns")
    }
}

pub async fn transcribe_voice(
    request: VoiceTranscribeRequest,
) -> Result<VoiceTranscriptionResult, String> {
    VoiceTranscriber::new().transcribe(request).await
}

struct PreparedRequest {
    audio: Vec<u8>,
    mime_type: String,
    lang: String,
    model: String,
    api_key: Option<String>,
    url: Url,
    authority: String,
}

impl PreparedRequest {
    fn new(request: VoiceTranscribeRequest) -> Result<Self, String> {
        let base = request.server_url.trim();
        if base.is_empty() {
            return Err(
                "VOICE_NO_SERVER: no speech-to-text server configured (Settings → Voice input)."
                    .to_owned(),
            );
        }
        let url = resolve_transcription_url(base)
            .map_err(|_| format!("Invalid speech-to-text server URL: {base}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("Speech-to-text server URL must be http(s): {base}"));
        }
        if request.audio.is_empty() {
            return Err("Empty recording.".to_owned());
        }
        if request.audio.len() > MAX_CLIP_BYTES {
            return Err("Recording too long.".to_owned());
        }
        let mime_type = request
            .mime_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let valid_audio_mime = mime_type.strip_prefix("audio/").is_some_and(|essence| {
            !essence.is_empty()
                && essence.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'.' | b'+' | b'-')
                })
        });
        if !valid_audio_mime {
            return Err("Unsupported recording MIME type.".to_owned());
        }
        let model = request.model.trim().to_owned();
        if model.is_empty() {
            return Err("Speech-to-text model is required.".to_owned());
        }
        let authority = url
            .host_str()
            .map(|host| match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            })
            .unwrap_or_default();
        Ok(Self {
            audio: request.audio,
            mime_type,
            lang: request.lang,
            model,
            api_key: request.api_key.filter(|key| !key.is_empty()),
            url,
            authority,
        })
    }
}

async fn post_once(
    client: &Client,
    request: &PreparedRequest,
    prompt: Option<&str>,
) -> Result<reqwest::Response, reqwest::Error> {
    let filename = recording_filename(&request.mime_type);
    let file = multipart::Part::bytes(request.audio.clone())
        .file_name(filename)
        .mime_str(&request.mime_type)?;
    let mut form = multipart::Form::new()
        .part("file", file)
        .text("model", request.model.clone())
        .text("model_name", request.model.clone())
        .text("response_format", "json");
    if let Some(language) = language_code(&request.lang) {
        form = form.text("language", language.to_owned());
    }
    if let Some(prompt) = prompt {
        form = form.text("prompt", prompt.to_owned());
    }
    let mut call = client.post(request.url.clone()).multipart(form);
    if let Some(api_key) = &request.api_key {
        call = call.bearer_auth(api_key);
    }
    call.send().await
}

pub fn resolve_transcription_url(base: &str) -> Result<Url, url::ParseError> {
    let mut url = Url::parse(base)?;
    let trimmed = url.path().trim_end_matches('/').to_owned();
    let path = if trimmed.ends_with("/v1/audio/transcriptions") {
        trimmed
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/audio/transcriptions")
    } else {
        format!(
            "/{}/v1/audio/transcriptions",
            trimmed.trim_start_matches('/')
        )
        .replace("//v1/", "/v1/")
    };
    url.set_path(&path);
    Ok(url)
}

fn recording_filename(mime_type: &str) -> &'static str {
    if mime_type.contains("ogg") {
        "clip.ogg"
    } else if mime_type.contains("wav") {
        "clip.wav"
    } else if mime_type.contains("mpeg") || mime_type.contains("mp3") {
        "clip.mp3"
    } else if mime_type.contains("mp4") || mime_type.contains("m4a") {
        "clip.m4a"
    } else {
        "clip.webm"
    }
}

fn language_code(lang: &str) -> Option<&'static str> {
    match lang {
        "zh-TW" | "zh-CN" => Some("zh"),
        "en-US" => Some("en"),
        _ => None,
    }
}

fn prompt_for(lang: &str) -> Option<&'static str> {
    match lang {
        "zh-TW" => Some("以下是繁體中文的口述內容。"),
        "zh-CN" => Some("以下是简体中文的口述内容。"),
        _ => None,
    }
}

fn is_retryable_transport(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_request()
}

fn http_status_error(status: StatusCode) -> String {
    format!("Speech-to-text server returned {}.", status.as_u16())
}

fn env_duration(name: &str, fallback: Duration, minimum_ms: u64) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= minimum_ms as f64)
        .map(|value| Duration::from_secs_f64(value / 1_000.0))
        .unwrap_or(fallback)
}

fn utf16_prefix(value: &str, maximum: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (index, character) in value.char_indices() {
        let next = units + character.len_utf16();
        if next > maximum {
            break;
        }
        units = next;
        end = index + character.len_utf8();
    }
    value[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::{VoiceTranscribeRequest, resolve_transcription_url, transcribe_voice};

    #[test]
    fn transcribe_and_read_aloud_url_resolution_and_validation_match_contract() {
        for (base, path) in [
            ("http://127.0.0.1:8766", "/v1/audio/transcriptions"),
            ("http://127.0.0.1:8766/v1", "/v1/audio/transcriptions"),
            (
                "http://127.0.0.1:8766/v1/audio/transcriptions/",
                "/v1/audio/transcriptions",
            ),
            (
                "http://127.0.0.1:8766/custom",
                "/custom/v1/audio/transcriptions",
            ),
        ] {
            assert_eq!(resolve_transcription_url(base).unwrap().path(), path);
        }
    }

    #[tokio::test]
    async fn transcribe_and_read_aloud_rejects_upload_before_network_io() {
        let request = VoiceTranscribeRequest {
            audio: Vec::new(),
            mime_type: "audio/webm".to_owned(),
            lang: "auto".to_owned(),
            server_url: "http://127.0.0.1:18999".to_owned(),
            model: "whisper-1".to_owned(),
            api_key: None,
        };
        assert_eq!(
            transcribe_voice(request).await.unwrap_err(),
            "Empty recording."
        );
    }
}
