//! Claude-family session summaries derived locally from JSONL transcripts.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::transcripts::{TranscriptRole, parse_claude_transcript_record};

const MAX_STORED_PROMPT_CHARS: usize = 2_000;
const MAX_SUMMARY_CHARS: usize = 180;
const MAX_PARTIAL_CHARS: usize = 1_048_576;
const SEPARATOR_MAJORITY_MIN_LENGTH: usize = 6;

const JS_WHITESPACE_CLASS: &str = r"[\x09-\x0D\x20\u{00a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]";

static BARE_SLASH_COMMAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/[a-zA-Z][a-zA-Z0-9-]*$").expect("valid slash-command regex"));
static WHITESPACE_RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("{JS_WHITESPACE_CLASS}+")).expect("valid ECMAScript whitespace regex")
});
static GUARD_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?iu)^⚠?{JS_WHITESPACE_CLASS}*(?:parallel|team)-guard:"
    ))
    .expect("valid guard-prefix regex")
});
static CLI_TOKEN_USAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?iu)[0-9]+(?:\.[0-9]+)?[km]{JS_WHITESPACE_CLASS}*/{JS_WHITESPACE_CLASS}*[0-9]+(?:\.[0-9]+)?[km]{JS_WHITESPACE_CLASS}*\({JS_WHITESPACE_CLASS}*[0-9]+%{JS_WHITESPACE_CLASS}*\)"
    ))
    .expect("valid token-usage regex")
});
static CLI_ROSTER_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?iu)^[●○]{JS_WHITESPACE_CLASS}*(?:main|[\p{{L}}\p{{N}}][\p{{L}}\p{{N}}._-]*-mate)(?-u:\b)"
    ))
    .expect("valid roster-line regex")
});
static SPACED_PIPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"{JS_WHITESPACE_CLASS}\|{JS_WHITESPACE_CLASS}"))
        .expect("valid status-pipe regex")
});
static NON_PLACEHOLDER_CHARACTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}.]").expect("valid placeholder-character regex"));
static LETTER_OR_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]").expect("valid letter-or-number regex"));

/// The latest summary candidates, retained independently in transcript order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeSummaryScanResult {
    /// Latest ai-title/custom-title record value, in file order.
    pub title: Option<String>,
    /// Latest away_summary recap, with its opt-out footer stripped.
    pub recap: Option<String>,
    /// Latest real user prompt, bounded to 2,000 Unicode scalar values.
    pub last_prompt: Option<String>,
}

pub fn create_claude_summary_scan() -> ClaudeSummaryScanResult {
    ClaudeSummaryScanResult::default()
}

/// Removes the exact opt-out hint Claude CLI appends to away-summary recaps.
pub fn strip_claude_recap_suffix(text: &str) -> String {
    let trimmed = trim_js_whitespace(text);
    trimmed
        .strip_suffix("(disable recaps in /config)")
        .unwrap_or(trimmed)
        .trim_matches(is_js_whitespace)
        .to_owned()
}

/// Folds one parsed JSONL record into the running scan.
pub fn apply_claude_summary_record(record: &Value, result: &mut ClaudeSummaryScanResult) {
    let Some(value) = record.as_object() else {
        return;
    };
    if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return;
    }

    if value.get("type").and_then(Value::as_str) == Some("ai-title")
        && let Some(title) = value.get("aiTitle").and_then(Value::as_str)
    {
        let title = trim_js_whitespace(title);
        if !title.is_empty() {
            result.title = Some(title.to_owned());
            return;
        }
    }
    if value.get("type").and_then(Value::as_str) == Some("custom-title")
        && let Some(title) = value.get("customTitle").and_then(Value::as_str)
    {
        // A blank customTitle is the user clearing the rename.
        result.title = match trim_js_whitespace(title) {
            "" => None,
            title => Some(title.to_owned()),
        };
        return;
    }
    if value.get("type").and_then(Value::as_str) == Some("system")
        && value.get("subtype").and_then(Value::as_str) == Some("away_summary")
        && let Some(content) = value.get("content").and_then(Value::as_str)
    {
        let recap = strip_claude_recap_suffix(content);
        if !recap.is_empty() {
            result.recap = Some(recap);
        }
        return;
    }

    let Some(message) = parse_claude_transcript_record(record, 0) else {
        return;
    };
    if message.role != TranscriptRole::User {
        return;
    }
    let compact = WHITESPACE_RUN.replace_all(&message.text, " ");
    let text = trim_js_whitespace(&compact);
    if text.is_empty() || BARE_SLASH_COMMAND.is_match(text) {
        return;
    }
    result.last_prompt = Some(text.chars().take(MAX_STORED_PROMPT_CHARS).collect());
}

/// Selects title, then recap, then prompt, rejecting terminal chrome at each step.
pub fn claude_session_summary_from_scan(scan: &ClaudeSummaryScanResult) -> Option<String> {
    for candidate in [&scan.title, &scan.recap, &scan.last_prompt]
        .into_iter()
        .filter_map(Option::as_deref)
    {
        let compact = WHITESPACE_RUN.replace_all(candidate, " ");
        let Some(cleaned) = clean_session_title(trim_js_whitespace(&compact)) else {
            continue;
        };
        if cleaned.chars().count() <= MAX_SUMMARY_CHARS {
            return Some(cleaned);
        }
        let mut summary = cleaned
            .chars()
            .take(MAX_SUMMARY_CHARS - 1)
            .collect::<String>();
        summary.push('…');
        return Some(summary);
    }
    None
}

/// Incremental JSONL reader. `&mut self` serializes updates without a promise queue.
#[derive(Debug, Default)]
pub struct ClaudeSessionSummaryScanner {
    pub result: ClaudeSummaryScanResult,
    file: Option<PathBuf>,
    offset: u64,
    partial: String,
    utf8_carry: Vec<u8>,
}

impl ClaudeSessionSummaryScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads bytes appended since the previous poll. Missing files and I/O errors
    /// are ignored, matching the best-effort TypeScript poller.
    pub fn update(&mut self, file: impl AsRef<Path>) {
        let file = file.as_ref();
        if self.file.as_deref() != Some(file) {
            self.reset(file);
        }
        let Ok(info) = std::fs::metadata(file) else {
            return;
        };
        if info.len() < self.offset {
            // Truncated or replaced in place: offsets and all old candidates are invalid.
            self.reset(file);
        }
        if info.len() == self.offset {
            return;
        }
        let Ok(mut handle) = File::open(file) else {
            return;
        };
        let length = (info.len() - self.offset) as usize;
        let mut buffer = vec![0_u8; length];
        let bytes_read = match handle
            .seek(SeekFrom::Start(self.offset))
            .and_then(|_| handle.read(&mut buffer))
        {
            Ok(bytes_read) => bytes_read,
            Err(_) => return,
        };
        let text = self.decode_utf8(&buffer[..bytes_read]);
        self.offset += bytes_read as u64;

        let mut body = std::mem::take(&mut self.partial);
        body.push_str(&text);
        let mut lines = body.split('\n').collect::<Vec<_>>();
        self.partial = lines.pop().unwrap_or_default().to_owned();
        // As in TypeScript, this carry cap counts UTF-16 code units, not bytes.
        if self.partial.encode_utf16().count() > MAX_PARTIAL_CHARS {
            self.partial.clear();
        }
        for line in lines {
            let trimmed = trim_js_whitespace(line);
            if trimmed.is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            apply_claude_summary_record(&record, &mut self.result);
        }
    }

    /// Incremental equivalent of Node's StringDecoder: retain only an incomplete
    /// UTF-8 suffix and replace malformed sequences rather than failing the poll.
    fn decode_utf8(&mut self, bytes: &[u8]) -> String {
        self.utf8_carry.extend_from_slice(bytes);
        let mut decoded = String::new();
        let mut consumed = 0;
        while consumed < self.utf8_carry.len() {
            match std::str::from_utf8(&self.utf8_carry[consumed..]) {
                Ok(valid) => {
                    decoded.push_str(valid);
                    consumed = self.utf8_carry.len();
                }
                Err(error) => {
                    let valid_end = consumed + error.valid_up_to();
                    let valid = std::str::from_utf8(&self.utf8_carry[consumed..valid_end])
                        .expect("Utf8Error guarantees a valid prefix");
                    decoded.push_str(valid);
                    consumed = valid_end;
                    match error.error_len() {
                        Some(error_len) => {
                            decoded.push('\u{fffd}');
                            consumed += error_len;
                        }
                        None => break,
                    }
                }
            }
        }
        self.utf8_carry.drain(..consumed);
        decoded
    }

    fn reset(&mut self, file: &Path) {
        self.file = Some(file.to_owned());
        self.offset = 0;
        self.partial.clear();
        self.utf8_carry.clear();
        self.result = create_claude_summary_scan();
    }
}

fn trim_js_whitespace(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000a}'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{000d}'
            | '\u{0020}'
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

pub fn clean_session_title(title: &str) -> Option<String> {
    let trimmed = trim_js_whitespace(title);
    if trimmed.is_empty() || is_junk_session_title(trimmed) {
        return None;
    }
    // Junk-check the raw text first so stripping ● cannot resurrect a roster row.
    let stripped = strip_leading_title_markers(trimmed);
    let stripped = trim_js_whitespace(stripped);
    if stripped.is_empty() || is_junk_session_title(stripped) {
        return None;
    }
    Some(stripped.to_owned())
}

pub fn cwd_basename(cwd: &str) -> Option<&str> {
    if cwd.is_empty() {
        return None;
    }
    cwd.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|base| !base.is_empty())
}

pub fn shell_executable_name(title: &str) -> Option<&str> {
    let trimmed = title.trim();
    let bytes = trimmed.as_bytes();
    let rooted = trimmed.starts_with(['/', '\\'])
        || bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(1) == Some(&b':')
            && bytes
                .get(2)
                .is_some_and(|byte| matches!(byte, b'/' | b'\\'));
    if !rooted {
        return None;
    }
    let leaf = trimmed
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    let executable = leaf
        .get(..leaf.len().saturating_sub(4))
        .filter(|_| leaf.len() >= 4 && leaf[leaf.len() - 4..].eq_ignore_ascii_case(".exe"));
    if executable.is_none()
        && !["pwsh", "powershell", "cmd", "bash", "wsl"]
            .iter()
            .any(|name| leaf.eq_ignore_ascii_case(name))
    {
        return None;
    }
    executable.or(Some(leaf))
}

/// A native OSC/persisted title is useful only when it is neither provider
/// chrome, the shell default, a cwd basename, nor a post-exit executable path.
pub fn is_usable_native_session_title(title: &str, shell_default: &str, cwd: &str) -> bool {
    let Some(cleaned) = clean_session_title(title) else {
        return false;
    };
    cleaned != shell_default
        && cwd_basename(cwd) != Some(cleaned.as_str())
        && shell_executable_name(&cleaned).is_none()
}

fn strip_leading_title_markers(title: &str) -> &str {
    let mut rest = title;
    loop {
        let mut chars = rest.char_indices();
        let mut marker_end = None;
        for (index, character) in chars.by_ref() {
            if is_leading_title_marker(character) {
                marker_end = Some(index + character.len_utf8());
            } else {
                break;
            }
        }
        let Some(marker_end) = marker_end else {
            return rest;
        };
        rest = &rest[marker_end..];
        rest = rest.trim_start_matches(is_js_whitespace);
    }
}

fn is_leading_title_marker(character: char) -> bool {
    matches!(
        character,
        '\u{2800}'..='\u{28ff}' | '✳' | '✱' | '✲' | '❋' | '◐' | '◑' | '◒' | '◓' | '●'
    )
}

fn is_placeholder_session_title(title: &str) -> bool {
    if title.is_empty() {
        return false;
    }
    let filtered = NON_PLACEHOLDER_CHARACTER.replace_all(title, "");
    let bare = filtered
        .strip_suffix('.')
        .unwrap_or(&filtered)
        .to_lowercase();
    matches!(
        bare.as_str(),
        "" | "claudecode"
            | "claude"
            | "claude.cmd"
            | "claude.exe"
            | "agy"
            | "agy.cmd"
            | "agy.exe"
            | "antigravity"
    )
}

fn is_junk_session_title(title: &str) -> bool {
    let trimmed = trim_js_whitespace(title);
    if trimmed.is_empty() || is_placeholder_session_title(trimmed) {
        return true;
    }
    if trimmed.starts_with('⚠') || GUARD_PREFIX.is_match(trimmed) {
        return true;
    }
    let lowered = trimmed.to_lowercase();
    if [
        "bypass permissions",
        "shift+tab to cycle",
        "esc to interrupt",
        "? for shortcuts",
    ]
    .into_iter()
    .any(|needle| lowered.contains(needle))
    {
        return true;
    }
    let characters = trimmed.chars().collect::<Vec<_>>();
    if characters
        .windows(2)
        .any(|pair| pair.iter().all(|character| matches!(character, '▸' | '⏵')))
    {
        return true;
    }
    if CLI_TOKEN_USAGE.is_match(trimmed) || CLI_ROSTER_LINE.is_match(trimmed) {
        return true;
    }
    if SPACED_PIPE.find_iter(trimmed).count() >= 2 {
        return true;
    }
    if !LETTER_OR_NUMBER.is_match(trimmed) {
        return true;
    }
    if characters.len() >= SEPARATOR_MAJORITY_MIN_LENGTH {
        let separators = characters
            .iter()
            .filter(|character| is_separator_char(**character))
            .count();
        if separators * 2 >= characters.len() {
            return true;
        }
    }
    false
}

fn is_separator_char(character: char) -> bool {
    matches!(
        character,
        '─' | '━'
            | '┄'
            | '┅'
            | '┈'
            | '┉'
            | '╌'
            | '╍'
            | '═'
            | '║'
            | '│'
            | '┃'
            | '|'
            | '—'
            | '–'
            | '-'
            | '‐'
            | '='
            | '*'
            | '~'
            | '·'
            | '•'
            | '∙'
            | ' '
            | '\u{3000}'
    )
}

#[cfg(test)]
#[path = "session_summary/transcripts_and_sessions.rs"]
mod transcripts_and_sessions;
