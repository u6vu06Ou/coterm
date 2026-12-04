use coterm_security::redact_egress;
use rusqlite::{Connection, TransactionBehavior, params};

use crate::Result;

pub const CURRENT_SCHEMA_VERSION: i64 = 18;

type MigrationRun = fn(&Connection) -> Result<()>;

struct Migration {
    version: i64,
    statements: &'static [&'static str],
    run: Option<MigrationRun>,
}

const fn migration(
    version: i64,
    statements: &'static [&'static str],
    run: Option<MigrationRun>,
) -> Migration {
    Migration {
        version,
        statements,
        run,
    }
}

const AGENTAPI_WORKFLOW_SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS agentapi_workflows (
      id TEXT PRIMARY KEY,
      project_id TEXT NOT NULL,
      task TEXT NOT NULL,
      idempotency_key TEXT NOT NULL UNIQUE,
      branch TEXT,
      base_ref TEXT,
      implementer TEXT NOT NULL CHECK(implementer = 'claude-local-main'),
      reviewer TEXT NOT NULL CHECK(reviewer = 'codex-local-main'),
      state TEXT NOT NULL CHECK(state IN (
        'queued','dispatching_implementation','waiting_implementation',
        'building_review_packet','dispatching_review','waiting_review',
        'changes_requested','ready_for_human_review','needs_human','blocked',
        'failed','canceled'
      )),
      resume_state TEXT,
      review_loop INTEGER NOT NULL DEFAULT 0 CHECK(review_loop BETWEEN 0 AND 3),
      worktree_id TEXT,
      worktree_path TEXT,
      terminal_id TEXT,
      session_id TEXT,
      handoff_id TEXT,
      last_outcome_json TEXT,
      revision INTEGER NOT NULL DEFAULT 0,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      started_at TEXT,
      completed_at TEXT,
      FOREIGN KEY(project_id) REFERENCES projects(id) ON DELETE RESTRICT,
      FOREIGN KEY(worktree_id) REFERENCES worktrees(id) ON DELETE RESTRICT
    )",
    "CREATE INDEX IF NOT EXISTS agentapi_workflows_state
      ON agentapi_workflows(state, updated_at)",
    "CREATE TABLE IF NOT EXISTS agentapi_workflow_steps (
      id TEXT PRIMARY KEY,
      workflow_id TEXT NOT NULL,
      kind TEXT NOT NULL CHECK(kind IN (
        'implementation_dispatch','implementation_wait','handoff',
        'review_dispatch','review_wait','correction_dispatch',
        'correction_running_wait','correction_done_wait'
      )),
      attempt INTEGER NOT NULL CHECK(attempt > 0),
      idempotency_key TEXT NOT NULL UNIQUE,
      status TEXT NOT NULL CHECK(status IN (
        'pending','dispatching','waiting','completed','needs_human','failed','canceled'
      )),
      terminal_id TEXT,
      session_id TEXT,
      handoff_id TEXT,
      outcome_json TEXT,
      revision INTEGER NOT NULL DEFAULT 0,
      created_at TEXT NOT NULL,
      started_at TEXT,
      completed_at TEXT,
      FOREIGN KEY(workflow_id) REFERENCES agentapi_workflows(id) ON DELETE CASCADE
    )",
    "CREATE INDEX IF NOT EXISTS agentapi_steps_workflow
      ON agentapi_workflow_steps(workflow_id, created_at)",
];

static MIGRATIONS: &[Migration] = &[
    migration(
        1,
        &[
            "CREATE TABLE IF NOT EXISTS schema_migrations (
              version INTEGER PRIMARY KEY,
              applied_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS projects (
              id TEXT PRIMARY KEY,
              name TEXT NOT NULL,
              workspace_path TEXT NOT NULL,
              pinned INTEGER NOT NULL DEFAULT 0,
              archived INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS conversations (
              id TEXT PRIMARY KEY,
              project_id TEXT NOT NULL,
              name TEXT NOT NULL,
              active_provider TEXT NOT NULL,
              archived INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL,
              FOREIGN KEY(project_id) REFERENCES projects(id)
            )",
            "CREATE TABLE IF NOT EXISTS provider_sessions (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              profile_id TEXT NOT NULL,
              native_session_id TEXT,
              status TEXT NOT NULL,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL,
              UNIQUE(conversation_id, profile_id),
              FOREIGN KEY(conversation_id) REFERENCES conversations(id)
            )",
            "CREATE TABLE IF NOT EXISTS turns (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              provider_session_id TEXT,
              turn_group_id TEXT,
              status TEXT NOT NULL,
              started_at TEXT NOT NULL,
              completed_at TEXT,
              FOREIGN KEY(conversation_id) REFERENCES conversations(id)
            )",
            "CREATE TABLE IF NOT EXISTS events (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              turn_id TEXT NOT NULL,
              provider_session_id TEXT,
              turn_group_id TEXT,
              type TEXT NOT NULL,
              created_at TEXT NOT NULL,
              sequence INTEGER NOT NULL,
              summary TEXT NOT NULL,
              payload_json TEXT NOT NULL,
              FOREIGN KEY(conversation_id) REFERENCES conversations(id),
              FOREIGN KEY(turn_id) REFERENCES turns(id)
            )",
            "CREATE INDEX IF NOT EXISTS events_conversation_sequence
              ON events(conversation_id, sequence)",
            "CREATE TABLE IF NOT EXISTS attachments (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              name TEXT NOT NULL,
              mime_type TEXT NOT NULL,
              local_path TEXT NOT NULL,
              size INTEGER NOT NULL,
              created_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS handoffs (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              source_profile TEXT NOT NULL,
              target_profile TEXT NOT NULL,
              packet_json TEXT NOT NULL,
              created_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS terminal_workspaces (
              project_id TEXT PRIMARY KEY,
              layout_json TEXT NOT NULL,
              updated_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS terminal_panes (
              id TEXT PRIMARY KEY,
              project_id TEXT NOT NULL,
              profile TEXT NOT NULL,
              title TEXT NOT NULL,
              cwd TEXT NOT NULL,
              cols INTEGER NOT NULL,
              rows INTEGER NOT NULL,
              scrollback TEXT NOT NULL DEFAULT '',
              updated_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS turn_groups (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              type TEXT NOT NULL,
              status TEXT NOT NULL,
              chairman TEXT,
              created_at TEXT NOT NULL,
              completed_at TEXT
            )",
            "CREATE TABLE IF NOT EXISTS turn_group_members (
              id TEXT PRIMARY KEY,
              turn_group_id TEXT NOT NULL,
              profile_id TEXT NOT NULL,
              anonymous_label TEXT NOT NULL,
              status TEXT NOT NULL,
              answer TEXT,
              score REAL,
              elapsed_ms INTEGER,
              FOREIGN KEY(turn_group_id) REFERENCES turn_groups(id)
            )",
            "CREATE TABLE IF NOT EXISTS peer_reviews (
              id TEXT PRIMARY KEY,
              turn_group_id TEXT NOT NULL,
              reviewer_profile_id TEXT NOT NULL,
              rankings_json TEXT NOT NULL,
              created_at TEXT NOT NULL,
              FOREIGN KEY(turn_group_id) REFERENCES turn_groups(id)
            )",
            "CREATE TABLE IF NOT EXISTS chairman_syntheses (
              id TEXT PRIMARY KEY,
              turn_group_id TEXT NOT NULL,
              chairman_profile_id TEXT NOT NULL,
              content TEXT NOT NULL,
              created_at TEXT NOT NULL,
              FOREIGN KEY(turn_group_id) REFERENCES turn_groups(id)
            )",
            "CREATE TABLE IF NOT EXISTS settings (
              key TEXT PRIMARY KEY,
              value_json TEXT NOT NULL,
              updated_at TEXT NOT NULL
            )",
        ],
        None,
    ),
    migration(
        2,
        &["CREATE UNIQUE INDEX IF NOT EXISTS events_conversation_sequence_unique
          ON events(conversation_id, sequence)"],
        None,
    ),
    migration(
        3,
        &["ALTER TABLE terminal_panes ADD COLUMN position INTEGER NOT NULL DEFAULT 0"],
        None,
    ),
    migration(
        4,
        &["ALTER TABLE conversations ADD COLUMN summary_json TEXT"],
        None,
    ),
    migration(
        5,
        &["ALTER TABLE conversations ADD COLUMN claude_model TEXT NOT NULL DEFAULT 'default'"],
        None,
    ),
    migration(
        6,
        &[
            "UPDATE conversations SET active_provider = 'claude-local-main' WHERE active_provider = 'claude-local-deep'",
            "UPDATE provider_sessions SET profile_id = 'claude-local-main' WHERE profile_id = 'claude-local-deep'",
            "UPDATE handoffs SET source_profile = 'claude-local-main' WHERE source_profile = 'claude-local-deep'",
            "UPDATE handoffs SET target_profile = 'claude-local-main' WHERE target_profile = 'claude-local-deep'",
            "UPDATE handoffs SET packet_json = replace(packet_json, 'claude-local-deep', 'claude-local-main')",
            "UPDATE turn_groups SET chairman = 'glm' WHERE chairman = 'deepseek'",
            "UPDATE turn_group_members SET profile_id = 'claude-local-main' WHERE profile_id = 'claude-local-deep'",
            "UPDATE peer_reviews SET reviewer_profile_id = 'claude-local-main' WHERE reviewer_profile_id = 'claude-local-deep'",
            "UPDATE chairman_syntheses SET chairman_profile_id = 'claude-local-main' WHERE chairman_profile_id = 'claude-local-deep'",
            "UPDATE events SET payload_json = replace(payload_json, 'claude-local-deep', 'claude-local-main')",
            "UPDATE settings SET value_json = replace(value_json, 'claude-local-deep', 'claude-local-main')",
        ],
        None,
    ),
    migration(
        7,
        &[
            "ALTER TABLE conversations ADD COLUMN primary_provider TEXT",
            "UPDATE conversations SET primary_provider = active_provider WHERE primary_provider IS NULL",
            "ALTER TABLE conversations ADD COLUMN continued_from_conversation_id TEXT",
            "ALTER TABLE conversations ADD COLUMN handoff_source_conversation_id TEXT",
        ],
        None,
    ),
    migration(
        8,
        &[
            "ALTER TABLE terminal_panes ADD COLUMN started_at TEXT",
            "ALTER TABLE terminal_panes ADD COLUMN closed_at TEXT",
            "ALTER TABLE terminal_panes ADD COLUMN last_exit_code INTEGER",
            "ALTER TABLE terminal_panes ADD COLUMN is_agent INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE terminal_panes ADD COLUMN agent_profile TEXT",
            "CREATE TABLE IF NOT EXISTS terminal_events (
              id TEXT PRIMARY KEY,
              project_id TEXT NOT NULL,
              terminal_id TEXT NOT NULL,
              type TEXT NOT NULL,
              created_at TEXT NOT NULL,
              sequence INTEGER NOT NULL,
              summary TEXT NOT NULL,
              payload_json TEXT NOT NULL,
              FOREIGN KEY(project_id) REFERENCES projects(id)
            )",
            "CREATE INDEX IF NOT EXISTS terminal_events_project_created
              ON terminal_events(project_id, created_at)",
            "CREATE INDEX IF NOT EXISTS terminal_events_terminal_sequence
              ON terminal_events(terminal_id, sequence)",
        ],
        None,
    ),
    migration(9, &[], Some(scrub_existing_text)),
    migration(
        10,
        &[
            "CREATE TABLE IF NOT EXISTS worktrees (
              id TEXT PRIMARY KEY,
              project_id TEXT NOT NULL,
              branch TEXT NOT NULL,
              worktree_path TEXT NOT NULL UNIQUE,
              base_ref TEXT NOT NULL,
              status TEXT NOT NULL CHECK(status IN ('active','merged','aborted','conflict','closed')),
              native_session_id TEXT,
              resume_command TEXT,
              pr_url TEXT,
              permissions_preset TEXT NOT NULL DEFAULT 'ask' CHECK(permissions_preset IN ('ask','trusted')),
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL,
              closed_at TEXT,
              FOREIGN KEY(project_id) REFERENCES projects(id),
              UNIQUE(project_id, branch)
            )",
            "CREATE INDEX IF NOT EXISTS worktrees_project_status
              ON worktrees(project_id, status)",
        ],
        None,
    ),
    migration(
        11,
        &[
            "CREATE TABLE IF NOT EXISTS checkpoints (
              id TEXT PRIMARY KEY,
              turn_id TEXT,
              conversation_id TEXT,
              project_id TEXT NOT NULL,
              worktree_id TEXT,
              phase TEXT NOT NULL CHECK(phase IN ('pre','post')),
              kind TEXT NOT NULL CHECK(kind IN ('worktree-commit','git-stash','file-snapshot')),
              status TEXT NOT NULL CHECK(status IN ('active','failed','restored','superseded')),
              ref TEXT,
              snapshot_path TEXT,
              workspace_fingerprint TEXT,
              file_count INTEGER NOT NULL DEFAULT 0 CHECK(file_count >= 0),
              size_bytes INTEGER NOT NULL DEFAULT 0 CHECK(size_bytes >= 0),
              partial INTEGER NOT NULL DEFAULT 0 CHECK(partial IN (0, 1)),
              created_at TEXT NOT NULL,
              finalized_at TEXT,
              FOREIGN KEY(project_id) REFERENCES projects(id) ON DELETE CASCADE,
              FOREIGN KEY(worktree_id) REFERENCES worktrees(id) ON DELETE CASCADE,
              FOREIGN KEY(conversation_id) REFERENCES conversations(id) ON DELETE CASCADE,
              FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE,
              CHECK(
                status = 'failed'
                OR (kind = 'file-snapshot' AND ref IS NULL AND snapshot_path IS NOT NULL)
                OR (kind IN ('worktree-commit','git-stash') AND ref IS NOT NULL)
              ),
              UNIQUE(turn_id, phase)
            )",
            "CREATE INDEX IF NOT EXISTS checkpoints_conversation
              ON checkpoints(conversation_id, created_at)",
            "CREATE INDEX IF NOT EXISTS checkpoints_project_worktree
              ON checkpoints(project_id, worktree_id, created_at)",
            "CREATE TABLE IF NOT EXISTS checkpoint_restores (
              id TEXT PRIMARY KEY,
              checkpoint_id TEXT NOT NULL,
              turn_id TEXT,
              conversation_id TEXT,
              project_id TEXT NOT NULL,
              worktree_id TEXT,
              status TEXT NOT NULL CHECK(status IN ('applied','refused','failed')),
              reason TEXT,
              created_at TEXT NOT NULL,
              FOREIGN KEY(checkpoint_id) REFERENCES checkpoints(id) ON DELETE CASCADE,
              FOREIGN KEY(project_id) REFERENCES projects(id) ON DELETE CASCADE,
              FOREIGN KEY(worktree_id) REFERENCES worktrees(id) ON DELETE CASCADE,
              FOREIGN KEY(conversation_id) REFERENCES conversations(id) ON DELETE CASCADE,
              FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE
            )",
            "CREATE INDEX IF NOT EXISTS checkpoint_restores_checkpoint
              ON checkpoint_restores(checkpoint_id, created_at)",
        ],
        None,
    ),
    migration(
        12,
        &[
            "CREATE TABLE IF NOT EXISTS terminal_handoffs (
              id TEXT PRIMARY KEY,
              source_session_hash TEXT NOT NULL,
              idempotency_key TEXT NOT NULL,
              request_fingerprint TEXT NOT NULL,
              packet_json TEXT NOT NULL,
              source_kind TEXT NOT NULL CHECK(source_kind IN ('native-transcript','sanitized-scrollback','mixed')),
              summarizer_profile TEXT NOT NULL CHECK(summarizer_profile IN ('claude-local-main','claude-local-long','deterministic')),
              input_bytes INTEGER NOT NULL CHECK(input_bytes >= 0),
              packet_bytes INTEGER NOT NULL CHECK(packet_bytes >= 0),
              token_estimate INTEGER NOT NULL CHECK(token_estimate >= 0 AND token_estimate <= 2000),
              created_at TEXT NOT NULL,
              UNIQUE(source_session_hash, idempotency_key)
            )",
            "CREATE INDEX IF NOT EXISTS terminal_handoffs_created
              ON terminal_handoffs(created_at)",
        ],
        None,
    ),
    migration(13, AGENTAPI_WORKFLOW_SCHEMA, None),
    migration(
        14,
        &[
            "CREATE TABLE terminal_handoffs_v14 (
              id TEXT PRIMARY KEY,
              source_session_hash TEXT NOT NULL,
              idempotency_key TEXT NOT NULL,
              request_fingerprint TEXT NOT NULL,
              packet_json TEXT NOT NULL,
              source_kind TEXT NOT NULL CHECK(source_kind IN ('native-transcript','sanitized-scrollback','screen-snapshot','mixed')),
              summarizer_profile TEXT NOT NULL CHECK(summarizer_profile IN ('claude-local-main','claude-local-long','deterministic')),
              input_bytes INTEGER NOT NULL CHECK(input_bytes >= 0),
              packet_bytes INTEGER NOT NULL CHECK(packet_bytes >= 0),
              token_estimate INTEGER NOT NULL CHECK(token_estimate >= 0 AND token_estimate <= 2000),
              created_at TEXT NOT NULL,
              UNIQUE(source_session_hash, idempotency_key)
            )",
            "INSERT INTO terminal_handoffs_v14
              SELECT id, source_session_hash, idempotency_key, request_fingerprint,
                     packet_json, source_kind, summarizer_profile, input_bytes,
                     packet_bytes, token_estimate, created_at
              FROM terminal_handoffs",
            "DROP TABLE terminal_handoffs",
            "ALTER TABLE terminal_handoffs_v14 RENAME TO terminal_handoffs",
            "CREATE INDEX IF NOT EXISTS terminal_handoffs_created
              ON terminal_handoffs(created_at)",
        ],
        None,
    ),
    migration(
        15,
        &["UPDATE settings
           SET value_json = json_set(value_json, '$.retention.pruneOnStart', json('true'))
           WHERE key = 'app' AND json_type(value_json, '$.retention') = 'object'"],
        None,
    ),
    migration(
        16,
        &[
            "CREATE TABLE IF NOT EXISTS voice_sessions (
              id TEXT PRIMARY KEY,
              status TEXT NOT NULL CHECK(status IN (
                'starting','listening','user-speaking','thinking','speaking',
                'muted','reconnecting','ended','error'
              )),
              started_at TEXT NOT NULL,
              ended_at TEXT,
              last_active_at TEXT NOT NULL,
              rolling_summary TEXT NOT NULL DEFAULT '',
              current_topic TEXT,
              active_terminal_id TEXT,
              transport TEXT NOT NULL,
              stt_language_mode TEXT NOT NULL CHECK(stt_language_mode IN ('auto','zh-TW','zh-CN','en-US')),
              response_language TEXT NOT NULL CHECK(response_language IN ('zh-TW','zh-CN','en-US')),
              revision INTEGER NOT NULL DEFAULT 0 CHECK(revision >= 0)
            )",
            "CREATE INDEX IF NOT EXISTS voice_sessions_status_active
              ON voice_sessions(status, last_active_at)",
            "CREATE TABLE IF NOT EXISTS voice_turns (
              id TEXT PRIMARY KEY,
              voice_session_id TEXT NOT NULL,
              role TEXT NOT NULL CHECK(role IN ('user','agentapi','system')),
              text TEXT NOT NULL,
              source TEXT NOT NULL CHECK(source IN ('fast','relay','summary','supervisor','narration')),
              terminal_id TEXT,
              created_at TEXT NOT NULL,
              FOREIGN KEY(voice_session_id) REFERENCES voice_sessions(id) ON DELETE CASCADE
            )",
            "CREATE INDEX IF NOT EXISTS voice_turns_session_created
              ON voice_turns(voice_session_id, created_at)",
        ],
        None,
    ),
    migration(17, &[], Some(assign_project_order)),
    migration(
        18,
        &[
            "CREATE TABLE IF NOT EXISTS storage_counters (
              key TEXT PRIMARY KEY,
              value INTEGER NOT NULL
            )",
            "INSERT OR REPLACE INTO storage_counters(key, value)
              SELECT 'terminal_events.rows', COUNT(*) FROM terminal_events",
            "INSERT OR REPLACE INTO storage_counters(key, value)
              SELECT 'terminal_events.payload_bytes', COALESCE(SUM(LENGTH(payload_json)), 0) FROM terminal_events",
            "CREATE TRIGGER IF NOT EXISTS terminal_events_counter_after_insert
              AFTER INSERT ON terminal_events BEGIN
                UPDATE storage_counters SET value = value + 1 WHERE key = 'terminal_events.rows';
                UPDATE storage_counters SET value = value + LENGTH(NEW.payload_json) WHERE key = 'terminal_events.payload_bytes';
              END",
            "CREATE TRIGGER IF NOT EXISTS terminal_events_counter_after_delete
              AFTER DELETE ON terminal_events BEGIN
                UPDATE storage_counters SET value = value - 1 WHERE key = 'terminal_events.rows';
                UPDATE storage_counters SET value = value - LENGTH(OLD.payload_json) WHERE key = 'terminal_events.payload_bytes';
              END",
        ],
        None,
    ),
];

pub fn migrate(connection: &mut Connection) -> Result<()> {
    migrate_to_version(connection, CURRENT_SCHEMA_VERSION)?;
    // Keep schema_migrations aligned with the TS v18 ledger while repairing the
    // historical agentapi_* spelling on copies of older Electron databases.
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    repair_electron_agentapi_names(&transaction)?;
    transaction.commit()?;
    Ok(())
}

fn repair_electron_agentapi_names(connection: &Connection) -> Result<()> {
    for (current, legacy, create_table) in [
        (
            "agentapi_workflows",
            "agentapi_workflows",
            AGENTAPI_WORKFLOW_SCHEMA[0],
        ),
        (
            "agentapi_workflow_steps",
            "agentapi_workflow_steps",
            AGENTAPI_WORKFLOW_SCHEMA[2],
        ),
    ] {
        if schema_table_exists(connection, current)? {
            continue;
        }
        if schema_table_exists(connection, legacy)? {
            // SQLite updates the steps table's foreign-key target during this rename.
            connection.execute_batch(&format!("ALTER TABLE {legacy} RENAME TO {current}"))?;
        } else {
            connection.execute_batch(create_table)?;
        }
    }
    // ALTER TABLE preserves index names, so normalize both renamed and fresh tables.
    connection.execute_batch(
        "DROP INDEX IF EXISTS agentapi_workflows_state;
         DROP INDEX IF EXISTS agentapi_steps_workflow;",
    )?;
    for create_index in [AGENTAPI_WORKFLOW_SCHEMA[1], AGENTAPI_WORKFLOW_SCHEMA[3]] {
        connection.execute_batch(create_index)?;
    }
    Ok(())
}

fn schema_table_exists(connection: &Connection, name: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )?)
}

pub(crate) fn migrate_to_version(connection: &mut Connection, target_version: i64) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
    )?;
    let current = schema_version(connection)?;
    for migration in MIGRATIONS
        .iter()
        .filter(|migration| migration.version > current && migration.version <= target_version)
    {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        for statement in migration.statements {
            transaction.execute_batch(statement)?;
        }
        if let Some(run) = migration.run {
            run(&transaction)?;
        }
        transaction.execute(
            "INSERT INTO schema_migrations(version, applied_at)
             VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            [migration.version],
        )?;
        transaction.commit()?;
    }
    Ok(())
}

pub fn schema_version(connection: &Connection) -> Result<i64> {
    Ok(connection.query_row(
        "SELECT COALESCE(MAX(version), 0) AS version FROM schema_migrations",
        [],
        |row| row.get(0),
    )?)
}

fn scrub_existing_text(connection: &Connection) -> Result<()> {
    // These identifiers are fixed migration inputs, never renderer/SQL input.
    for (table, first, second) in [
        ("terminal_events", "summary", "payload_json"),
        ("events", "summary", "payload_json"),
        ("terminal_panes", "scrollback", "cwd"),
    ] {
        scrub_text_columns(connection, table, first, second)?;
    }
    Ok(())
}

fn scrub_text_columns(
    connection: &Connection,
    table: &str,
    first: &str,
    second: &str,
) -> Result<()> {
    const BATCH_SIZE: i64 = 500;
    let select =
        format!("SELECT id, {first}, {second} FROM {table} ORDER BY rowid LIMIT ?1 OFFSET ?2");
    let update_both = format!("UPDATE {table} SET {first} = ?2, {second} = ?3 WHERE id = ?1");
    let update_first = format!("UPDATE {table} SET {first} = ?2 WHERE id = ?1");
    let update_second = format!("UPDATE {table} SET {second} = ?2 WHERE id = ?1");

    let mut offset = 0;
    loop {
        let mut statement = connection.prepare(&select)?;
        let rows = statement
            .query_map(params![BATCH_SIZE, offset], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            break;
        }
        let row_count = rows.len();
        for (id, first_original, second_original) in rows {
            let first_redacted = first_original.as_deref().map(redact_egress);
            let second_redacted = second_original.as_deref().map(redact_egress);
            let first_changed = first_redacted != first_original;
            let second_changed = second_redacted != second_original;
            match (first_changed, second_changed) {
                (true, true) => {
                    connection
                        .execute(&update_both, params![id, first_redacted, second_redacted])?;
                }
                (true, false) => {
                    connection.execute(&update_first, params![id, first_redacted])?;
                }
                (false, true) => {
                    connection.execute(&update_second, params![id, second_redacted])?;
                }
                (false, false) => {}
            }
        }
        offset += BATCH_SIZE;
        if row_count < BATCH_SIZE as usize {
            break;
        }
    }
    Ok(())
}

fn assign_project_order(connection: &Connection) -> Result<()> {
    let has_project_order = {
        let mut statement = connection.prepare("PRAGMA table_info(projects)")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        columns.iter().any(|column| column == "project_order")
    };
    if !has_project_order {
        connection.execute_batch(
            "ALTER TABLE projects ADD COLUMN project_order INTEGER NOT NULL DEFAULT 0",
        )?;
    }

    assign_order(
        connection,
        "SELECT id FROM projects WHERE archived = 0 ORDER BY pinned DESC, updated_at DESC, id ASC",
    )?;
    assign_order(
        connection,
        "SELECT id FROM projects WHERE archived = 1 ORDER BY updated_at DESC, id ASC",
    )?;
    Ok(())
}

fn assign_order(connection: &Connection, select: &str) -> Result<()> {
    let ids = connection
        .prepare(select)?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (index, id) in ids.into_iter().enumerate() {
        connection.execute(
            "UPDATE projects SET project_order = ?2 WHERE id = ?1",
            params![id, index as i64],
        )?;
    }
    Ok(())
}
