use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use secall_core::store::Database;
use serde_json::{json, Value};

const SID: &str = "33333333-3333-4333-8333-333333333333";
const CODEX: &str = "44444444-4444-4444-8444-444444444444";

fn event_id(n: usize) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

/// Turn `n` counts from 1. Odd turns are the user's.
fn claude_event(n: usize, text: &str) -> String {
    let role = if n % 2 == 1 { "user" } else { "assistant" };
    let content = if role == "assistant" {
        json!([{"type": "text", "text": text}])
    } else {
        json!(text)
    };
    json!({
        "type": role, "sessionId": SID, "uuid": event_id(n),
        "parentUuid": (n > 1).then(|| event_id(n - 1)), "isSidechain": false,
        "cwd": "/home/example/workspace/project",
        "timestamp": format!("2025-01-01T00:{:02}:{:02}.000Z", n / 60, n % 60),
        "message": {"role": role, "content": content}
    })
    .to_string()
        + "\n"
}

/// A word only turn `n` contains. Letters only, so that it stays one token.
fn word(n: usize) -> String {
    let digits = n.to_string();
    let letters: String = digits
        .bytes()
        .map(|d| char::from(d - b'0' + b'a'))
        .collect();
    format!("zz{letters}")
}

fn turn(n: usize) -> String {
    claude_event(n, &format!("message {}", word(n)))
}

fn transcript(turns: usize) -> String {
    (1..=turns).map(turn).collect()
}

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "[search]\ntokenizer = \"lindera\"\n",
        )
        .unwrap();
        Self { dir }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn projects(&self) -> PathBuf {
        self.root().join(".claude").join("projects")
    }

    fn source(&self, project: &str, body: &str) -> PathBuf {
        let path = self.projects().join(project).join(format!("{SID}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
    }

    fn secall(&self) -> Command {
        let root = self.root();
        let mut command = Command::new(env!("CARGO_BIN_EXE_secall"));
        command
            .current_dir(root)
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("SECALL_CONFIG_PATH", root.join("config.toml"))
            .env("SECALL_VAULT_PATH", root.join("vault"))
            .env("SECALL_DB_PATH", root.join("index.sqlite"));
        command
    }

    /// The exit status and the JSON report of one ingest.
    fn try_ingest(&self, source: &Path, force: bool) -> (bool, Value) {
        let output = self
            .secall()
            .arg("ingest")
            .arg(source)
            .args(force.then_some("--force"))
            .args(["--no-semantic", "--no-embed", "--format", "json"])
            .output()
            .unwrap();
        let report =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"));
        (output.status.success(), report)
    }

    fn ingest(&self, source: &Path, force: bool) -> Value {
        let (ok, report) = self.try_ingest(source, force);
        assert!(ok, "{report}");
        assert_eq!(report["summary"]["errors"], 0, "{report}");
        report
    }

    fn db(&self) -> Database {
        Database::open(&self.root().join("index.sqlite")).unwrap()
    }

    /// `(turns.id, turn_index, content)` of one session.
    fn turns(&self, session: &str) -> Vec<(i64, i64, String)> {
        let db = self.db();
        let mut stmt = db
            .conn()
            .prepare("SELECT id, turn_index, content FROM turns WHERE session_id = ?1 ORDER BY turn_index")
            .unwrap();
        let rows = stmt
            .query_map([session], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    /// Everything a second identical run must leave as it is.
    fn snapshot(&self) -> Vec<String> {
        let db = self.db();
        let mut state = Vec::new();
        for sql in [
            "SELECT id, session_id, turn_index, role, timestamp, content, digest, output_digest FROM turns ORDER BY id",
            "SELECT id, end_time, turn_count, tokens_in, tokens_out, tools_used, tags, notes, is_favorite, vault_path, session_type, ingested_at FROM sessions ORDER BY id",
            "SELECT rowid, session_id, turn_id, content FROM turns_fts ORDER BY rowid",
            "SELECT session_id, source_path, size, mtime_ns, turn_count, updated_at FROM session_sources ORDER BY session_id",
        ] {
            let mut stmt = db.conn().prepare(sql).unwrap();
            let columns = stmt.column_count();
            let mut rows = stmt.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let values: Vec<String> = (0..columns)
                    .map(|i| {
                        let value = row.get_ref(i).unwrap();
                        value.as_str().map_or_else(|_| format!("{value:?}"), str::to_owned)
                    })
                    .collect();
                state.push(values.join("|"));
            }
        }
        for entry in walkdir::WalkDir::new(self.root().join("vault")) {
            let entry = entry.unwrap();
            if entry.file_type().is_file() {
                state.push(format!(
                    "{}\n{}",
                    entry.path().display(),
                    fs::read_to_string(entry.path()).unwrap()
                ));
            }
        }
        state.sort();
        state
    }

    fn note(&self, session: &str) -> String {
        let rel = self.db().get_session_vault_path(session).unwrap().unwrap();
        fs::read_to_string(self.root().join("vault").join(rel)).unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.db().conn().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// Each turn has exactly one FTS row and the vault lists the session once.
    fn assert_indexed_once(&self, session: &str, turns: usize) {
        assert_eq!(self.turns(session).len(), turns);
        let per_turn: i64 = self.count(
            "SELECT count(*) FROM turns t WHERE 1 = (SELECT count(*) FROM turns_fts f
             WHERE f.session_id = t.session_id AND f.turn_id = t.turn_index)",
        );
        assert_eq!(per_turn, turns as i64);
        assert_eq!(self.count("SELECT count(*) FROM turns_fts"), turns as i64);
        assert_eq!(self.count("SELECT turn_count FROM sessions"), turns as i64);
        assert!(self.note(session).contains(&format!("\nturns: {turns}\n")));
        let index = fs::read_to_string(self.root().join("vault/index.md")).unwrap();
        assert_eq!(index.matches("- [[").count(), 1, "{index}");
        assert!(index.contains(&format!("{turns}턴")), "{index}");
        let notes = walkdir::WalkDir::new(self.root().join("vault/raw/.sessions"))
            .into_iter()
            .filter(|e| e.as_ref().unwrap().file_type().is_file())
            .count();
        assert_eq!(notes, 1);
    }
}

fn summary(report: &Value, key: &str) -> u64 {
    report["summary"][key].as_u64().unwrap()
}

#[test]
fn grown_session_is_appended_and_keeps_its_turn_ids() {
    for grown in [8, 40] {
        let env = Env::new();
        let source = env.source("-home-example-project", &transcript(4));
        let first = env.ingest(&source, false);
        assert_eq!(summary(&first, "ingested"), 1);
        let original = env.turns(SID);
        env.assert_indexed_once(SID, 4);

        fs::write(&source, transcript(grown)).unwrap();
        let second = env.ingest(&source, false);
        assert_eq!(summary(&second, "updated"), 1, "{second}");
        assert_eq!(summary(&second, "ingested"), 0);
        assert_eq!(summary(&second, "held"), 0);
        env.assert_indexed_once(SID, grown);
        let turns = env.turns(SID);
        assert_eq!(turns[..4], original[..]);
        assert_eq!(turns[grown - 1].2, format!("message {}", word(grown)));
        let hits = env.count(&format!(
            "SELECT count(*) FROM turns_fts WHERE turns_fts MATCH '{}'",
            word(grown)
        ));
        assert_eq!(hits, 1);
        let log = fs::read_to_string(env.root().join("vault/log.md")).unwrap();
        assert_eq!(log.matches("] ingest |").count(), 1, "{log}");
        assert_eq!(log.matches("] update |").count(), 1, "{log}");

        let before = env.snapshot();
        let third = env.ingest(&source, false);
        assert_eq!(summary(&third, "skipped"), 1, "{third}");
        assert_eq!(summary(&third, "updated"), 0);
        assert_eq!(env.snapshot(), before);
    }
}

#[test]
fn notes_tags_and_favorite_survive_growth_and_force() {
    let env = Env::new();
    let source = env.source("-home-example-project", &transcript(4));
    env.ingest(&source, false);
    let first_turn = env.turns(SID)[0].0;
    let vault_path = env.db().get_session_vault_path(SID).unwrap();
    {
        let db = env.db();
        db.update_session_notes(SID, Some("keep this note"))
            .unwrap();
        db.update_session_tags(SID, &["keep".to_string()]).unwrap();
        db.update_session_favorite(SID, true).unwrap();
        db.conn()
            .execute(
                "UPDATE sessions SET session_type = 'automated', summary = 'my summary',
                 is_archived = 1, archived_at = '2025-02-02T00:00:00+00:00'",
                [],
            )
            .unwrap();
    }
    let metadata = || -> (String, String, i64, String, String, i64, String) {
        env.db()
            .conn()
            .query_row(
                "SELECT notes, tags, is_favorite, session_type, summary, is_archived, archived_at
                 FROM sessions WHERE id = ?1",
                [SID],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .unwrap()
    };
    let annotated = metadata();
    assert_eq!(annotated.0, "keep this note");
    assert_eq!(annotated.1, r#"["keep"]"#);

    fs::write(&source, transcript(8)).unwrap();
    let grown = env.ingest(&source, false);
    assert_eq!(summary(&grown, "updated"), 1, "{grown}");
    for force in [false, true] {
        if force {
            let forced = env.ingest(&source, true);
            assert_eq!(summary(&forced, "updated"), 1, "{forced}");
            assert_eq!(summary(&forced, "ingested"), 0);
        }
        assert_eq!(metadata(), annotated);
        assert_eq!(env.turns(SID)[0].0, first_turn);
        assert_eq!(env.db().get_session_vault_path(SID).unwrap(), vault_path);
        env.assert_indexed_once(SID, 8);
        let note = env.note(SID);
        assert!(note.contains("archived: true"), "{note}");
        assert!(note.contains("session_type: automated"), "{note}");
    }
}

#[test]
fn force_rewrites_changed_turns_in_place() {
    let env = Env::new();
    let source = env.source("-home-example-project", &transcript(6));
    env.ingest(&source, false);
    let original = env.turns(SID);

    let mut edited = transcript(2);
    edited.push_str(&claude_event(3, "rewritten zebra"));
    edited.push_str(&turn(4));
    fs::write(&source, &edited).unwrap();
    let forced = env.ingest(&source, true);
    assert_eq!(summary(&forced, "updated"), 1, "{forced}");

    let turns = env.turns(SID);
    let ids = |rows: &[(i64, i64, String)]| rows.iter().map(|r| r.0).collect::<Vec<_>>();
    assert_eq!(ids(&turns), ids(&original[..4]));
    assert_eq!(turns[2].2, "rewritten zebra");
    env.assert_indexed_once(SID, 4);
    let hits = |word: &str| {
        env.count(&format!(
            "SELECT count(*) FROM turns_fts WHERE turns_fts MATCH '{word}'"
        ))
    };
    assert_eq!(hits("zebra"), 1);
    assert_eq!(hits(&word(2)), 1);
    assert_eq!(hits(&word(3)), 0);
    assert_eq!(hits(&word(6)), 0);
}

#[test]
fn moved_copies_give_the_longest_in_either_order() {
    // One run per file: the second file meets what the first one stored.
    for old_first in [true, false] {
        let env = Env::new();
        let old = env.source("-home-example-old", &transcript(4));
        let new = env.source("-home-example-new", &transcript(8));
        let order = if old_first {
            [&old, &new]
        } else {
            [&new, &old]
        };
        let reports = order.map(|path| env.ingest(path, false));
        env.assert_indexed_once(SID, 8);
        let last = &reports[1];
        if old_first {
            assert_eq!(summary(last, "updated"), 1, "{last}");
        } else {
            assert_eq!(summary(last, "skipped"), 1, "{last}");
        }
        assert_eq!(summary(last, "held"), 0);
        let before = env.snapshot();
        for path in [&old, &new] {
            let again = env.ingest(path, false);
            assert_eq!(summary(&again, "skipped"), 1, "{again}");
        }
        assert_eq!(env.snapshot(), before);
    }

    // One run over both: the directory walk may return either copy first.
    for (old_dir, new_dir) in [("-a-project", "-b-project"), ("-b-project", "-a-project")] {
        let env = Env::new();
        env.source(old_dir, &transcript(4));
        env.source(new_dir, &transcript(8));
        let report = env.ingest(&env.projects(), false);
        assert_eq!(summary(&report, "ingested"), 1, "{report}");
        assert_eq!(summary(&report, "updated"), 0);
        assert_eq!(summary(&report, "held"), 0);
        env.assert_indexed_once(SID, 8);
    }
}

#[test]
fn diverged_copy_is_reported_and_not_ingested() {
    let env = Env::new();
    let mut other = transcript(1);
    other.push_str(&claude_event(2, "a different answer"));
    let diverged = env.source("-home-example-old", &other);
    env.source("-home-example-new", &transcript(8));

    let report = env.ingest(&env.projects(), false);
    assert_eq!(summary(&report, "ingested"), 1, "{report}");
    assert_eq!(summary(&report, "held"), 1);
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{report}");
    assert_eq!(errors[0]["phase"], "duplicate_check");
    assert_eq!(errors[0]["path"], diverged.display().to_string());
    assert!(errors[0]["message"]
        .as_str()
        .unwrap()
        .contains("differs from the longer copy"));
    env.assert_indexed_once(SID, 8);
    assert_eq!(env.turns(SID)[1].2, format!("message {}", word(2)));
}

#[test]
fn shrunk_or_edited_history_is_held_and_reported() {
    let env = Env::new();
    let source = env.source("-home-example-project", &transcript(8));
    env.ingest(&source, false);
    let before = env.snapshot();

    let held = |report: &Value, expected: &str| {
        assert_eq!(summary(report, "held"), 1, "{report}");
        assert_eq!(summary(report, "updated"), 0);
        let errors = report["errors"].as_array().unwrap();
        assert_eq!(errors[0]["session_id"], SID);
        let message = errors[0]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{message}");
        assert!(message.contains("--force"), "{message}");
    };

    fs::write(&source, transcript(4)).unwrap();
    held(&env.ingest(&source, false), "shrank");
    assert_eq!(env.snapshot(), before);

    // Longer than the indexed file, so only the parse can tell.
    let mut edited = transcript(2);
    edited.push_str(&claude_event(3, "an edited earlier message"));
    edited.extend((4..=10).map(turn));
    fs::write(&source, &edited).unwrap();
    let first = env.ingest(&source, false);
    held(&first, "at turn 3");
    assert_eq!(env.snapshot(), before);
    assert_eq!(env.ingest(&source, false), first);
    assert_eq!(env.snapshot(), before);

    let mut fewer = transcript(6);
    fewer.push_str(&"\n".repeat(transcript(8).len()));
    fs::write(&source, &fewer).unwrap();
    held(&env.ingest(&source, false), "6 turns but 8 are indexed");
    assert_eq!(env.snapshot(), before);
}

#[test]
fn sessions_indexed_before_the_upgrade_are_adopted_then_grow() {
    let env = Env::new();
    let source = env.source("-home-example-project", &transcript(4));
    env.ingest(&source, false);
    let original = env.turns(SID);
    env.db()
        .conn()
        .execute_batch(
            "UPDATE turns SET digest = NULL, output_digest = NULL; DELETE FROM session_sources;",
        )
        .unwrap();

    let adopted = env.ingest(&source, false);
    assert_eq!(summary(&adopted, "skipped"), 1, "{adopted}");
    assert_eq!(
        env.count("SELECT count(*) FROM turns WHERE digest IS NULL"),
        0
    );
    assert_eq!(env.count("SELECT count(*) FROM session_sources"), 1);
    assert_eq!(env.turns(SID), original);

    fs::write(&source, transcript(8)).unwrap();
    let grown = env.ingest(&source, false);
    assert_eq!(summary(&grown, "updated"), 1, "{grown}");
    assert_eq!(env.turns(SID)[..4], original[..]);
    env.assert_indexed_once(SID, 8);
}

#[test]
fn session_without_turns_heals_from_its_source() {
    let env = Env::new();
    let source = env.source("-home-example-project", &transcript(4));
    env.ingest(&source, false);
    {
        // What a vault reindex leaves: the row, and one FTS entry for the body.
        let db = env.db();
        db.conn()
            .execute_batch(
                "DELETE FROM turns; DELETE FROM turns_fts; DELETE FROM session_sources;
                 INSERT INTO turns_fts(content, session_id, turn_id)
                 SELECT 'whole body', id, 0 FROM sessions;",
            )
            .unwrap();
        db.update_session_notes(SID, Some("keep this note"))
            .unwrap();
    }

    let healed = env.ingest(&source, false);
    assert_eq!(summary(&healed, "updated"), 1, "{healed}");
    env.assert_indexed_once(SID, 4);
    let notes: String = env
        .db()
        .conn()
        .query_row("SELECT notes FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(notes, "keep this note");
}

#[test]
fn unreadable_source_of_an_indexed_session_fails_once() {
    let env = Env::new();
    let source = env.source("-home-example-project", &transcript(4));
    env.ingest(&source, false);
    let before = env.snapshot();

    fs::write(&source, "not a transcript\n".repeat(200)).unwrap();
    let (ok, first) = env.try_ingest(&source, false);
    assert!(!ok, "{first}");
    assert_eq!(summary(&first, "errors"), 1, "{first}");

    let (ok, second) = env.try_ingest(&source, false);
    assert!(ok, "{second}");
    assert_eq!(summary(&second, "errors"), 0, "{second}");
    assert_eq!(summary(&second, "held"), 1);
    assert_eq!(second["errors"][0]["phase"], "parsing");
    assert_eq!(second["errors"][0]["session_id"], SID);
    assert_eq!(
        second["errors"][0]["message"],
        first["errors"][0]["message"]
    );
    assert_eq!(env.snapshot(), before);

    fs::write(&source, transcript(40)).unwrap();
    let repaired = env.ingest(&source, false);
    assert_eq!(summary(&repaired, "updated"), 1, "{repaired}");
    let settled = env.ingest(&source, false);
    assert_eq!(summary(&settled, "skipped"), 1, "{settled}");
    assert_eq!(summary(&settled, "held"), 0);
}

#[test]
fn file_not_named_for_its_session_can_hold_another_one() {
    const OTHER: &str = "55555555-5555-4555-8555-555555555555";
    let env = Env::new();
    let source = env
        .projects()
        .join("-home-example")
        .join("transcript.jsonl");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, transcript(8)).unwrap();
    env.ingest(&source, false);

    fs::write(&source, transcript(2).replace(SID, OTHER)).unwrap();
    let replaced = env.ingest(&source, false);
    assert_eq!(summary(&replaced, "ingested"), 1, "{replaced}");
    assert_eq!(summary(&replaced, "held"), 0);
    assert_eq!(env.turns(OTHER).len(), 2);
    assert_eq!(env.turns(SID).len(), 8);
}

#[test]
fn turns_rebuilt_from_the_vault_are_replaced_by_the_source() {
    let env = Env::new();
    let mut body = transcript(3);
    body.push_str(
        &json!({
            "type": "assistant", "sessionId": SID, "uuid": event_id(4),
            "parentUuid": event_id(3), "isSidechain": false,
            "cwd": "/home/example/workspace/project",
            "timestamp": "2025-01-01T00:00:04.000Z",
            "message": {"role": "assistant", "content": [
                {"type": "text", "text": "reading"},
                {"type": "tool_use", "id": "toolu_1", "name": "Read",
                 "input": {"file_path": "/home/example/a.txt"}}
            ]}
        })
        .to_string(),
    );
    body.push('\n');
    let source = env.source("-home-example-project", &body);
    env.ingest(&source, false);
    for name in ["index.sqlite", "index.sqlite-wal", "index.sqlite-shm"] {
        let _ = fs::remove_file(env.root().join(name));
    }
    let reindex = env
        .secall()
        .args(["reindex", "--from-vault", "--repair-missing-turns"])
        .output()
        .unwrap();
    assert!(reindex.status.success(), "{reindex:?}");
    let rebuilt = env.turns(SID);
    assert_eq!(rebuilt.len(), 4);
    env.db().update_session_notes(SID, Some("my note")).unwrap();

    let healed = env.ingest(&source, false);
    assert_eq!(summary(&healed, "updated"), 1, "{healed}");
    assert_eq!(summary(&healed, "held"), 0);
    let ids = |turns: &[(i64, i64, String)]| turns.iter().map(|t| t.0).collect::<Vec<_>>();
    assert_eq!(ids(&env.turns(SID)), ids(&rebuilt));
    assert_eq!(
        env.count("SELECT count(*) FROM turns WHERE digest IS NULL"),
        0
    );
    let settled = env.ingest(&source, false);
    assert_eq!(summary(&settled, "skipped"), 1, "{settled}");

    body.extend((5..=8).map(turn));
    fs::write(&source, &body).unwrap();
    let grown = env.ingest(&source, false);
    assert_eq!(summary(&grown, "updated"), 1, "{grown}");
    let turns = env.turns(SID);
    assert_eq!(ids(&turns[..4]), ids(&rebuilt));
    env.assert_indexed_once(SID, 8);
    let notes: String = env
        .db()
        .conn()
        .query_row("SELECT notes FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(notes, "my note");
}

fn codex_line(kind: &str, payload: Value, second: usize) -> String {
    json!({
        "timestamp": format!("2026-04-05T10:00:{second:02}Z"),
        "type": kind, "payload": payload
    })
    .to_string()
        + "\n"
}

#[test]
fn codex_session_keeps_turn_ids_until_it_changes() {
    let env = Env::new();
    let path = env
        .root()
        .join(".codex")
        .join("sessions")
        .join(format!("rollout-2026-04-05T10-00-00-{CODEX}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let message = |role: &str, kind: &str, text: &str| json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]});
    let mut body = codex_line(
        "session_meta",
        json!({"id": CODEX, "timestamp": "2026-04-05T10:00:00Z", "cwd": "/work/demo"}),
        0,
    );
    body += &codex_line(
        "response_item",
        message("user", "input_text", "list the files"),
        1,
    );
    body += &codex_line(
        "response_item",
        json!({"type": "function_call", "name": "shell", "call_id": "call-1",
               "arguments": "{\"command\":\"ls\"}"}),
        2,
    );
    fs::write(&path, &body).unwrap();

    let first = env.ingest(&path, false);
    assert_eq!(summary(&first, "ingested"), 1, "{first}");
    let original = env.turns(CODEX);
    assert_eq!(original.len(), 2);
    let before = env.snapshot();

    // Codex sessions never get an end time. That alone must not re-ingest.
    let second = env.ingest(&path, false);
    assert_eq!(summary(&second, "skipped"), 1, "{second}");
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(later)
        .unwrap();
    let touched = env.ingest(&path, false);
    assert_eq!(summary(&touched, "skipped"), 1, "{touched}");
    assert_eq!(env.turns(CODEX), original);
    let state = |snapshot: Vec<String>| -> Vec<String> {
        snapshot
            .into_iter()
            .filter(|row| !row.contains(".jsonl"))
            .collect()
    };
    assert_eq!(state(env.snapshot()), state(before));

    // The tool result and the answer both land in the turn that was last.
    body += &codex_line(
        "response_item",
        json!({"type": "function_call_output", "call_id": "call-1", "output": "a.rs"}),
        3,
    );
    body += &codex_line(
        "response_item",
        message("assistant", "output_text", "found pineapple"),
        4,
    );
    body += &codex_line("response_item", message("user", "input_text", "thanks"), 5);
    fs::write(&path, &body).unwrap();
    let grown = env.ingest(&path, false);
    assert_eq!(summary(&grown, "updated"), 1, "{grown}");
    let turns = env.turns(CODEX);
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0], original[0]);
    assert_eq!(turns[1].0, original[1].0);
    assert_eq!(turns[1].2, "found pineapple");
    env.assert_indexed_once(CODEX, 3);
    assert_eq!(
        env.count(
            "SELECT count(*) FROM turns_fts WHERE turns_fts MATCH 'pineapple' AND turn_id = 1"
        ),
        1
    );
}

/// A Codex child thread starts with its own metadata and then a copy of the
/// parent's, so the parser gives it the parent's ID.
#[test]
fn codex_child_thread_never_rewrites_its_parent() {
    const CHILD: &str = "66666666-6666-4666-8666-666666666666";
    let message = |text: &str, second| {
        let role = if second % 2 == 1 { "user" } else { "assistant" };
        let kind = if role == "user" {
            "input_text"
        } else {
            "output_text"
        };
        codex_line(
            "response_item",
            json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]}),
            second,
        )
    };
    let parent_meta = codex_line(
        "session_meta",
        json!({"id": CODEX, "timestamp": "2026-04-05T10:00:00Z", "cwd": "/work/demo"}),
        0,
    );
    let parent_body: String = (1..=6)
        .map(|n| message(&format!("parent {n}"), n))
        .collect();
    let child_meta = codex_line(
        "session_meta",
        json!({"id": CHILD, "forked_from_id": CODEX, "timestamp": "2026-04-05T11:00:00Z",
               "cwd": "/work/demo"}),
        0,
    );
    let child_body: String = (1..=4).map(|n| message(&format!("child {n}"), n)).collect();

    for sources_recorded in [true, false] {
        let env = Env::new();
        let sessions = env.root().join(".codex").join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let parent = sessions.join(format!("rollout-2026-04-05T10-00-00-{CODEX}.jsonl"));
        let child = sessions.join(format!("rollout-2026-04-05T11-00-00-{CHILD}.jsonl"));
        fs::write(&parent, format!("{parent_meta}{parent_body}")).unwrap();
        env.ingest(&parent, false);
        if !sources_recorded {
            // As after an upgrade, before any source was recorded.
            env.db()
                .conn()
                .execute_batch("DELETE FROM session_sources")
                .unwrap();
        }
        let before = env.snapshot();
        fs::write(&child, format!("{child_meta}{parent_meta}{child_body}")).unwrap();

        for force in [false, true, false] {
            let report = env.ingest(&child, force);
            assert_eq!(summary(&report, "held"), 1, "{report}");
            assert_eq!(summary(&report, "updated"), 0, "{report}");
            let message = report["errors"][0]["message"].as_str().unwrap();
            assert!(
                message.contains(&format!("named for session {CHILD}")),
                "{message}"
            );
            assert!(!message.contains("--force"), "{message}");
            assert_eq!(env.snapshot(), before);
        }
        assert_eq!(env.turns(CODEX)[5].2, "parent 6");
        assert_eq!(env.count("SELECT count(*) FROM sessions"), 1);
    }
}
