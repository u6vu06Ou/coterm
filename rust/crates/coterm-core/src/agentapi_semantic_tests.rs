use std::sync::{Arc, Mutex};

use coterm_contracts::dto::{
    AgentApiAgentIdentity, AgentApiBackend, AgentApiHarness, AgentApiPendingInteraction,
    AgentApiPendingInteractionOption, AgentApiPendingInteractionType, AgentApiSemanticSource,
};

use crate::{
    AgentApiSemanticTurnStatus, PendingInteractionStore, SemanticObservedAt,
    SemanticProjectionMeta, SemanticTaskPatch, SemanticTurnPatch, SessionSemanticStore,
    semantic_source_rank,
};

const TERMINAL: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const AT: &str = "2026-08-15T01:00:00.000Z";
const NOW_MS: f64 = 1_786_755_610_000.0;

fn identity() -> AgentApiAgentIdentity {
    AgentApiAgentIdentity {
        harness: AgentApiHarness::CodexCli,
        backend: AgentApiBackend::Glm,
        model: Some("my-glm-flash".to_owned()),
        profile: Some("codex-local-main".to_owned()),
    }
}

fn task(summary: Option<&str>) -> SemanticTaskPatch {
    SemanticTaskPatch {
        summary: Some(summary.map(str::to_owned)),
        ..SemanticTaskPatch::default()
    }
}

fn turn(status: AgentApiSemanticTurnStatus, summary: Option<&str>) -> SemanticTurnPatch {
    SemanticTurnPatch {
        status: Some(Some(status)),
        summary: Some(summary.map(str::to_owned)),
        ..SemanticTurnPatch::default()
    }
}

fn meta(source: AgentApiSemanticSource, confidence: f64, at: &str) -> SemanticProjectionMeta {
    SemanticProjectionMeta {
        source,
        confidence,
        observed_at: Some(SemanticObservedAt::from(at)),
    }
}

fn pending(id: &str, terminal_id: &str, created_at: &str) -> AgentApiPendingInteraction {
    AgentApiPendingInteraction {
        id: id.to_owned(),
        terminal_id: terminal_id.to_owned(),
        native_session_id: None,
        turn_id: None,
        interaction_type: AgentApiPendingInteractionType::Choice,
        prompt: "Choose one".to_owned(),
        options: vec![
            AgentApiPendingInteractionOption {
                id: "1".to_owned(),
                label: "One".to_owned(),
                description: None,
            },
            AgentApiPendingInteractionOption {
                id: "2".to_owned(),
                label: "Two".to_owned(),
                description: Some("second".to_owned()),
            },
        ],
        source: AgentApiSemanticSource::ProviderEvent,
        created_at: created_at.to_owned(),
    }
}

#[test]
fn agentapi_semantic_stores_pending_replaces_sorts_clones_and_resolves() {
    let store = PendingInteractionStore::new();
    store.set(pending("later", TERMINAL, "2026-08-15T01:00:01.000Z"));
    store.set(pending(
        "first",
        "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
        "2026-08-15T01:00:00.000Z",
    ));
    store.set(pending("replacement", TERMINAL, "2026-08-15T01:00:02.000Z"));

    let active = store.get_active();
    assert_eq!(active.len(), 2);
    assert_eq!(active[0].id, "first");
    assert_eq!(active[1].id, "replacement");

    let mut detached = store.get_by_terminal(TERMINAL).unwrap();
    detached.options[0].label = "mutated".to_owned();
    assert_eq!(
        store.get_by_terminal(TERMINAL).unwrap().options[0].label,
        "One"
    );

    store.resolve("replacement");
    assert!(store.get_by_terminal(TERMINAL).is_none());
    store.set(pending("by-terminal", TERMINAL, AT));
    store.resolve_by_terminal(TERMINAL);
    assert!(store.get_by_terminal(TERMINAL).is_none());
    store.set(pending("clear", TERMINAL, AT));
    store.clear_for_terminal(TERMINAL);
    assert!(store.get_active().iter().all(|entry| entry.id == "first"));

    let wire = serde_json::to_value(pending("wire", TERMINAL, AT)).unwrap();
    assert!(wire.get("nativeSessionId").is_none());
    assert!(wire.get("turnId").is_none());
    assert_eq!(wire["type"], "choice");
    assert_eq!(wire["options"][1]["description"], "second");
    let with_nulls = AgentApiPendingInteraction {
        native_session_id: Some(None),
        turn_id: Some(None),
        ..pending("wire-null", TERMINAL, AT)
    };
    let wire_nulls = serde_json::to_value(with_nulls.clone()).unwrap();
    assert!(wire_nulls.get("nativeSessionId").unwrap().is_null());
    assert!(wire_nulls.get("turnId").unwrap().is_null());
    assert_eq!(
        serde_json::from_value::<AgentApiPendingInteraction>(wire_nulls).unwrap(),
        with_nulls
    );
}

#[test]
fn agentapi_semantic_stores_semantic_identity_and_domains_are_addressable() {
    let store = SessionSemanticStore::with_clock(|| NOW_MS);
    assert!(store.get(TERMINAL).is_none());
    assert!(store.update_identity(TERMINAL, identity(), Some(AT.into())));
    assert!(store.update_task(
        TERMINAL,
        SemanticTaskPatch {
            summary: Some(Some("Implement voice routing".to_owned())),
            phase: Some(Some("running".to_owned())),
        },
        meta(AgentApiSemanticSource::ProviderEvent, 0.99, AT),
    ));

    let state = store.get(TERMINAL).unwrap();
    assert_eq!(state.terminal_id, TERMINAL);
    assert_eq!(state.identity, identity());
    assert_eq!(
        state.task.summary.as_deref(),
        Some("Implement voice routing")
    );
    assert_eq!(state.task.phase.as_deref(), Some("running"));
    assert_eq!(state.task.confidence, 0.99);
    assert_eq!(state.last_turn.confidence, 0.0);
    assert_eq!(state.updated_at, "2026-08-15T01:00:10.000Z");
    assert!(store.ensure(TERMINAL).updated_at.ends_with('Z'));
}

#[test]
fn agentapi_semantic_stores_equal_time_precedence_and_newer_observations() {
    assert!(
        semantic_source_rank(AgentApiSemanticSource::ProviderEvent)
            > semantic_source_rank(AgentApiSemanticSource::NativeTranscript)
    );
    assert!(
        semantic_source_rank(AgentApiSemanticSource::NativeTranscript)
            > semantic_source_rank(AgentApiSemanticSource::AgentDetector)
    );
    assert!(
        semantic_source_rank(AgentApiSemanticSource::AgentDetector)
            > semantic_source_rank(AgentApiSemanticSource::ScreenFallback)
    );

    let store = SessionSemanticStore::with_clock(|| NOW_MS);
    store.update_task(
        TERMINAL,
        task(Some("provider")),
        meta(AgentApiSemanticSource::ProviderEvent, 1.0, AT),
    );
    assert!(!store.update_task(
        TERMINAL,
        task(Some("screen")),
        meta(AgentApiSemanticSource::ScreenFallback, 0.5, AT),
    ));
    assert_eq!(
        store.get(TERMINAL).unwrap().task.summary.as_deref(),
        Some("provider")
    );

    assert!(store.update_task(
        TERMINAL,
        task(Some("newer fallback")),
        meta(
            AgentApiSemanticSource::ScreenFallback,
            0.5,
            "2026-08-15T01:01:00.000Z",
        ),
    ));
    assert_eq!(
        store.get(TERMINAL).unwrap().task.summary.as_deref(),
        Some("newer fallback")
    );
}

#[test]
fn agentapi_semantic_stores_stale_turn_cannot_roll_back_and_partial_patch_preserves_fields() {
    let store = SessionSemanticStore::with_clock(|| NOW_MS);
    store.update_last_turn(
        TERMINAL,
        SemanticTurnPatch {
            status: Some(Some(AgentApiSemanticTurnStatus::Completed)),
            summary: Some(Some("new".to_owned())),
            final_text: Some(Some("final".to_owned())),
            completed_at: Some(Some(AT.to_owned())),
        },
        meta(
            AgentApiSemanticSource::NativeTranscript,
            0.9,
            "2026-08-15T01:00:10.000Z",
        ),
    );
    assert!(!store.update_last_turn(
        TERMINAL,
        turn(
            AgentApiSemanticTurnStatus::Running,
            Some("old provider event")
        ),
        meta(AgentApiSemanticSource::ProviderEvent, 1.0, AT),
    ));
    assert!(store.update_last_turn(
        TERMINAL,
        SemanticTurnPatch {
            status: Some(Some(AgentApiSemanticTurnStatus::Running)),
            ..SemanticTurnPatch::default()
        },
        meta(
            AgentApiSemanticSource::ProviderEvent,
            f64::NAN,
            "2026-08-15T01:00:20.000Z",
        ),
    ));
    let state = store.get(TERMINAL).unwrap();
    assert_eq!(
        state.last_turn.status,
        Some(AgentApiSemanticTurnStatus::Running)
    );
    assert_eq!(state.last_turn.summary.as_deref(), Some("new"));
    assert_eq!(state.last_turn.final_text.as_deref(), Some("final"));
    assert_eq!(state.last_turn.confidence, 0.0);
}

#[test]
fn agentapi_semantic_stores_pending_timestamps_and_snapshots_are_isolated() {
    let store = SessionSemanticStore::with_clock(|| NOW_MS);
    store.update_identity(TERMINAL, identity(), Some(AT.into()));
    let interaction = pending("pending", TERMINAL, AT);
    assert!(store.set_pending_interaction(TERMINAL, Some(interaction), Some(AT.into())));
    assert!(!store.set_pending_interaction(
        TERMINAL,
        None,
        Some("2026-08-14T01:00:00.000Z".into()),
    ));
    assert_eq!(
        store.get(TERMINAL).unwrap().pending_interaction.unwrap().id,
        "pending"
    );

    let mut snapshot = store.get(TERMINAL).unwrap();
    snapshot.identity.model = Some("changed".to_owned());
    snapshot.pending_interaction.as_mut().unwrap().options[0].label = "changed".to_owned();
    let fresh = store.get(TERMINAL).unwrap();
    assert_eq!(fresh.identity.model.as_deref(), Some("my-glm-flash"));
    assert_eq!(fresh.pending_interaction.unwrap().options[0].label, "One");
    assert!(
        store.set_pending_interaction(TERMINAL, None, Some("not-a-date".into()),) /* invalid dates fall back to the current clock */
    );
    assert!(store.get(TERMINAL).unwrap().pending_interaction.is_none());
}

#[test]
fn agentapi_semantic_stores_listeners_dispose_clear_and_list_in_insertion_order() {
    let store = SessionSemanticStore::with_clock(|| NOW_MS);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_by_listener = Arc::clone(&seen);
    let unsubscribe = store.on_changed(move |next, previous| {
        seen_by_listener
            .lock()
            .unwrap()
            .push((next.terminal_id, previous.map(|state| state.updated_at)));
    });
    store.ensure(TERMINAL);
    store.ensure("other");
    store.update_identity(TERMINAL, identity(), Some(AT.into()));
    assert_eq!(store.list()[0].terminal_id, TERMINAL);
    assert_eq!(seen.lock().unwrap().len(), 1);
    store.clear(TERMINAL);
    let seen_now = seen.lock().unwrap();
    assert_eq!(seen_now.len(), 2);
    assert!(seen_now[1].0 == TERMINAL);
    drop(seen_now);
    unsubscribe();
    store.update_identity("other", identity(), Some(AT.into()));
    assert_eq!(seen.lock().unwrap().len(), 2);
    store.clear("missing");
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[test]
fn agentapi_semantic_stores_clamps_confidence_and_serializes_matching_dto() {
    let store = SessionSemanticStore::with_clock(|| NOW_MS);
    store.update_task(
        TERMINAL,
        task(Some("bounded")),
        SemanticProjectionMeta {
            source: AgentApiSemanticSource::AgentDetector,
            confidence: 42.0,
            observed_at: Some(SemanticObservedAt::Millis(NOW_MS)),
        },
    );
    let wire = serde_json::to_value(store.get(TERMINAL).unwrap()).unwrap();
    assert_eq!(wire["terminalId"], TERMINAL);
    assert_eq!(wire["identity"]["harness"], "unknown");
    assert_eq!(wire["identity"]["backend"], "unknown");
    assert_eq!(wire["task"]["summary"], "bounded");
    assert_eq!(wire["task"]["source"], "agent-detector");
    assert_eq!(wire["task"]["confidence"], 42.0_f64.min(1.0));
    assert!(wire["lastTurn"]["status"].is_null());
    assert!(wire["lastTurn"]["finalText"].is_null());
    assert!(wire["pendingInteraction"].is_null());
}
