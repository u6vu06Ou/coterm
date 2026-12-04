//! Explicit boundary for typed AgentApi voice and persistent Live Voice.
//!
//! Typed turns use the supplied native orchestrator. Persistent Live Voice and
//! transcription remain feature-off until their later ports, never mock success.

use std::sync::Arc;

use coterm_contracts::ErrorEnvelope;
use coterm_core::AgentApiVoiceOrchestrator;
use serde_json::Value;

use crate::{CommandRouter, live_voice::NativePersistentVoice};

pub(crate) fn register_voice_boundary_commands(
    router: &CommandRouter,
    voice: Option<Arc<AgentApiVoiceOrchestrator>>,
    persistent_voice: Option<NativePersistentVoice>,
) -> Result<(), ErrorEnvelope> {
    if let Some(voice) = voice {
        let turn_voice = voice.clone();
        router.register("agentapi:voice-turn", move |input| {
            let voice = turn_voice.clone();
            async move {
                let utterance = input
                    .get("input")
                    .and_then(Value::as_object)
                    .and_then(|input| input.get("utterance"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ErrorEnvelope::new("VOICE_INPUT_INVALID", "Invalid voice utterance.")
                    })?;
                let result = voice.turn(utterance).await.map_err(|error| {
                    ErrorEnvelope::new("VOICE_INPUT_INVALID", error.to_string())
                })?;
                serde_json::to_value(result).map_err(|_| {
                    ErrorEnvelope::new("SERIALIZATION_FAILED", "Voice-turn serialization failed.")
                })
            }
        })?;
        router.register("agentapi:voice-interrupt", move |_| {
            let voice = voice.clone();
            async move {
                serde_json::to_value(voice.interrupt()).map_err(|_| {
                    ErrorEnvelope::new(
                        "SERIALIZATION_FAILED",
                        "Voice-interrupt serialization failed.",
                    )
                })
            }
        })?;
    } else {
        for command in ["agentapi:voice-turn", "agentapi:voice-interrupt"] {
            router.register(command, move |_| async move {
                Err(ErrorEnvelope::new(
                    "VOICE_UNAVAILABLE",
                    "Agent voice orchestration is unavailable.",
                ))
            })?;
        }
    }
    if let Some(persistent_voice) = persistent_voice {
        crate::live_voice::register_persistent_voice_command(router, persistent_voice)?;
    } else {
        router.register("voice:live-session", move |_| async move {
            Err(ErrorEnvelope::new(
                "VOICE_UNAVAILABLE",
                "Persistent Live Voice is unavailable.",
            ))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::register_voice_boundary_commands;
    use crate::CommandRouter;

    #[tokio::test]
    async fn voice_boundary_unavailable_services_fail_closed() {
        let router = CommandRouter::default();
        register_voice_boundary_commands(&router, None, None).expect("voice boundary registration");

        for (command, input, message) in [
            (
                "agentapi:voice-turn",
                json!({"input":{"utterance":"status"}}),
                "Agent voice orchestration is unavailable.",
            ),
            (
                "agentapi:voice-interrupt",
                json!({}),
                "Agent voice orchestration is unavailable.",
            ),
            (
                "voice:live-session",
                json!({"input":{"action":"start"}}),
                "Persistent Live Voice is unavailable.",
            ),
        ] {
            let error = router
                .invoke(command, input)
                .await
                .expect_err("feature-off voice commands must never mock success");
            assert_eq!(error.error.code, "VOICE_UNAVAILABLE", "{command}");
            assert_eq!(error.error.message, message, "{command}");
            assert_eq!(error.error.details, None, "{command}");
        }

        // This slice does not claim the P8.3 transcription boundary is ported.
        let transcription = router
            .invoke(
                "voice:agent-transcribe",
                json!({"input":{"audioBase64":"AAAA","mimeType":"audio/webm","lang":"zh-TW"}}),
            )
            .await
            .expect_err("STT remains outside this orchestration-only slice");
        assert_eq!(transcription.error.code, "COMMAND_UNAVAILABLE");
    }
}
