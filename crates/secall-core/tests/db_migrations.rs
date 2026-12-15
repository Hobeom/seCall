use rusqlite::Connection;
use secall_core::store::Database;

#[test]
fn migrate_v8_to_v9() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("migration.sqlite");

    let conn = Connection::open(&db_path).expect("open sqlite");
    conn.execute_batch(
        "
        CREATE TABLE config (
            key   TEXT PRIMARY KEY,
            value TEXT
        );
        INSERT INTO config(key, value) VALUES ('schema_version', '8');
        CREATE TABLE sessions (
            id TEXT PRIMARY KEY
        );
        ",
    )
    .expect("seed v8 schema");
    drop(conn);

    let db = Database::open(&db_path).expect("migrate to v9");
    let schema_version: String = db
        .conn()
        .query_row(
            "SELECT value FROM config WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .expect("schema version");
    let wiki_vectors_exists: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='wiki_vectors'",
            [],
            |row| row.get(0),
        )
        .expect("wiki_vectors exists");

    // v9 wiki vectors and v12 Claude fork metadata both survive a v8 upgrade.
    assert_eq!(
        schema_version,
        secall_core::store::schema::CURRENT_SCHEMA_VERSION.to_string()
    );
    assert_eq!(wiki_vectors_exists, 1);
    let count: i64 = db
        .conn()
        .query_row("SELECT count(*) FROM claude_forks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

/// A database as v12 left it, with one indexed turn.
fn seed_v12(path: &std::path::Path) {
    use secall_core::store::schema::{CREATE_CLAUDE_FORKS, CREATE_SESSIONS, CREATE_TURNS_FTS};
    let conn = Connection::open(path).expect("open sqlite");
    conn.execute_batch(&format!(
        "CREATE TABLE config (key TEXT PRIMARY KEY, value TEXT);
         INSERT INTO config(key, value) VALUES ('schema_version', '12');
         {CREATE_SESSIONS}
         CREATE TABLE turns (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             session_id TEXT NOT NULL REFERENCES sessions(id),
             turn_index INTEGER NOT NULL,
             role TEXT NOT NULL,
             timestamp TEXT,
             content TEXT NOT NULL,
             has_tool INTEGER DEFAULT 0,
             tool_names TEXT,
             thinking TEXT,
             tokens_in INTEGER DEFAULT 0,
             tokens_out INTEGER DEFAULT 0,
             UNIQUE(session_id, turn_index)
         );
         {CREATE_TURNS_FTS}
         {CREATE_CLAUDE_FORKS}
         INSERT INTO sessions(id, agent, start_time, ingested_at, notes)
         VALUES ('s1', 'claude-code', '2025-01-01T00:00:00+00:00', '2025-01-01T00:00:00+00:00', 'kept');
         INSERT INTO turns(session_id, turn_index, role, content) VALUES ('s1', 0, 'user', 'hello');"
    ))
    .expect("seed v12 schema");
}

fn schema_state(db: &Database) -> Vec<String> {
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT coalesce(sql, name) FROM sqlite_master
             UNION ALL SELECT key || '=' || value FROM config ORDER BY 1",
        )
        .unwrap();
    let rows = stmt.query_map([], |row| row.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

#[test]
fn migrate_v12_to_v13_adds_source_state_and_is_repeatable() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("migration.sqlite");
    seed_v12(&db_path);

    let db = Database::open(&db_path).expect("migrate to v13");
    let migrated = schema_state(&db);
    assert!(migrated.contains(&format!(
        "schema_version={}",
        secall_core::store::schema::CURRENT_SCHEMA_VERSION
    )));
    let turn: (i64, String, Option<String>, Option<String>) = db
        .conn()
        .query_row(
            "SELECT id, content, digest, output_digest FROM turns WHERE session_id = 's1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(turn, (1, "hello".to_string(), None, None));
    let sources: i64 = db
        .conn()
        .query_row("SELECT count(*) FROM session_sources", [], |row| row.get(0))
        .unwrap();
    assert_eq!(sources, 0);
    let held: i64 = db
        .conn()
        .query_row("SELECT count(*) FROM held_sources", [], |row| row.get(0))
        .unwrap();
    assert_eq!(held, 0);
    let notes: String = db
        .conn()
        .query_row("SELECT notes FROM sessions WHERE id = 's1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(notes, "kept");
    drop(db);

    let reopened = Database::open(&db_path).expect("second open");
    assert_eq!(schema_state(&reopened), migrated);
}

#[test]
fn v13_step_converges_when_another_build_took_the_version_number() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("migration.sqlite");
    seed_v12(&db_path);
    Connection::open(&db_path)
        .unwrap()
        .execute(
            "UPDATE config SET value = '13' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();

    let db = Database::open(&db_path).expect("open a v13 database of another build");
    let columns: i64 = db
        .conn()
        .query_row(
            "SELECT count(*) FROM pragma_table_info('turns')
             WHERE name IN ('digest', 'output_digest')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(columns, 2);
    db.conn()
        .execute(
            "INSERT INTO session_sources(session_id, source_path, size, turn_count, updated_at)
             VALUES ('s1', '/tmp/s1.jsonl', 10, 1, '2025-01-01T00:00:00+00:00')",
            [],
        )
        .expect("session_sources exists");
    db.conn()
        .execute(
            "INSERT INTO held_sources(source_path, session_id, size, phase, message, updated_at)
             VALUES ('/tmp/old/s1.jsonl', 's1', 4, 'parsing', 'broken', '2025-01-01T00:00:00+00:00')",
            [],
        )
        .expect("held_sources exists");
}
