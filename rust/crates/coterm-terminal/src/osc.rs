const MAX_OSC_CARRY_UTF16: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationKind {
    Approval,
    Input,
    Blocked,
    Error,
    Done,
    Info,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OscMarker {
    PromptStart,
    PromptEnd,
    PreExec,
    CommandFinished(Option<i32>),
    Command(String),
    Cwd(String),
    // Deliberately metadata-only: raw notification text never survives parsing.
    Notification(NotificationKind),
}

#[derive(Debug, Default)]
pub struct OscParser {
    carry: String,
}

impl OscParser {
    pub fn parse(&mut self, chunk: &str) -> Vec<OscMarker> {
        let (markers, carry) = parse_osc_chunk_with_carry(chunk, std::mem::take(&mut self.carry));
        self.carry = carry;
        markers
    }

    pub fn clear(&mut self) {
        self.carry.clear();
    }
}

fn find_terminator(input: &str, body_start: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    let mut index = body_start;
    while index < bytes.len() {
        match bytes[index] {
            7 => return Some((index, index + 1)),
            0x1b if bytes.get(index + 1) == Some(&b'\\') => {
                return Some((index, index + 2));
            }
            _ => index += 1,
        }
    }
    None
}

pub fn parse_osc_chunk(chunk: &str, carry: String) -> (Vec<OscMarker>, String) {
    parse_osc_chunk_with_carry(chunk, carry)
}

fn parse_osc_chunk_with_carry(chunk: &str, carry: String) -> (Vec<OscMarker>, String) {
    let mut input = carry;
    input.push_str(chunk);
    let mut markers = Vec::new();
    let mut cursor = 0;
    while let Some(relative) = input[cursor..].find('\u{1b}') {
        let start = cursor + relative;
        if start + 1 == input.len() {
            return (markers, input[start..].to_owned());
        }
        if input.as_bytes()[start + 1] != b']' {
            cursor = start + 1;
            continue;
        }
        let body_start = start + 2;
        let Some((body_end, sequence_end)) = find_terminator(&input, body_start) else {
            let tail = &input[start..];
            return if tail.encode_utf16().count() > MAX_OSC_CARRY_UTF16 {
                (markers, String::with_capacity(0))
            } else {
                (markers, tail.to_owned())
            };
        };
        // The carry bound is not a completed-sequence size limit. Complete OSC
        // bodies are consumed exactly as the TypeScript parser consumes them.
        markers.extend(parse_osc_body(&input[body_start..body_end]));
        cursor = sequence_end;
    }
    if input.ends_with('\u{1b}') {
        (markers, "\u{1b}".to_owned())
    } else {
        (markers, String::with_capacity(0))
    }
}

pub fn parse_osc_body(body: &str) -> Vec<OscMarker> {
    let segments = body.split(';').collect::<Vec<_>>();
    let Some(protocol) = segments.first() else {
        return Vec::new();
    };
    match *protocol {
        "133" | "633" => parse_shell_marker(protocol, &segments)
            .into_iter()
            .collect(),
        "9" | "99" => notification_marker(segments.last().copied().unwrap_or_default())
            .into_iter()
            .collect(),
        "777" if segments.len() >= 3 => {
            let title = segments[1];
            let body = segments[2..].join(";");
            let message = if body.trim().is_empty() { title } else { &body };
            notification_marker(message).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

fn parse_shell_marker(protocol: &str, segments: &[&str]) -> Option<OscMarker> {
    match segments.get(1).copied()? {
        "A" => Some(OscMarker::PromptStart),
        "B" => Some(OscMarker::PromptEnd),
        "C" => Some(OscMarker::PreExec),
        "D" => {
            let raw = segments.get(2..).unwrap_or_default().join(";");
            let numeric = !raw.is_empty()
                && raw
                    .strip_prefix('-')
                    .unwrap_or(&raw)
                    .chars()
                    .all(|c| c.is_ascii_digit())
                && raw
                    .strip_prefix('-')
                    .unwrap_or(&raw)
                    .chars()
                    .next()
                    .is_some();
            Some(OscMarker::CommandFinished(if numeric {
                raw.parse::<i32>().ok()
            } else {
                None
            }))
        }
        "E" if protocol == "633" => Some(OscMarker::Command(decode_escaped_command(
            segments.get(2).copied().unwrap_or_default(),
        ))),
        "P" if protocol == "633" => {
            let property = segments.get(2..)?.join(";");
            let cwd = property.strip_prefix("Cwd=")?;
            Some(OscMarker::Cwd(decode_escaped_command(cwd)))
        }
        _ => None,
    }
}

fn notification_marker(message: &str) -> Option<OscMarker> {
    (!message.trim().is_empty())
        .then(|| OscMarker::Notification(classify_notification_message(message)))
}

pub fn classify_notification_message(message: &str) -> NotificationKind {
    let text = message.to_ascii_lowercase();
    let contains_words = |words: &[&str]| {
        words.iter().any(|word| {
            text.match_indices(word).any(|(start, matched)| {
                let before = text[..start].chars().next_back();
                let end = start + matched.len();
                let after = text[end..].chars().next();
                !before.is_some_and(is_word_character) && !after.is_some_and(is_word_character)
            })
        })
    };
    if contains_words(&[
        "approve",
        "approval",
        "permission",
        "allow",
        "authorize",
        "consent",
    ]) {
        NotificationKind::Approval
    } else if contains_words(&[
        "blocked",
        "stuck",
        "waiting for lock",
        "deadlock",
        "cannot proceed",
    ]) {
        NotificationKind::Blocked
    } else if contains_words(&[
        "error",
        "failed",
        "failure",
        "panic",
        "fatal",
        "exception",
        "crash",
    ]) {
        NotificationKind::Error
    } else if contains_words(&[
        "waiting for input",
        "waiting for your",
        "enter input",
        "your input",
        "prompt for",
    ]) {
        NotificationKind::Input
    } else if contains_words(&[
        "done",
        "complete",
        "completed",
        "finished",
        "succeeded",
        "success",
    ]) {
        NotificationKind::Done
    } else {
        NotificationKind::Info
    }
}

fn is_word_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

pub fn decode_escaped_command(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\\' {
            output.push(character);
            continue;
        }
        let Some(escape) = chars.next() else {
            output.push('\\');
            break;
        };
        if escape == '\\' {
            output.push('\\');
            continue;
        }
        if escape != 'x' && escape != 'X' {
            output.push('\\');
            output.push(escape);
            continue;
        }
        let first = chars.next();
        let second = chars.next();
        let decoded = match (first, second) {
            (Some(first), Some(second)) => {
                let hex = [first, second].iter().collect::<String>();
                u8::from_str_radix(&hex, 16).ok().map(char::from)
            }
            _ => None,
        };
        if let Some(decoded) = decoded {
            output.push(decoded);
        } else {
            output.push('\\');
            output.push(escape);
            output.extend(first);
            output.extend(second);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(chunks: &[&str]) -> Vec<OscMarker> {
        let mut parser = OscParser::default();
        let mut markers = Vec::new();
        for chunk in chunks {
            markers.extend(parser.parse(chunk));
        }
        markers
    }

    #[test]
    fn osc_state_activity_133_633_lifecycle_and_terminators() {
        let lifecycle = concat!(
            "\u{1b}]633;A\u{7}\u{1b}]633;B\u{7}",
            "\u{1b}]633;E;printf\\x20hi;nonce\u{7}\u{1b}]633;C\u{7}\u{1b}]633;D;0\u{7}",
        );
        assert_eq!(
            parse_all(&[lifecycle]),
            vec![
                OscMarker::PromptStart,
                OscMarker::PromptEnd,
                OscMarker::Command("printf hi".to_owned()),
                OscMarker::PreExec,
                OscMarker::CommandFinished(Some(0)),
            ]
        );
        assert_eq!(
            parse_all(&[
                "\u{1b}]133;A\u{1b}\\\u{1b}]133;B\u{1b}\\\u{1b}]133;C\u{1b}\\\u{1b}]133;D\u{1b}\\"
            ]),
            vec![
                OscMarker::PromptStart,
                OscMarker::PromptEnd,
                OscMarker::PreExec,
                OscMarker::CommandFinished(None),
            ]
        );
        for value in ["", "12x", "+1", "0;nonce"] {
            assert_eq!(
                parse_all(&[&format!("\u{1b}]633;D;{value}\u{7}")]),
                vec![OscMarker::CommandFinished(None)]
            );
        }
        assert_eq!(
            parse_all(&["\u{1b}]633;D;-7\u{7}"]),
            vec![OscMarker::CommandFinished(Some(-7))]
        );
        assert!(parse_all(&["\u{1b}]133;E;echo\\x20no\u{7}"]).is_empty());
        assert!(parse_all(&["\u{1b}]133;P;Cwd=/tmp\u{7}"]).is_empty());
    }

    #[test]
    fn osc_state_activity_every_sequence_split_reassembles() {
        let sequence = "\u{1b}]633;E;echo\\x20hi;nonce\u{1b}\\";
        let expected = vec![OscMarker::Command("echo hi".to_owned())];
        for split in 0..=sequence.len() {
            if sequence.is_char_boundary(split) {
                assert_eq!(
                    parse_all(&[&sequence[..split], &sequence[split..]]),
                    expected,
                    "split={split}"
                );
            }
        }
        assert_eq!(
            parse_all(&["\u{1b}]633;A", "\u{7}text\u{1b}]633;D;0", "\u{7}"]),
            vec![OscMarker::PromptStart, OscMarker::CommandFinished(Some(0))]
        );
        assert!(parse_all(&["plain text\u{1b}", "X"]).is_empty());
    }

    #[test]
    fn osc_state_activity_notifications_keep_only_precedence_classified_kind() {
        for (message, kind) in [
            ("Approval required; error", NotificationKind::Approval),
            ("Waiting for lock; error", NotificationKind::Blocked),
            ("Exception; waiting for input", NotificationKind::Error),
            ("Waiting for your reply; completed", NotificationKind::Input),
            ("Completed successfully", NotificationKind::Done),
            (
                "Source approvalRequired is unchanged",
                NotificationKind::Info,
            ),
        ] {
            assert_eq!(classify_notification_message(message), kind);
        }
        assert_eq!(
            parse_all(&["\u{1b}]99;i=1:d=0;error failed\u{7}"]),
            vec![OscMarker::Notification(NotificationKind::Error)]
        );
        assert_eq!(
            parse_all(&["\u{1b}]777;anything;Build;Completed successfully\u{1b}\\"]),
            vec![OscMarker::Notification(NotificationKind::Done)]
        );
        assert_eq!(
            parse_all(&["\u{1b}]9;ordinary progress;still working\u{7}"]),
            vec![OscMarker::Notification(NotificationKind::Info)]
        );
        assert!(parse_all(&["\u{1b}]9;   \u{7}"]).is_empty());
    }

    #[test]
    fn osc_state_activity_escaped_commands_and_cwd_decode() {
        assert_eq!(
            decode_escaped_command(r"a\x20b\X41\\c\q\xZ1"),
            "a bA\\c\\q\\xZ1"
        );
        assert_eq!(decode_escaped_command(r"abc\x"), r"abc\x");
        assert_eq!(decode_escaped_command(r"one\x3btwo"), "one;two");
        assert_eq!(
            parse_all(&["\u{1b}]633;P;Cwd=/tmp/hello\\x20world\u{7}"]),
            vec![OscMarker::Cwd("/tmp/hello world".to_owned())]
        );
        assert_eq!(
            parse_all(&["\u{1b}]633;P;Cwd=/tmp/a;b\u{7}"]),
            vec![OscMarker::Cwd("/tmp/a;b".to_owned())]
        );
    }

    #[test]
    fn osc_state_activity_bounds_only_unterminated_sequences() {
        let long = "x".repeat(MAX_OSC_CARRY_UTF16 * 2);
        assert!(parse_all(&[&format!("\u{1b}]633;E;{long}")]).is_empty());
        assert_eq!(
            parse_all(&[&format!("\u{1b}]633;E;{long}\u{7}")]),
            vec![OscMarker::Command(long)]
        );
        assert!(parse_all(&["\u{1b}]0;window title\u{7}"]).is_empty());
        assert!(parse_all(&["plain output\u{1b}[31m"]).is_empty());
    }
}
