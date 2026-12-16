//! Storage for updating an indexed session in place when its source grows.
use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use rusqlite::{params, OptionalExtension};

use super::Database;
use crate::error::Result;
use crate::ingest::growth::{
    SourceStat, StoredProof, StoredSource, StoredTurn, TurnColumns, TurnDigest,
};
use crate::ingest::{Session, Turn};

/// `sessions.status` of a session restored by `reindex --from-vault`.
const REBUILT_STATUS: &str = "reindexed";

/// What a re-ingest must compare against and must not overwrite.
#[derive(Debug, Clone)]
pub struct StoredSession {
    pub session_type: Option<String>,
    pub host: Option<String>,
    pub archived: bool,
    pub archived_at: Option<DateTime<Utc>>,
    pub vault_path: Option<String>,
    /// The turns came from the vault note, not from a source file.
    pub rebuilt: bool,
    pub source: Option<StoredSource>,
    pub turns: Vec<StoredTurn>,
}

/// A file that could not update its indexed session, as it was then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldSource {
    pub session_id: String,
    pub size: u64,
    pub mtime_ns: Option<i64>,
    pub phase: String,
    pub message: String,
}

impl HeldSource {
    pub fn is_unchanged(&self, stat: &SourceStat) -> bool {
        self.size == stat.size && self.mtime_ns == stat.mtime_ns
    }
}

fn stored_source(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredSource> {
    Ok(StoredSource {
        session_id: r.get(0)?,
        path: r.get(1)?,
        size: r.get(2)?,
        mtime_ns: r.get(3)?,
        turn_count: r.get(4)?,
    })
}

impl Database {
    /// Look up by path first: a file whose name is not its session ID still
    /// matches. The ID hint finds a copy of the session at another path.
    pub fn find_session_source(&self, path: &str, id_hint: &str) -> Result<Option<StoredSource>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT session_id, source_path, size, mtime_ns, turn_count FROM session_sources
                 WHERE source_path = ?1 OR session_id = ?2
                 ORDER BY source_path = ?1 DESC LIMIT 1",
                params![path, id_hint],
                stored_source,
            )
            .optional()?)
    }

    pub fn find_held_source(&self, path: &str) -> Result<Option<HeldSource>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT session_id, size, mtime_ns, phase, message FROM held_sources
                 WHERE source_path = ?1",
                [path],
                |r| {
                    Ok(HeldSource {
                        session_id: r.get(0)?,
                        size: r.get(1)?,
                        mtime_ns: r.get(2)?,
                        phase: r.get(3)?,
                        message: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// Remember why `stat` could not update the indexed session `session_id`.
    pub fn save_held_source(
        &self,
        stat: &SourceStat,
        session_id: &str,
        phase: &str,
        message: &str,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO held_sources(source_path, session_id, size, mtime_ns, phase, message, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                stat.path,
                session_id,
                stat.size,
                stat.mtime_ns,
                phase,
                message,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn save_session_source(
        &self,
        session_id: &str,
        stat: &SourceStat,
        turn_count: usize,
    ) -> Result<()> {
        // A path holds one session, so a row that still names it is stale.
        self.conn().execute(
            "DELETE FROM session_sources WHERE source_path = ?1 AND session_id <> ?2",
            params![stat.path, session_id],
        )?;
        self.conn().execute(
            "DELETE FROM held_sources WHERE source_path = ?1",
            [&stat.path],
        )?;
        self.conn().execute(
            "INSERT INTO session_sources(session_id, source_path, size, mtime_ns, turn_count, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(session_id) DO UPDATE SET
                source_path = excluded.source_path, size = excluded.size,
                mtime_ns = excluded.mtime_ns, turn_count = excluded.turn_count,
                updated_at = excluded.updated_at",
            params![
                session_id,
                stat.path,
                stat.size,
                stat.mtime_ns,
                turn_count,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn stored_session(&self, session_id: &str) -> Result<Option<StoredSession>> {
        let row = self
            .conn()
            .query_row(
                "SELECT session_type, is_archived, archived_at, vault_path, status, host
                 FROM sessions WHERE id = ?1",
                [session_id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<bool>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((session_type, archived, archived_at, vault_path, status, host)) = row else {
            return Ok(None);
        };
        let source = self
            .conn()
            .query_row(
                "SELECT session_id, source_path, size, mtime_ns, turn_count FROM session_sources
                 WHERE session_id = ?1",
                [session_id],
                stored_source,
            )
            .optional()?;

        // Content is only needed for rows that have no digest to compare.
        let mut stmt = self.conn().prepare(
            "SELECT turn_index, digest, output_digest, role, timestamp,
                    CASE WHEN digest IS NULL THEN content ELSE '' END,
                    CASE WHEN digest IS NULL THEN thinking END,
                    tokens_in, tokens_out, tool_names
             FROM turns WHERE session_id = ?1 ORDER BY turn_index",
        )?;
        let turns = stmt
            .query_map([session_id], |r| {
                let digest: Option<String> = r.get(1)?;
                let output: Option<String> = r.get(2)?;
                let proof = match (digest, output) {
                    (Some(stable), Some(output)) => {
                        StoredProof::Digest(TurnDigest { stable, output })
                    }
                    _ => StoredProof::Columns(TurnColumns {
                        role: r.get(3)?,
                        timestamp: r.get(4)?,
                        content: r.get(5)?,
                        thinking: r.get(6)?,
                        tokens_in: r.get::<_, Option<u64>>(7)?.unwrap_or(0),
                        tokens_out: r.get::<_, Option<u64>>(8)?.unwrap_or(0),
                        tool_names: r.get(9)?,
                    }),
                };
                Ok(StoredTurn {
                    index: r.get(0)?,
                    proof,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        Ok(Some(StoredSession {
            session_type,
            host,
            archived: archived.unwrap_or(false),
            archived_at: archived_at
                .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                .map(|t| t.with_timezone(&Utc)),
            vault_path,
            rebuilt: status.as_deref() == Some(REBUILT_STATUS),
            source,
            turns,
        }))
    }

    /// Turns rebuilt from the vault note are not a record of the source: the
    /// note drops tool input and output. Mark them so that the next ingest of
    /// the source rewrites them instead of holding the source as rewritten.
    pub fn mark_rebuilt_from_vault(&self, session_id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE sessions SET status = ?1 WHERE id = ?2",
            params![REBUILT_STATUS, session_id],
        )?;
        self.conn().execute(
            "UPDATE turns SET digest = NULL, output_digest = NULL WHERE session_id = ?1",
            [session_id],
        )?;
        Ok(())
    }

    /// Refresh the columns derived from the transcript. Tags, notes, the
    /// favorite flag, summary, type, archive state and vault path stay.
    pub fn update_session_totals(&self, session: &Session) -> Result<()> {
        self.conn().execute(
            "UPDATE sessions SET end_time = ?1, turn_count = ?2, tokens_in = ?3, tokens_out = ?4,
                tools_used = ?5, model = COALESCE(model, ?6), status = 'indexed'
             WHERE id = ?7",
            params![
                session.end_time.map(|t| t.to_rfc3339()),
                session.turns.len(),
                session.total_tokens.input,
                session.total_tokens.output,
                super::session_repo::tools_used_json(session),
                session.model,
                session.id,
            ],
        )?;
        Ok(())
    }

    /// Overwrite one turn row. The row keeps its `id`.
    pub fn update_turn(&self, session_id: &str, turn: &Turn) -> Result<()> {
        let row = TurnColumns::of(turn);
        let digest = TurnDigest::of(turn);
        self.conn().execute(
            "UPDATE turns SET role = ?1, timestamp = ?2, content = ?3, has_tool = ?4,
                tool_names = ?5, thinking = ?6, tokens_in = ?7, tokens_out = ?8,
                digest = ?9, output_digest = ?10
             WHERE session_id = ?11 AND turn_index = ?12",
            params![
                row.role,
                row.timestamp,
                row.content,
                row.has_tool(),
                row.tool_names,
                row.thinking,
                row.tokens_in,
                row.tokens_out,
                digest.stable,
                digest.output,
                session_id,
                turn.index,
            ],
        )?;
        Ok(())
    }

    pub fn delete_turns_from(&self, session_id: &str, first: u32) -> Result<()> {
        self.conn().execute(
            "DELETE FROM turns WHERE session_id = ?1 AND turn_index >= ?2",
            params![session_id, first],
        )?;
        Ok(())
    }

    /// Remove the FTS rows of the given turns and of every turn from
    /// `from` on. `session_id` and `turn_id` are unindexed in FTS5, so find
    /// the rows in one scan and delete them by rowid.
    pub fn delete_turns_fts(
        &self,
        session_id: &str,
        turns: &BTreeSet<u32>,
        from: Option<u32>,
    ) -> Result<()> {
        if turns.is_empty() && from.is_none() {
            return Ok(());
        }
        let rowids: Vec<i64> = {
            let mut stmt = self
                .conn()
                .prepare("SELECT rowid, turn_id FROM turns_fts WHERE session_id = ?1")?;
            let rows = stmt.query_map([session_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?))
            })?;
            rows.filter_map(|row| match row {
                Ok((rowid, turn)) => {
                    (turns.contains(&turn) || from.is_some_and(|f| turn >= f)).then_some(Ok(rowid))
                }
                Err(e) => Some(Err(e)),
            })
            .collect::<rusqlite::Result<_>>()?
        };
        let mut delete = self
            .conn()
            .prepare("DELETE FROM turns_fts WHERE rowid = ?1")?;
        for rowid in rowids {
            delete.execute([rowid])?;
        }
        Ok(())
    }

    /// Embedding skips chunks that already have a vector, so a changed turn
    /// is embedded again only after its vectors are gone.
    pub fn delete_turn_vectors(
        &self,
        session_id: &str,
        turns: &BTreeSet<u32>,
        from: Option<u32>,
    ) -> Result<()> {
        if turns.is_empty() && from.is_none() {
            return Ok(());
        }
        let table_exists: bool = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='turn_vectors')",
            [],
            |r| r.get(0),
        )?;
        if !table_exists {
            return Ok(());
        }
        let mut delete = self
            .conn()
            .prepare("DELETE FROM turn_vectors WHERE session_id = ?1 AND turn_index = ?2")?;
        for turn in turns {
            delete.execute(params![session_id, turn])?;
        }
        if let Some(first) = from {
            self.conn().execute(
                "DELETE FROM turn_vectors WHERE session_id = ?1 AND turn_index >= ?2",
                params![session_id, first],
            )?;
        }
        Ok(())
    }
}
