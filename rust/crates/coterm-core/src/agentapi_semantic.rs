//! Memory-only pending interactions and bounded semantic session state.
//!
//! Raw PTY output and complete transcripts deliberately never enter these stores.
//! Semantic values are projected and redacted by the owning projector.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, NaiveDate, SecondsFormat, TimeZone, Utc};
pub use coterm_contracts::dto::AgentApiSemanticTurnStatus;
use coterm_contracts::dto::{
    AgentApiAgentIdentity, AgentApiPendingInteraction, AgentApiSemanticSource,
    AgentApiSemanticTaskState, AgentApiSemanticTurnState, AgentApiSessionSemanticState,
};

/// Set semantics match JavaScript Map: replacing a terminal preserves its
/// original insertion slot, while returned records are detached snapshots.
#[derive(Default)]
pub struct PendingInteractionStore {
    interactions: Mutex<Vec<AgentApiPendingInteraction>>,
}

impl PendingInteractionStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, interaction: AgentApiPendingInteraction) {
        let mut interactions = lock(&self.interactions);
        if let Some(existing) = interactions
            .iter_mut()
            .find(|entry| entry.terminal_id == interaction.terminal_id)
        {
            *existing = interaction;
        } else {
            interactions.push(interaction);
        }
    }

    pub fn get_by_terminal(&self, terminal_id: &str) -> Option<AgentApiPendingInteraction> {
        lock(&self.interactions)
            .iter()
            .find(|entry| entry.terminal_id == terminal_id)
            .cloned()
    }

    pub fn get_active(&self) -> Vec<AgentApiPendingInteraction> {
        let mut interactions = lock(&self.interactions).clone();
        // Rust's stable sort preserves insertion order for equal timestamps,
        // matching modern JavaScript Array#sort.
        interactions.sort_by(|left, right| left.created_at.cmp(&right.created_at));
        interactions
    }

    pub fn resolve_by_terminal(&self, terminal_id: &str) {
        lock(&self.interactions).retain(|entry| entry.terminal_id != terminal_id);
    }

    pub fn resolve(&self, id: &str) {
        let mut interactions = lock(&self.interactions);
        if let Some(index) = interactions.iter().position(|entry| entry.id == id) {
            interactions.remove(index);
        }
    }

    pub fn clear_for_terminal(&self, terminal_id: &str) {
        self.resolve_by_terminal(terminal_id);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SemanticObservedAt {
    Millis(f64),
    Text(String),
}

impl From<&str> for SemanticObservedAt {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for SemanticObservedAt {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<f64> for SemanticObservedAt {
    fn from(value: f64) -> Self {
        Self::Millis(value)
    }
}

impl From<i64> for SemanticObservedAt {
    fn from(value: i64) -> Self {
        Self::Millis(value as f64)
    }
}

impl From<DateTime<Utc>> for SemanticObservedAt {
    fn from(value: DateTime<Utc>) -> Self {
        Self::Millis(value.timestamp_millis() as f64)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SemanticProjectionMeta {
    pub source: AgentApiSemanticSource,
    pub confidence: f64,
    pub observed_at: Option<SemanticObservedAt>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SemanticTaskPatch {
    /// None means not supplied; Some(None) explicitly clears the field.
    pub summary: Option<Option<String>>,
    pub phase: Option<Option<String>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SemanticTurnPatch {
    pub status: Option<Option<AgentApiSemanticTurnStatus>>,
    pub summary: Option<Option<String>>,
    pub final_text: Option<Option<String>>,
    pub completed_at: Option<Option<String>>,
}

#[derive(Clone, Debug)]
struct DomainStamp {
    observed_at_ms: f64,
    source: Option<AgentApiSemanticSource>,
}

#[derive(Clone, Debug)]
struct InternalEntry {
    state: AgentApiSessionSemanticState,
    identity_at_ms: f64,
    task: DomainStamp,
    turn: DomainStamp,
    pending_at_ms: f64,
}

type SemanticListener =
    Arc<dyn Fn(AgentApiSessionSemanticState, Option<AgentApiSessionSemanticState>) + Send + Sync>;

struct StoreInner {
    entries: Mutex<Vec<InternalEntry>>,
    listeners: Mutex<BTreeMap<u64, SemanticListener>>,
    next_listener: AtomicU64,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
}

/// Per-terminal semantic authority. Observations are ordered independently for
/// identity/task/turn/pending domains, so a stale result cannot roll back newer
/// meaning while an unrelated domain can still advance.
pub struct SessionSemanticStore {
    inner: Arc<StoreInner>,
}

impl Default for SessionSemanticStore {
    fn default() -> Self {
        Self::with_clock(system_millis)
    }
}

impl SessionSemanticStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_clock(now: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                entries: Mutex::new(Vec::new()),
                listeners: Mutex::new(BTreeMap::new()),
                next_listener: AtomicU64::new(0),
                now: Arc::new(now),
            }),
        }
    }

    pub fn get(&self, terminal_id: &str) -> Option<AgentApiSessionSemanticState> {
        lock(&self.inner.entries)
            .iter()
            .find(|entry| entry.state.terminal_id == terminal_id)
            .map(|entry| entry.state.clone())
    }

    pub fn list(&self) -> Vec<AgentApiSessionSemanticState> {
        lock(&self.inner.entries)
            .iter()
            .map(|entry| entry.state.clone())
            .collect()
    }

    pub fn on_changed(
        &self,
        listener: impl Fn(AgentApiSessionSemanticState, Option<AgentApiSessionSemanticState>)
        + Send
        + Sync
        + 'static,
    ) -> impl FnOnce() + Send + 'static {
        let id = self.inner.next_listener.fetch_add(1, Ordering::Relaxed);
        lock(&self.inner.listeners).insert(id, Arc::new(listener));
        let inner = Arc::clone(&self.inner);
        move || {
            lock(&inner.listeners).remove(&id);
        }
    }

    pub fn ensure(&self, terminal_id: &str) -> AgentApiSessionSemanticState {
        let now = (self.inner.now)();
        let mut entries = lock(&self.inner.entries);
        let index = ensure_entry(&mut entries, terminal_id, now);
        entries[index].state.clone()
    }

    pub fn update_identity(
        &self,
        terminal_id: &str,
        identity: AgentApiAgentIdentity,
        observed_at: Option<SemanticObservedAt>,
    ) -> bool {
        let fallback_now = (self.inner.now)();
        let at_ms = observed_at_ms(observed_at.as_ref(), fallback_now);
        let (next, previous) = {
            let mut entries = lock(&self.inner.entries);
            let index = ensure_entry(&mut entries, terminal_id, fallback_now);
            let entry = &mut entries[index];
            if at_ms < entry.identity_at_ms {
                return false;
            }
            let previous = entry.state.clone();
            entry.identity_at_ms = at_ms;
            entry.state.identity = identity;
            touch(entry, (self.inner.now)(), at_ms);
            (entry.state.clone(), previous)
        };
        self.emit(next, Some(previous));
        true
    }

    pub fn update_task(
        &self,
        terminal_id: &str,
        patch: SemanticTaskPatch,
        meta: SemanticProjectionMeta,
    ) -> bool {
        let fallback_now = (self.inner.now)();
        let at_ms = observed_at_ms(meta.observed_at.as_ref(), fallback_now);
        let (next, previous) = {
            let mut entries = lock(&self.inner.entries);
            let index = ensure_entry(&mut entries, terminal_id, fallback_now);
            let entry = &mut entries[index];
            if !can_replace(&entry.task, meta.source, at_ms) {
                return false;
            }
            let previous = entry.state.clone();
            entry.task = DomainStamp {
                observed_at_ms: at_ms,
                source: Some(meta.source),
            };
            entry.state.task = AgentApiSemanticTaskState {
                summary: patch
                    .summary
                    .unwrap_or_else(|| entry.state.task.summary.clone()),
                phase: patch
                    .phase
                    .unwrap_or_else(|| entry.state.task.phase.clone()),
                source: Some(meta.source),
                confidence: clamp_confidence(meta.confidence),
            };
            touch(entry, (self.inner.now)(), at_ms);
            (entry.state.clone(), previous)
        };
        self.emit(next, Some(previous));
        true
    }

    pub fn update_last_turn(
        &self,
        terminal_id: &str,
        patch: SemanticTurnPatch,
        meta: SemanticProjectionMeta,
    ) -> bool {
        let fallback_now = (self.inner.now)();
        let at_ms = observed_at_ms(meta.observed_at.as_ref(), fallback_now);
        let (next, previous) = {
            let mut entries = lock(&self.inner.entries);
            let index = ensure_entry(&mut entries, terminal_id, fallback_now);
            let entry = &mut entries[index];
            if !can_replace(&entry.turn, meta.source, at_ms) {
                return false;
            }
            let previous = entry.state.clone();
            entry.turn = DomainStamp {
                observed_at_ms: at_ms,
                source: Some(meta.source),
            };
            entry.state.last_turn = AgentApiSemanticTurnState {
                status: patch.status.unwrap_or(entry.state.last_turn.status),
                summary: patch
                    .summary
                    .unwrap_or_else(|| entry.state.last_turn.summary.clone()),
                final_text: patch
                    .final_text
                    .unwrap_or_else(|| entry.state.last_turn.final_text.clone()),
                completed_at: patch
                    .completed_at
                    .unwrap_or_else(|| entry.state.last_turn.completed_at.clone()),
                source: Some(meta.source),
                confidence: clamp_confidence(meta.confidence),
            };
            touch(entry, (self.inner.now)(), at_ms);
            (entry.state.clone(), previous)
        };
        self.emit(next, Some(previous));
        true
    }

    pub fn set_pending_interaction(
        &self,
        terminal_id: &str,
        pending_interaction: Option<AgentApiPendingInteraction>,
        observed_at: Option<SemanticObservedAt>,
    ) -> bool {
        let fallback_now = (self.inner.now)();
        let at_ms = observed_at_ms(observed_at.as_ref(), fallback_now);
        let (next, previous) = {
            let mut entries = lock(&self.inner.entries);
            let index = ensure_entry(&mut entries, terminal_id, fallback_now);
            let entry = &mut entries[index];
            if at_ms < entry.pending_at_ms {
                return false;
            }
            let previous = entry.state.clone();
            entry.pending_at_ms = at_ms;
            entry.state.pending_interaction = pending_interaction;
            touch(entry, (self.inner.now)(), at_ms);
            (entry.state.clone(), previous)
        };
        self.emit(next, Some(previous));
        true
    }

    pub fn clear(&self, terminal_id: &str) {
        let previous = {
            let mut entries = lock(&self.inner.entries);
            let Some(index) = entries
                .iter()
                .position(|entry| entry.state.terminal_id == terminal_id)
            else {
                return;
            };
            entries.remove(index).state
        };
        let mut next = previous.clone();
        // Keep the last known semantic snapshot but never carry a resolved
        // interaction through a terminal-exit notification.
        next.pending_interaction = None;
        self.emit(next, Some(previous));
    }

    fn emit(
        &self,
        next: AgentApiSessionSemanticState,
        previous: Option<AgentApiSessionSemanticState>,
    ) {
        let listeners = lock(&self.inner.listeners)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for listener in listeners {
            listener(next.clone(), previous.clone());
        }
    }
}

pub fn semantic_source_rank(source: AgentApiSemanticSource) -> u8 {
    match source {
        AgentApiSemanticSource::ProviderEvent => 4,
        AgentApiSemanticSource::NativeTranscript => 3,
        AgentApiSemanticSource::AgentDetector => 2,
        AgentApiSemanticSource::ScreenFallback => 1,
    }
}

fn ensure_entry(entries: &mut Vec<InternalEntry>, terminal_id: &str, now_ms: f64) -> usize {
    if let Some(index) = entries
        .iter()
        .position(|entry| entry.state.terminal_id == terminal_id)
    {
        return index;
    }
    entries.push(InternalEntry {
        state: AgentApiSessionSemanticState {
            terminal_id: terminal_id.to_owned(),
            identity: AgentApiAgentIdentity::default(),
            task: AgentApiSemanticTaskState::default(),
            last_turn: AgentApiSemanticTurnState::default(),
            pending_interaction: None,
            updated_at: iso(now_ms),
        },
        identity_at_ms: 0.0,
        task: DomainStamp {
            observed_at_ms: 0.0,
            source: None,
        },
        turn: DomainStamp {
            observed_at_ms: 0.0,
            source: None,
        },
        pending_at_ms: 0.0,
    });
    entries.len() - 1
}

fn can_replace(
    current: &DomainStamp,
    next_source: AgentApiSemanticSource,
    next_at_ms: f64,
) -> bool {
    if next_at_ms < current.observed_at_ms {
        false
    } else if next_at_ms > current.observed_at_ms {
        true
    } else {
        current
            .source
            .is_none_or(|source| semantic_source_rank(next_source) >= semantic_source_rank(source))
    }
}

fn touch(entry: &mut InternalEntry, now_ms: f64, observed_at_ms: f64) {
    entry.state.updated_at = iso(now_ms.max(observed_at_ms));
}

fn observed_at_ms(observed_at: Option<&SemanticObservedAt>, fallback: f64) -> f64 {
    match observed_at {
        None => fallback,
        Some(SemanticObservedAt::Millis(value)) if value.is_finite() => *value,
        Some(SemanticObservedAt::Millis(_)) => fallback,
        Some(SemanticObservedAt::Text(value)) => parse_date_ms(value).unwrap_or(fallback),
    }
}

fn parse_date_ms(value: &str) -> Option<f64> {
    if let Ok(date) = DateTime::parse_from_rfc3339(value) {
        return Some(date.timestamp_millis() as f64);
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .and_then(|date| Utc.from_local_datetime(&date).single())
        .map(|date| date.timestamp_millis() as f64)
}

fn iso(value: f64) -> String {
    if !value.is_finite() {
        return "1970-01-01T00:00:00.000Z".to_owned();
    }
    Utc.timestamp_millis_opt(value.trunc() as i64)
        .single()
        .map_or_else(
            || "1970-01-01T00:00:00.000Z".to_owned(),
            |date| date.to_rfc3339_opts(SecondsFormat::Millis, true),
        )
}

fn clamp_confidence(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn system_millis() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64() * 1_000.0)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
