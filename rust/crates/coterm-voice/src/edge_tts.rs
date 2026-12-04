//! Native read-aloud synthesis over the Edge WebSocket protocol.
//!
//! The only production destination is the fixed Microsoft endpoint. Audio is
//! collected exclusively from the service's framed binary messages; no bytes
//! are generated locally when a turn fails or contains no audio.

// Protocol and Sec-MS-GEC v2 algorithm adapted from node-edge-tts 1.2.12,
// Copyright (c) 2022 SchneeHertz, MIT License; see this crate's NOTICE file.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, header};
use uuid::Uuid;

use crate::read_aloud::ReadAloudTts;

const MAX_TEXT_CODE_POINTS: usize = 4_000;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const EDGE_ENDPOINT: &str = "wss://api.msedgeservices.com/tts/cognitiveservices/websocket/v1";
const TRUSTED_CLIENT_TOKEN: &str = "6A5AA1D4EAFF4E9FB37E23D68491D6F4";
const SEC_MS_GEC_VERSION: &str = "2-143.0.3650.75";
const ORIGIN: &str = "chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36 Edg/143.0.0.0";
const WINDOWS_FILE_TIME_EPOCH_SECONDS: i128 = 11_644_473_600;
const GEC_HASH_PREFIX: &[u8] = b"Copyright (C) Microsoft Corporation. All rights reserved.";

const SPEECH_CONFIG: &str = concat!(
    "Content-Type:application/json; charset=utf-8\r\n",
    "Path:speech.config\r\n\r\n",
    "{\"context\":{\"synthesis\":{\"audio\":{\"metadataoptions\":{",
    "\"sentenceBoundaryEnabled\":\"false\",\"wordBoundaryEnabled\":\"true\"},",
    "\"outputFormat\":\"audio-24khz-48kbitrate-mono-mp3\"}}}}",
);

/// A stateless Edge synthesizer. Each call opens one bounded WebSocket turn.
pub struct EdgeTts {
    // This is fixed to EDGE_ENDPOINT outside unit tests. In particular, there
    // is deliberately no public endpoint override.
    endpoint: String,
    timeout: Duration,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl EdgeTts {
    pub fn new() -> Self {
        Self {
            endpoint: EDGE_ENDPOINT.to_owned(),
            timeout: DEFAULT_TIMEOUT,
            clock: Arc::new(|| Utc::now().timestamp_millis() as f64 / 1_000.0),
        }
    }

    #[cfg(test)]
    fn for_test(endpoint: String, unix_seconds: f64, timeout: Duration) -> Self {
        Self {
            endpoint,
            timeout,
            clock: Arc::new(move || unix_seconds),
        }
    }

    fn websocket_url(&self) -> String {
        format!(
            "{}?Ocp-Apim-Subscription-Key={TRUSTED_CLIENT_TOKEN}&Sec-MS-GEC={}&Sec-MS-GEC-Version={SEC_MS_GEC_VERSION}",
            self.endpoint,
            sec_ms_gec_v2((self.clock)()),
        )
    }

    async fn synthesize_turn(&self, text: &str, voice: &str) -> Result<Vec<u8>, EdgeTtsError> {
        let request_id = Uuid::new_v4().simple().to_string();
        let mut request = self
            .websocket_url()
            .into_client_request()
            .map_err(|_| EdgeTtsError::Connect)?;
        let headers = request.headers_mut();
        headers.insert(
            header::HOST,
            HeaderValue::from_static("speech.platform.bing.com"),
        );
        headers.insert(header::ORIGIN, HeaderValue::from_static(ORIGIN));
        headers.insert(header::USER_AGENT, HeaderValue::from_static(USER_AGENT));
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip, deflate, br, zstd"),
        );
        headers.insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.9"),
        );

        let (mut socket, _) = connect_async(request)
            .await
            .map_err(|_| EdgeTtsError::Connect)?;
        socket
            .send(Message::Text(SPEECH_CONFIG.into()))
            .await
            .map_err(|_| EdgeTtsError::Send)?;
        socket
            .send(Message::Text(ssml_message(text, voice, &request_id).into()))
            .await
            .map_err(|_| EdgeTtsError::Send)?;

        let mut audio = Vec::new();
        loop {
            match socket.next().await {
                Some(Ok(Message::Binary(frame))) => {
                    audio.extend_from_slice(audio_payload(&frame)?);
                }
                Some(Ok(Message::Text(message))) if message.contains("Path:turn.end") => break,
                Some(Ok(Message::Close(_))) | None => {
                    return Err(EdgeTtsError::ClosedBeforeTurnEnd);
                }
                Some(Ok(_)) => {}
                // At this point every transport error terminates the turn before
                // its required turn.end marker. Keep this failure deterministic.
                Some(Err(_)) => return Err(EdgeTtsError::ClosedBeforeTurnEnd),
            }
        }

        // Closing is best-effort after the protocol has completed successfully.
        // A failed close must not turn genuine received MP3 data into an error.
        let _ = socket.close(None).await;
        if audio.is_empty() {
            Err(EdgeTtsError::NoAudio)
        } else {
            Ok(audio)
        }
    }
}

impl Default for EdgeTts {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for EdgeTts {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("EdgeTts")
    }
}

#[async_trait]
impl ReadAloudTts for EdgeTts {
    async fn synthesize_mp3(&self, text: &str, voice: &str) -> Result<Vec<u8>, String> {
        if voice.is_empty()
            || !voice
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(EdgeTtsError::InvalidVoice.code().to_owned());
        }
        let text = prepare_text(text);
        if text.is_empty() {
            return Ok(Vec::new());
        }

        match tokio::time::timeout(self.timeout, self.synthesize_turn(&text, voice)).await {
            Ok(result) => result.map_err(|error| error.code().to_owned()),
            Err(_) => Err(EdgeTtsError::Timeout.code().to_owned()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EdgeTtsError {
    InvalidVoice,
    Timeout,
    Connect,
    Send,
    MalformedAudioFrame,
    ClosedBeforeTurnEnd,
    NoAudio,
}

impl EdgeTtsError {
    const fn code(self) -> &'static str {
        match self {
            Self::InvalidVoice => "edge_tts_invalid_voice",
            Self::Timeout => "edge_tts_timeout",
            Self::Connect => "edge_tts_connect_failed",
            Self::Send => "edge_tts_send_failed",
            Self::MalformedAudioFrame => "edge_tts_malformed_audio_frame",
            Self::ClosedBeforeTurnEnd => "edge_tts_closed_before_turn_end",
            Self::NoAudio => "edge_tts_no_audio",
        }
    }
}

impl fmt::Display for EdgeTtsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for EdgeTtsError {}

fn prepare_text(text: &str) -> String {
    trim_js(text).chars().take(MAX_TEXT_CODE_POINTS).collect()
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

fn trim_js(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

fn escape_xml(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn ssml_message(text: &str, voice: &str, request_id: &str) -> String {
    format!(
        "X-RequestId:{request_id}\r\nContent-Type:application/ssml+xml\r\nPath:ssml\r\n\r\n{}",
        ssml_body(text, voice),
    )
}

fn ssml_body(text: &str, voice: &str) -> String {
    format!(
        "<speak version=\"1.0\" xmlns=\"http://www.w3.org/2001/10/synthesis\" xmlns:mstts=\"https://www.w3.org/2001/mstts\" xml:lang=\"zh-CN\">\n          <voice name=\"{voice}\">\n            <prosody rate=\"default\" pitch=\"default\" volume=\"default\">\n              {}\n            </prosody>\n          </voice>\n        </speak>",
        escape_xml(text),
    )
}

fn audio_payload(frame: &[u8]) -> Result<&[u8], EdgeTtsError> {
    let length_bytes: [u8; 2] = frame
        .get(..2)
        .ok_or(EdgeTtsError::MalformedAudioFrame)?
        .try_into()
        .map_err(|_| EdgeTtsError::MalformedAudioFrame)?;
    let payload_offset = 2 + usize::from(u16::from_be_bytes(length_bytes));
    frame
        .get(payload_offset..)
        .ok_or(EdgeTtsError::MalformedAudioFrame)
}

fn sec_ms_gec_v2(unix_seconds: f64) -> String {
    debug_assert!(unix_seconds.is_finite());
    let epoch_seconds = unix_seconds.floor() as i128 + WINDOWS_FILE_TIME_EPOCH_SECONDS;
    let rounded_seconds = epoch_seconds - epoch_seconds.rem_euclid(300);
    let ticks = rounded_seconds * 10_000_000;
    let data = format!("{ticks}{TRUSTED_CLIENT_TOKEN}");

    let mut hasher = Sha256::new();
    hasher.update(GEC_HASH_PREFIX);
    hasher.update(data.as_bytes());
    let sha = hasher.finalize();
    let cs64 = cs64_digest(data.as_bytes(), &sha);
    let mut token = String::with_capacity(81);
    for byte in cs64.iter().chain(sha.iter()) {
        use fmt::Write as _;
        write!(token, "{byte:02X}").expect("writing to String cannot fail");
    }
    token.insert(16, '-');
    token
}

fn cs64_digest(data: &[u8], sha: &[u8]) -> [u8; 8] {
    const COEFFICIENTS: [(u32, u32); 14] = [
        (0xE82E91B1, 0xB32700D0),
        (0x44DE24C6, 0x88DFF51D),
        (0x3BEB65BC, 0x29514038),
        (0xC89C5933, 0xB328CBDF),
        (0x8D1EC211, 0xD405B4D5),
        (0x314EF5D5, 0x26E55F3C),
        (0xE92491B1, 0x607801C6),
        (0xF0A5B9D5, 0x82B2C1FB),
        (0x06064CF3, 0xFA51A3DA),
        (0xDA79FA60, 0x207CC464),
        (0xBED20560, 0x3C3C74F3),
        (0x89F9C9F8, 0xD2D14B61),
        (0x35FA38C6, 0xBB04A2C1),
        (0xCB49E3C6, 0xC5626167),
    ];

    let key_a = u32::from_le_bytes(sha[0..4].try_into().expect("SHA-256 prefix")) | 1;
    let key_b = u32::from_le_bytes(sha[4..8].try_into().expect("SHA-256 prefix")) | 1;
    let factors = [
        key_a.wrapping_mul(0x82893933),
        key_b.wrapping_mul(0x82893933),
    ];
    let mut terms: Vec<u32> = COEFFICIENTS
        .iter()
        .enumerate()
        .map(|(index, (coefficient, _))| coefficient.wrapping_mul(factors[index % 2]))
        .collect();
    let mut offsets: Vec<u32> = COEFFICIENTS.iter().map(|(_, offset)| *offset).collect();

    let padded_length = (data.len() + 1).div_ceil(8) * 8;
    let mut padded = vec![0_u8; padded_length];
    padded[1..=data.len()].copy_from_slice(data);
    for (index, word) in padded.as_chunks::<4>().0.iter().enumerate() {
        let word = u32::from_le_bytes(*word);
        let even = index % 2 == 0;
        let mut term = word.wrapping_mul(if even { key_a } else { key_b });
        let mut offset =
            word.rotate_left(16)
                .wrapping_mul(if even { 0xEF0569FB } else { 0xC31713DB });
        if index == 0 {
            term = term.wrapping_add(factors[0].wrapping_mul(0xF2F90B1A));
            offset = offset.wrapping_add(0x0B1A0000);
        }
        terms.push(term);
        offsets.push(offset);
    }

    let mut swap_acc = 0_u32;
    let mut swap_last = 0_u32;
    let mut state = 0_u32;
    let mut acc = 0_u32;
    for index in (0..terms.len()).step_by(2) {
        let x = terms[index];
        let y = terms[index + 1];
        let mut t = offsets[index].wrapping_add(x).rotate_left(16);
        let mut q = t.wrapping_mul(0x76F50F34);
        swap_acc =
            swap_acc.wrapping_add(q.rotate_left(16).wrapping_mul(0xC3EFEA97).wrapping_add(q));
        t = offsets[index + 1].wrapping_add(y).rotate_left(16);
        q = t.wrapping_mul(0x1881CE3C);
        swap_last = q.rotate_left(16).wrapping_mul(0x35BD1EC9).wrapping_add(q);
        swap_acc = swap_acc.wrapping_add(swap_last);
        state = state.wrapping_mul(key_a).wrapping_add(x);
        for constant in [0xCF98B111, 0x87085B9F, 0x12CEB96D, 0x257E1D83] {
            state = state.rotate_left(16).wrapping_mul(constant);
        }
        acc = acc.wrapping_add(state);
        t = state.wrapping_mul(key_b).wrapping_add(y);
        t = t.rotate_left(16).wrapping_mul(0xA27416F5);
        t = t.rotate_left(16).wrapping_mul(0xD38396FF);
        state = t
            .rotate_left(16)
            .wrapping_mul(0x7C932B89)
            .rotate_left(16)
            .wrapping_mul(0xBFA49F69);
        acc = acc.wrapping_add(state);
    }

    let mut result = [0_u8; 8];
    result[..4].copy_from_slice(&(swap_last ^ state).to_le_bytes());
    result[4..].copy_from_slice(&(swap_acc ^ acc).to_le_bytes());
    result
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    use tokio_tungstenite::tungstenite::http::{HeaderMap, Uri};
    use tokio_tungstenite::{accept_async, accept_hdr_async};

    use super::*;

    type TestStream = WebSocketStream<TcpStream>;

    #[derive(Debug)]
    struct ObservedHandshake {
        uri: Uri,
        headers: HeaderMap,
    }

    #[derive(Debug)]
    struct Exchange {
        handshake: ObservedHandshake,
        config: String,
        ssml: String,
    }

    #[allow(clippy::result_large_err)] // tungstenite's handshake callback signature
    async fn accept_with_handshake(stream: TcpStream) -> (TestStream, ObservedHandshake) {
        let handshake = Arc::new(Mutex::new(None));
        let captured = Arc::clone(&handshake);
        let callback = |request: &Request, response: Response| {
            let result = Ok(response);
            *captured.lock().expect("handshake mutex") = Some(ObservedHandshake {
                uri: request.uri().clone(),
                headers: request.headers().clone(),
            });
            result
        };
        let socket = accept_hdr_async(stream, callback)
            .await
            .expect("accept websocket");
        let handshake = handshake
            .lock()
            .expect("handshake mutex")
            .take()
            .expect("request captured");
        (socket, handshake)
    }

    async fn next_text<S>(socket: &mut WebSocketStream<S>) -> String
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Text(text))) => return text.to_string(),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    other => panic!("expected text message, got {other:?}"),
                }
            }
        })
        .await
        .expect("text message deadline")
    }

    async fn next_two_texts(socket: &mut TestStream) -> (String, String) {
        let config = next_text(socket).await;
        let ssml = next_text(socket).await;
        (config, ssml)
    }

    fn audio_frame(header_bytes: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(2 + header_bytes.len() + payload.len());
        frame.extend_from_slice(
            &u16::try_from(header_bytes.len())
                .expect("small test header")
                .to_be_bytes(),
        );
        frame.extend_from_slice(header_bytes);
        frame.extend_from_slice(payload);
        frame
    }

    fn turn_end() -> Message {
        Message::Text("X-RequestId:test\r\nPath:turn.end\r\n\r\n".into())
    }

    fn test_tts(address: std::net::SocketAddr, timeout: Duration) -> EdgeTts {
        EdgeTts::for_test(
            format!("ws://{address}/tts/cognitiveservices/websocket/v1"),
            1_767_225_600.987,
            timeout,
        )
    }

    async fn local_listener() -> (TcpListener, std::net::SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let address = listener.local_addr().expect("loopback address");
        (listener, address)
    }

    async fn join_server<T>(server: JoinHandle<T>) -> T {
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("local server deadline")
            .expect("local server task")
    }

    #[test]
    fn default_is_thirty_seconds_and_debug_conceals_configuration() {
        let tts = EdgeTts::default();
        assert_eq!(tts.timeout, Duration::from_secs(30));
        assert_eq!(format!("{tts:?}"), "EdgeTts");
        assert!(!format!("{tts:?}").contains("msedgeservices"));
    }

    #[test]
    fn sec_ms_gec_v2_matches_reference_goldens() {
        for (unix_seconds, expected) in [
            (
                0.0,
                "52BC7A17B50DFEC9-28C4394775C8751CD2F6859C030C06DB1489ACAB3B3A7651831FC26895177ED6",
            ),
            (
                1_767_225_600.0,
                "723A6EBC411B23BB-214991EA6B1E401F3D777A699DDDEE75E29740EA7A5DCD1007366FA1090DD267",
            ),
            (
                1_767_225_600.987,
                "723A6EBC411B23BB-214991EA6B1E401F3D777A699DDDEE75E29740EA7A5DCD1007366FA1090DD267",
            ),
            (
                2_000_000_000.0,
                "2D62557F1142BC5D-FD9C30C68FF194A5EE6B45FEFC5E2BA1D1239F88A90569AB55CFFFAA7799F40E",
            ),
        ] {
            assert_eq!(sec_ms_gec_v2(unix_seconds), expected);
        }
    }

    #[test]
    fn input_uses_javascript_whitespace_and_unicode_code_point_cap() {
        let whitespace = "\u{0009}\u{000b}\u{000c}\u{00a0}\u{1680}\u{2000}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";
        assert_eq!(
            prepare_text(&format!("{whitespace}\r\n speech \n{whitespace}")),
            "speech"
        );
        assert_eq!(prepare_text("\u{180e}"), "\u{180e}");
        assert!(prepare_text(whitespace).is_empty());

        let long = format!("{}é{}", "a".repeat(3_999), "😀ignored");
        let capped = prepare_text(&long);
        assert_eq!(capped.chars().count(), MAX_TEXT_CODE_POINTS);
        assert!(capped.ends_with('é'));
    }

    #[test]
    fn config_and_ssml_match_the_reference_protocol() {
        assert_eq!(
            SPEECH_CONFIG,
            "Content-Type:application/json; charset=utf-8\r\nPath:speech.config\r\n\r\n{\"context\":{\"synthesis\":{\"audio\":{\"metadataoptions\":{\"sentenceBoundaryEnabled\":\"false\",\"wordBoundaryEnabled\":\"true\"},\"outputFormat\":\"audio-24khz-48kbitrate-mono-mp3\"}}}}",
        );
        assert_eq!(
            ssml_body("<&>\"'😀", "zh-TW-HsiaoChenNeural"),
            "<speak version=\"1.0\" xmlns=\"http://www.w3.org/2001/10/synthesis\" xmlns:mstts=\"https://www.w3.org/2001/mstts\" xml:lang=\"zh-CN\">\n          <voice name=\"zh-TW-HsiaoChenNeural\">\n            <prosody rate=\"default\" pitch=\"default\" volume=\"default\">\n              &lt;&amp;&gt;&quot;&apos;😀\n            </prosody>\n          </voice>\n        </speak>",
        );
    }

    #[test]
    fn binary_framing_accepts_exact_lengths_and_rejects_bad_lengths() {
        let frame = audio_frame(b"Path:audio\r\n", b"real mp3 bytes");
        assert_eq!(audio_payload(&frame).unwrap(), b"real mp3 bytes");
        assert_eq!(
            audio_payload(&audio_frame(b"Path:audio\r\n", b"")).unwrap(),
            b""
        );
        for malformed in [vec![], vec![0], vec![0, 5, 1, 2]] {
            assert_eq!(
                audio_payload(&malformed),
                Err(EdgeTtsError::MalformedAudioFrame),
            );
        }
    }

    #[tokio::test]
    async fn empty_and_invalid_inputs_never_connect() {
        let (listener, address) = local_listener().await;
        let tts = test_tts(address, Duration::from_secs(1));
        assert_eq!(
            tts.synthesize_mp3(" \n\t", "zh-TW-HsiaoChenNeural").await,
            Ok(Vec::new()),
        );
        assert_eq!(
            tts.synthesize_mp3(" \n\t", "voice.name").await,
            Err(EdgeTtsError::InvalidVoice.code().to_owned()),
        );
        for voice in ["", "has space", "voice.name", "voice/zh", "聲音", "a:b"] {
            assert_eq!(
                tts.synthesize_mp3("speak this", voice).await,
                Err(EdgeTtsError::InvalidVoice.code().to_owned()),
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err(),
            "invalid requests must not open a socket",
        );
    }

    #[tokio::test]
    async fn websocket_turn_sends_exact_requests_and_concatenates_only_audio_payloads() {
        let (listener, address) = local_listener().await;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept TCP");
            let (mut socket, handshake) = accept_with_handshake(stream).await;
            let (config, ssml) = next_two_texts(&mut socket).await;

            socket
                .send(Message::Binary(
                    audio_frame(b"Path:audio\r\nX-Test:not mp3", b"ID3-first").into(),
                ))
                .await
                .expect("send first audio");
            socket
                .send(Message::Text(
                    "Path:audio.metadata\r\n\r\n{\"Metadata\":[]}".into(),
                ))
                .await
                .expect("send metadata");
            socket
                .send(Message::Ping(vec![1, 2].into()))
                .await
                .expect("send ping");
            socket
                .send(Message::Binary(
                    audio_frame(b"Path:audio\r\n", b"-second").into(),
                ))
                .await
                .expect("send second audio");
            socket.send(turn_end()).await.expect("send turn end");
            Exchange {
                handshake,
                config,
                ssml,
            }
        });

        let audio = test_tts(address, Duration::from_secs(2))
            .synthesize_mp3("\u{feff} <&>\"'😀 \n", "zh-TW-HsiaoChenNeural")
            .await
            .expect("synthesize MP3");
        assert_eq!(audio, b"ID3-first-second");

        let exchange = join_server(server).await;
        assert_eq!(
            exchange.handshake.uri.path(),
            "/tts/cognitiveservices/websocket/v1",
        );
        let query = exchange.handshake.uri.query().expect("query");
        let expected_query = format!(
            "Ocp-Apim-Subscription-Key={TRUSTED_CLIENT_TOKEN}&Sec-MS-GEC=723A6EBC411B23BB-214991EA6B1E401F3D777A699DDDEE75E29740EA7A5DCD1007366FA1090DD267&Sec-MS-GEC-Version={SEC_MS_GEC_VERSION}"
        );
        assert_eq!(query, expected_query);

        let headers = &exchange.handshake.headers;
        for (name, expected) in [
            (header::HOST, "speech.platform.bing.com"),
            (header::ORIGIN, ORIGIN),
            (header::USER_AGENT, USER_AGENT),
            (header::PRAGMA, "no-cache"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::ACCEPT_ENCODING, "gzip, deflate, br, zstd"),
            (header::ACCEPT_LANGUAGE, "en-US,en;q=0.9"),
        ] {
            assert_eq!(headers.get(name).expect("request header"), expected);
        }
        assert_eq!(exchange.config, SPEECH_CONFIG);

        let request_id = exchange
            .ssml
            .strip_prefix("X-RequestId:")
            .and_then(|tail| tail.split("\r\n").next())
            .expect("request ID");
        assert_eq!(request_id.len(), 32);
        assert!(
            request_id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert_eq!(
            exchange.ssml,
            format!(
                "X-RequestId:{request_id}\r\nContent-Type:application/ssml+xml\r\nPath:ssml\r\n\r\n<speak version=\"1.0\" xmlns=\"http://www.w3.org/2001/10/synthesis\" xmlns:mstts=\"https://www.w3.org/2001/mstts\" xml:lang=\"zh-CN\">\n          <voice name=\"zh-TW-HsiaoChenNeural\">\n            <prosody rate=\"default\" pitch=\"default\" volume=\"default\">\n              &lt;&amp;&gt;&quot;&apos;😀\n            </prosody>\n          </voice>\n        </speak>",
            ),
        );
    }

    #[tokio::test]
    async fn malformed_binary_frames_are_fixed_typed_errors() {
        for malformed in [vec![], vec![0], vec![0, 5, 1, 2]] {
            let (listener, address) = local_listener().await;
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.expect("accept TCP");
                let mut socket = accept_async(stream).await.expect("accept websocket");
                let _ = next_two_texts(&mut socket).await;
                socket
                    .send(Message::Binary(malformed.into()))
                    .await
                    .expect("send malformed audio");
            });
            assert_eq!(
                test_tts(address, Duration::from_secs(1))
                    .synthesize_mp3("hello", "voice-1_OK")
                    .await,
                Err(EdgeTtsError::MalformedAudioFrame.code().to_owned()),
            );
            join_server(server).await;
        }
    }

    #[tokio::test]
    async fn close_before_turn_end_is_a_fixed_typed_error_even_after_audio() {
        let (listener, address) = local_listener().await;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept TCP");
            let mut socket = accept_async(stream).await.expect("accept websocket");
            let _ = next_two_texts(&mut socket).await;
            socket
                .send(Message::Binary(
                    audio_frame(b"Path:audio\r\n", b"partial MP3").into(),
                ))
                .await
                .expect("send partial audio");
            socket.close(None).await.expect("close before turn end");
        });
        assert_eq!(
            test_tts(address, Duration::from_secs(1))
                .synthesize_mp3("hello", "voice")
                .await,
            Err(EdgeTtsError::ClosedBeforeTurnEnd.code().to_owned()),
        );
        join_server(server).await;
    }

    #[tokio::test]
    async fn turn_end_without_audio_is_rejected() {
        let (listener, address) = local_listener().await;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept TCP");
            let mut socket = accept_async(stream).await.expect("accept websocket");
            let _ = next_two_texts(&mut socket).await;
            socket
                .send(Message::Binary(audio_frame(b"Path:audio\r\n", b"").into()))
                .await
                .expect("send empty audio");
            socket.send(turn_end()).await.expect("send turn end");
        });
        assert_eq!(
            test_tts(address, Duration::from_secs(1))
                .synthesize_mp3("hello", "voice")
                .await,
            Err(EdgeTtsError::NoAudio.code().to_owned()),
        );
        join_server(server).await;
    }

    #[tokio::test]
    async fn total_timeout_bounds_a_stalled_turn() {
        const TEST_TIMEOUT: Duration = Duration::from_millis(50);

        let (listener, address) = local_listener().await;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept TCP");
            let mut socket = accept_async(stream).await.expect("accept websocket");
            let _ = next_two_texts(&mut socket).await;
            // The closing socket released by the timed-out client ends this read.
            let _ = socket.next().await;
        });
        let started = tokio::time::Instant::now();
        assert_eq!(
            test_tts(address, TEST_TIMEOUT)
                .synthesize_mp3("hello", "voice")
                .await,
            Err(EdgeTtsError::Timeout.code().to_owned()),
        );
        assert!(started.elapsed() >= TEST_TIMEOUT);
        assert!(started.elapsed() < Duration::from_secs(1));
        join_server(server).await;
    }
}
