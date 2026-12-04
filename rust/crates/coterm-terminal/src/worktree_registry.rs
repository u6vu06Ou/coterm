//! Read-only registry of git worktrees created during this application session.
//!
//! Baselines are seeded independently per repository. A tracked directory is
//! marked removed only after it is absent from disk; failed git scans and
//! pruned-but-present directories never erase possibly valuable user work.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use coterm_security::{GitHelperOptions, GitResult, NoConsoleWindow, sanitized_child_environment};
use serde::{Deserialize, Serialize};

pub const DEFAULT_POLL_MS: u64 = 30_000;
pub const FIRST_SCAN_DELAY_MS: u64 = 8_000;
pub const DEFAULT_MAX_RECORDS: usize = 32;
pub const MAX_ROOTS_PER_SCAN: usize = 32;
pub const WORKTREE_SCAN_TIMEOUT_MS: u64 = 10_000;
pub const DIRTY_RECHECK_MS: i64 = 60_000;
pub const MAX_DIRTY_CHECKS_PER_SCAN: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedWorktree {
    pub path: String,
    pub head: Option<String>,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeRegistryEntry {
    pub path: String,
    pub branch: Option<String>,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub removed: bool,
    pub dirty: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeRegistryActivity {
    pub entries: Vec<WorktreeRegistryEntry>,
    pub baseline_count: usize,
    pub last_checked_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct WorktreeScanInput {
    pub records: Vec<WorktreeRegistryEntry>,
    /// Repository root to paths present at that root's first scan.
    pub baselines: BTreeMap<String, BTreeSet<String>>,
    /// Root to parsed porcelain output, in root scan order. Order matters when
    /// the global record cap is reached across multiple repositories.
    pub scanned: Vec<(String, Vec<ParsedWorktree>)>,
    /// Tracked path to physical on-disk existence.
    pub on_disk: HashMap<String, bool>,
    pub now: i64,
    pub max_records: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct WorktreeScanResult {
    pub records: Vec<WorktreeRegistryEntry>,
    pub baselines: BTreeMap<String, BTreeSet<String>>,
}

/// Parse `git worktree list --porcelain`. Only CR from CRLF is removed: spaces,
/// including trailing spaces in a path, are significant and must survive.
pub fn parse_worktree_list(output: &str) -> Vec<ParsedWorktree> {
    let mut parsed = Vec::new();
    let mut current: Option<ParsedWorktree> = None;
    for raw_line in output.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(previous) = current.replace(ParsedWorktree {
                path: path.to_owned(),
                head: None,
                branch: None,
            }) {
                parsed.push(previous);
            }
            continue;
        }
        let Some(tree) = current.as_mut() else {
            continue;
        };
        if let Some(head) = line.strip_prefix("HEAD ") {
            tree.head = Some(head.to_owned());
        } else if let Some(reference) = line.strip_prefix("branch ") {
            tree.branch = Some(
                reference
                    .strip_prefix("refs/heads/")
                    .unwrap_or(reference)
                    .to_owned(),
            );
        }
        // bare / detached / blank lines carry no additional registry fields.
    }
    if let Some(tree) = current {
        parsed.push(tree);
    }
    parsed
}

/// Apply one scan's bookkeeping without touching git or the filesystem.
pub fn diff_worktree_scan(input: WorktreeScanInput) -> WorktreeScanResult {
    let max_records = input.max_records.unwrap_or(DEFAULT_MAX_RECORDS);
    let mut records = Vec::<WorktreeRegistryEntry>::new();
    let mut indices = HashMap::<String, usize>::new();
    for record in input.records {
        if let Some(index) = indices.get(&record.path).copied() {
            records[index] = record;
        } else {
            indices.insert(record.path.clone(), records.len());
            records.push(record);
        }
    }
    let mut baselines = input.baselines;
    let mut branch_by_path = HashMap::<String, Option<String>>::new();

    for (root, parsed) in input.scanned {
        let had_baseline = baselines.contains_key(&root);
        for tree in parsed {
            branch_by_path.insert(tree.path.clone(), tree.branch.clone());
            if !had_baseline {
                // A repository first seen mid-session inherits its existing
                // trees silently rather than attributing them to this session.
                baselines.entry(root.clone()).or_default().insert(tree.path);
                continue;
            }
            if baselines
                .get(&root)
                .is_some_and(|baseline| baseline.contains(&tree.path))
                || indices.contains_key(&tree.path)
            {
                continue;
            }
            if records.len() >= max_records {
                // The cap is a memory bound, not a deletion request.
                baselines.entry(root.clone()).or_default().insert(tree.path);
                continue;
            }
            indices.insert(tree.path.clone(), records.len());
            records.push(WorktreeRegistryEntry {
                path: tree.path,
                branch: tree.branch,
                first_seen_at: input.now,
                last_seen_at: input.now,
                removed: false,
                dirty: None,
            });
        }
    }

    for record in &mut records {
        if let Some(branch) = branch_by_path.get(&record.path) {
            record.branch = branch.clone();
            record.last_seen_at = input.now;
            record.removed = false;
            continue;
        }
        // Keep last_seen_at at the last real listing. Unknown on-disk state and
        // an existing-but-unlisted directory both leave the record not removed.
        record.removed = input.on_disk.get(&record.path) == Some(&false);
    }

    WorktreeScanResult { records, baselines }
}

pub type WorktreeGitFn = dyn Fn(&[&str], &GitHelperOptions) -> Result<GitResult, Box<dyn Error + Send + Sync>>
    + Send
    + Sync
    + 'static;
pub type WorktreePathExists = dyn Fn(&str) -> bool + Send + Sync + 'static;
pub type WorktreeClock = dyn Fn() -> i64 + Send + Sync + 'static;
pub type WorktreeListRoots = dyn Fn() -> Vec<String> + Send + Sync + 'static;

#[derive(Clone)]
pub struct WorktreeRegistryOptions {
    /// Project workspaces and live terminal working directories.
    pub list_roots: Arc<WorktreeListRoots>,
    pub poll_ms: Option<u64>,
    pub max_records: Option<usize>,
    pub git_fn: Option<Arc<WorktreeGitFn>>,
    pub path_exists: Option<Arc<WorktreePathExists>>,
    pub now: Option<Arc<WorktreeClock>>,
}

#[derive(Default)]
struct WorktreeRegistryState {
    records: Vec<WorktreeRegistryEntry>,
    /// Path to record index; preserves JavaScript Map insertion order.
    indices: HashMap<String, usize>,
    baselines: BTreeMap<String, BTreeSet<String>>,
    dirty_checked_at: HashMap<String, i64>,
    last_checked_at: Option<i64>,
    baseline_count: usize,
}

struct WorktreeRegistryShared {
    options: WorktreeRegistryOptions,
    state: Mutex<WorktreeRegistryState>,
    /// Serializes refresh and makes re-entry an immediate no-op.
    refresh_gate: Mutex<()>,
}

pub struct WorktreeRegistry {
    shared: Arc<WorktreeRegistryShared>,
    stop: Mutex<Option<Sender<()>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl WorktreeRegistry {
    pub fn new(options: WorktreeRegistryOptions) -> Self {
        Self {
            shared: Arc::new(WorktreeRegistryShared {
                options,
                state: Mutex::new(WorktreeRegistryState::default()),
                refresh_gate: Mutex::new(()),
            }),
            stop: Mutex::new(None),
            worker: Mutex::new(None),
        }
    }

    /// Start the deferred first scan and periodic polls. Calls are idempotent;
    /// manual `refresh` remains available without starting this worker.
    pub fn start(&self) {
        if lock_unpoisoned(&self.worker).is_some() {
            return;
        }
        let (stop, receiver) = mpsc::channel();
        let shared = Arc::clone(&self.shared);
        let worker = thread::Builder::new()
            .name("coterm-worktree-registry".to_owned())
            .spawn(move || run_scheduler(shared, receiver))
            .expect("spawn worktree registry scheduler");
        *lock_unpoisoned(&self.stop) = Some(stop);
        *lock_unpoisoned(&self.worker) = Some(worker);
    }

    pub fn stop(&self) {
        if let Some(stop) = lock_unpoisoned(&self.stop).take() {
            let _ = stop.send(());
        }
        if let Some(worker) = lock_unpoisoned(&self.worker).take()
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
        *lock_unpoisoned(&self.shared.state) = WorktreeRegistryState::default();
    }

    /// Session-created worktrees, newest first.
    pub fn list(&self) -> WorktreeRegistryActivity {
        let state = lock_unpoisoned(&self.shared.state);
        let mut entries = state.records.clone();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.first_seen_at));
        WorktreeRegistryActivity {
            entries,
            baseline_count: state.baseline_count,
            last_checked_at: state.last_checked_at,
        }
    }

    /// Run one read-only scan. Concurrent/re-entrant calls return immediately.
    pub fn refresh(&self) {
        refresh_shared(&self.shared);
    }
}

impl Drop for WorktreeRegistry {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_scheduler(shared: Arc<WorktreeRegistryShared>, receiver: mpsc::Receiver<()>) {
    let poll = Duration::from_millis(shared.options.poll_ms.unwrap_or(DEFAULT_POLL_MS).max(1));
    let mut first_scan = Some(Instant::now() + Duration::from_millis(FIRST_SCAN_DELAY_MS));
    let mut next_poll = Instant::now() + poll;
    loop {
        let deadline = first_scan.map_or(next_poll, |first| first.min(next_poll));
        match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let first_due = first_scan.is_some_and(|deadline| deadline <= now);
                let poll_due = next_poll <= now;
                if first_due {
                    first_scan = None;
                }
                if poll_due {
                    next_poll = now + poll;
                }
                if first_due || poll_due {
                    refresh_shared(&shared);
                }
            }
        }
    }
}

fn refresh_shared(shared: &Arc<WorktreeRegistryShared>) {
    let _refresh = match shared.refresh_gate.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::WouldBlock) => return,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
    };
    let now = shared
        .options
        .now
        .as_ref()
        .map_or_else(system_time_ms, |now| now());
    let roots = normalized_roots((shared.options.list_roots)());
    let git_fn = shared
        .options
        .git_fn
        .clone()
        .unwrap_or_else(|| Arc::new(run_git));
    let mut scanned = Vec::new();
    for root in roots {
        let options = GitHelperOptions::new(&root).with_timeout_ms(WORKTREE_SCAN_TIMEOUT_MS);
        let trees = git_fn(&["worktree", "list", "--porcelain"], &options)
            .map(|result| parse_worktree_list(&result.stdout))
            .unwrap_or_default();
        scanned.push((root, trees));
    }
    if scanned.is_empty() {
        return;
    }

    let tracked_paths: Vec<String> = {
        let state = lock_unpoisoned(&shared.state);
        state
            .records
            .iter()
            .map(|record| record.path.clone())
            .collect()
    };
    let default_exists = |path: &str| Path::new(path).metadata().is_ok();
    let exists_fn = shared.options.path_exists.as_ref();
    let mut on_disk = HashMap::new();
    for path in tracked_paths {
        let exists = exists_fn.map_or_else(|| default_exists(&path), |exists| exists(&path));
        on_disk.insert(path, exists);
    }

    let (records, baselines) = {
        let state = lock_unpoisoned(&shared.state);
        let diff = diff_worktree_scan(WorktreeScanInput {
            records: state.records.clone(),
            baselines: state.baselines.clone(),
            scanned,
            on_disk,
            now,
            max_records: shared.options.max_records,
        });
        (diff.records, diff.baselines)
    };
    {
        let mut state = lock_unpoisoned(&shared.state);
        state.indices.clear();
        for (index, record) in records.iter().enumerate() {
            state.indices.insert(record.path.clone(), index);
        }
        state.records = records;
        state.baselines = baselines;
        state.baseline_count = state.baselines.values().map(BTreeSet::len).sum();
        state.last_checked_at = Some(now);
    }
    refresh_dirty(shared, now, &git_fn);
}

fn refresh_dirty(shared: &Arc<WorktreeRegistryShared>, now: i64, git_fn: &Arc<WorktreeGitFn>) {
    let mut checked = 0;
    // Keep this synchronous sequence in insertion order, matching the original
    // eight-check fairness window. No status call runs for a removed record.
    loop {
        let next = {
            let state = lock_unpoisoned(&shared.state);
            state.records.iter().find_map(|record| {
                if record.removed
                    || state
                        .dirty_checked_at
                        .get(&record.path)
                        .is_some_and(|last_at| now - *last_at < DIRTY_RECHECK_MS)
                {
                    None
                } else {
                    Some(record.path.clone())
                }
            })
        };
        let Some(path) = next else {
            break;
        };
        if checked >= MAX_DIRTY_CHECKS_PER_SCAN {
            break;
        }
        checked += 1;
        lock_unpoisoned(&shared.state)
            .dirty_checked_at
            .insert(path.clone(), now);
        let options = GitHelperOptions::new(&path).with_timeout_ms(WORKTREE_SCAN_TIMEOUT_MS);
        let dirty = git_fn(&["status", "--porcelain"], &options)
            .ok()
            .map(|result| !result.stdout.trim().is_empty());
        let mut state = lock_unpoisoned(&shared.state);
        if let Some(index) = state.indices.get(&path).copied()
            && let Some(record) = state.records.get_mut(index)
        {
            record.dirty = dirty;
        }
    }
}

fn normalized_roots(roots: Vec<String>) -> Vec<String> {
    let mut normalized = Vec::new();
    for root in roots.into_iter().filter(|root| !root.is_empty()) {
        let absolute = absolute_lexical(Path::new(&root));
        let root = absolute.to_string_lossy().to_lowercase();
        if !normalized.contains(&root) {
            normalized.push(root);
        }
        if normalized.len() == MAX_ROOTS_PER_SCAN {
            break;
        }
    }
    normalized
}

/// `resolve()` without requiring the path to exist or following symlinks.
fn absolute_lexical(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut result = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => result.push(prefix.as_os_str()),
            Component::RootDir => result.push(Path::new(std::path::MAIN_SEPARATOR_STR)),
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            Component::Normal(segment) => result.push(segment),
        }
    }
    result
}

fn system_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Synchronous counterpart of the security git helper for this runtime-free
/// service: fixed git executable, argv only, bounded output and a hard timeout.
fn run_git(
    args: &[&str],
    options: &GitHelperOptions,
) -> Result<GitResult, Box<dyn Error + Send + Sync>> {
    if options.timeout_ms == 0 {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "git timeout must be positive").into(),
        );
    }
    if options.max_output_bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "git output cap must be positive",
        )
        .into());
    }
    if options
        .input
        .as_ref()
        .is_some_and(|input| input.len() > 256 * 1024)
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "git input exceeds 256 KB").into());
    }
    let mut command = Command::new("git").no_console_window();
    command
        .args(args)
        .current_dir(&options.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sanitize_environment(&mut command);
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("git stdout pipe was not created"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("git stderr pipe was not created"))?;
    let stdout_reader = spawn_tail_reader(stdout, options.max_output_bytes);
    let stderr_reader = spawn_tail_reader(stderr, options.max_output_bytes.min(64_000));
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(options.input.as_deref().unwrap_or_default().as_bytes())?;
    }

    let deadline = Instant::now() + Duration::from_millis(options.timeout_ms);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                timed_out = true;
                let _ = child.kill();
                break child.wait()?;
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    };
    let stdout = join_reader(stdout_reader)?;
    let _stderr = join_reader(stderr_reader)?;
    if !timed_out && status.success() {
        return Ok(GitResult {
            stdout: String::from_utf8_lossy(&stdout.bytes).into_owned(),
            exit_code: 0,
            truncated: stdout.truncated,
        });
    }
    Err(io::Error::other(if timed_out {
        format!("git timed out after {}ms", options.timeout_ms)
    } else {
        format!("git exited with {status}")
    })
    .into())
}

struct BoundedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

fn spawn_tail_reader<R>(mut reader: R, max_bytes: usize) -> JoinHandle<BoundedOutput>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut output = BoundedOutput {
            bytes: Vec::new(),
            truncated: false,
        };
        let mut buffer = [0_u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => append_tail(&mut output, &buffer[..count], max_bytes),
            }
        }
        output
    })
}

fn append_tail(output: &mut BoundedOutput, chunk: &[u8], max_bytes: usize) {
    if output.bytes.len() + chunk.len() > max_bytes {
        output.truncated = true;
    }
    if chunk.len() >= max_bytes {
        output.bytes.clear();
        output
            .bytes
            .extend_from_slice(&chunk[chunk.len() - max_bytes..]);
        return;
    }
    let keep = max_bytes - chunk.len();
    if output.bytes.len() > keep {
        output.bytes.drain(..output.bytes.len() - keep);
    }
    output.bytes.extend_from_slice(chunk);
}

fn join_reader(reader: JoinHandle<BoundedOutput>) -> io::Result<BoundedOutput> {
    reader
        .join()
        .map_err(|_| io::Error::other("git output reader panicked"))
}

fn sanitize_environment(command: &mut Command) {
    let environment = sanitized_child_environment(
        std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))),
    );
    command.env_clear();
    command.envs(environment);
}

#[cfg(test)]
mod terminal_utilities {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    const NOW: i64 = 1_000_000;

    fn tree(path: &str, branch: Option<&str>) -> ParsedWorktree {
        ParsedWorktree {
            path: path.to_owned(),
            head: None,
            branch: branch.map(ToOwned::to_owned),
        }
    }

    fn entry(path: &str, branch: &str, dirty: Option<bool>) -> WorktreeRegistryEntry {
        WorktreeRegistryEntry {
            path: path.to_owned(),
            branch: Some(branch.to_owned()),
            first_seen_at: NOW,
            last_seen_at: NOW,
            removed: false,
            dirty,
        }
    }

    fn input(
        scanned: impl IntoIterator<Item = (String, Vec<ParsedWorktree>)>,
    ) -> WorktreeScanInput {
        WorktreeScanInput {
            records: Vec::new(),
            baselines: BTreeMap::new(),
            scanned: scanned.into_iter().collect(),
            on_disk: HashMap::new(),
            now: NOW,
            max_records: None,
        }
    }

    #[test]
    fn worktree_parser_handles_fixture_detached_bare_and_branch_names() {
        let output = [
            "worktree D:\\repo",
            "HEAD 1111111111111111111111111111111111111111",
            "branch refs/heads/main",
            "",
            "worktree D:\\repo\\.claude\\worktrees\\agent-1",
            "HEAD 2222222222222222222222222222222222222222",
            "branch refs/heads/agent/work",
            "",
            "worktree D:\\bare",
            "bare",
            "",
            "worktree D:\\detached",
            "HEAD 3333333333333333333333333333333333333333",
            "detached",
            "",
        ]
        .join("\n");
        let parsed = parse_worktree_list(&output);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].branch.as_deref(), Some("main"));
        assert_eq!(parsed[1].branch.as_deref(), Some("agent/work"));
        assert_eq!(parsed[2].head, None);
        assert_eq!(
            parsed[3].head.as_deref(),
            Some("3333333333333333333333333333333333333333")
        );
    }

    #[test]
    fn worktree_parser_preserves_whitespace_crlf_and_rejects_foreign_output() {
        let parsed = parse_worktree_list(
            "worktree D:\\my repo \r\nHEAD 1111\r\nbranch refs/heads/main\r\n\r\nworktree D:\\my repo\\wt\r\nHEAD 2222\r\n\r\n",
        );
        assert_eq!(parsed[0].path, "D:\\my repo ");
        assert_eq!(parsed[0].branch.as_deref(), Some("main"));
        assert_eq!(parsed[1].path, "D:\\my repo\\wt");
        assert_eq!(parsed[1].branch, None);
        assert!(parse_worktree_list("").is_empty());
        assert!(parse_worktree_list("error: not a repository").is_empty());
    }

    #[test]
    fn worktree_diff_seeds_first_baseline_without_session_records() {
        let result = diff_worktree_scan(input(BTreeMap::from([(
            "r".to_owned(),
            vec![tree("R\\wt-a", Some("main")), tree("R\\wt-b", None)],
        )])));
        assert!(result.records.is_empty());
        assert_eq!(
            result.baselines.get("r"),
            Some(&BTreeSet::from([
                "R\\wt-a".to_owned(),
                "R\\wt-b".to_owned()
            ]))
        );
    }

    #[test]
    fn worktree_diff_records_only_post_baseline_trees() {
        let mut fixture = input(BTreeMap::from([(
            "r".to_owned(),
            vec![
                tree("R\\wt-a", Some("main")),
                tree("R\\wt-new", Some("agent/work")),
            ],
        )]));
        fixture.baselines =
            BTreeMap::from([("r".to_owned(), BTreeSet::from(["R\\wt-a".to_owned()]))]);
        let result = diff_worktree_scan(fixture);
        assert_eq!(
            result.records,
            vec![WorktreeRegistryEntry {
                path: "R\\wt-new".to_owned(),
                branch: Some("agent/work".to_owned()),
                first_seen_at: NOW,
                last_seen_at: NOW,
                removed: false,
                dirty: None,
            }]
        );
        assert!(!result.baselines["r"].contains("R\\wt-new"));
    }

    #[test]
    fn worktree_diff_marks_removed_only_after_directory_is_gone() {
        let scanned = BTreeMap::from([("r".to_owned(), vec![tree("R\\wt-a", Some("main"))])]);
        let baseline = BTreeMap::from([("r".to_owned(), BTreeSet::from(["R\\wt-a".to_owned()]))]);
        let mut kept_input = input(scanned.clone());
        kept_input.records = vec![entry("R\\wt-new", "agent/work", Some(true))];
        kept_input.baselines = baseline.clone();
        kept_input.on_disk = HashMap::from([("R\\wt-new".to_owned(), true)]);
        kept_input.now = NOW + 1;
        let kept = diff_worktree_scan(kept_input);
        assert!(!kept.records[0].removed);
        assert_eq!(kept.records[0].dirty, Some(true));
        assert_eq!(kept.records[0].last_seen_at, NOW);

        let mut gone_input = input(scanned);
        gone_input.records = vec![entry("R\\wt-new", "agent/work", Some(true))];
        gone_input.baselines = baseline;
        gone_input.on_disk = HashMap::from([("R\\wt-new".to_owned(), false)]);
        gone_input.now = NOW + 1;
        let gone = diff_worktree_scan(gone_input);
        assert!(gone.records[0].removed);
        assert_eq!(gone.records[0].branch.as_deref(), Some("agent/work"));
    }

    #[test]
    fn worktree_diff_folds_new_repository_into_baseline_and_caps_records() {
        let mut mid_session = input(BTreeMap::from([
            ("r".to_owned(), vec![tree("R\\wt-a", Some("main"))]),
            ("other".to_owned(), vec![tree("O\\wt-1", Some("dev"))]),
        ]));
        mid_session.baselines =
            BTreeMap::from([("r".to_owned(), BTreeSet::from(["R\\wt-a".to_owned()]))]);
        let result = diff_worktree_scan(mid_session);
        assert!(result.records.is_empty());
        assert_eq!(
            result.baselines.get("other"),
            Some(&BTreeSet::from(["O\\wt-1".to_owned()]))
        );

        let mut capped = input(BTreeMap::from([(
            "r".to_owned(),
            vec![
                tree("R\\wt-a", Some("main")),
                tree("R\\wt-1", Some("one")),
                tree("R\\wt-2", Some("two")),
                tree("R\\wt-3", Some("three")),
            ],
        )]));
        capped.baselines =
            BTreeMap::from([("r".to_owned(), BTreeSet::from(["R\\wt-a".to_owned()]))]);
        capped.max_records = Some(2);
        let result = diff_worktree_scan(capped);
        let mut paths: Vec<&str> = result
            .records
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        paths.sort_unstable();
        assert_eq!(paths, ["R\\wt-1", "R\\wt-2"]);
        assert!(result.baselines["r"].contains("R\\wt-3"));
    }

    #[test]
    fn worktree_registry_tracks_lifecycle_and_throttles_dirty_checks() {
        let tick_now = Arc::new(Mutex::new(NOW));
        let porcelain = Arc::new(Mutex::new(
            "worktree D:\\repo\nHEAD 1111\nbranch refs/heads/main\n".to_owned(),
        ));
        let status = Arc::new(Mutex::new(Some(" M src/a.ts".to_owned())));
        let exists = Arc::new(AtomicBool::new(true));
        let porcelain_for_git = Arc::clone(&porcelain);
        let status_for_git = Arc::clone(&status);
        let tick_for_clock = Arc::clone(&tick_now);
        let exists_for_probe = Arc::clone(&exists);
        let registry = WorktreeRegistry::new(WorktreeRegistryOptions {
            list_roots: Arc::new(|| vec!["D:\\repo".to_owned()]),
            git_fn: Some(Arc::new(move |args, _options| match args {
                ["worktree", "list", "--porcelain"] => {
                    let output = lock_unpoisoned(&porcelain_for_git).clone();
                    if output.is_empty() {
                        return Err(io::Error::other("not a repo").into());
                    }
                    Ok(GitResult {
                        stdout: output,
                        exit_code: 0,
                        truncated: false,
                    })
                }
                ["status", "--porcelain"] => {
                    let output = lock_unpoisoned(&status_for_git).clone();
                    output.map_or_else(
                        || Err(io::Error::other("git failed").into()),
                        |stdout| {
                            Ok(GitResult {
                                stdout,
                                exit_code: 0,
                                truncated: false,
                            })
                        },
                    )
                }
                _ => Err(io::Error::other("unexpected git call").into()),
            })),
            path_exists: Some(Arc::new(move |_| exists_for_probe.load(Ordering::SeqCst))),
            now: Some(Arc::new(move || *lock_unpoisoned(&tick_for_clock))),
            poll_ms: None,
            max_records: None,
        });

        registry.refresh();
        assert_eq!(
            registry.list(),
            WorktreeRegistryActivity {
                entries: Vec::new(),
                baseline_count: 1,
                last_checked_at: Some(NOW),
            }
        );

        *lock_unpoisoned(&porcelain) = [
            "worktree D:\\repo",
            "HEAD 1111",
            "branch refs/heads/main",
            "",
            "worktree D:\\repo\\.claude\\worktrees\\agent-1",
            "HEAD 2222",
            "branch refs/heads/agent/work",
            "",
        ]
        .join("\n");
        *lock_unpoisoned(&tick_now) = NOW + 100;
        registry.refresh();
        let listed = registry.list();
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(
            listed.entries[0].path,
            "D:\\repo\\.claude\\worktrees\\agent-1"
        );
        assert_eq!(listed.entries[0].branch.as_deref(), Some("agent/work"));
        assert_eq!(listed.entries[0].dirty, Some(true));

        *lock_unpoisoned(&status) = Some(String::new());
        *lock_unpoisoned(&tick_now) = NOW + 200;
        registry.refresh();
        assert_eq!(registry.list().entries[0].dirty, Some(true));
        *lock_unpoisoned(&tick_now) += DIRTY_RECHECK_MS + 1;
        registry.refresh();
        assert_eq!(registry.list().entries[0].dirty, Some(false));

        *lock_unpoisoned(&status) = None;
        *lock_unpoisoned(&tick_now) += DIRTY_RECHECK_MS + 1;
        registry.refresh();
        assert_eq!(registry.list().entries[0].dirty, None);

        *lock_unpoisoned(&porcelain) =
            "worktree D:\\repo\nHEAD 1111\nbranch refs/heads/main\n".to_owned();
        exists.store(false, Ordering::SeqCst);
        *lock_unpoisoned(&tick_now) += DIRTY_RECHECK_MS + 1;
        registry.refresh();
        let removed = registry.list();
        assert!(removed.entries[0].removed);
        assert_eq!(removed.entries[0].branch.as_deref(), Some("agent/work"));
        assert_eq!(removed.baseline_count, 1);
    }

    #[test]
    fn worktree_registry_reentry_is_noop_and_stop_resets_state() {
        let active = Arc::new(AtomicUsize::new(0));
        let overlaps = Arc::new(AtomicUsize::new(0));
        let active_for_git = Arc::clone(&active);
        let overlaps_for_git = Arc::clone(&overlaps);
        let registry = Arc::new(WorktreeRegistry::new(WorktreeRegistryOptions {
            list_roots: Arc::new(|| vec!["D:\\repo".to_owned()]),
            git_fn: Some(Arc::new(move |args, _options| {
                if args.first() == Some(&"worktree") {
                    if active_for_git.fetch_add(1, Ordering::SeqCst) > 0 {
                        overlaps_for_git.fetch_add(1, Ordering::SeqCst);
                    }
                    thread::sleep(Duration::from_millis(25));
                    active_for_git.fetch_sub(1, Ordering::SeqCst);
                }
                Ok(GitResult {
                    stdout: String::new(),
                    exit_code: 0,
                    truncated: false,
                })
            })),
            path_exists: Some(Arc::new(|_| true)),
            now: Some(Arc::new(|| NOW)),
            poll_ms: None,
            max_records: None,
        }));
        let barrier = Arc::new(Barrier::new(4));
        let mut workers = Vec::new();
        for _ in 0..3 {
            let registry = Arc::clone(&registry);
            let barrier = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                barrier.wait();
                registry.refresh();
            }));
        }
        barrier.wait();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(overlaps.load(Ordering::SeqCst), 0);
        registry.stop();
        assert_eq!(
            registry.list(),
            WorktreeRegistryActivity {
                entries: Vec::new(),
                baseline_count: 0,
                last_checked_at: None,
            }
        );
    }

    #[test]
    fn worktree_dirty_scan_caps_checks_at_eight_per_pass() {
        let statuses = Arc::new(AtomicUsize::new(0));
        let statuses_for_git = Arc::clone(&statuses);
        let registry = WorktreeRegistry::new(WorktreeRegistryOptions {
            list_roots: Arc::new(Vec::new),
            git_fn: Some(Arc::new(move |_args, _options| {
                statuses_for_git.fetch_add(1, Ordering::SeqCst);
                Ok(GitResult {
                    stdout: String::new(),
                    exit_code: 0,
                    truncated: false,
                })
            })),
            path_exists: None,
            now: None,
            poll_ms: None,
            max_records: None,
        });
        // Seed via the pure diff, then exercise the same per-scan dirty helper.
        let records = (0..10)
            .map(|index| entry(&format!("wt-{index}"), "work", None))
            .collect();
        *lock_unpoisoned(&registry.shared.state) = WorktreeRegistryState {
            records,
            indices: (0..10)
                .map(|index| (format!("wt-{index}"), index))
                .collect(),
            ..WorktreeRegistryState::default()
        };
        let git_fn = registry.shared.options.git_fn.clone().unwrap();
        refresh_dirty(&registry.shared, NOW, &git_fn);
        assert_eq!(statuses.load(Ordering::SeqCst), MAX_DIRTY_CHECKS_PER_SCAN);
    }
}
