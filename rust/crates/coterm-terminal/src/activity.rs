use coterm_contracts::dto::PtyState;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StrippedTerminalOutput {
    pub text: String,
    pub title: Option<String>,
}

/// Removes complete OSC and CSI controls for activity-only inspection. The raw
/// output remains untouched for replay; this stripped copy is never persisted.
pub fn strip_terminal_control(input: &str) -> StrippedTerminalOutput {
    let mut result = StrippedTerminalOutput::default();
    let bytes = input.as_bytes();
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes[cursor] != 0x1b {
            let character = input[cursor..].chars().next().unwrap_or_default();
            result.text.push(character);
            cursor += character.len_utf8();
            continue;
        }
        match bytes.get(cursor + 1).copied() {
            Some(b']') => {
                let body_start = cursor + 2;
                let Some((body_end, sequence_end)) = find_osc_end(input, body_start) else {
                    break;
                };
                let body = &input[body_start..body_end];
                if let Some(title) = body.strip_prefix("0;").or_else(|| body.strip_prefix("2;")) {
                    result.title = Some(title.to_owned());
                }
                cursor = sequence_end;
            }
            Some(b'[') => {
                let mut end = cursor + 2;
                while end < bytes.len() {
                    if (0x40..=0x7e).contains(&bytes[end]) {
                        end += 1;
                        break;
                    }
                    end += 1;
                }
                cursor = end;
            }
            Some(_) => cursor += 2,
            None => break,
        }
    }
    result
}

fn find_osc_end(input: &str, body_start: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    let mut cursor = body_start;
    while cursor < bytes.len() {
        match bytes[cursor] {
            7 => return Some((cursor, cursor + 1)),
            0x1b if bytes.get(cursor + 1) == Some(&b'\\') => {
                return Some((cursor, cursor + 2));
            }
            _ => cursor += 1,
        }
    }
    None
}

pub fn has_visible_activity(output: &StrippedTerminalOutput) -> bool {
    !output.text.trim().is_empty()
}

pub fn is_powershell_prompt(output: &StrippedTerminalOutput) -> bool {
    let line = output
        .text
        .lines()
        .next_back()
        .unwrap_or_default()
        .trim_end();
    line.starts_with("PS D:")
        || line.starts_with("PS d:")
        || line.contains("PS D:\\")
        || line.contains("PS d:\\")
}

/// Plain-text fallback is intentionally line-anchored and attention-only. It
/// avoids treating quoted source code, prose, or an `Error:` label as a prompt.
pub fn match_agent_fallback_attention(output: &str) -> Option<PtyState> {
    let tail = output
        .chars()
        .rev()
        .take(512)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>();
    for line in tail.lines() {
        let line = line.trim_start_matches([' ', '\t']);
        let lower = line.to_ascii_lowercase();
        if starts_with_any(
            &lower,
            &[
                "do you want to",
                "would you like to",
                "allow",
                "approve",
                "trust",
            ],
        ) {
            return Some(PtyState::ApprovalRequired);
        }
        if starts_with_any(
            &lower,
            &[
                "enter to select",
                "press enter to continue",
                "type your response",
                "choose an option",
                "select an option",
            ],
        ) {
            return Some(PtyState::WaitingInput);
        }
        if starts_with_any(
            &lower,
            &["blocked", "deadlock", "waiting for lock", "cannot proceed"],
        ) {
            return Some(PtyState::Blocked);
        }
    }
    None
}

fn starts_with_any(line: &str, heads: &[&str]) -> bool {
    heads.iter().any(|head| {
        line.strip_prefix(head).is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|next| !next.is_ascii_alphanumeric() && next != '_')
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_state_activity_strips_osc_title_and_csi_without_touching_text() {
        let stripped =
            strip_terminal_control("\u{1b}]0;Agent title\u{7}\u{1b}[2J\u{1b}[31mWorking\u{1b}[0m");
        assert_eq!(stripped.title.as_deref(), Some("Agent title"));
        assert_eq!(stripped.text, "Working");
        assert!(has_visible_activity(&stripped));
        assert!(!has_visible_activity(&strip_terminal_control(
            "\u{1b}]0;Title only\u{7}\u{1b}[2J"
        )));
        assert!(is_powershell_prompt(&strip_terminal_control(
            "work\r\nPS D:\\repo> "
        )));
    }

    #[test]
    fn osc_state_activity_fallback_is_bounded_anchored_and_never_invents_errors() {
        assert_eq!(
            match_agent_fallback_attention("  Would you like to continue?"),
            Some(PtyState::ApprovalRequired)
        );
        assert_eq!(
            match_agent_fallback_attention("Choose an option:"),
            Some(PtyState::WaitingInput)
        );
        assert_eq!(
            match_agent_fallback_attention("Waiting for lock on database"),
            Some(PtyState::Blocked)
        );
        for text in [
            "const prompt = 'Would you like to continue?'",
            "I explain why Allow is a verb",
            "Error: failed",
            "allocation is not Allow",
        ] {
            assert_eq!(match_agent_fallback_attention(text), None, "{text}");
        }
        assert_eq!(
            match_agent_fallback_attention(&format!("{}Approve this", "x".repeat(600))),
            None
        );
    }
}
