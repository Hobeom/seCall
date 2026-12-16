//! `ingest.claude_fork_history = "full"`: a fork is the session named by its
//! file and keeps every turn of it, inherited history included.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use secall_core::store::Database;
use serde_json::{json, Value};

const ROOT: &str = "11111111-1111-4111-8111-111111111111";
const CHILD: &str = "22222222-2222-4222-8222-222222222222";
const GRANDCHILD: &str = "33333333-3333-4333-8333-333333333333";
const NO_OWN: &str = "44444444-4444-4444-8444-444444444444";
const PROJECT: &str = "-home-example-workspace-garden";

fn event_id(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

/// Event `n` follows `parent`. Odd events are the user's.
fn record(sid: &str, n: u32, parent: Option<u32>, content: Value) -> Value {
    let role = if n % 2 == 1 { "user" } else { "assistant" };
    json!({
        "type": role, "sessionId": sid, "uuid": event_id(n),
        "parentUuid": parent.map(event_id), "isSidechain": false,
        "cwd": "/home/example/workspace/garden",
        "timestamp": format!("2025-01-01T00:00:{n:02}.000Z"),
        "message": {"role": role, "content": content}
    })
}

fn say(sid: &str, n: u32, parent: Option<u32>, text: &str) -> Value {
    let content = if n % 2 == 1 {
        json!(text)
    } else {
        json!([{"type": "text", "text": text}])
    };
    record(sid, n, parent, content)
}

const ROOT_TEXT: [&str; 6] = [
    "Plan the garden.",
    "Which bed?",
    "The north bed.",
    "North bed planned.",
    "Add a path.",
    "Path added.",
];
const CHILD_TEXT: [&str; 4] = [
    "The south bed.",
    "South bed planned.",
    "Water it.",
    "Watered.",
];
const GRANDCHILD_TEXT: [&str; 2] = ["Add tulips.", "Tulips added."];

/// The first `turns` events of the root session.
fn root(turns: u32) -> Vec<Value> {
    (1..=turns)
        .map(|n| say(ROOT, n, (n > 1).then(|| n - 1), ROOT_TEXT[n as usize - 1]))
        .collect()
}

/// Forked from the root after its second event, with `own` events of its own.
fn child(own: u32) -> Vec<Value> {
    let mut events = root(2);
    events.extend((0..own).map(|i| {
        let parent = if i == 0 { 2 } else { 10 + i };
        say(CHILD, 11 + i, Some(parent), CHILD_TEXT[i as usize])
    }));
    events
}

/// Forked from the child after its second own event.
fn grandchild() -> Vec<Value> {
    let mut events = child(2);
    events.push(say(GRANDCHILD, 21, Some(12), GRANDCHILD_TEXT[0]));
    events.push(say(GRANDCHILD, 22, Some(21), GRANDCHILD_TEXT[1]));
    events
}

fn jsonl(events: &[Value]) -> String {
    events.iter().map(|e| format!("{e}\n")).collect()
}

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new(full: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = "[search]\ntokenizer = \"lindera\"\n".to_string();
        if full {
            config.push_str("[ingest]\nclaude_fork_history = \"full\"\n");
        }
        fs::write(dir.path().join("config.toml"), config).unwrap();
        Self { dir }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn projects(&self) -> PathBuf {
        self.root().join(".claude").join("projects")
    }

    fn write_in(&self, project: &str, sid: &str, text: &str) -> PathBuf {
        let path = self.projects().join(project).join(format!("{sid}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    fn write(&self, sid: &str, events: &[Value]) -> PathBuf {
        self.write_in(PROJECT, sid, &jsonl(events))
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

    /// One file, or the projects directory. A directory ingest also lists every
    /// file as a Codex candidate, and that copy adds to `skipped`.
    fn try_ingest(&self, source: Option<&Path>) -> (bool, Value) {
        let output = self
            .secall()
            .arg("ingest")
            .arg(source.map_or_else(|| self.projects(), Path::to_path_buf))
            .args(["--no-semantic", "--no-embed", "--format", "json"])
            .output()
            .unwrap();
        let report =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"));
        (output.status.success(), report)
    }

    fn ingest(&self, source: &Path) -> Value {
        clean(self.try_ingest(Some(source)))
    }

    fn ingest_projects(&self) -> Value {
        clean(self.try_ingest(None))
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

    fn contents(&self, session: &str) -> Vec<String> {
        self.turns(session).into_iter().map(|t| t.2).collect()
    }

    fn note(&self, session: &str) -> String {
        let rel = self.db().get_session_vault_path(session).unwrap().unwrap();
        fs::read_to_string(self.root().join("vault").join(rel)).unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.db().conn().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// Rows and notes, without the values that depend on when or in which
    /// order a session was written: row IDs and ingest times.
    fn state(&self) -> Vec<String> {
        let db = self.db();
        let mut state = Vec::new();
        for sql in [
            "SELECT session_id, turn_index, role, timestamp, content, thinking, tokens_in,
                    tokens_out, tool_names, has_tool, digest, output_digest FROM turns",
            "SELECT id, agent, project, start_time, end_time, turn_count, tokens_in, tokens_out,
                    tools_used, vault_path, session_type FROM sessions",
            "SELECT session_id, turn_id, content FROM turns_fts",
            "SELECT * FROM claude_forks",
        ] {
            let mut stmt = db.conn().prepare(sql).unwrap();
            let columns = stmt.column_count();
            let mut rows = stmt.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let values: Vec<String> = (0..columns)
                    .map(|i| format!("{:?}", row.get_ref(i).unwrap()))
                    .collect();
                state.push(values.join("|"));
            }
        }
        for entry in walkdir::WalkDir::new(self.root().join("vault/raw")) {
            let entry = entry.unwrap();
            if entry.file_type().is_file() {
                state.push(fs::read_to_string(entry.path()).unwrap());
            }
        }
        state.sort();
        state
    }
}

fn clean((ok, report): (bool, Value)) -> Value {
    assert!(ok, "{report}");
    assert_eq!(report["summary"]["errors"], 0, "{report}");
    assert_eq!(report["summary"]["held"], 0, "{report}");
    report
}

fn summary(report: &Value, key: &str) -> u64 {
    report["summary"][key].as_u64().unwrap()
}

/// Every text of `events`, in order.
fn texts(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .map(|e| {
            let content = &e["message"]["content"];
            content
                .as_str()
                .or_else(|| content[0]["text"].as_str())
                .unwrap()
                .to_string()
        })
        .collect()
}

fn assert_full_note(note: &str, session: &str, events: &[Value]) {
    assert!(note.contains(&format!("session_id: {session}")), "{note}");
    assert!(!note.contains("claude_fork"), "{note}");
    assert!(!note.contains("secall get"), "{note}");
    for text in texts(events) {
        assert!(note.contains(&text), "{text} missing in {note}");
    }
    assert!(
        note.contains(&format!("\nturns: {}\n", events.len())),
        "{note}"
    );
}

#[test]
fn fork_is_the_session_named_by_its_file_with_every_turn() {
    let env = Env::new(true);
    env.write(ROOT, &root(4));
    env.write(CHILD, &child(2));
    let report = env.ingest_projects();
    assert_eq!(summary(&report, "ingested"), 2, "{report}");

    assert_eq!(env.contents(ROOT), texts(&root(4)));
    assert_eq!(env.contents(CHILD), texts(&child(2)));
    assert_eq!(env.count("SELECT count(*) FROM claude_forks"), 0);
    assert_full_note(&env.note(ROOT), ROOT, &root(4));
    assert_full_note(&env.note(CHILD), CHILD, &child(2));
    for (word, sessions) in [("garden", 2), ("north", 1), ("south", 1)] {
        let hits = env.count(&format!(
            "SELECT count(DISTINCT session_id) FROM turns_fts WHERE turns_fts MATCH '{word}'"
        ));
        assert_eq!(hits, sessions, "{word}");
    }

    let before = env.state();
    let again = env.ingest_projects();
    assert_eq!(summary(&again, "ingested") + summary(&again, "updated"), 0);
    assert_eq!(env.state(), before);
}

#[test]
fn nested_fork_is_indexed_in_full() {
    let env = Env::new(true);
    env.write(ROOT, &root(4));
    env.write(CHILD, &child(2));
    env.write(GRANDCHILD, &grandchild());
    let report = env.ingest_projects();
    assert_eq!(summary(&report, "ingested"), 3, "{report}");
    assert_eq!(env.contents(GRANDCHILD), texts(&grandchild()));
    assert_eq!(env.contents(CHILD), texts(&child(2)));
    assert_eq!(env.contents(ROOT), texts(&root(4)));
    assert_eq!(env.count("SELECT count(*) FROM claude_forks"), 0);
    assert_full_note(&env.note(GRANDCHILD), GRANDCHILD, &grandchild());
}

#[test]
fn fork_taken_during_a_tool_call_keeps_its_own_result() {
    let call = json!([{"type": "tool_use", "id": "toolu_read", "name": "Read",
        "input": {"file_path": "notes.txt"}}]);
    let result =
        |text: &str| json!([{"type": "tool_result", "tool_use_id": "toolu_read", "content": text}]);
    let parent = vec![
        say(ROOT, 1, None, "Read the notes."),
        record(ROOT, 2, Some(1), call),
        record(ROOT, 3, Some(2), result("parent result")),
        say(ROOT, 4, Some(3), "Parent summary."),
    ];
    let mut fork = parent[..2].to_vec();
    fork.push(record(CHILD, 31, Some(2), result("fork result")));
    fork.push(say(CHILD, 32, Some(31), "Fork summary."));

    let env = Env::new(true);
    env.write(ROOT, &parent);
    let path = env.write(CHILD, &fork);
    let shared = secall_core::ingest::claude::parse_with_fork(&path).unwrap_err();
    assert!(shared.to_string().contains("crosses"), "{shared}");

    env.ingest_projects();
    assert_eq!(
        env.contents(ROOT),
        ["Read the notes.", "", "Parent summary."]
    );
    assert_eq!(
        env.contents(CHILD),
        ["Read the notes.", "", "Fork summary."]
    );
    let (parent_note, fork_note) = (env.note(ROOT), env.note(CHILD));
    assert!(parent_note.contains("parent result") && !parent_note.contains("fork result"));
    assert!(fork_note.contains("fork result") && !fork_note.contains("parent result"));
    assert!(!fork_note.contains("claude_fork"), "{fork_note}");
}

#[test]
fn fork_without_records_of_its_own_is_indexed_under_its_name() {
    let env = Env::new(true);
    let parent = env.write(ROOT, &root(4));
    env.ingest(&parent);
    let before = env.turns(ROOT);
    let mut copy = root(2);
    copy.push(json!({"type": "queue-operation", "sessionId": ROOT}));
    let path = env.write(NO_OWN, &copy);
    let shared = secall_core::ingest::claude::parse_with_fork(&path).unwrap();
    assert_eq!(shared.0.id, ROOT);

    let report = env.ingest_projects();
    assert_eq!(summary(&report, "ingested"), 1, "{report}");
    assert_eq!(env.contents(NO_OWN), texts(&root(2)));
    assert_eq!(env.turns(ROOT), before);
    assert_full_note(&env.note(NO_OWN), NO_OWN, &root(2));
}

#[test]
fn rows_indexed_before_the_upgrade_are_adopted_then_grow() {
    let env = Env::new(true);
    env.write(ROOT, &root(4));
    let fork = env.write(CHILD, &child(2));
    env.ingest_projects();
    let original = env.turns(CHILD);
    // What the schema migration leaves of rows an older version wrote.
    env.db()
        .conn()
        .execute_batch(
            "UPDATE turns SET digest = NULL, output_digest = NULL;
             DELETE FROM session_sources; DELETE FROM claude_sources;",
        )
        .unwrap();

    let adopted = env.ingest_projects();
    assert_eq!(summary(&adopted, "ingested"), 0, "{adopted}");
    assert_eq!(summary(&adopted, "updated"), 0, "{adopted}");
    assert_eq!(env.turns(CHILD), original);
    assert_eq!(
        env.count("SELECT count(*) FROM turns WHERE digest IS NULL"),
        0
    );

    fs::write(&fork, jsonl(&child(4))).unwrap();
    let grown = env.ingest_projects();
    assert_eq!(summary(&grown, "updated"), 1, "{grown}");
    let turns = env.turns(CHILD);
    assert_eq!(turns[..4], original[..]);
    assert_eq!(turns.len(), 6);
    let newest = original.iter().map(|t| t.0).max().unwrap();
    assert!(turns[4..].iter().all(|t| t.0 > newest), "{turns:?}");
    assert_eq!(env.contents(CHILD), texts(&child(4)));
    assert_eq!(env.count("SELECT count(*) FROM turns"), 4 + 6);
}

#[test]
fn ingest_order_does_not_change_the_result() {
    let files = [
        (ROOT, root(4)),
        (CHILD, child(2)),
        (GRANDCHILD, grandchild()),
    ];
    let mut states = Vec::new();
    for reversed in [false, true] {
        let env = Env::new(true);
        let mut order: Vec<_> = files.iter().collect();
        if reversed {
            order.reverse();
        }
        for (sid, events) in order {
            let report = env.ingest(&env.write(sid, events));
            assert_eq!(summary(&report, "ingested"), 1, "{report}");
        }
        states.push(env.state());
    }
    assert_eq!(states[0], states[1]);
}

#[test]
fn parent_grows_after_its_child_without_trim_or_hold() {
    let env = Env::new(true);
    env.ingest(&env.write(CHILD, &child(2)));
    let parent = env.write(ROOT, &root(4));
    env.ingest(&parent);
    let (child_rows, parent_rows) = (env.turns(CHILD), env.turns(ROOT));
    assert_eq!(parent_rows.len(), 4);

    fs::write(&parent, jsonl(&root(6))).unwrap();
    let grown = env.ingest(&parent);
    assert_eq!(summary(&grown, "updated"), 1, "{grown}");
    assert_eq!(env.turns(ROOT)[..4], parent_rows[..]);
    assert_eq!(env.contents(ROOT), texts(&root(6)));
    assert_eq!(env.turns(CHILD), child_rows);
    assert_eq!(env.count("SELECT count(*) FROM claude_forks"), 0);
}

#[test]
fn copies_of_a_fork_in_two_projects_give_the_longest_in_either_order() {
    let long = jsonl(&child(2));
    let short: String = long.lines().take(3).map(|l| format!("{l}\n")).collect();

    // One run over both: the directory walk may return either copy first.
    for (long_dir, short_dir) in [("-a-garden", "-b-garden"), ("-b-garden", "-a-garden")] {
        let env = Env::new(true);
        env.write_in(long_dir, CHILD, &long);
        env.write_in(short_dir, CHILD, &short);
        for run in 0..2 {
            let report = env.ingest_projects();
            assert_eq!(summary(&report, "ingested"), 1 - run, "{report}");
            assert_eq!(summary(&report, "updated"), 0, "{report}");
            assert_eq!(env.contents(CHILD), texts(&child(2)));
        }
    }

    // The shorter copy was indexed first, from an earlier run.
    for short_first in [true, false] {
        let env = Env::new(true);
        let short = env.write_in("-a-garden", CHILD, &short);
        let long = env.write_in("-b-garden", CHILD, &long);
        let (first, second) = if short_first {
            (&short, &long)
        } else {
            (&long, &short)
        };
        env.ingest(first);
        let report = env.ingest(second);
        let expected = if short_first { "updated" } else { "skipped" };
        assert_eq!(summary(&report, expected), 1, "{report}");
        let report = env.ingest_projects();
        assert_eq!(
            summary(&report, "ingested") + summary(&report, "updated"),
            0
        );
        assert_eq!(env.contents(CHILD), texts(&child(2)));
    }
}

#[test]
fn fork_lineage_indexed_in_shared_mode_is_left_alone() {
    let set_mode = |env: &Env, mode: &str| {
        env.secall()
            .args(["config", "set", "ingest.claude_fork_history", mode])
            .output()
            .unwrap()
    };

    // Parent first: the parent owns the common turns and the child keeps its own.
    let env = Env::new(false);
    let parent = env.write(ROOT, &root(4));
    let fork = env.write(CHILD, &child(2));
    env.ingest(&parent);
    env.ingest(&fork);
    assert_eq!(env.contents(CHILD), &CHILD_TEXT[..2]);
    assert_eq!(env.count("SELECT count(*) FROM claude_forks"), 1);
    assert!(set_mode(&env, "full").status.success());
    let before = env.state();

    fs::write(&parent, jsonl(&root(6))).unwrap();
    fs::write(&fork, jsonl(&child(4))).unwrap();
    let (_, first) = env.try_ingest(None);
    assert_eq!(summary(&first, "errors"), 2, "{first}");
    assert_eq!(env.state(), before);
    let (ok, second) = env.try_ingest(None);
    assert!(ok, "{second}");
    assert_eq!(summary(&second, "held"), 2, "{second}");
    assert_eq!(summary(&second, "errors"), 0, "{second}");
    for error in second["errors"].as_array().unwrap() {
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("claude_fork_history"), "{message}");
    }
    assert_eq!(env.state(), before);

    // Child first: the child owns the common turns. Its parent arrives later.
    let env = Env::new(false);
    env.ingest(&env.write(CHILD, &child(2)));
    assert!(set_mode(&env, "full").status.success());
    let before = env.state();
    let (_, report) = env.try_ingest(Some(&env.write(ROOT, &root(4))));
    assert_eq!(summary(&report, "errors"), 1, "{report}");
    assert_eq!(report["errors"][0]["session_id"], ROOT, "{report}");
    assert_eq!(env.state(), before);
}

#[test]
fn a_config_that_does_not_parse_stops_ingest_before_any_write() {
    let env = Env::new(false);
    let config = env.root().join("config.toml");
    fs::write(&config, "[ingest]\nclaude_fork_history = \"Full\"\n").unwrap();
    env.write(ROOT, &root(2));
    let output = env
        .secall()
        .arg("ingest")
        .arg(env.projects())
        .args(["--no-semantic", "--no-embed", "--format", "json"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&config.display().to_string()), "{output:?}");
    assert!(!env.root().join("index.sqlite").exists());
    assert!(!env.root().join("vault").exists());
}

#[test]
fn config_set_accepts_only_shared_or_full() {
    let env = Env::new(false);
    let config = env.root().join("config.toml");
    let set = |mode: &str| {
        env.secall()
            .args(["config", "set", "ingest.claude_fork_history", mode])
            .output()
            .unwrap()
    };
    assert!(set("full").status.success());
    let text = fs::read_to_string(&config).unwrap();
    assert!(text.contains("claude_fork_history = \"full\""), "{text}");
    for bad in ["own", "Full", ""] {
        let output = set(bad);
        assert!(!output.status.success(), "{bad}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("shared or full"),
            "{output:?}"
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), text);
    }
    assert!(set("shared").status.success());
    let text = fs::read_to_string(&config).unwrap();
    assert!(!text.contains("claude_fork_history"), "{text}");
}
