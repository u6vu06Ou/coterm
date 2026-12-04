use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use coterm_contracts::dto::{
    AgentApiVoiceTurnResult, AgentApiVoiceTurnSource, LiveVoiceJoinInfo, VoiceContextSnapshot,
    VoicePipelineSnapshot, VoicePipelineStageRecord, VoiceResponseLanguage, VoiceSessionRecord,
    VoiceSessionStatus, VoiceSttLanguageMode, VoiceTurnRole, VoiceTurnSource,
};
use coterm_storage::{AppendVoiceTurnInput, Repository, UpdateVoiceSessionContextInput};
use coterm_voice::live_control::{
    PersistentVoiceAgent, PersistentVoiceLiveGateway, PersistentVoiceSessionController,
    PersistentVoiceSurface, SharedVoiceRepository, StartPersistentVoiceSessionInput,
    VoiceContextBuilder, parse_voice_session_command,
};
use coterm_voice::livekit_token::{
    IssueLiveVoiceTokenInput, LIVE_VOICE_TOKEN_TTL_SECONDS, agent_identity_for_session,
    issue_live_voice_token_at, live_voice_room_name, user_identity_for_session,
};
use coterm_voice::vad_endpoint::{
    DEFAULT_VAD_ENDPOINT_OPTIONS, VadEndpointController, VadEndpointEvent, VadEndpointOptions,
    VadEndpointReason,
};
use serde_json::{Value, json};

struct FakeAgent {
    utterances: Mutex<Vec<String>>,
    interrupts: AtomicUsize,
    answer: bool,
}

#[async_trait]
impl PersistentVoiceAgent for FakeAgent {
    async fn turn(&self, utterance: &str) -> Result<Option<AgentApiVoiceTurnResult>, String> {
        self.utterances
            .lock()
            .expect("utterances")
            .push(utterance.to_owned());
        Ok(self.answer.then(|| AgentApiVoiceTurnResult {
            epoch: 1,
            text: format!("answer:{utterance}"),
            source: AgentApiVoiceTurnSource::Fast,
            spoken: true,
            target_terminal_id: None,
            target_title: None,
            clarification: None,
        }))
    }

    fn interrupt(&self) {
        self.interrupts.fetch_add(1, Ordering::SeqCst);
    }
}

fn controller(
    answer: bool,
) -> (
    SharedVoiceRepository,
    Arc<PersistentVoiceSessionController>,
    Arc<FakeAgent>,
) {
    let repository = Arc::new(Mutex::new(
        Repository::open_in_memory().expect("repository"),
    ));
    let agent = Arc::new(FakeAgent {
        utterances: Mutex::new(Vec::new()),
        interrupts: AtomicUsize::new(0),
        answer,
    });
    let tick = Arc::new(AtomicU64::new(0));
    let controller = PersistentVoiceSessionController::new(Arc::clone(&repository), agent.clone())
        .with_clock(move || {
            let value = tick.fetch_add(1, Ordering::SeqCst);
            format!("2026-08-15T12:00:00.{value:03}Z")
        });
    (repository, Arc::new(controller), agent)
}

fn token_input(ttl_seconds: Option<u64>) -> IssueLiveVoiceTokenInput {
    IssueLiveVoiceTokenInput {
        voice_session_id: "vs-abc123".to_owned(),
        api_key: "k".repeat(32),
        api_secret: "s".repeat(40),
        identity: user_identity_for_session("vs-abc123").expect("identity"),
        ttl_seconds,
    }
}

fn decode_segment(token: &str, index: usize) -> Value {
    let segment = token.split('.').nth(index).expect("JWT segment");
    let bytes = URL_SAFE_NO_PAD.decode(segment).expect("base64url JSON");
    serde_json::from_slice(&bytes).expect("JWT JSON")
}

#[test]
fn live_control_plane_token_uses_native_hs256_grants_and_bounded_identities() {
    assert_eq!(live_voice_room_name("vs-abc123"), "voice-vs-abc123");
    assert_eq!(
        agent_identity_for_session("vs-abc123").expect("agent"),
        "agent-vs-abc123"
    );
    let token = issue_live_voice_token_at(token_input(None), 1_700_000_000).expect("token");
    let header = decode_segment(&token, 0);
    let claims = decode_segment(&token, 1);
    assert_eq!(header["alg"], "HS256");
    assert_eq!(claims["sub"], "user-vs-abc123");
    assert_eq!(claims["video"]["room"], "voice-vs-abc123");
    assert_eq!(claims["video"]["roomJoin"], true);
    assert_eq!(claims["video"]["canPublish"], true);
    assert_eq!(claims["video"]["canSubscribe"], true);
    assert_eq!(
        claims["exp"].as_i64().expect("exp") - claims["iat"].as_i64().expect("iat"),
        i64::try_from(LIVE_VOICE_TOKEN_TTL_SECONDS).expect("ttl")
    );
    let custom = issue_live_voice_token_at(token_input(Some(60)), 1_700_000_000).expect("custom");
    let custom_claims = decode_segment(&custom, 1);
    assert_eq!(
        custom_claims["exp"].as_i64().expect("exp") - custom_claims["iat"].as_i64().expect("iat"),
        60
    );
    let error = issue_live_voice_token_at(
        IssueLiveVoiceTokenInput {
            voice_session_id: "   ".to_owned(),
            ..token_input(None)
        },
        1_700_000_000,
    )
    .expect_err("blank session rejected");
    assert!(error.to_string().contains("invalid"));
}

#[tokio::test]
async fn live_control_plane_controller_owns_mute_reconnect_barge_in_and_turns() {
    let (repository, controller, agent) = controller(true);
    let session = controller
        .start(StartPersistentVoiceSessionInput::default())
        .expect("start");
    assert_eq!(session.status, VoiceSessionStatus::Listening);
    assert_eq!(session.stt_language_mode, VoiceSttLanguageMode::Auto);
    assert_eq!(session.response_language, VoiceResponseLanguage::ZhTw);
    assert_eq!(
        controller.mute(&session.id).expect("mute").status,
        VoiceSessionStatus::Muted
    );
    assert_eq!(
        controller
            .user_speech_started(&session.id)
            .expect("muted speech")
            .status,
        VoiceSessionStatus::Muted
    );
    assert_eq!(agent.interrupts.load(Ordering::SeqCst), 0);
    assert_eq!(
        controller.unmute(&session.id).expect("unmute").status,
        VoiceSessionStatus::Listening
    );
    assert_eq!(
        controller
            .mark_reconnecting(&session.id)
            .expect("reconnecting")
            .status,
        VoiceSessionStatus::Reconnecting
    );
    assert_eq!(
        controller
            .mark_reconnected(&session.id)
            .expect("reconnected")
            .status,
        VoiceSessionStatus::Listening
    );
    controller
        .user_speech_started(&session.id)
        .expect("barge in");
    assert_eq!(agent.interrupts.load(Ordering::SeqCst), 1);
    let turn = controller
        .submit_utterance(&session.id, "  status  ")
        .await
        .expect("turn")
        .expect("answer");
    assert_eq!(turn.text, "answer:status");
    assert_eq!(
        agent.utterances.lock().expect("utterances").as_slice(),
        ["status"]
    );
    assert_eq!(
        controller.get(&session.id).expect("speaking").status,
        VoiceSessionStatus::Speaking
    );
    assert_eq!(
        controller
            .reply_finished(&session.id)
            .expect("finished")
            .status,
        VoiceSessionStatus::Listening
    );
    let turns = repository
        .lock()
        .expect("repository")
        .list_recent_voice_turns(&session.id, 20)
        .expect("turns");
    assert_eq!(
        turns.iter().map(|turn| turn.role).collect::<Vec<_>>(),
        [VoiceTurnRole::User, VoiceTurnRole::Agentapi]
    );
    assert_eq!(
        controller.end(&session.id).expect("end").status,
        VoiceSessionStatus::Ended
    );
    assert!(
        controller
            .end(&session.id)
            .expect("idempotent end")
            .ended_at
            .is_some()
    );
    controller.mute(&session.id).expect_err("ended stays ended");
}

#[tokio::test]
async fn live_control_plane_interrupted_turn_and_gemini_records_obey_session_state() {
    let (_repository, controller, _agent) = controller(false);
    let session = controller
        .start(StartPersistentVoiceSessionInput::default())
        .expect("start");
    assert_eq!(
        controller
            .submit_utterance(&session.id, "stop")
            .await
            .expect("null turn"),
        None
    );
    assert_eq!(
        controller.get(&session.id).expect("listening").status,
        VoiceSessionStatus::Listening
    );
    controller
        .record_user_utterance(&session.id, " Gemini input ")
        .expect("Gemini user");
    assert_eq!(
        controller.get(&session.id).expect("thinking").status,
        VoiceSessionStatus::Thinking
    );
    controller
        .record_model_reply(&session.id, " Gemini output ")
        .expect("Gemini reply");
    assert_eq!(
        controller.get(&session.id).expect("speaking").status,
        VoiceSessionStatus::Speaking
    );
    controller.mute(&session.id).expect("mute");
    controller
        .submit_utterance(&session.id, "must reject")
        .await
        .expect_err("muted utterance");
}

#[test]
fn live_control_plane_surface_rejects_audio_and_oversized_utf16_text() {
    let audio = parse_voice_session_command(&json!({"action":"start","audioBase64":"AAAA"}))
        .expect_err("audio forbidden");
    assert!(audio.to_string().contains("Raw audio"));
    let bytes_alias = parse_voice_session_command(&json!({"action":"start","metadataBytes":1}))
        .expect_err("audio-shaped aliases forbidden");
    assert!(bytes_alias.to_string().contains("Raw audio"));
    let oversized = "😀".repeat(6_001);
    let error = parse_voice_session_command(&json!({
        "action":"utterance", "voiceSessionId":"vs-1", "text":oversized
    }))
    .expect_err("UTF-16 length exceeds 12,000");
    assert!(error.to_string().contains("utterance"));
}

#[tokio::test]
async fn live_control_plane_surface_routes_trimmed_utterance_and_preserves_null_turn() {
    let (_repository, controller, _agent) = controller(false);
    let surface = PersistentVoiceSurface::new(controller);
    let started = surface
        .handle(&json!({"action":"start"}))
        .await
        .expect("start");
    let start_json = serde_json::to_value(&started).expect("start JSON");
    assert!(start_json.get("live").is_none());
    assert!(start_json.get("diagnostics").is_none());
    let result = surface
        .handle(&json!({
            "action":"utterance", "voiceSessionId":started.session.id, "text":"  hello  "
        }))
        .await
        .expect("utterance");
    assert_eq!(result.turn, Some(None));
    let result_json = serde_json::to_value(result).expect("utterance JSON");
    assert!(result_json.get("turn").expect("explicit turn").is_null());
    assert!(result_json.get("live").is_none());
}

struct FallbackGateway;

#[async_trait]
impl PersistentVoiceLiveGateway for FallbackGateway {
    async fn attach(&self, _session: VoiceSessionRecord) -> Option<LiveVoiceJoinInfo> {
        None
    }

    fn fallback_reason(&self) -> Option<String> {
        Some("LiveKit unavailable".to_owned())
    }

    fn diagnostics(&self, voice_session_id: &str) -> Option<VoicePipelineSnapshot> {
        Some(VoicePipelineSnapshot {
            voice_session_id: voice_session_id.to_owned(),
            updated_at_ms: 1.0,
            stages: BTreeMap::from([(
                "transport".to_owned(),
                VoicePipelineStageRecord {
                    state: "chunked".to_owned(),
                    at_ms: 1.0,
                    frame_count: None,
                    frames_per_second: None,
                    rms: None,
                    duration_ms: None,
                    text_length: None,
                    reason_code: Some("live-unavailable".to_owned()),
                },
            )]),
        })
    }
}

#[tokio::test]
async fn live_control_plane_gateway_degrades_with_safe_diagnostics_and_explicit_nulls() {
    let (_repository, controller, _agent) = controller(true);
    let surface =
        PersistentVoiceSurface::new(controller).with_live_gateway(Arc::new(FallbackGateway));
    let result = surface
        .handle(&json!({"action":"start"}))
        .await
        .expect("degraded start");
    assert_eq!(result.live, Some(None));
    assert_eq!(
        result.live_fallback_reason,
        Some(Some("LiveKit unavailable".to_owned()))
    );
    assert_eq!(
        result
            .diagnostics
            .as_ref()
            .and_then(|value| value.as_ref())
            .and_then(|value| value.stages.get("transport"))
            .and_then(|stage| stage.reason_code.as_deref()),
        Some("live-unavailable")
    );
    let json = serde_json::to_value(&result).expect("fallback JSON");
    assert!(json["live"].is_null());
    let fetched = surface
        .handle(&json!({
            "action":"get", "voiceSessionId":result.session.id
        }))
        .await
        .expect("get");
    assert!(fetched.diagnostics.is_some());
}

#[test]
fn live_control_plane_context_remains_bounded_after_many_turns() {
    let repository = Arc::new(Mutex::new(
        Repository::open_in_memory().expect("repository"),
    ));
    repository
        .lock()
        .expect("repository")
        .create_voice_session(coterm_storage::CreateVoiceSessionInput {
            id: Some("vs-context".to_owned()),
            transport: "pending-livekit".to_owned(),
            stt_language_mode: VoiceSttLanguageMode::Auto,
            response_language: VoiceResponseLanguage::ZhTw,
            now: Some("2026-08-15T12:00:00.000Z".to_owned()),
        })
        .expect("create");
    repository
        .lock()
        .expect("repository")
        .update_voice_session_context(UpdateVoiceSessionContextInput {
            id: "vs-context".to_owned(),
            rolling_summary: Some(format!("{}😀", "S".repeat(10_000))),
            current_topic: Some(Some("Coterm".to_owned())),
            ..UpdateVoiceSessionContextInput::default()
        })
        .expect("context");
    for index in 0..120 {
        repository
            .lock()
            .expect("repository")
            .append_voice_turn(AppendVoiceTurnInput {
                id: Some(format!("turn-{index:03}")),
                voice_session_id: "vs-context".to_owned(),
                role: VoiceTurnRole::User,
                text: format!("turn-{index}-{}", "x".repeat(2_500)),
                source: VoiceTurnSource::Supervisor,
                terminal_id: None,
                created_at: Some(format!("2026-08-15T12:01:{index:03}Z")),
            })
            .expect("turn");
    }
    let context: VoiceContextSnapshot = VoiceContextBuilder::new(repository)
        .build("vs-context")
        .expect("bounded context");
    assert_eq!(context.recent_turns.len(), 16);
    assert_eq!(context.rolling_summary.encode_utf16().count(), 8_000);
    assert_eq!(context.rolling_summary.chars().last(), Some('S'));
    assert!(
        context
            .recent_turns
            .iter()
            .all(|turn| turn.text.encode_utf16().count() == 2_000)
    );
    assert_eq!(context.current_topic.as_deref(), Some("Coterm"));
}

#[test]
fn live_control_plane_vad_preserves_normal_pauses() {
    const { assert!(DEFAULT_VAD_ENDPOINT_OPTIONS.silence_ms >= 800) };
    let mut endpoint = VadEndpointController::new(VadEndpointOptions {
        silence_ms: Some(900),
        ..VadEndpointOptions::default()
    });
    assert_eq!(
        endpoint.observe(true, 0),
        [VadEndpointEvent::SpeechStarted { at_ms: 0 }]
    );
    assert!(endpoint.observe(true, 400).is_empty());
    assert!(endpoint.observe(false, 1_150).is_empty());
    assert_eq!(
        endpoint.observe(false, 1_300),
        [VadEndpointEvent::UtteranceEnded {
            at_ms: 1_300,
            duration_ms: 1_300,
            reason: VadEndpointReason::Silence,
        }]
    );
}

#[test]
fn live_control_plane_vad_bounds_runaway_utterance_and_clamps_options() {
    let mut endpoint = VadEndpointController::new(VadEndpointOptions {
        max_utterance_ms: Some(1),
        silence_ms: Some(999_999),
        ..VadEndpointOptions::default()
    });
    endpoint.observe(true, 100);
    assert_eq!(
        endpoint.observe(true, 5_100),
        [VadEndpointEvent::UtteranceEnded {
            at_ms: 5_100,
            duration_ms: 5_000,
            reason: VadEndpointReason::MaxDuration,
        }]
    );
    endpoint.reset();
    assert!(endpoint.observe(false, 0).is_empty());
}
