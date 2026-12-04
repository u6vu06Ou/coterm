//! Typed control-plane protocol between the main process and the live voice
//! worker.
//!
//! Only speech-control metadata and final text may cross this boundary. Raw
//! microphone bytes are deliberately not part of the protocol, so any field
//! whose name looks like an audio payload is rejected outright.
//!
//! The validation semantics mirror the TypeScript bridge: whitespace/BOM
//! trimming, UTF-16 code-unit bounds (JavaScript `String#length`/`slice`), and
//! strict finite/non-negative numeric handling.

use serde::Serialize;
use serde_json::Value;

/// Main-process view of events emitted by the live voice worker.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum LiveVoiceWorkerEvent {
    UserSpeechStarted {
        voice_session_id: String,
        at_ms: u64,
    },
    FinalUtterance {
        voice_session_id: String,
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        detected_language: Option<String>,
        at_ms: u64,
    },
    ModelUtterance {
        voice_session_id: String,
        text: String,
        at_ms: u64,
    },
    Transport {
        voice_session_id: String,
        state: TransportState,
        at_ms: u64,
    },
    Stage {
        voice_session_id: String,
        stage: StageKind,
        state: String,
        at_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        frame_count: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        frames_per_second: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        rms: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text_length: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason_code: Option<String>,
    },
    Health {
        state: HealthState,
        at_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason_code: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum HealthState {
    Ready,
    Degraded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransportState {
    Connected,
    Reconnecting,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StageKind {
    WorkerSubscribe,
    WorkerMic,
    Vad,
    Stt,
    Tts,
}

/// Main → worker control messages.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum LiveVoiceWorkerCommand {
    Speak {
        voice_session_id: String,
        text: String,
    },
    StopSpeaking,
    Shutdown,
}

const MAX_ID_UTF16: usize = 160;
const MAX_TEXT_UTF16: usize = 12_000;
const MAX_LANGUAGE_UTF16: usize = 35;
const MAX_STATE_UTF16: usize = 48;
const MAX_REASON_CODE_BYTES: usize = 64;

/// Parse and validate a worker event. `atMs` is validated before the event
/// type, matching the bridge's ordering.
pub fn parse_worker_event(raw: &Value) -> Result<LiveVoiceWorkerEvent, String> {
    let input = raw
        .as_object()
        .ok_or_else(|| "Invalid live voice worker event.".to_string())?;
    reject_audio_payload(input)?;
    let at_ms = bounded_timestamp(input.get("atMs"))?;

    let event_type = input.get("type").and_then(Value::as_str).unwrap_or("");

    if event_type == "health" {
        let state = match input.get("state").and_then(Value::as_str) {
            Some("ready") => HealthState::Ready,
            Some("degraded") => HealthState::Degraded,
            _ => return Err("Invalid live voice worker health state.".to_string()),
        };
        let reason_code = bounded_reason_code(input.get("reasonCode"));
        return Ok(LiveVoiceWorkerEvent::Health {
            state,
            at_ms,
            reason_code,
        });
    }

    let voice_session_id = bounded_id(input.get("voiceSessionId"))?;

    match event_type {
        "user-speech-started" => Ok(LiveVoiceWorkerEvent::UserSpeechStarted {
            voice_session_id,
            at_ms,
        }),
        "stage" => {
            let stage = match input.get("stage").and_then(Value::as_str) {
                Some("worker-subscribe") => StageKind::WorkerSubscribe,
                Some("worker-mic") => StageKind::WorkerMic,
                Some("vad") => StageKind::Vad,
                Some("stt") => StageKind::Stt,
                Some("tts") => StageKind::Tts,
                _ => return Err("Invalid live voice pipeline stage.".to_string()),
            };
            let state = bounded_token(
                input.get("state"),
                MAX_STATE_UTF16,
                "Live voice stage state",
            )?;
            Ok(LiveVoiceWorkerEvent::Stage {
                voice_session_id,
                stage,
                state,
                at_ms,
                frame_count: bounded_metric(input.get("frameCount"))?,
                frames_per_second: bounded_metric(input.get("framesPerSecond"))?,
                rms: bounded_metric(input.get("rms"))?,
                duration_ms: bounded_metric(input.get("durationMs"))?,
                text_length: bounded_metric(input.get("textLength"))?,
                reason_code: bounded_reason_code(input.get("reasonCode")),
            })
        }
        "transport" => {
            let state = match input.get("state").and_then(Value::as_str) {
                Some("connected") => TransportState::Connected,
                Some("reconnecting") => TransportState::Reconnecting,
                Some("disconnected") => TransportState::Disconnected,
                _ => return Err("Invalid live voice transport state.".to_string()),
            };
            Ok(LiveVoiceWorkerEvent::Transport {
                voice_session_id,
                state,
                at_ms,
            })
        }
        "final-utterance" => {
            let text = bounded_text(input.get("text"))?;
            if text.is_empty() {
                return Err("Final utterance text is required.".to_string());
            }
            let detected_language = bounded_language(input.get("detectedLanguage"));
            Ok(LiveVoiceWorkerEvent::FinalUtterance {
                voice_session_id,
                text,
                detected_language,
                at_ms,
            })
        }
        "model-utterance" => {
            let text = bounded_text(input.get("text"))?;
            if text.is_empty() {
                return Err("Model utterance text is required.".to_string());
            }
            Ok(LiveVoiceWorkerEvent::ModelUtterance {
                voice_session_id,
                text,
                at_ms,
            })
        }
        _ => Err("Unknown live voice worker event.".to_string()),
    }
}

/// Parse and validate a main → worker command.
pub fn parse_worker_command(raw: &Value) -> Result<LiveVoiceWorkerCommand, String> {
    let input = raw
        .as_object()
        .ok_or_else(|| "Invalid live voice worker command.".to_string())?;
    reject_audio_command_fields(input)?;
    match input.get("type").and_then(Value::as_str) {
        Some("shutdown") => Ok(LiveVoiceWorkerCommand::Shutdown),
        Some("stop-speaking") => Ok(LiveVoiceWorkerCommand::StopSpeaking),
        Some("speak") => {
            let voice_session_id = bounded_id(input.get("voiceSessionId"))?;
            let text = bounded_text(input.get("text"))?;
            if text.is_empty() {
                return Err("Speak command text is required.".to_string());
            }
            Ok(LiveVoiceWorkerCommand::Speak {
                voice_session_id,
                text,
            })
        }
        _ => Err("Unknown live voice worker command.".to_string()),
    }
}

/// Validate a command through a JSON round trip and serialize it.
pub fn serialize_worker_command(command: &LiveVoiceWorkerCommand) -> Result<String, String> {
    let value = serde_json::to_value(command).map_err(|error| error.to_string())?;
    let parsed = parse_worker_command(&value)?;
    serde_json::to_string(&parsed).map_err(|error| error.to_string())
}

fn reject_audio_payload(input: &serde_json::Map<String, Value>) -> Result<(), String> {
    for key in input.keys() {
        if is_audio_key(key) {
            return Err(
                "Raw audio is forbidden on the live voice worker control bridge.".to_string(),
            );
        }
    }
    Ok(())
}

fn reject_audio_command_fields(input: &serde_json::Map<String, Value>) -> Result<(), String> {
    for key in input.keys() {
        if is_audio_key(key) {
            return Err(
                "Raw audio is forbidden on the live voice worker control channel.".to_string(),
            );
        }
    }
    Ok(())
}

fn is_audio_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    ["audio", "pcm", "webm", "opus", "buffer", "bytes", "base64"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn bounded_timestamp(value: Option<&Value>) -> Result<u64, String> {
    let number = value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| "Invalid live voice event timestamp.".to_string())?;
    // `Math.trunc` toward zero, then guarded to u64.
    Ok(number.trunc() as u64)
}

fn bounded_id(value: Option<&Value>) -> Result<String, String> {
    let id = value.and_then(Value::as_str).map(js_trim).unwrap_or("");
    if id.is_empty() || utf16_len(id) > MAX_ID_UTF16 {
        return Err("Invalid live voice session id.".to_string());
    }
    Ok(id.to_string())
}

fn bounded_token(value: Option<&Value>, max: usize, label: &str) -> Result<String, String> {
    let token = value.and_then(Value::as_str).map(js_trim).unwrap_or("");
    if token.is_empty() || utf16_len(token) > max || !is_valid_token(token) {
        return Err(format!("{label} is invalid."));
    }
    Ok(token.to_string())
}

fn is_valid_token(token: &str) -> bool {
    token
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn bounded_metric(value: Option<&Value>) -> Result<Option<f64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let number = value
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| "Invalid live voice stage metric.".to_string())?;
    Ok(Some((number * 100.0).round() / 100.0))
}

fn bounded_reason_code(value: Option<&Value>) -> Option<String> {
    let code = value?.as_str()?;
    if code.is_empty()
        || code.len() > MAX_REASON_CODE_BYTES
        || !code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(code.to_string())
}

/// Trim then cap by UTF-16 code units (JavaScript `trim().slice(0, max)`).
fn bounded_text(value: Option<&Value>) -> Result<String, String> {
    let Some(value) = value else {
        return Ok(String::new());
    };
    let Some(text) = value.as_str() else {
        return Ok(String::new());
    };
    Ok(truncate_utf16(js_trim(text), MAX_TEXT_UTF16))
}

fn bounded_language(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str().map(js_trim)?;
    if text.is_empty() {
        return None;
    }
    Some(truncate_utf16(text, MAX_LANGUAGE_UTF16))
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Truncate to at most `max` UTF-16 code units, stopping on a char boundary.
fn truncate_utf16(text: &str, max: usize) -> String {
    let mut used = 0usize;
    let mut end = 0usize;
    for (index, character) in text.char_indices() {
        let width = character.len_utf16();
        if used + width > max {
            break;
        }
        used += width;
        end = index + character.len_utf8();
    }
    text[..end].to_string()
}

/// Equivalent of JavaScript `String.prototype.trim`, which also strips BOM.
fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_event(value: Value) -> Result<LiveVoiceWorkerEvent, String> {
        parse_worker_event(&value)
    }

    fn parse_command(value: Value) -> Result<LiveVoiceWorkerCommand, String> {
        parse_worker_command(&value)
    }

    #[test]
    fn parses_valid_health_event() {
        let event = parse_event(json!({"type": "health", "state": "ready", "atMs": 100.9}))
            .expect("valid health event");
        assert_eq!(
            event,
            LiveVoiceWorkerEvent::Health {
                state: HealthState::Ready,
                at_ms: 100,
                reason_code: None,
            }
        );
    }

    #[test]
    fn parses_valid_stage_event_with_metrics() {
        let event = parse_event(json!({
            "type": "stage",
            "voiceSessionId": " session-1 ",
            "stage": "vad",
            "state": "starting",
            "atMs": 12,
            "frameCount": 10,
            "framesPerSecond": 50.129,
            "rms": 0.1255,
            "durationMs": 999.999,
            "textLength": 3,
            "reasonCode": "cold.start",
        }))
        .expect("valid stage event");
        assert_eq!(
            event,
            LiveVoiceWorkerEvent::Stage {
                voice_session_id: "session-1".to_string(),
                stage: StageKind::Vad,
                state: "starting".to_string(),
                at_ms: 12,
                frame_count: Some(10.0),
                frames_per_second: Some(50.13),
                rms: Some(0.13),
                duration_ms: Some(1000.0),
                text_length: Some(3.0),
                reason_code: Some("cold.start".to_string()),
            }
        );
    }

    #[test]
    fn parses_final_and_model_utterances_with_trim() {
        let event = parse_event(json!({
            "type": "final-utterance",
            "voiceSessionId": "s",
            "text": "  hello world \n",
            "detectedLanguage": " en ",
            "atMs": 0,
        }))
        .expect("valid final utterance");
        assert_eq!(
            event,
            LiveVoiceWorkerEvent::FinalUtterance {
                voice_session_id: "s".to_string(),
                text: "hello world".to_string(),
                detected_language: Some("en".to_string()),
                at_ms: 0,
            }
        );

        let model = parse_event(json!({
            "type": "model-utterance",
            "voiceSessionId": "s",
            "text": "\u{feff}reply\u{feff}",
            "atMs": 1,
        }))
        .expect("valid model utterance");
        assert_eq!(
            model,
            LiveVoiceWorkerEvent::ModelUtterance {
                voice_session_id: "s".to_string(),
                text: "reply".to_string(),
                at_ms: 1,
            }
        );
    }

    #[test]
    fn rejects_unknown_and_malformed_events() {
        assert!(parse_event(json!(["not", "an", "object"])).is_err());
        assert!(parse_event(json!({"type": "mystery", "voiceSessionId": "s", "atMs": 0})).is_err());
        assert!(
            parse_event(json!({"type": "user-speech-started", "voiceSessionId": "s"})).is_err()
        );
        assert!(
            parse_event(
                json!({"type": "transport", "voiceSessionId": "s", "atMs": 0, "state": "paused"})
            )
            .is_err()
        );
        assert!(
            parse_event(json!({"type": "stage", "voiceSessionId": "s", "atMs": 0, "stage": "nope", "state": "ok"}))
                .is_err()
        );
    }

    #[test]
    fn rejects_raw_audio_keys() {
        for key in [
            "audio",
            "pcm16",
            "webmChunk",
            "opusFrame",
            "buffer",
            "bytes",
            "base64",
        ] {
            let mut value = json!({
                "type": "user-speech-started",
                "voiceSessionId": "s",
                "atMs": 0,
            });
            value
                .as_object_mut()
                .expect("object")
                .insert(key.to_string(), json!("x"));
            assert!(parse_event(value).is_err(), "key {key} should be rejected");
        }
        let command =
            json!({"type": "speak", "voiceSessionId": "s", "text": "hi", "audioLength": 2});
        assert!(parse_command(command).is_err());
    }

    #[test]
    fn enforces_utf16_id_bound() {
        let at_bound = "a".repeat(160);
        assert!(
            parse_event(json!({
                "type": "user-speech-started",
                "voiceSessionId": at_bound,
                "atMs": 0,
            }))
            .is_ok()
        );

        let over = "a".repeat(161);
        assert!(
            parse_event(json!({
                "type": "user-speech-started",
                "voiceSessionId": over,
                "atMs": 0,
            }))
            .is_err()
        );

        // Astral characters count as two UTF-16 code units.
        let eighty_astral = "😀".repeat(80);
        assert_eq!(utf16_len(&eighty_astral), 160);
        assert!(
            parse_event(json!({
                "type": "user-speech-started",
                "voiceSessionId": eighty_astral,
                "atMs": 0,
            }))
            .is_ok()
        );

        let eighty_one_astral = "😀".repeat(81);
        assert!(
            parse_event(json!({
                "type": "user-speech-started",
                "voiceSessionId": eighty_one_astral,
                "atMs": 0,
            }))
            .is_err()
        );
    }

    #[test]
    fn enforces_utf16_text_and_language_bounds() {
        let long = "😀".repeat(6_001); // 12,002 UTF-16 code units
        let event = parse_event(json!({
            "type": "final-utterance",
            "voiceSessionId": "s",
            "text": long,
            "detectedLanguage": "x".repeat(40),
            "atMs": 0,
        }))
        .expect("long text is truncated");
        let LiveVoiceWorkerEvent::FinalUtterance {
            text,
            detected_language,
            ..
        } = event
        else {
            panic!("expected final utterance");
        };
        assert_eq!(utf16_len(&text), 12_000);
        assert_eq!(text, "😀".repeat(6_000));
        assert_eq!(detected_language.as_deref(), Some("x".repeat(35).as_str()));
    }

    #[test]
    fn enforces_stage_state_bound_and_charset() {
        assert!(
            parse_event(json!({
                "type": "stage",
                "voiceSessionId": "s",
                "stage": "stt",
                "state": "a".repeat(48),
                "atMs": 0,
            }))
            .is_ok()
        );
        assert!(
            parse_event(json!({
                "type": "stage",
                "voiceSessionId": "s",
                "stage": "stt",
                "state": "a".repeat(49),
                "atMs": 0,
            }))
            .is_err()
        );
        assert!(
            parse_event(json!({
                "type": "stage",
                "voiceSessionId": "s",
                "stage": "stt",
                "state": "has space",
                "atMs": 0,
            }))
            .is_err()
        );
    }

    #[test]
    fn validates_timestamps_and_metrics() {
        assert!(
            parse_event(json!({"type": "user-speech-started", "voiceSessionId": "s", "atMs": -1}))
                .is_err()
        );
        assert!(
            parse_event(json!({"type": "user-speech-started", "voiceSessionId": "s", "atMs": "5"}))
                .is_err()
        );
        assert!(
            parse_event(json!({"type": "stage", "voiceSessionId": "s", "stage": "vad", "state": "ok", "atMs": 0, "rms": -0.1}))
                .is_err()
        );
        assert!(
            parse_event(json!({"type": "stage", "voiceSessionId": "s", "stage": "vad", "state": "ok", "atMs": 0, "rms": null}))
                .is_err()
        );
        // Absent metrics stay absent; zeros are allowed.
        let event = parse_event(json!({
            "type": "stage",
            "voiceSessionId": "s",
            "stage": "vad",
            "state": "ok",
            "atMs": 0,
            "rms": 0,
        }))
        .expect("zero metric");
        assert!(matches!(
            event,
            LiveVoiceWorkerEvent::Stage { rms: Some(0.0), .. }
        ));
    }

    #[test]
    fn reason_code_falls_back_to_none() {
        for code in ["".to_string(), "has space".to_string(), "x".repeat(65)] {
            let event = parse_event(json!({
                "type": "health",
                "state": "degraded",
                "atMs": 0,
                "reasonCode": code,
            }))
            .expect("health still parses");
            assert!(matches!(
                event,
                LiveVoiceWorkerEvent::Health {
                    reason_code: None,
                    ..
                }
            ));
        }
    }

    #[test]
    fn parses_and_roundtrips_commands() {
        let speak = LiveVoiceWorkerCommand::Speak {
            voice_session_id: " session ".to_string(),
            text: "  hello  ".to_string(),
        };
        let serialized = serialize_worker_command(&speak).expect("serializes");
        assert_eq!(
            serialized,
            r#"{"type":"speak","voiceSessionId":"session","text":"hello"}"#
        );
        assert_eq!(
            parse_worker_command(&serde_json::from_str(&serialized).unwrap()),
            Ok(LiveVoiceWorkerCommand::Speak {
                voice_session_id: "session".to_string(),
                text: "hello".to_string(),
            })
        );

        assert_eq!(
            serialize_worker_command(&LiveVoiceWorkerCommand::StopSpeaking),
            Ok(r#"{"type":"stop-speaking"}"#.to_string())
        );
        assert_eq!(
            serialize_worker_command(&LiveVoiceWorkerCommand::Shutdown),
            Ok(r#"{"type":"shutdown"}"#.to_string())
        );
    }

    #[test]
    fn rejects_invalid_commands() {
        assert!(
            parse_command(json!({"type": "speak", "voiceSessionId": "s", "text": "   "})).is_err()
        );
        assert!(
            parse_command(json!({"type": "speak", "voiceSessionId": "a".repeat(161), "text": "x"}))
                .is_err()
        );
        assert!(parse_command(json!({"type": "unknown"})).is_err());
        assert!(parse_command(json!(42)).is_err());

        let overlong = LiveVoiceWorkerCommand::Speak {
            voice_session_id: "a".repeat(161),
            text: "x".to_string(),
        };
        assert!(serialize_worker_command(&overlong).is_err());
    }
}
