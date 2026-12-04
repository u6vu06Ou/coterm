//! Audio-free endpointing shared by chunked capture and the optional worker.
//! Only timestamps and state are retained; PCM never enters this controller.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VadEndpointOptions {
    /// Conservative initial value so normal Chinese pauses do not cut early.
    pub silence_ms: Option<i64>,
    pub min_speech_ms: Option<i64>,
    pub max_utterance_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultVadEndpointOptions {
    pub silence_ms: i64,
    pub min_speech_ms: i64,
    pub max_utterance_ms: i64,
}

pub const DEFAULT_VAD_ENDPOINT_OPTIONS: DefaultVadEndpointOptions = DefaultVadEndpointOptions {
    silence_ms: 900,
    min_speech_ms: 180,
    max_utterance_ms: 45_000,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VadEndpointReason {
    Silence,
    MaxDuration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum VadEndpointEvent {
    SpeechStarted {
        #[serde(rename = "atMs")]
        at_ms: i64,
    },
    UtteranceEnded {
        #[serde(rename = "atMs")]
        at_ms: i64,
        #[serde(rename = "durationMs")]
        duration_ms: i64,
        reason: VadEndpointReason,
    },
}

pub struct VadEndpointController {
    silence_ms: i64,
    min_speech_ms: i64,
    max_utterance_ms: i64,
    speech_started_at: Option<i64>,
    last_speech_at: Option<i64>,
    speaking: bool,
}

impl VadEndpointController {
    pub fn new(options: VadEndpointOptions) -> Self {
        Self {
            silence_ms: options
                .silence_ms
                .unwrap_or(DEFAULT_VAD_ENDPOINT_OPTIONS.silence_ms)
                .clamp(300, 5_000),
            min_speech_ms: options
                .min_speech_ms
                .unwrap_or(DEFAULT_VAD_ENDPOINT_OPTIONS.min_speech_ms)
                .clamp(0, 2_000),
            max_utterance_ms: options
                .max_utterance_ms
                .unwrap_or(DEFAULT_VAD_ENDPOINT_OPTIONS.max_utterance_ms)
                .clamp(5_000, 120_000),
            speech_started_at: None,
            last_speech_at: None,
            speaking: false,
        }
    }

    pub fn observe(&mut self, speech: bool, at_ms: i64) -> Vec<VadEndpointEvent> {
        let at_ms = at_ms.max(0);
        let mut events = Vec::new();
        if speech {
            self.last_speech_at = Some(at_ms);
            if !self.speaking {
                self.speaking = true;
                self.speech_started_at = Some(at_ms);
                events.push(VadEndpointEvent::SpeechStarted { at_ms });
            }
        }
        if self.speaking
            && let Some(started_at) = self.speech_started_at
        {
            let duration_ms = at_ms - started_at;
            if duration_ms >= self.max_utterance_ms {
                events.push(self.finish(at_ms, VadEndpointReason::MaxDuration));
                return events;
            }
            if !speech
                && let Some(last_speech_at) = self.last_speech_at
                && duration_ms >= self.min_speech_ms
                && at_ms - last_speech_at >= self.silence_ms
            {
                events.push(self.finish(at_ms, VadEndpointReason::Silence));
            }
        }
        events
    }

    pub fn reset(&mut self) {
        self.speech_started_at = None;
        self.last_speech_at = None;
        self.speaking = false;
    }

    fn finish(&mut self, at_ms: i64, reason: VadEndpointReason) -> VadEndpointEvent {
        let started_at = self.speech_started_at.unwrap_or(at_ms);
        let event = VadEndpointEvent::UtteranceEnded {
            at_ms,
            duration_ms: (at_ms - started_at).max(0),
            reason,
        };
        self.reset();
        event
    }
}

impl Default for VadEndpointController {
    fn default() -> Self {
        Self::new(VadEndpointOptions::default())
    }
}
