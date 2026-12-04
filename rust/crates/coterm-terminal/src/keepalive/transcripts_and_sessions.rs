use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use super::*;

struct Harness {
    manager: ClaudeKeepaliveManager,
    now: Arc<AtomicI64>,
    writes: Arc<Mutex<Vec<(String, String)>>>,
    idle: Arc<AtomicBool>,
    signal: Arc<Condvar>,
}

impl Harness {
    fn new(hours: u8) -> Self {
        Self::with_probe(hours, None)
    }

    fn with_probe(hours: u8, probe: Option<Arc<KeepaliveModelTurnProbe>>) -> Self {
        let now = Arc::new(AtomicI64::new(0));
        let writes = Arc::new(Mutex::new(Vec::new()));
        let idle = Arc::new(AtomicBool::new(true));
        let signal = Arc::new(Condvar::new());
        let manager = ClaudeKeepaliveManager::new(
            hours,
            KeepaliveDependencies {
                can_inject: Some({
                    let idle = Arc::clone(&idle);
                    Arc::new(move |_: &str| idle.load(Ordering::SeqCst))
                }),
                inject: Some({
                    let writes = Arc::clone(&writes);
                    let signal = Arc::clone(&signal);
                    Arc::new(move |terminal_id, data| {
                        writes
                            .lock()
                            .unwrap()
                            .push((terminal_id.to_owned(), data.to_owned()));
                        signal.notify_all();
                        true
                    })
                }),
                last_model_turn_at: probe,
                now: Some({
                    let now = Arc::clone(&now);
                    Arc::new(move || now.load(Ordering::SeqCst))
                }),
            },
        );
        Self {
            manager,
            now,
            writes,
            idle,
            signal,
        }
    }

    fn advance_and_tick(&self, terminal_id: &str, milliseconds: i64) {
        self.now.fetch_add(milliseconds, Ordering::SeqCst);
        self.manager.tick(terminal_id);
    }

    fn writes(&self) -> Vec<(String, String)> {
        self.writes.lock().unwrap().clone()
    }

    fn wait_for_write(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut writes = self.writes.lock().unwrap();
        while writes.is_empty() && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let (next, timeout) = self.signal.wait_timeout(writes, remaining).unwrap();
            writes = next;
            if timeout.timed_out() {
                break;
            }
        }
        !writes.is_empty()
    }

    fn state(&self, terminal_id: &str) -> TerminalKeepaliveState {
        self.manager
            .list_states()
            .into_iter()
            .find(|state| state.terminal_id == terminal_id)
            .unwrap()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.manager.dispose();
    }
}

#[test]
fn transcripts_and_sessions_keepalive_pings_only_paid_profiles_on_provider_cadence() {
    let harness = Harness::new(2);
    harness
        .manager
        .track_terminal("claude", Some("claude-official"));
    harness
        .manager
        .track_terminal("free", Some("claude-local-main"));
    harness
        .manager
        .track_terminal("codex", Some("codex-official"));
    harness
        .manager
        .track_terminal("freeCodex", Some("codex-local-main"));
    harness.advance_and_tick("codex", CODEX_KEEPALIVE_INTERVAL_MS);
    harness.advance_and_tick(
        "claude",
        CLAUDE_KEEPALIVE_INTERVAL_MS - CODEX_KEEPALIVE_INTERVAL_MS,
    );
    harness.advance_and_tick("free", 0);
    harness.advance_and_tick("freeCodex", 0);
    // The production scheduler thread also runs against the same fake clock.
    // Advancing to Claude's cadence makes Codex due again, so the scheduler may
    // legitimately add a second Codex ping; the cadence order and the paid-only
    // rule are what this test pins down.
    let writes = harness.writes();
    let codex = ("codex".to_owned(), format!("{CODEX_KEEPALIVE_PROMPT}\r"));
    let claude = ("claude".to_owned(), format!("{CLAUDE_KEEPALIVE_PROMPT}\r"));
    assert_eq!(writes.first(), Some(&codex), "{writes:?}");
    assert!(writes.contains(&claude), "{writes:?}");
    assert!(
        writes
            .iter()
            .all(|write| *write == codex || *write == claude),
        "free profiles must never be pinged: {writes:?}"
    );
    assert_eq!(
        writes.iter().filter(|write| **write == claude).count(),
        1,
        "{writes:?}"
    );
}

#[test]
fn transcripts_and_sessions_keepalive_output_delays_idle_but_not_human_expiry() {
    let harness = Harness::new(2);
    harness
        .manager
        .track_terminal("official", Some("claude-official"));
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS - 60_000);
    assert!(harness.writes().is_empty());
    harness.manager.record_output("official");
    harness.advance_and_tick("official", 60_000);
    assert!(harness.writes().is_empty());
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS - 60_000);
    assert_eq!(harness.writes().len(), 1);
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(
        harness.writes().len(),
        1,
        "third ping must outside the original two-hour window"
    );
}

#[test]
fn transcripts_and_sessions_keepalive_human_and_automated_input_have_separate_lifetimes() {
    let harness = Harness::new(2);
    harness
        .manager
        .track_terminal("official", Some("claude-official"));
    harness.advance_and_tick("official", 50 * 60 * 1_000);
    harness
        .manager
        .record_automated_input("official", "status\r");
    harness.manager.record_output("official");
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(harness.writes().len(), 1);
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(
        harness.writes().len(),
        1,
        "automated input must not extend the window"
    );

    harness.manager.record_human_input("official", "hello\r");
    harness.manager.record_output("official");
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(
        harness.writes().len(),
        2,
        "human input starts a fresh window"
    );
}

#[test]
fn transcripts_and_sessions_keepalive_busy_dirty_and_cold_rounds_skip_safely() {
    let harness = Harness::new(2);
    harness
        .manager
        .track_terminal("official", Some("claude-official"));
    harness.manager.record_human_input("official", "draft");
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert!(
        harness.writes().is_empty(),
        "dirty prompt must not be interrupted"
    );
    assert!(!harness.state("official").cooled);

    harness.manager.record_human_input("official", "\x15");
    harness.idle.store(false, Ordering::SeqCst);
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert!(harness.writes().is_empty());
    assert!(harness.state("official").cooled);

    harness.manager.record_human_input("official", "run\r");
    harness.manager.record_output("official");
    assert!(!harness.state("official").cooled);
    harness.idle.store(true, Ordering::SeqCst);
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(harness.writes().len(), 1);
    assert!(!harness.state("official").cooled);
}

#[test]
fn transcripts_and_sessions_keepalive_settings_removal_and_dispose_cancel_work() {
    let harness = Harness::new(2);
    harness
        .manager
        .track_terminal("official", Some("claude-official"));
    harness.manager.set_hours(0);
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert!(harness.writes().is_empty());
    harness.manager.set_hours(4);
    harness.manager.record_output("official");
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(harness.writes().len(), 1);
    harness.manager.remove("official");
    harness.advance_and_tick("official", 4 * CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(harness.writes().len(), 1);
    assert!(harness.manager.list_states().is_empty());
}

#[test]
fn transcripts_and_sessions_keepalive_override_clamps_anchors_and_restores_global() {
    let harness = Harness::new(2);
    harness.manager.set_hours(0);
    harness
        .manager
        .track_terminal("official", Some("claude-official"));
    let state = harness.manager.set_override_hours("official", Some(3.0));
    assert_eq!(state.override_hours, Some(3));
    assert_eq!(state.effective_hours, 3);
    assert!(state.eligible);
    harness.manager.record_output("official");
    for expected in 1..=3 {
        harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
        assert_eq!(harness.writes().len(), expected);
    }
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(harness.writes().len(), 3);
    assert_eq!(
        harness
            .manager
            .set_override_hours("official", None)
            .effective_hours,
        0
    );
    assert_eq!(
        harness
            .manager
            .set_override_hours("official", Some(99.0))
            .override_hours,
        Some(8)
    );
    assert_eq!(
        harness
            .manager
            .set_override_hours("official", Some(-4.0))
            .override_hours,
        Some(0)
    );
    assert!(!harness.state("official").eligible);
}

#[test]
fn transcripts_and_sessions_keepalive_profile_transition_resets_only_newly_eligible_window() {
    let harness = Harness::new(2);
    harness
        .manager
        .track_terminal("pane", Some("claude-local-main"));
    harness.manager.record_human_input("pane", "draft");
    harness.now.store(12 * 60 * 60 * 1_000, Ordering::SeqCst);
    harness.manager.set_profile("pane", Some("claude-official"));
    assert!(!harness.state("pane").cooled);
    assert_eq!(harness.state("pane").override_hours, None);
    harness.manager.record_output("pane");
    harness.advance_and_tick("pane", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(harness.writes().len(), 1);
}

#[test]
fn transcripts_and_sessions_keepalive_freshness_handles_no_turns_and_fallback() {
    let probe_answer = Arc::new(Mutex::new(ModelTurnFreshness::NoTurns));
    let probe = {
        let answer = Arc::clone(&probe_answer);
        Arc::new(move |_: &str| Ok(*answer.lock().unwrap())) as Arc<KeepaliveModelTurnProbe>
    };
    let harness = Harness::with_probe(2, Some(probe));
    harness
        .manager
        .track_terminal("official", Some("claude-official"));
    harness.advance_and_tick("official", 2 * CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert!(harness.writes().is_empty());
    assert!(harness.state("official").cooled);

    *probe_answer.lock().unwrap() = ModelTurnFreshness::NoBetterSource;
    harness.manager.record_human_input("official", "new\r");
    harness.manager.record_output("official");
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(harness.writes().len(), 1);
    assert!(!harness.state("official").cooled);
}

#[test]
fn transcripts_and_sessions_keepalive_profile_ttls_are_independent() {
    // An authoritative transcript probe stays at the original turn; otherwise
    // each successful ping itself is intentionally a fresh model-turn signal.
    let probe =
        Arc::new(|_: &str| Ok(ModelTurnFreshness::TurnAt(0))) as Arc<KeepaliveModelTurnProbe>;
    let harness = Harness::with_probe(2, Some(probe));
    harness
        .manager
        .track_terminal("codex", Some("codex-official"));
    harness
        .manager
        .track_terminal("claude", Some("claude-official"));
    harness.advance_and_tick("codex", CODEX_KEEPALIVE_INTERVAL_MS);
    assert_eq!(harness.writes().len(), 1);
    harness.advance_and_tick("codex", CODEX_KEEPALIVE_INTERVAL_MS);
    harness.advance_and_tick(
        "claude",
        CLAUDE_KEEPALIVE_INTERVAL_MS - 2 * CODEX_KEEPALIVE_INTERVAL_MS,
    );
    assert_eq!(harness.writes().len(), 2);
    assert!(
        harness.state("codex").cooled,
        "50 silent minutes exceeds codex's 30-minute TTL"
    );
    assert!(
        !harness.state("claude").cooled,
        "55 silent minutes remains within claude's 60-minute TTL"
    );
    assert_eq!(
        harness
            .writes()
            .iter()
            .map(|write| write.0.as_str())
            .collect::<Vec<_>>(),
        ["codex", "claude"]
    );
}

#[test]
fn transcripts_and_sessions_keepalive_probe_failure_retries_without_cooled_flip() {
    let fail = Arc::new(AtomicBool::new(true));
    let probe = {
        let fail = Arc::clone(&fail);
        Arc::new(move |_: &str| {
            if fail.load(Ordering::SeqCst) {
                Err(())
            } else {
                Ok(ModelTurnFreshness::TurnAt(60 * 60 * 1_000))
            }
        }) as Arc<KeepaliveModelTurnProbe>
    };
    let harness = Harness::with_probe(2, Some(probe));
    harness
        .manager
        .track_terminal("official", Some("claude-official"));
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert!(harness.writes().is_empty());
    assert!(!harness.state("official").cooled);
    fail.store(false, Ordering::SeqCst);
    harness.advance_and_tick("official", CLAUDE_KEEPALIVE_INTERVAL_MS);
    assert_eq!(harness.writes().len(), 1);
}

#[test]
fn transcripts_and_sessions_keepalive_stale_probe_resolution_never_injects() {
    let manager_slot = Arc::new(Mutex::new(None::<std::sync::Weak<ClaudeKeepaliveManager>>));
    let now = Arc::new(AtomicI64::new(0));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let probe = {
        let manager_slot = Arc::clone(&manager_slot);
        Arc::new(move |_: &str| {
            manager_slot
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .upgrade()
                .unwrap()
                .record_human_input("official", "back\r");
            Ok(ModelTurnFreshness::TurnAt(CLAUDE_KEEPALIVE_INTERVAL_MS))
        }) as Arc<KeepaliveModelTurnProbe>
    };
    let manager = Arc::new(ClaudeKeepaliveManager::new(
        2,
        KeepaliveDependencies {
            can_inject: Some(Arc::new(|_| true)),
            inject: Some({
                let writes = Arc::clone(&writes);
                Arc::new(move |id, data| {
                    writes
                        .lock()
                        .unwrap()
                        .push((id.to_owned(), data.to_owned()));
                    true
                })
            }),
            last_model_turn_at: Some(probe),
            now: Some({
                let now = Arc::clone(&now);
                Arc::new(move || now.load(Ordering::SeqCst))
            }),
        },
    ));
    *manager_slot.lock().unwrap() = Some(Arc::downgrade(&manager));
    manager.track_terminal("official", Some("claude-official"));
    now.store(CLAUDE_KEEPALIVE_INTERVAL_MS, Ordering::SeqCst);
    manager.tick("official");
    assert!(
        writes.lock().unwrap().is_empty(),
        "late answer is stale after human input rearmed the entry"
    );
    manager.dispose();
}

#[test]
fn transcripts_and_sessions_keepalive_real_worker_wakes_on_rearm() {
    let harness = Harness::new(2);
    harness
        .manager
        .track_terminal("official", Some("claude-official"));
    harness
        .now
        .store(CLAUDE_KEEPALIVE_INTERVAL_MS, Ordering::SeqCst);
    harness
        .manager
        .set_profile("official", Some("claude-official"));
    assert!(
        harness.wait_for_write(),
        "worker should run the production injection path"
    );
    assert_eq!(harness.writes()[0].0, "official");
}

#[test]
fn transcripts_and_sessions_pending_input_handles_editing_escapes_and_unicode_cap() {
    assert_eq!(update_pending_input("", "abc\x7f"), "ab");
    assert_eq!(update_pending_input("ab", "\x1b[A"), "ab");
    assert_eq!(update_pending_input("ab", "\x1bOD"), "ab");
    assert_eq!(update_pending_input("ab", "\r"), "");
    assert_eq!(update_pending_input("ab", "\x15"), "");
    let long = update_pending_input("", &"🙂".repeat(5_000));
    assert_eq!(long.chars().count(), 4_096);
}

fn usage_record(timestamp: &str, sidechain: bool) -> serde_json::Value {
    json!({"timestamp": timestamp, "isSidechain": sidechain, "message": {"role": "assistant", "usage": {"input_tokens": 1, "output_tokens": 1}}})
}

#[test]
fn transcripts_and_sessions_last_turn_reads_newest_usage_in_tail_only() {
    let root = TempDir::new().unwrap();
    let file = root.path().join("session.jsonl");
    let body = [
        serde_json::to_string(&usage_record("2026-09-21T08:00:00.000Z", false)).unwrap(),
        serde_json::to_string(
            &json!({"timestamp": "2026-09-21T09:00:00.000Z", "message": {"role": "user"}}),
        )
        .unwrap(),
        serde_json::to_string(&usage_record("2026-09-21T09:30:00.000Z", true)).unwrap(),
        "not-json".to_owned(),
        String::new(),
    ]
    .join("\n");
    std::fs::write(&file, body).unwrap();
    assert_eq!(
        read_last_claude_turn_at(&file),
        chrono::DateTime::parse_from_rfc3339("2026-09-21T08:00:00.000Z")
            .ok()
            .map(|time| time.timestamp_millis())
    );
    assert_eq!(
        read_last_claude_turn_at(root.path().join("missing.jsonl")),
        None
    );
}

#[test]
fn transcripts_and_sessions_last_turn_ignores_usage_older_than_64k_tail() {
    let root = TempDir::new().unwrap();
    let file = root.path().join("session.jsonl");
    let body = format!(
        "{}\n{}",
        serde_json::to_string(&usage_record("2026-09-21T08:00:00.000Z", false)).unwrap(),
        json!({"message": {"role": "assistant", "text": "x".repeat(70_000)}})
    );
    std::fs::write(&file, body).unwrap();
    assert_eq!(read_last_claude_turn_at(file), None);
}
