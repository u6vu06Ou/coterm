use coterm_contracts::dto::{
    PtyState, PtyStateSource, TerminalHandoffLastCommand, TerminalHandoffPacket,
    TerminalHandoffSource, TerminalHandoffState, TerminalHandoffSummarizerProfile,
    TerminalHandoffWorktree,
};
use coterm_storage::{Repository, TerminalHandoffLedgerInput};
use serde_json::json;
use tempfile::TempDir;

fn packet(brief: &str) -> TerminalHandoffPacket {
    TerminalHandoffPacket {
        version: 1,
        source_session_id: "ref-abc123".to_owned(),
        source_profile: Some("claude-local-main".to_owned()),
        target_profile: "codex-local-main".to_owned(),
        project_id: Some("project-def456".to_owned()),
        worktree: TerminalHandoffWorktree {
            branch: Some("work".to_owned()),
            head: Some("abc123".to_owned()),
            diff_stat: None,
            dirty: true,
        },
        brief: brief.to_owned(),
        completed: vec!["done".to_owned()],
        changed_files: vec![],
        verification: vec!["tests passed".to_owned()],
        pending: vec![],
        next_action: "review".to_owned(),
        risks: vec![],
        state: TerminalHandoffState {
            canonical: Some(PtyState::Done),
            authoritative_source: Some(PtyStateSource::Process),
            matched_rule_id: None,
        },
        last_command: Some(TerminalHandoffLastCommand {
            command: "npm test".to_owned(),
            exit_code: Some(0),
            ended_at: "2026-11-21T00:00:00.000Z".to_owned(),
        }),
        source: TerminalHandoffSource::NativeTranscript,
        partial: false,
        created_at: "2026-11-21T00:00:00.000Z".to_owned(),
    }
}

fn input(key: &str, fingerprint: &str, brief: &str) -> TerminalHandoffLedgerInput {
    TerminalHandoffLedgerInput {
        source_session_hash: "source-hash".to_owned(),
        idempotency_hash: key.to_owned(),
        request_fingerprint: fingerprint.to_owned(),
        packet: packet(brief),
        summarizer_profile: TerminalHandoffSummarizerProfile::Deterministic,
        input_bytes: 10,
        packet_bytes: 1,
        token_estimate: 1_200,
    }
}

#[test]
fn terminal_handoffs_defensively_redact_validate_dedupe_and_reopen() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("ledger.sqlite");
    let mut repository = Repository::open(&path).unwrap();
    let saved = repository
        .add_terminal_handoff(input(
            "key-hash",
            "fingerprint-one",
            "done sk-abcdefghijklmnop FOO=ordinary-private-value",
        ))
        .unwrap()
        .unwrap();
    assert!(!saved.packet.brief.contains("sk-abcdefghijklmnop"));
    assert!(!saved.packet.brief.contains("ordinary-private-value"));
    assert_eq!(
        saved.provenance.packet_bytes,
        serde_json::to_vec(&saved.packet).unwrap().len() as u64
    );
    let raw = repository
        .database()
        .connection()
        .query_row("SELECT packet_json FROM terminal_handoffs", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap();
    assert!(!raw.contains("sk-abcdefghijklmnop"));
    assert!(!raw.contains("ordinary-private-value"));

    let duplicate = repository
        .add_terminal_handoff(input("key-hash", "fingerprint-two", "different"))
        .unwrap()
        .unwrap();
    assert_eq!(duplicate.ledger_id, saved.ledger_id);
    assert_eq!(duplicate.request_fingerprint, "fingerprint-one");
    assert_ne!(duplicate.packet.brief, "different");
    drop(repository);

    let repository = Repository::open(&path).unwrap();
    let reopened = repository
        .get_terminal_handoff("source-hash", "key-hash")
        .unwrap()
        .unwrap();
    assert_eq!(reopened.packet, saved.packet);
    assert_eq!(
        reopened.provenance.summarizer_profile,
        TerminalHandoffSummarizerProfile::Deterministic
    );
}

#[test]
fn terminal_handoffs_reject_malformed_or_over_budget_packets_before_writing() {
    let mut repository = Repository::open_in_memory().unwrap();
    let mut malformed = input("bad-key", "fingerprint", "ok");
    malformed.packet.version = 2;
    assert!(repository.add_terminal_handoff(malformed).is_err());
    let mut oversized = input("other-key", "fingerprint", "ok");
    oversized.token_estimate = 2_001;
    assert!(repository.add_terminal_handoff(oversized).is_err());
    let count = repository
        .database()
        .connection()
        .query_row("SELECT COUNT(*) FROM terminal_handoffs", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    let _ = json!({"schema": "strict"});
}
