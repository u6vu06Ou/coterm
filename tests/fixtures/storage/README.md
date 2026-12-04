# TypeScript database compatibility fixture

`ts-v17.sqlite` contains only synthetic, public test records (including Traditional Chinese and emoji). It contains no user database, credentials, tokens, or private paths.

It was generated through the current Electron/TypeScript `AppDatabase` and migration implementations, temporarily limited to migrations 1–17. Regenerate from the repository root with:

```sh
npx tsx scripts/generate-ts-database-fixture.ts
```

`rust/crates/coterm-storage/tests/ts_database_compat.rs` copies the fixture, verifies its v17 schema and `user_version = 0`, opens it through the Rust `AppDatabase`, applies migration 18, and checks the original rows plus the new counter triggers. Tests never modify the checked-in fixture.
