//! Pure agent-detection core: closed manifest schema, bounded region
//! extraction, deterministic gate evaluation, and background-work signals.
//!
//! Layering contract: the public error/warning payloads are metadata-only.
//! Region text, raw JSON, filesystem paths, and rule evidence never cross the
//! module boundary; the evaluator returns rule ids, gate summaries, and the
//! manifest version only.

use std::sync::OnceLock;

use coterm_contracts::dto::PtyState;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

pub mod engine;
mod loader;
mod manifests;

pub use loader::{LoadResult, ManifestLoader, validate_manifest, validate_rule_patterns};

use manifests::bundled_manifests;

// --- Bounds -----------------------------------------------------------------
// All length limits are UTF-16 code units, matching the JavaScript/Zod origin.
pub const MAX_REGION_CHARS: usize = 4096;
pub const MAX_SNAPSHOT_LINES: usize = 80;
pub const MAX_SNAPSHOT_CHARS: usize = 16_384;
pub const MAX_RULES: usize = 64;
pub const MAX_PATTERN_CHARS: usize = 256;
pub const MAX_PATTERNS_PER_GATE: usize = 16;
pub const MAX_FLAGS_CHARS: usize = 8;
pub const MAX_ID_CHARS: usize = 64;
pub const MAX_RAW_JSON_BYTES: usize = 128 * 1024;

pub(crate) fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

// --- Buffer snapshot --------------------------------------------------------
/// Visible lines top→bottom, already trimmed of trailing whitespace per line,
/// plus the last OSC title observed (may be empty).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BufferSnapshot {
    pub lines: Vec<String>,
    pub title: String,
}

// --- Regions ----------------------------------------------------------------
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionName {
    BottomNonEmpty,
    AfterLastHorizontalRule,
    OscTitle,
    PromptBoxBody,
    WholeRecent,
}

// --- Patterns ---------------------------------------------------------------
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainsPattern {
    pub contains: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegexPattern {
    pub regex: String,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub flags: Option<String>,
}

/// Alternatives allowed inside an `any` group: only contains/regex.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Alternative {
    Contains(ContainsPattern),
    Regex(RegexPattern),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnyGroup {
    pub any: Vec<Alternative>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Pattern {
    Contains(ContainsPattern),
    Regex(RegexPattern),
    Any(AnyGroup),
}

// --- Rule / manifest (closed schemas) ---------------------------------------
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub state: PtyState,
    pub priority: u32,
    pub region: RegionName,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub all: Option<Vec<Pattern>>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub any: Option<Vec<Pattern>>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub none: Option<Vec<Pattern>>,
    pub profile: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub profile: String,
    pub version: String,
    pub rules: Vec<Rule>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GateSummary {
    pub all_passed: bool,
    pub all_count: usize,
    pub any_passed: bool,
    pub any_count: usize,
    pub none_passed: bool,
    pub none_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchResult {
    pub rule_id: String,
    pub state: PtyState,
    pub priority: u32,
    pub region: RegionName,
    pub gate_summary: GateSummary,
    pub manifest_version: String,
}

// --- Bundled accessors ------------------------------------------------------
pub fn bundled_manifest_set() -> std::collections::BTreeMap<String, Manifest> {
    bundled_manifests()
}

// --- Region extraction ------------------------------------------------------
pub fn cap_region(text: &str) -> String {
    if utf16_len(text) <= MAX_REGION_CHARS {
        return text.to_owned();
    }
    // Keep the tail: attention prompts live at the bottom of the region. Step
    // by chars so a surrogate pair is never split.
    let mut units = 0;
    let mut start = text.len();
    for (index, character) in text.char_indices().rev() {
        let width = character.len_utf16();
        if units + width > MAX_REGION_CHARS {
            break;
        }
        units += width;
        start = index;
    }
    text[start..].to_owned()
}

pub fn extract_bottom_non_empty(snapshot: &BufferSnapshot, max_lines: usize) -> String {
    let mut out: Vec<&str> = Vec::new();
    for line in snapshot.lines.iter().rev() {
        if out.len() >= max_lines {
            break;
        }
        if !line.trim().is_empty() {
            out.push(line);
        }
    }
    out.reverse();
    cap_region(&out.join("\n"))
}

pub fn extract_after_last_horizontal_rule(snapshot: &BufferSnapshot) -> String {
    let start = snapshot
        .lines
        .iter()
        .rposition(|line| is_horizontal_rule(line))
        .map_or(0, |index| index + 1);
    cap_region(&snapshot.lines[start..].join("\n"))
}

pub fn extract_osc_title(snapshot: &BufferSnapshot) -> String {
    cap_region(&snapshot.title)
}

pub fn extract_prompt_box_body(snapshot: &BufferSnapshot) -> String {
    let Some(top) = snapshot
        .lines
        .iter()
        .rposition(|line| line.contains(['┌', '╔', '┏']))
    else {
        return extract_bottom_non_empty(snapshot, 8);
    };
    let bottom = snapshot.lines[top + 1..]
        .iter()
        .position(|line| line.contains(['└', '╚', '┗']))
        .map_or(snapshot.lines.len(), |offset| top + 1 + offset);
    cap_region(&snapshot.lines[top + 1..bottom].join("\n"))
}

pub fn extract_whole_recent(snapshot: &BufferSnapshot) -> String {
    cap_region(&snapshot.lines.join("\n"))
}

pub fn extract_region(snapshot: &BufferSnapshot, region: RegionName) -> String {
    match region {
        RegionName::BottomNonEmpty => extract_bottom_non_empty(snapshot, 5),
        RegionName::AfterLastHorizontalRule => extract_after_last_horizontal_rule(snapshot),
        RegionName::OscTitle => extract_osc_title(snapshot),
        RegionName::PromptBoxBody => extract_prompt_box_body(snapshot),
        RegionName::WholeRecent => extract_whole_recent(snapshot),
    }
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    let mut characters = trimmed.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !matches!(first, '─' | '━' | '═' | '▬' | '-' | '=' | '*') {
        return false;
    }
    trimmed.chars().count() >= 3 && characters.all(|character| character == first)
}

// --- Pattern / gate evaluation ---------------------------------------------
pub fn match_pattern(pattern: &Pattern, text: &str) -> bool {
    match pattern {
        Pattern::Contains(pattern) => pattern
            .contains
            .iter()
            .all(|needle| text.contains(needle.as_str())),
        Pattern::Regex(pattern) => match_regex(pattern, text),
        Pattern::Any(group) => group.any.iter().any(|alternative| match alternative {
            Alternative::Contains(pattern) => pattern
                .contains
                .iter()
                .all(|needle| text.contains(needle.as_str())),
            Alternative::Regex(pattern) => match_regex(pattern, text),
        }),
    }
}

fn match_regex(pattern: &RegexPattern, text: &str) -> bool {
    compile_regex(&pattern.regex, pattern.flags.as_deref())
        .is_some_and(|regex| regex.is_match(text))
}

pub(crate) fn compile_regex(source: &str, flags: Option<&str>) -> Option<Regex> {
    let mut builder = regex::RegexBuilder::new(source);
    for flag in flags.unwrap_or_default().chars() {
        match flag {
            'i' => {
                builder.case_insensitive(true);
            }
            'm' => {
                builder.multi_line(true);
            }
            's' => {
                builder.dot_matches_new_line(true);
            }
            // `u` is the default in the Rust regex crate.
            'u' => {}
            _ => return None,
        }
    }
    builder.build().ok()
}

pub fn evaluate_gates(rule: &Rule, region_text: &str) -> GateSummary {
    let all = rule.all.as_deref().unwrap_or_default();
    let any = rule.any.as_deref().unwrap_or_default();
    let none = rule.none.as_deref().unwrap_or_default();

    GateSummary {
        all_passed: all
            .iter()
            .all(|pattern| match_pattern(pattern, region_text)),
        all_count: all.len(),
        any_passed: any.is_empty()
            || any
                .iter()
                .any(|pattern| match_pattern(pattern, region_text)),
        any_count: any.len(),
        none_passed: none
            .iter()
            .all(|pattern| !match_pattern(pattern, region_text)),
        none_count: none.len(),
    }
}

/// Deterministic order: priority descending, then rule id ascending.
pub fn sort_rules(rules: &[Rule]) -> Vec<&Rule> {
    let mut sorted: Vec<&Rule> = rules.iter().collect();
    sorted.sort_by(|left, right| {
        right
            .priority
            .cmp(&left.priority)
            .then_with(|| left.id.cmp(&right.id))
    });
    sorted
}

/// Returns the highest-priority passing rule, or `None`.
pub fn evaluate(snapshot: &BufferSnapshot, manifest: &Manifest) -> Option<MatchResult> {
    for rule in sort_rules(&manifest.rules) {
        let region_text = extract_region(snapshot, rule.region);
        let gates = evaluate_gates(rule, &region_text);
        if gates.all_passed && gates.any_passed && gates.none_passed {
            return Some(MatchResult {
                rule_id: rule.id.clone(),
                state: rule.state,
                priority: rule.priority,
                region: rule.region,
                gate_summary: gates,
                manifest_version: manifest.version.clone(),
            });
        }
    }
    None
}

// --- Background-work signals ------------------------------------------------
pub const BACKGROUND_WAITING_PATTERN: &str = r"Waiting for \d+ (background agents?|teammates?|background tasks?|sub-?agents?|other agents?) to finish\b";
pub const TEAM_STATUS_ROW_PATTERN: &str =
    r"^[ \t]*[●○◯◉][^\n]*·\s*↓\s*[0-9][0-9.]*[kKmM]?\s*tokens?\b";
pub const TOKEN_STATS_PATTERN: &str =
    r"\([^)\n]*\d[^)\n]*·\s*↓\s*[0-9][0-9.]*[kKmM]?\s*tokens?[^)\n]*\)";
pub const BACKGROUND_SHELLS_PATTERN: &str =
    r"\bbypass permissions on\b[^\n]*\b\d+\s+(?:shells?|monitors?)\b";
pub const SPINNER_ACTIVITY_PATTERN: &str =
    r"^[ \t]*[✱✲✳✴✵✶✷✸✹✺✻✼✽✾✿❀❁❂❃❇❈❉❊❋✢✣✤✥✦✧✨⊛⊕⊙◉◎◍⁂⁕※⍟☼★☆·•⏺▸▹∙⋅] \S+ing\b[^\n]*…";

fn background_signals() -> &'static [Regex] {
    static SIGNALS: OnceLock<Vec<Regex>> = OnceLock::new();
    SIGNALS.get_or_init(|| {
        [BACKGROUND_WAITING_PATTERN, TEAM_STATUS_ROW_PATTERN]
            .into_iter()
            .filter_map(|source| compile_regex(source, Some("m")))
            .collect()
    })
}

/// True when the bounded screen text still shows live background work.
pub fn has_background_work_signal(screen_text: Option<&str>) -> bool {
    let Some(text) = screen_text.filter(|text| !text.is_empty()) else {
        return false;
    };
    background_signals()
        .iter()
        .any(|signal| signal.is_match(text))
}

// --- Small constructors (shared with manifests.rs) --------------------------
#[cfg(test)]
pub(crate) fn alt_contains(values: &[&str]) -> Alternative {
    Alternative::Contains(ContainsPattern {
        contains: values.iter().map(|value| (*value).to_owned()).collect(),
    })
}

pub(crate) fn alt_regex(source: &str, flags: &str) -> Alternative {
    Alternative::Regex(RegexPattern {
        regex: source.to_owned(),
        flags: Some(flags.to_owned()),
    })
}

pub(crate) fn p_contains(values: &[&str]) -> Pattern {
    Pattern::Contains(ContainsPattern {
        contains: values.iter().map(|value| (*value).to_owned()).collect(),
    })
}

pub(crate) fn p_regex(source: &str, flags: &str) -> Pattern {
    Pattern::Regex(RegexPattern {
        regex: source.to_owned(),
        flags: Some(flags.to_owned()),
    })
}

pub(crate) fn p_any(any: Vec<Alternative>) -> Pattern {
    Pattern::Any(AnyGroup { any })
}

/// Parse with the strict closed schema (unknown fields rejected everywhere).
pub fn parse_manifest(raw: &str) -> Result<Manifest, serde_json::Error> {
    serde_json::from_str(raw)
}

// --- Schema helpers (loader-facing) -----------------------------------------
pub(crate) fn valid_identifier(value: &str) -> bool {
    let mut characters = value.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    let length = utf16_len(value);
    length <= MAX_ID_CHARS
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        })
}

pub(crate) fn valid_version(value: &str) -> bool {
    let mut characters = value.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    let length = utf16_len(value);
    length <= MAX_ID_CHARS
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '+' | '-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use RegionName::*;

    fn snapshot(lines: &[&str], title: &str) -> BufferSnapshot {
        BufferSnapshot {
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
            title: title.to_owned(),
        }
    }

    fn rule(id: &str, priority: u32, region: RegionName) -> Rule {
        Rule {
            id: id.to_owned(),
            state: PtyState::Running,
            priority,
            region,
            all: None,
            any: None,
            none: None,
            profile: "claude-code".to_owned(),
        }
    }

    #[test]
    fn agent_detection_regions_select_expected_slices() {
        let snap = snapshot(
            &["header", "──────", "  Yes  ", "  No   ", "esc to cancel"],
            "title",
        );
        assert_eq!(
            extract_after_last_horizontal_rule(&snap),
            "  Yes  \n  No   \nesc to cancel"
        );
        assert_eq!(extract_osc_title(&snap), "title");

        let bottom = snapshot(&["a", "  ", "b", "c", "d", "e", "f"], "");
        assert_eq!(extract_bottom_non_empty(&bottom, 5), "b\nc\nd\ne\nf");

        let boxed = snapshot(&["before", "┌───┐", "body one", "body two", "└───┘"], "");
        assert_eq!(extract_prompt_box_body(&boxed), "body one\nbody two");
        assert_eq!(
            extract_prompt_box_body(&snapshot(&["plain", "line"], "")),
            "plain\nline"
        );
        assert_eq!(extract_region(&bottom, WholeRecent), "a\n  \nb\nc\nd\ne\nf");
    }

    #[test]
    fn agent_detection_horizontal_rule_requires_uniform_repeat() {
        assert!(is_horizontal_rule("  ───── "));
        assert!(is_horizontal_rule("==="));
        assert!(!is_horizontal_rule("--"));
        assert!(!is_horizontal_rule("───x"));
        assert!(!is_horizontal_rule("┌───┐"));
    }

    #[test]
    fn agent_detection_cap_region_keeps_utf16_tail_without_splitting_pairs() {
        let text = format!("{}{}", "a".repeat(4095), "🙂");
        let capped = cap_region(&text);
        assert_eq!(utf16_len(&capped), MAX_REGION_CHARS);
        assert!(capped.ends_with('🙂'));

        let astral = "🙂".repeat(3000);
        assert_eq!(utf16_len(&cap_region(&astral)), MAX_REGION_CHARS);
    }

    #[test]
    fn agent_detection_pattern_semantics_and_gates() {
        let text = "alpha beta gamma";
        assert!(match_pattern(&p_contains(&["alpha", "beta"]), text));
        assert!(!match_pattern(&p_contains(&["alpha", "delta"]), text));
        assert!(match_pattern(&p_regex("^alpha", "i"), text));
        assert!(match_pattern(
            &p_any(vec![alt_contains(&["nope"]), alt_regex("gamma$", "")]),
            text
        ));
        assert!(match_pattern(
            &Pattern::Any(AnyGroup {
                any: vec![alt_contains(&["beta"])]
            }),
            text
        ));

        let mut gated = rule("r", 1, BottomNonEmpty);
        gated.all = Some(vec![p_contains(&["alpha"])]);
        gated.any = Some(vec![p_contains(&["phantom"]), p_contains(&["gamma"])]);
        gated.none = Some(vec![p_contains(&["delta"])]);
        let summary = evaluate_gates(&gated, text);
        assert!(summary.all_passed && summary.any_passed && summary.none_passed);
        assert_eq!(
            (summary.all_count, summary.any_count, summary.none_count),
            (1, 2, 1)
        );

        gated.none = Some(vec![p_contains(&["beta"])]);
        assert!(!evaluate_gates(&gated, text).none_passed);

        let vacuous = rule("v", 1, BottomNonEmpty);
        let summary = evaluate_gates(&vacuous, text);
        assert!(summary.all_passed && summary.any_passed && summary.none_passed);
    }

    #[test]
    fn agent_detection_evaluate_prefers_priority_then_id() {
        let mut low = rule("aaa", 10, BottomNonEmpty);
        low.all = Some(vec![p_contains(&["prompt"])]);
        let mut high = rule("zzz", 90, BottomNonEmpty);
        high.all = Some(vec![p_contains(&["prompt"])]);
        let manifest = Manifest {
            profile: "claude-code".to_owned(),
            version: "1.0.0".to_owned(),
            rules: vec![low, high],
        };
        let result = evaluate(&snapshot(&["prompt"], ""), &manifest).expect("match");
        assert_eq!(result.rule_id, "zzz");
        assert_eq!(result.manifest_version, "1.0.0");

        let mut left = rule("beta", 50, BottomNonEmpty);
        left.all = Some(vec![p_contains(&["x"])]);
        let mut right = rule("alpha", 50, BottomNonEmpty);
        right.all = Some(vec![p_contains(&["x"])]);
        let tie = Manifest {
            profile: "claude-code".to_owned(),
            version: "1".to_owned(),
            rules: vec![left, right],
        };
        assert_eq!(
            evaluate(&snapshot(&["x"], ""), &tie).unwrap().rule_id,
            "alpha"
        );
        assert!(evaluate(&snapshot(&["none"], ""), &tie).is_none());
    }

    #[test]
    fn agent_detection_sort_rules_deterministic_across_input_order() {
        let rules = vec![
            rule("b", 5, OscTitle),
            rule("a", 5, OscTitle),
            rule("c", 9, OscTitle),
        ];
        let ids: Vec<&str> = sort_rules(&rules)
            .into_iter()
            .map(|rule| rule.id.as_str())
            .collect();
        assert_eq!(ids, ["c", "a", "b"]);
    }

    #[test]
    fn agent_detection_background_signal_detects_live_work() {
        assert!(has_background_work_signal(Some(
            "✻ Waiting for 8 background agents to finish"
        )));
        assert!(has_background_work_signal(Some(
            "○ alpha-mate  working  14m 15s · ↓ 172.5k tokens"
        )));
        assert!(!has_background_work_signal(Some("● main")));
        assert!(!has_background_work_signal(None));
        assert!(!has_background_work_signal(Some("")));
    }

    #[test]
    fn agent_detection_identifier_and_version_validation() {
        assert!(valid_identifier("claude_approval_panel"));
        assert!(valid_identifier("a.b-c_d"));
        assert!(!valid_identifier("-leading"));
        assert!(!valid_identifier(""));
        assert!(!valid_identifier(&format!("r{}", "x".repeat(64))));
        assert!(valid_version("1.1.0"));
        assert!(valid_version("v1+build"));
        assert!(!valid_version("1.1.0 "));
    }
}
