//! SQLite index over session JSONL files.
//!
//! Two tables:
//! - `sessions`: one row per session file, populated from header + entries.
//! - `fts`: FTS5 trigram table holding non-synthetic user/assistant text.
//!
//! The index is a cache; `rebuild()` drops and repopulates it from scratch.
//! `sync()` is incremental: only files whose mtime differs are reprocessed.

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config::state_dir;
use crate::session::{self, EntryBody};
use bp_types::Role;

fn db_path() -> PathBuf {
    state_dir().join("index.db")
}

fn open_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(2))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    Ok(conn)
}

fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sessions (
            id          TEXT PRIMARY KEY,
            path        TEXT NOT NULL,
            cwd         TEXT NOT NULL,
            git_root    TEXT,
            title       TEXT,
            created_at  TEXT NOT NULL,
            updated_at  TEXT NOT NULL,
            model       TEXT,
            turns       INTEGER NOT NULL DEFAULT 0,
            tokens_in   INTEGER NOT NULL DEFAULT 0,
            tokens_out  INTEGER NOT NULL DEFAULT 0,
            cost        REAL NOT NULL DEFAULT 0,
            last_state  TEXT,
            parent_id   TEXT,
            origin      TEXT,
            archived    INTEGER NOT NULL DEFAULT 0,
            mtime       REAL NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS fts (
            session_id  TEXT NOT NULL,
            entry_id    TEXT NOT NULL,
            role        TEXT NOT NULL,
            text        TEXT NOT NULL
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS fts_idx USING fts5(
            session_id UNINDEXED,
            entry_id   UNINDEXED,
            role       UNINDEXED,
            text,
            content='fts',
            content_rowid='rowid',
            tokenize='trigram'
        );
        CREATE TRIGGER IF NOT EXISTS fts_ai AFTER INSERT ON fts BEGIN
            INSERT INTO fts_idx(rowid, session_id, entry_id, role, text)
            VALUES (new.rowid, new.session_id, new.entry_id, new.role, new.text);
        END;
        CREATE TRIGGER IF NOT EXISTS fts_ad AFTER DELETE ON fts BEGIN
            INSERT INTO fts_idx(fts_idx, rowid, session_id, entry_id, role, text)
            VALUES ('delete', old.rowid, old.session_id, old.entry_id, old.role, old.text);
        END;",
    )?;
    Ok(())
}

fn mtime_secs(path: &Path) -> f64 {
    path.metadata()
        .and_then(|m| m.modified())
        .map(|t| {
            t.duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64()
        })
        .unwrap_or(0.0)
}

/// Index one session file.
fn archived_path() -> PathBuf {
    state_dir().join("archived-sessions.json")
}

fn load_archived() -> HashSet<String> {
    std::fs::read(archived_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_archived(ids: &HashSet<String>) -> Result<()> {
    let path = archived_path();
    std::fs::create_dir_all(path.parent().unwrap())?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(ids)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

fn index_file(conn: &mut Connection, path: &Path, archived: bool) -> Result<()> {
    let mtime = mtime_secs(path);
    let (header, entries) = session::read(path)?;
    let id = &header.id;

    // Compute aggregates from entries.
    let mut turns: u32 = 0;
    let mut tokens_in: u64 = 0;
    let mut tokens_out: u64 = 0;
    let cost: f64 = 0.0;
    let mut model: Option<String> = None;
    let mut last_state: Option<String> = None;
    let mut title: Option<String> = None;
    let mut first_user_text: Option<String> = None;

    // Old rows go in the same transaction: a crash midway keeps them.
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM fts WHERE session_id = ?1", params![id])?;
    tx.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;

    for entry in &entries {
        match &entry.body {
            EntryBody::TurnEnd {
                reason,
                usage,
                model: m,
                ..
            } => {
                turns += 1;
                tokens_in += usage.input + usage.cache_read + usage.cache_write;
                tokens_out += usage.output;
                model = Some(m.clone());
                last_state = Some(format!("{reason:?}").to_lowercase());
                // cost field not in TurnEnd yet; stays 0
            }
            EntryBody::Title { title: t, .. } => {
                title = Some(t.clone());
            }
            EntryBody::Message { message } => {
                // Collect text for FTS: non-synthetic user and assistant text only.
                if message.synthetic {
                    continue;
                }
                let role_str = match message.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    _ => continue, // skip system and tool
                };
                let mut text = String::new();
                for part in &message.parts {
                    if let bp_types::Part::Text { text: t } = part {
                        if !text.is_empty() {
                            text.push(' ');
                        }
                        text.push_str(t);
                    }
                }
                if text.is_empty() {
                    continue;
                }
                // Track first user text for fallback title.
                if role_str == "user" && first_user_text.is_none() {
                    first_user_text = Some(text.clone());
                }
                tx.execute(
                    "INSERT INTO fts (session_id, entry_id, role, text) VALUES (?1, ?2, ?3, ?4)",
                    params![id, entry.id, role_str, text],
                )?;
            }
            _ => {}
        }
    }

    // Title: last `title` entry, else first user prompt truncated to 80 chars.
    let title = title.or_else(|| {
        first_user_text.as_deref().map(|t| {
            let s: String = t.chars().take(80).collect();
            s
        })
    });

    let updated_at = entries
        .last()
        .map(|e| e.timestamp.as_str())
        .unwrap_or(&header.timestamp)
        .to_string();

    tx.execute(
        "INSERT INTO sessions (id, path, cwd, git_root, title, created_at, updated_at, model, turns, tokens_in, tokens_out, cost, last_state, parent_id, origin, archived, mtime)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            id,
            path.to_string_lossy().as_ref(),
            header.cwd,
            header.git_root,
            title,
            header.timestamp,
            updated_at,
            model,
            turns,
            tokens_in as i64,
            tokens_out as i64,
            cost,
            last_state,
            header.parent_session,
            header.origin,
            archived as i64,
            mtime,
        ],
    )?;

    tx.commit()?;
    Ok(())
}

/// Incrementally sync: walk all session files, reindex those whose mtime
/// differs from what is stored; delete rows for vanished files.
pub fn sync() -> Result<()> {
    let db = db_path();
    std::fs::create_dir_all(db.parent().unwrap())?;
    let mut conn = open_db(&db)?;
    create_schema(&conn)?;

    // Load currently indexed paths and their mtimes.
    let mut stored: std::collections::HashMap<String, (String, f64)> = {
        let mut stmt = conn.prepare("SELECT id, path, mtime FROM sessions")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
            ))
        })?;
        let mut m = std::collections::HashMap::new();
        for r in rows {
            let (id, path, mtime) = r?;
            m.insert(path, (id, mtime));
        }
        m
    };

    let root = session::sessions_root();
    if !root.exists() {
        return Ok(());
    }

    let mut seen_paths = std::collections::HashSet::new();
    let archived = load_archived();

    for cwd_dir in std::fs::read_dir(&root)?.flatten() {
        if !cwd_dir.path().is_dir() {
            continue;
        }
        for file_entry in std::fs::read_dir(cwd_dir.path())?.flatten() {
            let path = file_entry.path();
            if path.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let path_str = path.to_string_lossy().into_owned();
            let disk_mtime = mtime_secs(&path);
            seen_paths.insert(path_str.clone());

            let needs_index = match stored.get(&path_str) {
                Some((_id, stored_mtime)) => (disk_mtime - stored_mtime).abs() > 0.001,
                None => true,
            };

            if needs_index {
                let is_archived = session::read_header(&path)
                    .ok()
                    .is_some_and(|h| archived.contains(&h.id));
                if let Err(e) = index_file(&mut conn, &path, is_archived) {
                    tracing::warn!("index: skipping {}: {e:#}", path.display());
                }
            }
        }
    }

    // Delete rows for files that no longer exist.
    let gone: Vec<String> = stored
        .keys()
        .filter(|p| !seen_paths.contains(*p))
        .cloned()
        .collect();
    for path in gone {
        let id = stored.remove(&path).map(|(id, _)| id).unwrap_or_default();
        conn.execute("DELETE FROM fts WHERE session_id = ?1", params![id])?;
        conn.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
    }

    Ok(())
}

/// Drop everything and rebuild from JSONL files.
pub fn rebuild() -> Result<()> {
    let db = db_path();
    std::fs::create_dir_all(db.parent().unwrap())?;
    // Drop and recreate.
    if db.exists() {
        let conn = open_db(&db)?;
        conn.execute_batch(
            "DROP TABLE IF EXISTS fts_idx;
             DROP TRIGGER IF EXISTS fts_ai;
             DROP TRIGGER IF EXISTS fts_ad;
             DROP TABLE IF EXISTS fts;
             DROP TABLE IF EXISTS sessions;",
        )?;
    }
    sync()
}

/// Mark a session as archived.
pub fn archive(id: &str) -> Result<()> {
    let db = db_path();
    let conn = open_db(&db)?;
    let n = conn.execute(
        "UPDATE sessions SET archived = 1 WHERE id = ?1",
        params![id],
    )?;
    if n == 0 {
        anyhow::bail!("session {id} not found in index");
    }
    let mut archived = load_archived();
    archived.insert(id.to_string());
    save_archived(&archived)?;
    Ok(())
}

/// Delete a session: remove its JSONL file and index rows.
pub fn delete(id: &str) -> Result<PathBuf> {
    let db = db_path();
    let conn = open_db(&db)?;
    let path: Option<String> = conn
        .query_row(
            "SELECT path FROM sessions WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .ok();
    let path = path.ok_or_else(|| anyhow::anyhow!("session {id} not found in index"))?;
    let pb = PathBuf::from(&path);
    if pb.exists() {
        std::fs::remove_file(&pb)?;
    }
    conn.execute("DELETE FROM fts WHERE session_id = ?1", params![id])?;
    conn.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
    let mut archived = load_archived();
    if archived.remove(id) {
        save_archived(&archived)?;
    }
    Ok(pb)
}

/// A summary row returned by list/search.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionRow {
    pub id: String,
    pub title: Option<String>,
    pub cwd: String,
    pub git_root: Option<String>,
    pub updated_at: String,
    pub turns: i64,
    pub origin: Option<String>,
    pub archived: bool,
    /// Snippet text (for search results).
    pub snippet: Option<String>,
}

/// Parse a duration string like "7d", "30d", "90d" into seconds.
pub fn parse_duration(s: &str) -> Result<u64> {
    let s = s.trim();
    if let Some(d) = s.strip_suffix('d') {
        let days: u64 = d.parse().with_context(|| format!("bad duration: {s}"))?;
        return days
            .checked_mul(86400)
            .ok_or_else(|| anyhow::anyhow!("duration overflow: {s}"));
    }
    if let Some(h) = s.strip_suffix('h') {
        let hours: u64 = h.parse().with_context(|| format!("bad duration: {s}"))?;
        return hours
            .checked_mul(3600)
            .ok_or_else(|| anyhow::anyhow!("duration overflow: {s}"));
    }
    anyhow::bail!("unknown duration format {s:?}; use e.g. 7d, 30d, 90d");
}

/// `%` and `_` searched for as themselves in a LIKE pattern.
fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// List sessions for a cwd (or git root), newest first.
///
/// Pass `cwd=None` for all sessions.
pub fn list(cwd: Option<&Path>, all_origins: bool, limit: usize) -> Result<Vec<SessionRow>> {
    let db = db_path();
    if !db.exists() {
        return Ok(vec![]);
    }
    let conn = open_db(&db)?;

    // Match by git_root first if available, else exact cwd.
    let cwd_filter = if let Some(c) = cwd {
        let git_root = crate::config::git_root(c).map(|p| p.to_string_lossy().into_owned());
        Some((c.to_string_lossy().into_owned(), git_root))
    } else {
        None
    };

    let rows = {
        let mut stmt = conn.prepare(
            "SELECT id, title, cwd, git_root, updated_at, turns, origin, archived
             FROM sessions
             WHERE archived = 0
             ORDER BY updated_at DESC",
        )?;
        let all: Vec<SessionRow> = stmt
            .query_map([], |row| {
                Ok(SessionRow {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    cwd: row.get(2)?,
                    git_root: row.get(3)?,
                    updated_at: row.get(4)?,
                    turns: row.get(5)?,
                    origin: row.get(6)?,
                    archived: row.get::<_, i64>(7)? != 0,
                    snippet: None,
                })
            })?
            .flatten()
            .collect();
        all
    };

    let filtered: Vec<SessionRow> = rows
        .into_iter()
        .filter(|r| {
            // Opened and left with nothing said: not a session to go back to.
            if r.turns == 0 && r.title.is_none() {
                return false;
            }
            // Filter by origin (hide cron/wakeup unless --all).
            if !all_origins {
                if let Some(orig) = &r.origin {
                    if orig.starts_with("cron:") || orig.starts_with("wakeup:") {
                        return false;
                    }
                }
            }
            // Filter by cwd / git_root.
            if let Some((ref cwd_str, ref git_root_opt)) = cwd_filter {
                let matches_git = git_root_opt
                    .as_deref()
                    .is_some_and(|gr| r.git_root.as_deref() == Some(gr));
                let matches_cwd = &r.cwd == cwd_str;
                return matches_git || matches_cwd;
            }
            true
        })
        .take(limit)
        .collect();

    Ok(filtered)
}

/// Escape a string for use as an FTS5 phrase query.
fn fts_escape(q: &str) -> String {
    format!("\"{}\"", q.replace('"', "\"\""))
}

/// Build a ±30-char snippet around the first occurrence of `needle` in `hay`.
fn like_snippet(hay: &str, needle: &str) -> String {
    let lower_hay = hay.to_lowercase();
    let lower_needle = needle.to_lowercase();
    if let Some(pos) = lower_hay.find(&lower_needle) {
        let start = pos.saturating_sub(30);
        let end = (pos + needle.len() + 30).min(hay.len());
        let prefix = if start > 0 { "…" } else { "" };
        let suffix = if end < hay.len() { "…" } else { "" };
        // Find char boundaries.
        let start = hay.floor_char_boundary(start);
        let end = hay.ceil_char_boundary(end);
        format!("{}{}{}", prefix, &hay[start..end], suffix)
    } else {
        hay.chars().take(60).collect()
    }
}

/// Search sessions by query.
///
/// - ≥3 chars: FTS5 MATCH.
/// - 1–2 chars: LIKE scan over fts table text.
pub fn search(query: &str, all_origins: bool, limit: usize) -> Result<Vec<SessionRow>> {
    let db = db_path();
    if !db.exists() {
        return Ok(vec![]);
    }
    let conn = open_db(&db)?;

    let origin_clause = if all_origins {
        ""
    } else {
        " AND (s.origin IS NULL OR (s.origin NOT LIKE 'cron:%' AND s.origin NOT LIKE 'wakeup:%'))"
    };
    let char_count = query.chars().count();
    let results: Vec<SessionRow> = if char_count >= 3 {
        // FTS5 MATCH ranked by bm25.
        let escaped = fts_escape(query);
        let sql = format!(
            "SELECT f.session_id, snippet(fts_idx, 3, '', '', '…', 10), s.title, s.cwd, s.git_root, s.updated_at, s.turns, s.origin, s.archived
             FROM fts_idx f
             JOIN sessions s ON s.id = f.session_id
             WHERE fts_idx MATCH ?1 AND s.archived = 0{origin_clause}
             ORDER BY bm25(fts_idx)
             LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mapped = stmt.query_map(params![escaped, limit as i64], |row| {
            Ok(SessionRow {
                id: row.get(0)?,
                snippet: Some(row.get::<_, String>(1)?),
                title: row.get(2)?,
                cwd: row.get(3)?,
                git_root: row.get(4)?,
                updated_at: row.get(5)?,
                turns: row.get(6)?,
                origin: row.get(7)?,
                archived: row.get::<_, i64>(8)? != 0,
            })
        })?;
        mapped.flatten().collect()
    } else {
        // LIKE scan on fts table text.
        let pattern = format!("%{}%", like_escape(query));
        let sql = format!(
            "SELECT f.session_id, f.text, s.title, s.cwd, s.git_root, s.updated_at, s.turns, s.origin, s.archived
             FROM fts f
             JOIN sessions s ON s.id = f.session_id
             WHERE f.text LIKE ?1 ESCAPE '\\' AND s.archived = 0{origin_clause}
             ORDER BY s.updated_at DESC
             LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mapped = stmt.query_map(params![pattern, limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })?;
        let raw: Vec<_> = mapped.flatten().collect();
        raw.into_iter()
            .map(
                |(id, text, title, cwd, git_root, updated_at, turns, origin, archived)| {
                    SessionRow {
                        id,
                        snippet: Some(like_snippet(&text, query)),
                        title,
                        cwd,
                        git_root,
                        updated_at,
                        turns,
                        origin,
                        archived: archived != 0,
                    }
                },
            )
            .collect()
    };

    Ok(results)
}

/// Stats aggregated from the index.
#[derive(Debug, Default)]
pub struct Stats {
    pub sessions: u64,
    pub turns: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// Per-model: (model_name, turns, tokens_in, tokens_out).
    pub by_model: Vec<(String, u64, u64, u64)>,
}

/// Compute stats, optionally filtered to sessions updated after `since_secs`
/// seconds ago.
pub fn stats(since_secs: Option<u64>) -> Result<Stats> {
    let db = db_path();
    if !db.exists() {
        return Ok(Stats::default());
    }
    let conn = open_db(&db)?;
    let since_clause = if since_secs.is_some() {
        "AND julianday(updated_at) >= julianday('now', ?1)"
    } else {
        ""
    };

    let since_arg = since_secs.map(|s| format!("-{s} seconds"));

    let (sessions, turns, tokens_in, tokens_out): (i64, i64, i64, i64) = {
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(turns),0), COALESCE(SUM(tokens_in),0), COALESCE(SUM(tokens_out),0)
             FROM sessions WHERE archived = 0 {since_clause}"
        );
        if let Some(ref sa) = since_arg {
            conn.query_row(&sql, params![sa], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
        } else {
            conn.query_row(&sql, [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
        }
    };

    let by_model: Vec<(String, u64, u64, u64)> = {
        let sql = format!(
            "SELECT model, SUM(turns), SUM(tokens_in), SUM(tokens_out)
             FROM sessions WHERE archived = 0 AND model IS NOT NULL {since_clause}
             GROUP BY model ORDER BY SUM(turns) DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mapped = if let Some(ref sa) = since_arg {
            stmt.query_map(params![sa], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .flatten()
            .collect::<Vec<_>>()
        } else {
            stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .flatten()
            .collect::<Vec<_>>()
        };
        mapped
            .into_iter()
            .map(|(m, t, i, o)| (m, t.max(0) as u64, i.max(0) as u64, o.max(0) as u64))
            .collect()
    };

    Ok(Stats {
        sessions: sessions.max(0) as u64,
        turns: turns.max(0) as u64,
        tokens_in: tokens_in.max(0) as u64,
        tokens_out: tokens_out.max(0) as u64,
        by_model,
    })
}

/// Prune sessions older than `older_than_secs` (skips archived).
/// Returns the count of deleted sessions.
pub fn prune(older_than_secs: u64) -> Result<usize> {
    let db = db_path();
    if !db.exists() {
        return Ok(0);
    }
    let conn = open_db(&db)?;
    let threshold = format!("-{older_than_secs} seconds");
    let mut stmt = conn.prepare(
        "SELECT id, path FROM sessions WHERE archived = 0 AND julianday(updated_at) < julianday('now', ?1)",
    )?;
    let to_delete: Vec<(String, String)> = stmt
        .query_map(params![threshold], |r| Ok((r.get(0)?, r.get(1)?)))?
        .flatten()
        .collect();
    let count = to_delete.len();
    for (id, path) in &to_delete {
        let pb = PathBuf::from(path);
        if pb.exists() {
            let _ = std::fs::remove_file(&pb);
        }
        conn.execute("DELETE FROM fts WHERE session_id = ?1", params![id])?;
        conn.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
    }
    Ok(count)
}

/// Find sessions whose title contains `keyword` (case-insensitive, substring).
/// Returns (id, title, cwd).
pub fn find_by_keyword(keyword: &str) -> Result<Vec<(String, String, String)>> {
    let db = db_path();
    if !db.exists() {
        return Ok(vec![]);
    }
    let conn = open_db(&db)?;
    let pattern = format!("%{}%", like_escape(&keyword.to_lowercase()));
    let mut stmt = conn.prepare(
        "SELECT id, title, cwd FROM sessions WHERE LOWER(COALESCE(title,'')) LIKE ?1 ESCAPE '\\' AND archived = 0 ORDER BY updated_at DESC",
    )?;
    let rows = stmt
        .query_map(params![pattern], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, String>(2)?,
            ))
        })?
        .flatten()
        .collect();
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{tests_env, EntryBody, SessionFile};
    use bp_types::{Message, Part, Usage};

    fn with_home<T>(f: impl FnOnce() -> T) -> T {
        let dir = tempfile::tempdir().unwrap();
        let _g = tests_env::home(dir.path());
        f()
    }

    fn make_session(cwd: &Path, prompts: &[&str], model: &str) -> PathBuf {
        let mut sf = SessionFile::create(cwd, None).unwrap();
        for (i, p) in prompts.iter().enumerate() {
            sf.append(EntryBody::Message {
                message: Message::user(p.to_string()),
            })
            .unwrap();
            sf.append(EntryBody::Message {
                message: Message::assistant(vec![Part::Text {
                    text: format!("reply {i}"),
                }]),
            })
            .unwrap();
            sf.append(EntryBody::TurnEnd {
                reason: bp_types::TurnEndReason::Stop,
                steps: 1,
                usage: Usage {
                    input: 10,
                    output: 5,
                    ..Default::default()
                },
                duration_ms: 100,
                model: model.to_string(),
            })
            .unwrap();
        }
        sf.path.clone()
    }

    #[test]
    fn incremental_sync_only_reindexes_changed_files() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            let p = make_session(cwd.path(), &["hello world"], "m/a");
            sync().unwrap();

            // Record mtime stored in DB.
            let db = db_path();
            let conn = Connection::open(&db).unwrap();
            let mtime1: f64 = conn
                .query_row("SELECT mtime FROM sessions LIMIT 1", [], |r| r.get(0))
                .unwrap();

            // Sync again without touching the file — mtime must be unchanged.
            sync().unwrap();
            let mtime2: f64 = conn
                .query_row("SELECT mtime FROM sessions LIMIT 1", [], |r| r.get(0))
                .unwrap();
            assert!(
                (mtime1 - mtime2).abs() < 0.001,
                "file was re-indexed when it shouldn't be"
            );

            // Touch the file (sleep a tiny bit to ensure mtime changes on macOS HFS+).
            std::thread::sleep(std::time::Duration::from_millis(20));
            let file = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
            drop(file);
            // Update mtime by touching
            filetime::set_file_mtime(&p, filetime::FileTime::now()).unwrap_or(());

            // Actually modify the session by appending a new entry.
            {
                let (mut sf, _) = SessionFile::open(&p).unwrap();
                sf.append(EntryBody::Message {
                    message: Message::user("second prompt"),
                })
                .unwrap();
                sf.append(EntryBody::TurnEnd {
                    reason: bp_types::TurnEndReason::Stop,
                    steps: 1,
                    usage: Usage {
                        input: 5,
                        output: 3,
                        ..Default::default()
                    },
                    duration_ms: 50,
                    model: "m/a".to_string(),
                })
                .unwrap();
            }

            sync().unwrap();
            let turns: i64 = conn
                .query_row("SELECT turns FROM sessions LIMIT 1", [], |r| r.get(0))
                .unwrap();
            assert_eq!(turns, 2, "expected 2 turns after second sync");
        })
    }

    #[test]
    fn fts_search_english() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            make_session(cwd.path(), &["the quick brown fox"], "m/a");
            sync().unwrap();
            let results = search("quick brown", false, 10).unwrap();
            assert!(
                !results.is_empty(),
                "FTS search for 'quick brown' returned nothing"
            );
            assert!(
                results[0]
                    .snippet
                    .as_deref()
                    .unwrap_or("")
                    .contains("quick")
                    || results[0].snippet.as_deref().unwrap_or("").contains("…")
            );
        })
    }

    #[test]
    fn fts_search_chinese_trigram() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            make_session(cwd.path(), &["用户需要查看权限设置"], "m/a");
            sync().unwrap();
            let results = search("权限设置", false, 10).unwrap();
            assert!(
                !results.is_empty(),
                "FTS trigram search for Chinese ≥3 chars returned nothing"
            );
        })
    }

    #[test]
    fn like_search_two_char_chinese() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            make_session(cwd.path(), &["用户需要查看权限设置"], "m/a");
            sync().unwrap();
            // "权限" is 2 chars — must fall through to LIKE.
            let results = search("权限", false, 10).unwrap();
            assert!(
                !results.is_empty(),
                "LIKE search for 2-char Chinese returned nothing"
            );
        })
    }

    #[test]
    fn title_from_title_entry_wins() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            let mut sf = SessionFile::create(cwd.path(), None).unwrap();
            sf.append(EntryBody::Message {
                message: Message::user("long first user message that would normally be title"),
            })
            .unwrap();
            sf.append(EntryBody::Title {
                title: "Custom Title".to_string(),
                source: "user".to_string(),
            })
            .unwrap();
            drop(sf);
            sync().unwrap();
            let db = db_path();
            let conn = Connection::open(&db).unwrap();
            let title: String = conn
                .query_row("SELECT title FROM sessions LIMIT 1", [], |r| r.get(0))
                .unwrap();
            assert_eq!(title, "Custom Title");
        })
    }

    #[test]
    fn title_fallback_to_first_user_message() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            let mut sf = SessionFile::create(cwd.path(), None).unwrap();
            sf.append(EntryBody::Message {
                message: Message::user("this is my prompt"),
            })
            .unwrap();
            drop(sf);
            sync().unwrap();
            let db = db_path();
            let conn = Connection::open(&db).unwrap();
            let title: String = conn
                .query_row("SELECT title FROM sessions LIMIT 1", [], |r| r.get(0))
                .unwrap();
            assert_eq!(title, "this is my prompt");
        })
    }

    #[test]
    fn prune_removes_old_sessions() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            let p = make_session(cwd.path(), &["old session"], "m/a");
            sync().unwrap();

            // Manually back-date the session in the DB.
            let db = db_path();
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "UPDATE sessions SET updated_at = datetime('now', '-100 days')",
                [],
            )
            .unwrap();

            let deleted = prune(90 * 86400).unwrap();
            assert_eq!(deleted, 1);
            assert!(!p.exists(), "JSONL file should have been removed");
        })
    }

    #[test]
    fn archive_survives_an_index_rebuild() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            let p = make_session(cwd.path(), &["keep hidden"], "m/a");
            sync().unwrap();
            let (header, _) = session::read(&p).unwrap();
            archive(&header.id).unwrap();
            assert!(list(None, true, 10).unwrap().is_empty());
            rebuild().unwrap();
            assert!(list(None, true, 10).unwrap().is_empty());
        })
    }

    #[test]
    fn hourly_prune_understands_rfc3339_timestamps() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            let p = make_session(cwd.path(), &["old this morning"], "m/a");
            sync().unwrap();
            let old = (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
            Connection::open(db_path())
                .unwrap()
                .execute("UPDATE sessions SET updated_at = ?1", params![old])
                .unwrap();
            assert_eq!(prune(3600).unwrap(), 1);
            assert!(!p.exists());
        })
    }

    #[test]
    fn keyword_resume_finds_by_title() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            let mut sf = SessionFile::create(cwd.path(), None).unwrap();
            sf.append(EntryBody::Title {
                title: "refactor the auth module".to_string(),
                source: "auto".to_string(),
            })
            .unwrap();
            drop(sf);
            sync().unwrap();

            let matches = find_by_keyword("auth module").unwrap();
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].1, "refactor the auth module");
        })
    }

    #[test]
    fn like_patterns_take_wildcards_literally() {
        assert_eq!(like_escape("100%_a\\b"), "100\\%\\_a\\\\b");
    }
}
