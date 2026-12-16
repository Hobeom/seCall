//! A transcript keeps growing after its first ingest. Compare a new parse with
//! the indexed turns so an update touches only the rows that changed.
use std::collections::HashMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

use super::{Action, Turn};

/// What `stat` says about a session file. Enough to skip an unchanged file
/// without opening it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceStat {
    pub path: String,
    pub size: u64,
    pub mtime_ns: Option<i64>,
}

impl SourceStat {
    pub fn read(path: &Path) -> std::io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        let absolute = absolute_path(path).unwrap_or_else(|_| path.to_path_buf());
        Ok(Self {
            path: absolute.to_string_lossy().into_owned(),
            size: meta.len(),
            mtime_ns: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_nanos()).ok()),
        })
    }
}

/// `std::path::absolute` for the paths ingest sees, without its Rust 1.79
/// requirement. A file that discovery finds and the same file named on the
/// command line must give one stored path. Unlike `fs::canonicalize`,
/// symlinks stay as named and Windows paths get no `\\?\` prefix.
fn absolute_path(path: &Path) -> std::io::Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut absolute = PathBuf::new();
    for component in joined.components() {
        // Windows removes `dir\..` before it opens a path. POSIX does not,
        // because `dir` may be a symlink.
        if component == Component::ParentDir && cfg!(windows) {
            absolute.pop();
        } else {
            absolute.push(component);
        }
    }
    Ok(absolute)
}

/// The file state recorded when a session was last indexed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSource {
    pub session_id: String,
    pub path: String,
    pub size: u64,
    pub mtime_ns: Option<i64>,
    pub turn_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceCheck {
    Unchanged,
    Changed,
    /// The indexed file became shorter. Transcripts only grow.
    Truncated,
    /// A shorter file at another path, such as the copy a moved project left.
    OlderCopy,
}

impl StoredSource {
    /// Codex compresses a rollout once it stops writing to it, so the size
    /// of a `.jsonl.zst` says nothing about how much of the session it
    /// holds. With one on either side, the parse decides.
    fn sizes_compare(&self, stat: &SourceStat) -> bool {
        let plain = |path: &str| !super::codex::is_compressed_rollout(Path::new(path));
        plain(&self.path) && plain(&stat.path)
    }

    /// `id_hint` is the session the file name stands for. A file named for
    /// something else can be replaced by another session, so its size alone
    /// does not show that history was lost.
    pub fn check(&self, stat: &SourceStat, id_hint: &str) -> SourceCheck {
        if stat.size < self.size && self.sizes_compare(stat) {
            if stat.path != self.path {
                SourceCheck::OlderCopy
            } else if id_hint == self.session_id {
                SourceCheck::Truncated
            } else {
                SourceCheck::Changed
            }
        } else if stat.path == self.path && stat.size == self.size && stat.mtime_ns == self.mtime_ns
        {
            SourceCheck::Unchanged
        } else {
            SourceCheck::Changed
        }
    }
}

/// Why a file may not update the indexed session it parses as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceRejection {
    /// The file is named for one session and its content gives another. A
    /// Codex child thread starts with a copy of its parent's metadata, so it
    /// parses as the parent.
    OtherSession {
        named: String,
        session_id: String,
        indexed_from: Option<String>,
    },
    /// A copy that is shorter than the file the session was indexed from.
    ShorterCopy {
        indexed_from: String,
        indexed_size: u64,
        size: u64,
    },
    /// A copy with fewer turns than the file the session was indexed from,
    /// when one of the two is compressed and their sizes do not compare.
    FewerTurns {
        indexed_from: String,
        indexed_turns: usize,
        turns: usize,
    },
}

impl fmt::Display for SourceRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherSession {
                named,
                session_id,
                indexed_from,
            } => {
                write!(
                    f,
                    "file is named for session {named} but parses as session {session_id}, \
                     which is already indexed"
                )?;
                if let Some(path) = indexed_from {
                    write!(f, " from {path}")?;
                }
            }
            Self::ShorterCopy {
                indexed_from,
                indexed_size,
                size,
            } => write!(
                f,
                "file has {size} bytes but the session is indexed from {indexed_from}, \
                 which had {indexed_size}"
            )?,
            Self::FewerTurns {
                indexed_from,
                indexed_turns,
                turns,
            } => write!(
                f,
                "file has {turns} turns but the session is indexed from {indexed_from}, \
                 which had {indexed_turns}"
            )?,
        }
        write!(f, "; kept the indexed session")
    }
}

impl std::error::Error for SourceRejection {}

/// Decide whether the file at `stat`, which parsed as `turns` turns, is a
/// source of the indexed session `session_id`. `stored` is the file that
/// session was last indexed from. `--force` does not override a rejection:
/// it would replace the session with the content of another one, or with
/// less of its own.
pub fn claim(
    stat: &SourceStat,
    turns: usize,
    id_hint: &str,
    session_id: &str,
    stored: Option<&StoredSource>,
) -> Result<(), SourceRejection> {
    if stored.is_some_and(|s| s.path == stat.path) {
        return Ok(());
    }
    if id_hint != session_id && super::codex::is_uuid(id_hint) {
        return Err(SourceRejection::OtherSession {
            named: id_hint.to_owned(),
            session_id: session_id.to_owned(),
            indexed_from: stored.map(|s| s.path.clone()),
        });
    }
    match stored {
        Some(s) if s.sizes_compare(stat) && stat.size < s.size => {
            Err(SourceRejection::ShorterCopy {
                indexed_from: s.path.clone(),
                indexed_size: s.size,
                size: stat.size,
            })
        }
        Some(s) if !s.sizes_compare(stat) && turns < s.turn_count => {
            Err(SourceRejection::FewerTurns {
                indexed_from: s.path.clone(),
                indexed_turns: s.turn_count,
                turns,
            })
        }
        _ => Ok(()),
    }
}

/// The values of one `turns` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnColumns {
    pub role: String,
    pub timestamp: Option<String>,
    pub content: String,
    pub thinking: Option<String>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tool_names: Option<String>,
}

impl TurnColumns {
    pub fn of(turn: &Turn) -> Self {
        let tools: Vec<&str> = turn
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::ToolUse { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        Self {
            role: turn.role.as_str().to_owned(),
            timestamp: turn.timestamp.map(|t| t.to_rfc3339()),
            content: turn.content.clone(),
            thinking: turn.thinking.clone(),
            tokens_in: turn.tokens.as_ref().map_or(0, |t| t.input),
            tokens_out: turn.tokens.as_ref().map_or(0, |t| t.output),
            tool_names: serde_json::to_string(&tools).ok(),
        }
    }

    pub fn has_tool(&self) -> bool {
        self.tool_names.as_deref().is_some_and(|t| t != "[]")
    }
}

/// The `turns` table keeps no tool input or output, but vectors embed both.
/// `stable` covers what never changes once the next turn exists. `output`
/// covers tool results, which can arrive after a later turn was indexed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnDigest {
    pub stable: String,
    pub output: String,
}

impl TurnDigest {
    pub fn of(turn: &Turn) -> Self {
        let mut inputs: Vec<(&str, &str, &str)> = Vec::new();
        let mut outputs: Vec<String> = Vec::new();
        for action in &turn.actions {
            match action {
                Action::ToolUse {
                    name,
                    input_summary,
                    output_summary,
                    ..
                } => {
                    inputs.push(("tool", name.as_str(), input_summary.as_str()));
                    outputs.push(output_summary.clone());
                }
                Action::FileEdit { path } => {
                    inputs.push(("edit", path.as_str(), ""));
                    outputs.push(String::new());
                }
                Action::Command { cmd, exit_code } => {
                    inputs.push(("command", cmd.as_str(), ""));
                    outputs.push(exit_code.map(|c| c.to_string()).unwrap_or_default());
                }
            }
        }
        let row = TurnColumns::of(turn);
        Self {
            stable: sha256_hex(&(
                &row.role,
                &row.timestamp,
                &row.content,
                &row.thinking,
                row.tokens_in,
                row.tokens_out,
                &inputs,
            )),
            output: sha256_hex(&outputs),
        }
    }
}

fn sha256_hex(value: &impl serde::Serialize) -> String {
    let bytes = serde_json::to_vec(value).expect("plain strings and numbers serialize");
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Clone)]
pub struct StoredTurn {
    pub index: u32,
    pub proof: StoredProof,
}

#[derive(Debug, Clone)]
pub enum StoredProof {
    Digest(TurnDigest),
    /// A row written before digests existed. Only its columns can be compared.
    Columns(TurnColumns),
}

/// The row changes that bring an indexed session up to date with a new parse.
/// Every list holds turn indexes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionDelta {
    /// Stored columns changed: update the row, its FTS entry and its vectors.
    pub rewritten: Vec<u32>,
    /// Only tool output changed: the row and FTS entry stay, vectors do not.
    pub output_only: Vec<u32>,
    /// Legacy rows that match the new parse and only lack a digest.
    pub adopted: Vec<u32>,
    pub inserted: Vec<u32>,
    /// Stored turns from this index on no longer exist in the source.
    pub removed_from: Option<u32>,
}

impl SessionDelta {
    /// True when no indexed content differs from the new parse.
    pub fn is_unchanged(&self) -> bool {
        self.rewritten.is_empty()
            && self.output_only.is_empty()
            && self.inserted.is_empty()
            && self.removed_from.is_none()
    }
}

/// A new parse that does not extend the indexed turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryRewrite {
    Shrunk { stored: usize, parsed: usize },
    Changed { turn: u32 },
    Missing { turn: u32 },
}

impl fmt::Display for HistoryRewrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shrunk { stored, parsed } => write!(
                f,
                "source has {parsed} turns but {stored} are indexed; kept the indexed session"
            ),
            Self::Changed { turn } => write!(
                f,
                "source differs from the indexed session at turn {}; kept the indexed session",
                turn + 1
            ),
            Self::Missing { turn } => write!(
                f,
                "indexed session has no turn {}; kept the indexed session",
                turn + 1
            ),
        }?;
        write!(f, " (use --force to rewrite it in place)")
    }
}

impl std::error::Error for HistoryRewrite {}

/// How much the indexed turns say about what the source used to hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum History {
    /// They were parsed from the source. Accept only growth: new turns, a
    /// different last stored turn (it was still in progress), and tool
    /// output that arrived late.
    Proven,
    /// They were rebuilt from the vault note, which drops tool input and
    /// output. Any turn may differ, but none may disappear.
    Rebuilt,
    /// `--force`: the source wins.
    Overwrite,
}

/// `turns[i].index` must equal `i`.
pub fn plan(
    stored: &[StoredTurn],
    turns: &[Turn],
    history: History,
) -> Result<SessionDelta, HistoryRewrite> {
    let may_shrink = history == History::Overwrite;
    let may_differ = history != History::Proven;
    let last_stored = stored.iter().map(|t| t.index).max();
    let surplus = stored
        .iter()
        .any(|t| t.index as usize >= turns.len())
        .then_some(turns.len() as u32);
    if surplus.is_some() && !may_shrink {
        return Err(HistoryRewrite::Shrunk {
            stored: stored.len(),
            parsed: turns.len(),
        });
    }
    let by_index: HashMap<u32, &StoredProof> = stored.iter().map(|t| (t.index, &t.proof)).collect();
    let mut delta = SessionDelta {
        removed_from: surplus,
        ..SessionDelta::default()
    };
    for turn in turns {
        let index = turn.index;
        let Some(proof) = by_index.get(&index) else {
            if !may_differ && Some(index) < last_stored {
                return Err(HistoryRewrite::Missing { turn: index });
            }
            delta.inserted.push(index);
            continue;
        };
        let (stable, output, legacy) = match proof {
            StoredProof::Digest(old) => {
                let new = TurnDigest::of(turn);
                (old.stable == new.stable, old.output == new.output, false)
            }
            StoredProof::Columns(old) => (*old == TurnColumns::of(turn), true, true),
        };
        if !stable {
            if !may_differ && Some(index) != last_stored {
                return Err(HistoryRewrite::Changed { turn: index });
            }
            delta.rewritten.push(index);
        } else if !output {
            delta.output_only.push(index);
        } else if legacy {
            delta.adopted.push(index);
        }
    }
    Ok(delta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::Role;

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

    fn stored(turns: &[Turn]) -> Vec<StoredTurn> {
        turns
            .iter()
            .map(|t| StoredTurn {
                index: t.index,
                proof: StoredProof::Digest(TurnDigest::of(t)),
            })
            .collect()
    }

    #[test]
    fn growth_appends_and_updates_only_what_changed() {
        let old = [turn(0, "a", "x"), turn(1, "b", ""), turn(2, "c", "")];
        let new = [
            turn(0, "a", "x"),
            turn(1, "b", "late result"),
            turn(2, "c and more", ""),
            turn(3, "d", ""),
        ];
        let delta = plan(&stored(&old), &new, History::Proven).unwrap();
        assert_eq!(
            delta,
            SessionDelta {
                rewritten: vec![2],
                output_only: vec![1],
                inserted: vec![3],
                ..SessionDelta::default()
            }
        );
        assert!(plan(&stored(&old), &old, History::Proven)
            .unwrap()
            .is_unchanged());
    }

    #[test]
    fn rewritten_history_needs_force() {
        let old = [turn(0, "a", ""), turn(1, "b", ""), turn(2, "c", "")];
        let edited = [turn(0, "a", ""), turn(1, "B", ""), turn(2, "c", "")];
        assert_eq!(
            plan(&stored(&old), &edited, History::Proven),
            Err(HistoryRewrite::Changed { turn: 1 })
        );
        assert_eq!(
            plan(&stored(&old), &old[..2], History::Proven),
            Err(HistoryRewrite::Shrunk {
                stored: 3,
                parsed: 2
            })
        );
        assert_eq!(
            plan(&stored(&old), &edited, History::Overwrite)
                .unwrap()
                .rewritten,
            [1]
        );
        let shrunk = plan(&stored(&old), &old[..2], History::Overwrite).unwrap();
        assert_eq!(shrunk.removed_from, Some(2));
        assert!(shrunk.rewritten.is_empty());
    }

    #[test]
    fn legacy_rows_are_compared_by_column_and_adopted() {
        let old = [turn(0, "a", "x"), turn(1, "b", "")];
        let legacy: Vec<StoredTurn> = old
            .iter()
            .map(|t| StoredTurn {
                index: t.index,
                proof: StoredProof::Columns(TurnColumns::of(t)),
            })
            .collect();
        let grown = [turn(0, "a", "y"), turn(1, "b", ""), turn(2, "c", "")];
        let delta = plan(&legacy, &grown, History::Proven).unwrap();
        assert_eq!(delta.adopted, [0, 1]);
        assert_eq!(delta.inserted, [2]);
        assert!(plan(&legacy, &old, History::Proven).unwrap().is_unchanged());
        let edited = [turn(0, "A", "x"), turn(1, "b", "")];
        assert_eq!(
            plan(&legacy, &edited, History::Proven),
            Err(HistoryRewrite::Changed { turn: 0 })
        );
    }

    #[test]
    fn source_check_separates_truncation_from_an_older_copy() {
        let stored = StoredSource {
            session_id: "s".into(),
            path: "/new/s.jsonl".into(),
            size: 100,
            mtime_ns: Some(5),
            turn_count: 4,
        };
        let stat = |path: &str, size, mtime_ns| SourceStat {
            path: path.into(),
            size,
            mtime_ns: Some(mtime_ns),
        };
        let check = |path, size, mtime| stored.check(&stat(path, size, mtime), "s");
        assert_eq!(check("/new/s.jsonl", 100, 5), SourceCheck::Unchanged);
        assert_eq!(check("/new/s.jsonl", 100, 6), SourceCheck::Changed);
        assert_eq!(check("/new/s.jsonl", 140, 6), SourceCheck::Changed);
        assert_eq!(check("/new/s.jsonl", 60, 6), SourceCheck::Truncated);
        assert_eq!(check("/old/s.jsonl", 60, 1), SourceCheck::OlderCopy);
        assert_eq!(check("/other/s.jsonl", 100, 5), SourceCheck::Changed);
        assert_eq!(
            stored.check(&stat("/new/s.jsonl", 60, 6), "transcript"),
            SourceCheck::Changed
        );
    }

    #[test]
    fn relative_and_absolute_names_give_one_source_path() {
        let cwd = std::env::current_dir().unwrap();
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let path = |p: &str| text(&absolute_path(Path::new(p)).unwrap());
        let expected = text(&cwd.join("sessions").join("s.jsonl"));
        assert_eq!(path("sessions/s.jsonl"), expected);
        assert_eq!(path("./sessions/./s.jsonl"), expected);
        assert_eq!(path(&expected), expected);
        assert_eq!(
            path(&format!("{}/./sessions//s.jsonl", cwd.display())),
            expected
        );
        let up = path("other/../sessions/s.jsonl");
        if cfg!(windows) {
            assert_eq!(up, expected);
        } else {
            assert_eq!(up, text(&cwd.join("other/../sessions/s.jsonl")));
        }
    }

    #[test]
    fn rebuilt_turns_may_differ_but_not_disappear() {
        let old = [turn(0, "a", ""), turn(1, "b", ""), turn(2, "c", "")];
        let source = [turn(0, "A", "x"), turn(1, "b", ""), turn(2, "c", "")];
        let delta = plan(&stored(&old), &source, History::Rebuilt).unwrap();
        assert_eq!(delta.rewritten, [0]);
        assert_eq!(
            plan(&stored(&old), &source[..2], History::Rebuilt),
            Err(HistoryRewrite::Shrunk {
                stored: 3,
                parsed: 2
            })
        );
    }

    #[test]
    fn only_a_source_of_the_session_may_claim_it() {
        const PARENT: &str = "01a25835-e3ad-7000-8000-000000000001";
        const CHILD: &str = "01a25836-6969-7000-8000-000000000002";
        let stored = StoredSource {
            session_id: PARENT.into(),
            path: "/sessions/parent.jsonl".into(),
            size: 100,
            mtime_ns: Some(5),
            turn_count: 4,
        };
        let stat = |path: &str, size| SourceStat {
            path: path.into(),
            size,
            mtime_ns: Some(9),
        };
        assert_eq!(
            claim(
                &stat("/sessions/parent.jsonl", 60),
                2,
                "parent",
                PARENT,
                Some(&stored)
            ),
            Ok(())
        );
        assert_eq!(
            claim(
                &stat("/moved/s.jsonl", 140),
                4,
                PARENT,
                PARENT,
                Some(&stored)
            ),
            Ok(())
        );
        assert!(matches!(
            claim(
                &stat("/moved/s.jsonl", 60),
                4,
                PARENT,
                PARENT,
                Some(&stored)
            ),
            Err(SourceRejection::ShorterCopy { .. })
        ));
        for known in [Some(&stored), None] {
            assert!(matches!(
                claim(&stat("/sessions/child.jsonl", 140), 4, CHILD, PARENT, known),
                Err(SourceRejection::OtherSession { .. })
            ));
        }
        assert_eq!(
            claim(
                &stat("/tmp/transcript.jsonl", 140),
                4,
                "transcript",
                PARENT,
                None
            ),
            Ok(())
        );
    }

    #[test]
    fn compressed_copies_are_compared_by_their_turns() {
        const ID: &str = "01a25835-e3ad-7000-8000-000000000001";
        let source = |path: &str, size| StoredSource {
            session_id: ID.into(),
            path: path.into(),
            size,
            mtime_ns: Some(5),
            turn_count: 4,
        };
        let stat = |path: &str, size, mtime_ns| SourceStat {
            path: path.into(),
            size,
            mtime_ns: Some(mtime_ns),
        };
        let plain = source("/day/r.jsonl", 900);
        let compressed = source("/day/r.jsonl.zst", 90);

        // Codex replaced the rollout with its smaller compressed copy.
        assert_eq!(
            plain.check(&stat("/day/r.jsonl.zst", 90, 5), ID),
            SourceCheck::Changed
        );
        assert_eq!(
            compressed.check(&stat("/day/r.jsonl", 900, 5), ID),
            SourceCheck::Changed
        );
        assert_eq!(
            compressed.check(&stat("/day/r.jsonl.zst", 90, 5), ID),
            SourceCheck::Unchanged
        );
        assert_eq!(
            compressed.check(&stat("/day/r.jsonl.zst", 80, 6), ID),
            SourceCheck::Changed
        );
        assert_eq!(
            compressed.check(&stat("/old/r.jsonl", 60, 6), ID),
            SourceCheck::Changed
        );

        for (stored, path, size) in [
            (&plain, "/day/r.jsonl.zst", 90),
            (&compressed, "/old/r.jsonl", 60),
            (&compressed, "/old/r.jsonl.zst", 30),
        ] {
            let copy = stat(path, size, 6);
            for turns in [4, 8] {
                assert_eq!(claim(&copy, turns, ID, ID, Some(stored)), Ok(()));
            }
            assert!(matches!(
                claim(&copy, 3, ID, ID, Some(stored)),
                Err(SourceRejection::FewerTurns {
                    indexed_turns: 4,
                    turns: 3,
                    ..
                })
            ));
        }
    }
}
