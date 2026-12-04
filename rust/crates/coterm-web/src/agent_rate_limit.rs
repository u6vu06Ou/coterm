use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use serde_json::Value;

pub(crate) const DEFAULT_TERMINAL_LIMIT: u64 = 30;
pub(crate) const DEFAULT_BROWSER_LIMIT: u64 = 30;

#[derive(Clone, Copy, Debug)]
pub(crate) struct RateDecision {
    pub(crate) allowed: bool,
    pub(crate) limit: u64,
    pub(crate) remaining: u64,
    pub(crate) retry_after_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct TokenEntry {
    tokens: f64,
    updated_at: Instant,
}

#[derive(Default)]
pub(crate) struct AgentRateLimiter {
    entries: Mutex<HashMap<String, TokenEntry>>,
}

impl AgentRateLimiter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn peek_at(&self, client: &str, limit: u64, now: Instant) -> RateDecision {
        let limit = limit.max(1);
        let capacity = limit as f64;
        let refill_per_ms = capacity / Duration::from_secs(60).as_millis() as f64;
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let tokens = entries.get(client).map_or(capacity, |entry| {
            let elapsed_ms = now
                .checked_duration_since(entry.updated_at)
                .unwrap_or_default()
                .as_secs_f64()
                * 1_000.0;
            (entry.tokens + elapsed_ms * refill_per_ms).min(capacity)
        });
        let retry_after_ms = if tokens >= 1.0 {
            0
        } else {
            ((1.0 - tokens) / refill_per_ms).ceil().max(1.0) as u64
        };
        RateDecision {
            allowed: tokens >= 1.0,
            limit,
            remaining: tokens.floor().max(0.0) as u64,
            retry_after_ms,
        }
    }

    pub(crate) fn check_at(&self, client: &str, limit: u64, now: Instant) -> RateDecision {
        let limit = limit.max(1);
        let capacity = limit as f64;
        let refill_per_ms = capacity / Duration::from_secs(60).as_millis() as f64;
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let entry = entries.entry(client.to_owned()).or_insert(TokenEntry {
            tokens: capacity,
            updated_at: now,
        });
        let elapsed_ms = now
            .checked_duration_since(entry.updated_at)
            .unwrap_or_default()
            .as_secs_f64()
            * 1_000.0;
        entry.tokens = (entry.tokens + elapsed_ms * refill_per_ms).min(capacity);
        entry.updated_at = now;
        if entry.tokens >= 1.0 {
            entry.tokens -= 1.0;
            RateDecision {
                allowed: true,
                limit,
                remaining: entry.tokens.floor().max(0.0) as u64,
                retry_after_ms: 0,
            }
        } else {
            let retry_after_ms = ((1.0 - entry.tokens) / refill_per_ms).ceil().max(1.0) as u64;
            RateDecision {
                allowed: false,
                limit,
                remaining: 0,
                retry_after_ms,
            }
        }
    }
}

pub(crate) fn terminal_limit(settings: &Value) -> u64 {
    settings
        .pointer("/agentApi/rateLimit/terminalPerMinute")
        .and_then(Value::as_u64)
        .filter(|limit| (1..=10_000).contains(limit))
        .unwrap_or(DEFAULT_TERMINAL_LIMIT)
}

pub(crate) fn browser_limit(settings: &Value) -> u64 {
    settings
        .pointer("/agentApi/rateLimit/browserPerMinute")
        .and_then(Value::as_u64)
        .filter(|limit| (1..=10_000).contains(limit))
        .unwrap_or(DEFAULT_BROWSER_LIMIT)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{AgentRateLimiter, terminal_limit};

    #[test]
    fn terminal_token_bucket_refills_and_reports_live_quota() {
        let limiter = AgentRateLimiter::new();
        let start = Instant::now();
        let first = limiter.check_at("local", 2, start);
        assert!(first.allowed);
        assert_eq!(first.limit, 2);
        assert_eq!(first.remaining, 1);
        let second = limiter.check_at("local", 2, start);
        assert!(second.allowed);
        assert_eq!(second.remaining, 0);
        let third = limiter.check_at("local", 2, start);
        assert!(!third.allowed);
        assert_eq!(third.retry_after_ms, 30_000);
        assert!(limiter.check_at("other", 2, start).allowed);
        let refill = limiter.check_at("local", 2, start + Duration::from_millis(30_000));
        assert!(refill.allowed);
        assert_eq!(refill.remaining, 0);
    }

    #[test]
    fn terminal_limit_uses_valid_live_settings_and_safe_default() {
        assert_eq!(terminal_limit(&serde_json::json!({})), 30);
        assert_eq!(
            terminal_limit(&serde_json::json!({
                "agentApi": { "rateLimit": { "terminalPerMinute": 120 } }
            })),
            120
        );
        for invalid in [
            serde_json::json!(0),
            serde_json::json!(10_001),
            serde_json::json!(1.5),
            serde_json::json!("30"),
        ] {
            assert_eq!(
                terminal_limit(&serde_json::json!({
                    "agentApi": { "rateLimit": { "terminalPerMinute": invalid } }
                })),
                30
            );
        }
    }
}
