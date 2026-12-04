use std::fs::{OpenOptions, write};
use std::io::Write;
use std::path::Path;

use serde_json::{Value, json};

use super::*;

fn user_record(text: &str) -> Value {
    json!({
        "type": "user",
        "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
        "timestamp": "2026-11-04T01:00:00.000Z"
    })
}

fn append(file: &Path, bytes: &[u8]) {
    let mut output = OpenOptions::new().append(true).open(file).unwrap();
    output.write_all(bytes).unwrap();
}

#[test]
fn transcripts_and_sessions_strip_claude_recap_suffix() {
    assert_eq!(
        strip_claude_recap_suffix("正在重新打包，跑完會給你下載網址。 (disable recaps in /config)"),
        "正在重新打包，跑完會給你下載網址。"
    );
    assert_eq!(
        strip_claude_recap_suffix("No footer here"),
        "No footer here"
    );
    assert_eq!(
        strip_claude_recap_suffix("  padded recap  "),
        "padded recap"
    );
}

#[test]
fn transcripts_and_sessions_apply_record_collects_all_summary_sources() {
    let mut scan = create_claude_summary_scan();
    apply_claude_summary_record(&user_record("修正 claude-team 表頭摘要"), &mut scan);
    apply_claude_summary_record(
        &json!({
            "type": "system",
            "subtype": "away_summary",
            "content": "正在修表頭。 (disable recaps in /config)"
        }),
        &mut scan,
    );
    apply_claude_summary_record(
        &json!({ "type": "ai-title", "aiTitle": "修表頭摘要" }),
        &mut scan,
    );
    assert_eq!(scan.title.as_deref(), Some("修表頭摘要"));
    assert_eq!(scan.recap.as_deref(), Some("正在修表頭。"));
    assert_eq!(
        scan.last_prompt.as_deref(),
        Some("修正 claude-team 表頭摘要")
    );

    // custom-title (user /rename) supersedes an earlier ai-title.
    apply_claude_summary_record(
        &json!({ "type": "custom-title", "customTitle": "Sidebar 摘要修正" }),
        &mut scan,
    );
    assert_eq!(scan.title.as_deref(), Some("Sidebar 摘要修正"));
}

#[test]
fn transcripts_and_sessions_apply_record_skips_noise_and_keeps_real_slash_instructions() {
    let mut scan = create_claude_summary_scan();
    apply_claude_summary_record(&user_record("真正的第一個 prompt"), &mut scan);
    apply_claude_summary_record(
        &json!({
            "type": "user",
            "toolUseResult": "x",
            "message": { "role": "user", "content": "tool out" }
        }),
        &mut scan,
    );
    apply_claude_summary_record(
        &json!({
            "type": "user",
            "isMeta": true,
            "message": { "role": "user", "content": "[Image: source: C:\\tmp\\1.png]" }
        }),
        &mut scan,
    );
    apply_claude_summary_record(
        &json!({
            "type": "user",
            "isSidechain": true,
            "message": { "role": "user", "content": "subagent chatter" }
        }),
        &mut scan,
    );
    apply_claude_summary_record(
        &user_record("<system-reminder>tools used</system-reminder>"),
        &mut scan,
    );
    apply_claude_summary_record(
        &user_record("<command-name>/review</command-name>"),
        &mut scan,
    );
    apply_claude_summary_record(&user_record("/compact"), &mut scan);
    assert_eq!(scan.last_prompt.as_deref(), Some("真正的第一個 prompt"));

    // Arguments make a slash invocation a real instruction, not bare command noise.
    apply_claude_summary_record(&user_record("/review src/main/terminal"), &mut scan);
    assert_eq!(
        scan.last_prompt.as_deref(),
        Some("/review src/main/terminal")
    );
    apply_claude_summary_record(&user_record("/usr/local/bin 下面的舊版本"), &mut scan);
    assert_eq!(
        scan.last_prompt.as_deref(),
        Some("/usr/local/bin 下面的舊版本")
    );
}

#[test]
fn transcripts_and_sessions_blank_custom_title_clears_rename() {
    let mut scan = create_claude_summary_scan();
    apply_claude_summary_record(
        &json!({ "type": "custom-title", "customTitle": "舊標題" }),
        &mut scan,
    );
    assert_eq!(scan.title.as_deref(), Some("舊標題"));
    apply_claude_summary_record(
        &json!({ "type": "custom-title", "customTitle": "" }),
        &mut scan,
    );
    assert_eq!(scan.title, None);
}

#[test]
fn transcripts_and_sessions_summary_prefers_title_then_recap_then_prompt() {
    assert_eq!(
        claude_session_summary_from_scan(&ClaudeSummaryScanResult {
            title: Some("修表頭摘要".to_owned()),
            recap: Some("正在修表頭。".to_owned()),
            last_prompt: Some("修正 claude-team 表頭摘要".to_owned()),
        })
        .as_deref(),
        Some("修表頭摘要")
    );
    assert_eq!(
        claude_session_summary_from_scan(&ClaudeSummaryScanResult {
            title: None,
            recap: Some("正在修表頭。".to_owned()),
            last_prompt: Some("修正 claude-team 表頭摘要".to_owned()),
        })
        .as_deref(),
        Some("正在修表頭。")
    );
    assert_eq!(
        claude_session_summary_from_scan(&ClaudeSummaryScanResult {
            title: None,
            recap: None,
            last_prompt: Some("修正 claude-team 表頭摘要".to_owned()),
        })
        .as_deref(),
        Some("修正 claude-team 表頭摘要")
    );
    assert_eq!(
        claude_session_summary_from_scan(&ClaudeSummaryScanResult::default()),
        None
    );
}

#[test]
fn transcripts_and_sessions_summary_applies_shared_junk_guards_before_publishing() {
    assert_eq!(
        claude_session_summary_from_scan(&ClaudeSummaryScanResult {
            title: None,
            recap: None,
            last_prompt: Some("──────────────".to_owned()),
        }),
        None
    );
    assert_eq!(
        claude_session_summary_from_scan(&ClaudeSummaryScanResult {
            title: Some("claude".to_owned()),
            recap: Some("Recap survives".to_owned()),
            last_prompt: None,
        })
        .as_deref(),
        Some("Recap survives")
    );
    assert_eq!(
        claude_session_summary_from_scan(&ClaudeSummaryScanResult {
            title: Some("● main".to_owned()),
            recap: Some("69k/1000k (7%)".to_owned()),
            last_prompt: Some("Real prompt survives".to_owned()),
        })
        .as_deref(),
        Some("Real prompt survives")
    );
}

#[test]
fn transcripts_and_sessions_clean_title_ports_marker_and_chrome_guards() {
    assert_eq!(
        clean_session_title("✳ 本地的翻譯 app").as_deref(),
        Some("本地的翻譯 app")
    );
    assert_eq!(clean_session_title("✳ ✳ Fixing").as_deref(), Some("Fixing"));
    assert_eq!(
        clean_session_title("⠂ Fixing the pane header").as_deref(),
        Some("Fixing the pane header")
    );
    for junk in [
        "◐ Claude Code",
        "⚠parallel-guard: agents 2/20",
        "⏵⏵ accept edits on",
        "● main",
        "○ beta-mate",
        "69k/1000k (7%)",
        "Opus 5.5 | .../workspace/3jsfloder | proxy | mode",
        "esc to interrupt",
        "? for shortcuts",
        "────────────",
    ] {
        assert_eq!(clean_session_title(junk), None, "should reject {junk}");
    }
    assert_eq!(
        clean_session_title("● 完成度 80%，剩下收尾").as_deref(),
        Some("完成度 80%，剩下收尾")
    );
    for prose in [
        "權限模式調整與審核流程",
        "Write the keyboard shortcuts doc",
        "Token usage report for October",
        "修 team-guard 擋下 spawn 的誤判",
        "a==b",
        "__init__",
    ] {
        assert_eq!(clean_session_title(prose).as_deref(), Some(prose));
    }
}

#[test]
fn transcripts_and_sessions_agy_launcher_titles_are_placeholders() {
    for placeholder in [
        "agy",
        "AGY",
        "agy.exe",
        "agy.cmd",
        "antigravity",
        "◐ agy.exe",
        "✳ Antigravity",
    ] {
        assert!(
            is_placeholder_session_title(placeholder),
            "should reject {placeholder}"
        );
        assert_eq!(clean_session_title(placeholder), None);
    }
    assert!(!is_placeholder_session_title("agy-team"));
    assert_eq!(
        clean_session_title("修 AGY 閱讀模式").as_deref(),
        Some("修 AGY 閱讀模式")
    );
}

#[test]
fn transcripts_and_sessions_summary_caps_unicode_at_180_chars() {
    let long = "很長的 prompt ".repeat(40);
    let summary = claude_session_summary_from_scan(&ClaudeSummaryScanResult {
        title: None,
        recap: None,
        last_prompt: Some(long.trim().to_owned()),
    })
    .unwrap();
    assert_eq!(summary.chars().count(), 180);
    assert!(summary.ends_with('…'));

    let emoji = "🙂a".repeat(100);
    let summary = claude_session_summary_from_scan(&ClaudeSummaryScanResult {
        last_prompt: Some(emoji),
        ..ClaudeSummaryScanResult::default()
    })
    .unwrap();
    assert_eq!(summary.chars().count(), 180);
    assert_eq!(
        summary
            .chars()
            .filter(|character| *character == '🙂')
            .count(),
        90
    );
}

#[test]
fn transcripts_and_sessions_scanner_stores_at_most_2000_unicode_chars() {
    let mut scan = create_claude_summary_scan();
    apply_claude_summary_record(&user_record(&"🙂".repeat(2_005)), &mut scan);
    let prompt = scan.last_prompt.unwrap();
    assert_eq!(prompt.chars().count(), 2_000);
    assert!(prompt.chars().all(|character| character == '🙂'));
}

#[test]
fn transcripts_and_sessions_scanner_reads_incrementally() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("session.jsonl");
    write(
        &file,
        format!(
            "{}\n",
            serde_json::to_string(&user_record("第一個 prompt")).unwrap()
        ),
    )
    .unwrap();
    let mut scanner = ClaudeSessionSummaryScanner::new();
    scanner.update(&file);
    assert_eq!(
        claude_session_summary_from_scan(&scanner.result).as_deref(),
        Some("第一個 prompt")
    );

    append(
        &file,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&json!({ "type": "ai-title", "aiTitle": "版本摘要修正" }))
                .unwrap(),
            serde_json::to_string(&user_record("第二個 prompt")).unwrap()
        )
        .as_bytes(),
    );
    scanner.update(&file);
    assert_eq!(scanner.result.title.as_deref(), Some("版本摘要修正"));
    assert_eq!(scanner.result.last_prompt.as_deref(), Some("第二個 prompt"));
    assert_eq!(
        claude_session_summary_from_scan(&scanner.result).as_deref(),
        Some("版本摘要修正")
    );
}

#[test]
fn transcripts_and_sessions_scanner_rebinding_restarts_scan() {
    let directory = tempfile::tempdir().unwrap();
    let file_a = directory.path().join("a.jsonl");
    let file_b = directory.path().join("b.jsonl");
    write(
        &file_a,
        format!(
            "{}\n",
            serde_json::to_string(&json!({ "type": "ai-title", "aiTitle": "舊 session" })).unwrap()
        ),
    )
    .unwrap();
    write(
        &file_b,
        format!(
            "{}\n",
            serde_json::to_string(&user_record("新 session 的 prompt")).unwrap()
        ),
    )
    .unwrap();
    let mut scanner = ClaudeSessionSummaryScanner::new();
    scanner.update(&file_a);
    assert_eq!(scanner.result.title.as_deref(), Some("舊 session"));
    scanner.update(&file_b);
    assert_eq!(scanner.result.title, None);
    assert_eq!(
        claude_session_summary_from_scan(&scanner.result).as_deref(),
        Some("新 session 的 prompt")
    );
}

#[test]
fn transcripts_and_sessions_scanner_holds_half_written_trailing_line() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("session.jsonl");
    let line = serde_json::to_string(&json!({
        "type": "ai-title",
        "aiTitle": "Decode 邊界標題"
    }))
    .unwrap();
    write(&file, &line).unwrap();
    let mut scanner = ClaudeSessionSummaryScanner::new();
    scanner.update(&file);
    assert_eq!(scanner.result.title, None);
    append(&file, b"\n");
    scanner.update(&file);
    assert_eq!(scanner.result.title.as_deref(), Some("Decode 邊界標題"));
}

#[test]
fn transcripts_and_sessions_scanner_carries_utf8_across_reads() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("session.jsonl");
    let line = format!(
        "{}\n",
        serde_json::to_string(&json!({ "type": "ai-title", "aiTitle": "完整 🙂 標題" })).unwrap()
    );
    let split = line.find('🙂').unwrap() + 2;
    write(&file, &line.as_bytes()[..split]).unwrap();
    let mut scanner = ClaudeSessionSummaryScanner::new();
    scanner.update(&file);
    assert_eq!(scanner.result.title, None);
    assert_eq!(scanner.utf8_carry.len(), 2);
    append(&file, &line.as_bytes()[split..]);
    scanner.update(&file);
    assert_eq!(scanner.result.title.as_deref(), Some("完整 🙂 標題"));
    assert!(scanner.utf8_carry.is_empty());
    assert!(scanner.partial.is_empty());
}

#[test]
fn transcripts_and_sessions_scanner_truncation_resets_offsets_and_candidates() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("session.jsonl");
    write(
        &file,
        format!(
            "{}\n",
            serde_json::to_string(&json!({
                "type": "ai-title",
                "aiTitle": "This old title makes the original file deliberately long"
            }))
            .unwrap()
        ),
    )
    .unwrap();
    let mut scanner = ClaudeSessionSummaryScanner::new();
    scanner.update(&file);
    assert!(scanner.result.title.is_some());
    write(
        &file,
        b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"n\"}}\n",
    )
    .unwrap();
    assert!(std::fs::metadata(&file).unwrap().len() < scanner.offset);
    scanner.update(&file);
    assert_eq!(scanner.result.title, None);
    assert_eq!(scanner.result.last_prompt.as_deref(), Some("n"));
}

#[test]
fn transcripts_and_sessions_scanner_drops_oversized_unterminated_carry() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("session.jsonl");
    write(&file, "x".repeat(MAX_PARTIAL_CHARS + 1)).unwrap();
    let mut scanner = ClaudeSessionSummaryScanner::new();
    scanner.update(&file);
    assert!(scanner.partial.is_empty());
    append(
        &file,
        b"\n{\"type\":\"ai-title\",\"aiTitle\":\"after cap\"}\n",
    );
    scanner.update(&file);
    assert_eq!(scanner.result.title.as_deref(), Some("after cap"));
    assert!(scanner.partial.is_empty());
}
