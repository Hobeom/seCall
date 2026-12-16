//! Codex compresses a rollout it no longer writes to: `<name>.jsonl` becomes
//! `<name>.jsonl.zst`. The compressed file is the same source as the rollout.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use secall_core::store::Database;
use serde_json::{json, Value};

const ID: &str = "019d0002-0000-7000-8000-000000000001";

/// A word only turn `n` contains. Letters only, so that it stays one token.
fn word(n: usize) -> String {
    let letters: String = n
        .to_string()
        .bytes()
        .map(|d| char::from(d - b'0' + b'a'))
        .collect();
    format!("zz{letters}")
}

fn line(second: usize, kind: &str, payload: Value) -> String {
    json!({
        "timestamp": format!("2026-12-01T10:{:02}:{:02}Z", second / 60, second % 60),
        "type": kind, "payload": payload
    })
    .to_string()
        + "\n"
}

/// A rollout of `turns` messages, the user's and the assistant's in turn.
/// Each repeats one word, so the compressed form of a rollout is smaller than
/// the plain form of half of it.
fn rollout(turns: usize) -> String {
    let mut body = line(
        0,
        "session_meta",
        json!({"id": ID, "timestamp": "2026-12-01T10:00:00Z", "cwd": "/home/example/project"}),
    );
    for n in 1..=turns {
        let (role, kind) = if n % 2 == 1 {
            ("user", "input_text")
        } else {
            ("assistant", "output_text")
        };
        let text = format!("message {} {}", word(n), "again ".repeat(300));
        body += &line(
            n,
            "response_item",
            json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]}),
        );
    }
    body
}

fn summary(report: &Value, key: &str) -> u64 {
    report["summary"][key].as_u64().unwrap()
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

    /// The rollout's path in the folder of day `day`.
    fn rollout_path(&self, day: &str, compressed: bool) -> PathBuf {
        let extension = if compressed { "jsonl.zst" } else { "jsonl" };
        self.root()
            .join(".codex/sessions/2026/12")
            .join(day)
            .join(format!("rollout-2026-12-01T10-00-00-{ID}.{extension}"))
    }

    fn write(&self, path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if path.extension().is_some_and(|e| e == "zst") {
            fs::write(path, zstd::encode_all(body.as_bytes(), 3).unwrap()).unwrap();
        } else {
            fs::write(path, body).unwrap();
        }
    }

    /// What Codex does: write `body` compressed beside the rollout, then
    /// remove the rollout.
    fn compress(&self, plain: &Path, body: &str) -> PathBuf {
        let compressed = plain.with_extension("jsonl.zst");
        self.write(&compressed, body);
        fs::remove_file(plain).unwrap();
        compressed
    }

    /// Ingest `target`, or every rollout as `--auto` finds them.
    fn ingest(&self, target: Option<&Path>, force: bool) -> Value {
        let root = self.root();
        let mut command = Command::new(env!("CARGO_BIN_EXE_secall"));
        command
            .current_dir(root)
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("SECALL_CONFIG_PATH", root.join("config.toml"))
            .env("SECALL_VAULT_PATH", root.join("vault"))
            .env("SECALL_DB_PATH", root.join("index.sqlite"))
            .arg("ingest");
        match target {
            Some(path) => command.arg(path),
            None => command.arg("--auto"),
        };
        let output = command
            .args(force.then_some("--force"))
            .args(["--no-semantic", "--no-embed", "--format", "json"])
            .output()
            .unwrap();
        let report: Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"));
        assert!(output.status.success(), "{report}");
        assert_eq!(summary(&report, "errors"), 0, "{report}");
        report
    }

    fn db(&self) -> Database {
        Database::open(&self.root().join("index.sqlite")).unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.db().conn().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// `(turns.id, turn_index, content, digest)` of every turn.
    fn turns(&self) -> Vec<(i64, i64, String, Option<String>)> {
        let db = self.db();
        let mut stmt = db
            .conn()
            .prepare("SELECT id, turn_index, content, digest FROM turns ORDER BY turn_index")
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    /// `(source_path, size, turn_count)` the next run compares against.
    fn source(&self) -> (String, u64, i64) {
        self.db()
            .conn()
            .query_row(
                "SELECT source_path, size, turn_count FROM session_sources",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    }

    /// Every indexed row and vault file, and the recorded source if asked.
    fn snapshot(&self, with_source: bool) -> Vec<String> {
        let db = self.db();
        let mut queries = vec![
            "SELECT id, session_id, turn_index, role, timestamp, content, digest, output_digest FROM turns ORDER BY id",
            "SELECT id, end_time, turn_count, tokens_in, tokens_out, tools_used, vault_path, ingested_at FROM sessions ORDER BY id",
            "SELECT rowid, session_id, turn_id, content FROM turns_fts ORDER BY rowid",
        ];
        if with_source {
            queries.push("SELECT session_id, source_path, size, mtime_ns, turn_count, updated_at FROM session_sources");
        }
        let mut state = Vec::new();
        for sql in queries {
            let mut stmt = db.conn().prepare(sql).unwrap();
            let columns = stmt.column_count();
            let mut rows = stmt.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let values: Vec<String> = (0..columns)
                    .map(|i| {
                        let value = row.get_ref(i).unwrap();
                        value
                            .as_str()
                            .map_or_else(|_| format!("{value:?}"), str::to_owned)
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
        state
    }
}

#[test]
fn compressed_rollout_is_the_source_it_was_compressed_from() {
    let env = Env::new();
    let plain = env.rollout_path("01", false);
    env.write(&plain, &rollout(4));
    assert_eq!(summary(&env.ingest(Some(&plain), false), "ingested"), 1);
    let indexed = env.snapshot(false);

    let compressed = env.compress(&plain, &rollout(4));
    let report = env.ingest(None, false);
    assert_eq!(summary(&report, "skipped"), 1, "{report}");
    for key in ["ingested", "updated", "held"] {
        assert_eq!(summary(&report, key), 0, "{report}");
    }
    assert_eq!(env.snapshot(false), indexed);
    let size = fs::metadata(&compressed).unwrap().len();
    assert_eq!(env.source(), (compressed.display().to_string(), size, 4));
    assert_eq!(env.count("SELECT count(*) FROM held_sources"), 0);

    // Unchanged from here on, so it is skipped without being read.
    let settled = env.snapshot(true);
    let again = env.ingest(None, false);
    assert_eq!(summary(&again, "skipped"), 1, "{again}");
    assert_eq!(env.snapshot(true), settled);
}

#[test]
fn sessions_indexed_before_the_upgrade_are_adopted_from_a_compressed_rollout() {
    let env = Env::new();
    let plain = env.rollout_path("01", false);
    env.write(&plain, &rollout(4));
    env.ingest(Some(&plain), false);
    let original = env.turns();
    env.db()
        .conn()
        .execute_batch(
            "UPDATE turns SET digest = NULL, output_digest = NULL; DELETE FROM session_sources;",
        )
        .unwrap();

    let compressed = env.compress(&plain, &rollout(4));
    let report = env.ingest(None, false);
    assert_eq!(summary(&report, "skipped"), 1, "{report}");
    assert_eq!(summary(&report, "held"), 0);
    // The digests come back as the plain rollout gave them.
    assert_eq!(env.turns(), original);
    assert_eq!(
        env.count("SELECT count(*) FROM turns WHERE output_digest IS NULL"),
        0
    );
    assert_eq!(env.source().0, compressed.display().to_string());
}

#[test]
fn rollout_that_grew_before_compression_gets_only_its_new_turns() {
    let env = Env::new();
    let plain = env.rollout_path("01", false);
    env.write(&plain, &rollout(4));
    env.ingest(Some(&plain), false);
    let original = env.turns();
    let indexed_size = fs::metadata(&plain).unwrap().len();

    let compressed = env.compress(&plain, &rollout(8));
    assert!(fs::metadata(&compressed).unwrap().len() < indexed_size);
    let report = env.ingest(None, false);
    assert_eq!(summary(&report, "updated"), 1, "{report}");
    assert_eq!(summary(&report, "held"), 0);
    let turns = env.turns();
    assert_eq!(turns.len(), 8);
    assert_eq!(turns[..4], original[..]);
    assert_eq!(
        env.count(&format!(
            "SELECT count(*) FROM turns_fts WHERE turns_fts MATCH '{}'",
            word(8)
        )),
        1
    );
    assert_eq!(env.count("SELECT turn_count FROM sessions"), 8);
    assert_eq!(env.source().2, 8);

    let settled = env.snapshot(true);
    let again = env.ingest(None, false);
    assert_eq!(summary(&again, "skipped"), 1, "{again}");
    assert_eq!(env.snapshot(true), settled);
}

#[test]
fn shorter_compressed_copy_is_held_even_with_force() {
    let env = Env::new();
    let current = env.rollout_path("02", false);
    env.write(&current, &rollout(8));
    env.ingest(Some(&current), false);
    let indexed = env.snapshot(true);

    // An older copy elsewhere. Compressed, it is smaller than any plain copy.
    let older = env.rollout_path("01", true);
    env.write(&older, &rollout(4));
    for force in [false, true, false] {
        let report = env.ingest(Some(&older), force);
        assert_eq!(summary(&report, "held"), 1, "{report}");
        assert_eq!(summary(&report, "updated"), 0, "{report}");
        let message = report["errors"][0]["message"].as_str().unwrap();
        assert!(message.contains("4 turns"), "{message}");
        assert!(!message.contains("--force"), "{message}");
        assert_eq!(env.snapshot(true), indexed);
    }
}

#[test]
fn both_forms_give_one_session_in_either_walk_order() {
    // Codex writes the compressed copy beside the rollout before removing it.
    let env = Env::new();
    let plain = env.rollout_path("01", false);
    env.write(&plain, &rollout(8));
    env.write(&env.rollout_path("01", true), &rollout(8));
    let report = env.ingest(None, false);
    assert_eq!(summary(&report, "ingested"), 1, "{report}");
    assert_eq!(summary(&report, "held"), 0);
    assert_eq!(env.source().0, plain.display().to_string());

    // Copies in two folders reach the duplicate check together. The one that
    // holds more wins, and the path breaks a tie.
    for (plain_day, compressed_day) in [("01", "02"), ("02", "01")] {
        for (plain_turns, compressed_turns) in [(8, 8), (4, 8), (8, 4)] {
            let env = Env::new();
            let plain = env.rollout_path(plain_day, false);
            let compressed = env.rollout_path(compressed_day, true);
            env.write(&plain, &rollout(plain_turns));
            env.write(&compressed, &rollout(compressed_turns));
            let report = env.ingest(None, false);
            assert_eq!(summary(&report, "ingested"), 1, "{report}");
            assert_eq!(summary(&report, "skipped"), 1, "{report}");
            assert_eq!(summary(&report, "held"), 0, "{report}");
            assert_eq!(env.turns().len(), plain_turns.max(compressed_turns));
            let kept = match compressed_turns.cmp(&plain_turns) {
                std::cmp::Ordering::Greater => &compressed,
                std::cmp::Ordering::Equal if compressed_day < plain_day => &compressed,
                _ => &plain,
            };
            assert_eq!(env.source().0, kept.display().to_string(), "{report}");
        }
    }
}

#[test]
fn either_form_ingested_first_gives_the_same_session() {
    let mut results = Vec::new();
    for compressed_first in [true, false] {
        let env = Env::new();
        let plain = env.rollout_path("01", false);
        let compressed = env.rollout_path("01", true);
        env.write(&plain, &rollout(8));
        env.write(&compressed, &rollout(8));
        let order = if compressed_first {
            [&compressed, &plain]
        } else {
            [&plain, &compressed]
        };
        let first = env.ingest(Some(order[0]), false);
        assert_eq!(summary(&first, "ingested"), 1, "{first}");
        for report in [env.ingest(Some(order[1]), false), env.ingest(None, false)] {
            assert_eq!(summary(&report, "skipped"), 1, "{report}");
            assert_eq!(summary(&report, "held"), 0, "{report}");
        }
        let (path, ..) = env.source();
        let path = Path::new(&path)
            .strip_prefix(env.root())
            .unwrap()
            .to_owned();
        results.push((env.turns(), path));
    }
    assert_eq!(results[0], results[1]);
}
