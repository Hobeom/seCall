use std::path::Path;
use std::process::Command;

use secall_core::store::{Database, SessionRepo};

const PLAIN: &str = "019d0001-0000-7000-8000-00000000000a";
const COMPRESSED: &str = "019d0001-0000-7000-8000-00000000000b";
const BOTH: &str = "019d0001-0000-7000-8000-00000000000c";
const TRUNCATED: &str = "019d0001-0000-7000-8000-00000000000d";

fn rollout_name(id: &str) -> String {
    format!("rollout-2026-12-01T10-00-00-{id}")
}

/// Four turns. Without `id` there is no session_meta line, so the session id
/// comes from the file name.
fn rollout(id: Option<&str>) -> String {
    let mut lines = Vec::new();
    if let Some(id) = id {
        lines.push(format!(
            r#"{{"timestamp":"2026-12-01T10:00:00Z","type":"session_meta","payload":{{"id":"{id}","timestamp":"2026-12-01T10:00:00Z","cwd":"/home/example/proj"}}}}"#
        ));
    }
    lines.extend(
        [
            r#"{"timestamp":"2026-12-01T10:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"list the files"}]}}"#,
            r#"{"timestamp":"2026-12-01T10:00:02Z","type":"response_item","payload":{"type":"reasoning","content":null,"summary":[]}}"#,
            r#"{"timestamp":"2026-12-01T10:00:03Z","type":"response_item","payload":{"type":"function_call","name":"shell","call_id":"call-1","arguments":"{\"command\":\"ls\"}"}}"#,
            r#"{"timestamp":"2026-12-01T10:00:04Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call-1","output":"Cargo.toml\nsrc"}}"#,
            r#"{"timestamp":"2026-12-01T10:00:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Two entries."}]}}"#,
            r#"{"timestamp":"2026-12-01T10:00:06Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"thanks"}]}}"#,
            r#"{"timestamp":"2026-12-01T10:00:07Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"You're welcome."}]}}"#,
        ]
        .map(String::from),
    );
    lines.iter().map(|l| format!("{l}\n")).collect()
}

fn write_compressed(path: &Path, body: &str) {
    std::fs::write(path, zstd::encode_all(body.as_bytes(), 0).unwrap()).unwrap();
}

#[test]
fn ingest_reads_compressed_codex_rollouts() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions = tmp.path().join(".codex").join("sessions");
    let day = sessions.join("2026").join("12").join("01");
    std::fs::create_dir_all(&day).unwrap();

    std::fs::write(
        day.join(format!("{}.jsonl", rollout_name(PLAIN))),
        rollout(Some(PLAIN)),
    )
    .unwrap();
    write_compressed(
        &day.join(format!("{}.jsonl.zst", rollout_name(COMPRESSED))),
        &rollout(None),
    );
    std::fs::write(
        day.join(format!("{}.jsonl", rollout_name(BOTH))),
        rollout(Some(BOTH)),
    )
    .unwrap();
    write_compressed(
        &day.join(format!("{}.jsonl.zst", rollout_name(BOTH))),
        &rollout(Some(BOTH)),
    );
    let truncated = day.join(format!("{}.jsonl.zst", rollout_name(TRUNCATED)));
    let bytes = zstd::encode_all(rollout(Some(TRUNCATED)).as_bytes(), 0).unwrap();
    std::fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();

    let db_path = tmp.path().join("index.sqlite");
    let output = Command::new(env!("CARGO_BIN_EXE_secall"))
        .args(["--format", "json", "ingest"])
        .arg(&sessions)
        .args(["--no-embed", "--no-semantic"])
        .env("SECALL_CONFIG_PATH", tmp.path().join("config.toml"))
        .env("SECALL_VAULT_PATH", tmp.path().join("vault"))
        .env("SECALL_DB_PATH", &db_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{report}");
    assert_eq!(errors[0]["phase"], "parsing");
    assert_eq!(errors[0]["path"], truncated.display().to_string());

    let db = Database::open(&db_path).unwrap();
    for id in [PLAIN, COMPRESSED, BOTH] {
        assert_eq!(db.get_session_meta(id).unwrap().turn_count, 4, "{id}");
    }
    assert!(!db.session_exists(TRUNCATED).unwrap());
}
