//! Best-effort startup cleanup for app-owned files.
//!
//! These sweeps intentionally exclude the live ledger, SQLite sidecars, search
//! indexes, and current Codex credentials. Filesystem deletes are independent;
//! unlike ledger transactions they cannot be rolled back as a group.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_DEPTH: usize = 8;
const CODEX_KEEP_FILES: [&str; 2] = ["config.toml", "auth.json"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepSummary {
    pub name: String,
    pub scanned: u64,
    pub kept: Option<u64>,
    pub deleted: u64,
    pub freed_bytes: u64,
}

impl SweepSummary {
    fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            scanned: 0,
            kept: None,
            deleted: 0,
            freed_bytes: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageHousekeepingSummary {
    pub sweeps: Vec<SweepSummary>,
    pub total_deleted: u64,
    pub total_freed_bytes: u64,
    pub duration_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodexHousekeepingOptions {
    pub home_cap_bytes: u64,
    pub total_cap_bytes: u64,
    pub min_age: Duration,
}

impl Default for CodexHousekeepingOptions {
    fn default() -> Self {
        Self {
            home_cap_bytes: 100 * 1024 * 1024,
            total_cap_bytes: 300 * 1024 * 1024,
            min_age: DAY,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrowserHousekeepingOptions {
    pub cap_bytes: u64,
    pub min_age: Duration,
}

impl Default for BrowserHousekeepingOptions {
    fn default() -> Self {
        Self {
            cap_bytes: 50 * 1024 * 1024,
            min_age: DAY,
        }
    }
}

#[derive(Clone, Debug)]
struct FileMeta {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
}

pub fn rotate_database_backups(
    ledger_path: &Path,
    user_data_path: &Path,
    keep: usize,
) -> SweepSummary {
    let keep = keep.max(1);
    let mut candidates = Vec::new();
    if let Ok(entries) = fs::read_dir(user_data_path) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("bak-") || is_tripwire(&name) {
                continue;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_file())
                && let Ok(meta) = entry.metadata()
                && let Ok(modified) = meta.modified()
            {
                candidates.push(FileMeta {
                    path: entry.path(),
                    size: meta.len(),
                    modified,
                });
            }
        }
    }
    let before_restore = suffixed_path(ledger_path, ".before-restore");
    if let Some(meta) = file_meta(&before_restore) {
        candidates.push(meta);
    }

    let mut summary = SweepSummary::new("db-backups");
    summary.scanned = candidates.len() as u64;
    let stale_restore = suffixed_path(ledger_path, ".restore");
    if let Some(meta) = file_meta(&stale_restore)
        && fs::remove_file(&stale_restore).is_ok()
    {
        summary.deleted += 1;
        summary.freed_bytes += meta.size;
    }

    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.modified));
    let keep_paths = candidates
        .iter()
        .take(keep)
        .map(|candidate| candidate.path.clone())
        .collect::<HashSet<_>>();
    summary.kept = Some(keep_paths.len() as u64);
    for candidate in candidates {
        if keep_paths.contains(&candidate.path) {
            continue;
        }
        if fs::remove_file(&candidate.path).is_ok() {
            summary.deleted += 1;
            summary.freed_bytes += candidate.size;
        }
    }
    summary
}

pub fn prune_aged_files(dir: &Path, max_age: Duration, now: SystemTime) -> SweepSummary {
    let cutoff = now.checked_sub(max_age).unwrap_or(UNIX_EPOCH);
    let mut files = Vec::new();
    let mut summary = SweepSummary::new(format!(
        "aged:{}",
        dir.file_name().unwrap_or_default().to_string_lossy()
    ));
    summary.scanned = collect_files(dir, &mut files, 0);
    for file in files {
        if file.modified >= cutoff {
            continue;
        }
        if fs::remove_file(&file.path).is_ok() {
            summary.deleted += 1;
            summary.freed_bytes += file.size;
        }
    }
    remove_empty_dirs(dir);
    summary
}

pub fn prune_codex_homes(
    user_data_path: &Path,
    options: CodexHousekeepingOptions,
    now: SystemTime,
) -> SweepSummary {
    let root = user_data_path.join("codex-homes");
    let mut summary = SweepSummary::new("codex-homes");
    let dead_profile = root.join("codex-local-max");
    if dead_profile.is_dir() {
        let size = dir_size(&dead_profile);
        if fs::remove_dir_all(&dead_profile).is_ok() {
            summary.deleted += 1;
            summary.freed_bytes += size;
        }
    }

    let homes = immediate_directories(&root);
    let cutoff = now.checked_sub(options.min_age).unwrap_or(UNIX_EPOCH);
    let mut prunable_by_home = Vec::new();
    let mut home_totals = Vec::new();
    for home in homes {
        let mut files = Vec::new();
        summary.scanned += collect_files(&home, &mut files, 0);
        home_totals.push((home.clone(), dir_size(&home)));
        files.retain(|file| {
            !file
                .path
                .file_name()
                .is_some_and(|name| CODEX_KEEP_FILES.contains(&name.to_string_lossy().as_ref()))
                && file.modified < cutoff
        });
        files.sort_by_key(|file| file.modified);
        prunable_by_home.push((home, files));
    }

    let mut deletions = HashSet::new();
    let mut grand_total = home_totals.iter().map(|(_, size)| *size).sum::<u64>();
    for (home, files) in &prunable_by_home {
        let mut remaining = home_totals
            .iter()
            .find(|(candidate, _)| candidate == home)
            .map_or(0, |(_, size)| *size);
        for file in files {
            if remaining <= options.home_cap_bytes {
                break;
            }
            deletions.insert(file.path.clone());
            remaining = remaining.saturating_sub(file.size);
        }
    }

    let mut global_pool = prunable_by_home
        .iter()
        .flat_map(|(_, files)| files.iter())
        .collect::<Vec<_>>();
    global_pool.sort_by_key(|file| file.modified);
    for file in global_pool {
        if grand_total <= options.total_cap_bytes {
            break;
        }
        if deletions.contains(&file.path) {
            continue;
        }
        deletions.insert(file.path.clone());
        // Preserve the existing conservative accounting: per-home selections
        // do not reduce this projected global total.
        grand_total = grand_total.saturating_sub(file.size);
    }

    let sizes = prunable_by_home
        .iter()
        .flat_map(|(_, files)| files.iter())
        .map(|file| (file.path.clone(), file.size))
        .collect::<HashMap<_, _>>();
    for path in deletions {
        if fs::remove_file(&path).is_ok() {
            summary.deleted += 1;
            summary.freed_bytes += sizes.get(&path).copied().unwrap_or(0);
        }
    }
    summary
}

pub fn prune_browser_profiles(
    user_data_path: &Path,
    options: BrowserHousekeepingOptions,
    now: SystemTime,
) -> SweepSummary {
    let root = user_data_path.join("browser-profiles");
    let mut summary = SweepSummary::new("browser-profiles");
    let cutoff = now.checked_sub(options.min_age).unwrap_or(UNIX_EPOCH);
    let mut profiles = immediate_directories(&root)
        .into_iter()
        .map(|dir| {
            let touched_at = newest_mtime(&dir)
                .into_iter()
                .chain(fs::metadata(&dir).and_then(|meta| meta.modified()))
                .max()
                .unwrap_or(UNIX_EPOCH);
            (dir.clone(), dir_size(&dir), touched_at)
        })
        .collect::<Vec<_>>();
    summary.scanned = profiles.len() as u64;
    let mut total = profiles.iter().map(|(_, size, _)| *size).sum::<u64>();
    profiles.sort_by_key(|profile| profile.2);
    for (dir, size, touched_at) in profiles {
        if total <= options.cap_bytes {
            break;
        }
        if touched_at >= cutoff {
            continue;
        }
        if fs::remove_dir_all(&dir).is_ok() {
            summary.deleted += 1;
            summary.freed_bytes += size;
            total = total.saturating_sub(size);
        }
    }
    summary
}

/// Run all four startup sweeps in contract order. `live-voice` is deliberately
/// untouched because it stores a reusable server binary, not aged recordings.
pub fn run_storage_housekeeping(
    ledger_path: &Path,
    user_data_path: &Path,
    now: SystemTime,
) -> StorageHousekeepingSummary {
    let started = Instant::now();
    let sweeps = vec![
        prune_aged_files(&user_data_path.join("uploads"), 7 * DAY, now),
        prune_codex_homes(user_data_path, CodexHousekeepingOptions::default(), now),
        prune_browser_profiles(user_data_path, BrowserHousekeepingOptions::default(), now),
        rotate_database_backups(ledger_path, user_data_path, 2),
    ];
    StorageHousekeepingSummary {
        total_deleted: sweeps.iter().map(|sweep| sweep.deleted).sum(),
        total_freed_bytes: sweeps.iter().map(|sweep| sweep.freed_bytes).sum(),
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        sweeps,
    }
}

fn is_tripwire(name: &str) -> bool {
    let lowercase = name.to_ascii_lowercase();
    lowercase.ends_with("-wal")
        || lowercase.ends_with("-shm")
        || lowercase.ends_with("-journal")
        || name == "ai-terminal.sqlite"
        || name == "session-index.db"
        || name.ends_with(".search-index.sqlite")
}

fn collect_files(dir: &Path, output: &mut Vec<FileMeta>, depth: usize) -> u64 {
    if depth > MAX_DEPTH {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if is_tripwire(&name.to_string_lossy()) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_file() {
            if let Some(meta) = file_meta(&entry.path()) {
                output.push(meta);
                count += 1;
            }
        } else if kind.is_dir() {
            count += collect_files(&entry.path(), output, depth + 1);
        }
    }
    count
}

fn file_meta(path: &Path) -> Option<FileMeta> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some(FileMeta {
        path: path.to_path_buf(),
        size: metadata.len(),
        modified: metadata.modified().unwrap_or(UNIX_EPOCH),
    })
}

fn dir_size(dir: &Path) -> u64 {
    let mut files = Vec::new();
    collect_files(dir, &mut files, 0);
    files.iter().map(|file| file.size).sum()
}

fn newest_mtime(dir: &Path) -> Option<SystemTime> {
    let mut files = Vec::new();
    collect_files(dir, &mut files, 0);
    files.iter().map(|file| file.modified).max()
}

fn immediate_directories(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

fn remove_empty_dirs(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if is_tripwire(&name.to_string_lossy())
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        remove_empty_dirs(&entry.path());
        let _ = fs::remove_dir(entry.path());
    }
}

fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}
