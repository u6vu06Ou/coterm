import assert from "node:assert/strict";
import { mkdir, rm } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import { AppDatabase } from "../src/main/storage/database";
import { migrations } from "../src/main/storage/migrations";

// This fixture deliberately stops one migration before the current schema so the
// Rust integration test exercises a real TS → Rust upgrade rather than two fresh DBs.
const FIXTURE_VERSION = 17;
const fixturePath = resolve("tests/fixtures/storage/ts-v17.sqlite");
const originalMigrations = [...migrations];

assert.equal(originalMigrations.at(-1)?.version, 18, "update this generator when the schema changes");
assert.deepEqual(
  originalMigrations.map((migration) => migration.version),
  Array.from({ length: 18 }, (_, index) => index + 1),
);

for (const suffix of ["", "-wal", "-shm", "-journal"]) {
  await rm(`${fixturePath}${suffix}`, { force: true });
}
await mkdir(dirname(fixturePath), { recursive: true });

const database = new AppDatabase(fixturePath);
try {
  migrations.splice(
    0,
    migrations.length,
    ...originalMigrations.filter((migration) => migration.version <= FIXTURE_VERSION),
  );
  await database.open();
  assert.equal(database.schemaVersion, FIXTURE_VERSION);
  assert.equal(database.queryOne<{ user_version: number }>("PRAGMA user_version")?.user_version, 0);
} finally {
  migrations.splice(0, migrations.length, ...originalMigrations);
}

try {
  await database.transaction(() => {
    const timestamp = "2024-01-02T03:04:05.000Z";
    database.run(
      `INSERT INTO projects(id, name, workspace_path, pinned, archived, created_at, updated_at, project_order)
       VALUES (?, ?, ?, 0, 0, ?, ?, 3)`,
      ["fixture-project", "TS 相容性", "/workspace/coterm-fixture", timestamp, timestamp],
    );
    database.run(
      `INSERT INTO conversations(id, project_id, name, active_provider, created_at, updated_at)
       VALUES (?, ?, ?, ?, ?, ?)`,
      ["fixture-conversation", "fixture-project", "既有繁中對話", "claude-local-main", timestamp, timestamp],
    );
    database.run(
      `INSERT INTO turns(id, conversation_id, status, started_at, completed_at)
       VALUES (?, ?, 'completed', ?, ?)`,
      ["fixture-turn", "fixture-conversation", timestamp, timestamp],
    );
    database.run(
      `INSERT INTO events(id, conversation_id, turn_id, type, created_at, sequence, summary, payload_json)
       VALUES (?, ?, ?, 'assistant.message', ?, 0, ?, ?)`,
      [
        "fixture-event",
        "fixture-conversation",
        "fixture-turn",
        timestamp,
        "TS event 保存成功",
        JSON.stringify({ text: "哈囉，Rust 🦀", sequence: 0 }),
      ],
    );
    database.run(
      `INSERT INTO terminal_panes(id, project_id, profile, title, cwd, cols, rows, scrollback, updated_at)
       VALUES (?, ?, 'bash', ?, ?, 100, 30, ?, ?)`,
      ["fixture-pane", "fixture-project", "既有終端機", "/workspace/coterm-fixture", "輸出：你好 🦀", timestamp],
    );
    for (let sequence = 0; sequence < 2; sequence += 1) {
      database.run(
        `INSERT INTO terminal_events(id, project_id, terminal_id, type, created_at, sequence, summary, payload_json)
         VALUES (?, ?, ?, 'output', ?, ?, ?, ?)`,
        [
          `fixture-terminal-event-${sequence}`,
          "fixture-project",
          "fixture-pane",
          timestamp,
          sequence,
          `terminal-${sequence}`,
          JSON.stringify({ text: sequence === 0 ? "第一行" : "second 🦀" }),
        ],
      );
    }
    database.run("INSERT INTO settings(key, value_json, updated_at) VALUES ('app', ?, ?)", [
      JSON.stringify({ locale: "zh-TW", retention: { pruneOnStart: true } }),
      timestamp,
    ]);
  });
  database.queryAll("PRAGMA wal_checkpoint(TRUNCATE)");
  console.log(`Generated public TS schema v${FIXTURE_VERSION} fixture: ${fixturePath}`);
} finally {
  database.close();
  for (const suffix of ["-wal", "-shm", "-journal"]) {
    await rm(`${fixturePath}${suffix}`, { force: true });
  }
}
