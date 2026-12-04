//! One-time pairing offers and hashed, revocable per-device credentials.
//!
//! Pairing offers live only in memory. The optional persistence file contains
//! device metadata and SHA-256 token digests, never plaintext device tokens,
//! pairing secrets, or pairing codes.

use std::{
    collections::{HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;

pub const DEFAULT_OFFER_TTL_SECONDS: i64 = 120;
pub const FAILED_ATTEMPT_WINDOW_SECONDS: i64 = 60;
pub const MAX_FAILED_ATTEMPTS: usize = 5;
pub const LOCKOUT_SECONDS: i64 = 300;
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

pub trait Clock: Send + Sync + 'static {
    fn now_seconds(&self) -> i64;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_seconds(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .try_into()
            .unwrap_or(i64::MAX)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ManualClock {
    now: Arc<std::sync::atomic::AtomicI64>,
}

impl ManualClock {
    pub fn new(now_seconds: i64) -> Self {
        Self {
            now: Arc::new(std::sync::atomic::AtomicI64::new(now_seconds)),
        }
    }

    pub fn set(&self, now_seconds: i64) {
        self.now
            .store(now_seconds, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn advance(&self, seconds: i64) {
        self.now
            .fetch_add(seconds, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_seconds(&self) -> i64 {
        self.now.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingOffer {
    pub secret: String,
    pub code: String,
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub last_seen: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssuedDevice {
    pub device: DeviceInfo,
    /// Display or copy this once; only its digest is retained.
    pub token: String,
}

#[derive(Debug, Error)]
pub enum PairingError {
    #[error("No active pairing offer.")]
    NoOffer,
    #[error("The pairing offer has expired.")]
    Expired,
    #[error("Invalid pairing secret.")]
    InvalidSecret,
    #[error("Invalid pairing code.")]
    InvalidCode,
    #[error("Too many failed attempts; retry after {retry_after} seconds.")]
    LockedOut { retry_after: i64 },
    #[error("Device name must contain 1-100 characters.")]
    InvalidDeviceName,
    #[error("Pairing store I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("Pairing store is invalid: {0}")]
    Store(#[from] serde_json::Error),
}

#[derive(Clone)]
struct PendingOffer {
    secret_hash: [u8; 32],
    code_hash: [u8; 32],
    expires_at: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceRecord {
    id: String,
    name: String,
    token_hash: String,
    created_at: i64,
    last_seen: i64,
}

impl DeviceRecord {
    fn public_info(&self) -> DeviceInfo {
        DeviceInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            created_at: self.created_at,
            last_seen: self.last_seen,
        }
    }
}

#[derive(Clone, Default)]
struct FailureState {
    attempts: VecDeque<i64>,
    locked_until: Option<i64>,
}

#[derive(Clone, Default)]
struct State {
    pending: Option<PendingOffer>,
    devices: Vec<DeviceRecord>,
    failures: HashMap<String, FailureState>,
}

#[derive(Serialize, Deserialize)]
struct PersistedDevices {
    version: u32,
    devices: Vec<DeviceRecord>,
}

pub struct PairingService {
    state: Mutex<State>,
    clock: Arc<dyn Clock>,
    store_path: Option<PathBuf>,
}

impl PairingService {
    pub fn in_memory() -> Self {
        Self::with_clock(None, Arc::new(SystemClock)).expect("in-memory pairing store")
    }

    pub fn new(store_path: Option<&Path>) -> Result<Self, PairingError> {
        Self::with_clock(store_path, Arc::new(SystemClock))
    }

    pub fn with_clock(
        store_path: Option<&Path>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, PairingError> {
        let devices = match store_path {
            Some(path) => load_devices(path)?,
            None => Vec::new(),
        };
        Ok(Self {
            state: Mutex::new(State {
                devices,
                ..State::default()
            }),
            clock,
            store_path: store_path.map(Path::to_path_buf),
        })
    }

    pub fn issue(&self) -> PairingOffer {
        self.issue_with_ttl(DEFAULT_OFFER_TTL_SECONDS)
    }

    pub fn issue_with_ttl(&self, ttl_seconds: i64) -> PairingOffer {
        let ttl_seconds = ttl_seconds.max(1);
        let secret = random_hex(32);
        let mut random = [0_u8; 8];
        OsRng.fill_bytes(&mut random);
        let code = random
            .iter()
            .map(|byte| CODE_ALPHABET[usize::from(*byte) % CODE_ALPHABET.len()] as char)
            .collect::<String>();
        let expires_at = self.clock.now_seconds().saturating_add(ttl_seconds);
        self.lock().pending = Some(PendingOffer {
            secret_hash: digest(&secret),
            code_hash: digest(&code),
            expires_at,
        });
        PairingOffer {
            secret,
            code,
            expires_at,
        }
    }

    pub fn expire_offer(&self) {
        self.lock().pending = None;
    }

    pub fn redeem_by_secret(
        &self,
        secret: &str,
        device_name: &str,
    ) -> Result<IssuedDevice, PairingError> {
        let name = validated_name(device_name)?;
        let mut state = self.lock();
        let now = self.clock.now_seconds();
        check_pending(&state, now)?;
        let matches = state
            .pending
            .as_ref()
            .is_some_and(|pending| hashes_equal(&digest(secret), &pending.secret_hash));
        if !matches {
            return Err(PairingError::InvalidSecret);
        }
        issue_device(&mut state, name, now, self.store_path.as_deref())
    }

    pub fn redeem_by_code(
        &self,
        code: &str,
        device_name: &str,
        source: &str,
    ) -> Result<IssuedDevice, PairingError> {
        let name = validated_name(device_name)?;
        let mut state = self.lock();
        let now = self.clock.now_seconds();
        prune_failures(&mut state, now);
        check_lockout(&state, source, now)?;
        check_pending(&state, now)?;
        let normalized = code.trim().to_ascii_uppercase();
        let matches = state
            .pending
            .as_ref()
            .is_some_and(|pending| hashes_equal(&digest(&normalized), &pending.code_hash));
        if !matches {
            return Err(record_failed_attempt(&mut state, source, now));
        }
        state.failures.remove(source);
        issue_device(&mut state, name, now, self.store_path.as_deref())
    }

    pub fn authenticate(&self, token: &str) -> Result<DeviceInfo, PairingError> {
        let token_hash = digest(token);
        let now = self.clock.now_seconds();
        let mut state = self.lock();
        let old_devices = state.devices.clone();
        let Some(device) = state
            .devices
            .iter_mut()
            .find(|device| token_hash_matches(&token_hash, &device.token_hash))
        else {
            return Err(PairingError::InvalidSecret);
        };
        device.last_seen = now;
        let info = device.public_info();
        if let Some(path) = &self.store_path
            && let Err(error) = save_devices(path, &state.devices)
        {
            state.devices = old_devices;
            return Err(PairingError::Io(error));
        }
        Ok(info)
    }

    /// Check revocation without changing `last_seen`; active WebSockets use this.
    pub fn validate_token(&self, token: &str) -> bool {
        let token_hash = digest(token);
        self.lock()
            .devices
            .iter()
            .any(|device| token_hash_matches(&token_hash, &device.token_hash))
    }

    pub fn revoke_device(&self, device_id: &str) -> Result<bool, PairingError> {
        let mut state = self.lock();
        let old_devices = state.devices.clone();
        let original_len = state.devices.len();
        state.devices.retain(|device| device.id != device_id);
        let removed = state.devices.len() != original_len;
        if removed
            && let Some(path) = &self.store_path
            && let Err(error) = save_devices(path, &state.devices)
        {
            state.devices = old_devices;
            return Err(PairingError::Io(error));
        }
        Ok(removed)
    }

    /// Persist the current hashed device records before process shutdown.
    pub fn flush(&self) -> Result<(), PairingError> {
        let state = self.lock();
        if let Some(path) = &self.store_path {
            save_devices(path, &state.devices)?;
        }
        Ok(())
    }

    pub fn list_devices(&self) -> Vec<DeviceInfo> {
        let mut devices = self
            .lock()
            .devices
            .iter()
            .map(DeviceRecord::public_info)
            .collect::<Vec<_>>();
        devices.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        devices
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

fn validated_name(name: &str) -> Result<String, PairingError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err(PairingError::InvalidDeviceName);
    }
    Ok(name.to_owned())
}

fn check_pending(state: &State, now: i64) -> Result<(), PairingError> {
    match &state.pending {
        None => Err(PairingError::NoOffer),
        Some(pending) if now >= pending.expires_at => Err(PairingError::Expired),
        Some(_) => Ok(()),
    }
}

fn check_lockout(state: &State, source: &str, now: i64) -> Result<(), PairingError> {
    let Some(failures) = state.failures.get(source) else {
        return Ok(());
    };
    if let Some(locked_until) = failures.locked_until.filter(|until| now < *until) {
        return Err(PairingError::LockedOut {
            retry_after: locked_until.saturating_sub(now).max(1),
        });
    }
    Ok(())
}

fn prune_failures(state: &mut State, now: i64) {
    state.failures.retain(|_, failure| {
        if failure
            .locked_until
            .is_some_and(|locked_until| now < locked_until)
        {
            return true;
        }
        failure.locked_until = None;
        failure
            .attempts
            .retain(|attempt| now.saturating_sub(*attempt) < FAILED_ATTEMPT_WINDOW_SECONDS);
        !failure.attempts.is_empty()
    });
}

fn record_failed_attempt(state: &mut State, source: &str, now: i64) -> PairingError {
    let failure = state.failures.entry(source.to_owned()).or_default();
    failure.attempts.push_back(now);
    if failure.attempts.len() >= MAX_FAILED_ATTEMPTS {
        failure.attempts.clear();
        failure.locked_until = Some(now.saturating_add(LOCKOUT_SECONDS));
        state.pending = None;
        PairingError::LockedOut {
            retry_after: LOCKOUT_SECONDS,
        }
    } else {
        PairingError::InvalidCode
    }
}

fn issue_device(
    state: &mut State,
    name: String,
    now: i64,
    store_path: Option<&Path>,
) -> Result<IssuedDevice, PairingError> {
    let old_state = state.clone();
    let token = random_hex(32);
    let device = DeviceRecord {
        id: random_hex(16),
        name,
        token_hash: hex::encode(digest(&token)),
        created_at: now,
        last_seen: now,
    };
    let info = device.public_info();
    state.devices.push(device);
    state.pending = None;
    if let Some(path) = store_path
        && let Err(error) = save_devices(path, &state.devices)
    {
        *state = old_state;
        return Err(PairingError::Io(error));
    }
    Ok(IssuedDevice {
        device: info,
        token,
    })
}

fn random_hex(byte_count: usize) -> String {
    let mut bytes = vec![0_u8; byte_count];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

fn hashes_equal(left: &[u8; 32], right: &[u8; 32]) -> bool {
    bool::from(left.ct_eq(right))
}

fn token_hash_matches(candidate: &[u8; 32], stored: &str) -> bool {
    candidate.as_slice().len() * 2 == stored.len()
        && bool::from(hex::encode(candidate).as_bytes().ct_eq(stored.as_bytes()))
}

fn load_devices(path: &Path) -> Result<Vec<DeviceRecord>, PairingError> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(PairingError::Io(error)),
    };
    let persisted: PersistedDevices = serde_json::from_slice(&data)?;
    if persisted.version != 1 {
        return Err(PairingError::Store(serde::de::Error::custom(format!(
            "unsupported version {}",
            persisted.version
        ))));
    }
    Ok(persisted.devices)
}

fn save_devices(path: &Path, devices: &[DeviceRecord]) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = temporary_path(path);
    let data = serde_json::to_vec_pretty(&PersistedDevices {
        version: 1,
        devices: devices.to_vec(),
    })
    .map_err(std::io::Error::other)?;
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        restrict_file_permissions(&file)?;
        file.write_all(&data)?;
        file.sync_all()?;
        #[cfg(windows)]
        if path.exists() {
            // `std::fs::rename` does not replace an existing file on Windows.
            std::fs::remove_file(path)?;
        }
        std::fs::rename(&temporary, path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

#[cfg(unix)]
fn restrict_file_permissions(file: &File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_file_permissions(_file: &File) -> std::io::Result<()> {
    Ok(())
}

fn temporary_path(path: &Path) -> PathBuf {
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{file_name}.tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (PairingService, ManualClock, PairingOffer) {
        let clock = ManualClock::new(1_000);
        let service = PairingService::with_clock(None, Arc::new(clock.clone())).unwrap();
        let offer = service.issue();
        (service, clock, offer)
    }

    #[test]
    fn offer_has_unambiguous_code_and_256_bit_secret() {
        let (_, _, offer) = fixture();
        assert_eq!(offer.code.len(), 8);
        assert!(offer.code.bytes().all(|byte| CODE_ALPHABET.contains(&byte)));
        assert_eq!(offer.secret.len(), 64);
        assert!(!offer.code.contains(['0', 'O', '1', 'I']));
    }

    #[test]
    fn offer_expires_with_injected_clock() {
        let (service, clock, offer) = fixture();
        clock.advance(DEFAULT_OFFER_TTL_SECONDS);
        assert!(matches!(
            service.redeem_by_secret(&offer.secret, "phone"),
            Err(PairingError::Expired)
        ));
    }

    #[test]
    fn explicit_expiry_invalidates_offer() {
        let (service, _, offer) = fixture();
        service.expire_offer();
        assert!(matches!(
            service.redeem_by_secret(&offer.secret, "phone"),
            Err(PairingError::NoOffer)
        ));
    }

    #[test]
    fn secret_redemption_is_single_use() {
        let (service, _, offer) = fixture();
        let device = service.redeem_by_secret(&offer.secret, "phone").unwrap();
        assert_eq!(service.authenticate(&device.token).unwrap().name, "phone");
        assert!(matches!(
            service.redeem_by_secret(&offer.secret, "tablet"),
            Err(PairingError::NoOffer)
        ));
    }

    #[test]
    fn code_redemption_accepts_normalized_code() {
        let (service, _, offer) = fixture();
        let device = service
            .redeem_by_code(&offer.code.to_ascii_lowercase(), "phone", "peer-a")
            .unwrap();
        assert_eq!(device.token.len(), 64);
    }

    #[test]
    fn wrong_code_does_not_redeem_or_consume_offer() {
        let (service, _, offer) = fixture();
        assert!(matches!(
            service.redeem_by_code("00000000", "phone", "peer-a"),
            Err(PairingError::InvalidCode)
        ));
        assert!(
            service
                .redeem_by_code(&offer.code, "phone", "peer-a")
                .is_ok()
        );
    }

    #[test]
    fn five_failed_attempts_lock_source_and_invalidate_code() {
        let (service, clock, offer) = fixture();
        for _ in 0..MAX_FAILED_ATTEMPTS - 1 {
            assert!(matches!(
                service.redeem_by_code("00000000", "phone", "peer-a"),
                Err(PairingError::InvalidCode)
            ));
        }
        assert!(matches!(
            service.redeem_by_code("00000000", "phone", "peer-a"),
            Err(PairingError::LockedOut { .. })
        ));
        assert!(matches!(
            service.redeem_by_code(&offer.code, "phone", "peer-a"),
            Err(PairingError::LockedOut { .. })
        ));
        clock.advance(LOCKOUT_SECONDS);
        assert!(matches!(
            service.redeem_by_code(&offer.code, "phone", "peer-a"),
            Err(PairingError::NoOffer)
        ));
        let new_offer = service.issue();
        assert!(
            service
                .redeem_by_code(&new_offer.code, "phone", "peer-a")
                .is_ok()
        );
    }

    #[test]
    fn failed_attempt_window_allows_retry_without_lockout() {
        let (service, clock, _) = fixture();
        for _ in 0..MAX_FAILED_ATTEMPTS - 1 {
            let _ = service.redeem_by_code("00000000", "phone", "peer-a");
        }
        clock.advance(FAILED_ATTEMPT_WINDOW_SECONDS);
        assert!(matches!(
            service.redeem_by_code("00000000", "phone", "peer-a"),
            Err(PairingError::InvalidCode)
        ));
    }

    #[test]
    fn lockout_is_scoped_to_source() {
        let (service, _, offer) = fixture();
        for _ in 0..MAX_FAILED_ATTEMPTS {
            let _ = service.redeem_by_code("00000000", "phone", "peer-a");
        }
        let other = service.issue();
        assert!(
            service
                .redeem_by_code(&other.code, "phone", "peer-b")
                .is_ok()
        );
        assert!(matches!(
            service.redeem_by_code(&offer.code, "phone", "peer-a"),
            Err(PairingError::LockedOut { .. })
        ));
    }

    #[test]
    fn revoke_stops_token_immediately_and_updates_list() {
        let (service, _, offer) = fixture();
        let issued = service.redeem_by_secret(&offer.secret, "phone").unwrap();
        assert_eq!(service.list_devices().len(), 1);
        assert!(service.revoke_device(&issued.device.id).unwrap());
        assert!(service.authenticate(&issued.token).is_err());
        assert!(!service.validate_token(&issued.token));
        assert!(service.list_devices().is_empty());
        assert!(!service.revoke_device(&issued.device.id).unwrap());
    }

    #[test]
    fn invalid_token_is_rejected() {
        let (service, _, offer) = fixture();
        let issued = service.redeem_by_secret(&offer.secret, "phone").unwrap();
        let mut wrong = issued.token;
        wrong.push('0');
        assert!(service.authenticate(&wrong).is_err());
    }

    #[test]
    fn json_store_contains_only_token_hash_and_survives_reload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        let service =
            PairingService::with_clock(Some(&path), Arc::new(ManualClock::new(1_000))).unwrap();
        let offer = service.issue();
        let issued = service.redeem_by_secret(&offer.secret, "phone").unwrap();
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(!stored.contains(&issued.token));
        assert!(stored.contains(&hex::encode(digest(&issued.token))));
        let reloaded = PairingService::new(Some(&path)).unwrap();
        assert_eq!(
            reloaded.authenticate(&issued.token).unwrap().id,
            issued.device.id
        );
    }

    #[cfg(unix)]
    #[test]
    fn json_store_permissions_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        let service = PairingService::new(Some(&path)).unwrap();
        let offer = service.issue();
        service.redeem_by_secret(&offer.secret, "phone").unwrap();
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
