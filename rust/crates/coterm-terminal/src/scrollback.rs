//! Bounded, append-oriented terminal recovery history.
//!
//! The TypeScript manager counts UTF-16 code units. The Rust port deliberately
//! counts Unicode scalar values instead: the recovery cap is 250K Unicode chars
//! and truncation must never split a UTF-8 character.

pub const SCROLLBACK_MAX_CHARS: usize = 250_000;

#[derive(Debug, Default)]
pub(crate) struct ScrollbackBuffer {
    chunks: Vec<String>,
    len_chars: usize,
}

impl ScrollbackBuffer {
    pub(crate) fn push(&mut self, data: String) {
        self.len_chars += data.chars().count();
        self.chunks.push(data);
        if self.len_chars > SCROLLBACK_MAX_CHARS {
            self.len_chars =
                trim_scrollback_chunks(&mut self.chunks, self.len_chars, SCROLLBACK_MAX_CHARS);
        }
    }

    pub(crate) fn snapshot(&self) -> String {
        self.chunks.concat()
    }

    pub(crate) fn tail(&self, max_chars: usize) -> String {
        if max_chars == 0 || self.len_chars == 0 {
            return String::new();
        }
        let joined = self.snapshot();
        let truncated = self.len_chars >= max_chars;
        let tail = suffix_chars(&joined, max_chars);
        if !truncated {
            return tail.to_owned();
        }
        // A bounded tail must not start with the remainder of a partial line.
        // If the retained text is one unterminated line, preserve the hard cut.
        if let Some(newline) = tail
            .char_indices()
            .find(|(_, character)| *character == '\n')
            && newline.0 > 0
            && newline.0 + 1 < tail.len()
        {
            return tail[newline.0 + 1..].to_owned();
        }
        tail.to_owned()
    }
}

/// Return a scrollback no longer than `max_chars` Unicode scalar values.
/// When truncation is needed, drop the partial first line so recovery does not
/// begin in the middle of an ANSI-writing line. Fall back to a hard character
/// boundary when there is no newline at or after the cut point.
pub fn truncate_scrollback(combined: &str, max_chars: usize) -> String {
    let total = combined.chars().count();
    if total <= max_chars {
        return combined.to_owned();
    }
    let drop = scrollback_drop_length(&[combined.to_owned()], total, max_chars);
    suffix_chars(combined, total - drop).to_owned()
}

/// Trim append-ordered chunks without materializing the joined recovery buffer.
/// Returns the new joined length in Unicode scalar values.
pub fn trim_scrollback_chunks(
    chunks: &mut Vec<String>,
    total_chars: usize,
    max_chars: usize,
) -> usize {
    let drop = scrollback_drop_length(chunks, total_chars, max_chars);
    if drop == 0 {
        return total_chars;
    }

    let mut remaining = drop;
    let mut first_kept = 0;
    while first_kept < chunks.len() {
        let length = chunks[first_kept].chars().count();
        if length > remaining {
            break;
        }
        remaining -= length;
        first_kept += 1;
    }
    if first_kept > 0 {
        chunks.drain(..first_kept);
    }
    if remaining > 0 && !chunks.is_empty() {
        chunks[0] = drop_char_prefix(&chunks[0], remaining).to_owned();
    }
    total_chars - drop
}

fn scrollback_drop_length(chunks: &[String], total_chars: usize, max_chars: usize) -> usize {
    if total_chars <= max_chars {
        return 0;
    }
    let cut = total_chars - max_chars;
    let mut offset = 0;
    for chunk in chunks {
        let start = cut.saturating_sub(offset);
        if let Some((newline_index, _)) =
            chunk
                .char_indices()
                .enumerate()
                .find(|(character_index, (_, character))| {
                    *character_index >= start && *character == '\n'
                })
        {
            return offset + newline_index + 1;
        }
        offset += chunk.chars().count();
    }
    cut
}

fn drop_char_prefix(value: &str, count: usize) -> &str {
    if count == 0 {
        return value;
    }
    value
        .char_indices()
        .nth(count)
        .map_or("", |(byte_index, _)| &value[byte_index..])
}

fn suffix_chars(value: &str, count: usize) -> &str {
    let total = value.chars().count();
    drop_char_prefix(value, total.saturating_sub(count))
}

#[cfg(test)]
mod scrollback_and_output {
    use super::*;

    fn append(chunks: &mut Vec<String>, total: &mut usize, data: &str, max: usize) {
        chunks.push(data.to_owned());
        *total += data.chars().count();
        if *total > max {
            *total = trim_scrollback_chunks(chunks, *total, max);
        }
    }

    #[test]
    fn scrollback_and_output_chunked_trimming_matches_joined_unicode_reference() {
        let pieces = [
            "前🙂",
            "123\r\n",
            "ab",
            "c\n",
            "🚀🚀🚀",
            "no-newline",
            "\n",
            "最後🙂",
        ];
        for max in 1..40 {
            let mut reference = String::new();
            let mut chunks = Vec::new();
            let mut total = 0;
            for _ in 0..30 {
                for piece in pieces {
                    reference.push_str(piece);
                    reference = truncate_scrollback(&reference, max);
                    append(&mut chunks, &mut total, piece, max);
                    assert_eq!(chunks.concat(), reference, "max={max}");
                    assert_eq!(
                        chunks
                            .iter()
                            .map(|chunk| chunk.chars().count())
                            .sum::<usize>(),
                        total
                    );
                    assert!(total <= max);
                }
            }
        }
    }

    #[test]
    fn scrollback_and_output_multibyte_cap_never_splits_characters() {
        let exact = "前".repeat(SCROLLBACK_MAX_CHARS - 2) + "🙂🚀";
        assert_eq!(truncate_scrollback(&exact, SCROLLBACK_MAX_CHARS), exact);
        let result = truncate_scrollback(&(exact + "x"), SCROLLBACK_MAX_CHARS);
        assert_eq!(result.chars().count(), SCROLLBACK_MAX_CHARS);
        assert!(result.ends_with("🙂🚀x"));
        assert!(result.is_char_boundary(0));
        assert!(result.is_char_boundary(result.len()));
    }

    #[test]
    fn scrollback_and_output_line_drop_and_hard_cut_match_original_rules() {
        let input = format!("{}\n{}", "a".repeat(50_000), "b".repeat(249_999));
        assert_eq!(truncate_scrollback(&input, 250_000), "b".repeat(249_999));
        assert_eq!(
            truncate_scrollback(&"z".repeat(300_000), 250_000),
            "z".repeat(250_000)
        );
        assert_eq!(
            truncate_scrollback(&format!("{}🙂", "y".repeat(300_000)), 250_000)
                .chars()
                .count(),
            250_000
        );
    }

    #[test]
    fn scrollback_and_output_tail_is_bounded_and_drops_a_partial_line() {
        let mut buffer = ScrollbackBuffer::default();
        buffer.push("discard🙂\nkeep-".to_owned());
        buffer.push("前🙂\nlast".to_owned());
        assert_eq!(buffer.tail(12), "last");
        assert_eq!(buffer.tail(buffer.len_chars), "keep-前🙂\nlast");
        assert_eq!(buffer.tail(0), "");
        assert_eq!(buffer.tail(1000), "discard🙂\nkeep-前🙂\nlast");
    }
}
