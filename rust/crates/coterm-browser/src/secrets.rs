use std::{
    collections::BTreeMap,
    fmt,
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use uuid::Uuid;

use crate::{BrowserActionErrorCode, BrowserServiceError};

struct SecretEntry {
    value: String,
    expires_at_ms: u64,
}

/// Main-process-only opaque handles. The sidecar receives a resolved value only
/// for the approved fill operation; handles and values are never logged.
pub struct BrowserSecretVault {
    secrets: Mutex<BTreeMap<String, SecretEntry>>,
}

impl Default for BrowserSecretVault {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserSecretVault {
    pub fn new() -> Self {
        Self {
            secrets: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn issue(&self, value: impl Into<String>, ttl_ms: u64) -> String {
        self.issue_at(value.into(), ttl_ms, now_ms())
    }

    pub fn issue_default(&self, value: impl Into<String>) -> String {
        self.issue(value, 60_000)
    }

    fn issue_at(&self, value: String, ttl_ms: u64, now_ms: u64) -> String {
        let id = format!("secret://{}", Uuid::new_v4());
        lock(&self.secrets).insert(
            id.clone(),
            SecretEntry {
                value,
                expires_at_ms: now_ms.saturating_add(ttl_ms.max(1_000)),
            },
        );
        id
    }

    pub fn resolve(&self, secret_ref: &str) -> Result<String, BrowserServiceError> {
        self.resolve_at(secret_ref, now_ms())
    }

    fn resolve_at(&self, secret_ref: &str, now_ms: u64) -> Result<String, BrowserServiceError> {
        let mut secrets = lock(&self.secrets);
        let unavailable = || {
            BrowserServiceError::new(
                BrowserActionErrorCode::SecretUnavailable,
                "Secret is unavailable.",
            )
        };
        let Some(secret) = secrets.get(secret_ref) else {
            return Err(unavailable());
        };
        if secret.expires_at_ms <= now_ms {
            secrets.remove(secret_ref);
            return Err(unavailable());
        }
        Ok(secret.value.clone())
    }

    pub fn consume(&self, secret_ref: &str) -> Result<String, BrowserServiceError> {
        let mut secrets = lock(&self.secrets);
        let unavailable = || {
            BrowserServiceError::new(
                BrowserActionErrorCode::SecretUnavailable,
                "Secret is unavailable.",
            )
        };
        let Some(secret) = secrets.get(secret_ref) else {
            return Err(unavailable());
        };
        if secret.expires_at_ms <= now_ms() {
            secrets.remove(secret_ref);
            return Err(unavailable());
        }
        let secret = secrets.remove(secret_ref).ok_or_else(unavailable)?;
        // Removal and value extraction share one lock: concurrent callers
        // cannot both replay a nominally one-shot handle.
        Ok(secret.value)
    }

    pub fn clear(&self) {
        lock(&self.secrets).clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        lock(&self.secrets).len()
    }
}

impl fmt::Debug for BrowserSecretVault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BrowserSecretVault")
            .field("entries", &lock(&self.secrets).len())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_are_opaque_single_use_and_expiring() {
        let vault = BrowserSecretVault::new();
        let reference = vault.issue_at("not-for-logs".to_owned(), 1, 10_000);
        assert!(reference.starts_with("secret://"));
        assert!(!format!("{vault:?}").contains("not-for-logs"));
        assert_eq!(
            vault.resolve_at(&reference, 10_999).unwrap(),
            "not-for-logs"
        );
        assert_eq!(
            vault.resolve_at(&reference, 11_000).unwrap_err().code,
            BrowserActionErrorCode::SecretUnavailable
        );
        assert_eq!(vault.len(), 0);

        let one_shot = vault.issue_default("hunter2-secret-value");
        assert_eq!(vault.consume(&one_shot).unwrap(), "hunter2-secret-value");
        assert!(vault.resolve(&one_shot).is_err());
        assert!(vault.consume(&one_shot).is_err());
        vault.clear();
        assert_eq!(vault.len(), 0);
    }

    #[test]
    fn one_shot_consumption_is_atomic_across_threads() {
        use std::sync::{Arc, Barrier};

        let vault = Arc::new(BrowserSecretVault::new());
        let reference = vault.issue_default("one-value");
        let barrier = Arc::new(Barrier::new(8));
        let threads = (0..8)
            .map(|_| {
                let vault = vault.clone();
                let reference = reference.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    vault.consume(&reference).is_ok()
                })
            })
            .collect::<Vec<_>>();
        let successes = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .filter(|success| *success)
            .count();
        assert_eq!(successes, 1);
    }

    #[test]
    fn ttl_has_the_original_one_second_floor_and_saturates() {
        let vault = BrowserSecretVault::new();
        let reference = vault.issue_at("x".to_owned(), 0, u64::MAX - 500);
        // Saturating addition cannot make a freshly issued secret immediately expire.
        assert_eq!(vault.resolve_at(&reference, u64::MAX - 1).unwrap(), "x");
    }
}
