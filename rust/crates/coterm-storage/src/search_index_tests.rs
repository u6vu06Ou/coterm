use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use coterm_contracts::dto::{
    CreateConversationInput, CreateProjectInput, EventType, GlobalSearchInput, GlobalSearchKind,
};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use crate::{AppendEventInput, AppendTerminalEventInput, Repository, TerminalEventType};

struct Fixture {
    _directory: TempDir,
    repository: Repository,
    project: coterm_contracts::dto::Project,
    conversation: coterm_contracts::dto::Conversation,
    turn_id: String,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let directory = tempfile::tempdir().expect("search tempdir");
        let path = directory.path().join("state.sqlite");
        let mut repository = Repository::open(path).expect("open repository");
        let project = repository
            .create_project(CreateProjectInput {
                name: name.to_owned(),
                workspace_path: directory.path().display().to_string(),
            })
            .expect("create project");
        let conversation = repository
            .create_conversation(CreateConversationInput {
                project_id: project.id.clone(),
                name: format!("{name} conversation"),
                provider: "claude-official".to_owned(),
            })
            .expect("create conversation");
        let turn_id = repository
            .start_turn(&conversation.id, None, None)
            .expect("start turn");
        Self {
            _directory: directory,
            repository,
            project,
            conversation,
            turn_id,
        }
    }

    fn append(&mut self, summary: &str) -> String {
        self.repository
            .append_event(AppendEventInput {
                conversation_id: self.conversation.id.clone(),
                turn_id: self.turn_id.clone(),
                provider_session_id: None,
                turn_group_id: None,
                event_type: EventType::AssistantProgress,
                summary: summary.to_owned(),
                payload: Map::new(),
            })
            .expect("append event")
            .id
    }

    fn search(&self, query: &str) -> Vec<coterm_contracts::dto::GlobalSearchResult> {
        self.repository.search(GlobalSearchInput {
            query: query.to_owned(),
            limit: 100,
        })
    }
}

fn wait_until_ready(repository: &Repository) {
    repository.request_search_index_sync();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let status = repository.search_index_status();
        if !status.syncing && !status.dirty {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "search index did not become ready: {:?}",
        repository.search_index_status()
    );
}

#[test]
fn search_index_is_lazy_and_queries_the_last_completed_snapshot() {
    let fixture = Fixture::new("背景索引");
    assert_eq!(
        fixture.repository.search_index_status(),
        crate::SearchIndexStatus {
            syncing: false,
            dirty: true,
        }
    );
    assert!(fixture.search("背景索引").is_empty());
    wait_until_ready(&fixture.repository);
    let project_path = PathBuf::from(format!(
        "{}.search-index.sqlite",
        fixture.repository.database().path().display()
    ));
    assert!(project_path.exists());
    // The project and its conversation both match; FTS rank ties have no
    // platform-independent order, so this lifecycle test must not require one.
    assert!(
        fixture
            .search("背景索引")
            .iter()
            .any(|hit| hit.id == fixture.project.id)
    );
    assert!(fixture.search("   ").is_empty());
}

#[test]
fn search_index_finds_oldest_event_and_supports_cjk_and_short_term_and() {
    let mut fixture = Fixture::new("搜尋相容");
    let oldest = fixture.append("seed-甲乙丙 marker in the oldest event");
    let both = fixture.append("台北市 Weather 天氣預報 良好");
    let only_first = fixture.append("台北市 只有這個");
    let only_second = fixture.append("天氣預報 只有這個");
    for index in 0..2_100 {
        fixture.append(&format!("routine event {index}"));
    }
    let count = fixture
        .repository
        .database()
        .connection()
        .query_row("SELECT COUNT(*) FROM events", [], |row| {
            row.get::<_, i64>(0)
        })
        .expect("event count");
    assert!(count > 2_000);

    wait_until_ready(&fixture.repository);
    assert_eq!(fixture.search("seed-甲乙丙")[0].id, oldest);
    assert_eq!(fixture.search("台北市 weather")[0].id, both);
    assert_eq!(fixture.search("北市 天氣預報")[0].id, both);
    assert!(
        !fixture
            .search("北市 天氣預報")
            .iter()
            .any(|hit| { hit.id == only_first || hit.id == only_second })
    );
}

#[test]
fn search_index_covers_every_ledger_source_and_filters_stale_entities() {
    let mut fixture = Fixture::new("全來源");
    let event = fixture.append("unique-event-token");
    fixture.repository.database().connection().execute(
        "INSERT INTO handoffs(id, conversation_id, source_profile, target_profile, packet_json, created_at)
         VALUES ('handoff-search', ?1, 'claude-local-main', 'codex-local-main',
                 '{\"title\":\"交接 rabbit-hole 計畫\"}', '2026-11-19T00:00:00.000Z')",
        [&fixture.conversation.id],
    ).expect("insert handoff");
    let attachment = fixture
        .repository
        .add_attachment(
            &fixture.conversation.id,
            "週報-quarterly.txt",
            "text/plain",
            "/tmp/週報-quarterly.txt",
            10,
        )
        .expect("attachment");
    let terminal = fixture
        .repository
        .append_terminal_event(AppendTerminalEventInput {
            project_id: fixture.project.id.clone(),
            terminal_id: "terminal-search".to_owned(),
            event_type: TerminalEventType::Output,
            summary: "編譯 finished successfully".to_owned(),
            payload: Map::new(),
        })
        .expect("terminal event");
    fixture.repository.mark_search_index_dirty();
    wait_until_ready(&fixture.repository);

    assert_eq!(fixture.search("unique-event-token")[0].id, event);
    assert_eq!(
        fixture.search("rabbit-hole")[0].kind,
        GlobalSearchKind::Handoff
    );
    assert!(
        fixture
            .search("quarterly")
            .iter()
            .any(|hit| hit.id == attachment.id)
    );
    assert_eq!(fixture.search("編譯 finished")[0].id, terminal.id);

    let serialized = serde_json::to_value(&fixture.search("quarterly")[0]).expect("result JSON");
    assert_eq!(serialized["kind"], "artifact");
    assert_eq!(serialized["projectId"], fixture.project.id);
    assert_eq!(serialized["nativeSessionId"], Value::Null);

    fixture
        .repository
        .set_project_archived(&fixture.project.id, true)
        .expect("archive project");
    // The old sidecar row may remain, but read-time ledger validation hides it.
    assert!(fixture.search("全來源").is_empty());
}

#[test]
fn search_index_settings_switch_retires_and_revives_sync() {
    let mut fixture = Fixture::new("search-switch-off");
    fixture
        .repository
        .set_settings(json!({ "searchIndexEnabled": false }), Ok)
        .expect("disable search");
    fixture.repository.request_search_index_sync();
    assert_eq!(
        fixture.repository.search_index_status(),
        crate::SearchIndexStatus {
            syncing: false,
            dirty: false,
        }
    );
    assert!(fixture.search("search-switch-off").is_empty());

    fixture
        .repository
        .set_settings(json!({ "searchIndexEnabled": true }), Ok)
        .expect("enable search");
    wait_until_ready(&fixture.repository);
    assert!(
        fixture
            .search("search-switch-off")
            .iter()
            .any(|hit| hit.id == fixture.project.id)
    );
}

#[test]
fn search_index_mutation_during_rebuild_is_not_lost() {
    let mut fixture = Fixture::new("concurrent-generation");
    let baseline = fixture.append("baseline-before-rebuild");
    wait_until_ready(&fixture.repository);
    assert_eq!(fixture.search("baseline-before-rebuild")[0].id, baseline);

    for index in 0..2_500 {
        fixture.append(&format!("background payload row {index}"));
    }
    fixture.repository.request_search_index_sync();
    let latest = fixture.append("latest-write-during-generation");
    let query_started = Instant::now();
    let _old_snapshot = fixture.search("baseline-before-rebuild");
    assert!(
        query_started.elapsed() < Duration::from_secs(1),
        "a foreground query must not wait for the full rebuild"
    );
    wait_until_ready(&fixture.repository);
    assert_eq!(
        fixture.search("latest-write-during-generation")[0].id,
        latest
    );
}

#[test]
fn search_index_recovers_malformed_sidecar_without_touching_ledger() {
    let directory = tempfile::tempdir().expect("search tempdir");
    let path = directory.path().join("state.sqlite");
    let index_path = PathBuf::from(format!("{}.search-index.sqlite", path.display()));
    let project_id;
    {
        let mut repository = Repository::open(&path).expect("open repository");
        let project = repository
            .create_project(CreateProjectInput {
                name: "recoverable-project".to_owned(),
                workspace_path: directory.path().display().to_string(),
            })
            .expect("project");
        project_id = project.id;
        wait_until_ready(&repository);
        assert!(index_path.exists());
    }
    fs::write(&index_path, b"not a SQLite database").expect("corrupt sidecar");

    let repository = Repository::open(&path).expect("reopen canonical ledger");
    wait_until_ready(&repository);
    let hits = repository.search(GlobalSearchInput {
        query: "recoverable-project".to_owned(),
        limit: 20,
    });
    assert_eq!(hits[0].id, project_id);
    assert_eq!(
        repository
            .list_projects()
            .expect("canonical projects")
            .len(),
        1,
        "sidecar recovery must not delete ledger data"
    );
}

#[test]
fn search_index_close_stops_worker_and_future_requests() {
    let fixture = Fixture::new("close-search");
    wait_until_ready(&fixture.repository);
    fixture.repository.close_search_index();
    fixture.repository.mark_search_index_dirty();
    fixture.repository.request_search_index_sync();
    assert_eq!(
        fixture.repository.search_index_status(),
        crate::SearchIndexStatus {
            syncing: false,
            dirty: false,
        }
    );
    assert!(
        fixture
            .search("close-search")
            .iter()
            .any(|hit| hit.id == fixture.project.id)
    );
}
