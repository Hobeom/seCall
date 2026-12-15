use chrono::TimeZone;
use secall_core::ingest::growth::{plan, History};
use secall_core::ingest::{Action, AgentKind, Role, Session, TokenUsage, Turn};
use secall_core::search::{Bm25Indexer, SimpleTokenizer};
use secall_core::store::{Database, VectorRepo};

fn turn(index: u32, content: &str, output: &str) -> Turn {
    Turn {
        index,
        role: Role::Assistant,
        timestamp: None,
        content: content.into(),
        actions: vec![Action::ToolUse {
            name: "Read".into(),
            input_summary: "a.txt".into(),
            output_summary: output.into(),
            tool_use_id: None,
        }],
        tokens: None,
        thinking: None,
        is_sidechain: false,
    }
}

fn session(turns: Vec<Turn>) -> Session {
    Session {
        id: "s".into(),
        agent: AgentKind::ClaudeCode,
        model: None,
        project: None,
        cwd: None,
        git_branch: None,
        host: None,
        start_time: chrono::Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap(),
        end_time: None,
        turns,
        total_tokens: TokenUsage::default(),
        session_type: "interactive".into(),
        archived: false,
        archived_at: None,
    }
}

fn column<T: rusqlite::types::FromSql>(db: &Database, sql: &str) -> Vec<T> {
    let mut stmt = db.conn().prepare(sql).unwrap();
    let rows = stmt.query_map([], |row| row.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

#[test]
fn update_keeps_turn_ids_and_clears_vectors_only_for_changed_turns() {
    let db = Database::open_memory().unwrap();
    let indexer = Bm25Indexer::new(Box::new(SimpleTokenizer));
    let mut s = session(vec![
        turn(0, "alpha", ""),
        turn(1, "bravo", ""),
        turn(2, "charlie", ""),
    ]);
    indexer.index_session(&db, &s).unwrap();
    db.init_vector_table().unwrap();
    for index in 0..3 {
        db.insert_vector(&[1.0, 0.0], "s", index, 0, "model")
            .unwrap();
    }
    let ids = column::<i64>(&db, "SELECT id FROM turns ORDER BY turn_index");

    s.turns = vec![
        turn(0, "alpha", ""),
        turn(1, "bravo", "late result"),
        turn(2, "charlie delta", ""),
        turn(3, "echo", ""),
    ];
    let stored = db.stored_session("s").unwrap().unwrap();
    let delta = plan(&stored.turns, &s.turns, History::Proven).unwrap();
    indexer.update_session(&db, &s, &delta, false).unwrap();

    assert_eq!(
        column::<i64>(&db, "SELECT id FROM turns ORDER BY turn_index")[..3],
        ids[..]
    );
    assert_eq!(
        column::<u32>(&db, "SELECT turn_index FROM turn_vectors"),
        [0]
    );
    assert_eq!(
        column::<String>(&db, "SELECT content FROM turns_fts ORDER BY turn_id"),
        ["alpha", "bravo", "charlie delta", "echo"]
    );
    assert_eq!(column::<i64>(&db, "SELECT turn_count FROM sessions"), [4]);
    let stored = db.stored_session("s").unwrap().unwrap();
    assert!(plan(&stored.turns, &s.turns, History::Proven)
        .unwrap()
        .is_unchanged());

    // A forced rewrite to a shorter source drops the surplus turns only.
    s.turns.truncate(2);
    let delta = plan(&stored.turns, &s.turns, History::Overwrite).unwrap();
    indexer.update_session(&db, &s, &delta, true).unwrap();
    assert_eq!(
        column::<i64>(&db, "SELECT id FROM turns ORDER BY turn_index"),
        ids[..2]
    );
    assert_eq!(
        column::<String>(&db, "SELECT content FROM turns_fts ORDER BY turn_id"),
        ["alpha", "bravo"]
    );
    assert_eq!(
        column::<u32>(&db, "SELECT turn_index FROM turn_vectors"),
        [0]
    );
}
