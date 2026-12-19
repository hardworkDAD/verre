use std::{collections::HashSet, fs, path::Path, sync::Mutex, time::Duration};

use rusqlite::{
    params, Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior,
};
use verre_agent_api::{session_is_internal, Result};
use verre_proto::{rpc::SearchHit, ThreadParent, ThreadSource, ThreadStatus, ThreadSummary};

use crate::{
    history::Mark,
    internal,
    links::{self, Call, IndexedMessage, Projection},
};

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;
CREATE TABLE IF NOT EXISTS attached (id TEXT PRIMARY KEY, summary TEXT NOT NULL);
DELETE FROM attached;
CREATE TABLE IF NOT EXISTS threads (
    id TEXT PRIMARY KEY, agent TEXT NOT NULL, cwd TEXT, source TEXT NOT NULL,
    updated INTEGER NOT NULL, archived INTEGER NOT NULL, summary TEXT NOT NULL,
    hint TEXT, mark TEXT, prompt TEXT, indexed TEXT, internal INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS threads_agent ON threads(agent);
CREATE INDEX IF NOT EXISTS threads_updated ON threads(updated DESC, id);
CREATE INDEX IF NOT EXISTS threads_hint ON threads(hint);
CREATE INDEX IF NOT EXISTS threads_source ON threads(agent, source);
CREATE INDEX IF NOT EXISTS threads_untyped_id ON threads(':' || lower(substr(id,instr(id,':')+1)));
CREATE TABLE IF NOT EXISTS calls (
    parent TEXT NOT NULL, call TEXT NOT NULL, target TEXT, evidence TEXT NOT NULL,
    PRIMARY KEY(parent, call)
);
CREATE INDEX IF NOT EXISTS calls_target ON calls(target);
CREATE TABLE IF NOT EXISTS call_sessions (
    child TEXT NOT NULL, parent TEXT NOT NULL, call TEXT NOT NULL,
    PRIMARY KEY(child,parent,call)
);
CREATE INDEX IF NOT EXISTS call_sessions_parent ON call_sessions(parent);
CREATE TABLE IF NOT EXISTS links (child TEXT PRIMARY KEY, parent TEXT NOT NULL, data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS links_parent ON links(parent);
CREATE VIRTUAL TABLE IF NOT EXISTS messages USING fts5(thread UNINDEXED, title, body);
CREATE TABLE IF NOT EXISTS documents (thread TEXT NOT NULL, row_id INTEGER NOT NULL,
    PRIMARY KEY(thread, row_id));
CREATE TABLE IF NOT EXISTS message_items (row_id INTEGER PRIMARY KEY, thread TEXT NOT NULL, item TEXT NOT NULL, mark TEXT);
CREATE INDEX IF NOT EXISTS message_items_thread ON message_items(thread);
CREATE TABLE IF NOT EXISTS thread_options (thread TEXT PRIMARY KEY, options TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS live_leases (
    thread TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    generation INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS send_receipts (
    thread TEXT NOT NULL,
    client_key TEXT NOT NULL,
    message_id TEXT NOT NULL,
    accepted_at INTEGER NOT NULL,
    PRIMARY KEY(thread, client_key, message_id)
);
CREATE INDEX IF NOT EXISTS send_receipts_accepted ON send_receipts(accepted_at DESC);
";

const SUMMARY: &str = "coalesce((SELECT json_set(summary,'$.archived',json(iif(t.archived,'true','false'))) FROM attached WHERE id=t.id),t.summary), l.data,
    (SELECT count(*) FROM links WHERE parent=t.id), t.internal";
const JOIN: &str = "threads t LEFT JOIN links l ON l.child=t.id";
const VISIBLE_HISTORY: &str = "NOT (t.agent='codex' AND (t.source='cloud'
    OR coalesce(t.summary->>'origin','') IN
        ('chatgpt','Codex desktop catalog (cloud)','Codex desktop catalog (remote)')))";
/// A Codex desktop catalog entry with no transcript of its own; listed with automated sessions.
const CATALOG_STUB: &str = "coalesce(t.summary->>'origin','') = 'Codex desktop catalog (local)'";
const EFFECTIVE_ARCHIVED: &str = "CASE
    WHEN o.value->>'archived' = 1 AND o.value->>'archived_at' IS NOT NULL AND t.updated > (o.value->>'archived_at') THEN t.archived
    ELSE coalesce(o.value->>'archived', t.archived)
END";

#[derive(Default)]
pub(crate) struct Changes {
    pub upserted: Vec<ThreadSummary>,
    pub removed: Vec<String>,
}

#[derive(Default, serde::Serialize)]
pub(crate) struct Filter<'a> {
    pub cwd: Option<&'a str>,
    pub agents: Option<&'a [String]>,
    pub sources: Option<&'a [verre_proto::ThreadSource]>,
    pub parent: Option<&'a str>,
    pub children: bool,
    pub archived: bool,
    pub include_internal: bool,
    pub cursor: Option<(i64, String)>,
}

#[derive(Clone, Copy)]
pub(crate) struct SearchScope<'a> {
    pub agent: Option<&'a str>,
    pub parent: Option<&'a str>,
    pub include_internal: bool,
}

pub(crate) struct Index(Mutex<Connection>, bool, Option<Mutex<Connection>>);

impl Drop for Index {
    fn drop(&mut self) {
        // Close the read-only connection first so the writer is the last handle and SQLite
        // checkpoints and removes the WAL cleanly on shutdown.
        self.2.take();
    }
}

pub(crate) struct ProjectActivity {
    pub path: String,
    pub thread_count: u32,
    pub last_activity_at: i64,
    pub root_thread_count: u32,
    pub last_root_activity_at: Option<i64>,
}

impl Index {
    pub fn temporary() -> Self {
        let conn = Connection::open_in_memory().expect("open temporary index");
        conn.execute_batch(SCHEMA)
            .expect("initialize temporary index");
        Self(Mutex::new(conn), true, None)
    }

    #[cfg(all(
        test,
        feature = "claude",
        feature = "codex",
        feature = "antigravity-store"
    ))]
    pub fn suppress_workspace_reads(&mut self) {
        self.1 = false;
    }

    pub fn open(root: &Path) -> Result<Self> {
        for name in [
            "index.db",
            "index.db-wal",
            "index.db-shm",
            "index.db-journal",
        ] {
            let path = root.join(name);
            if let Ok(metadata) = fs::symlink_metadata(&path) {
                if metadata.file_type().is_symlink()
                    || fs::canonicalize(&path).map_err(internal)?
                        != fs::canonicalize(root).map_err(internal)?.join(name)
                {
                    return Err(internal("Index file redirects outside its location"));
                }
            }
        }
        let path = root.join("index.db");
        let open = || -> Result<_> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .mode(0o600)
                    .open(&path)
                    .map_err(internal)?;
            }
            Ok(())
        };
        let connect = || {
            let mut conn = Connection::open(&path)?;
            conn.busy_timeout(Duration::from_secs(5))?;
            conn.execute_batch(SCHEMA)?;
            migrate_internal(&mut conn)?;
            Ok(conn)
        };
        open()?;
        let conn = match connect() {
            Err(rusqlite::Error::SqliteFailure(error, _))
                if matches!(
                    error.code,
                    ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
                ) =>
            {
                for name in [
                    "index.db",
                    "index.db-wal",
                    "index.db-shm",
                    "index.db-journal",
                ] {
                    match fs::remove_file(root.join(name)) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(internal(error)),
                    }
                }
                open()?;
                connect().map_err(internal)?
            }
            other => other.map_err(internal)?,
        };
        // Home holds the exclusive directory lock. Clear the previous run's live rows
        // in SCHEMA so the WAL reader sees the same attached sessions as the writer.
        let reader = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(internal)?;
        reader
            .busy_timeout(Duration::from_secs(5))
            .map_err(internal)?;
        reader
            .execute_batch("PRAGMA temp_store = MEMORY;")
            .map_err(internal)?;
        Ok(Self(Mutex::new(conn), true, Some(Mutex::new(reader))))
    }

    /// Rebuilds the file when at least 64 MiB and a quarter of it are pages SQLite freed but
    /// never returns on its own. Returns the bytes given back.
    pub fn compact_if_wasteful(&self) -> Result<u64> {
        self.compact_above(64 * 1024 * 1024)
    }

    fn compact_above(&self, waste: i64) -> Result<u64> {
        if self.2.is_none() {
            return Ok(0);
        }
        let conn = self.0.lock().unwrap();
        let pragma = |name: &str| -> Result<i64> {
            conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
                .map_err(internal)
        };
        let (free, pages, size) = (
            pragma("freelist_count")?,
            pragma("page_count")?,
            pragma("page_size")?,
        );
        if free * size < waste || free * 4 < pages {
            return Ok(0);
        }
        let result = conn.execute_batch("PRAGMA temp_store = FILE; VACUUM;");
        let restored =
            conn.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA wal_checkpoint(TRUNCATE);");
        result.map_err(internal)?;
        restored.map_err(internal)?;
        Ok(u64::try_from((pages - pragma("page_count")?) * size).unwrap_or(0))
    }

    fn reader(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.2.as_ref().unwrap_or(&self.0).lock().unwrap()
    }

    pub fn get(&self, id: &str) -> Result<Option<ThreadSummary>> {
        get(&self.reader(), id)
    }

    /// The options a thread's live session last reported, shown while no agent runs for it.
    pub fn thread_options(&self, id: &str) -> Result<Option<Vec<verre_proto::ConfigOption>>> {
        let conn = self.reader();
        let data: Option<String> = conn
            .query_row(
                "SELECT options FROM thread_options WHERE thread=?1",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(internal)?;
        Ok(data.and_then(|data| serde_json::from_str(&data).ok()))
    }

    /// Records the options a thread's session reported. An empty list is kept: the agent said it
    /// has no options, which must not fall back to an older cached set.
    pub fn set_thread_options(
        &self,
        id: &str,
        options: &[verre_proto::ConfigOption],
    ) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO thread_options(thread,options) VALUES (?1,?2)
                 ON CONFLICT(thread) DO UPDATE SET options=excluded.options
                 WHERE options<>excluded.options",
                params![id, json(&options)?],
            )
            .map_err(internal)?;
        Ok(())
    }

    pub fn projects(&self, overlays: &str) -> Result<Vec<ProjectActivity>> {
        let conn = self.reader();
        let mut stmt = conn
            .prepare_cached(&format!(
                "WITH project_threads AS (
                SELECT t.cwd, t.updated, l.child IS NULL AND t.internal=0
                    AND NOT ({EFFECTIVE_ARCHIVED}) AS root
                FROM threads t LEFT JOIN links l ON l.child=t.id
                LEFT JOIN json_each(?1) o ON o.key=t.id
                WHERE t.cwd IS NOT NULL AND {VISIBLE_HISTORY}
            )
            SELECT cwd, count(*), max(updated), count(*) FILTER (WHERE root),
                   max(updated) FILTER (WHERE root) FROM project_threads GROUP BY cwd",
            ))
            .map_err(internal)?;
        collect(&mut stmt, [overlays], |row| {
            Ok(ProjectActivity {
                path: row.get(0)?,
                thread_count: row.get(1)?,
                last_activity_at: row.get(2)?,
                root_thread_count: row.get(3)?,
                last_root_activity_at: row.get(4)?,
            })
        })
    }

    pub fn list(
        &self,
        filter: &Filter<'_>,
        limit: usize,
        overlays: &str,
    ) -> Result<Vec<ThreadSummary>> {
        let conn = self.reader();
        let mut stmt = conn.prepare_cached(&format!(
            "WITH f AS (SELECT ?1 AS v), overlay AS (SELECT key, value FROM json_each(?2))
             SELECT {SUMMARY} FROM {JOIN} CROSS JOIN f LEFT JOIN overlay o ON o.key=t.id
             WHERE (f.v->>'archived' OR NOT ({EFFECTIVE_ARCHIVED}))
               AND (f.v->>'cwd' IS NULL OR t.cwd=f.v->>'cwd')
               AND (f.v->>'agents' IS NULL OR t.agent IN (SELECT value FROM json_each(f.v,'$.agents')))
               AND (f.v->>'sources' IS NULL OR t.source IN (SELECT value FROM json_each(f.v,'$.sources')))
               AND (t.internal=0 OR f.v->>'include_internal' OR f.v->>'parent' IS NOT NULL
                    OR 'exec' IN (SELECT value FROM json_each(f.v,'$.sources')))
               AND {VISIBLE_HISTORY}
               AND (NOT {CATALOG_STUB} OR f.v->>'include_internal')
               AND (CASE WHEN f.v->>'parent' IS NOT NULL THEN l.parent=f.v->>'parent'
                    ELSE f.v->>'children' OR l.parent IS NULL END)
               AND (f.v->>'cursor' IS NULL OR t.updated < f.v->>'$.cursor[0]'
                    OR (t.updated=f.v->>'$.cursor[0]' AND t.id>f.v->>'$.cursor[1]'))
             ORDER BY t.updated DESC, t.id LIMIT ?3"
        )).map_err(internal)?;
        collect(
            &mut stmt,
            params![json(filter)?, overlays, limit as i64],
            row_summary,
        )
    }

    pub fn active_roots(&self) -> Result<Vec<ThreadSummary>> {
        let conn = self.reader();
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT json_set(a.summary,'$.archived',json(iif(t.archived,'true','false'))), l.data, (SELECT count(*) FROM links WHERE parent=t.id), t.internal
                 FROM attached a CROSS JOIN threads t ON t.id=a.id LEFT JOIN links l ON l.child=t.id
                 WHERE l.parent IS NULL AND {VISIBLE_HISTORY}
                   AND (a.summary->>'status' IN ('running','awaiting_input')
                        OR (a.summary->>'status'='error' AND a.summary->>'unseenFailureId' IS NOT NULL))
                 ORDER BY t.updated DESC,t.id"
            ))
            .map_err(internal)?;
        collect(&mut stmt, [], row_summary)
    }

    pub fn set_archived(&self, id: &str, archived: bool) -> Result<()> {
        set_archived(&self.0.lock().unwrap(), id, archived)
    }

    pub fn set_native_title(&self, id: &str, title: &str) -> Result<()> {
        let conn = self.0.lock().unwrap();
        let updated = conn
            .execute(
                "UPDATE threads SET summary=json_set(summary,'$.title',?2) WHERE id=?1",
                params![id, title],
            )
            .map_err(internal)?;
        if updated > 0 {
            set_title(&conn, id, title)?;
        }
        Ok(())
    }

    pub fn sync_deepseek_archive(&self, archived: &HashSet<String>) -> Result<Vec<ThreadSummary>> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        let rows = {
            let mut stmt = tx
                .prepare_cached("SELECT id, archived FROM threads WHERE agent='deepseek'")
                .map_err(internal)?;
            collect(&mut stmt, [], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })?
        };
        let mut changed = Vec::new();
        for (id, was_archived) in rows {
            let is_archived = archived.contains(id.strip_prefix("deepseek:").unwrap_or(&id));
            if is_archived == was_archived {
                continue;
            }
            set_archived(&tx, &id, is_archived)?;
            if let Some(summary) = get(&tx, &id)? {
                changed.push(summary);
            }
        }
        tx.commit().map_err(internal)?;
        Ok(changed)
    }

    pub fn marks(&self, agent: &str) -> Result<Vec<Mark>> {
        let conn = self.reader();
        let mut stmt = conn
            .prepare_cached("SELECT id, mark, indexed FROM threads WHERE agent=?1")
            .map_err(internal)?;
        collect(&mut stmt, [agent], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
    }

    pub fn mark(
        &self,
        thread: &ThreadSummary,
        hint: Option<&str>,
        mark: &str,
        title: &str,
    ) -> Result<Changes> {
        self.change(thread, Some((hint, mark)), None, title, None)
    }

    pub fn index(
        &self,
        thread: &ThreadSummary,
        mark: Option<&str>,
        projection: &Projection,
        title: &str,
    ) -> Result<Changes> {
        self.change(thread, None, Some((mark, projection)), title, None)
    }

    /// Indexes a projection that covers only part of a live thread, because its agent could not
    /// replay the earlier messages. Rows indexed before stay; only those written under `part`
    /// are replaced.
    pub fn index_part(
        &self,
        thread: &ThreadSummary,
        part: &str,
        projection: &Projection,
        title: &str,
    ) -> Result<Changes> {
        self.change(thread, None, Some((None, projection)), title, Some(part))
    }

    /// Records that already indexed transcripts match these content marks, without re-reading
    /// them. Used when the mark format changes but the transcripts did not.
    pub fn retag_indexed(&self, threads: &[(String, String)]) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        for (id, mark) in threads {
            tx.execute(
                "UPDATE message_items SET mark=?2 WHERE thread=?1
                 AND mark IS (SELECT indexed FROM threads WHERE id=?1)",
                params![id, mark],
            )
            .map_err(internal)?;
            tx.execute(
                "UPDATE threads SET indexed=?2 WHERE id=?1 AND indexed IS NOT NULL",
                params![id, mark],
            )
            .map_err(internal)?;
        }
        tx.commit().map_err(internal)
    }

    #[cfg(test)]
    pub(crate) fn execute_for_test(&self, sql: &str) {
        self.0.lock().unwrap().execute_batch(sql).unwrap();
    }

    pub fn attached(&self, thread: &ThreadSummary, title: &str) -> Result<()> {
        self.change(thread, None, None, title, None).map(drop)
    }

    fn change(
        &self,
        thread: &ThreadSummary,
        native: Option<(Option<&str>, &str)>,
        projection: Option<(Option<&str>, &Projection)>,
        title: &str,
        part: Option<&str>,
    ) -> Result<Changes> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        let old = get(&tx, &thread.id)?;
        let mut affected = HashSet::from([thread.id.clone()]);
        let mut published = affected.clone();
        let chosen = match (&old, native, projection) {
            (Some(old), Some(_), _) if old.live => old,
            (Some(old), None, Some(_)) => old,
            _ => thread,
        };
        let deepseek = old
            .as_ref()
            .filter(|old| thread.agent_id == "deepseek" && old.archived != chosen.archived)
            .map(|old| {
                let mut summary = chosen.clone();
                summary.archived = old.archived;
                summary
            });
        let chosen = deepseek.as_ref().unwrap_or(chosen);
        let new_calls = projection
            .filter(|(mark, _)| mark.is_none() || !chosen.live)
            .map(|(_, projection)| call_rows(&projection.calls))
            .transpose()?;
        let new_calls = match new_calls {
            Some(rows) if part.is_some() => Some(rows.merged(stored_call_rows(&tx, &thread.id)?)),
            rows => rows,
        };
        // Re-projecting an unchanged transcript leaves every link as it was; skipping the relink
        // keeps bulk reindexing from rescanning all possible children of each parent. A workspace
        // file a call fed to a child is read again when that child relinks itself; rereading it
        // for every parent reindex made the rebuild as slow as before.
        let calls_changed = match &new_calls {
            Some(rows) => *rows != stored_call_rows(&tx, &thread.id)?,
            None => false,
        };
        if calls_changed
            || old
                .as_ref()
                .is_none_or(|old| old.created_at != chosen.created_at)
        {
            affected.extend(dependents(&tx, &thread.id)?);
        }
        let internal_flag = chosen.source != ThreadSource::Verre
            && (classified(chosen)
                || (chosen.live && (classified(thread) || old.as_ref().is_some_and(classified))));
        save(&tx, chosen, internal_flag)?;
        if native.is_none() && projection.is_none() {
            if thread.live {
                tx.execute(
                    "INSERT OR REPLACE INTO attached VALUES (?1,?2)",
                    params![thread.id, json(thread)?],
                )
                .map_err(internal)?;
            } else {
                tx.execute("DELETE FROM attached WHERE id=?1", [&thread.id])
                    .map_err(internal)?;
            }
        }
        if let Some((hint, mark)) = native {
            tx.execute(
                "UPDATE threads SET hint=?2, mark=?3 WHERE id=?1",
                params![thread.id, hint, mark],
            )
            .map_err(internal)?;
        }
        if let Some((mark, projection)) = projection {
            if mark.is_none() || !chosen.live {
                tx.execute(
                    "UPDATE threads SET prompt=CASE WHEN ?4 THEN coalesce(prompt,?2) ELSE ?2 END,
                     indexed=?3 WHERE id=?1",
                    params![thread.id, projection.prompt, mark, part.is_some()],
                )
                .map_err(internal)?;
                replace_documents(&tx, &thread.id, mark, &projection.messages, part)?;
                if let Some(rows) = new_calls.as_ref().filter(|_| calls_changed) {
                    tx.execute("DELETE FROM calls WHERE parent=?1", [&thread.id])
                        .map_err(internal)?;
                    tx.execute("DELETE FROM call_sessions WHERE parent=?1", [&thread.id])
                        .map_err(internal)?;
                    for (key, target, evidence) in &rows.calls {
                        tx.execute(
                            "INSERT INTO calls VALUES (?1,?2,?3,?4)",
                            params![thread.id, key, target, evidence],
                        )
                        .map_err(internal)?;
                    }
                    for (child, key) in &rows.sessions {
                        tx.execute(
                            "INSERT OR IGNORE INTO call_sessions VALUES (?1,?2,?3)",
                            params![child, thread.id, key],
                        )
                        .map_err(internal)?;
                    }
                    affected.extend(dependents(&tx, &thread.id)?);
                }
            }
        }
        set_title(&tx, &thread.id, title)?;
        let own_link = parent(&tx, &thread.id).map_err(internal)?;
        for id in affected {
            relink(&tx, &id, &mut published, self.1).map_err(internal)?;
        }
        // A child rejected because linking it would close a cycle through this thread may be
        // acceptable once this thread's own parent changes.
        if !calls_changed && parent(&tx, &thread.id).map_err(internal)? != own_link {
            for id in dependents(&tx, &thread.id)? {
                relink(&tx, &id, &mut published, self.1).map_err(internal)?;
            }
        }
        let mut upserted = Vec::new();
        for id in published {
            let current = get(&tx, &id)?;
            if id == thread.id && current == old {
                continue;
            }
            upserted.extend(current);
        }
        tx.commit().map_err(internal)?;
        Ok(Changes {
            upserted,
            removed: Vec::new(),
        })
    }

    pub fn remove(&self, ids: Vec<String>) -> Result<Changes> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        let mut changes = Changes::default();
        let mut affected = HashSet::new();
        let mut published = HashSet::new();
        for id in ids {
            if get(&tx, &id)?.is_some_and(|summary| summary.live) {
                continue;
            }
            affected.extend(dependents(&tx, &id)?);
            published.extend(
                parent(&tx, &id)
                    .map_err(internal)?
                    .map(|value| value.thread_id),
            );
            for sql in [
                "DELETE FROM threads WHERE id=?1",
                "DELETE FROM calls WHERE parent=?1",
                "DELETE FROM call_sessions WHERE parent=?1",
                "DELETE FROM links WHERE child=?1 OR parent=?1",
                "DELETE FROM messages WHERE rowid IN (SELECT row_id FROM documents WHERE thread=?1)",
                "DELETE FROM documents WHERE thread=?1",
                "DELETE FROM message_items WHERE thread=?1",
                "DELETE FROM thread_options WHERE thread=?1",
                "DELETE FROM live_leases WHERE thread=?1",
                "DELETE FROM send_receipts WHERE thread=?1",
            ] {
                tx.execute(sql, [&id]).map_err(internal)?;
            }
            changes.removed.push(id);
        }
        for id in affected {
            relink(&tx, &id, &mut published, self.1).map_err(internal)?;
        }
        for id in published {
            changes.upserted.extend(get(&tx, &id)?);
        }
        tx.commit().map_err(internal)?;
        Ok(changes)
    }

    pub fn created_in_verre(&self) -> Result<Vec<String>> {
        let conn = self.reader();
        let mut stmt = conn
            .prepare_cached("SELECT id FROM threads WHERE source='verre'")
            .map_err(internal)?;
        collect(&mut stmt, [], |row| row.get(0))
    }

    pub fn links(&self) -> Result<Vec<(String, ThreadParent)>> {
        let conn = self.reader();
        let mut stmt = conn
            .prepare_cached("SELECT child, data FROM links ORDER BY child")
            .map_err(internal)?;
        collect(&mut stmt, [], |row| Ok((row.get(0)?, decode(row, 1)?)))
    }

    pub fn rename(&self, id: &str, title: &str) -> Result<()> {
        set_title(&self.0.lock().unwrap(), id, title)
    }

    pub fn children(&self, id: &str) -> Result<Vec<(String, ThreadParent)>> {
        let conn = self.reader();
        let mut stmt = conn
            .prepare_cached("SELECT child, data FROM links WHERE parent=?1 ORDER BY child")
            .map_err(internal)?;
        collect(&mut stmt, [id], |row| Ok((row.get(0)?, decode(row, 1)?)))
    }

    pub fn search(
        &self,
        query: &str,
        limit: usize,
        overlays: &str,
        scope: SearchScope<'_>,
        visible: impl Fn(&ThreadSummary) -> bool,
    ) -> Result<Vec<SearchHit>> {
        let Some(expression) = match_expression(query) else {
            return Ok(Vec::new());
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        let conn = self.reader();
        // Title rows weigh three times a message; a fresh thread weighs up to twice an old one,
        // halfway there after RECENCY_MS; an archived thread weighs half as much.
        let mut stmt = conn
            .prepare_cached(&format!(
                "WITH hits AS MATERIALIZED (
                SELECT messages.thread, bm25(messages, 0.0, 3.0, 1.0) AS score,
                    snippet(messages,-1,char(2),char(3),' … ',24) AS snippet, i.item
                FROM messages LEFT JOIN message_items i
                    ON i.row_id=messages.rowid AND i.thread=messages.thread
                    AND i.mark IS (SELECT indexed FROM threads WHERE id=messages.thread)
                WHERE messages MATCH ?1
             ), best AS (SELECT thread, min(score) AS score, snippet FROM hits GROUP BY thread),
             targets AS (SELECT thread, item, min(score) FROM hits WHERE item IS NOT NULL GROUP BY thread)
             SELECT {SUMMARY}, best.snippet, targets.item FROM best JOIN threads t ON t.id=best.thread
             LEFT JOIN targets ON targets.thread=best.thread
             LEFT JOIN links l ON l.child=t.id
             LEFT JOIN json_each(?2) o ON o.key=t.id
             WHERE (?3 IS NULL OR t.agent=?3) AND (?4 IS NULL OR l.parent=?4)
             AND (?6 OR ((t.internal=0 OR ?4 IS NOT NULL) AND NOT {CATALOG_STUB}))
             AND {VISIBLE_HISTORY}
             ORDER BY best.score * (1.0 + {RECENCY_MS}.0 / ({RECENCY_MS}.0 + max(0, ?5 - t.updated)))
                 * (CASE WHEN {EFFECTIVE_ARCHIVED} THEN {ARCHIVED_WEIGHT} ELSE 1.0 END),
                 t.updated DESC, t.id"
            ))
            .map_err(internal)?;
        let mut rows = stmt
            .query(params![
                expression,
                overlays,
                scope.agent,
                scope.parent,
                now,
                scope.include_internal
            ])
            .map_err(internal)?;
        let mut hits = Vec::new();
        while hits.len() < limit {
            let Some(row) = rows.next().map_err(internal)? else {
                break;
            };
            let thread = row_summary(row).map_err(internal)?;
            if visible(&thread) {
                let snippet: String = row.get(4).map_err(internal)?;
                let item_id: Option<String> = row.get(5).map_err(internal)?;
                hits.push(SearchHit {
                    thread,
                    item_id,
                    snippet: merge_adjacent_marks(&snippet.replace('\u{1}', ""))
                        .replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;")
                        .replace('\u{2}', "<mark>")
                        .replace('\u{3}', "</mark>"),
                });
            }
        }
        Ok(hits)
    }

    pub fn upsert_live_lease(
        &self,
        thread_id: &str,
        status: &str,
        generation: u64,
        ts: i64,
    ) -> Result<()> {
        let conn = self.0.lock().unwrap();
        conn.execute(
            "INSERT INTO live_leases(thread, status, generation, started_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(thread) DO UPDATE SET
                 status=excluded.status,
                 generation=excluded.generation,
                 updated_at=excluded.updated_at",
            params![thread_id, status, generation as i64, ts],
        )
        .map_err(internal)?;
        Ok(())
    }

    pub fn clear_live_lease(&self, thread_id: &str) -> Result<()> {
        let conn = self.0.lock().unwrap();
        conn.execute("DELETE FROM live_leases WHERE thread=?1", [thread_id])
            .map_err(internal)?;
        Ok(())
    }

    /// Transitions any active leases left behind by a previous crashed/restarted core into
    /// `interrupted_by_restart` and returns their thread IDs.
    pub fn reconcile_interrupted_leases(&self, now_ts: i64) -> Result<Vec<String>> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        let interrupted: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT thread FROM live_leases WHERE status IN ('running', 'awaiting_input')",
                )
                .map_err(internal)?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(internal)?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row.map_err(internal)?);
            }
            ids
        };
        if !interrupted.is_empty() {
            tx.execute(
                "UPDATE live_leases SET status='interrupted_by_restart', updated_at=?1
                 WHERE status IN ('running', 'awaiting_input')",
                [now_ts],
            )
            .map_err(internal)?;
        }
        // Expire unacknowledged restart markers older than 7 days so the table stays bounded.
        let cutoff = now_ts.saturating_sub(7 * 24 * 60 * 60 * 1000);
        tx.execute(
            "DELETE FROM live_leases WHERE status='interrupted_by_restart' AND updated_at < ?1",
            [cutoff],
        )
        .map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(interrupted)
    }

    pub fn interrupted_leases(&self) -> Result<HashSet<String>> {
        let conn = self.reader();
        let mut stmt = conn
            .prepare("SELECT thread FROM live_leases WHERE status='interrupted_by_restart'")
            .map_err(internal)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(internal)?;
        let mut ids = HashSet::new();
        for row in rows {
            ids.insert(row.map_err(internal)?);
        }
        Ok(ids)
    }

    pub fn record_send_receipt(
        &self,
        thread_id: &str,
        client_key: &str,
        message_id: &str,
        ts: i64,
        keep: usize,
    ) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        tx.execute(
            "INSERT OR REPLACE INTO send_receipts(thread, client_key, message_id, accepted_at)
             VALUES(?1, ?2, ?3, ?4)",
            params![thread_id, client_key, message_id, ts],
        )
        .map_err(internal)?;
        prune_receipts_tx(&tx, keep).map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(())
    }

    pub fn has_send_receipt(
        &self,
        thread_id: &str,
        client_key: &str,
        message_id: &str,
    ) -> Result<bool> {
        let conn = self.reader();
        conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM send_receipts
                WHERE thread=?1 AND client_key=?2 AND message_id=?3
            )",
            params![thread_id, client_key, message_id],
            |row| row.get::<_, bool>(0),
        )
        .map_err(internal)
    }

    pub fn prune_send_receipts(&self, keep: usize) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        prune_receipts_tx(&tx, keep).map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(())
    }
}

fn prune_receipts_tx(tx: &Transaction<'_>, keep: usize) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM send_receipts
         WHERE rowid NOT IN (
             SELECT rowid FROM send_receipts ORDER BY accepted_at DESC, rowid DESC LIMIT ?1
         )",
        [keep as i64],
    )?;
    Ok(())
}

fn migrate_internal(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('threads') WHERE name='internal')",
        [],
        |row| row.get(0),
    )?;
    let legacy_items: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('documents') WHERE name='item')",
        [],
        |row| row.get(0),
    )?;
    if legacy_items {
        // Pre-release builds kept message IDs in `documents`, which older versions cannot write.
        tx.execute_batch(
            "ALTER TABLE documents DROP COLUMN item; UPDATE threads SET indexed=NULL;",
        )?;
    }
    if !exists {
        tx.execute_batch("ALTER TABLE threads ADD COLUMN internal INTEGER NOT NULL DEFAULT 0")?;
        let mut read = tx.prepare("SELECT id, summary FROM threads")?;
        let mut update = tx.prepare("UPDATE threads SET internal=1 WHERE id=?1")?;
        let mut rows = read.query([])?;
        while let Some(row) = rows.next()? {
            let summary = decode::<ThreadSummary>(row, 1)?;
            if classified(&summary) {
                update.execute([row.get_ref(0)?.as_str()?])?;
            }
        }
    }
    let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version < 1 {
        tx.execute_batch("UPDATE threads SET indexed=NULL; PRAGMA user_version=1;")?;
    }
    if version < 2 {
        let mut updates = Vec::new();
        {
            let mut read = tx.prepare("SELECT id, summary FROM threads")?;
            let mut rows = read.query([])?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let mut summary = decode::<ThreadSummary>(row, 1)?;
                if summary.live || summary.status != ThreadStatus::Idle {
                    summary.live = false;
                    summary.status = ThreadStatus::Idle;
                    if let Ok(encoded) = serde_json::to_string(&summary) {
                        updates.push((id, encoded));
                    }
                }
            }
        }
        let mut update = tx.prepare("UPDATE threads SET summary=?2 WHERE id=?1")?;
        for (id, encoded) in updates {
            update.execute(params![id, encoded])?;
        }
        tx.execute_batch("PRAGMA user_version=2;")?;
    }
    if version < 3 {
        let children = {
            let mut read = tx.prepare("SELECT child FROM links ORDER BY child")?;
            let rows = read.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.execute("DELETE FROM links", [])?;
        let mut changed = HashSet::new();
        for child in children {
            relink(&tx, &child, &mut changed, true)?;
        }
        tx.pragma_update(None, "user_version", 3)?;
    }
    if version < 4 {
        let existing_children = {
            let mut read = tx.prepare("SELECT child FROM links ORDER BY child")?;
            let children = read.query_map([], |row| row.get::<_, String>(0))?;
            children.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.execute_batch(
            "DELETE FROM call_sessions WHERE EXISTS(
                 SELECT 1 FROM calls c WHERE c.parent=call_sessions.parent
                 AND c.call=call_sessions.call AND c.target IS NULL
             );
             DELETE FROM calls WHERE target IS NULL;
             UPDATE threads SET mark=NULL, indexed=NULL;",
        )?;
        let mut changed = HashSet::new();
        for child in existing_children {
            relink(&tx, &child, &mut changed, true)?;
        }
        tx.pragma_update(None, "user_version", 4)?;
    }
    if version < 5 {
        tx.execute_batch("UPDATE threads SET indexed=NULL; PRAGMA user_version=5;")?;
    }
    // An older version may have rewritten a thread's documents without touching message_items,
    // or removed threads without their remembered options.
    tx.execute_batch(
        "DELETE FROM message_items WHERE NOT EXISTS(SELECT 1 FROM documents d
             WHERE d.thread=message_items.thread AND d.row_id=message_items.row_id);
         DELETE FROM thread_options WHERE thread NOT IN (SELECT id FROM threads);
         UPDATE threads SET indexed=NULL WHERE indexed IS NOT NULL AND EXISTS(
             SELECT 1 FROM documents d WHERE d.thread=threads.id AND d.row_id>0
             AND NOT EXISTS(SELECT 1 FROM message_items i WHERE i.row_id=d.row_id
                 AND i.thread=d.thread AND i.mark IS threads.indexed));",
    )?;
    tx.commit()
}

pub(crate) fn classified(thread: &ThreadSummary) -> bool {
    thread.internal
        || session_is_internal(
            &thread.agent_id,
            thread.source,
            thread.origin.as_deref(),
            &thread.title,
            thread.preview.as_deref(),
        )
}

fn save(conn: &Connection, thread: &ThreadSummary, internal_flag: bool) -> Result<()> {
    let mut summary = thread.clone();
    summary.internal = internal_flag;
    // Live/active/error states are ephemeral to the current run and live in the `attached` table.
    summary.live = false;
    summary.status = ThreadStatus::Idle;
    summary.unseen_failure_id = None;
    summary.parent = None;
    summary.child_count = 0;
    conn.execute(
        "INSERT INTO threads(id,agent,cwd,source,updated,archived,summary,internal)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(id) DO UPDATE SET
         cwd=excluded.cwd,source=excluded.source,updated=excluded.updated,archived=excluded.archived,
         summary=excluded.summary,internal=excluded.internal
         WHERE summary<>excluded.summary OR internal<>excluded.internal",
        params![thread.id, thread.agent_id, thread.cwd, json(&thread.source)?.trim_matches('"'),
            thread.updated_at, thread.archived, json(&summary)?, internal_flag],
    ).map_err(internal)?;
    Ok(())
}

fn parent(conn: &Connection, id: &str) -> rusqlite::Result<Option<ThreadParent>> {
    conn.query_row("SELECT data FROM links WHERE child=?1", [id], |row| {
        decode(row, 0)
    })
    .optional()
}

/// The `calls` and `call_sessions` rows one parent's projection stores, in a stable order.
#[derive(PartialEq, Eq)]
struct CallRows {
    calls: Vec<(String, Option<String>, String)>,
    sessions: Vec<(String, String)>,
}

impl CallRows {
    /// These rows plus the stored ones they do not replace.
    fn merged(mut self, stored: CallRows) -> CallRows {
        let keys: HashSet<String> = self.calls.iter().map(|(key, ..)| key.clone()).collect();
        self.calls.extend(
            stored
                .calls
                .into_iter()
                .filter(|(key, ..)| !keys.contains(key)),
        );
        self.sessions.extend(
            stored
                .sessions
                .into_iter()
                .filter(|(_, key)| !keys.contains(key)),
        );
        self.calls.sort();
        self.sessions.sort();
        self.sessions.dedup();
        self
    }
}

fn call_rows(calls: &[Call]) -> Result<CallRows> {
    let mut rows = CallRows {
        calls: Vec::new(),
        sessions: Vec::new(),
    };
    for call in calls {
        let evidence = json(call)?;
        let targets = call.targets.iter().map(|target| Some(target.as_str()));
        for target in call
            .targets
            .is_empty()
            .then_some(None)
            .into_iter()
            .chain(targets)
        {
            let prefix = target.unwrap_or_default();
            let key = format!("{prefix}:{}", call.id);
            rows.sessions.extend(
                call.ids
                    .iter()
                    .map(|child| (format!("{prefix}:{child}"), key.clone())),
            );
            rows.calls
                .push((key, target.map(str::to_owned), evidence.clone()));
        }
    }
    rows.calls.sort();
    rows.sessions.sort();
    rows.sessions.dedup();
    Ok(rows)
}

fn stored_call_rows(conn: &Connection, parent: &str) -> Result<CallRows> {
    let mut calls = conn
        .prepare_cached("SELECT call, target, evidence FROM calls WHERE parent=?1")
        .map_err(internal)?;
    let mut calls = collect(&mut calls, [parent], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    let mut sessions = conn
        .prepare_cached("SELECT child, call FROM call_sessions WHERE parent=?1")
        .map_err(internal)?;
    let mut sessions = collect(&mut sessions, [parent], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    calls.sort();
    sessions.sort();
    Ok(CallRows { calls, sessions })
}

fn dependents(conn: &Connection, id: &str) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT child FROM links WHERE parent=?1 UNION
         SELECT id FROM threads WHERE hint=?1 UNION
         SELECT child FROM call_sessions WHERE parent=?1 UNION
         SELECT t.id FROM threads t JOIN call_sessions s
           ON s.child=':' || lower(substr(t.id,instr(t.id,':')+1))
           WHERE s.parent=?1 AND s.child LIKE ':%' UNION
         SELECT t.id FROM threads t JOIN (SELECT DISTINCT target FROM calls WHERE parent=?1) c
         ON t.agent=c.target WHERE t.source IN ('exec','unknown') UNION
         SELECT t.id FROM threads t JOIN calls c ON c.parent=?1 AND c.target IS NULL
           AND c.evidence->>'launch' WHERE t.source IN ('exec','unknown')
           AND t.summary->>'createdAt' BETWEEN c.evidence->>'start'
           AND c.evidence->>'start' + ?2",
        )
        .map_err(internal)?;
    collect(&mut stmt, params![id, links::LAUNCH_WINDOW], |row| {
        row.get(0)
    })
}

fn relink(
    tx: &Transaction<'_>,
    id: &str,
    changed: &mut HashSet<String>,
    workspace_reads: bool,
) -> rusqlite::Result<()> {
    let Some((summary, hint, prompt)) = tx
        .query_row(
            "SELECT t.summary,h.id,t.prompt,t.internal FROM threads t
             LEFT JOIN threads h ON h.id=t.hint AND h.id<>t.id WHERE t.id=?1",
            [id],
            |row| {
                let mut summary = decode::<ThreadSummary>(row, 0)?;
                summary.internal = row.get(3)?;
                Ok((
                    summary,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(());
    };
    let old = parent(tx, id)?;
    let untyped = format!(":{}", summary.native_id.to_ascii_lowercase());
    let known_exact: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM call_sessions WHERE child IN (?1,?2))",
        params![id, untyped],
        |row| row.get(0),
    )?;
    let matching = if known_exact || hint.is_some() || links::eligible(&summary) {
        let mut stmt = tx.prepare_cached(
            "SELECT DISTINCT c.parent,c.evidence
             FROM calls c JOIN threads p ON p.id=c.parent WHERE c.parent<>?1 AND
             (c.target=?2 OR (c.target IS NOT NULL AND c.parent=?3) OR (c.target IS NULL AND (EXISTS(
               SELECT 1 FROM call_sessions s WHERE s.child=?4 AND s.parent=c.parent AND s.call=c.call
             ) OR (c.evidence->>'launch' AND ?5 BETWEEN c.evidence->>'start'
               AND c.evidence->>'start' + ?6))))",
        )?;
        let calls = stmt.query_map(
            params![
                id,
                summary.agent_id,
                hint,
                untyped,
                summary.created_at,
                links::LAUNCH_WINDOW
            ],
            |row| Ok((row.get::<_, String>(0)?, decode::<Call>(row, 1)?)),
        )?;
        let mut best = links::Matcher::new(&summary, hint.as_deref(), prompt.as_deref());
        for call in calls {
            let (parent, call) = call?;
            best.consider_with_workspace_reads(parent, &call, workspace_reads);
        }
        best.finish()
    } else {
        None
    };
    let mut ancestor = matching.as_ref().map(|link| link.thread_id.clone());
    let mut visited = HashSet::from([id.to_owned()]);
    let mut cycle = false;
    while let Some(next) = ancestor {
        if !visited.insert(next.clone()) {
            cycle = true;
            break;
        }
        ancestor = parent(tx, &next)?.map(|link| link.thread_id);
    }
    let matching = matching.filter(|_| !cycle);
    if old != matching {
        changed.insert(id.into());
        changed.extend(old.map(|link| link.thread_id));
        if let Some(link) = matching {
            let data = serde_json::to_string(&link)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            tx.execute(
                "INSERT OR REPLACE INTO links VALUES (?1,?2,?3)",
                params![id, link.thread_id, data],
            )?;
            changed.insert(link.thread_id);
        } else {
            tx.execute("DELETE FROM links WHERE child=?1", [id])?;
        }
    }
    Ok(())
}

fn replace_documents(
    conn: &Connection,
    id: &str,
    mark: Option<&str>,
    messages: &[IndexedMessage],
    part: Option<&str>,
) -> Result<()> {
    if let Some(part) = part {
        conn.execute(
            "DELETE FROM messages WHERE rowid IN
             (SELECT row_id FROM message_items WHERE thread=?1 AND mark=?2)",
            [id, part],
        )
        .map_err(internal)?;
        conn.execute(
            "DELETE FROM documents WHERE thread=?1 AND row_id IN
             (SELECT row_id FROM message_items WHERE thread=?1 AND mark=?2)",
            [id, part],
        )
        .map_err(internal)?;
        conn.execute(
            "DELETE FROM message_items WHERE thread=?1 AND mark=?2",
            [id, part],
        )
        .map_err(internal)?;
    } else {
        conn.execute("DELETE FROM messages WHERE rowid IN (SELECT row_id FROM documents WHERE thread=?1 AND row_id>0)", [id]).map_err(internal)?;
        conn.execute("DELETE FROM documents WHERE thread=?1 AND row_id>0", [id])
            .map_err(internal)?;
        conn.execute("DELETE FROM message_items WHERE thread=?1", [id])
            .map_err(internal)?;
    }
    let mark = part.or(mark);
    let mut row_id: i64 = conn
        .query_row(
            "SELECT max(0,coalesce(max(rowid),0)) FROM messages",
            [],
            |row| row.get(0),
        )
        .map_err(internal)?;
    for message in messages {
        row_id += 1;
        conn.execute(
            "INSERT INTO messages(rowid,thread,body) VALUES (?1,?2,?3)",
            params![row_id, id, tokenize(&message.text)],
        )
        .map_err(internal)?;
        conn.execute(
            "INSERT INTO documents(thread,row_id) VALUES (?1,?2)",
            params![id, row_id],
        )
        .map_err(internal)?;
        conn.execute(
            "INSERT OR REPLACE INTO message_items(row_id,thread,item,mark) VALUES (?1,?2,?3,?4)",
            params![row_id, id, message.item_id, mark],
        )
        .map_err(internal)?;
    }
    Ok(())
}

fn set_archived(conn: &Connection, id: &str, archived: bool) -> Result<()> {
    conn.execute(
        "UPDATE threads SET archived=?2, summary=json_set(summary,'$.archived',json(?3)) WHERE id=?1",
        params![id, archived, if archived { "true" } else { "false" }],
    ).map_err(internal)?;
    Ok(())
}

fn set_title(conn: &Connection, id: &str, title: &str) -> Result<()> {
    let row: i64 = conn
        .query_row("SELECT -rowid FROM threads WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .map_err(internal)?;
    let title = tokenize(title);
    let old: Option<String> = conn
        .query_row("SELECT title FROM messages WHERE rowid=?1", [row], |row| {
            row.get(0)
        })
        .optional()
        .map_err(internal)?;
    if old.as_ref() != Some(&title) {
        conn.execute(
            "INSERT OR REPLACE INTO messages(rowid,thread,title) VALUES (?1,?2,?3)",
            params![row, id, title],
        )
        .map_err(internal)?;
        conn.execute(
            "INSERT OR IGNORE INTO documents(thread,row_id) VALUES (?1,?2)",
            params![id, row],
        )
        .map_err(internal)?;
    }
    Ok(())
}

const RECENCY_MS: i64 = 14 * 24 * 60 * 60 * 1000;
const ARCHIVED_WEIGHT: &str = "0.5";

/// Every term must match, each from the start of a word, so results follow typing. Quoted text
/// is one exact phrase. CJK text is indexed per character and needs no prefix.
fn match_expression(query: &str) -> Option<String> {
    let mut terms: Vec<(String, bool)> = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for character in query.chars() {
        if character == '"' || (character.is_whitespace() && !quoted) {
            if !current.is_empty() {
                terms.push((std::mem::take(&mut current), quoted));
            }
            if character == '"' {
                quoted = !quoted;
            }
        } else {
            current.push(character);
        }
    }
    let open_phrase = quoted && !current.is_empty();
    if !current.is_empty() {
        terms.push((current, quoted));
    }
    terms.retain(|(text, _)| text.chars().any(char::is_alphanumeric));
    let last = terms.len().checked_sub(1)?;
    let parts: Vec<String> = terms
        .iter()
        .enumerate()
        .map(|(index, (text, quoted))| {
            let phrase = format!("\"{}\"", tokenize(text).replace('"', "\"\""));
            let typing = !quoted || (index == last && open_phrase);
            let word_end = text
                .chars()
                .last()
                .is_some_and(|character| character.is_alphanumeric() && !is_cjk(character));
            if typing && word_end {
                format!("{phrase}*")
            } else {
                phrase
            }
        })
        .collect();
    Some(parts.join(" AND "))
}

fn is_cjk(character: char) -> bool {
    matches!(character as u32, 0x3040..=0x30ff | 0x3400..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x323af)
}

fn tokenize(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for character in text.chars() {
        let cjk = is_cjk(character);
        if cjk {
            result.push('\u{1}');
        }
        result.push(if matches!(character, '\u{1}'..='\u{3}') {
            ' '
        } else {
            character
        });
        if cjk {
            result.push('\u{1}');
        }
    }
    result
}

/// FTS marks each matched token on its own, so a phrase typed as several words comes back as
/// separate marks with only spaces or CJK joiners between them. Joins those runs into one mark.
fn merge_adjacent_marks(snippet: &str) -> String {
    let mut merged = String::with_capacity(snippet.len());
    let mut rest = snippet;
    while let Some(end) = rest.find('\u{3}') {
        merged.push_str(&rest[..end]);
        let after = &rest[end + '\u{3}'.len_utf8()..];
        let gap = after.len() - after.trim_start_matches([' ', '\u{1}']).len();
        if after[gap..].starts_with('\u{2}') {
            merged.push_str(&after[..gap]);
            rest = &after[gap + '\u{2}'.len_utf8()..];
        } else {
            merged.push('\u{3}');
            rest = after;
        }
    }
    merged.push_str(rest);
    merged
}

fn get(conn: &Connection, id: &str) -> Result<Option<ThreadSummary>> {
    conn.query_row(
        &format!("SELECT {SUMMARY} FROM {JOIN} WHERE t.id=?1 AND {VISIBLE_HISTORY}"),
        [id],
        row_summary,
    )
    .optional()
    .map_err(internal)
}

fn collect<T>(
    stmt: &mut rusqlite::Statement<'_>,
    params: impl rusqlite::Params,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    stmt.query_map(params, map)
        .map_err(internal)?
        .collect::<rusqlite::Result<_>>()
        .map_err(internal)
}

fn row_summary(row: &Row<'_>) -> rusqlite::Result<ThreadSummary> {
    let mut summary: ThreadSummary = decode(row, 0)?;
    summary.parent = None;
    if row.get_ref(1)?.as_str_or_null()?.is_some() {
        summary.parent = Some(decode(row, 1)?);
    }
    summary.child_count = row.get(2)?;
    summary.internal = row.get(3)?;
    Ok(summary)
}

fn decode<T: serde::de::DeserializeOwned>(row: &Row<'_>, column: usize) -> rusqlite::Result<T> {
    serde_json::from_str(row.get_ref(column)?.as_str()?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn json(value: &impl serde::Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(internal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use verre_proto::ThreadSource;

    const EVERYTHING: SearchScope<'static> = SearchScope {
        agent: None,
        parent: None,
        include_internal: true,
    };

    #[test]
    fn reads_last_commit_during_indexing() {
        let root = tempfile::tempdir().unwrap();
        let index = Index::open(root.path()).unwrap();
        let mut writer = index.0.lock().unwrap();
        let tx = writer.transaction().unwrap();
        tx.execute("INSERT INTO attached VALUES ('live','{}')", [])
            .unwrap();
        let count = || {
            index
                .reader()
                .query_row("SELECT count(*) FROM attached", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(count(), 0);
        tx.commit().unwrap();
        assert_eq!(count(), 1);
        drop(writer);
        drop(index);
        assert!(!root.path().join("index.db-wal").exists());
        let reopened = Index::open(root.path()).unwrap();
        assert!(reopened.active_roots().unwrap().is_empty());
        assert_eq!(
            reopened
                .reader()
                .query_row("SELECT count(*) FROM attached", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn compacts_only_when_much_of_the_file_is_free() {
        let root = tempfile::tempdir().unwrap();
        let index = Index::open(root.path()).unwrap();
        index.execute_for_test(
            "CREATE TABLE filler(data BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<512)
             INSERT INTO filler SELECT zeroblob(4096) FROM n;",
        );
        assert_eq!(index.compact_above(1024 * 1024).unwrap(), 0);
        index.execute_for_test("DELETE FROM filler;");
        assert_eq!(index.compact_above(64 * 1024 * 1024).unwrap(), 0);
        assert!(index.compact_above(1024 * 1024).unwrap() >= 1024 * 1024);
        assert_eq!(index.compact_above(1024 * 1024).unwrap(), 0);
        assert_eq!(Index::temporary().compact_if_wasteful().unwrap(), 0);
    }

    #[test]
    fn migrates_legacy_index_in_place() {
        let root = tempfile::tempdir().unwrap();
        let index = Index::open(root.path()).unwrap();
        let mut summary = crate::service::summary(
            "codex",
            verre_agent_api::SessionRecord {
                native_id: "child".into(),
                title: "Legacy child".into(),
                preview: None,
                cwd: Some(root.path().into()),
                created_at: None,
                updated_at: 15,
                source: ThreadSource::Exec,
                origin: None,
                model: None,
                resumable: true,
                parent_native_id: None,
                internal: false,
            },
        );
        summary.source = ThreadSource::Cli;
        summary.internal = false;
        summary.id = "codex:parent".into();
        summary.native_id = "parent".into();
        index.mark(&summary, None, "parent-mark", "Parent").unwrap();
        summary.source = ThreadSource::Exec;
        summary.id = "codex:child".into();
        summary.native_id = "child".into();
        index
            .mark(
                &summary,
                Some("codex:parent"),
                "legacy-mark",
                &summary.title,
            )
            .unwrap();
        index
            .0
            .lock()
            .unwrap()
            .execute_batch(
                "ALTER TABLE threads DROP COLUMN internal;
             DROP TABLE message_items;
             UPDATE threads SET summary=json_remove(summary,'$.internal');",
            )
            .unwrap();
        drop(index);

        let migrated = Index::open(root.path()).unwrap();
        let child = migrated.get("codex:child").unwrap().unwrap();
        assert!(child.internal);
        assert_eq!(child.parent.unwrap().thread_id, "codex:parent");
        assert!(migrated
            .marks("codex")
            .unwrap()
            .iter()
            .any(|(id, mark, _)| {
                id == "codex:child" && mark.as_deref() == Some("legacy-mark")
            }));
        let hits = migrated
            .search("Legacy child", 10, "{}", EVERYTHING, |_| true)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].thread.internal);
        assert!(migrated
            .marks("codex")
            .unwrap()
            .iter()
            .all(|(_, _, indexed)| indexed.is_none()));
    }

    #[test]
    fn excludes_legacy_codex_web_and_remote_stubs_from_lists_and_search() {
        let root = tempfile::tempdir().unwrap();
        let index = Index::open(root.path()).unwrap();
        let put = |agent: &str, id: &str, source: ThreadSource, origin: Option<&str>| {
            let summary = crate::service::summary(
                agent,
                verre_agent_api::SessionRecord {
                    native_id: id.into(),
                    title: format!("History {id}"),
                    preview: None,
                    cwd: None,
                    created_at: None,
                    updated_at: 100,
                    source,
                    origin: origin.map(str::to_owned),
                    model: None,
                    resumable: origin.is_none(),
                    parent_native_id: None,
                    internal: false,
                },
            );
            index.mark(&summary, None, id, &summary.title).unwrap();
        };
        put("codex", "local-quick", ThreadSource::Desktop, None);
        put("antigravity", "coding-cloud", ThreadSource::Cloud, None);
        put(
            "codex",
            "local-catalog",
            ThreadSource::Desktop,
            Some("Codex desktop catalog (local)"),
        );
        put(
            "codex",
            "cloud-stub",
            ThreadSource::Cloud,
            Some("Codex desktop catalog (cloud)"),
        );
        put(
            "codex",
            "remote-stub",
            ThreadSource::Desktop,
            Some("Codex desktop catalog (remote)"),
        );
        put(
            "codex",
            "web-thread",
            ThreadSource::Unknown,
            Some("chatgpt"),
        );

        let default_ids: Vec<_> = index
            .list(&Filter::default(), 50, "{}")
            .unwrap()
            .into_iter()
            .map(|t| t.native_id)
            .collect();
        assert_eq!(default_ids, vec!["coding-cloud", "local-quick"]);

        let cloud_sources = [ThreadSource::Cloud];
        let cloud_ids: Vec<_> = index
            .list(
                &Filter {
                    sources: Some(&cloud_sources),
                    include_internal: true,
                    ..Default::default()
                },
                50,
                "{}",
            )
            .unwrap()
            .into_iter()
            .map(|t| t.native_id)
            .collect();
        assert_eq!(cloud_ids, vec!["coding-cloud"]);

        let all_ids: Vec<_> = index
            .list(
                &Filter {
                    include_internal: true,
                    ..Default::default()
                },
                50,
                "{}",
            )
            .unwrap()
            .into_iter()
            .map(|t| t.native_id)
            .collect();
        assert_eq!(
            all_ids,
            vec!["coding-cloud", "local-catalog", "local-quick"]
        );

        let mut search_ids: Vec<_> = index
            .search("History", 50, "{}", EVERYTHING, |_| true)
            .unwrap()
            .into_iter()
            .map(|hit| hit.thread.native_id)
            .collect();
        search_ids.sort();
        assert_eq!(search_ids, all_ids);
    }

    #[test]
    fn normalizes_stale_error_status_in_persisted_index_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute_batch("PRAGMA user_version = 1;").unwrap();
            let mut summary = ThreadSummary {
                id: "devin:s1".into(),
                agent_id: "devin".into(),
                native_id: "s1".into(),
                title: "Finished chat".into(),
                preview: None,
                cwd: None,
                created_at: Some(1),
                updated_at: 2,
                source: ThreadSource::Verre,
                origin: None,
                status: ThreadStatus::Error,
                unseen_failure_id: None,
                live: false,
                has_background_tasks: None,
                resumable: true,
                parent: None,
                child_count: 0,
                model: None,
                archived: false,
                pinned: false,
                internal: false,
            };
            let encoded = serde_json::to_string(&summary).unwrap();
            conn.execute(
                "INSERT INTO threads(id,agent,cwd,source,updated,archived,summary,internal)
                 VALUES (?1,'devin',NULL,'verre',2,0,?2,0)",
                params!["devin:s1", encoded],
            )
            .unwrap();
            summary.id = "devin:s2".into();
            summary.native_id = "s2".into();
            summary.status = ThreadStatus::Running;
            summary.live = true;
            let encoded = serde_json::to_string(&summary).unwrap();
            conn.execute(
                "INSERT INTO threads(id,agent,cwd,source,updated,archived,summary,internal)
                 VALUES (?1,'devin',NULL,'verre',3,0,?2,0)",
                params!["devin:s2", encoded],
            )
            .unwrap();
        }
        let index = Index::open(dir.path()).unwrap();
        for id in ["devin:s1", "devin:s2"] {
            let loaded = index.get(id).unwrap().unwrap();
            assert_eq!(loaded.status, ThreadStatus::Idle);
            assert!(!loaded.live);
        }
    }

    #[test]
    fn migrates_v2_links_with_current_source_and_timestamp_rules() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.pragma_update(None, "user_version", 2).unwrap();
        let mut summary = crate::service::summary(
            "devin",
            verre_agent_api::SessionRecord {
                native_id: "parent".into(),
                title: "Parent".into(),
                preview: None,
                cwd: None,
                created_at: Some(20),
                updated_at: 35,
                source: ThreadSource::Cli,
                origin: None,
                model: None,
                resumable: true,
                parent_native_id: None,
                internal: false,
            },
        );
        save(&conn, &summary, false).unwrap();
        let link = ThreadParent {
            thread_id: summary.id,
            call_id: Some("call".into()),
            confidence: verre_proto::LinkConfidence::Exact,
        };
        let evidence = serde_json::json!({
            "id": "call",
            "targets": [],
            "ids": ["desktop", "older", "valid"],
            "command": "Read an existing log",
            "cwd": null,
            "start": null,
            "end": null
        });
        conn.execute(
            "INSERT INTO calls VALUES (?1, ':call', NULL, ?2)",
            params![link.thread_id, evidence.to_string()],
        )
        .unwrap();
        for (native_id, source, created_at) in [
            ("desktop", ThreadSource::Desktop, 30),
            ("older", ThreadSource::Exec, 10),
            ("valid", ThreadSource::Exec, 25),
        ] {
            summary.id = format!("claude:{native_id}");
            summary.agent_id = "claude".into();
            summary.native_id = native_id.into();
            summary.source = source;
            summary.created_at = Some(created_at);
            save(&conn, &summary, false).unwrap();
            conn.execute(
                "INSERT INTO call_sessions VALUES (?1, ?2, ':call')",
                params![format!(":{native_id}"), link.thread_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO links VALUES (?1, ?2, ?3)",
                params![summary.id, link.thread_id, json(&link).unwrap()],
            )
            .unwrap();
        }
        drop(conn);

        let mut reader =
            Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let snapshot = reader.transaction().unwrap();
        assert!(parent(&snapshot, "claude:desktop").unwrap().is_some());
        for _ in 0..2 {
            let index = Index::open(dir.path()).unwrap();
            assert!(index.links().unwrap().is_empty());
            let version: u32 = index
                .0
                .lock()
                .unwrap()
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, 5);
        }
        assert!(parent(&snapshot, "claude:desktop").unwrap().is_some());
        snapshot.commit().unwrap();
        assert!(parent(&reader, "claude:desktop").unwrap().is_none());
    }

    #[test]
    fn migrates_v3_by_scheduling_transcript_reindexing_without_prompt_heuristics() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path()).unwrap();
        let thread = crate::service::summary(
            "kiro",
            verre_agent_api::SessionRecord {
                native_id: "sess_automated".into(),
                title: "Descriptive catalog title".into(),
                preview: None,
                cwd: None,
                created_at: None,
                updated_at: 42,
                source: verre_proto::ThreadSource::Unknown,
                origin: None,
                model: None,
                resumable: true,
                parent_native_id: None,
                internal: false,
            },
        );
        index.mark(&thread, None, "catalog", &thread.title).unwrap();
        {
            let conn = index.0.lock().unwrap();
            conn.execute(
                "UPDATE threads SET prompt=?2,indexed=mark WHERE id=?1",
                params![
                    thread.id,
                    "  <caller_constraints>delegated</caller_constraints>"
                ],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 3).unwrap();
        }
        drop(index);

        let index = Index::open(dir.path()).unwrap();
        let migrated = index.get(&thread.id).unwrap().unwrap();
        assert!(!migrated.internal);
        assert_eq!(migrated.source, verre_proto::ThreadSource::Unknown);
        assert_eq!(index.marks("kiro").unwrap(), [(thread.id, None, None)]);
    }

    #[test]
    fn builds_match_expressions_for_typing() {
        let cjk = |text: &str| format!("\"{}\"", tokenize(text));
        assert_eq!(match_expression("timel").as_deref(), Some("\"timel\"*"));
        assert_eq!(
            match_expression("scroll  jitter").as_deref(),
            Some("\"scroll\"* AND \"jitter\"*")
        );
        assert_eq!(
            match_expression("\"exact phrase\" next").as_deref(),
            Some("\"exact phrase\" AND \"next\"*")
        );
        assert_eq!(
            match_expression("\"open phras").as_deref(),
            Some("\"open phras\"*")
        );
        assert_eq!(
            match_expression("滚动").as_deref(),
            Some(cjk("滚动").as_str())
        );
        assert_eq!(
            match_expression("滚动 bar").as_deref(),
            Some(format!("{} AND \"bar\"*", cjk("滚动")).as_str())
        );
        assert_eq!(
            match_expression("say \"hi\"").as_deref(),
            Some("\"say\"* AND \"hi\"")
        );
        assert_eq!(match_expression("  -- ").as_deref(), None);
    }

    #[test]
    fn search_matches_prefixes_all_terms_and_returns_the_message() {
        let index = Index::temporary();
        let make = |native: &str, title: &str, updated: i64| {
            crate::service::summary(
                "codex",
                verre_agent_api::SessionRecord {
                    native_id: native.into(),
                    title: title.into(),
                    preview: None,
                    cwd: None,
                    created_at: None,
                    updated_at: updated,
                    source: ThreadSource::Cli,
                    origin: None,
                    model: None,
                    resumable: true,
                    parent_native_id: None,
                    internal: false,
                },
            )
        };
        let message = |item: &str, text: &str| IndexedMessage {
            item_id: item.into(),
            text: text.into(),
        };
        let first = make("first", "Unrelated title", 10);
        index
            .index(
                &first,
                Some("m"),
                &Projection {
                    messages: vec![
                        message("first:a", "The timeline jitters at the bottom"),
                        message("first:b", "滚动条在抖动"),
                    ],
                    ..Projection::default()
                },
                &first.title,
            )
            .unwrap();
        let second = make("second", "Timeline notes", 20);
        index
            .index(
                &second,
                Some("m"),
                &Projection {
                    messages: vec![message("second:a", "Nothing about scrolling timelines")],
                    ..Projection::default()
                },
                &second.title,
            )
            .unwrap();
        let search = |query: &str| {
            index
                .search(query, 10, "{}", EVERYTHING, |_| true)
                .unwrap()
                .into_iter()
                .map(|hit| (hit.thread.id, hit.item_id))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            search("timel"),
            [
                ("codex:second".to_string(), Some("second:a".to_string())),
                ("codex:first".to_string(), Some("first:a".to_string())),
            ]
        );
        assert_eq!(
            search("bott jitt"),
            [("codex:first".to_string(), Some("first:a".to_string()))]
        );
        assert!(search("bottom scrolling").is_empty());
        assert_eq!(
            search("抖动"),
            [("codex:first".to_string(), Some("first:b".to_string()))]
        );
        assert!(search("\"bottom timeline\"").is_empty());
    }

    #[test]
    fn reindexing_unchanged_calls_keeps_links_without_relinking_children() {
        let index = Index::temporary();
        let make = |native: &str, source: ThreadSource, created: i64| {
            crate::service::summary(
                "codex",
                verre_agent_api::SessionRecord {
                    native_id: native.into(),
                    title: native.into(),
                    preview: None,
                    cwd: None,
                    created_at: Some(created),
                    updated_at: created,
                    source,
                    origin: None,
                    model: None,
                    resumable: true,
                    parent_native_id: None,
                    internal: false,
                },
            )
        };
        let parent = make("parent", ThreadSource::Cli, 10);
        let child = make("child", ThreadSource::Exec, 20);
        index.mark(&child, None, "child-mark", "child").unwrap();
        let call: Call = serde_json::from_value(serde_json::json!({
            "id": "spawn", "targets": ["codex"], "ids": ["child"],
            "command": "codex exec", "cwd": null, "start": 15, "end": null
        }))
        .unwrap();
        let projection = |calls: Vec<Call>| Projection {
            calls,
            ..Projection::default()
        };
        index
            .index(
                &parent,
                Some("p1"),
                &projection(vec![call.clone()]),
                "parent",
            )
            .unwrap();
        let linked = || {
            index
                .links()
                .unwrap()
                .into_iter()
                .map(|(child, link)| (child, link.thread_id))
                .collect::<Vec<_>>()
        };
        assert_eq!(linked(), [("codex:child".into(), "codex:parent".into())]);

        let changes = index
            .index(
                &parent,
                Some("p2"),
                &projection(vec![call.clone()]),
                "parent",
            )
            .unwrap();
        assert!(changes
            .upserted
            .iter()
            .all(|thread| thread.id != "codex:child"));
        assert_eq!(linked(), [("codex:child".into(), "codex:parent".into())]);
        // Proof that unchanged calls skip the children: a link removed behind the index's back
        // stays removed, where relinking would have restored it.
        index
            .0
            .lock()
            .unwrap()
            .execute("DELETE FROM links", [])
            .unwrap();
        index
            .index(&parent, Some("p3"), &projection(vec![call]), "parent")
            .unwrap();
        assert!(linked().is_empty());
        index.mark(&child, None, "child-mark-2", "child").unwrap();
        assert_eq!(linked(), [("codex:child".into(), "codex:parent".into())]);

        let changes = index
            .index(&parent, Some("p4"), &projection(Vec::new()), "parent")
            .unwrap();
        assert!(changes
            .upserted
            .iter()
            .any(|thread| thread.id == "codex:child"));
        assert!(linked().is_empty());
    }

    #[test]
    fn adjacent_marks_join_into_one() {
        let marked = |text: &str| text.replace('[', "\u{2}").replace(']', "\u{3}");
        assert_eq!(
            merge_adjacent_marks(&marked("a [Browser] [regression]  [prompt] b")),
            marked("a [Browser regression  prompt] b")
        );
        assert_eq!(
            merge_adjacent_marks(&marked("[fast]-[path] and [x]")),
            marked("[fast]-[path] and [x]")
        );
        assert_eq!(merge_adjacent_marks(&marked("[滚][动]")), marked("[滚动]"));
        assert_eq!(merge_adjacent_marks("plain"), "plain");
    }

    #[test]
    fn message_ids_live_outside_tables_older_versions_write() {
        let root = tempfile::tempdir().unwrap();
        let index = Index::open(root.path()).unwrap();
        let thread = crate::service::summary(
            "codex",
            verre_agent_api::SessionRecord {
                native_id: "layout".into(),
                title: "Layout".into(),
                preview: None,
                cwd: None,
                created_at: None,
                updated_at: 10,
                source: ThreadSource::Cli,
                origin: None,
                model: None,
                resumable: true,
                parent_native_id: None,
                internal: false,
            },
        );
        let projection = |text: &str| Projection {
            messages: vec![IndexedMessage {
                item_id: "layout:a".into(),
                text: text.into(),
            }],
            ..Projection::default()
        };
        index
            .index(&thread, Some("m"), &projection("first wording"), "Layout")
            .unwrap();
        {
            let conn = index.0.lock().unwrap();
            conn.execute_batch(
                "INSERT INTO messages(rowid,thread,body) VALUES (900,'codex:layout','older build');
                 INSERT INTO documents VALUES ('codex:layout',900);
                 ALTER TABLE documents ADD COLUMN item TEXT;",
            )
            .unwrap();
        }
        drop(index);

        let migrated = Index::open(root.path()).unwrap();
        {
            let conn = migrated.0.lock().unwrap();
            let columns: i64 = conn
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('documents')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(columns, 2);
        }
        assert!(migrated
            .marks("codex")
            .unwrap()
            .iter()
            .all(|(_, _, indexed)| indexed.is_none()));
        let hits = migrated
            .search("older", 10, "{}", EVERYTHING, |_| true)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].item_id, None);
        migrated
            .index(&thread, Some("m"), &projection("second wording"), "Layout")
            .unwrap();
        let hits = migrated
            .search("second", 10, "{}", EVERYTHING, |_| true)
            .unwrap();
        assert_eq!(hits[0].item_id.as_deref(), Some("layout:a"));
        assert!(migrated
            .search("first", 10, "{}", EVERYTHING, |_| true)
            .unwrap()
            .is_empty());
        let indexed = |index: &Index| {
            index
                .marks("codex")
                .unwrap()
                .into_iter()
                .find(|(id, _, _)| id == "codex:layout")
                .and_then(|(_, _, indexed)| indexed)
        };
        assert_eq!(indexed(&migrated).as_deref(), Some("m"));
        {
            // What the previous release does when it reindexes: reuse the freed rowid and leave
            // message_items alone.
            let conn = migrated.0.lock().unwrap();
            conn.execute_batch(
                "CREATE TEMP TABLE freed AS SELECT row_id FROM documents WHERE thread='codex:layout' AND row_id>0;
                 DELETE FROM messages WHERE rowid IN (SELECT row_id FROM freed);
                 DELETE FROM documents WHERE thread='codex:layout' AND row_id>0;
                 INSERT INTO messages(rowid,thread,body) SELECT row_id,'codex:layout','rewritten text' FROM freed;
                 INSERT INTO documents SELECT 'codex:layout', row_id FROM freed;
                 UPDATE threads SET indexed='m2' WHERE id='codex:layout';",
            )
            .unwrap();
        }
        let hits = migrated
            .search("rewritten", 10, "{}", EVERYTHING, |_| true)
            .unwrap();
        assert_eq!(hits[0].item_id, None);
        drop(migrated);

        let upgraded = Index::open(root.path()).unwrap();
        assert_eq!(indexed(&upgraded), None);
    }

    #[test]
    fn a_partial_projection_keeps_what_was_indexed_before() {
        let root = tempfile::tempdir().unwrap();
        let index = Index::open(root.path()).unwrap();
        let mut thread = crate::service::summary(
            "kiro",
            verre_agent_api::SessionRecord {
                native_id: "part".into(),
                title: "Part".into(),
                preview: None,
                cwd: None,
                created_at: None,
                updated_at: 10,
                source: ThreadSource::Verre,
                origin: None,
                model: None,
                resumable: true,
                parent_native_id: None,
                internal: false,
            },
        );
        thread.live = true;
        let projection = |items: &[(&str, &str)]| Projection {
            prompt: items.first().map(|(_, text)| (*text).to_owned()),
            messages: items
                .iter()
                .map(|(id, text)| IndexedMessage {
                    item_id: (*id).into(),
                    text: (*text).into(),
                })
                .collect(),
            ..Projection::default()
        };
        let found = |index: &Index, word: &str| {
            index
                .search(word, 10, "{}", EVERYTHING, |_| true)
                .unwrap()
                .len()
        };
        index
            .index(
                &thread,
                None,
                &projection(&[("acp:1:user:1", "earlier walrus")]),
                "Part",
            )
            .unwrap();
        index
            .index_part(
                &thread,
                "part:1",
                &projection(&[("acp:1:user:1", "later narwhal")]),
                "Part",
            )
            .unwrap();
        assert_eq!(
            found(&index, "walrus"),
            1,
            "the same item ID from an earlier run"
        );
        assert_eq!(found(&index, "narwhal"), 1);
        index
            .index_part(
                &thread,
                "part:1",
                &projection(&[
                    ("acp:1:user:1", "later narwhal"),
                    ("acp:1:agent:2", "reply"),
                ]),
                "Part",
            )
            .unwrap();
        assert_eq!(found(&index, "narwhal"), 1, "a part replaces its own rows");
        assert_eq!(found(&index, "reply"), 1);
        assert_eq!(found(&index, "walrus"), 1);
        let prompt: Option<String> = index
            .0
            .lock()
            .unwrap()
            .query_row(
                "SELECT prompt FROM threads WHERE id=?1",
                [&thread.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(prompt.as_deref(), Some("earlier walrus"));

        index
            .index(
                &thread,
                None,
                &projection(&[("acp:2:user:1", "whole")]),
                "Part",
            )
            .unwrap();
        assert_eq!(
            found(&index, "walrus"),
            0,
            "a whole transcript replaces everything"
        );
        assert_eq!(found(&index, "narwhal"), 0);
    }
}
