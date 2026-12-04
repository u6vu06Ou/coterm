use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicUsize};

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;

struct Fixture {
    _root: TempDir,
    sessions_dir: PathBuf,
    projects_root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("create live-session fixture");
        let sessions_dir = root.path().join("sessions");
        let projects_root = root.path().join("projects");
        fs::create_dir_all(&sessions_dir).expect("create sessions directory");
        fs::create_dir_all(&projects_root).expect("create projects directory");
        Self {
            _root: root,
            sessions_dir,
            projects_root,
        }
    }
}

fn pane() -> LiveSessionPane {
    LiveSessionPane {
        terminal_id: "pane-1".to_owned(),
        shell_pid: 100,
        cwd: r"D:\repo".to_owned(),
        started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        native_session_id: Some("aaaaaaaa-0000-4000-8000-000000000000".to_owned()),
        reserved_session_ids: Vec::new(),
    }
}

fn write_pid_file(sessions_dir: &Path, pid: i64, overrides: Value) {
    let now = Utc::now().timestamp_millis();
    let mut record = json!({
        "pid": pid,
        "sessionId": "00000000-0000-4000-8000-000000000000",
        "cwd": r"D:\repo",
        "startedAt": now,
        "status": "busy",
        "updatedAt": now,
    });
    let target = record.as_object_mut().expect("session payload object");
    for (key, value) in overrides.as_object().expect("session overrides object") {
        target.insert(key.clone(), value.clone());
    }
    fs::write(
        sessions_dir.join(format!("{pid}.json")),
        serde_json::to_vec(&record).expect("serialize session payload"),
    )
    .expect("write pid file");
}

fn test_munge_cwd(cwd: &str) -> String {
    cwd.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect()
}

fn write_transcript(projects_root: &Path, cwd: &str, session_id: &str) {
    let directory = projects_root.join(test_munge_cwd(cwd));
    fs::create_dir_all(&directory).expect("create transcript directory");
    fs::write(directory.join(format!("{session_id}.jsonl")), "{}\n").expect("write transcript");
}

fn tree(entries: Vec<ProcessEntry>) -> Arc<ProcessListProvider> {
    Arc::new(move || Ok(entries.clone()))
}

fn tracker(fx: &Fixture, list_processes: Arc<ProcessListProvider>) -> ClaudeLiveSessionTracker {
    ClaudeLiveSessionTracker::new(ClaudeLiveSessionTrackerOptions {
        sessions_dir: Some(fx.sessions_dir.clone()),
        claude_projects_root: Some(fx.projects_root.clone()),
        list_processes: Some(list_processes),
        now: None,
        process_cache_ms: None,
    })
}

fn sorted(mut pids: Vec<i64>) -> Vec<i64> {
    pids.sort_unstable();
    pids
}

#[test]
fn transcripts_and_sessions_collect_descendants_includes_root_and_whole_subtree() {
    let table = vec![
        ProcessEntry { pid: 100, ppid: 1 },
        ProcessEntry {
            pid: 200,
            ppid: 100,
        },
        ProcessEntry {
            pid: 300,
            ppid: 200,
        },
        ProcessEntry { pid: 400, ppid: 1 },
    ];
    assert_eq!(
        sorted(collect_descendants(100, &table).into_iter().collect()),
        vec![100, 200, 300]
    );
}

#[test]
fn transcripts_and_sessions_collect_descendants_survives_pid_cycle() {
    let table = vec![
        ProcessEntry {
            pid: 100,
            ppid: 200,
        },
        ProcessEntry {
            pid: 200,
            ppid: 100,
        },
    ];
    assert_eq!(
        sorted(collect_descendants(100, &table).into_iter().collect()),
        vec![100, 200]
    );
}

#[test]
fn transcripts_and_sessions_process_tree_follows_resume_to_older_session() {
    let fx = Fixture::new();
    let older = "bbbbbbbb-1111-4111-8111-111111111111";
    write_pid_file(&fx.sessions_dir, 200, json!({ "sessionId": older }));
    write_transcript(&fx.projects_root, r"D:\repo", older);
    let mut tracker = tracker(
        &fx,
        tree(vec![
            ProcessEntry { pid: 100, ppid: 1 },
            ProcessEntry {
                pid: 200,
                ppid: 100,
            },
        ]),
    );
    assert_eq!(tracker.follow(&pane()).as_deref(), Some(older));
}

#[test]
fn transcripts_and_sessions_process_tree_keeps_already_bound_session() {
    let fx = Fixture::new();
    let pane = pane();
    let native = pane.native_session_id.clone().expect("native id");
    write_pid_file(&fx.sessions_dir, 200, json!({ "sessionId": native }));
    write_transcript(&fx.projects_root, &pane.cwd, &native);
    let mut tracker = tracker(
        &fx,
        tree(vec![
            ProcessEntry { pid: 100, ppid: 1 },
            ProcessEntry {
                pid: 200,
                ppid: 100,
            },
        ]),
    );
    assert_eq!(tracker.follow(&pane), None);
}

#[test]
fn transcripts_and_sessions_process_tree_refuses_case_insensitively_reserved_session() {
    let fx = Fixture::new();
    let claimed = "CCCCCCCC-2222-4222-8222-222222222222";
    write_pid_file(&fx.sessions_dir, 200, json!({ "sessionId": claimed }));
    write_transcript(&fx.projects_root, r"D:\repo", claimed);
    let mut tracker = tracker(
        &fx,
        tree(vec![
            ProcessEntry { pid: 100, ppid: 1 },
            ProcessEntry {
                pid: 200,
                ppid: 100,
            },
        ]),
    );
    let pane = LiveSessionPane {
        reserved_session_ids: vec![claimed.to_lowercase()],
        ..pane()
    };
    assert_eq!(tracker.follow(&pane), None);
}

#[test]
fn transcripts_and_sessions_process_tree_waits_for_transcript_after_clear() {
    let fx = Fixture::new();
    write_pid_file(
        &fx.sessions_dir,
        200,
        json!({ "sessionId": "dddddddd-3333-4333-8333-333333333333" }),
    );
    let mut tracker = tracker(
        &fx,
        tree(vec![
            ProcessEntry { pid: 100, ppid: 1 },
            ProcessEntry {
                pid: 200,
                ppid: 100,
            },
        ]),
    );
    assert_eq!(tracker.follow(&pane()), None);
}

#[test]
fn transcripts_and_sessions_process_tree_rejects_payload_pid_mismatch() {
    let fx = Fixture::new();
    let candidate = "eeeeeeee-4444-4444-8444-444444444444";
    write_pid_file(
        &fx.sessions_dir,
        200,
        json!({ "pid": 999, "sessionId": candidate }),
    );
    write_transcript(&fx.projects_root, r"D:\repo", candidate);
    let mut tracker = tracker(
        &fx,
        tree(vec![
            ProcessEntry { pid: 100, ppid: 1 },
            ProcessEntry {
                pid: 200,
                ppid: 100,
            },
        ]),
    );
    assert_eq!(tracker.follow(&pane()), None);
}

#[test]
fn transcripts_and_sessions_disabled_shell_never_lists_processes() {
    let fx = Fixture::new();
    let listed = Arc::new(AtomicUsize::new(0));
    let listed_by_provider = Arc::clone(&listed);
    let lister: Arc<ProcessListProvider> = Arc::new(move || {
        listed_by_provider.fetch_add(1, Ordering::Relaxed);
        Ok(Vec::new())
    });
    let mut tracker = tracker(&fx, lister);
    let pane = LiveSessionPane {
        shell_pid: 0,
        ..pane()
    };
    assert_eq!(tracker.follow(&pane), None);
    let pane = LiveSessionPane {
        shell_pid: -1,
        ..pane
    };
    assert_eq!(tracker.follow(&pane), None);
    assert_eq!(listed.load(Ordering::Relaxed), 0);
}

#[test]
fn transcripts_and_sessions_lists_only_for_unseen_session_pids_across_panes() {
    let fx = Fixture::new();
    let pane = pane();
    write_pid_file(
        &fx.sessions_dir,
        200,
        json!({ "sessionId": pane.native_session_id }),
    );
    let listed = Arc::new(AtomicUsize::new(0));
    let listed_by_provider = Arc::clone(&listed);
    let lister: Arc<ProcessListProvider> = Arc::new(move || {
        listed_by_provider.fetch_add(1, Ordering::Relaxed);
        Ok(vec![
            ProcessEntry { pid: 100, ppid: 1 },
            ProcessEntry {
                pid: 200,
                ppid: 100,
            },
            ProcessEntry { pid: 500, ppid: 1 },
        ])
    });
    let mut tracker = tracker(&fx, lister);
    assert_eq!(tracker.follow(&pane), None);
    let other_pane = LiveSessionPane {
        terminal_id: "pane-2".to_owned(),
        shell_pid: 500,
        ..pane.clone()
    };
    assert_eq!(tracker.follow(&other_pane), None);
    assert_eq!(tracker.follow(&pane), None);
    assert_eq!(listed.load(Ordering::Relaxed), 1);
}

#[test]
fn transcripts_and_sessions_successful_process_cache_expires_at_configured_ttl() {
    let fx = Fixture::new();
    let pane = pane();
    write_pid_file(
        &fx.sessions_dir,
        200,
        json!({ "sessionId": pane.native_session_id }),
    );
    let now = Arc::new(AtomicI64::new(10_000));
    let now_by_clock = Arc::clone(&now);
    let listed = Arc::new(AtomicUsize::new(0));
    let listed_by_provider = Arc::clone(&listed);
    let lister: Arc<ProcessListProvider> = Arc::new(move || {
        listed_by_provider.fetch_add(1, Ordering::Relaxed);
        Ok(vec![
            ProcessEntry { pid: 100, ppid: 1 },
            ProcessEntry {
                pid: 200,
                ppid: 100,
            },
            ProcessEntry {
                pid: 201,
                ppid: 100,
            },
            ProcessEntry {
                pid: 202,
                ppid: 100,
            },
        ])
    });
    let mut tracker = ClaudeLiveSessionTracker::new(ClaudeLiveSessionTrackerOptions {
        sessions_dir: Some(fx.sessions_dir.clone()),
        claude_projects_root: Some(fx.projects_root.clone()),
        list_processes: Some(lister),
        now: Some(Arc::new(move || now_by_clock.load(Ordering::Relaxed))),
        process_cache_ms: Some(5_000),
    });
    assert_eq!(tracker.follow(&pane), None);
    write_pid_file(
        &fx.sessions_dir,
        201,
        json!({ "sessionId": "new-but-unbound" }),
    );
    assert_eq!(tracker.follow(&pane), None);
    assert_eq!(listed.load(Ordering::Relaxed), 1);
    now.store(15_000, Ordering::Relaxed);
    write_pid_file(
        &fx.sessions_dir,
        202,
        json!({ "sessionId": "another-new-but-unbound" }),
    );
    assert_eq!(tracker.follow(&pane), None);
    assert_eq!(listed.load(Ordering::Relaxed), 2);
}

#[test]
fn transcripts_and_sessions_failed_process_listing_is_retried_for_unseen_pid() {
    let fx = Fixture::new();
    write_pid_file(&fx.sessions_dir, 200, json!({ "sessionId": "not-bound" }));
    let listed = Arc::new(AtomicUsize::new(0));
    let listed_by_provider = Arc::clone(&listed);
    let lister: Arc<ProcessListProvider> = Arc::new(move || {
        listed_by_provider.fetch_add(1, Ordering::Relaxed);
        Err(io::Error::other("cim unavailable"))
    });
    let mut tracker = tracker(&fx, lister);
    assert_eq!(tracker.follow(&pane()), None);
    assert_eq!(tracker.follow(&pane()), None);
    assert_eq!(listed.load(Ordering::Relaxed), 2);
}

#[test]
fn transcripts_and_sessions_cwd_fallback_binds_single_unclaimed_recent_session() {
    let fx = Fixture::new();
    let live = "ffffffff-5555-4555-8555-555555555555";
    write_pid_file(
        &fx.sessions_dir,
        700,
        json!({ "sessionId": live, "startedAt": Utc::now().timestamp_millis() }),
    );
    write_transcript(&fx.projects_root, r"D:\repo", live);
    let mut tracker = tracker(&fx, tree(vec![ProcessEntry { pid: 100, ppid: 1 }]));
    assert_eq!(tracker.follow(&pane()).as_deref(), Some(live));
}

#[test]
fn transcripts_and_sessions_cwd_fallback_tolerates_case_separator_and_trailing_slash() {
    let fx = Fixture::new();
    let live = "10101010-6666-4666-8666-666666666666";
    write_pid_file(
        &fx.sessions_dir,
        700,
        json!({ "sessionId": live, "cwd": "d:/REPO\\" }),
    );
    // Claude munges its own pid-file cwd, retaining its original case.
    write_transcript(&fx.projects_root, "d:\\REPO", live);
    let mut tracker = tracker(&fx, tree(vec![ProcessEntry { pid: 100, ppid: 1 }]));
    assert_eq!(tracker.follow(&pane()).as_deref(), Some(live));
}

#[test]
fn transcripts_and_sessions_cwd_fallback_fails_soft_on_ambiguity_and_ignores_sidecars() {
    let fx = Fixture::new();
    write_pid_file(
        &fx.sessions_dir,
        700,
        json!({ "sessionId": "20202020-7777-4777-8777-777777777777" }),
    );
    write_pid_file(
        &fx.sessions_dir,
        701,
        json!({ "sessionId": "30303030-8888-4888-8888-888888888888" }),
    );
    fs::write(fx.sessions_dir.join("700.abcdef.key"), "{}").expect("write key sidecar");
    let mut tracker = tracker(&fx, tree(vec![ProcessEntry { pid: 100, ppid: 1 }]));
    assert_eq!(tracker.follow(&pane()), None);
}

#[test]
fn transcripts_and_sessions_cwd_fallback_ignores_old_session() {
    let fx = Fixture::new();
    let pane = pane();
    let started_at = DateTime::parse_from_rfc3339(&pane.started_at)
        .expect("pane timestamp")
        .timestamp_millis();
    let stale = "40404040-9999-4999-8999-999999999999";
    write_pid_file(
        &fx.sessions_dir,
        700,
        json!({ "sessionId": stale, "startedAt": started_at - 10 * 60_000 }),
    );
    write_transcript(&fx.projects_root, &pane.cwd, stale);
    let mut tracker = tracker(&fx, tree(vec![ProcessEntry { pid: 100, ppid: 1 }]));
    assert_eq!(tracker.follow(&pane), None);
}

#[test]
fn transcripts_and_sessions_cwd_fallback_accepts_session_within_start_slack() {
    let fx = Fixture::new();
    let pane = pane();
    let started_at = DateTime::parse_from_rfc3339(&pane.started_at)
        .expect("pane timestamp")
        .timestamp_millis();
    let live = "41414141-9999-4999-8999-999999999999";
    write_pid_file(
        &fx.sessions_dir,
        700,
        json!({ "sessionId": live, "startedAt": started_at - 59_000 }),
    );
    write_transcript(&fx.projects_root, &pane.cwd, live);
    let mut tracker = tracker(&fx, tree(vec![ProcessEntry { pid: 100, ppid: 1 }]));
    assert_eq!(tracker.follow(&pane).as_deref(), Some(live));
}

#[test]
fn transcripts_and_sessions_cwd_fallback_ignores_other_cwd_and_reserved_session() {
    let fx = Fixture::new();
    let reserved = "60606060-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    write_pid_file(
        &fx.sessions_dir,
        700,
        json!({ "sessionId": "50505050-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "cwd": r"D:\other" }),
    );
    write_pid_file(&fx.sessions_dir, 701, json!({ "sessionId": reserved }));
    write_transcript(&fx.projects_root, r"D:\repo", reserved);
    let mut tracker = tracker(&fx, tree(vec![ProcessEntry { pid: 100, ppid: 1 }]));
    let pane = LiveSessionPane {
        reserved_session_ids: vec![reserved.to_owned()],
        ..pane()
    };
    assert_eq!(tracker.follow(&pane), None);
}

#[test]
fn transcripts_and_sessions_process_listing_failure_uses_cwd_fallback() {
    let fx = Fixture::new();
    let live = "70707070-cccc-4ccc-8ccc-cccccccccccc";
    write_pid_file(&fx.sessions_dir, 700, json!({ "sessionId": live }));
    write_transcript(&fx.projects_root, r"D:\repo", live);
    let mut tracker = tracker(&fx, Arc::new(|| Err(io::Error::other("cim unavailable"))));
    assert_eq!(tracker.follow(&pane()).as_deref(), Some(live));
}

#[test]
fn transcripts_and_sessions_cwd_fallback_rejects_invalid_pane_timestamp() {
    let fx = Fixture::new();
    let live = "71717171-cccc-4ccc-8ccc-cccccccccccc";
    write_pid_file(&fx.sessions_dir, 700, json!({ "sessionId": live }));
    write_transcript(&fx.projects_root, r"D:\repo", live);
    let mut tracker = tracker(&fx, tree(Vec::new()));
    let pane = LiveSessionPane {
        started_at: "not-a-date".to_owned(),
        ..pane()
    };
    assert_eq!(tracker.follow(&pane), None);
}

#[test]
fn transcripts_and_sessions_cwd_fallback_deduplicates_same_session_across_pid_files() {
    let fx = Fixture::new();
    let live = "72727272-cccc-4ccc-8ccc-cccccccccccc";
    write_pid_file(&fx.sessions_dir, 700, json!({ "sessionId": live }));
    write_pid_file(&fx.sessions_dir, 701, json!({ "sessionId": live }));
    write_transcript(&fx.projects_root, r"D:\repo", live);
    let mut tracker = tracker(&fx, tree(Vec::new()));
    assert_eq!(tracker.follow(&pane()).as_deref(), Some(live));
}

#[test]
fn transcripts_and_sessions_cwd_fallback_rejects_payload_pid_mismatch() {
    let fx = Fixture::new();
    let live = "73737373-cccc-4ccc-8ccc-cccccccccccc";
    write_pid_file(
        &fx.sessions_dir,
        700,
        json!({ "pid": 701, "sessionId": live }),
    );
    write_transcript(&fx.projects_root, r"D:\repo", live);
    let mut tracker = tracker(&fx, tree(Vec::new()));
    assert_eq!(tracker.follow(&pane()), None);
}

#[test]
fn transcripts_and_sessions_malformed_pid_files_are_ignored() {
    assert!(parse_session_file("not json").is_none());
    assert!(parse_session_file("null").is_none());
    assert!(parse_session_file(r#"{"pid":200,"sessionId":""}"#).is_none());
    assert!(parse_session_file(r#"{"pid":0,"sessionId":"live"}"#).is_none());
    assert!(parse_session_file(r#"{"pid":200.5,"sessionId":"live"}"#).is_none());
    assert!(parse_session_file(r#"{"pid":"200","sessionId":"live"}"#).is_none());
    assert_eq!(parse_pid_filename("200.json"), Some(200));
    assert_eq!(parse_pid_filename("200.abcdef.key"), None);
    assert_eq!(parse_pid_filename("２００.json"), None);
    assert_eq!(parse_pid_filename(".json"), None);
}

#[test]
fn transcripts_and_sessions_session_file_defaults_optional_metadata() {
    let parsed = parse_session_file(r#"{"pid":200,"sessionId":"live","cwd":null}"#)
        .expect("valid required fields");
    assert_eq!(parsed.cwd, "");
    assert_eq!(parsed.started_at, 0);
    assert_eq!(parsed.updated_at, 0);
}

#[test]
fn transcripts_and_sessions_ancestry_walk_terminates_on_cycle_and_still_matches_shell() {
    let fx = Fixture::new();
    let live = "74747474-cccc-4ccc-8ccc-cccccccccccc";
    write_pid_file(&fx.sessions_dir, 200, json!({ "sessionId": live }));
    write_transcript(&fx.projects_root, r"D:\repo", live);
    let mut tracker = tracker(
        &fx,
        tree(vec![
            ProcessEntry {
                pid: 200,
                ppid: 300,
            },
            ProcessEntry {
                pid: 300,
                ppid: 100,
            },
            ProcessEntry {
                pid: 100,
                ppid: 200,
            },
        ]),
    );
    assert_eq!(tracker.follow(&pane()).as_deref(), Some(live));
}

#[test]
fn transcripts_and_sessions_multiple_tree_candidates_prefer_cwd_then_recent_activity() {
    let fx = Fixture::new();
    let older = "_older".to_owned();
    let newest = "_newest".to_owned();
    write_pid_file(
        &fx.sessions_dir,
        200,
        json!({ "sessionId": "other-cwd", "cwd": r"D:\other", "updatedAt": 50_000 }),
    );
    write_pid_file(
        &fx.sessions_dir,
        201,
        json!({ "sessionId": older.clone(), "updatedAt": 10_000 }),
    );
    write_pid_file(
        &fx.sessions_dir,
        202,
        json!({ "sessionId": newest.clone(), "updatedAt": 20_000 }),
    );
    write_transcript(&fx.projects_root, r"D:\repo", &newest);
    let mut tracker = tracker(
        &fx,
        tree(vec![
            ProcessEntry { pid: 100, ppid: 1 },
            ProcessEntry {
                pid: 200,
                ppid: 100,
            },
            ProcessEntry {
                pid: 201,
                ppid: 100,
            },
            ProcessEntry {
                pid: 202,
                ppid: 100,
            },
        ]),
    );
    assert_eq!(tracker.follow(&pane()).as_deref(), Some(newest.as_str()));
}

#[test]
fn transcripts_and_sessions_tree_candidate_with_empty_cwd_uses_pane_transcript_directory() {
    let fx = Fixture::new();
    let live = "75757575-cccc-4ccc-8ccc-cccccccccccc";
    write_pid_file(
        &fx.sessions_dir,
        200,
        json!({ "sessionId": live, "cwd": Value::Null }),
    );
    write_transcript(&fx.projects_root, r"D:\repo", live);
    let mut tracker = tracker(
        &fx,
        tree(vec![
            ProcessEntry { pid: 100, ppid: 1 },
            ProcessEntry {
                pid: 200,
                ppid: 100,
            },
        ]),
    );
    assert_eq!(tracker.follow(&pane()).as_deref(), Some(live));
}

#[test]
fn transcripts_and_sessions_noncanonical_pid_filename_does_not_pass_validation() {
    let fx = Fixture::new();
    let live = "76767676-cccc-4ccc-8ccc-cccccccccccc";
    write_pid_file(&fx.sessions_dir, 700, json!({ "sessionId": live }));
    fs::rename(
        fx.sessions_dir.join("700.json"),
        fx.sessions_dir.join("0700.json"),
    )
    .expect("rename to padded pid filename");
    write_transcript(&fx.projects_root, r"D:\repo", live);
    let mut tracker = tracker(&fx, tree(Vec::new()));
    assert_eq!(tracker.follow(&pane()), None);
}

#[test]
fn transcripts_and_sessions_ps_parser_accepts_columns_and_ignores_malformed_lines() {
    let rows = parse_ps_processes("  100 1\n200   100\ninvalid\n300\n400 -1\n")
        .expect("ps parse cannot fail");
    assert_eq!(
        rows,
        vec![
            ProcessEntry { pid: 100, ppid: 1 },
            ProcessEntry {
                pid: 200,
                ppid: 100
            }
        ]
    );
}

#[test]
fn transcripts_and_sessions_windows_parser_accepts_single_row_array_and_empty_output() {
    let single = parse_windows_processes(r#"{"ProcessId":200,"ParentProcessId":100}"#)
        .expect("single CIM row");
    assert_eq!(
        single,
        vec![ProcessEntry {
            pid: 200,
            ppid: 100
        }]
    );
    let rows = parse_windows_processes(
        r#"[{"ProcessId":100,"ParentProcessId":0},{"ProcessId":0,"ParentProcessId":1},null]"#,
    )
    .expect("CIM row array");
    assert_eq!(rows, vec![ProcessEntry { pid: 100, ppid: 0 }]);
    assert!(
        parse_windows_processes("  \n")
            .expect("empty CIM output")
            .is_empty()
    );
    assert!(parse_windows_processes("not json").is_err());
}

#[cfg(not(windows))]
#[test]
fn transcripts_and_sessions_production_ps_lists_current_process() {
    let rows = list_system_processes().expect("real ps process listing");
    let current_pid = i64::from(std::process::id());
    assert!(rows.iter().any(|entry| entry.pid == current_pid));
}

#[test]
fn transcripts_and_sessions_public_dtos_use_typescript_camel_case() {
    let expected = pane();
    let encoded = serde_json::to_value(&expected).expect("serialize pane");
    assert!(encoded.get("terminalId").is_some());
    assert!(encoded.get("shellPid").is_some());
    assert!(encoded.get("startedAt").is_some());
    assert!(encoded.get("nativeSessionId").is_some());
    assert!(encoded.get("reservedSessionIds").is_some());
    assert!(encoded.get("shell_pid").is_none());
    let decoded: LiveSessionPane = serde_json::from_value(encoded).expect("deserialize pane");
    assert_eq!(decoded, expected);
}
