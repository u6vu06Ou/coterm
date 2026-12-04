use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{PtyState, PtyStateSource};
use serde::{Deserialize, Serialize};

use super::{
    BufferSnapshot, GateSummary, Manifest, ManifestLoader, MatchResult, RegionName, evaluate,
    has_background_work_signal,
};
use crate::vt_screen::VtScreen;

const MAX_TRACKED: usize = 12;

#[derive(Clone, Debug)]
pub struct AgentDetectionEngineOptions {
    pub user_data_path: Option<PathBuf>,
    pub evaluation_delay: Duration,
}

impl Default for AgentDetectionEngineOptions {
    fn default() -> Self {
        Self {
            user_data_path: None,
            evaluation_delay: Duration::from_millis(50),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackTerminalInput {
    pub terminal_id: String,
    pub agent_profile: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCandidate {
    pub terminal_id: String,
    pub state: PtyState,
    pub matched_rule_id: String,
    pub manifest_version: String,
    pub evaluated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedAgent {
    pub terminal_id: String,
    pub agent_profile: String,
}

type DetectedAgentListener = Arc<dyn Fn(DetectedAgent) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentStateExplanation {
    pub canonical_state: PtyState,
    pub authoritative_source: Option<PtyStateSource>,
    pub agent_profile: Option<String>,
    pub matched_rule_id: Option<String>,
    pub fallback_reason: Option<String>,
    pub evaluated_region: Option<RegionName>,
    pub gate_summary: Option<GateSummary>,
    pub manifest_version: Option<String>,
    pub evaluated_at: String,
}

struct TrackedTerminal {
    vt: VtScreen,
    agent_profile: String,
    family: String,
    evaluation_pending: bool,
    last_matched_rule_id: Option<String>,
    last_manifest_version: Option<String>,
    last_emitted_rule_id: Option<String>,
    last_emitted_manifest_version: Option<String>,
    fallback_reason: Option<String>,
    last_region: Option<RegionName>,
    last_gate_summary: Option<GateSummary>,
    last_evaluated_at: Option<String>,
    last_observed_state: Option<PtyState>,
    last_screen_text: Option<String>,
}

impl TrackedTerminal {
    fn new(input: TrackTerminalInput) -> Self {
        let family = profile_family(&input.agent_profile)
            .unwrap_or_default()
            .to_owned();
        Self {
            vt: VtScreen::new(input.cols, input.rows),
            agent_profile: input.agent_profile,
            family,
            evaluation_pending: false,
            last_matched_rule_id: None,
            last_manifest_version: None,
            last_emitted_rule_id: None,
            last_emitted_manifest_version: None,
            fallback_reason: None,
            last_region: None,
            last_gate_summary: None,
            last_evaluated_at: None,
            last_observed_state: None,
            last_screen_text: None,
        }
    }

    fn clear_screen_explanation(&mut self) {
        self.last_matched_rule_id = None;
        self.last_manifest_version = None;
        self.last_region = None;
        self.last_gate_summary = None;
    }

    fn reset_screen_match(&mut self) {
        self.clear_screen_explanation();
        self.last_emitted_rule_id = None;
        self.last_emitted_manifest_version = None;
    }

    fn apply_match(&mut self, matched: &MatchResult, evaluated_at: String) {
        self.last_matched_rule_id = Some(matched.rule_id.clone());
        self.last_manifest_version = Some(matched.manifest_version.clone());
        self.last_region = Some(matched.region);
        self.last_gate_summary = Some(matched.gate_summary.clone());
        self.last_emitted_rule_id = Some(matched.rule_id.clone());
        self.last_emitted_manifest_version = Some(matched.manifest_version.clone());
        self.last_evaluated_at = Some(evaluated_at);
        self.fallback_reason = None;
    }
}

struct EngineState {
    tracked: BTreeMap<String, TrackedTerminal>,
    manifests: BTreeMap<String, Manifest>,
    started: bool,
    disposed: bool,
}

/// Coalesced, metadata-only rule detection over main-owned VT snapshots.
pub struct AgentDetectionEngine {
    loader: Arc<Mutex<ManifestLoader>>,
    evaluation_delay: Duration,
    on_candidate: Arc<dyn Fn(AgentCandidate) + Send + Sync>,
    on_detected_agent: Mutex<Option<DetectedAgentListener>>,
    state: Mutex<EngineState>,
}

impl AgentDetectionEngine {
    pub fn new<F>(options: AgentDetectionEngineOptions, on_candidate: F) -> Self
    where
        F: Fn(AgentCandidate) + Send + Sync + 'static,
    {
        Self {
            loader: Arc::new(Mutex::new(ManifestLoader::new(options.user_data_path))),
            evaluation_delay: options.evaluation_delay,
            on_candidate: Arc::new(on_candidate),
            on_detected_agent: Mutex::new(None),
            state: Mutex::new(EngineState {
                tracked: BTreeMap::new(),
                manifests: BTreeMap::new(),
                started: false,
                disposed: false,
            }),
        }
    }

    pub fn on_detected_agent<F>(&self, listener: F)
    where
        F: Fn(DetectedAgent) + Send + Sync + 'static,
    {
        *self
            .on_detected_agent
            .lock()
            .expect("detected-agent listener mutex poisoned") = Some(Arc::new(listener));
    }

    pub fn start(self: &Arc<Self>) {
        {
            let state = self.state.lock().expect("agent detection mutex poisoned");
            if state.started || state.disposed {
                return;
            }
        }
        let loaded = self.loader.lock().expect("manifest loader poisoned").load();
        {
            let mut state = self.state.lock().expect("agent detection mutex poisoned");
            if state.started || state.disposed {
                return;
            }
            state.manifests = loaded.manifests;
            state.started = true;
        }
        let weak = Arc::downgrade(self);
        self.loader
            .lock()
            .expect("manifest loader poisoned")
            .start_watch(move |result| {
                if let Some(engine) = weak.upgrade() {
                    let mut state = engine.state.lock().expect("agent detection mutex poisoned");
                    if !state.disposed {
                        state.manifests = result.manifests;
                    }
                }
            });
    }

    pub fn track_terminal(&self, input: TrackTerminalInput) {
        let mut state = self.state.lock().expect("agent detection mutex poisoned");
        if state.disposed {
            return;
        }
        if let Some(tracked) = state.tracked.get_mut(&input.terminal_id) {
            tracked.agent_profile = input.agent_profile.clone();
            tracked.family = profile_family(&input.agent_profile)
                .unwrap_or_default()
                .to_owned();
            tracked.reset_screen_match();
            return;
        }
        if state.tracked.len() < MAX_TRACKED {
            state
                .tracked
                .insert(input.terminal_id.clone(), TrackedTerminal::new(input));
        }
    }

    pub fn update_profile(&self, terminal_id: &str, agent_profile: &str) {
        let mut state = self.state.lock().expect("agent detection mutex poisoned");
        let Some(tracked) = state.tracked.get_mut(terminal_id) else {
            return;
        };
        tracked.agent_profile = agent_profile.to_owned();
        tracked.family = profile_family(agent_profile).unwrap_or_default().to_owned();
        tracked.reset_screen_match();
        tracked.fallback_reason = None;
    }

    pub fn ingest(self: &Arc<Self>, terminal_id: &str, data: &str) {
        let should_schedule = {
            let mut state = self.state.lock().expect("agent detection mutex poisoned");
            if state.disposed {
                return;
            }
            let Some(tracked) = state.tracked.get_mut(terminal_id) else {
                return;
            };
            tracked.vt.ingest(data);
            if tracked.evaluation_pending {
                false
            } else {
                tracked.evaluation_pending = true;
                true
            }
        };
        if !should_schedule {
            return;
        }
        if self.evaluation_delay.is_zero() {
            self.evaluate_now(terminal_id);
            return;
        }
        let weak = Arc::downgrade(self);
        let id = terminal_id.to_owned();
        let delay = self.evaluation_delay;
        if thread::Builder::new()
            .name(format!("coterm-agent-detect-{id}"))
            .spawn(move || evaluate_after_delay(weak, id, delay))
            .is_err()
        {
            self.evaluate_now(terminal_id);
        }
    }

    pub fn resize(&self, terminal_id: &str, cols: u16, rows: u16) {
        if let Some(tracked) = self
            .state
            .lock()
            .expect("agent detection mutex poisoned")
            .tracked
            .get_mut(terminal_id)
        {
            tracked.vt.resize(cols, rows);
        }
    }

    pub fn untrack(&self, terminal_id: &str) {
        self.state
            .lock()
            .expect("agent detection mutex poisoned")
            .tracked
            .remove(terminal_id);
    }

    pub fn record_fallback(&self, terminal_id: &str, reason: String) {
        let mut state = self.state.lock().expect("agent detection mutex poisoned");
        let Some(tracked) = state.tracked.get_mut(terminal_id) else {
            return;
        };
        tracked.clear_screen_explanation();
        tracked.fallback_reason = Some(reason);
        tracked.last_evaluated_at = Some(timestamp_now());
    }

    pub fn get_explanation(
        &self,
        terminal_id: &str,
        canonical_state: PtyState,
        authoritative_source: Option<PtyStateSource>,
    ) -> Option<AgentStateExplanation> {
        let state = self.state.lock().expect("agent detection mutex poisoned");
        let tracked = state.tracked.get(terminal_id);
        Some(AgentStateExplanation {
            canonical_state,
            authoritative_source,
            agent_profile: tracked.and_then(|tracked| {
                (!tracked.agent_profile.is_empty()).then(|| tracked.agent_profile.clone())
            }),
            matched_rule_id: tracked.and_then(|tracked| tracked.last_matched_rule_id.clone()),
            fallback_reason: tracked.and_then(|tracked| tracked.fallback_reason.clone()),
            evaluated_region: tracked.and_then(|tracked| tracked.last_region),
            gate_summary: tracked.and_then(|tracked| tracked.last_gate_summary.clone()),
            manifest_version: tracked.and_then(|tracked| tracked.last_manifest_version.clone()),
            evaluated_at: tracked
                .and_then(|tracked| tracked.last_evaluated_at.clone())
                .unwrap_or_else(timestamp_now),
        })
    }

    pub fn get_screen_text(&self, terminal_id: &str) -> Option<String> {
        self.state
            .lock()
            .expect("agent detection mutex poisoned")
            .tracked
            .get(terminal_id)
            .and_then(|tracked| tracked.last_screen_text.clone())
    }

    pub fn has_background_work(&self, terminal_id: &str) -> bool {
        has_background_work_signal(self.get_screen_text(terminal_id).as_deref())
    }

    pub fn has_running_work_signal(&self, terminal_id: &str) -> bool {
        self.state
            .lock()
            .expect("agent detection mutex poisoned")
            .tracked
            .get(terminal_id)
            .is_some_and(|tracked| tracked.last_observed_state == Some(PtyState::Running))
            || self.has_background_work(terminal_id)
    }

    pub fn tracked_count(&self) -> usize {
        self.state
            .lock()
            .expect("agent detection mutex poisoned")
            .tracked
            .len()
    }

    pub fn dispose(&self) {
        let mut state = self.state.lock().expect("agent detection mutex poisoned");
        if state.disposed {
            return;
        }
        state.disposed = true;
        state.tracked.clear();
        drop(state);
        self.loader
            .lock()
            .expect("manifest loader poisoned")
            .dispose();
    }

    fn evaluate_now(&self, terminal_id: &str) {
        let (candidate, detected_agent) = {
            let mut state = self.state.lock().expect("agent detection mutex poisoned");
            if state.disposed {
                return;
            }
            let Some(family) = state
                .tracked
                .get(terminal_id)
                .map(|tracked| tracked.family.clone())
            else {
                return;
            };
            let manifest = state.manifests.get(&family).cloned();
            let Some(tracked) = state.tracked.get_mut(terminal_id) else {
                return;
            };
            tracked.evaluation_pending = false;
            let snapshot = tracked.vt.snapshot().bounded();
            tracked.last_screen_text = Some(snapshot.text());
            let detected_agent = if tracked.family.is_empty() {
                if looks_like_claude_code(
                    &snapshot.title,
                    snapshot.alternate_screen,
                    &snapshot.lines,
                ) {
                    Some(DetectedAgent {
                        terminal_id: terminal_id.to_owned(),
                        agent_profile: "claude-remote".to_owned(),
                    })
                } else if looks_like_agy(
                    &snapshot.title,
                    snapshot.alternate_screen,
                    &snapshot.lines,
                ) {
                    Some(DetectedAgent {
                        terminal_id: terminal_id.to_owned(),
                        agent_profile: "agy".to_owned(),
                    })
                } else {
                    None
                }
            } else {
                None
            };
            let Some(manifest) = manifest else {
                tracked.last_evaluated_at = Some(timestamp_now());
                drop(state);
                self.emit_detected_agent(detected_agent);
                return;
            };
            let buffer = BufferSnapshot {
                lines: snapshot.lines,
                title: snapshot.title,
            };
            let evaluated_at = timestamp_now();
            tracked.last_evaluated_at = Some(evaluated_at.clone());
            let evaluated = evaluate(&buffer, &manifest);
            tracked.last_observed_state = evaluated.as_ref().map(|matched| matched.state);
            let candidate = match evaluated {
                None => {
                    tracked.last_observed_state = None;
                    tracked.reset_screen_match();
                    None
                }
                Some(matched)
                    if tracked.last_emitted_rule_id.as_deref()
                        == Some(matched.rule_id.as_str())
                        && tracked.last_emitted_manifest_version.as_deref()
                            == Some(matched.manifest_version.as_str()) =>
                {
                    None
                }
                Some(matched) => {
                    tracked.apply_match(&matched, evaluated_at.clone());
                    Some(AgentCandidate {
                        terminal_id: terminal_id.to_owned(),
                        state: matched.state,
                        matched_rule_id: matched.rule_id,
                        manifest_version: matched.manifest_version,
                        evaluated_at,
                    })
                }
            };
            (candidate, detected_agent)
        };
        self.emit_detected_agent(detected_agent);
        if let Some(candidate) = candidate {
            (self.on_candidate)(candidate);
        }
    }

    fn emit_detected_agent(&self, detected: Option<DetectedAgent>) {
        let Some(detected) = detected else {
            return;
        };
        let listener = self
            .on_detected_agent
            .lock()
            .expect("detected-agent listener mutex poisoned")
            .clone();
        if let Some(listener) = listener {
            listener(detected);
        }
    }
}

impl Drop for AgentDetectionEngine {
    fn drop(&mut self) {
        if let Ok(state) = self.state.get_mut() {
            state.disposed = true;
            state.tracked.clear();
        }
        if let Ok(mut loader) = self.loader.lock() {
            loader.dispose();
        }
    }
}

fn evaluate_after_delay(engine: Weak<AgentDetectionEngine>, terminal_id: String, delay: Duration) {
    thread::sleep(delay);
    if let Some(engine) = engine.upgrade() {
        engine.evaluate_now(&terminal_id);
    }
}

fn looks_like_claude_code(title: &str, alternate_screen: bool, lines: &[String]) -> bool {
    let title = title.trim();
    if title.starts_with('✳') || title.to_ascii_lowercase().contains("claude code") {
        return true;
    }
    // Only Claude Code's own banner, not any full-screen program (less, vim)
    // that happens to display the words: promotion is sticky for the pane.
    alternate_screen
        && lines.iter().any(|line| {
            let line = line.to_ascii_lowercase();
            line.contains("welcome to claude code") || is_versioned_banner(&line)
        })
}

/// "Claude Code v2.0.14" / "claude code 1.0.3" as printed in the TUI header.
fn is_versioned_banner(line: &str) -> bool {
    line.match_indices("claude code").any(|(index, needle)| {
        let rest = line[index + needle.len()..].trim_start();
        let rest = rest.strip_prefix('v').unwrap_or(rest);
        let mut parts = rest.split(|c: char| !c.is_ascii_digit());
        matches!((parts.next(), parts.next()), (Some(major), Some(minor)) if !major.is_empty() && !minor.is_empty() && rest[major.len()..].starts_with('.'))
    })
}

fn looks_like_agy(title: &str, alternate_screen: bool, lines: &[String]) -> bool {
    // AGY's Ink-style status bar stays on the normal screen. Requiring its two
    // independent markers on the last visible line avoids promoting pagers and
    // editors that merely display documentation containing those words.
    if alternate_screen || is_document_viewer_title(title) {
        return false;
    }
    let Some(status) = lines.iter().rev().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    let status = status.to_lowercase();
    status.contains("? for shortcuts")
        && (status.contains("auto · gemini")
            || status.contains("auto · claude")
            || status.contains("plan · gemini")
            || status.contains("plan · claude")
            || status.contains("accept-edits ·"))
}

fn is_document_viewer_title(title: &str) -> bool {
    title
        .split(|character: char| !character.is_ascii_alphanumeric())
        .any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "vi" | "vim" | "nvim" | "less" | "more" | "most" | "nano" | "emacs" | "man"
            )
        })
}

pub fn profile_family(agent_profile: &str) -> Option<&'static str> {
    if agent_profile.starts_with("claude-") {
        Some("claude-code")
    } else if agent_profile.starts_with("codex-") {
        Some("codex")
    } else if agent_profile == "agy" || agent_profile.starts_with("agy-") {
        Some("agy")
    } else {
        None
    }
}

fn timestamp_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn engine() -> (Arc<AgentDetectionEngine>, mpsc::Receiver<AgentCandidate>) {
        let (sender, receiver) = mpsc::channel();
        let engine = Arc::new(AgentDetectionEngine::new(
            AgentDetectionEngineOptions {
                evaluation_delay: Duration::ZERO,
                ..Default::default()
            },
            move |candidate| {
                let _ = sender.send(candidate);
            },
        ));
        engine.start();
        (engine, receiver)
    }

    #[test]
    fn agent_detection_engine_dedupes_acknowledgement_and_recovers_after_no_match() {
        let (engine, receiver) = engine();
        let panel = "────────\r\nDo you want to run this?\r\nYes  No\r\nesc to cancel";
        engine.track_terminal(TrackTerminalInput {
            terminal_id: "terminal".into(),
            agent_profile: "claude-local-main".into(),
            cols: 100,
            rows: 28,
        });
        engine.ingest("terminal", panel);
        engine.ingest("terminal", ".");
        let first = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(first.state, PtyState::ApprovalRequired);
        assert_eq!(first.matched_rule_id, "claude_approval_panel");
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            engine.get_screen_text("terminal").as_deref(),
            Some("────────\nDo you want to run this?\nYes  No\nesc to cancel.")
        );
        engine.record_fallback("terminal", "process:running".into());
        engine.ingest("terminal", ".");
        assert!(receiver.try_recv().is_err());
        engine.ingest("terminal", "\u{1b}[?1049h\u{1b}[Hordinary output");
        assert_eq!(
            engine.state.lock().unwrap().tracked["terminal"].last_emitted_rule_id,
            None
        );
        engine.ingest("terminal", format!("\u{1b}[2J\u{1b}[H{panel}").as_str());
        assert_eq!(
            engine
                .get_explanation(
                    "terminal",
                    PtyState::ApprovalRequired,
                    Some(PtyStateSource::Screen)
                )
                .unwrap()
                .matched_rule_id
                .as_deref(),
            Some("claude_approval_panel")
        );
        assert!(receiver.recv_timeout(Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn agent_detection_engine_coalesces_bursts_and_cancels_on_untrack() {
        let (sender, receiver) = mpsc::channel();
        let engine = Arc::new(AgentDetectionEngine::new(
            AgentDetectionEngineOptions {
                evaluation_delay: Duration::from_millis(40),
                ..Default::default()
            },
            move |candidate| {
                let _ = sender.send(candidate);
            },
        ));
        engine.start();
        engine.track_terminal(TrackTerminalInput {
            terminal_id: "terminal".into(),
            agent_profile: "claude-local-main".into(),
            cols: 100,
            rows: 28,
        });
        let panel = "────────\r\nDo you want to run this?\r\nYes  No\r\nesc to cancel";
        engine.ingest("terminal", panel);
        engine.ingest("terminal", ".");
        assert!(receiver.try_recv().is_err());
        let candidate = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(candidate.matched_rule_id, "claude_approval_panel");
        assert!(receiver.try_recv().is_err());

        engine.ingest("terminal", "\u{1b}[?1049h\u{1b}[HEnter to select");
        engine.untrack("terminal");
        thread::sleep(Duration::from_millis(80));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn agy_status_bar_detection_is_conservative() {
        for status in [
            "  ? for shortcuts    auto · Gemini 3 Pro",
            "auto · Claude Sonnet · ? for shortcuts",
            "plan · Gemini 3 Pro · ? for shortcuts",
            "plan · Claude Sonnet · ? for shortcuts",
            "accept-edits · auto · ? for shortcuts",
        ] {
            assert!(
                looks_like_agy("bash", false, &[status.to_owned(), String::new()]),
                "{status}"
            );
        }

        // Split markers, scrolling status text away from the bottom, and
        // full-screen documentation viewers must not promote a plain shell.
        assert!(!looks_like_agy(
            "bash",
            false,
            &["auto · Gemini".to_owned(), "? for shortcuts".to_owned()]
        ));
        assert!(!looks_like_agy(
            "bash",
            false,
            &["? for shortcuts · auto · Gemini".to_owned(), "$".to_owned()]
        ));
        assert!(!looks_like_agy(
            "bash",
            false,
            &["? for shortcuts".to_owned()]
        ));
        assert!(!looks_like_agy(
            "less README.md",
            false,
            &["? for shortcuts · auto · Gemini".to_owned()]
        ));
        assert!(!looks_like_agy(
            "README.md - VIM",
            false,
            &["? for shortcuts · auto · Gemini".to_owned()]
        ));
        assert!(!looks_like_agy(
            "bash",
            true,
            &["? for shortcuts · auto · Gemini".to_owned()]
        ));
    }

    #[test]
    fn agent_detection_engine_auto_detects_agy_for_plain_shells() {
        let (engine, _candidates) = engine();
        let (sender, receiver) = mpsc::channel();
        engine.on_detected_agent(move |detected| {
            let _ = sender.send(detected);
        });
        engine.track_terminal(TrackTerminalInput {
            terminal_id: "agy-terminal".into(),
            agent_profile: String::new(),
            cols: 100,
            rows: 28,
        });
        engine.ingest(
            "agy-terminal",
            "Welcome\r\n? for shortcuts    auto · Gemini 3 Pro\r\n",
        );
        let detected = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(detected.terminal_id, "agy-terminal");
        assert_eq!(detected.agent_profile, "agy");
    }

    #[test]
    fn agent_detection_engine_bounds_panes_and_untracks_late_callbacks() {
        let (engine, _receiver) = engine();
        for index in 0..13 {
            engine.track_terminal(TrackTerminalInput {
                terminal_id: format!("terminal-{index}"),
                agent_profile: "codex-official".into(),
                cols: 100,
                rows: 28,
            });
        }
        assert_eq!(engine.tracked_count(), MAX_TRACKED);
        engine.dispose();
        engine.ingest("terminal-0", "codex> ");
        assert_eq!(engine.get_screen_text("terminal-0"), None);
        assert_eq!(profile_family("claude-official"), Some("claude-code"));
        assert_eq!(profile_family("codex-local-main"), Some("codex"));
        assert_eq!(profile_family("agy"), Some("agy"));
        assert_eq!(profile_family("agy-local-main"), Some("agy"));
        assert_eq!(profile_family("agy-"), Some("agy"));
        assert_eq!(profile_family("agyd"), None);
        assert_eq!(profile_family("custom"), None);
        assert!(looks_like_claude_code(
            "",
            true,
            &["│ ✻ Welcome to Claude Code! │".to_owned()]
        ));
        assert!(looks_like_claude_code(
            "",
            true,
            &[" ▐▛███▜▌   Claude Code v2.0.14".to_owned()]
        ));
        assert!(looks_like_claude_code("✳ Fix tests", false, &[]));
        // A pager or editor showing docs about Claude Code is not the agent.
        assert!(!looks_like_claude_code(
            "less",
            true,
            &["Claude Code for Linux is documented here.".to_owned()]
        ));
        assert!(!looks_like_claude_code(
            "vim",
            true,
            &["Use Claude Code version notes".to_owned()]
        ));
        assert!(!looks_like_claude_code(
            "",
            false,
            &["echo Claude Code".to_owned()]
        ));
    }
}
