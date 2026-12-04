//! Native, non-realtime voice services.
//!
//! Dictation sends audio only to the explicitly configured STT provider. Local
//! warmup never targets hosted providers, and LiveKit/realtime audio remains an
//! optional sidecar owned by the P8.4 control plane.

pub mod duplex_service;
pub mod edge_tts;
pub mod live_control;
pub mod livekit_token;
pub mod native_runtime;
pub mod read_aloud;
pub mod server_artifact;
pub mod server_process;
mod stt_provider;
pub mod transcribe;
pub mod vad_endpoint;
pub mod warmup;
pub mod worker_process;
pub mod worker_protocol;

pub use stt_provider::{
    DecodedVoiceAgentClip, ExistingCloudVoiceSttProvider, MAX_VOICE_AGENT_BASE64_CHARS,
    VoiceSttProvider, VoiceSttProviderId, VoiceSttProviderRegistry, VoiceSttProviderRequest,
    VoiceSttSettings, decode_voice_agent_clip, transcribe_voice_agent_clip,
    transcribe_voice_agent_clip_with_registry,
};
pub use transcribe::{
    VoiceTranscribeRequest, VoiceTranscriber, VoiceTranscriptionResult, resolve_transcription_url,
    transcribe_voice,
};
pub use warmup::{
    LocalVoiceWarmup, ReqwestVoiceWarmupTransport, VoiceKeepalive, VoiceKeepaliveTarget,
    VoiceServerHealth, VoiceWarmupTransport, is_local_dictation_server, silent_wav,
    warm_local_voice,
};
