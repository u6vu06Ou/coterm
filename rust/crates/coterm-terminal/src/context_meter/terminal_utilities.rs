use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use chrono::Utc;
use coterm_contracts::dto::{ShellProfile, TerminalStatus};
use tempfile::TempDir;

use super::*;

#[derive(Debug, PartialEq)]
struct UsageCall {
    used: u64,
    window: Option<u64>,
    percent: Option<f64>,
    model: Option<String>,
}

#[derive(Default)]
struct FakeStore {
    snapshots: Mutex<Vec<TerminalInfo>>,
    usage: Mutex<Vec<(String, UsageCall)>>,
    titles: Mutex<Vec<(String, Option<String>)>>,
    recaps: Mutex<Vec<(String, Option<String>)>>,
}

impl FakeStore {
    fn with(snapshots: Vec<TerminalInfo>) -> Self {
        Self {
            snapshots: Mutex::new(snapshots),
            ..Self::default()
        }
    }
}

impl ContextTerminalStore for FakeStore {
    fn dashboard_snapshot(&self) -> Vec<TerminalInfo> {
        self.snapshots.lock().expect("snapshots").clone()
    }

    fn set_context_usage(
        &self,
        terminal_id: &str,
        used_tokens: u64,
        window_tokens: Option<u64>,
        percent: Option<f64>,
        model: Option<&str>,
    ) {
        self.usage.lock().expect("usage").push((
            terminal_id.to_owned(),
            UsageCall {
                used: used_tokens,
                window: window_tokens,
                percent,
                model: model.map(str::to_owned),
            },
        ));
    }

    fn set_agent_summary_title(&self, terminal_id: &str, title: Option<&str>) {
        self.titles
            .lock()
            .expect("titles")
            .push((terminal_id.to_owned(), title.map(str::to_owned)));
    }

    fn set_agent_recap(&self, terminal_id: &str, recap: Option<&str>) {
        self.recaps
            .lock()
            .expect("recaps")
            .push((terminal_id.to_owned(), recap.map(str::to_owned)));
    }

    fn set_native_session_id(&self, terminal_id: &str, session_id: &str) {
        if let Some(info) = self
            .snapshots
            .lock()
            .expect("snapshots")
            .iter_mut()
            .find(|info| info.id == terminal_id)
        {
            info.native_session_id = Some(session_id.to_owned());
        }
    }
}

fn terminal(id: &str, profile: &str, native_session_id: Option<&str>) -> TerminalInfo {
    TerminalInfo {
        id: id.to_owned(),
        project_id: "project".to_owned(),
        profile: ShellProfile::Bash,
        title: "work summary".to_owned(),
        cwd: "D:\\repo".to_owned(),
        cols: 100,
        rows: 28,
        status: TerminalStatus::Running,
        started_at: Utc::now().to_rfc3339(),
        closed_at: None,
        last_exit_code: None,
        is_agent: true,
        agent_profile: Some(profile.to_owned()),
        owned_by_agent_api: false,
        pid: 0,
        native_session_id: native_session_id.map(str::to_owned),
        agent_summary_title: None,
        agent_recap: None,
        worktree_id: None,
        context_usage: None,
        label: None,
        agent_handle: None,
    }
}

fn test_options(store: Arc<FakeStore>) -> ContextBatteryOptions {
    let mut options = ContextBatteryOptions::new(store);
    options.interval = Duration::from_secs(60);
    options.codex_sessions_root = PathBuf::from("/definitely/missing/codex");
    options
}

fn write_jsonl(path: &Path, records: &[Value]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("fixture directory");
    }
    let body = records
        .iter()
        .map(|record| serde_json::to_string(record).expect("record"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(path, body).expect("JSONL fixture");
}

fn set_mtime(path: &Path, epoch_ms: i64) {
    let modified = UNIX_EPOCH + Duration::from_millis(epoch_ms.max(0) as u64);
    File::options()
        .write(true)
        .open(path)
        .expect("open for mtime")
        .set_times(fs::FileTimes::new().set_modified(modified))
        .expect("set mtime");
}

#[test]
fn exact_native_resolution_never_falls_back_to_another_session() {
    let dir = TempDir::new().expect("tempdir");
    let cwd = "D:\\Coterm sync";
    let project = dir.path().join(munge_cwd(cwd));
    fs::create_dir_all(&project).expect("project");
    write_jsonl(&project.join("older.jsonl"), &[serde_json::json!({})]);
    assert!(resolve_latest_session_jsonl(cwd, dir.path(), Some("fresh")).is_none());
    let legacy = resolve_latest_session_jsonl(cwd, dir.path(), None).expect("legacy newest");
    assert_eq!(legacy.file, project.join("older.jsonl"));
    assert_eq!(munge_cwd(cwd), "D--Coterm-sync");
}

#[test]
fn claude_context_windows_cover_pinned_models_and_unknowns() {
    assert_eq!(
        claude_context_window(Some("claude-opus-4-8")),
        Some(200_000)
    );
    assert_eq!(
        claude_context_window(Some("claude-sonnet-4-5[1m]")),
        Some(1_000_000)
    );
    assert_eq!(
        claude_context_window(Some("claude-fable-5")),
        Some(1_000_000)
    );
    assert_eq!(
        claude_context_window(Some("upstream-my-qwen")),
        Some(255_000)
    );
    assert_eq!(claude_context_window(Some("gpt-5")), None);
}

#[test]
fn claude_usage_sums_four_buckets_and_skips_sidechains() {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join("session.jsonl");
    write_jsonl(
        &file,
        &[
            serde_json::json!({"isSidechain": true, "message": {"model": "claude-sidechain", "usage": {"input_tokens": 1_000_000}}}),
            serde_json::json!({"message": {"model": "claude-opus-4-8", "usage": {
                "input_tokens": 131,
                "cache_read_input_tokens": 252_666,
                "cache_creation_input_tokens": 258,
                "output_tokens": 535
            }}}),
        ],
    );
    let usage = read_claude_context_usage(&file).expect("usage");
    assert_eq!(usage.used_tokens, 253_590);
    assert_eq!(usage.model.as_deref(), Some("claude-opus-4-8"));
    write_jsonl(
        &file,
        &[serde_json::json!({"message": {"role": "user", "content": "none"}})],
    );
    assert!(read_claude_context_usage(file).is_none());
}

#[test]
fn codex_usage_does_not_double_count_cached_input() {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join("rollout.jsonl");
    write_jsonl(
        &file,
        &[serde_json::json!({"payload": {
            "type": "token_count",
            "info": {
                "last_token_usage": {"input_tokens": 1200, "cached_input_tokens": 800, "output_tokens": 300},
                "model": "gpt-5.4",
                "model_context_window": 200000
            }
        }})],
    );
    let usage = read_codex_context_usage(file).expect("usage");
    assert_eq!(
        usage,
        CodexContextUsage {
            used_tokens: 1500,
            window_tokens: Some(200_000),
            model: Some("gpt-5.4".to_owned()),
        }
    );
}

#[test]
fn agy_usage_sums_token_buckets_and_selects_model_windows() {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join("transcript_full.jsonl");
    write_jsonl(
        &file,
        &[
            serde_json::json!({"type": "PLANNER_RESPONSE", "model": "Gemini 3 Pro", "input_tokens": 1000, "cache_read_tokens": 200, "output_tokens": 30}),
            serde_json::json!({"type": "GENERIC", "input_tokens": 999999}),
        ],
    );
    assert_eq!(
        read_agy_context_usage(&file),
        Some(CodexContextUsage {
            used_tokens: 1230,
            window_tokens: Some(1_000_000),
            model: Some("Gemini 3 Pro".to_owned()),
        })
    );
    write_jsonl(
        &file,
        &[
            serde_json::json!({"type":"PLANNER_RESPONSE", "model":"claude-sonnet", "usage":{"input_tokens":1000, "cache_read_tokens":20, "output_tokens":3}}),
        ],
    );
    assert_eq!(
        read_agy_context_usage(&file)
            .expect("claude usage")
            .used_tokens,
        1023
    );
    assert_eq!(
        read_agy_context_usage(&file)
            .expect("claude usage")
            .window_tokens,
        Some(200_000)
    );
    write_jsonl(
        &file,
        &[
            serde_json::json!({"type":"PLANNER_RESPONSE", "model":"CLAUDE-opus", "input_tokens":200000, "cache_read_tokens":1, "output_tokens":0}),
        ],
    );
    assert_eq!(
        read_agy_context_usage(&file)
            .expect("large Claude usage")
            .window_tokens,
        Some(1_000_000)
    );
    write_jsonl(
        &file,
        &[serde_json::json!({"type":"PLANNER_RESPONSE", "model":"unknown", "input_tokens":1})],
    );
    assert_eq!(
        read_agy_context_usage(&file)
            .expect("unknown model")
            .window_tokens,
        Some(1_000_000)
    );
}

#[test]
fn agy_usage_survives_huge_tool_output_with_sibling_and_expanded_tail_fallbacks() {
    let dir = TempDir::new().expect("tempdir");
    let full = dir.path().join("transcript_full.jsonl");
    let compact = dir.path().join("transcript.jsonl");
    let planner = serde_json::json!({
        "type": "PLANNER_RESPONSE",
        "model": "Gemini 3 Pro",
        "input_tokens": 1000,
        "cache_read_tokens": 200,
        "output_tokens": 30,
    });
    let expected = Some(CodexContextUsage {
        used_tokens: 1230,
        window_tokens: Some(1_000_000),
        model: Some("Gemini 3 Pro".to_owned()),
    });
    write_jsonl(
        &full,
        &[
            planner.clone(),
            serde_json::json!({"type": "GENERIC", "content": "x".repeat(70 * 1024)}),
        ],
    );
    write_jsonl(&compact, &[planner]);
    assert_eq!(
        read_agy_context_usage(&full),
        expected,
        "compact sibling should supply usage hidden behind full-transcript tool output"
    );

    fs::remove_file(compact).expect("remove compact sibling");
    assert_eq!(
        read_agy_context_usage(&full),
        expected,
        "expanded tail should recover usage without a compact sibling"
    );
}

#[test]
fn recap_is_provider_authored_bounded_and_never_ordinary_prose() {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join("session.jsonl");
    write_jsonl(
        &file,
        &[
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "private prompt"}}),
            serde_json::json!({"type": "system", "subtype": "away_summary", "content": "  修正手機 PTY\n表頭契約  "}),
        ],
    );
    assert_eq!(
        read_claude_recap(&file).as_deref(),
        Some("修正手機 PTY 表頭契約")
    );
    write_jsonl(
        &file,
        &[
            serde_json::json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "not recap"}]}}),
        ],
    );
    assert!(read_claude_recap(file).is_none());
}

#[test]
fn codex_thread_title_uses_exact_rollout_or_uuid_and_rejects_placeholders() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("state_5.sqlite");
    let id = "019ff1bb-d798-7331-9de1-60149041e69b";
    let rollout = dir.path().join(format!("rollout-{id}.jsonl"));
    let db = Connection::open(&db_path).expect("DB");
    db.execute("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, cwd TEXT, title TEXT, name TEXT, first_user_message TEXT, preview TEXT)", []).expect("schema");
    db.execute("INSERT INTO threads VALUES (?1, ?2, 'D:\\repo', '請幫我把 Codex 表頭的摘要修好', NULL, ?3, NULL)", params![id, rollout.to_string_lossy(), "請幫我把 Codex 表頭的摘要修好，包含完整 prompt"]).expect("row");
    assert!(read_codex_thread_title(&db_path, &rollout, Some("D:\\repo")).is_none());
    db.execute(
        "UPDATE threads SET title = '修復 Codex 表頭摘要' WHERE id = ?1",
        params![id],
    )
    .expect("title");
    assert_eq!(
        read_codex_thread_title(&db_path, &rollout, None).as_deref(),
        Some("修復 Codex 表頭摘要")
    );
    assert_eq!(
        read_codex_thread_title(
            &db_path,
            dir.path().join("moved").join(format!("rollout-{id}.jsonl")),
            None
        )
        .as_deref(),
        Some("修復 Codex 表頭摘要")
    );
    db.execute(
        "UPDATE threads SET title = 'repo', name = '使用者命名的工作' WHERE id = ?1",
        params![id],
    )
    .expect("name");
    assert_eq!(
        read_codex_thread_title(&db_path, &rollout, Some("D:\\repo")).as_deref(),
        Some("使用者命名的工作")
    );
    drop(db);
    assert_eq!(normalize_codex_thread_title(" \n\t"), None);
    let long =
        normalize_codex_thread_title(&format!("{}\nnext", "a".repeat(120))).expect("bounded");
    assert_eq!(long.chars().count(), 96);
}

#[test]
fn prompt_echo_guard_has_short_title_floor() {
    assert!(is_prompt_echo_title(
        "這是一個至少十六字的 prompt 開頭",
        Some("這是一個至少十六字的 prompt 開頭，後面還有內容"),
        None
    ));
    assert!(!is_prompt_echo_title(
        "short echo",
        Some("short echo but longer"),
        None
    ));
}

#[test]
fn profile_gate_includes_only_trustworthy_windows() {
    let custom = BTreeSet::from(["codex-custom".to_owned()]);
    assert!(is_agy_profile(Some("agy")));
    assert!(is_agy_profile(Some("agy-work")));
    assert!(!is_agy_profile(Some("claude-official")));
    for profile in [
        "claude-official",
        "codex-official",
        "claude-local-long2",
        "codex-local-long2",
        "codex-team",
        "codex-custom",
        "agy",
        "agy-work",
    ] {
        assert!(
            is_context_meter_profile(Some(profile), &custom),
            "{profile}"
        );
    }
    for profile in [
        "claude-local-main",
        "codex-local-main",
        "codex-local-max",
        "codex-local-long",
        "codex-unknown",
    ] {
        assert!(
            !is_context_meter_profile(Some(profile), &custom),
            "{profile}"
        );
    }
}

#[test]
fn monitor_publishes_free_profile_recap_without_battery_and_derivable_header() {
    let dir = TempDir::new().expect("tempdir");
    let cwd = "D:\\repo";
    let project = dir.path().join(munge_cwd(cwd));
    let session = project.join("session.jsonl");
    write_jsonl(
        &session,
        &[
            serde_json::json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": "第一個真正 prompt"}]}}),
            serde_json::json!({"type": "system", "subtype": "away_summary", "content": "recap from provider"}),
            serde_json::json!({"message": {"model": "claude-opus-5", "usage": {"input_tokens": 1000, "output_tokens": 5}}}),
        ],
    );
    let mut info = terminal("pane", "claude-local-main", Some("session"));
    info.title = "Bash".to_owned();
    let store = Arc::new(FakeStore::with(vec![info]));
    let mut options = test_options(Arc::clone(&store));
    options.projects_root = dir.path().to_owned();
    ContextBatteryMonitor::new(options).tick();
    assert_eq!(
        store.recaps.lock().expect("recaps").as_slice(),
        &[("pane".to_owned(), Some("recap from provider".to_owned()))]
    );
    assert_eq!(
        store.titles.lock().expect("titles").as_slice(),
        &[("pane".to_owned(), Some("recap from provider".to_owned()))]
    );
    assert!(store.usage.lock().expect("usage").is_empty());
}

#[test]
fn monitor_learns_claude_million_tier_and_skips_unchanged_file() {
    let dir = TempDir::new().expect("tempdir");
    let project = dir.path().join(munge_cwd("D:\\repo"));
    let session = project.join("session.jsonl");
    write_jsonl(
        &session,
        &[
            serde_json::json!({"message": {"model": "claude-opus-5", "usage": {"input_tokens": 215_557, "output_tokens": 1}}}),
        ],
    );
    let store = Arc::new(FakeStore::with(vec![terminal(
        "pane",
        "claude-official",
        Some("session"),
    )]));
    let mut options = test_options(Arc::clone(&store));
    options.projects_root = dir.path().to_owned();
    options.claude_tier_cache_path = Some(dir.path().join("tiers.json"));
    let monitor = ContextBatteryMonitor::new(options);
    monitor.tick();
    monitor.tick();
    {
        let usage = store.usage.lock().expect("usage");
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].1.window, Some(1_000_000));
        assert!(usage[0].1.percent.expect("percent") < 22.0);
    }
    let cache: Value = serde_json::from_str(
        &fs::read_to_string(dir.path().join("tiers.json")).expect("tier cache"),
    )
    .expect("cache JSON");
    assert_eq!(cache["claude-official"], 1_000_000);
    set_mtime(&session, crate::context_meter::now_ms() + 5_000);
    write_jsonl(
        &session,
        &[
            serde_json::json!({"message": {"model": "claude-opus-5", "usage": {"input_tokens": 100, "output_tokens": 1}}}),
        ],
    );
    set_mtime(&session, crate::context_meter::now_ms() + 10_000);
    monitor.tick();
    assert_eq!(store.usage.lock().expect("usage").len(), 2);
}

#[test]
fn codex_binding_uses_closest_cwd_start_and_fails_closed_when_ambiguous() {
    let dir = TempDir::new().expect("tempdir");
    let started = Utc::now();
    let day = dir.path().join(started.format("%Y/%m/%d").to_string());
    let meta = |offset: i64, cwd: &str| {
        let timestamp = (started + chrono::Duration::milliseconds(offset)).to_rfc3339();
        serde_json::json!({"timestamp": timestamp, "type": "session_meta", "payload": {"cwd": cwd, "timestamp": timestamp}})
    };
    let usage = |input: u64| {
        serde_json::json!({"payload": {"type": "token_count", "info": {
            "last_token_usage": {"input_tokens": input, "output_tokens": 100}, "model_context_window": 200000
        }}})
    };
    write_jsonl(
        &day.join("rollout-right.jsonl"),
        &[meta(2_000, "D:\\repo"), usage(500)],
    );
    write_jsonl(
        &day.join("rollout-other.jsonl"),
        &[meta(1_000, "D:\\other"), usage(999)],
    );
    write_jsonl(
        &day.join("rollout-old.jsonl"),
        &[meta(-30_000, "D:\\repo"), usage(777)],
    );
    let mut info = terminal("codex", "codex-official", None);
    info.started_at = started.to_rfc3339();
    let store = Arc::new(FakeStore::with(vec![info]));
    let mut options = test_options(Arc::clone(&store));
    options.codex_sessions_root = dir.path().to_owned();
    ContextBatteryMonitor::new(options).tick();
    assert_eq!(store.usage.lock().expect("usage")[0].1.used, 600);

    let ambiguous = TempDir::new().expect("ambiguous tempdir");
    let day = ambiguous
        .path()
        .join(started.format("%Y/%m/%d").to_string());
    write_jsonl(
        &day.join("rollout-a.jsonl"),
        &[meta(1_000, "D:\\repo"), usage(111)],
    );
    write_jsonl(
        &day.join("rollout-b.jsonl"),
        &[meta(2_000, "D:\\repo"), usage(222)],
    );
    let store = Arc::new(FakeStore::with(vec![terminal(
        "codex",
        "codex-official",
        None,
    )]));
    let mut options = test_options(Arc::clone(&store));
    options.codex_sessions_root = ambiguous.path().to_owned();
    ContextBatteryMonitor::new(options).tick();
    assert!(store.usage.lock().expect("usage").is_empty());
    assert!(store.titles.lock().expect("titles").is_empty());
}

#[test]
fn codex_native_binding_reads_title_for_unmetered_profile_without_battery() {
    let dir = TempDir::new().expect("tempdir");
    let id = "019ff1bb-d798-7331-9de1-60149041e69b";
    let started = Utc::now();
    let day = dir
        .path()
        .join("sessions")
        .join(started.format("%Y/%m/%d").to_string());
    let rollout = day.join(format!("rollout-2026-08-12T00-00-00-{id}.jsonl"));
    write_jsonl(
        &rollout,
        &[
            serde_json::json!({"payload": {"type": "token_count", "info": {
                "last_token_usage": {"input_tokens": 500, "output_tokens": 100}, "model_context_window": 200000
            }}}),
        ],
    );
    let db_path = dir.path().join("state_5.sqlite");
    let db = Connection::open(&db_path).expect("DB");
    db.execute(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, name TEXT, title TEXT, rollout_path TEXT)",
        [],
    )
    .expect("schema");
    db.execute(
        "INSERT INTO threads VALUES (?1, 'Audit proxy retries', NULL, ?2)",
        params![id, rollout.to_string_lossy()],
    )
    .expect("row");
    drop(db);
    let store = Arc::new(FakeStore::with(vec![terminal(
        "codex",
        "codex-local-main",
        Some(id),
    )]));
    let mut options = test_options(Arc::clone(&store));
    let home = dir.path().to_owned();
    options.codex_profile_homes = Some(Arc::new(move || {
        BTreeMap::from([("codex-local-main".to_owned(), home.clone())])
    }));
    ContextBatteryMonitor::new(options).tick();
    assert!(store.usage.lock().expect("usage").is_empty());
    assert_eq!(
        store.titles.lock().expect("titles").as_slice(),
        &[("codex".to_owned(), Some("Audit proxy retries".to_owned()))]
    );
}

#[test]
fn transcript_reader_uses_strict_shared_parser_and_retains_bounded_tail() {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join("session.jsonl");
    write_jsonl(
        &file,
        &[
            serde_json::json!({"timestamp": "one", "message": {"role": "user", "content": "first"}}),
            serde_json::json!({"message": {"role": "user", "content": [{"type": "tool_result", "content": "noise"}]}}),
            serde_json::json!({"timestamp": "two", "message": {"role": "assistant", "content": [{"type": "text", "text": "second"}]}}),
            serde_json::json!({"isMeta": true, "message": {"role": "user", "content": "<system-reminder>noise</system-reminder>"}}),
            serde_json::json!({"timestamp": "three", "message": {"role": "user", "content": "third"}}),
        ],
    );
    let messages = read_transcript_messages(file, 2);
    assert_eq!(
        messages
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        ["second", "third"]
    );
}

#[test]
fn explicit_codex_home_wins_and_defaults_remain_shared() {
    let defaults = CodexStorage {
        sessions_root: PathBuf::from("shared/sessions"),
        state_db_path: PathBuf::from("shared/state_5.sqlite"),
    };
    let homes = BTreeMap::from([("codex-local-main".to_owned(), PathBuf::from("private"))]);
    let storage = resolve_codex_storage("codex-local-main", &homes, &defaults);
    assert_eq!(storage.sessions_root, PathBuf::from("private/sessions"));
    assert_eq!(
        storage.state_db_path,
        PathBuf::from("private/state_5.sqlite")
    );
    assert_eq!(
        resolve_codex_storage("codex-official", &BTreeMap::new(), &defaults),
        defaults
    );
}

fn create_agy_db(root: &Path, cwd: &str, ids: &[&str]) {
    let db = Connection::open(root.join("conversation_summaries.db")).expect("AGY DB");
    db.execute("CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, workspace_uris TEXT, status TEXT, last_modified_time TEXT, last_user_input_time TEXT, parent_conversation_id TEXT, nesting_depth INTEGER)", []).expect("AGY schema");
    let timestamp = Utc::now().to_rfc3339();
    for id in ids {
        db.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'database title', '<USER_REQUEST>database preview</USER_REQUEST>', ?2, 'CASCADE_RUN_STATUS_RUNNING', ?3, ?3, '', 0)",
            params![id, serde_json::json!([format!("file://{cwd}")]).to_string(), timestamp],
        )
        .expect("AGY row");
    }
}

fn agy_transcript(root: &Path, id: &str) -> PathBuf {
    root.join("brain")
        .join(id)
        .join(".system_generated/logs/transcript_full.jsonl")
}

#[test]
fn agy_title_priority_prefers_database_then_annotation_then_preview() {
    let dir = TempDir::new().expect("tempdir");
    let id = "title-conversation";
    create_agy_db(dir.path(), "D:\\repo", &[id]);
    let transcript = agy_transcript(dir.path(), id);
    write_jsonl(
        &transcript,
        &[
            serde_json::json!({"source":"USER_EXPLICIT", "type":"USER_INPUT", "content":"transcript fallback"}),
        ],
    );
    let annotation = dir.path().join("annotations").join(format!("{id}.pbtxt"));
    fs::create_dir_all(annotation.parent().expect("annotation parent")).expect("annotations");
    fs::write(&annotation, r#"title: "annotation \"quoted\" title \\ok""#).expect("annotation");
    assert_eq!(
        read_agy_summary_title(dir.path(), id, &transcript).as_deref(),
        Some("database title")
    );
    let db = Connection::open(dir.path().join("conversation_summaries.db")).expect("AGY DB");
    db.execute(
        "UPDATE conversation_summaries SET title = 'agy' WHERE conversation_id = ?1",
        params![id],
    )
    .expect("placeholder title");
    drop(db);
    assert_eq!(
        read_agy_summary_title(dir.path(), id, &transcript).as_deref(),
        Some("annotation \"quoted\" title \\ok")
    );
    fs::remove_file(annotation).expect("remove annotation");
    assert_eq!(
        read_agy_summary_title(dir.path(), id, &transcript).as_deref(),
        Some("database preview")
    );
}

#[test]
fn agy_monitor_rebinds_native_id_and_publishes_title_and_usage() {
    let dir = TempDir::new().expect("tempdir");
    let id = "auto-bound-conversation";
    let cwd = dir.path().join("work space");
    fs::create_dir(&cwd).expect("cwd");
    let cwd = cwd.to_string_lossy().replace(' ', "%20");
    create_agy_db(dir.path(), &cwd, &[id]);
    let transcript = agy_transcript(dir.path(), id);
    write_jsonl(
        &transcript,
        &[
            serde_json::json!({"source":"MODEL", "type":"PLANNER_RESPONSE", "content":"working", "model":"gemini-3", "input_tokens":120, "cache_read_tokens":20, "output_tokens":3}),
        ],
    );
    let mut info = terminal("agy-pane", "agy", None);
    info.cwd = cwd.replace("%20", " ");
    info.title = "agy".to_owned();
    let store = Arc::new(FakeStore::with(vec![info]));
    let mut options = test_options(Arc::clone(&store));
    options.agy_root = dir.path().to_owned();
    ContextBatteryMonitor::new(options).tick();
    assert_eq!(
        store.snapshots.lock().expect("snapshots")[0]
            .native_session_id
            .as_deref(),
        Some(id)
    );
    assert_eq!(
        store.titles.lock().expect("titles").as_slice(),
        &[("agy-pane".to_owned(), Some("database title".to_owned()))]
    );
    let usage = store.usage.lock().expect("usage");
    assert_eq!(usage[0].1.used, 143);
    assert_eq!(usage[0].1.window, Some(1_000_000));
}

#[test]
fn agy_monitor_refreshes_title_when_only_summary_wal_mtime_changes() {
    let dir = TempDir::new().expect("tempdir");
    let id = "wal-title-conversation";
    create_agy_db(dir.path(), "D:\\repo", &[id]);
    let db_path = dir.path().join("conversation_summaries.db");
    let transcript = agy_transcript(dir.path(), id);
    write_jsonl(
        &transcript,
        &[serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "model": "gemini-3",
            "input_tokens": 100,
        })],
    );
    set_mtime(&db_path, 10_000);
    let mut info = terminal("agy-pane", "agy", Some(id));
    info.title = "agy".to_owned();
    let store = Arc::new(FakeStore::with(vec![info]));
    let mut options = test_options(Arc::clone(&store));
    options.agy_root = dir.path().to_owned();
    let monitor = ContextBatteryMonitor::new(options);
    monitor.tick();
    assert_eq!(
        store.titles.lock().expect("titles").as_slice(),
        &[("agy-pane".to_owned(), Some("database title".to_owned()))]
    );

    let db = Connection::open(&db_path).expect("AGY DB writer");
    let journal_mode = db
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
        .expect("enable WAL");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    db.execute(
        "UPDATE conversation_summaries SET title = 'title refreshed from WAL' WHERE conversation_id = ?1",
        params![id],
    )
    .expect("write title to WAL");
    set_mtime(&db_path, 10_000);
    let wal_path = db_path.with_file_name("conversation_summaries.db-wal");
    set_mtime(&wal_path, 30_000);
    assert_eq!(
        metadata_modified_ms(&fs::metadata(&db_path).expect("DB")),
        10_000
    );

    monitor.tick();
    assert_eq!(
        store.titles.lock().expect("titles").as_slice(),
        &[
            ("agy-pane".to_owned(), Some("database title".to_owned())),
            (
                "agy-pane".to_owned(),
                Some("title refreshed from WAL".to_owned()),
            ),
        ]
    );
}

#[test]
fn worker_stop_is_idempotent() {
    let store = Arc::new(FakeStore::default());
    let mut options = test_options(store);
    options.interval = Duration::from_millis(5);
    let mut monitor = ContextBatteryMonitor::new(options);
    monitor.start();
    monitor.start();
    monitor.stop();
    monitor.stop();
}
