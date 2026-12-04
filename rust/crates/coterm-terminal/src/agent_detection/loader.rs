//! Manifest validation, override loading, and hot-reload watcher.
//!
//! Fail-closed: one invalid override rejects the whole batch and the previous
//! valid set is retained. All public failures are metadata-only codes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use serde::Serialize;

use super::{
    Alternative, MAX_FLAGS_CHARS, MAX_PATTERN_CHARS, MAX_PATTERNS_PER_GATE, MAX_RAW_JSON_BYTES,
    MAX_RULES, Manifest, Pattern, Rule, compile_regex, utf16_len, valid_identifier, valid_version,
};

const ALLOWED_FLAGS: &[char] = &['i', 'm', 's', 'u'];
const OVERRIDE_DIR_NAME: &str = "agent-detection";
const WATCH_DEBOUNCE: Duration = Duration::from_millis(200);
const WATCH_POLL: Duration = Duration::from_millis(100);

/// Metadata-only warning code; never contains a path, raw JSON, or rule text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningCode {
    OverrideDirUnreadable,
    OverrideProfileUnsupported,
    OverrideRuleProfileMismatch,
    OverrideStatFailed,
    OverrideNotFile,
    OverrideOversized,
    OverrideReadFailed,
    OverrideInvalidJson,
    OverrideSchemaRejected,
    OverrideTooManyRules,
    ContainsBadLength,
    RegexBadLength,
    FlagsDuplicate,
    FlagsDisallowed,
    RegexInvalid,
    RegexBackreference,
    RegexNestedQuantifier,
    RegexQuantifiedGroup,
    PatternUnknownShape,
}

impl WarningCode {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::OverrideDirUnreadable => "override_dir_unreadable",
            Self::OverrideProfileUnsupported => "override_profile_unsupported",
            Self::OverrideRuleProfileMismatch => "override_rule_profile_mismatch",
            Self::OverrideStatFailed => "override_stat_failed",
            Self::OverrideNotFile => "override_not_file",
            Self::OverrideOversized => "override_oversized",
            Self::OverrideReadFailed => "override_read_failed",
            Self::OverrideInvalidJson => "override_invalid_json",
            Self::OverrideSchemaRejected => "override_schema_rejected",
            Self::OverrideTooManyRules => "override_too_many_rules",
            Self::ContainsBadLength => "contains_bad_length",
            Self::RegexBadLength => "regex_bad_length",
            Self::FlagsDuplicate => "flags_duplicate",
            Self::FlagsDisallowed => "flags_disallowed",
            Self::RegexInvalid => "regex_invalid",
            Self::RegexBackreference => "regex_backreference",
            Self::RegexNestedQuantifier => "regex_nested_quantifier",
            Self::RegexQuantifiedGroup => "regex_quantified_group",
            Self::PatternUnknownShape => "pattern_unknown_shape",
        }
    }
}

impl std::fmt::Display for WarningCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_code())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadResult {
    /// The full manifest set; on failure this is the last valid set.
    pub manifests: BTreeMap<String, Manifest>,
    pub warning: Option<WarningCode>,
}

#[derive(Default)]
struct Inner {
    manifests: BTreeMap<String, Manifest>,
    user_data_path: Option<PathBuf>,
}

struct Watch {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

/// Facade owning validated manifests and an optional override watcher.
pub struct ManifestLoader {
    inner: Arc<Mutex<Inner>>,
    watch: Option<Watch>,
}

impl ManifestLoader {
    pub fn new(user_data_path: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                manifests: BTreeMap::new(),
                user_data_path,
            })),
            watch: None,
        }
    }

    /// Load bundled manifests, then layer sorted `*.json` overrides.
    pub fn load(&mut self) -> LoadResult {
        let mut inner = self.inner.lock().expect("manifest loader poisoned");
        let bundle = super::bundled_manifest_set();
        let Some(directory) = inner
            .user_data_path
            .clone()
            .map(|path| path.join(OVERRIDE_DIR_NAME))
        else {
            inner.manifests = bundle.clone();
            return LoadResult {
                manifests: bundle,
                warning: None,
            };
        };
        let current = if inner.manifests.is_empty() {
            bundle.clone()
        } else {
            inner.manifests.clone()
        };
        let result = Self::apply_overrides(&bundle, &current, &directory);
        match result.warning {
            Some(code) => {
                let retained = if inner.manifests.is_empty() {
                    bundle
                } else {
                    inner.manifests.clone()
                };
                LoadResult {
                    manifests: retained,
                    warning: Some(code),
                }
            }
            None => {
                inner.manifests = result.manifests.clone();
                LoadResult {
                    manifests: result.manifests,
                    warning: None,
                }
            }
        }
    }

    fn apply_overrides(
        bundled: &BTreeMap<String, Manifest>,
        current: &BTreeMap<String, Manifest>,
        directory: &Path,
    ) -> LoadResult {
        if !directory.exists() {
            return LoadResult {
                manifests: current.clone(),
                warning: None,
            };
        }
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(_) => {
                return LoadResult {
                    manifests: current.clone(),
                    warning: Some(WarningCode::OverrideDirUnreadable),
                };
            }
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .collect();
        files.sort_by(|left, right| {
            left.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .cmp(
                    &right
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned()),
                )
        });

        let mut candidate = current.clone();
        // Bundled families are not part of `current` until a successful load;
        // seed membership checks from the union so overrides can target them.
        let known = |profile: &str| bundled.contains_key(profile) || current.contains_key(profile);
        for file in files {
            let manifest = match validate_override_file(&file) {
                Ok(manifest) => manifest,
                Err(code) => {
                    return LoadResult {
                        manifests: current.clone(),
                        warning: Some(code),
                    };
                }
            };
            if !known(&manifest.profile) {
                return LoadResult {
                    manifests: current.clone(),
                    warning: Some(WarningCode::OverrideProfileUnsupported),
                };
            }
            if manifest
                .rules
                .iter()
                .any(|rule| rule.profile != manifest.profile)
            {
                return LoadResult {
                    manifests: current.clone(),
                    warning: Some(WarningCode::OverrideRuleProfileMismatch),
                };
            }
            candidate.insert(manifest.profile.clone(), manifest);
        }
        LoadResult {
            manifests: candidate,
            warning: None,
        }
    }

    /// Watch for override changes with a 200ms debounce. Creates the override
    /// directory when missing. Watch failure is non-fatal and silent.
    pub fn start_watch<F>(&mut self, on_reload: F)
    where
        F: Fn(LoadResult) + Send + 'static,
    {
        if self.watch.is_some() {
            return;
        }
        let directory = {
            let inner = self.inner.lock().expect("manifest loader poisoned");
            let Some(path) = inner.user_data_path.clone() else {
                return;
            };
            path.join(OVERRIDE_DIR_NAME)
        };
        if std::fs::create_dir_all(&directory).is_err() {
            return;
        }
        // Capture synchronously: changes made immediately after this method
        // returns must differ from the worker's baseline, even if its first
        // scheduled poll has not run yet.
        let initial_fingerprint = fingerprint(&directory);
        let stop = Arc::new(AtomicBool::new(false));
        let inner = Arc::clone(&self.inner);
        let thread_stop = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            let mut previous = initial_fingerprint;
            while !thread_stop.load(Ordering::Relaxed) {
                std::thread::sleep(WATCH_POLL);
                if thread_stop.load(Ordering::Relaxed) {
                    break;
                }
                let current = fingerprint(&directory);
                if current == previous {
                    continue;
                }
                // Debounce a burst of writes, then fold them into one reload.
                std::thread::sleep(WATCH_DEBOUNCE);
                if thread_stop.load(Ordering::Relaxed) {
                    break;
                }
                previous = fingerprint(&directory);
                let mut guard = match inner.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let result = reload(&mut guard);
                drop(guard);
                on_reload(result);
            }
        });
        self.watch = Some(Watch {
            stop,
            join: Some(join),
        });
    }

    pub fn get_manifests(&self) -> BTreeMap<String, Manifest> {
        self.inner
            .lock()
            .expect("manifest loader poisoned")
            .manifests
            .clone()
    }

    pub fn dispose(&mut self) {
        let Some(watch) = self.watch.take() else {
            return;
        };
        watch.stop.store(true, Ordering::Relaxed);
        if let Some(join) = watch.join {
            let _ = join.join();
        }
    }
}

impl Drop for ManifestLoader {
    fn drop(&mut self) {
        self.dispose();
    }
}

// Mirror of `ManifestLoader::load` for the worker's already-locked state.
fn reload(inner: &mut Inner) -> LoadResult {
    let bundle = super::bundled_manifest_set();
    let Some(directory) = inner
        .user_data_path
        .clone()
        .map(|path| path.join(OVERRIDE_DIR_NAME))
    else {
        inner.manifests = bundle.clone();
        return LoadResult {
            manifests: bundle,
            warning: None,
        };
    };
    let current = if inner.manifests.is_empty() {
        bundle.clone()
    } else {
        inner.manifests.clone()
    };
    let result = ManifestLoader::apply_overrides(&bundle, &current, &directory);
    match result.warning {
        Some(code) => {
            let retained = if inner.manifests.is_empty() {
                bundle
            } else {
                inner.manifests.clone()
            };
            LoadResult {
                manifests: retained,
                warning: Some(code),
            }
        }
        None => {
            inner.manifests = result.manifests.clone();
            LoadResult {
                manifests: result.manifests,
                warning: None,
            }
        }
    }
}

// Sorted (name, size, mtime) signatures; unreadable entries are skipped.
fn fingerprint(directory: &Path) -> Vec<(String, u64, u128)> {
    let mut entries = Vec::new();
    let Ok(read) = std::fs::read_dir(directory) else {
        return entries;
    };
    for entry in read.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_nanos());
        entries.push((
            entry.file_name().to_string_lossy().into_owned(),
            metadata.len(),
            modified,
        ));
    }
    entries.sort();
    entries
}

// --- Field validation -------------------------------------------------------
pub fn validate_rule_patterns(rule: &Rule) -> Result<(), WarningCode> {
    for group in [&rule.all, &rule.any, &rule.none].into_iter().flatten() {
        if group.len() > MAX_PATTERNS_PER_GATE {
            return Err(WarningCode::OverrideSchemaRejected);
        }
        for pattern in group {
            validate_pattern(pattern)?;
        }
    }
    Ok(())
}

fn validate_pattern(pattern: &Pattern) -> Result<(), WarningCode> {
    match pattern {
        Pattern::Contains(contains) => {
            if contains.contains.is_empty() || contains.contains.len() > MAX_PATTERNS_PER_GATE {
                return Err(WarningCode::OverrideSchemaRejected);
            }
            for needle in &contains.contains {
                let length = utf16_len(needle);
                if length == 0 || length > MAX_PATTERN_CHARS {
                    return Err(WarningCode::ContainsBadLength);
                }
            }
            Ok(())
        }
        Pattern::Regex(regex) => {
            let length = utf16_len(&regex.regex);
            if length == 0 || length > MAX_PATTERN_CHARS {
                return Err(WarningCode::RegexBadLength);
            }
            if let Some(flags) = &regex.flags {
                if utf16_len(flags) > MAX_FLAGS_CHARS {
                    return Err(WarningCode::FlagsDisallowed);
                }
                let mut seen = Vec::new();
                for flag in flags.chars() {
                    if seen.contains(&flag) {
                        return Err(WarningCode::FlagsDuplicate);
                    }
                    if !ALLOWED_FLAGS.contains(&flag) {
                        return Err(WarningCode::FlagsDisallowed);
                    }
                    seen.push(flag);
                }
            }
            validate_regex_safety(&regex.regex)?;
            if compile_regex(&regex.regex, regex.flags.as_deref()).is_none() {
                return Err(WarningCode::RegexInvalid);
            }
            Ok(())
        }
        Pattern::Any(group) => {
            if group.any.is_empty() || group.any.len() > MAX_PATTERNS_PER_GATE {
                return Err(WarningCode::OverrideSchemaRejected);
            }
            for alternative in &group.any {
                validate_alternative(alternative)?;
            }
            Ok(())
        }
    }
}

fn validate_alternative(alternative: &Alternative) -> Result<(), WarningCode> {
    match alternative {
        Alternative::Contains(contains) => validate_pattern(&Pattern::Contains(contains.clone())),
        Alternative::Regex(regex) => validate_pattern(&Pattern::Regex(regex.clone())),
    }
}

/// Reject backreferences and catastrophic/nested quantifier shapes.
fn validate_regex_safety(source: &str) -> Result<(), WarningCode> {
    if has_backreference(source) {
        return Err(WarningCode::RegexBackreference);
    }
    let quantifier = r"(?:[+*?]|\{\d+(?:,\d*)?\})";
    let nested = format!(r"{quantifier}\s*{quantifier}");
    if compile_regex(&nested, None).is_some_and(|regex| regex.is_match(source)) {
        return Err(WarningCode::RegexNestedQuantifier);
    }
    let quantified_group = format!(r"\)\s*{quantifier}");
    if compile_regex(&quantified_group, None).is_some_and(|regex| regex.is_match(source)) {
        return Err(WarningCode::RegexQuantifiedGroup);
    }
    Ok(())
}

fn has_backreference(source: &str) -> bool {
    let bytes = source.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            match bytes.get(index + 1).copied() {
                Some(digit) if digit.is_ascii_digit() && digit != b'0' => return true,
                Some(b'k') if bytes.get(index + 2) == Some(&b'<') => return true,
                _ => {}
            }
        }
        index += 1;
    }
    false
}

pub fn validate_manifest(manifest: &Manifest) -> Result<(), WarningCode> {
    if !valid_identifier(&manifest.profile) || !valid_version(&manifest.version) {
        return Err(WarningCode::OverrideSchemaRejected);
    }
    if manifest.rules.len() > MAX_RULES {
        return Err(WarningCode::OverrideTooManyRules);
    }
    for rule in &manifest.rules {
        if !valid_identifier(&rule.id) || !valid_identifier(&rule.profile) {
            return Err(WarningCode::OverrideSchemaRejected);
        }
        if rule.priority > 100_000 {
            return Err(WarningCode::OverrideSchemaRejected);
        }
        validate_rule_patterns(rule)?;
    }
    Ok(())
}

fn validate_override_file(path: &Path) -> Result<Manifest, WarningCode> {
    let metadata = std::fs::metadata(path).map_err(|_| WarningCode::OverrideStatFailed)?;
    if !metadata.is_file() {
        return Err(WarningCode::OverrideNotFile);
    }
    if metadata.len() > MAX_RAW_JSON_BYTES as u64 {
        return Err(WarningCode::OverrideOversized);
    }
    let raw = std::fs::read(path).map_err(|_| WarningCode::OverrideReadFailed)?;
    if raw.len() > MAX_RAW_JSON_BYTES {
        return Err(WarningCode::OverrideOversized);
    }
    let text = String::from_utf8_lossy(&raw);
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|_| WarningCode::OverrideInvalidJson)?;
    let manifest: Manifest =
        serde_json::from_value(value).map_err(|_| WarningCode::OverrideSchemaRejected)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

// Keep the `AnyGroup` import available for callers using re-exported shapes.
#[allow(unused_imports)]
use super::AnyGroup as _AnyGroup;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_detection::{RegionName, parse_manifest};
    use coterm_contracts::dto::PtyState;
    use std::sync::mpsc;

    fn rule(pattern: &str) -> Rule {
        Rule {
            id: "r1".to_owned(),
            state: PtyState::Running,
            priority: 1,
            region: RegionName::BottomNonEmpty,
            all: Some(vec![Pattern::Regex(super::super::RegexPattern {
                regex: pattern.to_owned(),
                flags: None,
            })]),
            any: None,
            none: None,
            profile: "claude-code".to_owned(),
        }
    }

    fn manifest(profile: &str, rules: Vec<Rule>) -> Manifest {
        Manifest {
            profile: profile.to_owned(),
            version: "1.0.0".to_owned(),
            rules,
        }
    }

    fn write(dir: &Path, name: &str, body: &str) {
        std::fs::write(dir.join(name), body).unwrap();
    }

    fn valid_override(profile: &str, version: &str) -> String {
        format!(
            r#"{{"profile":"{profile}","version":"{version}","rules":[{{"id":"r1","state":"running","priority":1,"region":"bottom_non_empty","all":[{{"contains":["x"]}}],"profile":"{profile}"}}]}}"#
        )
    }

    #[test]
    fn agent_detection_validate_accepts_and_rejects_regex_shapes() {
        assert!(validate_manifest(&manifest("claude-code", vec![rule(r"(?:a|b)")])).is_ok());
        assert_eq!(
            validate_manifest(&manifest("claude-code", vec![rule(r"(a)\1")])),
            Err(WarningCode::RegexBackreference)
        );
        assert_eq!(
            validate_manifest(&manifest("claude-code", vec![rule("a**")])),
            Err(WarningCode::RegexNestedQuantifier)
        );
        assert_eq!(
            validate_manifest(&manifest("claude-code", vec![rule("(ab)+")])),
            Err(WarningCode::RegexQuantifiedGroup)
        );
        assert_eq!(
            validate_manifest(&manifest("claude-code", vec![rule(r"\d+ (?:x)")])),
            Ok(())
        );
    }

    #[test]
    fn agent_detection_validate_rejects_bad_flags_and_lengths() {
        let mut bad = rule("x");
        if let Some(Pattern::Regex(regex)) = bad.all.as_mut().and_then(|group| group.first_mut()) {
            regex.flags = Some("ii".to_owned());
        }
        assert_eq!(
            validate_manifest(&manifest("claude-code", vec![bad.clone()])),
            Err(WarningCode::FlagsDuplicate)
        );
        if let Some(Pattern::Regex(regex)) = bad.all.as_mut().and_then(|group| group.first_mut()) {
            regex.flags = Some("g".to_owned());
        }
        assert_eq!(
            validate_manifest(&manifest("claude-code", vec![bad])),
            Err(WarningCode::FlagsDisallowed)
        );

        let mut long = rule(&"x".repeat(257));
        assert_eq!(
            validate_manifest(&manifest("claude-code", vec![long.clone()])),
            Err(WarningCode::RegexBadLength)
        );
        if let Some(Pattern::Regex(regex)) = long.all.as_mut().and_then(|group| group.first_mut()) {
            regex.regex = String::new();
        }
        assert_eq!(
            validate_manifest(&manifest("claude-code", vec![long])),
            Err(WarningCode::RegexBadLength)
        );
    }

    #[test]
    fn agent_detection_validate_rejects_too_many_rules_and_bad_identifiers() {
        let rules: Vec<Rule> = (0..65)
            .map(|index| {
                let mut rule = rule("x");
                rule.id = format!("r{index}");
                rule
            })
            .collect();
        assert_eq!(
            validate_manifest(&manifest("claude-code", rules)),
            Err(WarningCode::OverrideTooManyRules)
        );
        let mut bad = rule("x");
        bad.id = "-starts-with-dash".to_owned();
        assert_eq!(
            validate_manifest(&manifest("claude-code", vec![bad])),
            Err(WarningCode::OverrideSchemaRejected)
        );
    }

    #[test]
    fn agent_detection_parse_rejects_unknown_and_mixed_shapes() {
        assert!(
            parse_manifest(r#"{"profile":"codex","version":"1","rules":[],"extra":1}"#).is_err()
        );
        assert!(
            parse_manifest(r#"{"profile":"codex","version":"1","rules":[],"other":true}"#).is_err()
        );
        assert!(parse_manifest(r#"{"profile":"codex","rules":[]}"#).is_err());
        assert!(parse_manifest(
            r#"{"profile":"codex","version":"1","rules":[{"id":"r","state":"done","priority":1,"region":"osc_title","all":null,"profile":"codex"}]}"#
        )
        .is_err());
        // `any` group may not nest another `any`.
        assert!(parse_manifest(
            r#"{"profile":"codex","version":"1","rules":[{"id":"a","state":"done","priority":1,"region":"osc_title","all":[{"any":[{"any":[{"contains":["x"]}]}]}],"profile":"codex"}]}"#
        )
        .is_err());
        assert!(parse_manifest(&valid_override("codex", "1")).is_ok());
    }

    #[test]
    fn agent_detection_loader_without_path_returns_bundled() {
        let mut loader = ManifestLoader::new(None);
        let result = loader.load();
        assert_eq!(result.warning, None);
        assert_eq!(result.manifests.len(), 3);
        assert!(result.manifests.contains_key("claude-code"));
        assert!(result.manifests.contains_key("agy"));
    }

    #[test]
    fn agent_detection_loader_missing_dir_is_not_a_warning() {
        let temp = tempfile::tempdir().unwrap();
        let mut loader = ManifestLoader::new(Some(temp.path().to_path_buf()));
        let result = loader.load();
        assert_eq!(result.warning, None);
        assert_eq!(result.manifests.len(), 3);
    }

    #[test]
    fn agent_detection_loader_valid_override_replaces_family() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(OVERRIDE_DIR_NAME);
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir, "a.json", &valid_override("claude-code", "2.0.0"));
        let mut loader = ManifestLoader::new(Some(temp.path().to_path_buf()));
        let result = loader.load();
        assert_eq!(result.warning, None);
        assert_eq!(result.manifests["claude-code"].version, "2.0.0");
        assert_eq!(result.manifests["codex"].version, "1.1.0");
    }

    #[test]
    fn agent_detection_loader_rejects_whole_batch_and_retains_previous() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(OVERRIDE_DIR_NAME);
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir, "a.json", &valid_override("claude-code", "2.0.0"));
        let mut loader = ManifestLoader::new(Some(temp.path().to_path_buf()));
        assert_eq!(loader.load().warning, None);

        // Add an invalid file: the whole batch is rejected, prior valid kept.
        write(&dir, "b.json", "{not json}");
        let result = loader.load();
        assert_eq!(result.warning, Some(WarningCode::OverrideInvalidJson));
        assert_eq!(result.manifests["claude-code"].version, "2.0.0");
        assert_eq!(loader.get_manifests()["claude-code"].version, "2.0.0");
    }

    #[test]
    fn agent_detection_loader_rejects_unsupported_profile_and_mismatch() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(OVERRIDE_DIR_NAME);
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir, "a.json", &valid_override("gemini", "1"));
        let mut loader = ManifestLoader::new(Some(temp.path().to_path_buf()));
        assert_eq!(
            loader.load().warning,
            Some(WarningCode::OverrideProfileUnsupported)
        );

        write(
            &dir,
            "a.json",
            r#"{"profile":"codex","version":"1","rules":[{"id":"r","state":"done","priority":1,"region":"osc_title","profile":"claude-code"}]}"#,
        );
        assert_eq!(
            loader.load().warning,
            Some(WarningCode::OverrideRuleProfileMismatch)
        );
    }

    #[test]
    fn agent_detection_loader_rejects_oversized_file() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(OVERRIDE_DIR_NAME);
        std::fs::create_dir_all(&dir).unwrap();
        let padding = " ".repeat(MAX_RAW_JSON_BYTES + 1);
        write(
            &dir,
            "big.json",
            &format!("{}{}", valid_override("codex", "1"), padding),
        );
        let mut loader = ManifestLoader::new(Some(temp.path().to_path_buf()));
        assert_eq!(loader.load().warning, Some(WarningCode::OverrideOversized));
    }

    #[test]
    fn agent_detection_loader_ignores_non_json_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(OVERRIDE_DIR_NAME);
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir, "notes.txt", "hello");
        let mut loader = ManifestLoader::new(Some(temp.path().to_path_buf()));
        let result = loader.load();
        assert_eq!(result.warning, None);
        assert_eq!(result.manifests["codex"].version, "1.1.0");
    }

    #[test]
    fn agent_detection_watch_creates_dir_and_reloads_debounced() {
        let temp = tempfile::tempdir().unwrap();
        let mut loader = ManifestLoader::new(Some(temp.path().to_path_buf()));
        assert_eq!(loader.load().warning, None);
        let (sender, receiver) = mpsc::channel();
        loader.start_watch(move |result| {
            let _ = sender.send(result);
        });
        let dir = temp.path().join(OVERRIDE_DIR_NAME);
        assert!(dir.is_dir());
        // Burst of writes should fold into one reload.
        for _ in 0..3 {
            write(&dir, "a.json", &valid_override("codex", "3.0.0"));
        }
        let result = receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("reload fired");
        assert_eq!(result.warning, None);
        assert_eq!(result.manifests["codex"].version, "3.0.0");
        loader.dispose();
    }

    #[test]
    fn agent_detection_watch_dispose_is_clean_and_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let mut loader = ManifestLoader::new(Some(temp.path().to_path_buf()));
        loader.start_watch(|_| {});
        loader.dispose();
        loader.dispose();
    }
}
