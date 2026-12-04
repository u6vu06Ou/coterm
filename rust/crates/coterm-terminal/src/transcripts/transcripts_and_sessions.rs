use std::fs::{self, OpenOptions};
use std::io::Write;
use std::time::{Duration, SystemTime};

use chrono::DateTime;
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::session_files::{
    SessionBinding, SessionStatus, TerminalSessionDescriptor, TerminalSessionFileResolver,
    munge_claude_cwd, read_codex_session_meta, same_cwd, session_id_from_file,
};

fn roots() -> (TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().expect("tempdir");
    let claude = root.path().join("claude");
    let codex = root.path().join("codex");
    (root, claude, codex)
}

fn write_jsonl(path: &Path, records: &[serde_json::Value]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create transcript parent");
    }
    let body = records
        .iter()
        .map(|record| serde_json::to_string(record).expect("serialize fixture"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(path, format!("{body}\n")).expect("write transcript");
}

fn query(
    cwd: &str,
    started_at: &str,
    native_session_id: Option<&str>,
    agent_profile: &str,
) -> TerminalTranscriptQuery {
    TerminalTranscriptQuery {
        terminal_id: "t1".to_owned(),
        cwd: cwd.to_owned(),
        started_at: started_at.to_owned(),
        native_session_id: native_session_id.map(ToOwned::to_owned),
        agent_profile: Some(agent_profile.to_owned()),
        reserved_session_ids: Vec::new(),
    }
}

#[test]
fn transcripts_and_sessions_claude_filters_noise_and_extracts_main_messages() {
    let injected = [
        "<local-command-stdout>ls output</local-command-stdout>",
        "<command-name>bash</command-name>",
        "<task-notification>done</task-notification>",
        "<teammate-message>done</teammate-message>",
        "Another Claude session sent a message:\n<teammate-message>done</teammate-message>",
        "This session is being continued from a previous conversation",
    ];
    for text in injected {
        assert!(
            parse_claude_transcript_record(
                &json!({
                    "message": {"role": "user", "content": text}
                }),
                0
            )
            .is_none(),
            "injected text should be dropped: {text}"
        );
    }
    for noisy in [
        json!({"isSidechain": true, "message": {"role": "user", "content": "subagent"}}),
        json!({"isMeta": true, "message": {"role": "user", "content": "meta"}}),
        json!({"agentId": "a1", "message": {"role": "user", "content": "agent"}}),
        json!({"toolUseResult": {}, "message": {"role": "user", "content": []}}),
    ] {
        assert!(parse_claude_transcript_record(&noisy, 0).is_none());
    }
    let message = parse_claude_transcript_record(
        &json!({
            "timestamp": "2026-11-19T00:00:00Z",
            "model": "claude-test",
            "message": {
                "role": "assistant",
                "stop_reason": "end_turn",
                "content": [
                    {"type": "tool_use", "input": {"secret": "not exposed"}},
                    {"type": "text", "text": " 第一段 "},
                    {"type": "text", "text": "第二段"}
                ]
            }
        }),
        7,
    )
    .expect("main assistant reply");
    assert_eq!(message.id, "claude-7");
    assert_eq!(message.text, "第一段 \n第二段");
    assert_eq!(message.ends_turn, Some(true));
    assert_eq!(message.provider, SessionProvider::Claude);
    assert!(
        parse_claude_transcript_record(
            &json!({
                "message": {"role": "assistant", "stop_reason": "tool_use", "content": "working"}
            }),
            0
        )
        .expect("working reply")
        .ends_turn
        .is_none()
    );
}

#[test]
fn transcripts_and_sessions_codex_shapes_filter_and_mark_final_answers() {
    for text in [
        "# AGENTS.md instructions\n<INSTRUCTIONS>",
        "# In app browser:\nambient",
        "# Files mentioned by the user:\na.png",
        "<recommended_plugins>x",
        "<goal_context>x",
        "<codex_internal_context>x",
        "<in-app-browser-context>x",
        "<external_codex_apps_open_page>{}",
        "<subagent_notification>x",
        "<task-notification>x",
    ] {
        assert!(parse_codex_transcript_record(&json!({
            "type": "response_item",
            "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}
        }), 0).is_none(), "injected text should be dropped: {text}");
    }
    let user = parse_codex_transcript_record(&json!({
        "type": "response_item",
        "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "幫我修這個 bug"}]}
    }), 0).expect("user text");
    assert_eq!(user.kind, TranscriptMessageKind::Message);
    let summary = parse_codex_transcript_record(
        &json!({
            "type": "event_msg",
            "payload": {"type": "agent_message", "message": " answer ", "phase": "final_answer"}
        }),
        2,
    )
    .expect("final answer");
    assert_eq!(summary.kind, TranscriptMessageKind::TurnSummary);
    assert_eq!(summary.text, "answer");
    assert!(parse_codex_transcript_record(&json!({
        "type": "response_item",
        "payload": {"type": "message", "role": "developer", "content": "secret instructions"}
    }), 0).is_none());
    assert!(
        parse_codex_transcript_record(
            &json!({
                "type": "response_item", "payload": {"type": "function_call", "arguments": "{}"}
            }),
            0
        )
        .is_none()
    );
}

#[test]
fn transcripts_and_sessions_agy_parser_cleans_user_text_and_filters_records() {
    let tagged = parse_agy_transcript_record(
        &json!({
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "created_at": "2026-12-03T01:02:03Z",
            "content": "prefix<USER_REQUEST>\n  修正閱讀模式  \n</USER_REQUEST>suffix"
        }),
        4,
    )
    .expect("tagged user request");
    assert_eq!(tagged.id, "agy-4");
    assert_eq!(tagged.role, TranscriptRole::User);
    assert_eq!(tagged.text, "修正閱讀模式");
    assert_eq!(tagged.timestamp.as_deref(), Some("2026-12-03T01:02:03Z"));
    assert_eq!(tagged.provider, SessionProvider::Agy);
    assert_eq!(tagged.ends_turn, None);

    let cleaned = parse_agy_transcript_record(
        &json!({
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "content": "before<ADDITIONAL_METADATA>secret</ADDITIONAL_METADATA> middle <USER_SETTINGS_CHANGE>settings</USER_SETTINGS_CHANGE><SYSTEM_MESSAGE>system</SYSTEM_MESSAGE>after"
        }),
        5,
    )
    .expect("user text without request tags");
    assert_eq!(cleaned.text, "before middle after");

    for record in [
        json!({"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<SYSTEM_MESSAGE>only metadata</SYSTEM_MESSAGE>"}),
        json!({"source":"MODEL","type":"GENERIC","content":"not a planner response"}),
        json!({"source":"SYSTEM","type":"SYSTEM_MESSAGE","content":"system"}),
        json!({"source":"SYSTEM","type":"CHECKPOINT","content":"checkpoint"}),
        json!({"source":"MODEL","type":"PLANNER_RESPONSE","content":"  ","tool_calls":[{"name":"read"}]}),
        json!({"source":"MODEL","type":"PLANNER_RESPONSE","content":{"text":"non-string"}}),
    ] {
        assert!(
            parse_agy_transcript_record(&record, 0).is_none(),
            "record should be filtered: {record}"
        );
    }
}

#[test]
fn transcripts_and_sessions_agy_parser_marks_only_tool_free_replies_as_turn_ending() {
    let final_reply = parse_agy_transcript_record(
        &json!({
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "created_at": "2026-12-03T01:02:04Z",
            "model": "gemini-3-pro",
            "content": "  已完成。  ",
            "tool_calls": []
        }),
        8,
    )
    .expect("final AGY reply");
    assert_eq!(final_reply.role, TranscriptRole::Assistant);
    assert_eq!(final_reply.kind, TranscriptMessageKind::Message);
    assert_eq!(final_reply.text, "已完成。");
    assert_eq!(final_reply.model.as_deref(), Some("gemini-3-pro"));
    assert_eq!(final_reply.ends_turn, Some(true));

    for tool_calls in [json!([{"name": "read_file"}]), json!("read_file")] {
        let reply = parse_agy_transcript_record(
            &json!({
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "content": "先讀取檔案。",
                "tool_calls": tool_calls
            }),
            9,
        )
        .expect("tool-transition commentary remains visible to folding");
        assert_eq!(reply.ends_turn, None);
    }

    let parser = TranscriptParserRegistry
        .get(SessionProvider::Agy)
        .expect("AGY parser registration");
    assert_eq!(
        parser(
            &json!({"source":"MODEL","type":"PLANNER_RESPONSE","content":"registered"}),
            2,
        )
        .map(|message| message.id)
        .as_deref(),
        Some("agy-2")
    );
}

#[test]
fn transcripts_and_sessions_provider_prefixes_do_not_cross_providers() {
    for profile in ["claude", "claude-official", "claude-local-main"] {
        assert_eq!(provider_for(Some(profile)), SessionProvider::Claude);
    }
    for profile in ["codex", "codex-official", "codex-local-main"] {
        assert_eq!(provider_for(Some(profile)), SessionProvider::Codex);
    }
    for profile in ["agy", "agy-gemini", "agy-claude"] {
        assert_eq!(provider_for(Some(profile)), SessionProvider::Agy);
    }
    for profile in [
        None,
        Some("powershell"),
        Some("claudette"),
        Some("codexical"),
        Some("agylish"),
    ] {
        assert_eq!(provider_for(profile), SessionProvider::Unsupported);
    }
}

#[test]
fn transcripts_and_sessions_cache_appends_split_utf8_and_rebuilds_after_truncation() {
    let root = tempfile::tempdir().expect("tempdir");
    let file = root.path().join("session.jsonl");
    let first = serde_json::to_vec(&json!({"message": {"role": "user", "content": "繁中🙂"}}))
        .expect("serialize");
    fs::write(&file, &first).expect("write partial");
    let mut cache = IncrementalTranscriptCache::default();
    let parser = TranscriptParserRegistry
        .get(SessionProvider::Claude)
        .expect("parser");
    assert!(cache.read(&file, parser).expect("read partial").is_empty());
    let mut append = OpenOptions::new().append(true).open(&file).expect("append");
    append.write_all(b"\n").expect("complete line");
    drop(append);
    let messages = cache.read(&file, parser).expect("read complete");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text, "繁中🙂");

    let second = serde_json::to_vec(&json!({"message": {"role": "assistant", "content": "答覆"}}))
        .expect("serialize");
    let split = second.len() - 4;
    fs::write(&file, &second[..split]).expect("truncate and partial rewrite");
    assert!(
        cache
            .read(&file, parser)
            .expect("read rebuilt partial")
            .is_empty()
    );
    let mut append = OpenOptions::new().append(true).open(&file).expect("append");
    append
        .write_all(&second[split..])
        .expect("finish utf8 record");
    append.write_all(b"\n").expect("finish line");
    drop(append);
    let messages = cache.read(&file, parser).expect("read rebuilt");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text, "答覆");
}

#[test]
fn transcripts_and_sessions_cache_ignores_malformed_lines_and_caps_messages() {
    let root = tempfile::tempdir().expect("tempdir");
    let file = root.path().join("session.jsonl");
    let mut body = b"not-json\n".to_vec();
    for text in ["one", "two", "three"] {
        body.extend(
            serde_json::to_vec(&json!({"message": {"role": "user", "content": text}})).unwrap(),
        );
        body.push(b'\n');
    }
    fs::write(&file, body).expect("write fixture");
    let mut cache = IncrementalTranscriptCache::default();
    let parser = TranscriptParserRegistry
        .get(SessionProvider::Claude)
        .unwrap();
    let messages = cache
        .read_with_limit(&file, parser, 2)
        .expect("read capped");
    assert_eq!(
        messages
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        ["two", "three"]
    );
}

#[test]
fn transcripts_and_sessions_service_reads_claude_by_native_id() {
    let (_root, claude, codex) = roots();
    let cwd = "D:\\repo";
    let id = "11111111-1111-4111-8111-111111111111";
    let file = claude
        .join(munge_claude_cwd(cwd))
        .join(format!("{id}.jsonl"));
    write_jsonl(
        &file,
        &[
            json!({"timestamp": "2026-07-25T00:00:00.000Z", "message": {"role": "user", "content": "hello"}}),
            json!({"timestamp": "2026-07-25T00:00:01.000Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "world"}]}}),
        ],
    );
    let mut service = TerminalTranscriptService::new(claude, codex);
    let transcript = service.get(&query(
        cwd,
        "2026-07-25T00:00:00.000Z",
        Some(id),
        "claude-official",
    ));
    assert_eq!(transcript.status, SessionStatus::Ready);
    assert_eq!(transcript.session_binding, SessionBinding::NativeId);
    assert_eq!(
        transcript
            .messages
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        ["hello", "world"]
    );
}

#[test]
fn transcripts_and_sessions_service_uses_injected_agy_root_and_parser() {
    let (_root, claude, codex) = roots();
    let agy = _root.path().join("custom-agy-root");
    let conversation_id = "conversation-123";
    let file = agy
        .join("brain")
        .join(conversation_id)
        .join(".system_generated/logs/transcript_full.jsonl");
    write_jsonl(
        &file,
        &[
            json!({
                "source":"USER_EXPLICIT",
                "type":"USER_INPUT",
                "content":"<USER_REQUEST> adaptive header </USER_REQUEST>"
            }),
            json!({
                "source":"MODEL",
                "type":"PLANNER_RESPONSE",
                "content":"done"
            }),
        ],
    );
    let mut service = TerminalTranscriptService::new(claude, codex).with_agy_root(agy);
    let transcript = service.get(&query(
        "D:\\repo",
        "2026-12-03T00:00:00Z",
        Some(conversation_id),
        "agy-gemini",
    ));
    assert_eq!(
        transcript.status,
        SessionStatus::Ready,
        "reason: {:?}",
        transcript.reason_code
    );
    assert_eq!(transcript.provider, SessionProvider::Agy);
    assert_eq!(transcript.session_binding, SessionBinding::NativeId);
    assert_eq!(
        transcript
            .messages
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        ["adaptive header", "done"]
    );
    assert_eq!(transcript.messages[1].ends_turn, Some(true));
}

#[test]
fn transcripts_and_sessions_service_reads_codex_and_deduplicates_adjacent_records() {
    let (_root, claude, codex) = roots();
    let started_at = Utc::now().to_rfc3339();
    let cwd = "D:\\repo";
    let file = codex
        .join(Utc::now().format("%Y/%m/%d").to_string())
        .join("rollout-test.jsonl");
    write_jsonl(
        &file,
        &[
            json!({"timestamp": started_at, "type": "session_meta", "payload": {"cwd": cwd, "timestamp": started_at}}),
            json!({"timestamp": started_at, "type": "response_item", "payload": {"type": "message", "role": "developer", "content": "instructions"}}),
            json!({"timestamp": started_at, "type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "question"}]}}),
            json!({"timestamp": started_at, "type": "event_msg", "payload": {"type": "user_message", "message": "question"}}),
            json!({"timestamp": started_at, "type": "event_msg", "payload": {"type": "agent_message", "message": "working", "phase": null}}),
            json!({"timestamp": started_at, "type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "working"}]}}),
            json!({"timestamp": started_at, "type": "event_msg", "payload": {"type": "agent_message", "message": "answer", "phase": "final_answer"}}),
            json!({"timestamp": started_at, "type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "answer"}]}}),
        ],
    );
    let mut service = TerminalTranscriptService::new(claude, codex);
    let transcript = service.get(&query(cwd, &started_at, None, "codex-official"));
    assert_eq!(
        transcript.status,
        SessionStatus::Ready,
        "reason: {:?}",
        transcript.reason_code
    );
    assert_eq!(
        transcript
            .messages
            .iter()
            .map(|message| (message.role, message.kind, message.text.as_str()))
            .collect::<Vec<_>>(),
        [
            (
                TranscriptRole::User,
                TranscriptMessageKind::Message,
                "question"
            ),
            (
                TranscriptRole::Assistant,
                TranscriptMessageKind::Message,
                "working"
            ),
            (
                TranscriptRole::Assistant,
                TranscriptMessageKind::TurnSummary,
                "answer"
            ),
        ]
    );
}

#[test]
fn transcripts_and_sessions_unsupported_empty_and_read_error_are_typed() {
    let (_root, claude, codex) = roots();
    let mut service = TerminalTranscriptService::new(claude, codex);
    let unsupported = service.get(&query("D:\\repo", "not-a-date", None, "powershell"));
    assert_eq!(unsupported.status, SessionStatus::Unsupported);
    assert_eq!(
        unsupported.reason_code.as_deref(),
        Some("provider_not_supported")
    );
}

#[test]
fn transcripts_and_sessions_claude_ambiguous_never_guesses_newest() {
    let (_root, claude, codex) = roots();
    let cwd = "D:\\repo";
    let folder = claude.join(munge_claude_cwd(cwd));
    write_jsonl(&folder.join("one.jsonl"), &[json!({})]);
    write_jsonl(&folder.join("two.jsonl"), &[json!({})]);
    let mut resolver = TerminalSessionFileResolver::new(claude, codex);
    let resolved = resolver.resolve(&TerminalSessionDescriptor {
        terminal_id: "t1".into(),
        cwd: cwd.into(),
        started_at: Utc::now().to_rfc3339(),
        native_session_id: None,
        provider: SessionProvider::Claude,
        reserved_session_ids: vec![],
    });
    assert_eq!(resolved.status, SessionStatus::Ambiguous);
    assert_eq!(
        resolved.reason_code.as_deref(),
        Some("multiple_matching_sessions")
    );
}

#[test]
fn transcripts_and_sessions_claude_subagent_tree_is_not_discovered() {
    let (_root, claude, codex) = roots();
    let cwd = "D:\\repo";
    let id = "22222222-2222-4222-8222-222222222222";
    let folder = claude.join(munge_claude_cwd(cwd));
    write_jsonl(
        &folder.join(id).join("subagents/agent-a.jsonl"),
        &[json!({"isSidechain": true})],
    );
    write_jsonl(
        &folder.join(format!("{id}.jsonl")),
        &[json!({"message": {"role": "user", "content": "main"}})],
    );
    let mut service = TerminalTranscriptService::new(claude, codex);
    assert_eq!(
        service
            .get(&query(
                cwd,
                &Utc::now().to_rfc3339(),
                None,
                "claude-official"
            ))
            .messages
            .len(),
        1
    );
    let mut missing = query(
        cwd,
        &Utc::now().to_rfc3339(),
        Some("agent-a"),
        "claude-official",
    );
    missing.terminal_id = "t2".to_owned();
    let pending = service.get(&missing);
    assert_eq!(pending.status, SessionStatus::Pending);
}

#[test]
fn transcripts_and_sessions_claude_follows_single_unreserved_successor() {
    let (_root, claude, codex) = roots();
    let cwd = "D:\\repo";
    let old = "33333333-3333-4333-8333-333333333333";
    let new = "44444444-4444-4444-8444-444444444444";
    let other = "55555555-5555-4555-8555-555555555555";
    let folder = claude.join(munge_claude_cwd(cwd));
    write_jsonl(
        &folder.join(format!("{old}.jsonl")),
        &[json!({"message": {"role": "user", "content": "before"}})],
    );
    let quiet = SystemTime::now() - Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(folder.join(format!("{old}.jsonl")))
        .unwrap()
        .set_times(fs::FileTimes::new().set_accessed(quiet).set_modified(quiet))
        .unwrap();
    write_jsonl(
        &folder.join(format!("{new}.jsonl")),
        &[json!({"message": {"role": "user", "content": "after"}})],
    );
    write_jsonl(
        &folder.join(format!("{other}.jsonl")),
        &[json!({"message": {"role": "user", "content": "other"}})],
    );
    let mut query = query(
        cwd,
        &(Utc::now() - chrono::Duration::minutes(2)).to_rfc3339(),
        Some(old),
        "claude-official",
    );
    query.reserved_session_ids = vec![other.to_owned()];
    let mut service = TerminalTranscriptService::new(claude, codex);
    let mut rebinds = Vec::new();
    let transcript = service.get_with_rebind(&query, |id| rebinds.push(id.to_owned()));
    assert_eq!(transcript.status, SessionStatus::Ready);
    assert_eq!(transcript.messages[0].text, "after");
    assert_eq!(rebinds, [new]);
}

#[test]
fn transcripts_and_sessions_still_active_anchor_does_not_hop_to_parallel_session() {
    let (_root, claude, codex) = roots();
    let cwd = "D:\\repo";
    let own = "66666666-6666-4666-8666-666666666666";
    let parallel = "77777777-7777-4777-8777-777777777777";
    let folder = claude.join(munge_claude_cwd(cwd));
    write_jsonl(
        &folder.join(format!("{parallel}.jsonl")),
        &[json!({"message": {"role": "user", "content": "other"}})],
    );
    let quiet = SystemTime::now() - Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(folder.join(format!("{parallel}.jsonl")))
        .unwrap()
        .set_times(fs::FileTimes::new().set_accessed(quiet).set_modified(quiet))
        .unwrap();
    write_jsonl(
        &folder.join(format!("{own}.jsonl")),
        &[json!({"message": {"role": "user", "content": "mine"}})],
    );
    let mut service = TerminalTranscriptService::new(claude, codex);
    let transcript = service.get(&query(
        cwd,
        &(Utc::now() - chrono::Duration::minutes(2)).to_rfc3339(),
        Some(own),
        "claude-official",
    ));
    assert_eq!(transcript.messages[0].text, "mine");
}

#[test]
fn transcripts_and_sessions_same_cwd_normalizes_windows_aliases() {
    assert!(same_cwd("d:/Coterm", "D:\\Coterm\\"));
    assert!(same_cwd("D:\\Coterm", "d:/Coterm"));
    assert!(same_cwd("G:\\雲端硬碟\\proj", "C:\\CloudDrive\\proj"));
    assert!(same_cwd("C:\\CloudDrive\\proj", "g:\\雲端硬碟\\proj"));
    assert!(!same_cwd("D:/Coterm", "D:/Other"));
}

#[test]
fn transcripts_and_sessions_session_ids_only_accept_trustworthy_file_names() {
    let id = "01234567-89ab-4def-8123-456789abcdef";
    assert_eq!(
        session_id_from_file(format!("rollout-2026-{id}.jsonl"), SessionProvider::Codex).as_deref(),
        Some(id)
    );
    assert_eq!(
        session_id_from_file("safe_name-1.jsonl", SessionProvider::Claude).as_deref(),
        Some("safe_name-1")
    );
    assert_eq!(
        session_id_from_file("bad space.jsonl", SessionProvider::Claude),
        None
    );
    assert_eq!(
        session_id_from_file("rollout-not-a-uuid.jsonl", SessionProvider::Codex),
        None
    );
}

#[test]
fn transcripts_and_sessions_codex_metadata_uses_payload_start_and_large_head() {
    let root = tempfile::tempdir().expect("tempdir");
    let file = root.path().join("rollout-large.jsonl");
    write_jsonl(
        &file,
        &[
            json!(null),
            json!({"type": "session_meta", "timestamp": "2026-11-19T00:00:01Z", "payload": {"timestamp": "2026-11-19T00:00:00Z", "cwd": "D:\\repo", "base_instructions": "x".repeat(50_000)}}),
        ],
    );
    let metadata = read_codex_session_meta(&file).expect("metadata");
    assert_eq!(metadata.cwd.as_deref(), Some("D:\\repo"));
    assert_eq!(
        metadata.started_at_ms,
        DateTime::parse_from_rfc3339("2026-11-19T00:00:00Z")
            .unwrap()
            .timestamp_millis()
    );
}

fn append_jsonl(path: &Path, records: &[serde_json::Value]) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open transcript for append");
    for record in records {
        writeln!(file, "{}", serde_json::to_string(record).unwrap()).expect("append record");
    }
}

fn turn(index: usize) -> serde_json::Value {
    if index.is_multiple_of(2) {
        json!({"message": {"role": "user", "content": format!("prompt {index}")}})
    } else {
        json!({"message": {"role": "assistant", "content": [{"type": "text", "text": format!("reply {index}")}], "stop_reason": "end_turn"}})
    }
}

fn ids(messages: &[TranscriptMessage]) -> Vec<String> {
    messages.iter().map(|message| message.id.clone()).collect()
}

#[test]
fn transcripts_and_sessions_ids_stay_unique_and_stable_after_the_window_is_full() {
    let root = tempfile::tempdir().expect("tempdir");
    let file = root.path().join("session.jsonl");
    write_jsonl(&file, &(0..4).map(turn).collect::<Vec<_>>());
    let parser = TranscriptParserRegistry
        .get(SessionProvider::Claude)
        .unwrap();
    let mut live = IncrementalTranscriptCache::default();
    live.read_with_limit(&file, parser, 3).expect("first read");
    for index in 4..9 {
        append_jsonl(&file, &[turn(index)]);
        let messages = live.read_with_limit(&file, parser, 3).expect("live read");
        let unique: std::collections::HashSet<_> = ids(&messages).into_iter().collect();
        assert_eq!(
            unique.len(),
            messages.len(),
            "window ids must be unique: {messages:?}"
        );
    }
    let messages = live.read_with_limit(&file, parser, 3).expect("live read");
    assert_eq!(ids(&messages), ["claude-6", "claude-7", "claude-8"]);
    // A fresh reader (app restart) must name the same messages the same way.
    let fresh = IncrementalTranscriptCache::default()
        .read_with_limit(&file, parser, 3)
        .expect("fresh read");
    assert_eq!(fresh, messages);
}

#[test]
fn transcripts_and_sessions_live_session_shows_new_replies_past_the_cap_and_after_a_session_change()
{
    let (_root, claude, codex) = roots();
    let cwd = "D:\\repo";
    let old = "66666666-6666-4666-8666-666666666666";
    let new = "77777777-7777-4777-8777-777777777777";
    let folder = claude.join(munge_claude_cwd(cwd));
    let old_file = folder.join(format!("{old}.jsonl"));
    write_jsonl(&old_file, &[turn(0)]);
    let query = query(
        cwd,
        &(Utc::now() - chrono::Duration::minutes(5)).to_rfc3339(),
        Some(old),
        "claude-official",
    );
    let mut service = TerminalTranscriptService::new(claude, codex);
    assert_eq!(
        service.get(&query).messages.last().unwrap().text,
        "prompt 0"
    );

    // The agent answers: the very next poll shows the reply.
    append_jsonl(&old_file, &[turn(1)]);
    assert_eq!(service.get(&query).messages.last().unwrap().text, "reply 1");

    // A long session: well past the 200-message window, one poll per record.
    for index in 2..260 {
        append_jsonl(&old_file, &[turn(index)]);
        let transcript = service.get(&query);
        let last = transcript.messages.last().unwrap();
        assert_eq!(
            last.text,
            if index % 2 == 0 {
                format!("prompt {index}")
            } else {
                format!("reply {index}")
            }
        );
        let unique: std::collections::HashSet<_> = ids(&transcript.messages).into_iter().collect();
        assert_eq!(
            unique.len(),
            transcript.messages.len(),
            "ids must be unique after {index}"
        );
    }
    let live = service.get(&query).messages;
    assert_eq!(live.len(), 200);
    let restarted = TerminalTranscriptService::new(service_roots_claude(&folder), PathBuf::new())
        .get(&query)
        .messages;
    assert_eq!(
        restarted, live,
        "a restart must show exactly what the live view shows"
    );

    // Claude Code moves on to a new session file (/clear, /resume): the reader
    // follows it and keeps showing new replies.
    let quiet = SystemTime::now() - Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(&old_file)
        .unwrap()
        .set_times(fs::FileTimes::new().set_accessed(quiet).set_modified(quiet))
        .unwrap();
    let new_file = folder.join(format!("{new}.jsonl"));
    write_jsonl(
        &new_file,
        &[json!({"message": {"role": "user", "content": "fresh prompt"}})],
    );
    let mut rebinds = Vec::new();
    let transcript = service.get_with_rebind(&query, |id| rebinds.push(id.to_owned()));
    assert_eq!(transcript.messages.last().unwrap().text, "fresh prompt");
    assert_eq!(rebinds, [new]);
    append_jsonl(
        &new_file,
        &[
            json!({"message": {"role": "assistant", "content": [{"type": "text", "text": "fresh reply"}]}}),
        ],
    );
    let mut rebound_query = query.clone();
    rebound_query.native_session_id = Some(new.to_owned());
    assert_eq!(
        service.get(&rebound_query).messages.last().unwrap().text,
        "fresh reply"
    );
}

fn service_roots_claude(project_folder: &Path) -> PathBuf {
    project_folder
        .parent()
        .expect("claude projects root")
        .to_owned()
}
