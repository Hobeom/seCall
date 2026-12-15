use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use secall_core::store::Database;
use secall_core::vault::sessions_subdir;
use tempfile::TempDir;

const SESSION: &[&str] = &[
    r#"{"type":"user","message":{"role":"user","content":"Hello there"},"timestamp":"2026-04-05T10:00:00Z","sessionId":"host-override-1","cwd":"/Users/user/myproject","gitBranch":"main","version":"1.0"}"#,
    r#"{"type":"assistant","message":{"role":"assistant","id":"msg_1","model":"claude-opus-4-6","content":[{"type":"text","text":"Hello! How can I help?"}],"usage":{"input_tokens":5,"output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}},"timestamp":"2026-04-05T10:00:01Z"}"#,
];

struct Sandbox {
    root: TempDir,
}

impl Sandbox {
    fn new(config_toml: &str) -> Self {
        let root = TempDir::new().unwrap();
        std::fs::write(root.path().join("config.toml"), config_toml).unwrap();
        Sandbox { root }
    }

    fn db_path(&self) -> PathBuf {
        self.root.path().join("secall.db")
    }

    fn vault_path(&self) -> PathBuf {
        self.root.path().join("vault")
    }

    fn write_session(&self) -> PathBuf {
        let dir = self.root.path().join(".claude/projects/proj");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host-override-1.jsonl");
        std::fs::write(&path, SESSION.join("\n")).unwrap();
        path
    }

    fn ingest(&self, session: &Path) -> Output {
        Command::new(env!("CARGO_BIN_EXE_secall"))
            .args(["ingest", "--no-embed", "--no-semantic"])
            .arg(session)
            .env("SECALL_DB_PATH", self.db_path())
            .env("SECALL_VAULT_PATH", self.vault_path())
            .env("SECALL_CONFIG_PATH", self.root.path().join("config.toml"))
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .output()
            .unwrap()
    }

    fn db_host(&self) -> Option<String> {
        let db = Database::open(&self.db_path()).unwrap();
        db.conn()
            .query_row("SELECT host FROM sessions", [], |row| row.get(0))
            .unwrap()
    }

    fn frontmatter_host(&self) -> String {
        let note = walkdir::WalkDir::new(sessions_subdir(&self.vault_path()))
            .into_iter()
            .filter_map(Result::ok)
            .find(|e| e.path().extension().is_some_and(|x| x == "md"))
            .expect("session note in vault");
        std::fs::read_to_string(note.path())
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .expect("host line in frontmatter")
            .trim_matches('"')
            .to_string()
    }
}

#[test]
fn configured_host_is_stamped_on_db_and_vault_note() {
    let sandbox = Sandbox::new("[ingest]\nhost = \"work-laptop\"\n");
    let session = sandbox.write_session();

    let out = sandbox.ingest(&session);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(sandbox.db_host().as_deref(), Some("work-laptop"));
    assert_eq!(sandbox.frontmatter_host(), "work-laptop");
}

#[test]
fn unset_host_keeps_the_os_hostname() {
    let sandbox = Sandbox::new("");
    let session = sandbox.write_session();

    let out = sandbox.ingest(&session);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let os_host = gethostname::gethostname().to_string_lossy().to_string();
    assert_eq!(sandbox.db_host(), Some(os_host));
}

#[test]
fn grown_session_keeps_the_host_it_was_indexed_with() {
    let sandbox = Sandbox::new("");
    let session = sandbox.write_session();
    let out = sandbox.ingest(&session);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let os_host = gethostname::gethostname().to_string_lossy().to_string();
    assert_ne!(os_host, "renamed-pc");

    std::fs::write(
        sandbox.root.path().join("config.toml"),
        "[ingest]\nhost = \"renamed-pc\"\n",
    )
    .unwrap();
    let grown = [
        r#"{"type":"user","message":{"role":"user","content":"And then?"},"timestamp":"2026-04-05T10:00:02Z","sessionId":"host-override-1"}"#,
        r#"{"type":"assistant","message":{"role":"assistant","id":"msg_2","model":"claude-opus-4-6","content":[{"type":"text","text":"Then we ship."}],"usage":{"input_tokens":5,"output_tokens":10}},"timestamp":"2026-04-05T10:00:03Z"}"#,
    ];
    std::fs::write(&session, [SESSION, &grown].concat().join("\n")).unwrap();
    let out = sandbox.ingest(&session);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let db = Database::open(&sandbox.db_path()).unwrap();
    let turns: i64 = db
        .conn()
        .query_row("SELECT turn_count FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(turns, 4);
    assert_eq!(sandbox.db_host(), Some(os_host.clone()));
    assert_eq!(sandbox.frontmatter_host(), os_host);
}

#[test]
fn invalid_host_fails_ingest_with_a_clear_error() {
    let sandbox = Sandbox::new("[ingest]\nhost = \"a/b\"\n");
    let session = sandbox.write_session();

    let out = sandbox.ingest(&session);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("ingest.host"));
}
