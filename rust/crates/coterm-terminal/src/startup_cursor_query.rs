#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StartupCursorOutput {
    pub(crate) bytes: Vec<u8>,
    pub(crate) reply: bool,
}

#[derive(Debug, Default)]
pub(crate) struct StartupCursorQuery {
    state: State,
    pending: Vec<u8>,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    CsiStart,
    Csi6,
    CsiQuestion,
    CsiQuestion6,
    CsiOther,
    ControlString,
    ControlStringEscape,
    Inert,
}

/// Answers only ConPTY's startup cursor-position request, before shell text can
/// arrive. Once a request is answered or printable output is seen, this filter
/// becomes a byte-for-byte passthrough so emulators own all later DSR traffic.
impl StartupCursorQuery {
    pub(crate) const REPLY: &'static [u8] = b"\x1b[1;1R";

    pub(crate) fn ingest(&mut self, chunk: &[u8]) -> StartupCursorOutput {
        let mut forwarded = Vec::with_capacity(chunk.len());
        let mut reply = false;
        let mut cursor = 0;

        while cursor < chunk.len() {
            if self.state == State::Inert {
                forwarded.extend_from_slice(&chunk[cursor..]);
                break;
            }
            let byte = chunk[cursor];
            cursor += 1;
            match self.state {
                State::Ground => match byte {
                    0x1b => {
                        self.pending.push(byte);
                        self.state = State::Escape;
                    }
                    // C0 controls and DEL do not constitute shell text.
                    0x00..=0x1f | 0x7f => forwarded.push(byte),
                    _ => {
                        forwarded.push(byte);
                        self.state = State::Inert;
                    }
                },
                State::Escape => match byte {
                    b'[' => {
                        self.pending.push(byte);
                        self.state = State::CsiStart;
                    }
                    b']' | b'P' | b'X' | b'^' | b'_' => {
                        self.flush_pending(&mut forwarded);
                        forwarded.push(byte);
                        self.state = State::ControlString;
                    }
                    b' '..=b'/' => {
                        self.flush_pending(&mut forwarded);
                        forwarded.push(byte);
                        self.state = State::EscapeIntermediate;
                    }
                    // Preserve byte order even for malformed startup input.
                    0x00..=0x1f => {
                        self.flush_pending(&mut forwarded);
                        forwarded.push(byte);
                        self.state = State::Ground;
                    }
                    _ => {
                        self.flush_pending(&mut forwarded);
                        forwarded.push(byte);
                        self.state = State::Ground;
                    }
                },
                State::EscapeIntermediate => {
                    forwarded.push(byte);
                    self.state = State::Ground;
                }
                State::CsiStart => match byte {
                    b'6' => {
                        self.pending.push(byte);
                        self.state = State::Csi6;
                    }
                    b'?' => {
                        self.pending.push(byte);
                        self.state = State::CsiQuestion;
                    }
                    _ => self.forward_csi_byte(byte, &mut forwarded),
                },
                State::Csi6 => {
                    if byte == b'n' {
                        reply = true;
                        self.pending.clear();
                        self.state = State::Inert;
                    } else {
                        self.forward_csi_byte(byte, &mut forwarded);
                    }
                }
                State::CsiQuestion => match byte {
                    b'6' => {
                        self.pending.push(byte);
                        self.state = State::CsiQuestion6;
                    }
                    _ => self.forward_csi_byte(byte, &mut forwarded),
                },
                State::CsiQuestion6 => {
                    if byte == b'n' {
                        reply = true;
                        self.pending.clear();
                        self.state = State::Inert;
                    } else {
                        self.forward_csi_byte(byte, &mut forwarded);
                    }
                }
                State::CsiOther => match byte {
                    0x1b => {
                        self.pending.push(byte);
                        self.state = State::Escape;
                    }
                    0x18 | 0x1a => {
                        forwarded.push(byte);
                        self.state = State::Ground;
                    }
                    _ => {
                        forwarded.push(byte);
                        if is_csi_final(byte) {
                            self.state = State::Ground;
                        }
                    }
                },
                State::ControlString => match byte {
                    0x07 => {
                        forwarded.push(byte);
                        self.state = State::Ground;
                    }
                    0x1b => {
                        forwarded.push(byte);
                        self.state = State::ControlStringEscape;
                    }
                    _ => forwarded.push(byte),
                },
                State::ControlStringEscape => match byte {
                    b'\\' => {
                        forwarded.push(byte);
                        self.state = State::Ground;
                    }
                    0x1b => forwarded.push(byte),
                    _ => {
                        forwarded.push(byte);
                        self.state = State::ControlString;
                    }
                },
                State::Inert => unreachable!("inert input is forwarded above"),
            }
        }

        StartupCursorOutput {
            bytes: forwarded,
            reply,
        }
    }

    /// Release a truncated escape sequence if the PTY closes mid-sequence.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        self.state = State::Inert;
        std::mem::take(&mut self.pending)
    }

    fn forward_csi_byte(&mut self, byte: u8, forwarded: &mut Vec<u8>) {
        self.flush_pending(forwarded);
        if byte == 0x1b {
            self.pending.push(byte);
        } else {
            forwarded.push(byte);
        }
        self.state = csi_continuation(byte);
    }

    fn flush_pending(&mut self, forwarded: &mut Vec<u8>) {
        forwarded.append(&mut self.pending);
    }
}

fn is_csi_final(byte: u8) -> bool {
    (0x40..=0x7e).contains(&byte)
}

fn csi_continuation(byte: u8) -> State {
    match byte {
        0x1b => State::Escape,
        0x18 | 0x1a => State::Ground,
        _ if is_csi_final(byte) => State::Ground,
        _ => State::CsiOther,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_chunks(chunks: &[&[u8]]) -> (Vec<u8>, usize) {
        let mut filter = StartupCursorQuery::default();
        let mut forwarded = Vec::new();
        let mut replies = 0;
        for chunk in chunks {
            let result = filter.ingest(chunk);
            forwarded.extend_from_slice(&result.bytes);
            replies += usize::from(result.reply);
        }
        forwarded.extend_from_slice(&filter.finish());
        (forwarded, replies)
    }

    #[test]
    fn startup_query_is_answered_once_and_removed() {
        let (forwarded, replies) = feed_chunks(&[b"\x1b[6n\x1b[6nrest"]);
        assert_eq!(forwarded, b"\x1b[6nrest");
        assert_eq!(replies, 1);
        assert_eq!(StartupCursorQuery::REPLY, b"\x1b[1;1R");
    }

    #[test]
    fn startup_query_accepts_private_form_and_every_split() {
        for query in [b"\x1b[6n".as_slice(), b"\x1b[?6n".as_slice()] {
            for split in 0..=query.len() {
                let (forwarded, replies) = feed_chunks(&[&query[..split], &query[split..]]);
                assert!(forwarded.is_empty(), "query={query:?} split={split}");
                assert_eq!(replies, 1, "query={query:?} split={split}");
            }
        }
        let (forwarded, replies) = feed_chunks(&[b"\x1b", b"[6", b"n"]);
        assert!(forwarded.is_empty());
        assert_eq!(replies, 1);
    }

    #[test]
    fn conpty_initialization_may_precede_query() {
        let initialization = b"\x1b[?25l\x1b]0;Coterm startup\x07\x1b[2J\x1b[H\x1b(B\x1b[?6n";
        let (forwarded, replies) = feed_chunks(&[
            &initialization[..7],
            &initialization[7..23],
            &initialization[23..],
        ]);
        assert_eq!(forwarded, &initialization[..initialization.len() - 5]);
        assert_eq!(replies, 1);
    }

    #[test]
    fn printable_output_disables_startup_interception() {
        let input = b"PS C:\\work> \x1b[6n\x1b[?6n";
        let (forwarded, replies) = feed_chunks(&[&input[..4], &input[4..]]);
        assert_eq!(forwarded, input);
        assert_eq!(replies, 0);
    }

    #[test]
    fn absent_query_never_replies_and_truncated_escape_is_preserved() {
        for input in [
            b"\r\n\x1b[?25l\x1b]0;title\x1b\\".as_slice(),
            b"\x1b[6".as_slice(),
            b"\x1b[?".as_slice(),
            b"plain output\x1b[6n".as_slice(),
        ] {
            let (forwarded, replies) = feed_chunks(&[input]);
            assert_eq!(forwarded, input, "input={input:?}");
            assert_eq!(replies, 0, "input={input:?}");
        }
    }

    #[test]
    fn arbitrary_non_escape_bytes_and_chunking_are_lossless() {
        let mut seed = 0x4d59_5df4_d0f3_3473_u64;
        for length in 0..256_usize {
            let mut input = Vec::with_capacity(length);
            for _ in 0..length {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let mut byte = (seed & 0xff) as u8;
                if byte == 0x1b {
                    byte = 0x1c;
                }
                input.push(byte);
            }
            for split in 0..=input.len() {
                let (forwarded, replies) = feed_chunks(&[&input[..split], &input[split..]]);
                assert_eq!(forwarded, input, "length={length} split={split}");
                assert_eq!(replies, 0, "length={length} split={split}");
            }
        }
    }
}
