use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use secall_core::store::Database;
use serde_json::{json, Value};

const PARENT: &str = "12345678-1111-4111-8111-111111111111";
const SUBAGENT: &str = "316f171d-a793-8dce-8302-548843ee26e4";
const WORKFLOW_AGENT: &str = "1a9ac62c-d14d-842f-91e6-44b40c5b5c77";

fn transcript(sidechain: bool, question: &str, answer: &str) -> String {
    let mut text = String::new();
    for (n, role, content) in [
        (0, "user", json!(question)),
        (1, "assistant", json!([{"type": "text", "text": answer}])),
    ] {
        let record = json!({
            "type": role, "sessionId": PARENT, "isSidechain": sidechain,
            "uuid": format!("00000000-0000-4000-8000-{n:012}"),
            "cwd": "/home/example/workspace/project",
            "timestamp": format!("2025-01-01T00:00:0{n}.000Z"),
            "message": {"role": role, "content": content}
        });
        text.push_str(&format!("{record}\n"));
    }
    text
}

fn write_projects(root: &Path) -> PathBuf {
    let projects = root.join(".claude").join("projects");
    let project = projects.join("-home-example-workspace-project");
    let subagents = project.join(PARENT).join("subagents");
    let workflow = subagents.join("workflows").join("wf_1");
    fs::create_dir_all(&workflow).unwrap();
    for (path, text) in [
        (
            project.join(format!("{PARENT}.jsonl")),
            transcript(false, "Which pelican?", "The brown pelican."),
        ),
        (
            subagents.join("agent-shared.jsonl"),
            transcript(true, "Count the walrus herd.", "Twelve walrus."),
        ),
        (
            subagents.join("agent-shared.meta.json"),
            r#"{"agentType":"general-purpose"}"#.to_string(),
        ),
        (
            workflow.join("agent-flow.jsonl"),
            transcript(true, "Map the heron colony.", "Three heron nests."),
        ),
        (
            workflow.join("journal.jsonl"),
            "{\"type\":\"launched\"}\n".to_string(),
        ),
    ] {
        fs::write(path, text).unwrap();
    }
    projects
}

fn secall(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_secall"));
    cmd.current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("SECALL_CONFIG_PATH", root.join("config.toml"))
        .env("SECALL_VAULT_PATH", root.join("vault"))
        .env("SECALL_DB_PATH", root.join("index.sqlite"))
        .args(["--format", "json"]);
    cmd
}

fn json_output(cmd: &mut Command) -> Value {
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn ingest(root: &Path, source: &Path) -> Value {
    let report = json_output(
        secall(root)
            .arg("ingest")
            .arg(source)
            .args(["--no-semantic", "--no-embed"]),
    );
    assert_eq!(report["summary"]["errors"], 0, "{report}");
    report
}

fn recall(root: &Path, word: &str) -> Vec<String> {
    let hits = json_output(secall(root).args(["recall", "--lex", word]));
    let ids: BTreeSet<String> = hits
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["session_id"].as_str().unwrap().to_string())
        .collect();
    ids.into_iter().collect()
}

fn session_ids(root: &Path) -> Vec<String> {
    let db = Database::open(&root.join("index.sqlite")).unwrap();
    let mut stmt = db
        .conn()
        .prepare("SELECT id FROM sessions ORDER BY id")
        .unwrap();
    let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

#[test]
fn subagent_named_relative_to_its_directory_keeps_its_own_id() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let project = write_projects(root).join("-home-example-workspace-project");

    let report = json_output(
        secall(root)
            .current_dir(project.join(PARENT).join("subagents"))
            .args(["ingest", "agent-shared.jsonl"])
            .args(["--no-semantic", "--no-embed"]),
    );
    assert_eq!(report["summary"]["ingested"], 1, "{report}");
    assert_eq!(session_ids(root), [SUBAGENT]);

    ingest(root, &project.join(format!("{PARENT}.jsonl")));
    assert_eq!(session_ids(root), [PARENT, SUBAGENT]);
}

#[test]
fn parent_and_subagent_stay_separate_in_either_order() {
    for subagent_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = write_projects(root).join("-home-example-workspace-project");
        let parent = project.join(format!("{PARENT}.jsonl"));
        let subagent = project
            .join(PARENT)
            .join("subagents")
            .join("agent-shared.jsonl");
        let order = if subagent_first {
            [&subagent, &parent]
        } else {
            [&parent, &subagent]
        };

        for path in order {
            let report = ingest(root, path);
            assert_eq!(report["summary"]["ingested"], 1, "{report}");
        }

        assert_eq!(session_ids(root), [PARENT, SUBAGENT]);
        assert_eq!(recall(root, "pelican"), [PARENT]);
        assert_eq!(recall(root, "walrus"), [SUBAGENT]);
    }
}

#[test]
fn subagent_copies_under_fork_directories_are_older_copies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let projects = write_projects(root);
    let project = projects.join("-home-example-workspace-project");
    let original = project
        .join(PARENT)
        .join("subagents")
        .join("agent-shared.jsonl");
    let text = fs::read_to_string(&original).unwrap();
    let first_record = text.lines().next().unwrap();
    for (fork, copy) in [
        ("87654321-2222-4222-8222-222222222222", text.clone()),
        (
            "98765432-3333-4333-8333-333333333333",
            format!("{first_record}\n"),
        ),
    ] {
        let subagents = project.join(fork).join("subagents");
        fs::create_dir_all(&subagents).unwrap();
        fs::write(subagents.join("agent-shared.jsonl"), copy).unwrap();
    }
    let output = secall(root)
        .args(["config", "set", "ingest.claude_subagents", "true"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    for run in 0..2 {
        let report = ingest(root, &projects);
        assert_eq!(report["summary"]["held"], 0, "run {run}: {report}");
        assert_eq!(report["summary"]["updated"], 0, "run {run}: {report}");
        assert_eq!(session_ids(root), [PARENT, WORKFLOW_AGENT, SUBAGENT]);
    }
    assert_eq!(recall(root, "walrus"), [SUBAGENT]);
}

#[test]
fn directory_ingest_finds_subagents_only_when_enabled() {
    for enabled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let projects = write_projects(root);
        if enabled {
            let output = secall(root)
                .args(["config", "set", "ingest.claude_subagents", "true"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }

        ingest(root, &projects);

        if enabled {
            assert_eq!(session_ids(root), [PARENT, WORKFLOW_AGENT, SUBAGENT]);
            assert_eq!(recall(root, "heron"), [WORKFLOW_AGENT]);

            let again = ingest(root, &projects);
            assert_eq!(again["summary"]["ingested"], 0, "{again}");
            assert_eq!(session_ids(root), [PARENT, WORKFLOW_AGENT, SUBAGENT]);
        } else {
            assert_eq!(session_ids(root), [PARENT]);
        }
    }
}
