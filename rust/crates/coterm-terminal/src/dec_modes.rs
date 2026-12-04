use std::collections::BTreeMap;

const MAX_CARRY_UTF16: usize = 32;
const OFF_BY_DEFAULT: &[u32] = &[
    1, 9, 47, 1000, 1002, 1003, 1004, 1005, 1006, 1015, 1047, 1048, 1049, 2004,
];
const ON_BY_DEFAULT: &[u32] = &[7, 25];
const ALT_SCREEN_MODES: &[u32] = &[47, 1047, 1049];
const TUI_MOUSE_AND_FOCUS_MODES: &[u32] = &[1000, 1002, 1003, 1004, 1005, 1006, 1015];
const SHELL_INPUT_MODES: &[u32] = &[1000, 1002, 1003, 1004, 1005, 1006, 1015, 2004];

/// Renderer-bound reset appended strictly at shell prompt boundaries.
/// These bytes are never written to the PTY; they only disarm xterm's input
/// protocols after a TUI has returned control to the shell.
pub const SHELL_INPUT_MODES_RESET: &str = concat!(
    "\u{1b}[?1000l",
    "\u{1b}[?1002l",
    "\u{1b}[?1003l",
    "\u{1b}[?1004l",
    "\u{1b}[?1005l",
    "\u{1b}[?1006l",
    "\u{1b}[?1015l",
    "\u{1b}[?2004l",
);

/// Mode state outlives the bounded scrollback ring so a late renderer can
/// restore non-default DEC state before replaying the retained raw output.
#[derive(Debug, Default)]
pub struct DecModeTracker {
    modes: BTreeMap<u32, bool>,
    carry: String,
}

impl DecModeTracker {
    pub fn ingest(&mut self, chunk: &str) {
        if self.carry.is_empty() && !chunk.contains('\u{1b}') {
            return;
        }
        let mut input = std::mem::take(&mut self.carry);
        input.push_str(chunk);
        let mut cursor = 0;
        while let Some(relative) = input[cursor..].find('\u{1b}') {
            let start = cursor + relative;
            let tail = &input[start..];
            if is_partial_prefix(tail) {
                self.remember_carry(tail);
                return;
            }
            if !tail.starts_with("\u{1b}[?") {
                cursor = start + 1;
                continue;
            }
            let body_start = start + 3;
            let body = &input[body_start..];
            let Some(special_index) = body.find(|c: char| !c.is_ascii_digit() && c != ';') else {
                self.remember_carry(tail);
                return;
            };
            let special = body[special_index..].chars().next().unwrap_or_default();
            if special != 'h' && special != 'l' {
                cursor = body_start + special_index + special.len_utf8();
                continue;
            }
            let mode_body = &body[..special_index];
            if !mode_body.is_empty()
                && mode_body
                    .split(';')
                    .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
            {
                let enabled = special == 'h';
                for part in mode_body.split(';') {
                    if let Ok(mode) = part.parse::<u32>()
                        && (OFF_BY_DEFAULT.contains(&mode) || ON_BY_DEFAULT.contains(&mode))
                    {
                        self.modes.insert(mode, enabled);
                    }
                }
            }
            cursor = body_start + special_index + 1;
        }
    }

    fn remember_carry(&mut self, tail: &str) {
        if tail.encode_utf16().count() <= MAX_CARRY_UTF16
            && tail
                .strip_prefix("\u{1b}[?")
                .is_none_or(|body| body.chars().all(|c| c.is_ascii_digit() || c == ';'))
        {
            self.carry.push_str(tail);
        }
    }

    pub fn is_enabled(&self, mode: u32) -> bool {
        self.modes.get(&mode).copied().unwrap_or(false)
    }

    pub fn is_alt_screen(&self) -> bool {
        ALT_SCREEN_MODES.iter().any(|mode| self.is_enabled(*mode))
    }

    /// A shell prompt proves that the foreground TUI no longer owns input,
    /// even when that TUI exited without emitting its DEC cleanup sequences.
    pub fn reset_shell_input_modes(&mut self) {
        for mode in SHELL_INPUT_MODES {
            self.modes.insert(*mode, false);
        }
    }

    pub fn preamble(&self) -> String {
        let mut preamble = String::new();
        for (mode, enabled) in &self.modes {
            let emit = (OFF_BY_DEFAULT.contains(mode) && *enabled)
                || (ON_BY_DEFAULT.contains(mode) && !*enabled);
            if emit {
                preamble.push_str(&format!(
                    "\u{1b}[?{mode}{}",
                    if *enabled { 'h' } else { 'l' }
                ));
            }
        }
        preamble
    }
}

fn is_partial_prefix(tail: &str) -> bool {
    ["\u{1b}", "\u{1b}[", "\u{1b}[?"].contains(&tail)
}

/// Returns true when `chunk` leaves any TUI mouse/focus or alternate-screen DEC
/// private mode enabled (used to avoid resetting a TUI that started in the same
/// coalesced burst after a shell prompt). Excludes bracketed paste (?2004h)
/// because interactive shells like bash 5.1+ readline emit ?2004h at their own
/// prompt.
pub fn chunk_enables_tui_modes(chunk: &str) -> bool {
    let mut probe = DecModeTracker::default();
    probe.ingest(chunk);
    TUI_MOUSE_AND_FOCUS_MODES
        .iter()
        .chain(ALT_SCREEN_MODES.iter())
        .any(|mode| probe.is_enabled(*mode))
}

pub fn extract_tail(text: &str, max_chars: usize) -> String {
    let skip = text.chars().count().saturating_sub(max_chars);
    text.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_state_activity_dec_private_modes_survive_split_and_ring_output() {
        let mut tracker = DecModeTracker::default();
        assert_eq!(tracker.preamble(), "");
        tracker.ingest("plain\u{1b}[?1049h\u{1b}[?1000;1002;1006;2004h");
        assert_eq!(
            tracker.preamble(),
            "\u{1b}[?1000h\u{1b}[?1002h\u{1b}[?1006h\u{1b}[?1049h\u{1b}[?2004h"
        );
        tracker.ingest(&"x".repeat(250_000));
        assert!(tracker.is_enabled(1049));
        tracker.ingest("\u{1b}[?1049l\u{1b}[?25l\u{1b}[?7h");
        assert_eq!(
            tracker.preamble(),
            "\u{1b}[?25l\u{1b}[?1000h\u{1b}[?1002h\u{1b}[?1006h\u{1b}[?2004h"
        );
        tracker.ingest("\u{1b}[?25h");
        assert!(!tracker.preamble().contains("25"));
    }

    #[test]
    fn osc_state_activity_dec_modes_accept_lists_and_reject_unrelated_csi() {
        let sequence = "\u{1b}[?1;25;1000h";
        for split in 0..=sequence.len() {
            let mut tracker = DecModeTracker::default();
            tracker.ingest(&sequence[..split]);
            tracker.ingest(&sequence[split..]);
            assert_eq!(
                tracker.preamble(),
                "\u{1b}[?1h\u{1b}[?1000h",
                "split={split}"
            );
        }
        let mut tracker = DecModeTracker::default();
        tracker.ingest("\u{1b}[31m\u{1b}[2J\u{1b}[?9999h\u{1b}[?1x");
        assert_eq!(tracker.preamble(), "");
        tracker.ingest("\u{1b}[?9h\u{1b}[?1005h\u{1b}[?1015h");
        assert!(tracker.is_enabled(9));
        assert!(tracker.is_enabled(1005));
        assert!(tracker.is_enabled(1015));
    }

    #[test]
    fn osc_state_activity_dec_tail_is_short_and_viable() {
        let mut tracker = DecModeTracker::default();
        tracker.ingest(&format!("\u{1b}[?{}", "1".repeat(64)));
        tracker.ingest("h\u{1b}[?1049h");
        assert!(tracker.is_enabled(1049));
        assert!(!tracker.is_enabled(1));
    }

    #[test]
    fn shell_input_reset_clears_mouse_focus_and_paste_without_touching_alt_screen() {
        let mut tracker = DecModeTracker::default();
        tracker.ingest("\u{1b}[?1049h\u{1b}[?1000;1002;1003;1004;1005;1006;1015;2004h");
        tracker.reset_shell_input_modes();
        assert_eq!(tracker.preamble(), "\u{1b}[?1049h");
        for mode in SHELL_INPUT_MODES {
            assert!(!tracker.is_enabled(*mode));
        }
        assert!(SHELL_INPUT_MODES_RESET.contains("\u{1b}[?1004l"));
        assert!(SHELL_INPUT_MODES_RESET.ends_with("\u{1b}[?2004l"));
    }

    #[test]
    fn osc_state_activity_extract_tail_is_char_bounded() {
        assert_eq!(extract_tail("ab🙂c", 2), "🙂c");
        assert_eq!(extract_tail("ab🙂c", 0), "");
        assert_eq!(extract_tail("ab🙂c", 20), "ab🙂c");
    }
}
