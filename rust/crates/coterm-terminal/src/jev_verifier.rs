//! Optional JEV second opinion at the quiet-to-done boundary.
//!
//! Only a scrubbed tail of the visible screen enters a gateway request. Network
//! errors, timeouts, malformed responses, low confidence, disabled config, and
//! an open circuit breaker all return `None`, so the caller keeps its heuristic
//! verdict. The production `reqwest_fetch` enforces `JevHttpRequest::timeout_ms`
//! (4,000 ms). No screen-derived text is logged or retained in the cache key.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

use chrono::Utc;
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const GATEWAY_URL: &str = "https://ai-gateway.vercel.sh/v4/ai/evaluation-model";
const MODEL_ID: &str = "typesafe-ai/jev";
const TIMEOUT_MS: u64 = 4_000;
const TAIL_LINES: usize = 15;
const TAIL_CHARS: usize = 1_200;
pub const JEV_MIN_CONFIDENCE: f64 = 0.8;
const CACHE_TTL_MS: i64 = 10 * 60_000;
const CACHE_MAX: usize = 200;
const BREAKER_FAILURES: u32 = 3;
const BREAKER_COOLDOWN_MS: i64 = 10 * 60_000;
const CONFIG_TTL_MS: i64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JevQuietVerdict {
    WaitingInput,
    TurnDone,
    StillWorking,
}

impl JevQuietVerdict {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "waiting_input" => Some(Self::WaitingInput),
            "turn_done" => Some(Self::TurnDone),
            "still_working" => Some(Self::StillWorking),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::WaitingInput => "waiting_input",
            Self::TurnDone => "turn_done",
            Self::StillWorking => "still_working",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JevVerifierConfig {
    pub enabled: bool,
    pub api_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JevVerdictResult {
    pub verdict: JevQuietVerdict,
    pub confidence: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JevHttpRequest {
    pub url: &'static str,
    pub method: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JevHttpResponse {
    pub status: u16,
    pub body: String,
}

pub type JevFetch =
    dyn Fn(&JevHttpRequest) -> Result<JevHttpResponse, String> + Send + Sync + 'static;

/// Production gateway transport. The hard deadline is part of each request so
/// a stalled provider cannot pin a terminal in the quiet state indefinitely.
pub fn reqwest_fetch(request: &JevHttpRequest) -> Result<JevHttpResponse, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_millis(request.timeout_ms))
        .build()
        .map_err(|error| error.to_string())?;
    let mut call = client.post(request.url).body(request.body.clone());
    for (name, value) in &request.headers {
        call = call.header(name, value);
    }
    let response = call.send().map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let body = response.text().map_err(|error| error.to_string())?;
    Ok(JevHttpResponse { status, body })
}

/// Thread-safe interface consumed by `PtyManager` at its quiet boundary.
pub trait JevQuietVerifier: Send + Sync + 'static {
    fn is_enabled(&self) -> bool;
    fn classify_quiet_screen(&self, screen_text: Option<&str>) -> Option<JevVerdictResult>;
}

impl JevQuietVerifier for Mutex<JevVerifier> {
    fn is_enabled(&self) -> bool {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_enabled()
        }))
        .unwrap_or(false)
    }

    fn classify_quiet_screen(&self, screen_text: Option<&str>) -> Option<JevVerdictResult> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .classify_quiet_screen(screen_text)
        }))
        .unwrap_or(None)
    }
}

pub type JevConfigProvider = dyn Fn() -> Option<JevVerifierConfig> + Send + Sync + 'static;
pub type JevClock = dyn Fn() -> i64 + Send + Sync + 'static;

#[derive(Clone)]
struct CacheEntry {
    at: i64,
    result: Option<JevVerdictResult>,
}

#[derive(Clone)]
struct ConfigCache {
    at: i64,
    value: Option<JevVerifierConfig>,
}

pub struct JevVerifier {
    get_config: Arc<JevConfigProvider>,
    fetch: Arc<JevFetch>,
    now: Arc<JevClock>,
    cache: HashMap<String, CacheEntry>,
    cache_order: VecDeque<String>,
    consecutive_failures: u32,
    breaker_open_until: i64,
    config_cache: Option<ConfigCache>,
}

impl JevVerifier {
    pub fn new(get_config: Arc<JevConfigProvider>, fetch: Arc<JevFetch>) -> Self {
        Self::with_clock(
            get_config,
            fetch,
            Arc::new(|| Utc::now().timestamp_millis()),
        )
    }

    pub fn with_defaults(get_config: Arc<JevConfigProvider>) -> Self {
        Self::new(get_config, Arc::new(reqwest_fetch))
    }

    pub fn with_clock(
        get_config: Arc<JevConfigProvider>,
        fetch: Arc<JevFetch>,
        now: Arc<JevClock>,
    ) -> Self {
        Self {
            get_config,
            fetch,
            now,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            consecutive_failures: 0,
            breaker_open_until: 0,
            config_cache: None,
        }
    }

    pub fn is_enabled(&mut self) -> bool {
        self.safe_config().is_some()
    }

    /// Return only a confident verdict. `None` always means fail open to the
    /// existing quiet/activity rules, including when the disabled config loader
    /// or transport panics.
    pub fn classify_quiet_screen(&mut self, screen_text: Option<&str>) -> Option<JevVerdictResult> {
        let config = self.safe_config()?;
        let screen_text = screen_text?;
        if screen_text.is_empty() || (self.now)() < self.breaker_open_until {
            return None;
        }
        let tail = prepare_jev_screen_tail(screen_text);
        if tail.trim_matches(is_js_whitespace).is_empty() {
            return None;
        }
        let key = sha256_hex(tail.as_bytes());
        if let Some(cached) = self.cache.get(&key)
            && (self.now)() - cached.at < CACHE_TTL_MS
        {
            return cached.result;
        }

        let fetch = self.fetch.clone();
        let request = JevHttpRequest {
            url: GATEWAY_URL,
            method: "POST",
            headers: vec![
                (
                    "authorization".to_owned(),
                    format!("Bearer {}", config.api_key.trim_matches(is_js_whitespace)),
                ),
                ("content-type".to_owned(), "application/json".to_owned()),
                (
                    "ai-gateway-protocol-version".to_owned(),
                    "0.0.1".to_owned(),
                ),
                (
                    "ai-evaluation-model-specification-version".to_owned(),
                    "4".to_owned(),
                ),
                ("ai-model-id".to_owned(), MODEL_ID.to_owned()),
            ],
            body: json!({
                "state": tail,
                "questions": {
                    "state": {
                        "type": "choice",
                        "instructions": "This is the bottom of an AI coding agent's terminal screen (Claude Code, Codex, or similar) right after its output went quiet. What is the agent doing now?",
                        "criteria": {
                            "waiting_input": "Waiting for the human: a permission/approval prompt, a yes/no or numbered choice, a question to the user, or a request to type something before it can continue.",
                            "turn_done": "Finished its turn: it printed a final answer or summary and the normal empty input prompt is shown, ready for a new instruction.",
                            "still_working": "Still working: a spinner, progress/thinking indicator, running tool or command, or streaming output that has not finished yet.",
                        },
                    },
                },
            })
            .to_string(),
            timeout_ms: TIMEOUT_MS,
        };
        let response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fetch(&request)));
        let parsed = match response {
            Ok(Ok(response)) if (200..300).contains(&response.status) => {
                serde_json::from_str::<Value>(&response.body).map_err(|error| error.to_string())
            }
            Ok(Ok(response)) => Err(format!("HTTP {}", response.status)),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("unknown".to_owned()),
        };
        let answer = match parsed {
            Ok(body) => parse_answer(&body).map_err(str::to_owned),
            Err(error) => Err(error),
        };
        let (verdict, confidence) = match answer {
            Ok(answer) => answer,
            Err(_) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= BREAKER_FAILURES {
                    self.breaker_open_until = (self.now)() + BREAKER_COOLDOWN_MS;
                    self.consecutive_failures = 0;
                }
                return None;
            }
        };

        self.consecutive_failures = 0;
        let result = (confidence >= JEV_MIN_CONFIDENCE).then_some(JevVerdictResult {
            verdict,
            confidence,
        });
        self.remember(key, result);
        result
    }

    fn safe_config(&mut self) -> Option<JevVerifierConfig> {
        let now = (self.now)();
        if let Some(cached) = self.config_cache.as_ref()
            && now - cached.at < CONFIG_TTL_MS
        {
            return cached.value.clone();
        }
        let config = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.get_config)()))
            .ok()
            .flatten();
        let value = config.filter(|config| {
            config.enabled && !config.api_key.trim_matches(is_js_whitespace).is_empty()
        });
        self.config_cache = Some(ConfigCache {
            at: now,
            value: value.clone(),
        });
        value
    }

    fn remember(&mut self, key: String, result: Option<JevVerdictResult>) {
        if self.cache.len() >= CACHE_MAX
            && let Some(oldest) = self.cache_order.pop_front()
        {
            self.cache.remove(&oldest);
        }
        if !self.cache.contains_key(&key) {
            self.cache_order.push_back(key.clone());
        }
        self.cache.insert(
            key,
            CacheEntry {
                at: (self.now)(),
                result,
            },
        );
    }
}

fn parse_answer(body: &Value) -> Result<(JevQuietVerdict, f64), &'static str> {
    let answer = body
        .get("answers")
        .and_then(Value::as_object)
        .and_then(|answers| answers.get("state"))
        .and_then(Value::as_object)
        .ok_or("unexpected answer shape")?;
    let choice = answer
        .get("choice")
        .and_then(Value::as_str)
        .and_then(JevQuietVerdict::parse)
        .ok_or("unexpected answer shape")?;
    let confidence = answer
        .get("probabilities")
        .and_then(Value::as_object)
        .and_then(|probabilities| probabilities.get(choice.as_str()))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Ok((choice, confidence))
}

static WINDOWS_USER_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([A-Za-z]:[\\/]Users[\\/])[^\\/\s]+").expect("valid Windows user regex")
});
static POSIX_USER_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(/(?:home|Users)/)[^/\s]+").expect("valid POSIX user regex"));
static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----")
        .expect("valid private key regex")
});
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Bearer\s+[A-Za-z0-9._~+/=-]{8,}").expect("valid bearer regex"));
static SENSITIVE_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"AKIA[0-9A-Z]{16}",
        r"glpat-[A-Za-z0-9_-]{16,}",
        r"xox[baprs]-[A-Za-z0-9-]{10,}",
        r"AIza[A-Za-z0-9_-]{20,}",
        r"npm_[A-Za-z0-9]{30,}",
        r"eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
        r#"(?i)(?-u:\b)(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|amqp)://[^\s"'@/]+:[^\s"'@]+@"#,
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("valid JEV secret regex"))
    .collect()
});
static SENSITIVE_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)((?:password|passwd|secret|token|api[_-]?key|[A-Z0-9_]*(?:SECRET|TOKEN|KEY|PASS|CREDENTIAL)[A-Z0-9_]*)\s*[:=]\s*)["']?[^\s"']{4,}["']?"#,
    )
    .expect("valid JEV assignment regex")
});
static CLI_TOKEN_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)(?:sk|pk|rk|ghp|gho)[-_][A-Za-z0-9_-]{12,}")
        .expect("valid CLI token regex")
});

/// Scrub user identifiers and credentials before selecting the bounded tail.
/// Scrub before selecting the tail so a token straddling the cap cannot lose
/// the prefix on which recognition depends.
fn scrub_sensitive(text: &str) -> String {
    let out = WINDOWS_USER_PATH.replace_all(text, |captures: &Captures<'_>| {
        format!("{}<user>", &captures[1])
    });
    let out = POSIX_USER_PATH.replace_all(&out, |captures: &Captures<'_>| {
        format!("{}<user>", &captures[1])
    });
    let out = PRIVATE_KEY.replace_all(&out, "<redacted>");
    let out = BEARER.replace_all(&out, "Bearer <redacted>");
    let mut out = out.into_owned();
    for pattern in SENSITIVE_PATTERNS.iter() {
        out = pattern.replace_all(&out, "<redacted>").into_owned();
    }
    let out = SENSITIVE_ASSIGNMENT.replace_all(&out, |captures: &Captures<'_>| {
        format!("{}<redacted>", &captures[1])
    });
    CLI_TOKEN_PATTERN
        .replace_all(&out, "<redacted>")
        .into_owned()
}

pub fn prepare_jev_screen_tail(screen_text: &str) -> String {
    let scrubbed = scrub_sensitive(screen_text);
    let without_cr = scrubbed.replace('\r', "");
    let mut lines: Vec<String> = without_cr
        .split('\n')
        .map(|line| line.trim_end_matches(is_js_whitespace).to_owned())
        .collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let tail = lines
        .iter()
        .rev()
        .take(TAIL_LINES)
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    tail_utf16(&tail, TAIL_CHARS)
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

fn tail_utf16(text: &str, max_units: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(&units[units.len().saturating_sub(max_units)..])
}

// Small std-only SHA-256 used solely for cache identities. Keeping hashes rather
// than screen text also bounds retention of scrubbed terminal content.
fn sha256_hex(input: &[u8]) -> String {
    const INITIAL: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = input.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    let mut state = INITIAL;
    for chunk in padded.as_chunks::<64>().0 {
        let mut words = [0_u32; 64];
        for (index, bytes) in chunk.as_chunks::<4>().0.iter().enumerate() {
            words[index] = u32::from_be_bytes(*bytes);
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(sum1)
                .wrapping_add(choice)
                .wrapping_add(K[index])
                .wrapping_add(words[index]);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = sum0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

#[cfg(test)]
mod terminal_utilities {
    use std::sync::Mutex;

    use super::*;

    fn enabled() -> Option<JevVerifierConfig> {
        Some(JevVerifierConfig {
            enabled: true,
            api_key: "test-key".to_owned(),
        })
    }

    fn response(choice: &str, probability: f64) -> Result<JevHttpResponse, String> {
        Ok(JevHttpResponse {
            status: 200,
            body: json!({
                "answers": {"state": {"type": "choice", "choice": choice,
                    "probabilities": {choice: probability}}}
            })
            .to_string(),
        })
    }

    #[test]
    fn jev_disabled_or_missing_key_never_calls_network() {
        let calls = Arc::new(Mutex::new(0));
        let counted = calls.clone();
        let fetch: Arc<JevFetch> = Arc::new(move |_| {
            *counted.lock().unwrap() += 1;
            response("turn_done", 0.9)
        });
        let mut off = JevVerifier::new(
            Arc::new(|| {
                Some(JevVerifierConfig {
                    enabled: false,
                    api_key: "k".to_owned(),
                })
            }),
            fetch.clone(),
        );
        let mut no_key = JevVerifier::new(
            Arc::new(|| {
                Some(JevVerifierConfig {
                    enabled: true,
                    api_key: " ".to_owned(),
                })
            }),
            fetch,
        );
        assert!(!off.is_enabled());
        assert!(!no_key.is_enabled());
        assert_eq!(
            off.classify_quiet_screen(Some("Do you want to proceed?")),
            None
        );
        assert_eq!(
            no_key.classify_quiet_screen(Some("Do you want to proceed?")),
            None
        );
        assert_eq!(*calls.lock().unwrap(), 0);
    }

    #[test]
    fn jev_confident_verdict_sends_protocol_headers_and_scrubbed_body() {
        let observed = Arc::new(Mutex::new(None));
        let sink = observed.clone();
        let mut verifier = JevVerifier::new(
            Arc::new(enabled),
            Arc::new(move |request| {
                *sink.lock().unwrap() = Some(request.clone());
                response("waiting_input", 0.97)
            }),
        );
        let result =
            verifier.classify_quiet_screen(Some("Do you want to proceed?\n> 1. Yes\n  2. No"));
        assert_eq!(
            result,
            Some(JevVerdictResult {
                verdict: JevQuietVerdict::WaitingInput,
                confidence: 0.97
            })
        );
        let observed = observed.lock().unwrap();
        let request = observed.as_ref().unwrap();
        assert!(request.url.ends_with("/evaluation-model"));
        assert!(
            request
                .headers
                .contains(&("ai-model-id".to_owned(), "typesafe-ai/jev".to_owned()))
        );
        assert!(
            request
                .headers
                .contains(&("authorization".to_owned(), "Bearer test-key".to_owned()))
        );
        assert_eq!(request.timeout_ms, 4_000);
        assert!(request.body.contains("Do you want to proceed?"));
        assert!(request.body.contains("\"questions\""));
    }

    #[test]
    fn jev_low_confidence_and_bad_shapes_fail_open() {
        let low_calls = Arc::new(Mutex::new(0));
        let counted = low_calls.clone();
        let mut low = JevVerifier::new(
            Arc::new(enabled),
            Arc::new(move |_| {
                *counted.lock().unwrap() += 1;
                response("turn_done", 0.55)
            }),
        );
        assert_eq!(low.classify_quiet_screen(Some("some screen")), None);
        assert_eq!(low.classify_quiet_screen(Some("some screen")), None);
        assert_eq!(*low_calls.lock().unwrap(), 1);
        let mut malformed = JevVerifier::new(
            Arc::new(enabled),
            Arc::new(|_| {
                Ok(JevHttpResponse {
                    status: 200,
                    body: "{}".to_owned(),
                })
            }),
        );
        assert_eq!(malformed.classify_quiet_screen(Some("some screen")), None);
    }

    #[test]
    fn jev_caches_null_and_verdicts_and_breaker_recovers_after_cooldown() {
        let now = Arc::new(Mutex::new(1_000_i64));
        let ok_calls = Arc::new(Mutex::new(0));
        let counted = ok_calls.clone();
        let mut cached = JevVerifier::with_clock(
            Arc::new(enabled),
            Arc::new(move |_| {
                *counted.lock().unwrap() += 1;
                response("turn_done", 0.9)
            }),
            Arc::new({
                let now = now.clone();
                move || *now.lock().unwrap()
            }),
        );
        cached.classify_quiet_screen(Some("same screen"));
        cached.classify_quiet_screen(Some("same screen"));
        assert_eq!(*ok_calls.lock().unwrap(), 1);

        let failures = Arc::new(Mutex::new(0));
        let counted = failures.clone();
        let mut failing = JevVerifier::with_clock(
            Arc::new(enabled),
            Arc::new(move |_| {
                *counted.lock().unwrap() += 1;
                Ok(JevHttpResponse {
                    status: 500,
                    body: "nope".to_owned(),
                })
            }),
            Arc::new({
                let now = now.clone();
                move || *now.lock().unwrap()
            }),
        );
        for index in 0..3 {
            assert_eq!(
                failing.classify_quiet_screen(Some(&format!("screen {index}"))),
                None
            );
        }
        assert_eq!(failing.classify_quiet_screen(Some("screen 4")), None);
        assert_eq!(*failures.lock().unwrap(), 3);
        *now.lock().unwrap() += 11 * 60_000;
        assert_eq!(failing.classify_quiet_screen(Some("screen 5")), None);
        assert_eq!(*failures.lock().unwrap(), 4);
    }

    #[test]
    fn jev_sends_only_capped_scrubbed_tail_and_scrubs_before_cut() {
        let mut lines: Vec<String> = (0..40).map(|index| format!("line {index}")).collect();
        lines.push(r"C:\Users\alice\repo> sk-abcdefghijklmnopqrstuv".to_owned());
        let tail = prepare_jev_screen_tail(&lines.join("\n"));
        assert!(!tail.contains("line 0"));
        assert!(tail.contains("line 39"));
        assert!(!tail.contains("alice"));
        assert!(!tail.contains("sk-abcdefghijklmnopqrstuv"));
        assert!(tail.encode_utf16().count() <= 1_200);
        assert!(tail.contains(r"C:\Users\<user>"));

        let prefix = "x".repeat(1_300);
        let tail =
            prepare_jev_screen_tail(&format!("{prefix} sk-abcdefghijklmnopqrstuvwxyz1234 end"));
        assert!(tail.contains("<redacted>"));
        assert!(!tail.contains("abcdefghijklmnopqrstuvwxyz1234"));
    }

    #[test]
    fn jev_scrubs_all_council_shapes_and_connection_strings() {
        let dirty = [
            "aws_key: AKIAIOSFODNN7EXAMPLE",
            "Authorization: Bearer abcdefghijklmnop12345678",
            "api_key = \"that-is-a-secret-value\"",
            "postgres://user:pass@example.test/db",
            "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\n-----END PRIVATE KEY-----",
        ]
        .join("\n");
        let tail = prepare_jev_screen_tail(dirty.as_str());
        for secret in [
            "AKIAIOSFODNN7EXAMPLE",
            "abcdefghijklmnop12345678",
            "that-is-a-secret-value",
            "user:pass",
            "MIIEvQIBADANBg",
        ] {
            assert!(!tail.contains(secret), "tail contains {secret}");
        }
        assert!(tail.contains("<redacted>"));
    }

    #[test]
    fn jev_config_errors_and_transport_panics_are_inert() {
        let mut throwing_config = JevVerifier::new(
            Arc::new(|| panic!("settings unavailable")),
            Arc::new(|_| response("turn_done", 0.99)),
        );
        assert!(!throwing_config.is_enabled());
        assert_eq!(throwing_config.classify_quiet_screen(Some("screen")), None);

        let mut throwing_fetch =
            JevVerifier::new(Arc::new(enabled), Arc::new(|_| panic!("network panic")));
        assert_eq!(throwing_fetch.classify_quiet_screen(Some("screen")), None);
    }

    #[test]
    fn jev_sha256_cache_identity_matches_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(&vec![b'a'; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }
}
