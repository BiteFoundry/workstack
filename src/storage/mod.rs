//! SQLite persistence for WorkStack: tasks, OKRs, dependencies, subtasks, worklogs, the unified
//! plugin inbox, and FTS5 search (`trigram` with `unicode61` fallback) plus a short-query / CJK
//! `LIKE` fallback.
//!
//! Every write keeps `search_fts` in sync inside the same transaction, so search results always
//! reflect the latest tasks, objectives, worklogs, and inbox items.

pub mod demo;

pub use demo::seed_demo_workspace;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
};

use anyhow::{anyhow, bail, Context, Result};
use bitefoundry_runtime::is_openable_url;
use bitefoundry_sqlite::{
    build_contextual_snippet, build_fts5_query, ensure_fts5_table, escape_like, run_migrations,
    should_use_like_fallback, FtsTokenizer, MigrationFn, SqlitePool,
};
use chrono::{DateTime, Datelike, Local, NaiveDate, SecondsFormat, SubsecRound, TimeDelta};
use rusqlite::{
    params, params_from_iter, Connection, OptionalExtension, Params, Row, Transaction,
    TransactionBehavior,
};

use crate::models::{
    CheckpointMeta, InboxItem, InboxStatus, KeyResult, NewTask, Objective, ObjectiveStatus,
    ObjectiveWithKrs, Priority, PulledInboxItem, SearchHit, Subtask, Task, TaskDetail, TaskPatch,
    TaskStatus, WorklogEntry, WorklogKind,
};

/// Plugin id recorded for inbox items captured by hand (`add_manual_inbox`).
pub const MANUAL_PLUGIN_ID: &str = "manual";

/// `SearchHit::kind` values.
pub const SEARCH_KIND_TASK: &str = "task";
pub const SEARCH_KIND_OBJECTIVE: &str = "objective";
pub const SEARCH_KIND_WORKLOG: &str = "worklog";
pub const SEARCH_KIND_INBOX: &str = "inbox";

const TASK_PREFIX: &str = "T-";
const TASK_ID_WIDTH: usize = 4;
const OBJECTIVE_PREFIX: &str = "O-";
const OBJECTIVE_ID_WIDTH: usize = 3;
const KEY_RESULT_PREFIX: &str = "KR-";
const KEY_RESULT_ID_WIDTH: usize = 2;
const INBOX_PREFIX: &str = "C-";
const INBOX_ID_WIDTH: usize = 4;

const TASK_DETAIL_WORKLOG_LIMIT: usize = 20;
const SNIPPET_CHARS: usize = 120;
const MAX_SEARCH_TERMS: usize = 8;
const MAX_SEARCH_LIMIT: usize = 500;

const SEARCH_TABLE: &str = "search_fts";
const SEARCH_COLUMNS: &[&str] = &[
    "entity_kind UNINDEXED",
    "entity_id UNINDEXED",
    "title",
    "body",
];

const TASK_COLUMNS: &str = "id, title, detail, status, priority, due, scheduled, \
     estimate_minutes, tags_json, parent_id, source_plugin, source_ref, source_url, created_at, \
     updated_at, completed_at";
const OBJECTIVE_COLUMNS: &str = "id, quarter, title, status, created_at, updated_at";
const KR_COLUMNS: &str = "id, objective_id, title, target, progress, status, position";
const SUBTASK_COLUMNS: &str = "id, task_id, title, done, position";
const WORKLOG_COLUMNS: &str = "id, day, kind, task_id, minutes, text, meta_json, created_at";
const INBOX_COLUMNS: &str = "id, plugin_id, source_ref, source_url, title, summary, status, \
     linked_task_id, fetched_at, updated_at";

const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS objectives (
    id TEXT PRIMARY KEY,
    quarter TEXT NOT NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS key_results (
    id TEXT PRIMARY KEY,
    objective_id TEXT NOT NULL REFERENCES objectives(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    target TEXT NOT NULL,
    progress INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'active',
    position INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_key_results_objective ON key_results(objective_id, position);

CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'open',
    priority TEXT NOT NULL DEFAULT 'P2',
    due TEXT,
    scheduled TEXT,
    estimate_minutes INTEGER,
    tags_json TEXT NOT NULL DEFAULT '[]',
    parent_id TEXT,
    source_plugin TEXT,
    source_ref TEXT,
    source_url TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks(status);
CREATE INDEX IF NOT EXISTS idx_tasks_due ON tasks(due);

CREATE TABLE IF NOT EXISTS task_objectives (
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    objective_id TEXT NOT NULL REFERENCES objectives(id) ON DELETE CASCADE,
    PRIMARY KEY (task_id, objective_id)
);
CREATE INDEX IF NOT EXISTS idx_task_objectives_objective ON task_objectives(objective_id);

CREATE TABLE IF NOT EXISTS task_dependencies (
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    blocker_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    PRIMARY KEY (task_id, blocker_id)
);
CREATE INDEX IF NOT EXISTS idx_task_dependencies_blocker ON task_dependencies(blocker_id);

CREATE TABLE IF NOT EXISTS subtasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    done INTEGER NOT NULL DEFAULT 0,
    position INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_subtasks_task ON subtasks(task_id, position);

CREATE TABLE IF NOT EXISTS worklogs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    day TEXT NOT NULL,
    kind TEXT NOT NULL,
    task_id TEXT,
    minutes INTEGER,
    text TEXT NOT NULL,
    meta_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_worklogs_day ON worklogs(day);
CREATE INDEX IF NOT EXISTS idx_worklogs_task ON worklogs(task_id);

CREATE TABLE IF NOT EXISTS inbox_items (
    id TEXT PRIMARY KEY,
    plugin_id TEXT NOT NULL,
    source_ref TEXT NOT NULL,
    source_url TEXT,
    title TEXT NOT NULL,
    summary TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'inbox',
    linked_task_id TEXT,
    fetched_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(plugin_id, source_ref)
);
CREATE INDEX IF NOT EXISTS idx_inbox_items_status ON inbox_items(status, plugin_id);
";

const MIGRATIONS: &[(i64, MigrationFn)] = &[(1, migrate_v1), (2, migrate_v2), (3, migrate_v3)];

fn migrate_v1(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SCHEMA_V1)?;
    Ok(())
}

/// Schema v2: `id_counters` (the highest id ever issued per prefix, so deleted ids are never
/// handed out again), the nullable `inbox_items.activity` column, and a one-time sweep of
/// untriaged Teams rows still keyed by the legacy web URL (refs are now `chat:` / `chan:`).
/// Their `search_fts` rows go when `migrate_v3` rebuilds the index.
fn migrate_v2(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS id_counters (
             prefix TEXT PRIMARY KEY,
             last_num INTEGER NOT NULL
         );
         ALTER TABLE inbox_items ADD COLUMN activity TEXT;",
    )?;
    for (table, prefix) in [
        ("tasks", TASK_PREFIX),
        ("objectives", OBJECTIVE_PREFIX),
        ("key_results", KEY_RESULT_PREFIX),
        ("inbox_items", INBOX_PREFIX),
    ] {
        record_issued_id(tx, prefix, max_id_number(tx, table, prefix)?)?;
    }
    let legacy_teams: Vec<String> = query_vec(
        tx,
        "SELECT id FROM inbox_items WHERE plugin_id = 'teams' AND status = 'inbox' \
         AND source_ref NOT LIKE 'chat:%' AND source_ref NOT LIKE 'chan:%'",
        params![],
        |r| r.get(0),
    )?;
    for id in legacy_teams {
        tx.execute("DELETE FROM inbox_items WHERE id = ?1", params![id])?;
    }
    Ok(())
}

/// Schema v3: `search_fts_rowid` maps every indexed entity to its `search_fts` rowid, so index
/// updates and deletes go by rowid instead of scanning the unindexed key columns. The index is
/// rebuilt once so every row has a mapped rowid.
fn migrate_v3(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS search_fts_rowid (
             entity_kind TEXT NOT NULL,
             entity_id TEXT NOT NULL,
             fts_rowid INTEGER PRIMARY KEY,
             UNIQUE(entity_kind, entity_id)
         );",
    )?;
    ensure_fts5_table(tx, SEARCH_TABLE, SEARCH_COLUMNS, None, None)?;
    rebuild_search_index_in(tx)
}

/// Workspace database handle. Cheap to clone (the underlying pool is shared).
#[derive(Clone, Debug)]
pub struct WorkStore {
    pool: SqlitePool,
    tokenizer: FtsTokenizer,
}

impl WorkStore {
    // SQLite can recover a journal or create WAL sidecars even during a read-only probe.
    pub(crate) fn probe_database<T: rusqlite::types::FromSql>(
        path: &Path,
        pragma: &str,
    ) -> Result<T> {
        use rusqlite::OpenFlags as Flags;
        use std::fmt::Write;
        let mut uri = String::from("file:");
        for byte in path.as_os_str().as_encoded_bytes() {
            write!(uri, "%{byte:02X}")?;
        }
        uri.push_str("?immutable=1");
        let conn = Connection::open_with_flags(
            uri,
            Flags::SQLITE_OPEN_URI | Flags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(conn.query_row(pragma, [], |row| row.get(0))?)
    }

    /// Opens (or creates) a workspace database at `path`, running pending migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path.with_extension("db-journal").try_exists()? {
            Self::probe_database::<i64>(path, "PRAGMA schema_version")?;
        }
        SqlitePool::open(path).and_then(Self::init).map_err(|err| {
            let reason = if bitefoundry_sqlite::is_corruption_error(&err) {
                "corrupt workspace database"
            } else {
                "failed to open workspace database"
            };
            err.context(format!("{reason}: {}", path.display()))
        })
    }

    /// Opens an isolated in-memory workspace (tests, demos, previews).
    pub fn open_in_memory() -> Result<Self> {
        Self::init(SqlitePool::open_in_memory()?)
    }

    fn init(pool: SqlitePool) -> Result<Self> {
        let tokenizer = {
            let mut conn = pool.write_conn();
            conn.execute_batch("PRAGMA foreign_keys = ON;")
                .context("failed to enable SQLite foreign keys")?;
            run_migrations(&mut conn, MIGRATIONS)?;
            ensure_fts5_table(&conn, SEARCH_TABLE, SEARCH_COLUMNS, None, None)
                .context("failed to create the search_fts index")?
        };
        let store = Self { pool, tokenizer };
        store.ensure_search_index()?;
        Ok(store)
    }

    /// Path of the database file (`:memory:` for in-memory stores).
    pub fn db_path(&self) -> &Path {
        self.pool.path()
    }

    /// Tokenizer backing `search_fts`.
    pub fn search_tokenizer(&self) -> FtsTokenizer {
        self.tokenizer
    }

    /// Rebuilds `search_fts` from scratch.
    pub fn rebuild_search_index(&self) -> Result<()> {
        self.write(|tx| rebuild_search_index_in(tx))
    }

    fn ensure_search_index(&self) -> Result<()> {
        const INDEXED: &str = "SELECT EXISTS(SELECT 1 FROM search_fts_rowid)";
        if self.read(|conn| Ok(conn.query_row(INDEXED, [], |r| r.get::<_, bool>(0))?))? {
            return Ok(());
        }
        self.write(|tx| {
            if tx.query_row(INDEXED, [], |r| r.get::<_, bool>(0))? {
                return Ok(());
            }
            let has_data: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks) OR EXISTS(SELECT 1 FROM objectives) \
                 OR EXISTS(SELECT 1 FROM worklogs) OR EXISTS(SELECT 1 FROM inbox_items)",
                [],
                |r| r.get(0),
            )?;
            if has_data {
                rebuild_search_index_in(tx)?;
            }
            Ok(())
        })
    }

    fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let guard = self.pool.read_conn()?;
        let conn: &Connection = &guard;
        f(conn)
    }

    fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut guard = self.pool.write_conn();
        // IMMEDIATE takes the write lock up front: a deferred read->write upgrade fails with
        // SQLITE_BUSY (without honouring busy_timeout) when another CLI/MCP/HTTP process writes.
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    // ---------------------------------------------------------------------------------------
    // Tasks
    // ---------------------------------------------------------------------------------------

    pub fn list_tasks(&self, status: Option<TaskStatus>) -> Result<Vec<Task>> {
        self.read(|conn| {
            let sql = format!(
                "SELECT {TASK_COLUMNS} FROM tasks WHERE (?1 IS NULL OR status = ?1) \
                 ORDER BY priority ASC, due IS NULL, due ASC, LENGTH(id), id"
            );
            Ok(query_vec(
                conn,
                &sql,
                params![status.map(TaskStatus::as_str)],
                row_to_task,
            )?)
        })
    }

    /// Open and started tasks (the Focus candidates), in [`Self::list_tasks`] order.
    pub fn list_active_tasks(&self) -> Result<Vec<Task>> {
        self.read(|conn| {
            let sql = format!(
                "SELECT {TASK_COLUMNS} FROM tasks WHERE status IN ('open', 'started') \
                 ORDER BY priority ASC, due IS NULL, due ASC, LENGTH(id), id"
            );
            Ok(query_vec(conn, &sql, params![], row_to_task)?)
        })
    }

    /// Done tasks whose local `completed_at` day is `day` (`YYYY-MM-DD`).
    pub fn count_completed_on(&self, day: &str) -> Result<usize> {
        self.read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM tasks WHERE status = 'done' AND substr(completed_at, 1, 10) = ?1",
                params![day],
                |r| r.get::<_, i64>(0),
            )? as usize)
        })
    }

    /// `(tasks, objectives, untriaged inbox items)` row counts for `doctor`.
    pub fn doctor_counts(&self) -> Result<(usize, usize, usize)> {
        self.read(|conn| {
            Ok(conn.query_row(
                "SELECT (SELECT COUNT(*) FROM tasks), (SELECT COUNT(*) FROM objectives), \
                 (SELECT COUNT(*) FROM inbox_items WHERE status = 'inbox')",
                [],
                |r| {
                    let count = |i: usize| r.get::<_, i64>(i).map(|n| n as usize);
                    Ok((count(0)?, count(1)?, count(2)?))
                },
            )?)
        })
    }

    pub fn get_task(&self, id: &str) -> Result<Option<Task>> {
        let id = norm_id(id);
        self.read(|conn| fetch_task(conn, &id))
    }

    pub fn get_task_detail(&self, id: &str) -> Result<Option<TaskDetail>> {
        let id = norm_id(id);
        self.read(|conn| {
            let Some(task) = fetch_task(conn, &id)? else {
                return Ok(None);
            };
            Ok(Some(TaskDetail {
                objective_ids: string_column(
                    conn,
                    "SELECT objective_id FROM task_objectives WHERE task_id = ?1 \
                     ORDER BY LENGTH(objective_id), objective_id",
                    &id,
                )?,
                blocker_ids: string_column(
                    conn,
                    "SELECT blocker_id FROM task_dependencies WHERE task_id = ?1 \
                     ORDER BY LENGTH(blocker_id), blocker_id",
                    &id,
                )?,
                blocking_ids: string_column(
                    conn,
                    "SELECT task_id FROM task_dependencies WHERE blocker_id = ?1 \
                     ORDER BY LENGTH(task_id), task_id",
                    &id,
                )?,
                subtasks: fetch_subtasks(conn, &id)?,
                worklogs: fetch_worklogs_for_task(conn, &id, TASK_DETAIL_WORKLOG_LIMIT)?,
                task,
            }))
        })
    }

    pub fn create_task(&self, new: NewTask) -> Result<Task> {
        self.write(|tx| {
            let id = insert_task(tx, &new)?;
            index_task(tx, &id)?;
            require_task(tx, &id)
        })
    }

    pub fn update_task(&self, id: &str, patch: TaskPatch) -> Result<Task> {
        self.update_task_checked(id, patch, None)
    }

    /// [`Self::update_task`] that fails with [`StaleTask`] when `expected_updated_at` is given and
    /// the task's `updated_at` has changed since (checked inside the write transaction).
    pub fn update_task_checked(
        &self,
        id: &str,
        patch: TaskPatch,
        expected_updated_at: Option<&str>,
    ) -> Result<Task> {
        let id = norm_id(id);
        self.write(move |tx| {
            let mut task = require_task(tx, &id)?;
            if expected_updated_at.is_some_and(|expected| expected != task.updated_at) {
                return Err(StaleTask {
                    id: task.id,
                    updated_at: task.updated_at,
                }
                .into());
            }
            let now = next_updated_at(&task.updated_at);
            if let Some(title) = patch.title {
                let title = clean_line(&title);
                if title.is_empty() {
                    bail!("task title must not be empty");
                }
                task.title = title;
            }
            if let Some(detail) = patch.detail {
                task.detail = detail;
            }
            if let Some(priority) = patch.priority {
                task.priority = priority;
            }
            if let Some(due) = patch.due {
                task.due = clean_opt(due.as_deref());
            }
            if let Some(scheduled) = patch.scheduled {
                task.scheduled = clean_opt(scheduled.as_deref());
            }
            if let Some(estimate) = patch.estimate_minutes {
                task.estimate_minutes = estimate.filter(|m| *m > 0);
            }
            if let Some(tags) = patch.tags {
                task.tags = normalize_tags(&tags);
            }
            if let Some(status) = patch.status {
                apply_status(&mut task, status, &now);
            }
            task.updated_at = now;
            save_task(tx, &task)?;
            if let Some(objective_ids) = patch.objective_ids {
                replace_task_objectives(tx, &task.id, &objective_ids)?;
            }
            index_task(tx, &task.id)?;
            Ok(task)
        })
    }

    /// Moves a task to `status`; entering `Done` stamps `completed_at`, any other status clears it.
    pub fn set_task_status(&self, id: &str, status: TaskStatus) -> Result<Task> {
        let id = norm_id(id);
        self.write(|tx| {
            let mut task = require_task(tx, &id)?;
            let now = next_updated_at(&task.updated_at);
            apply_status(&mut task, status, &now);
            task.updated_at = now;
            save_task(tx, &task)?;
            Ok(task)
        })
    }

    pub fn delete_task(&self, id: &str) -> Result<bool> {
        self.delete_checked(id, None)
    }

    pub(crate) fn undo_created_inbox_task(
        &self,
        id: &str,
        inbox_id: &str,
        expected_updated_at: &str,
    ) -> Result<()> {
        if !self.delete_checked(id, Some((inbox_id, expected_updated_at)))? {
            bail!("Cannot undo: converted task has been modified or linked");
        }
        Ok(())
    }

    fn delete_checked(&self, id: &str, conversion: Option<(&str, &str)>) -> Result<bool> {
        let id = norm_id(id);
        self.write(|tx| {
            if let Some((inbox, timestamp)) = conversion {
                let unchanged: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND updated_at = ?3)
                     AND NOT EXISTS(SELECT 1 FROM tasks WHERE parent_id = ?1)
                     AND NOT EXISTS(SELECT 1 FROM subtasks WHERE task_id = ?1)
                     AND NOT EXISTS(SELECT 1 FROM worklogs WHERE task_id = ?1)
                     AND NOT EXISTS(SELECT 1 FROM task_dependencies WHERE task_id = ?1 OR blocker_id = ?1)
                     AND (SELECT COUNT(*) = 1 AND MIN(id) = ?2 FROM inbox_items WHERE linked_task_id = ?1)",
                    params![id, inbox, timestamp], |row| row.get(0))?;
                if !unchanged { return Ok(false); }
            }
            let deleted = tx.execute("DELETE FROM tasks WHERE id = ?1", params![id])? > 0;
            if deleted {
                // Detached children change, so each gets a newer `updated_at` and a stale
                // `expected_updated_at` against one is caught.
                let children: Vec<(String, String)> = query_vec(
                    tx,
                    "SELECT id, updated_at FROM tasks WHERE parent_id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                for (child_id, prev) in children {
                    tx.execute(
                        "UPDATE tasks SET parent_id = NULL, updated_at = ?2 WHERE id = ?1",
                        params![child_id, next_updated_at(&prev)],
                    )?;
                }
                // Converted/linked items return to the inbox instead of vanishing with the task.
                tx.execute(
                    "UPDATE inbox_items SET linked_task_id = NULL, status = 'inbox', \
                     updated_at = ?2 WHERE linked_task_id = ?1",
                    params![id, now_timestamp()],
                )?;
                // Worklogs stay in the day's history but lose the link (and the id in their
                // search text), so no later task can inherit them.
                let worklog_ids: Vec<i64> = query_vec(
                    tx,
                    "SELECT id FROM worklogs WHERE task_id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                tx.execute(
                    "UPDATE worklogs SET task_id = NULL WHERE task_id = ?1",
                    params![id],
                )?;
                for log_id in worklog_ids {
                    index_worklog(tx, log_id)?;
                }
                fts_delete(tx, SEARCH_KIND_TASK, &id)?;
            }
            Ok(deleted)
        })
    }

    /// Replaces the task's objective alignment. An unknown objective id fails the call and
    /// leaves the existing links untouched.
    pub fn set_task_objectives(&self, task_id: &str, objective_ids: &[String]) -> Result<()> {
        let task_id = norm_id(task_id);
        self.write(|tx| {
            ensure_task_exists(tx, &task_id)?;
            replace_task_objectives(tx, &task_id, objective_ids)?;
            touch_task(tx, &task_id)
        })
    }

    /// Records that `blocker_id` blocks `task_id`.
    ///
    /// Rejects self-loops and any edge that would close a cycle (i.e. when `task_id` already
    /// blocks `blocker_id` directly or transitively).
    pub fn add_dependency(&self, task_id: &str, blocker_id: &str) -> Result<()> {
        let task_id = norm_id(task_id);
        let blocker_id = norm_id(blocker_id);
        if task_id == blocker_id {
            bail!("{task_id} cannot block itself");
        }
        self.write(|tx| {
            ensure_task_exists(tx, &task_id)?;
            ensure_task_exists(tx, &blocker_id)?;
            if has_path(tx, &blocker_id, &task_id)? {
                bail!(
                    "{task_id} already blocks {blocker_id}; adding {blocker_id} as its blocker \
                     would create a dependency cycle"
                );
            }
            tx.execute(
                "INSERT OR IGNORE INTO task_dependencies (task_id, blocker_id) VALUES (?1, ?2)",
                params![task_id, blocker_id],
            )?;
            Ok(())
        })
    }

    pub fn remove_dependency(&self, task_id: &str, blocker_id: &str) -> Result<bool> {
        let task_id = norm_id(task_id);
        let blocker_id = norm_id(blocker_id);
        self.write(|tx| {
            let removed = tx.execute(
                "DELETE FROM task_dependencies WHERE task_id = ?1 AND blocker_id = ?2",
                params![task_id, blocker_id],
            )?;
            Ok(removed > 0)
        })
    }

    /// `task_id -> [objective_id]` for every aligned task.
    pub fn all_task_objective_map(&self) -> Result<HashMap<String, Vec<String>>> {
        self.read(|conn| {
            group_pairs(
                conn,
                "SELECT task_id, objective_id FROM task_objectives \
                 ORDER BY task_id, LENGTH(objective_id), objective_id",
            )
        })
    }

    /// `task_id -> [blocker_id]` for every task with dependencies.
    pub fn all_task_blocker_map(&self) -> Result<HashMap<String, Vec<String>>> {
        self.read(|conn| {
            group_pairs(
                conn,
                "SELECT task_id, blocker_id FROM task_dependencies \
                 ORDER BY task_id, LENGTH(blocker_id), blocker_id",
            )
        })
    }

    /// `task_id -> (done, total)` subtask counts.
    pub fn all_subtask_counts(&self) -> Result<HashMap<String, (usize, usize)>> {
        self.read(|conn| {
            let rows = query_vec(
                conn,
                "SELECT task_id, COALESCE(SUM(done), 0), COUNT(*) FROM subtasks GROUP BY task_id",
                params![],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )?;
            Ok(rows
                .into_iter()
                .map(|(task_id, done, total)| (task_id, (to_usize(done), to_usize(total))))
                .collect())
        })
    }

    // ---------------------------------------------------------------------------------------
    // Subtasks
    // ---------------------------------------------------------------------------------------

    pub fn list_subtasks(&self, task_id: &str) -> Result<Vec<Subtask>> {
        let task_id = norm_id(task_id);
        self.read(|conn| fetch_subtasks(conn, &task_id))
    }

    pub fn add_subtask(&self, task_id: &str, title: &str) -> Result<Subtask> {
        let task_id = norm_id(task_id);
        let title = clean_line(title);
        if title.is_empty() {
            bail!("subtask title must not be empty");
        }
        self.write(|tx| {
            ensure_task_exists(tx, &task_id)?;
            let position: i64 = tx.query_row(
                "SELECT COALESCE(MAX(position), 0) + 1 FROM subtasks WHERE task_id = ?1",
                params![task_id],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO subtasks (task_id, title, done, position) VALUES (?1, ?2, 0, ?3)",
                params![task_id, title, position],
            )?;
            let id = tx.last_insert_rowid();
            touch_task(tx, &task_id)?;
            index_task(tx, &task_id)?;
            require_subtask(tx, id)
        })
    }

    pub fn toggle_subtask(&self, subtask_id: i64) -> Result<Subtask> {
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE subtasks SET done = CASE done WHEN 0 THEN 1 ELSE 0 END WHERE id = ?1",
                params![subtask_id],
            )?;
            if changed == 0 {
                bail!("subtask {subtask_id} not found");
            }
            let subtask = require_subtask(tx, subtask_id)?;
            touch_task(tx, &subtask.task_id)?;
            Ok(subtask)
        })
    }

    pub fn set_subtask_done(&self, subtask_id: i64, done: bool) -> Result<Subtask> {
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE subtasks SET done = ?2 WHERE id = ?1",
                params![subtask_id, i64::from(done)],
            )?;
            if changed == 0 {
                bail!("subtask {subtask_id} not found");
            }
            let subtask = require_subtask(tx, subtask_id)?;
            touch_task(tx, &subtask.task_id)?;
            Ok(subtask)
        })
    }

    pub fn delete_subtask(&self, subtask_id: i64) -> Result<bool> {
        self.write(|tx| {
            let task_id: Option<String> = tx
                .query_row(
                    "SELECT task_id FROM subtasks WHERE id = ?1",
                    params![subtask_id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(task_id) = task_id else {
                return Ok(false);
            };
            tx.execute("DELETE FROM subtasks WHERE id = ?1", params![subtask_id])?;
            touch_task(tx, &task_id)?;
            index_task(tx, &task_id)?;
            Ok(true)
        })
    }

    // ---------------------------------------------------------------------------------------
    // Objectives & Key Results
    // ---------------------------------------------------------------------------------------

    pub fn list_objectives(&self) -> Result<Vec<ObjectiveWithKrs>> {
        self.read(|conn| {
            let objectives = query_vec(
                conn,
                &format!("SELECT {OBJECTIVE_COLUMNS} FROM objectives ORDER BY LENGTH(id), id"),
                params![],
                row_to_objective,
            )?;
            let mut krs_by_objective: HashMap<String, Vec<KeyResult>> = HashMap::new();
            for kr in query_vec(
                conn,
                &format!(
                    "SELECT {KR_COLUMNS} FROM key_results \
                     ORDER BY objective_id, position, LENGTH(id), id"
                ),
                params![],
                row_to_kr,
            )? {
                krs_by_objective
                    .entry(kr.objective_id.clone())
                    .or_default()
                    .push(kr);
            }
            Ok(objectives
                .into_iter()
                .map(|objective| {
                    let krs = krs_by_objective.remove(&objective.id).unwrap_or_default();
                    with_key_results(objective, krs)
                })
                .collect())
        })
    }

    pub fn get_objective(&self, id: &str) -> Result<Option<ObjectiveWithKrs>> {
        let id = norm_id(id);
        self.read(|conn| {
            let Some(objective) = fetch_objective(conn, &id)? else {
                return Ok(None);
            };
            let krs = fetch_key_results(conn, &id)?;
            Ok(Some(with_key_results(objective, krs)))
        })
    }

    /// Creates an active objective. An empty `quarter` defaults to the current quarter
    /// (e.g. `2026-Q4`).
    pub fn create_objective(&self, quarter: &str, title: &str) -> Result<Objective> {
        let title = clean_line(title);
        if title.is_empty() {
            bail!("objective title must not be empty");
        }
        let quarter = match clean_line(quarter) {
            q if q.is_empty() => current_quarter(),
            q => q,
        };
        self.write(|tx| {
            let id = next_id(tx, OBJECTIVE_PREFIX, OBJECTIVE_ID_WIDTH)?;
            let now = now_timestamp();
            tx.execute(
                "INSERT INTO objectives (id, quarter, title, status, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![id, quarter, title, ObjectiveStatus::Active.as_str(), now],
            )?;
            index_objective(tx, &id)?;
            require_objective(tx, &id)
        })
    }

    pub fn update_objective(
        &self,
        id: &str,
        title: Option<&str>,
        quarter: Option<&str>,
        status: Option<ObjectiveStatus>,
    ) -> Result<Objective> {
        let id = norm_id(id);
        self.write(|tx| {
            let mut objective = require_objective(tx, &id)?;
            if let Some(title) = title {
                let title = clean_line(title);
                if title.is_empty() {
                    bail!("objective title must not be empty");
                }
                objective.title = title;
            }
            if let Some(quarter) = quarter {
                let quarter = clean_line(quarter);
                if !quarter.is_empty() {
                    objective.quarter = quarter;
                }
            }
            if let Some(status) = status {
                objective.status = status;
            }
            objective.updated_at = now_timestamp();
            tx.execute(
                "UPDATE objectives SET quarter = ?2, title = ?3, status = ?4, updated_at = ?5 \
                 WHERE id = ?1",
                params![
                    objective.id,
                    objective.quarter,
                    objective.title,
                    objective.status.as_str(),
                    objective.updated_at
                ],
            )?;
            index_objective(tx, &id)?;
            Ok(objective)
        })
    }

    pub fn delete_objective(&self, id: &str) -> Result<bool> {
        let id = norm_id(id);
        self.write(|tx| {
            let deleted = tx.execute("DELETE FROM objectives WHERE id = ?1", params![id])? > 0;
            if deleted {
                fts_delete(tx, SEARCH_KIND_OBJECTIVE, &id)?;
            }
            Ok(deleted)
        })
    }

    pub fn add_key_result(
        &self,
        objective_id: &str,
        title: &str,
        target: &str,
    ) -> Result<KeyResult> {
        let objective_id = norm_id(objective_id);
        let title = clean_line(title);
        if title.is_empty() {
            bail!("key result title must not be empty");
        }
        let target = clean_line(target);
        self.write(|tx| {
            if !row_exists(tx, "objectives", &objective_id)? {
                bail!("objective {objective_id} not found");
            }
            let id = next_id(tx, KEY_RESULT_PREFIX, KEY_RESULT_ID_WIDTH)?;
            let position: i64 = tx.query_row(
                "SELECT COALESCE(MAX(position), 0) + 1 FROM key_results WHERE objective_id = ?1",
                params![objective_id],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO key_results \
                 (id, objective_id, title, target, progress, status, position) \
                 VALUES (?1, ?2, ?3, ?4, 0, 'active', ?5)",
                params![id, objective_id, title, target, position],
            )?;
            touch_objective(tx, &objective_id)?;
            index_objective(tx, &objective_id)?;
            require_key_result(tx, &id)
        })
    }

    /// Sets KR progress (clamped to `0..=100`); `100` marks the KR `done`.
    pub fn set_kr_progress(&self, kr_id: &str, progress: u8) -> Result<KeyResult> {
        let kr_id = norm_id(kr_id);
        let progress = progress.min(100);
        let status = if progress >= 100 { "done" } else { "active" };
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE key_results SET progress = ?2, status = ?3 WHERE id = ?1",
                params![kr_id, i64::from(progress), status],
            )?;
            if changed == 0 {
                bail!("key result {kr_id} not found");
            }
            let kr = require_key_result(tx, &kr_id)?;
            touch_objective(tx, &kr.objective_id)?;
            Ok(kr)
        })
    }

    pub fn delete_key_result(&self, kr_id: &str) -> Result<bool> {
        let kr_id = norm_id(kr_id);
        self.write(|tx| {
            let objective_id: Option<String> = tx
                .query_row(
                    "SELECT objective_id FROM key_results WHERE id = ?1",
                    params![kr_id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(objective_id) = objective_id else {
                return Ok(false);
            };
            tx.execute("DELETE FROM key_results WHERE id = ?1", params![kr_id])?;
            touch_objective(tx, &objective_id)?;
            index_objective(tx, &objective_id)?;
            Ok(true)
        })
    }

    // ---------------------------------------------------------------------------------------
    // Worklogs, check-ins & checkpoints
    // ---------------------------------------------------------------------------------------

    /// Records a daily check-in (`time_text` such as `09:15`; empty uses the current time).
    pub fn add_checkin(&self, day: &str, time_text: &str) -> Result<WorklogEntry> {
        let text = match clean_line(time_text) {
            t if t.is_empty() => Local::now().format("%H:%M").to_string(),
            t => t,
        };
        self.write(|tx| {
            insert_worklog(
                tx,
                NewWorklog {
                    day,
                    kind: WorklogKind::Checkin,
                    task_id: None,
                    minutes: None,
                    text,
                    meta: CheckpointMeta::default(),
                },
            )
        })
    }

    pub fn add_worklog(
        &self,
        day: &str,
        task_id: Option<&str>,
        minutes: Option<i64>,
        text: &str,
    ) -> Result<WorklogEntry> {
        let task_id = task_id.map(norm_id).filter(|id| !id.is_empty());
        let minutes = minutes.filter(|m| *m > 0);
        let text = match (text.trim(), minutes) {
            ("", Some(_)) => "Time logged".to_string(),
            ("", None) => bail!("worklog text must not be empty"),
            (t, _) => t.to_string(),
        };
        self.write(|tx| {
            if let Some(task_id) = task_id.as_deref() {
                ensure_task_exists(tx, task_id)?;
            }
            insert_worklog(
                tx,
                NewWorklog {
                    day,
                    kind: WorklogKind::Note,
                    task_id,
                    minutes,
                    text,
                    meta: CheckpointMeta::default(),
                },
            )
        })
    }

    /// Records a structured checkpoint (`done` / `next` / `blockers`) against a task.
    pub fn add_checkpoint(
        &self,
        day: &str,
        task_id: &str,
        summary: &str,
        meta: CheckpointMeta,
    ) -> Result<WorklogEntry> {
        let task_id = norm_id(task_id);
        let text = match summary.trim() {
            "" => "Checkpoint".to_string(),
            s => s.to_string(),
        };
        let meta = clean_meta(meta);
        self.write(|tx| {
            ensure_task_exists(tx, &task_id)?;
            let entry = insert_worklog(
                tx,
                NewWorklog {
                    day,
                    kind: WorklogKind::Checkpoint,
                    task_id: Some(task_id.clone()),
                    minutes: None,
                    text,
                    meta,
                },
            )?;
            touch_task(tx, &task_id)?;
            Ok(entry)
        })
    }

    pub fn list_worklogs_for_day(&self, day: &str) -> Result<Vec<WorklogEntry>> {
        let day = day.trim().to_string();
        self.read(|conn| {
            Ok(query_vec(
                conn,
                &format!(
                    "SELECT {WORKLOG_COLUMNS} FROM worklogs WHERE day = ?1 ORDER BY created_at, id"
                ),
                params![day],
                row_to_worklog,
            )?)
        })
    }

    /// Most recent worklogs for a task first.
    pub fn list_worklogs_for_task(&self, task_id: &str, limit: usize) -> Result<Vec<WorklogEntry>> {
        let task_id = norm_id(task_id);
        self.read(|conn| fetch_worklogs_for_task(conn, &task_id, limit))
    }

    /// Worklogs with `start_day <= day <= end_day`, oldest first.
    pub fn list_worklogs_range(&self, start_day: &str, end_day: &str) -> Result<Vec<WorklogEntry>> {
        let (start, end) = (start_day.trim().to_string(), end_day.trim().to_string());
        self.read(|conn| {
            Ok(query_vec(
                conn,
                &format!(
                    "SELECT {WORKLOG_COLUMNS} FROM worklogs WHERE day >= ?1 AND day <= ?2 \
                     ORDER BY day, created_at, id"
                ),
                params![start, end],
                row_to_worklog,
            )?)
        })
    }

    // ---------------------------------------------------------------------------------------
    // Unified plugin inbox
    // ---------------------------------------------------------------------------------------

    /// Inbox items, newest pull first. `include_triaged = false` returns only `status = inbox`.
    pub fn list_inbox(
        &self,
        plugin_id: Option<&str>,
        include_triaged: bool,
    ) -> Result<Vec<InboxItem>> {
        let plugin_id = plugin_id
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty());
        self.read(|conn| {
            Ok(query_vec(
                conn,
                &format!(
                    "SELECT {INBOX_COLUMNS} FROM inbox_items \
                     WHERE (?1 IS NULL OR plugin_id = ?1) AND (?2 OR status = 'inbox') \
                     ORDER BY fetched_at DESC, LENGTH(id), id"
                ),
                params![plugin_id, include_triaged],
                row_to_inbox,
            )?)
        })
    }

    pub fn get_inbox_item(&self, id: &str) -> Result<Option<InboxItem>> {
        let id = norm_id(id);
        self.read(|conn| fetch_inbox(conn, &id))
    }

    /// Captures a manual inbox item. Only `http(s)`/`mailto` links are kept.
    pub fn add_manual_inbox(
        &self,
        title: &str,
        summary: &str,
        source_url: Option<&str>,
    ) -> Result<InboxItem> {
        let title = clean_line(title);
        if title.is_empty() {
            bail!("inbox title must not be empty");
        }
        let summary = summary.trim().to_string();
        let source_url = clean_url(source_url);
        self.write(|tx| {
            let id = next_id(tx, INBOX_PREFIX, INBOX_ID_WIDTH)?;
            let now = now_timestamp();
            tx.execute(
                "INSERT INTO inbox_items (id, plugin_id, source_ref, source_url, title, summary, \
                 status, linked_task_id, fetched_at, updated_at) \
                 VALUES (?1, ?2, ?1, ?3, ?4, ?5, 'inbox', NULL, ?6, ?6)",
                params![id, MANUAL_PLUGIN_ID, source_url, title, summary, now],
            )?;
            index_inbox(tx, &id)?;
            require_inbox(tx, &id)
        })
    }

    /// Upserts pulled plugin items keyed by `(plugin_id, source_ref)`.
    ///
    /// New items land in `inbox`; existing items get fresh `title` / `summary` / `source_url`
    /// (bumping `updated_at` only when one changed) while their `fetched_at` (inbox order),
    /// triage `status` and `linked_task_id` are preserved. When a `dismissed` item arrives with
    /// a different non-empty `activity` marker (e.g. a newer Teams `last_msg_id` or Linear
    /// notification id), it resurfaces to `inbox` with a fresh `fetched_at`; `converted` and
    /// `linked` items never lose their task link.
    /// Returns the number of items newly added or resurfaced into the inbox.
    pub fn upsert_plugin_inbox_items(&self, items: &[PulledInboxItem]) -> Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        self.write(|tx| {
            let now = now_timestamp();
            let mut next_number = next_id_number(tx, INBOX_PREFIX)?;
            let mut inserted = 0usize;
            for item in items {
                let plugin_id = item.plugin_id.trim().to_ascii_lowercase();
                let source_ref = item.source_ref.trim();
                if plugin_id.is_empty() || source_ref.is_empty() {
                    continue;
                }
                let title = match clean_line(&item.title) {
                    t if t.is_empty() => source_ref.to_string(),
                    t => t,
                };
                let summary = item.summary.trim();
                let source_url = clean_url(item.source_url.as_deref());
                let activity = item
                    .activity
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let existing: Option<(String, String, Option<String>)> = tx
                    .query_row(
                        "SELECT id, status, activity FROM inbox_items \
                         WHERE plugin_id = ?1 AND source_ref = ?2",
                        params![plugin_id, source_ref],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                let id = match existing {
                    Some((id, status, prev_activity)) => {
                        let resurface = status == InboxStatus::Dismissed.as_str()
                            && match (prev_activity.as_deref(), activity) {
                                (Some(prev), Some(next)) => prev != next,
                                _ => false,
                            };
                        if resurface {
                            tx.execute(
                                "UPDATE inbox_items SET title = ?2, summary = ?3, \
                                 source_url = ?4, status = 'inbox', linked_task_id = NULL, \
                                 fetched_at = ?5, updated_at = ?5, activity = ?6 \
                                 WHERE id = ?1",
                                params![id, title, summary, source_url, now, activity],
                            )?;
                            inserted += 1;
                        } else {
                            tx.execute(
                                "UPDATE inbox_items SET title = ?2, summary = ?3, \
                                 source_url = ?4, activity = COALESCE(?6, activity), \
                                 updated_at = CASE WHEN title IS ?2 AND summary IS ?3 \
                                    AND source_url IS ?4 THEN updated_at ELSE ?5 END \
                                 WHERE id = ?1",
                                params![id, title, summary, source_url, now, activity],
                            )?;
                        }
                        id
                    }
                    None => {
                        let id = format_id(INBOX_PREFIX, next_number, INBOX_ID_WIDTH);
                        record_issued_id(tx, INBOX_PREFIX, next_number)?;
                        next_number += 1;
                        tx.execute(
                            "INSERT INTO inbox_items (id, plugin_id, source_ref, source_url, \
                             title, summary, status, linked_task_id, fetched_at, updated_at, \
                             activity) \
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'inbox', NULL, ?7, ?7, ?8)",
                            params![
                                id, plugin_id, source_ref, source_url, title, summary, now,
                                activity
                            ],
                        )?;
                        inserted += 1;
                        id
                    }
                };
                index_inbox(tx, &id)?;
            }
            Ok(inserted)
        })
    }

    /// Turns an inbox item into a task (title, summary as detail, source plugin/ref/url) and
    /// marks the item `converted`. Converting an already-converted item returns its task.
    pub fn convert_inbox_to_task(
        &self,
        inbox_id: &str,
        priority: Option<Priority>,
    ) -> Result<Task> {
        Ok(self
            .convert_inbox_to_task_with_created(inbox_id, priority)?
            .0)
    }

    pub(crate) fn convert_inbox_to_task_with_created(
        &self,
        inbox_id: &str,
        priority: Option<Priority>,
    ) -> Result<(Task, bool)> {
        let inbox_id = norm_id(inbox_id);
        self.write(|tx| {
            let item = require_inbox(tx, &inbox_id)?;
            if item.status == InboxStatus::Converted {
                if let Some(task_id) = item.linked_task_id.as_deref() {
                    if let Some(task) = fetch_task(tx, task_id)? {
                        return Ok((task, false));
                    }
                }
            }
            let is_manual = item.plugin_id == MANUAL_PLUGIN_ID;
            let new = NewTask {
                title: item.title.clone(),
                detail: item.summary.clone(),
                priority,
                source_plugin: (!is_manual).then(|| item.plugin_id.clone()),
                source_ref: (!is_manual).then(|| item.source_ref.clone()),
                source_url: item.source_url.clone(),
                ..Default::default()
            };
            let task_id = insert_task(tx, &new)?;
            tx.execute(
                "UPDATE inbox_items SET status = ?2, linked_task_id = ?3, updated_at = ?4 \
                 WHERE id = ?1",
                params![
                    inbox_id,
                    InboxStatus::Converted.as_str(),
                    task_id,
                    now_timestamp()
                ],
            )?;
            index_task(tx, &task_id)?;
            Ok((require_task(tx, &task_id)?, true))
        })
    }

    pub fn link_inbox_to_task(&self, inbox_id: &str, task_id: &str) -> Result<InboxItem> {
        let inbox_id = norm_id(inbox_id);
        let task_id = norm_id(task_id);
        self.write(|tx| {
            ensure_task_exists(tx, &task_id)?;
            update_inbox_status(tx, &inbox_id, InboxStatus::Linked, Some(&task_id))?;
            require_inbox(tx, &inbox_id)
        })
    }

    /// Sets triage status and link exactly as given (used by triage keys and undo).
    pub fn set_inbox_status(
        &self,
        inbox_id: &str,
        status: InboxStatus,
        linked_task_id: Option<&str>,
    ) -> Result<InboxItem> {
        let inbox_id = norm_id(inbox_id);
        let linked = linked_task_id.map(norm_id).filter(|id| !id.is_empty());
        self.write(|tx| {
            update_inbox_status(tx, &inbox_id, status, linked.as_deref())?;
            require_inbox(tx, &inbox_id)
        })
    }

    /// Untriaged (`status = inbox`) item counts per plugin.
    pub fn inbox_counts_by_plugin(&self) -> Result<HashMap<String, usize>> {
        self.read(|conn| {
            let rows = query_vec(
                conn,
                "SELECT plugin_id, COUNT(*) FROM inbox_items WHERE status = 'inbox' \
                 GROUP BY plugin_id",
                params![],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )?;
            Ok(rows
                .into_iter()
                .map(|(plugin, count)| (plugin, to_usize(count)))
                .collect())
        })
    }

    // ---------------------------------------------------------------------------------------
    // Search
    // ---------------------------------------------------------------------------------------

    /// Full-text search across tasks, objectives, worklogs, and inbox items.
    ///
    /// Uses FTS5 `MATCH` (safely quoted via `build_fts5_query`) and falls back to an escaped
    /// `LIKE` scan for short / CJK queries the tokenizer cannot serve (e.g. `회의`), or when the
    /// FTS query finds nothing.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let query = query.trim();
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let limit = limit.min(MAX_SEARCH_LIMIT);
        let tokenizer = self.tokenizer;
        self.read(|conn| {
            let rows = if should_use_like_fallback(query, tokenizer) {
                search_like(conn, query, limit)?
            } else {
                match search_fts5(conn, query, limit) {
                    Ok(rows) if !rows.is_empty() => rows,
                    _ => search_like(conn, query, limit)?,
                }
            };
            Ok(rows.into_iter().map(|row| row.into_hit(query)).collect())
        })
    }

    // ---------------------------------------------------------------------------------------
    // Demo seeding helpers (timestamps for realistic history)
    // ---------------------------------------------------------------------------------------

    fn set_task_timestamps(
        &self,
        id: &str,
        created_at: &str,
        updated_at: &str,
        completed_at: Option<&str>,
    ) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "UPDATE tasks SET created_at = ?2, updated_at = ?3, completed_at = COALESCE(?4, completed_at) \
                 WHERE id = ?1",
                params![id, created_at, updated_at, completed_at],
            )?;
            Ok(())
        })
    }

    fn set_worklog_created_at(&self, id: i64, created_at: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "UPDATE worklogs SET created_at = ?2 WHERE id = ?1",
                params![id, created_at],
            )?;
            Ok(())
        })
    }
}

/// Local timestamp in RFC 3339 (`2026-12-03T09:15:00+09:00`); its `YYYY-MM-DD` prefix is the
/// local day, which Focus and Review rely on.
pub fn now_timestamp() -> String {
    Local::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// New `updated_at` for a task whose current value is `prev`: the local time in microseconds,
/// or 1µs past `prev` when the clock has not moved beyond it. Every task write therefore gets a
/// value no earlier read can hold (second-precision rows included), with the same local-day
/// prefix as [`now_timestamp`].
fn next_updated_at(prev: &str) -> String {
    let now = Local::now().fixed_offset().trunc_subsecs(6);
    let next = match DateTime::parse_from_rfc3339(prev) {
        Ok(prev) if prev >= now => prev + TimeDelta::microseconds(1),
        _ => now,
    };
    next.to_rfc3339_opts(SecondsFormat::Micros, false)
}

/// A conditional task update found that the task changed after the caller read it.
#[derive(Debug)]
pub struct StaleTask {
    pub id: String,
    /// The task's current `updated_at`.
    pub updated_at: String,
}

impl std::fmt::Display for StaleTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "task {} was changed since it was read (updated_at is now {})",
            self.id, self.updated_at
        )
    }
}

impl std::error::Error for StaleTask {}

fn current_quarter() -> String {
    let today = Local::now().date_naive();
    format!("{}-Q{}", today.year(), today.month0() / 3 + 1)
}

// -------------------------------------------------------------------------------------------
// Generic query helpers
// -------------------------------------------------------------------------------------------

fn query_vec<T, P, F>(conn: &Connection, sql: &str, params: P, map: F) -> rusqlite::Result<Vec<T>>
where
    P: Params,
    F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, map)?;
    rows.collect()
}

fn string_column(conn: &Connection, sql: &str, param: &str) -> Result<Vec<String>> {
    Ok(query_vec(conn, sql, params![param], |r| r.get(0))?)
}

fn group_pairs(conn: &Connection, sql: &str) -> Result<HashMap<String, Vec<String>>> {
    let pairs = query_vec(conn, sql, params![], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (key, value) in pairs {
        map.entry(key).or_default().push(value);
    }
    Ok(map)
}

fn row_exists(conn: &Connection, table: &str, id: &str) -> Result<bool> {
    let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id = ?1)");
    Ok(conn.query_row(&sql, params![id], |r| r.get(0))?)
}

fn ensure_task_exists(conn: &Connection, id: &str) -> Result<()> {
    if row_exists(conn, "tasks", id)? {
        Ok(())
    } else {
        bail!("task {id} not found")
    }
}

/// Issues the next id for `prefix` and advances its counter so deleted ids are never reused.
fn next_id(conn: &Connection, prefix: &str, width: usize) -> Result<String> {
    let number = next_id_number(conn, prefix)?;
    record_issued_id(conn, prefix, number)?;
    Ok(format_id(prefix, number, width))
}

fn next_id_number(conn: &Connection, prefix: &str) -> Result<i64> {
    let issued: i64 = conn.query_row(
        "SELECT COALESCE(MAX(last_num), 0) FROM id_counters WHERE prefix = ?1",
        params![prefix],
        |r| r.get(0),
    )?;
    Ok(issued + 1)
}

fn record_issued_id(conn: &Connection, prefix: &str, number: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO id_counters (prefix, last_num) VALUES (?1, ?2) \
         ON CONFLICT(prefix) DO UPDATE SET last_num = MAX(last_num, excluded.last_num)",
        params![prefix, number],
    )?;
    Ok(())
}

/// Highest numeric suffix among ids with `prefix` (0 when none).
fn max_id_number(conn: &Connection, table: &str, prefix: &str) -> Result<i64> {
    let sql = format!("SELECT id FROM {table} WHERE id LIKE ?1");
    let ids: Vec<String> = query_vec(conn, &sql, params![format!("{prefix}%")], |r| r.get(0))?;
    Ok(ids
        .iter()
        .filter_map(|id| id.strip_prefix(prefix)?.parse::<i64>().ok())
        .max()
        .unwrap_or(0))
}

fn format_id(prefix: &str, number: i64, width: usize) -> String {
    format!("{prefix}{number:0width$}")
}

// -------------------------------------------------------------------------------------------
// Normalization helpers
// -------------------------------------------------------------------------------------------

fn norm_id(id: &str) -> String {
    id.trim().to_ascii_uppercase()
}

/// Collapses whitespace runs (including newlines) into single spaces.
fn clean_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// Keeps only links that are safe to hand to the OS opener (`http`, `https`, `mailto`).
fn clean_url(url: Option<&str>) -> Option<String> {
    url.map(str::trim)
        .filter(|u| !u.is_empty() && is_openable_url(u))
        .map(str::to_string)
}

fn normalize_tags(tags: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    tags.iter()
        .map(|t| t.trim().trim_start_matches('#').trim().to_string())
        .filter(|t| !t.is_empty() && seen.insert(t.to_lowercase()))
        .collect()
}

fn clean_meta(meta: CheckpointMeta) -> CheckpointMeta {
    let clean = |items: Vec<String>| -> Vec<String> {
        items
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    CheckpointMeta {
        done: clean(meta.done),
        next: clean(meta.next),
        blockers: clean(meta.blockers),
    }
}

fn normalize_day(day: &str) -> Result<String> {
    let trimmed = day.trim();
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .map(|d| d.format("%Y-%m-%d").to_string())
        .map_err(|_| anyhow!("invalid day `{trimmed}` (expected YYYY-MM-DD)"))
}

fn to_usize(value: i64) -> usize {
    usize::try_from(value).unwrap_or(0)
}

fn to_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn clamp_progress(value: i64) -> u8 {
    u8::try_from(value.clamp(0, 100)).unwrap_or(0)
}

// -------------------------------------------------------------------------------------------
// Tasks
// -------------------------------------------------------------------------------------------

fn row_to_task(row: &Row<'_>) -> rusqlite::Result<Task> {
    let status: String = row.get(3)?;
    let priority: String = row.get(4)?;
    let tags_json: String = row.get(8)?;
    Ok(Task {
        id: row.get(0)?,
        title: row.get(1)?,
        detail: row.get(2)?,
        status: TaskStatus::from_str_lossy(&status),
        priority: Priority::from_str_lossy(&priority),
        due: row.get(5)?,
        scheduled: row.get(6)?,
        estimate_minutes: row.get(7)?,
        tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        parent_id: row.get(9)?,
        source_plugin: row.get(10)?,
        source_ref: row.get(11)?,
        source_url: row.get(12)?,
        created_at: row.get(13)?,
        updated_at: row.get(14)?,
        completed_at: row.get(15)?,
    })
}

fn fetch_task(conn: &Connection, id: &str) -> Result<Option<Task>> {
    let sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1");
    Ok(conn.query_row(&sql, params![id], row_to_task).optional()?)
}

fn require_task(conn: &Connection, id: &str) -> Result<Task> {
    fetch_task(conn, id)?.ok_or_else(|| anyhow!("task {id} not found"))
}

fn insert_task(conn: &Connection, new: &NewTask) -> Result<String> {
    let title = clean_line(&new.title);
    if title.is_empty() {
        bail!("task title must not be empty");
    }
    let now = now_timestamp();
    let status = new.status.unwrap_or(TaskStatus::Open);
    let priority = new.priority.unwrap_or(Priority::P2);
    let completed_at = (status == TaskStatus::Done).then(|| now.clone());
    let tags_json = serde_json::to_string(&normalize_tags(&new.tags))?;
    let parent_id = clean_opt(new.parent_id.as_deref()).map(|p| norm_id(&p));
    let source_plugin = clean_opt(new.source_plugin.as_deref()).map(|p| p.to_ascii_lowercase());
    let id = next_id(conn, TASK_PREFIX, TASK_ID_WIDTH)?;
    conn.execute(
        "INSERT INTO tasks (id, title, detail, status, priority, due, scheduled, \
         estimate_minutes, tags_json, parent_id, source_plugin, source_ref, source_url, \
         created_at, updated_at, completed_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14, ?15)",
        params![
            id,
            title,
            new.detail,
            status.as_str(),
            priority.as_str(),
            clean_opt(new.due.as_deref()),
            clean_opt(new.scheduled.as_deref()),
            new.estimate_minutes.filter(|m| *m > 0),
            tags_json,
            parent_id,
            source_plugin,
            clean_opt(new.source_ref.as_deref()),
            clean_url(new.source_url.as_deref()),
            now,
            completed_at
        ],
    )?;
    link_task_objectives(conn, &id, &new.objective_ids)?;
    Ok(id)
}

fn save_task(conn: &Connection, task: &Task) -> Result<()> {
    let tags_json = serde_json::to_string(&task.tags)?;
    conn.execute(
        "UPDATE tasks SET title = ?2, detail = ?3, status = ?4, priority = ?5, due = ?6, \
         scheduled = ?7, estimate_minutes = ?8, tags_json = ?9, updated_at = ?10, \
         completed_at = ?11 WHERE id = ?1",
        params![
            task.id,
            task.title,
            task.detail,
            task.status.as_str(),
            task.priority.as_str(),
            task.due,
            task.scheduled,
            task.estimate_minutes,
            tags_json,
            task.updated_at,
            task.completed_at
        ],
    )?;
    Ok(())
}

fn apply_status(task: &mut Task, status: TaskStatus, now: &str) {
    if status == TaskStatus::Done {
        if task.status != TaskStatus::Done || task.completed_at.is_none() {
            task.completed_at = Some(now.to_string());
        }
    } else {
        task.completed_at = None;
    }
    task.status = status;
}

fn touch_task(conn: &Connection, id: &str) -> Result<()> {
    let prev: String = conn.query_row(
        "SELECT updated_at FROM tasks WHERE id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    conn.execute(
        "UPDATE tasks SET updated_at = ?2 WHERE id = ?1",
        params![id, next_updated_at(&prev)],
    )?;
    Ok(())
}

fn link_task_objectives(conn: &Connection, task_id: &str, objective_ids: &[String]) -> Result<()> {
    for objective_id in objective_ids {
        let objective_id = norm_id(objective_id);
        if objective_id.is_empty() {
            continue;
        }
        if !row_exists(conn, "objectives", &objective_id)? {
            bail!("objective {objective_id} not found");
        }
        conn.execute(
            "INSERT OR IGNORE INTO task_objectives (task_id, objective_id) VALUES (?1, ?2)",
            params![task_id, objective_id],
        )?;
    }
    Ok(())
}

fn replace_task_objectives(
    conn: &Connection,
    task_id: &str,
    objective_ids: &[String],
) -> Result<()> {
    conn.execute(
        "DELETE FROM task_objectives WHERE task_id = ?1",
        params![task_id],
    )?;
    link_task_objectives(conn, task_id, objective_ids)
}

/// Returns `true` when `from` depends on `to` directly or transitively — i.e. `to` already
/// blocks `from`. Breadth-first over `task_dependencies` (`task_id -> blocker_id`).
fn has_path(conn: &Connection, from: &str, to: &str) -> Result<bool> {
    let mut stmt = conn.prepare("SELECT blocker_id FROM task_dependencies WHERE task_id = ?1")?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::from([from.to_string()]);
    while let Some(current) = queue.pop_front() {
        if current == to {
            return Ok(true);
        }
        if !seen.insert(current.clone()) {
            continue;
        }
        let blockers = stmt.query_map(params![current], |r| r.get::<_, String>(0))?;
        for blocker in blockers {
            let blocker = blocker?;
            if !seen.contains(&blocker) {
                queue.push_back(blocker);
            }
        }
    }
    Ok(false)
}

// -------------------------------------------------------------------------------------------
// Subtasks
// -------------------------------------------------------------------------------------------

fn row_to_subtask(row: &Row<'_>) -> rusqlite::Result<Subtask> {
    Ok(Subtask {
        id: row.get(0)?,
        task_id: row.get(1)?,
        title: row.get(2)?,
        done: row.get::<_, i64>(3)? != 0,
        position: row.get(4)?,
    })
}

fn fetch_subtasks(conn: &Connection, task_id: &str) -> Result<Vec<Subtask>> {
    Ok(query_vec(
        conn,
        &format!(
            "SELECT {SUBTASK_COLUMNS} FROM subtasks WHERE task_id = ?1 \
             ORDER BY position, id"
        ),
        params![task_id],
        row_to_subtask,
    )?)
}

fn require_subtask(conn: &Connection, id: i64) -> Result<Subtask> {
    let sql = format!("SELECT {SUBTASK_COLUMNS} FROM subtasks WHERE id = ?1");
    conn.query_row(&sql, params![id], row_to_subtask)
        .optional()?
        .ok_or_else(|| anyhow!("subtask {id} not found"))
}

// -------------------------------------------------------------------------------------------
// Objectives & Key Results
// -------------------------------------------------------------------------------------------

fn row_to_objective(row: &Row<'_>) -> rusqlite::Result<Objective> {
    let status: String = row.get(3)?;
    Ok(Objective {
        id: row.get(0)?,
        quarter: row.get(1)?,
        title: row.get(2)?,
        status: ObjectiveStatus::from_str_lossy(&status),
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn row_to_kr(row: &Row<'_>) -> rusqlite::Result<KeyResult> {
    Ok(KeyResult {
        id: row.get(0)?,
        objective_id: row.get(1)?,
        title: row.get(2)?,
        target: row.get(3)?,
        progress: clamp_progress(row.get(4)?),
        status: row.get(5)?,
        position: row.get(6)?,
    })
}

fn fetch_objective(conn: &Connection, id: &str) -> Result<Option<Objective>> {
    let sql = format!("SELECT {OBJECTIVE_COLUMNS} FROM objectives WHERE id = ?1");
    Ok(conn
        .query_row(&sql, params![id], row_to_objective)
        .optional()?)
}

fn require_objective(conn: &Connection, id: &str) -> Result<Objective> {
    fetch_objective(conn, id)?.ok_or_else(|| anyhow!("objective {id} not found"))
}

fn fetch_key_results(conn: &Connection, objective_id: &str) -> Result<Vec<KeyResult>> {
    Ok(query_vec(
        conn,
        &format!(
            "SELECT {KR_COLUMNS} FROM key_results WHERE objective_id = ?1 \
             ORDER BY position, LENGTH(id), id"
        ),
        params![objective_id],
        row_to_kr,
    )?)
}

fn require_key_result(conn: &Connection, id: &str) -> Result<KeyResult> {
    let sql = format!("SELECT {KR_COLUMNS} FROM key_results WHERE id = ?1");
    conn.query_row(&sql, params![id], row_to_kr)
        .optional()?
        .ok_or_else(|| anyhow!("key result {id} not found"))
}

fn touch_objective(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE objectives SET updated_at = ?2 WHERE id = ?1",
        params![id, now_timestamp()],
    )?;
    Ok(())
}

fn with_key_results(objective: Objective, key_results: Vec<KeyResult>) -> ObjectiveWithKrs {
    let average_progress = average_progress(&key_results);
    ObjectiveWithKrs {
        objective,
        key_results,
        average_progress,
    }
}

/// Rounded mean KR progress (0 when the objective has no KRs).
fn average_progress(key_results: &[KeyResult]) -> u8 {
    let count = u32::try_from(key_results.len()).unwrap_or(u32::MAX);
    if count == 0 {
        return 0;
    }
    let sum: u32 = key_results.iter().map(|kr| u32::from(kr.progress)).sum();
    u8::try_from((sum + count / 2) / count).unwrap_or(100)
}

// -------------------------------------------------------------------------------------------
// Worklogs
// -------------------------------------------------------------------------------------------

struct NewWorklog<'a> {
    day: &'a str,
    kind: WorklogKind,
    task_id: Option<String>,
    minutes: Option<i64>,
    text: String,
    meta: CheckpointMeta,
}

fn insert_worklog(conn: &Connection, log: NewWorklog<'_>) -> Result<WorklogEntry> {
    let day = normalize_day(log.day)?;
    let meta_json = serde_json::to_string(&log.meta)?;
    conn.execute(
        "INSERT INTO worklogs (day, kind, task_id, minutes, text, meta_json, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            day,
            log.kind.as_str(),
            log.task_id,
            log.minutes,
            log.text,
            meta_json,
            now_timestamp()
        ],
    )?;
    let id = conn.last_insert_rowid();
    index_worklog(conn, id)?;
    require_worklog(conn, id)
}

fn row_to_worklog(row: &Row<'_>) -> rusqlite::Result<WorklogEntry> {
    let kind: String = row.get(2)?;
    let meta_json: String = row.get(6)?;
    Ok(WorklogEntry {
        id: row.get(0)?,
        day: row.get(1)?,
        kind: WorklogKind::from_str_lossy(&kind),
        task_id: row.get(3)?,
        minutes: row.get(4)?,
        text: row.get(5)?,
        meta: serde_json::from_str(&meta_json).unwrap_or_default(),
        created_at: row.get(7)?,
    })
}

fn fetch_worklog(conn: &Connection, id: i64) -> Result<Option<WorklogEntry>> {
    let sql = format!("SELECT {WORKLOG_COLUMNS} FROM worklogs WHERE id = ?1");
    Ok(conn
        .query_row(&sql, params![id], row_to_worklog)
        .optional()?)
}

fn require_worklog(conn: &Connection, id: i64) -> Result<WorklogEntry> {
    fetch_worklog(conn, id)?.ok_or_else(|| anyhow!("worklog {id} not found"))
}

fn fetch_worklogs_for_task(
    conn: &Connection,
    task_id: &str,
    limit: usize,
) -> Result<Vec<WorklogEntry>> {
    Ok(query_vec(
        conn,
        &format!(
            "SELECT {WORKLOG_COLUMNS} FROM worklogs WHERE task_id = ?1 \
             ORDER BY day DESC, created_at DESC, id DESC LIMIT ?2"
        ),
        params![task_id, to_i64(limit)],
        row_to_worklog,
    )?)
}

// -------------------------------------------------------------------------------------------
// Inbox
// -------------------------------------------------------------------------------------------

fn row_to_inbox(row: &Row<'_>) -> rusqlite::Result<InboxItem> {
    let status: String = row.get(6)?;
    Ok(InboxItem {
        id: row.get(0)?,
        plugin_id: row.get(1)?,
        source_ref: row.get(2)?,
        source_url: row.get(3)?,
        title: row.get(4)?,
        summary: row.get(5)?,
        status: InboxStatus::from_str_lossy(&status),
        linked_task_id: row.get(7)?,
        fetched_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn fetch_inbox(conn: &Connection, id: &str) -> Result<Option<InboxItem>> {
    let sql = format!("SELECT {INBOX_COLUMNS} FROM inbox_items WHERE id = ?1");
    Ok(conn.query_row(&sql, params![id], row_to_inbox).optional()?)
}

fn require_inbox(conn: &Connection, id: &str) -> Result<InboxItem> {
    fetch_inbox(conn, id)?.ok_or_else(|| anyhow!("inbox item {id} not found"))
}

fn update_inbox_status(
    conn: &Connection,
    inbox_id: &str,
    status: InboxStatus,
    linked_task_id: Option<&str>,
) -> Result<()> {
    let changed = conn.execute(
        "UPDATE inbox_items SET status = ?2, linked_task_id = ?3, updated_at = ?4 WHERE id = ?1",
        params![inbox_id, status.as_str(), linked_task_id, now_timestamp()],
    )?;
    if changed == 0 {
        bail!("inbox item {inbox_id} not found");
    }
    Ok(())
}

// -------------------------------------------------------------------------------------------
// Search index maintenance
// -------------------------------------------------------------------------------------------

fn fts_delete(conn: &Connection, kind: &str, id: &str) -> Result<()> {
    let rowid: Option<i64> = conn
        .query_row(
            "DELETE FROM search_fts_rowid WHERE entity_kind = ?1 AND entity_id = ?2 \
             RETURNING fts_rowid",
            params![kind, id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(rowid) = rowid {
        conn.execute("DELETE FROM search_fts WHERE rowid = ?1", params![rowid])?;
    }
    Ok(())
}

fn fts_put(conn: &Connection, kind: &str, id: &str, title: &str, body: &str) -> Result<()> {
    fts_delete(conn, kind, id)?;
    let rowid: i64 = conn.query_row(
        "INSERT INTO search_fts_rowid (entity_kind, entity_id) VALUES (?1, ?2) RETURNING fts_rowid",
        params![kind, id],
        |r| r.get(0),
    )?;
    conn.execute(
        "INSERT INTO search_fts (rowid, entity_kind, entity_id, title, body) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![rowid, kind, id, title, body],
    )?;
    Ok(())
}

fn push_line(body: &mut String, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    if !body.is_empty() {
        body.push('\n');
    }
    body.push_str(line);
}

fn index_task(conn: &Connection, id: &str) -> Result<()> {
    let Some(task) = fetch_task(conn, id)? else {
        return fts_delete(conn, SEARCH_KIND_TASK, id);
    };
    let mut body = task.detail.trim().to_string();
    let subtasks = string_column(
        conn,
        "SELECT title FROM subtasks WHERE task_id = ?1 ORDER BY position, id",
        id,
    )?;
    let extras = task
        .tags
        .iter()
        .map(|tag| format!("#{tag}"))
        .chain(subtasks)
        .chain(task.source_plugin.clone())
        .chain(task.source_ref.clone());
    for extra in extras {
        push_line(&mut body, &extra);
    }
    fts_put(conn, SEARCH_KIND_TASK, &task.id, &task.title, &body)
}

fn index_objective(conn: &Connection, id: &str) -> Result<()> {
    let Some(objective) = fetch_objective(conn, id)? else {
        return fts_delete(conn, SEARCH_KIND_OBJECTIVE, id);
    };
    let mut body = objective.quarter.clone();
    for kr in fetch_key_results(conn, id)? {
        push_line(&mut body, &format!("{} {}", kr.title, kr.target));
    }
    fts_put(
        conn,
        SEARCH_KIND_OBJECTIVE,
        &objective.id,
        &objective.title,
        &body,
    )
}

fn index_worklog(conn: &Connection, id: i64) -> Result<()> {
    let key = id.to_string();
    let Some(log) = fetch_worklog(conn, id)? else {
        return fts_delete(conn, SEARCH_KIND_WORKLOG, &key);
    };
    let mut body = log.day.clone();
    if let Some(task_id) = &log.task_id {
        push_line(&mut body, task_id);
    }
    for (label, items) in [
        ("Done", &log.meta.done),
        ("Next", &log.meta.next),
        ("Blocker", &log.meta.blockers),
    ] {
        for item in items {
            push_line(&mut body, &format!("{label}: {item}"));
        }
    }
    fts_put(conn, SEARCH_KIND_WORKLOG, &key, &log.text, &body)
}

fn index_inbox(conn: &Connection, id: &str) -> Result<()> {
    let Some(item) = fetch_inbox(conn, id)? else {
        return fts_delete(conn, SEARCH_KIND_INBOX, id);
    };
    let mut body = item.summary.trim().to_string();
    push_line(&mut body, &item.plugin_id);
    push_line(&mut body, &item.source_ref);
    fts_put(conn, SEARCH_KIND_INBOX, &item.id, &item.title, &body)
}

fn rebuild_search_index_in(conn: &Connection) -> Result<()> {
    conn.execute_batch("DELETE FROM search_fts; DELETE FROM search_fts_rowid;")?;
    let ids = |sql: &str| query_vec(conn, sql, params![], |r| r.get::<_, String>(0));
    for id in ids("SELECT id FROM tasks")? {
        index_task(conn, &id)?;
    }
    for id in ids("SELECT id FROM objectives")? {
        index_objective(conn, &id)?;
    }
    for id in ids("SELECT id FROM inbox_items")? {
        index_inbox(conn, &id)?;
    }
    for id in query_vec(conn, "SELECT id FROM worklogs", params![], |r| {
        r.get::<_, i64>(0)
    })? {
        index_worklog(conn, id)?;
    }
    Ok(())
}

// -------------------------------------------------------------------------------------------
// Search queries
// -------------------------------------------------------------------------------------------

struct SearchRow {
    kind: String,
    id: String,
    title: String,
    body: String,
}

impl SearchRow {
    fn into_hit(self, query: &str) -> SearchHit {
        let body_lower = self.body.to_lowercase();
        let body_matches = query
            .split_whitespace()
            .any(|token| body_lower.contains(&token.to_lowercase()));
        let source = if body_matches || self.title.trim().is_empty() {
            &self.body
        } else {
            &self.title
        };
        let snippet = build_contextual_snippet(source, query, SNIPPET_CHARS);
        SearchHit {
            kind: self.kind,
            id: self.id,
            title: self.title,
            snippet,
        }
    }
}

fn row_to_search(row: &Row<'_>) -> rusqlite::Result<SearchRow> {
    Ok(SearchRow {
        kind: row.get(0)?,
        id: row.get(1)?,
        title: row.get(2)?,
        body: row.get(3)?,
    })
}

fn search_fts5(conn: &Connection, query: &str, limit: usize) -> rusqlite::Result<Vec<SearchRow>> {
    let Some(fts_query) = build_fts5_query(query) else {
        return Ok(Vec::new());
    };
    query_vec(
        conn,
        "SELECT entity_kind, entity_id, title, body FROM search_fts \
         WHERE search_fts MATCH ?1 ORDER BY rank LIMIT ?2",
        params![fts_query, to_i64(limit)],
        row_to_search,
    )
}

/// Every whitespace token must appear (case-insensitive for ASCII) in the title or body.
fn search_like(conn: &Connection, query: &str, limit: usize) -> Result<Vec<SearchRow>> {
    let patterns: Vec<String> = query
        .split_whitespace()
        .take(MAX_SEARCH_TERMS)
        .map(|token| format!("%{}%", escape_like(token)))
        .collect();
    if patterns.is_empty() {
        return Ok(Vec::new());
    }
    let clauses: Vec<String> = (1..=patterns.len())
        .map(|i| format!("(title LIKE ?{i} ESCAPE '\\' OR body LIKE ?{i} ESCAPE '\\')"))
        .collect();
    let sql = format!(
        "SELECT entity_kind, entity_id, title, body FROM search_fts WHERE {} \
         ORDER BY CASE WHEN title LIKE ?1 ESCAPE '\\' THEN 0 ELSE 1 END, \
         CASE entity_kind WHEN 'task' THEN 0 WHEN 'objective' THEN 1 WHEN 'inbox' THEN 2 \
         ELSE 3 END, LENGTH(entity_id), entity_id LIMIT {limit}",
        clauses.join(" AND ")
    );
    Ok(query_vec(
        conn,
        &sql,
        params_from_iter(patterns.iter()),
        row_to_search,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> WorkStore {
        WorkStore::open_in_memory().unwrap()
    }

    fn quick_task(store: &WorkStore, title: &str) -> Task {
        store
            .create_task(NewTask {
                title: title.into(),
                ..Default::default()
            })
            .unwrap()
    }

    fn pulled(plugin: &str, source_ref: &str, title: &str) -> PulledInboxItem {
        PulledInboxItem {
            plugin_id: plugin.into(),
            source_ref: source_ref.into(),
            source_url: Some(format!("https://example.com/{source_ref}")),
            title: title.into(),
            summary: format!("summary of {title}"),
            activity: None,
        }
    }

    #[test]
    fn task_crud_ids_and_completion_timestamps() {
        let s = store();
        let a = s
            .create_task(NewTask {
                title: "  Write   weekly\nreport ".into(),
                priority: Some(Priority::P1),
                tags: vec!["#Docs".into(), "docs".into(), "ops".into(), " ".into()],
                due: Some("2026-12-04".into()),
                source_url: Some("javascript:alert(1)".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(a.id, "T-0001");
        assert_eq!(a.title, "Write weekly report");
        assert_eq!(a.status, TaskStatus::Open);
        assert_eq!(a.priority, Priority::P1);
        assert_eq!(a.tags, vec!["Docs", "ops"]);
        assert_eq!(a.due.as_deref(), Some("2026-12-04"));
        assert!(a.source_url.is_none());
        assert!(a.completed_at.is_none());

        let b = quick_task(&s, "Second");
        assert_eq!(b.id, "T-0002");
        assert_eq!(b.priority, Priority::P2);

        let updated = s
            .update_task(
                &a.id,
                TaskPatch {
                    title: Some("Weekly report v2".into()),
                    due: Some(None),
                    estimate_minutes: Some(Some(45)),
                    status: Some(TaskStatus::Started),
                    tags: Some(vec!["review".into()]),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.title, "Weekly report v2");
        assert!(updated.due.is_none());
        assert_eq!(updated.estimate_minutes, Some(45));
        assert_eq!(updated.status, TaskStatus::Started);
        assert_eq!(updated.tags, vec!["review"]);
        assert!(updated.completed_at.is_none());

        let done = s.set_task_status("t-0001", TaskStatus::Done).unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        assert!(done.completed_at.is_some());
        assert_eq!(s.get_task("T-0001").unwrap().unwrap(), done);

        let reopened = s.set_task_status(&a.id, TaskStatus::Open).unwrap();
        assert!(reopened.completed_at.is_none());
        assert_eq!(s.list_tasks(Some(TaskStatus::Open)).unwrap().len(), 2);
        assert_eq!(s.list_tasks(None).unwrap().len(), 2);

        assert!(s.delete_task(&b.id).unwrap());
        assert!(!s.delete_task(&b.id).unwrap());
        assert!(s.get_task(&b.id).unwrap().is_none());
        assert!(s.update_task("T-0404", TaskPatch::default()).is_err());
        assert!(s
            .create_task(NewTask {
                title: "   ".into(),
                ..Default::default()
            })
            .is_err());

        // Deleted ids are never handed out again.
        let c = quick_task(&s, "Third");
        assert_eq!(c.id, "T-0003");
        let d = quick_task(&s, "Fourth");
        assert_eq!(d.id, "T-0004");
    }

    #[test]
    fn task_detail_maps_and_cascades() {
        let s = store();
        let objective = s.create_objective("2026-Q4", "Ship v0.1").unwrap();
        let a = s
            .create_task(NewTask {
                title: "Pull engine".into(),
                objective_ids: vec![objective.id.to_lowercase()],
                ..Default::default()
            })
            .unwrap();
        let b = quick_task(&s, "Release");
        s.add_dependency(&b.id, &a.id).unwrap();
        let st1 = s.add_subtask(&a.id, "JoinSet").unwrap();
        s.add_subtask(&a.id, "Timeouts").unwrap();
        s.toggle_subtask(st1.id).unwrap();
        s.add_worklog("2026-12-02", Some(a.id.as_str()), Some(30), "Sketch")
            .unwrap();
        s.add_checkpoint("2026-12-03", &a.id, "Half done", CheckpointMeta::default())
            .unwrap();

        let detail = s.get_task_detail(&a.id).unwrap().unwrap();
        assert_eq!(detail.objective_ids, vec!["O-001"]);
        assert!(detail.blocker_ids.is_empty());
        assert_eq!(detail.blocking_ids, vec![b.id.clone()]);
        assert_eq!(detail.subtasks.len(), 2);
        assert!(detail.subtasks[0].done);
        assert_eq!(detail.worklogs.len(), 2);
        assert_eq!(detail.worklogs[0].kind, WorklogKind::Checkpoint);

        let blocked = s.get_task_detail(&b.id).unwrap().unwrap();
        assert_eq!(blocked.blocker_ids, vec![a.id.clone()]);

        assert_eq!(
            s.all_task_objective_map().unwrap().get(&a.id),
            Some(&vec!["O-001".to_string()])
        );
        assert_eq!(
            s.all_task_blocker_map().unwrap().get(&b.id),
            Some(&vec![a.id.clone()])
        );
        assert_eq!(s.all_subtask_counts().unwrap().get(&a.id), Some(&(1, 2)));

        // Unknown objective ids fail the whole write and leave the existing links intact.
        let typo = vec![objective.id.clone(), "O-999".to_string()];
        let err = s.set_task_objectives(&a.id, &typo).unwrap_err();
        assert!(format!("{err:#}").contains("objective O-999 not found"));
        let patch = TaskPatch {
            objective_ids: Some(vec!["o-999".into()]),
            ..Default::default()
        };
        assert!(s.update_task(&a.id, patch).is_err());
        assert_eq!(
            s.get_task_detail(&a.id).unwrap().unwrap().objective_ids,
            vec!["O-001"]
        );
        let tasks_before = s.list_tasks(None).unwrap().len();
        assert!(s
            .create_task(NewTask {
                title: "Typo goal".into(),
                objective_ids: vec!["O-999".into()],
                ..Default::default()
            })
            .is_err());
        assert_eq!(s.list_tasks(None).unwrap().len(), tasks_before);

        s.set_task_objectives(&a.id, &[]).unwrap();
        assert!(!s.all_task_objective_map().unwrap().contains_key(&a.id));
        s.set_task_objectives(&a.id, std::slice::from_ref(&objective.id))
            .unwrap();
        assert!(s.delete_objective(&objective.id).unwrap());
        assert!(s.all_task_objective_map().unwrap().is_empty());

        assert!(s.delete_task(&a.id).unwrap());
        assert!(s.all_task_blocker_map().unwrap().is_empty());
        assert!(s.all_subtask_counts().unwrap().is_empty());
        assert!(s.get_task_detail(&a.id).unwrap().is_none());
    }

    #[test]
    fn dependency_cycles_are_rejected_direct_and_transitive() {
        let s = store();
        let a = quick_task(&s, "A");
        let b = quick_task(&s, "B");
        let c = quick_task(&s, "C");

        assert!(s.add_dependency(&a.id, &a.id).is_err());

        s.add_dependency(&a.id, &b.id).unwrap(); // B blocks A
        let direct = s.add_dependency(&b.id, &a.id).unwrap_err();
        assert!(direct.to_string().contains("cycle"), "{direct}");

        s.add_dependency(&b.id, &c.id).unwrap(); // C blocks B (A <- B <- C)
        let transitive = s.add_dependency(&c.id, &a.id).unwrap_err();
        assert!(transitive.to_string().contains("cycle"), "{transitive}");

        s.add_dependency(&a.id, &b.id).unwrap(); // duplicate edge is idempotent
        assert!(s.add_dependency(&a.id, "T-9999").is_err());

        assert!(s.remove_dependency(&b.id, &c.id).unwrap());
        assert!(!s.remove_dependency(&b.id, &c.id).unwrap());
        s.add_dependency(&c.id, &a.id).unwrap(); // A no longer blocks C transitively
        assert_eq!(
            s.all_task_blocker_map().unwrap().get(&c.id),
            Some(&vec![a.id.clone()])
        );
    }

    #[test]
    fn objectives_key_results_and_progress() {
        let s = store();
        let o1 = s.create_objective("2026-Q4", "Ship WorkStack").unwrap();
        let o2 = s.create_objective("2026-Q4", "Deep work").unwrap();
        assert_eq!((o1.id.as_str(), o2.id.as_str()), ("O-001", "O-002"));
        assert_eq!(o1.status, ObjectiveStatus::Active);

        let kr1 = s.add_key_result(&o1.id, "Views", "4 views").unwrap();
        let kr2 = s.add_key_result(&o1.id, "Plugins", "9 apps").unwrap();
        assert_eq!((kr1.id.as_str(), kr2.id.as_str()), ("KR-01", "KR-02"));
        assert_eq!(kr2.position, 2);
        assert!(s.add_key_result("O-404", "Nope", "").is_err());

        let full = s.set_kr_progress(&kr1.id, 150).unwrap();
        assert_eq!(full.progress, 100);
        assert_eq!(full.status, "done");
        s.set_kr_progress(&kr2.id, 41).unwrap();

        let loaded = s.get_objective(&o1.id).unwrap().unwrap();
        assert_eq!(loaded.key_results.len(), 2);
        assert_eq!(loaded.average_progress, 71);

        let updated = s
            .update_objective(&o1.id, Some("Ship v0.1"), None, Some(ObjectiveStatus::Done))
            .unwrap();
        assert_eq!(updated.title, "Ship v0.1");
        assert_eq!(updated.quarter, "2026-Q4");
        assert_eq!(updated.status, ObjectiveStatus::Done);

        assert!(s.delete_key_result(&kr2.id).unwrap());
        assert!(!s.delete_key_result(&kr2.id).unwrap());
        assert_eq!(
            s.get_objective(&o1.id).unwrap().unwrap().average_progress,
            100
        );

        assert!(s.delete_objective(&o2.id).unwrap());
        let all = s.list_objectives().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].key_results.len(), 1);
        assert_eq!(s.get_objective(&o2.id).unwrap(), None);

        let auto = s.create_objective("  ", "Auto quarter").unwrap();
        assert!(auto.quarter.contains("-Q"), "{}", auto.quarter);
    }

    #[test]
    fn subtasks_toggle_set_and_delete() {
        let s = store();
        let t = quick_task(&s, "Parent");
        let first = s.add_subtask(&t.id, "First").unwrap();
        let second = s.add_subtask(&t.id, "Second").unwrap();
        assert_eq!((first.position, second.position), (1, 2));
        assert!(s.add_subtask(&t.id, " ").is_err());
        assert!(s.add_subtask("T-0404", "Orphan").is_err());

        assert!(s.toggle_subtask(first.id).unwrap().done);
        assert!(!s.toggle_subtask(first.id).unwrap().done);
        assert!(s.set_subtask_done(second.id, true).unwrap().done);
        assert_eq!(s.all_subtask_counts().unwrap().get(&t.id), Some(&(1, 2)));

        assert!(s.delete_subtask(first.id).unwrap());
        assert!(!s.delete_subtask(first.id).unwrap());
        assert!(s.toggle_subtask(first.id).is_err());
        let remaining = s.list_subtasks(&t.id).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].title, "Second");
        assert!(remaining[0].done);
    }

    #[test]
    fn worklogs_by_day_task_and_range() {
        let s = store();
        let t = quick_task(&s, "Report");
        let checkin = s.add_checkin("2026-12-01", "09:05").unwrap();
        assert_eq!(checkin.kind, WorklogKind::Checkin);
        assert_eq!(checkin.text, "09:05");

        let note = s
            .add_worklog(
                "2026-12-02",
                Some(t.id.as_str()),
                Some(30),
                "Drafted outline",
            )
            .unwrap();
        assert_eq!(note.kind, WorklogKind::Note);
        assert_eq!(note.minutes, Some(30));

        let meta = CheckpointMeta {
            done: vec!["outline".into(), " ".into()],
            next: vec!["charts".into()],
            blockers: vec!["waiting on data".into()],
        };
        let checkpoint = s
            .add_checkpoint("2026-12-03", &t.id, "Half done", meta)
            .unwrap();
        assert_eq!(checkpoint.meta.done, vec!["outline"]);

        let today = s.list_worklogs_for_day("2026-12-03").unwrap();
        assert_eq!(today.len(), 1);
        assert_eq!(today[0].kind, WorklogKind::Checkpoint);
        assert_eq!(today[0].meta.blockers, vec!["waiting on data"]);

        assert_eq!(
            s.list_worklogs_range("2026-12-01", "2026-12-02")
                .unwrap()
                .len(),
            2
        );
        let for_task = s.list_worklogs_for_task(&t.id, 10).unwrap();
        assert_eq!(for_task.len(), 2);
        assert_eq!(for_task[0].id, checkpoint.id);
        assert_eq!(s.list_worklogs_for_task(&t.id, 1).unwrap().len(), 1);

        assert!(s.add_worklog("yesterday", None, None, "x").is_err());
        assert!(s
            .add_worklog("2026-12-03", Some("T-0404"), None, "x")
            .is_err());
        assert!(s.add_worklog("2026-12-03", None, None, "  ").is_err());
        assert_eq!(
            s.add_worklog("2026-12-03", None, Some(15), "")
                .unwrap()
                .text,
            "Time logged"
        );
    }

    #[test]
    fn search_uses_fts_and_short_korean_like_fallback() {
        let s = store();
        let plan = s
            .create_task(NewTask {
                title: "Quarterly planning review".into(),
                detail: "Prepare the **roadmap** slides for Thursday".into(),
                ..Default::default()
            })
            .unwrap();
        let korean = s
            .create_task(NewTask {
                title: "주간 회의록 정리".into(),
                detail: "팀 회의 내용 요약 및 액션 아이템 공유".into(),
                ..Default::default()
            })
            .unwrap();
        s.add_manual_inbox("Invoice approval", "Figma seats for December", None)
            .unwrap();
        s.create_objective("2026-Q4", "Deep work rhythm").unwrap();
        s.add_worklog(
            "2026-12-03",
            None,
            Some(20),
            "Benchmarked trigram tokenizer",
        )
        .unwrap();

        let ids = |q: &str| -> Vec<(String, String)> {
            s.search(q, 20)
                .unwrap()
                .into_iter()
                .map(|h| (h.kind, h.id))
                .collect()
        };

        assert!(ids("planning").contains(&("task".into(), plan.id.clone())));
        let roadmap = s.search("roadmap", 5).unwrap();
        assert_eq!(roadmap[0].id, plan.id);
        assert!(roadmap[0].snippet.contains("roadmap"));

        // 2-char Hangul query cannot use the trigram index -> LIKE fallback.
        assert!(ids("회의").contains(&("task".into(), korean.id.clone())));
        assert!(ids("회의록").contains(&("task".into(), korean.id.clone())));
        assert!(ids("figma").iter().any(|(kind, _)| kind == "inbox"));
        assert!(ids("rhythm").iter().any(|(kind, _)| kind == "objective"));
        assert!(ids("trigram").iter().any(|(kind, _)| kind == "worklog"));
        assert!(ids("pl").contains(&("task".into(), plan.id.clone())));

        s.update_task(
            &plan.id,
            TaskPatch {
                title: Some("Annual budget".into()),
                detail: Some(String::new()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!ids("planning").contains(&("task".into(), plan.id.clone())));
        assert!(ids("budget").contains(&("task".into(), plan.id.clone())));

        s.add_subtask(&plan.id, "Collect vendor quotes").unwrap();
        assert!(ids("vendor").contains(&("task".into(), plan.id.clone())));

        assert!(s.delete_task(&korean.id).unwrap());
        assert!(ids("회의").is_empty());

        assert!(s.search("   ", 10).unwrap().is_empty());
        assert!(s.search("planning", 0).unwrap().is_empty());
        assert!(s.search("\"unbalanced ( NEAR AND 100%_", 5).is_ok());
    }

    #[test]
    fn inbox_upsert_dedupes_and_preserves_triage_status() {
        let s = store();
        let first = vec![
            pulled("outlook", "m1", "Hello"),
            pulled("outlook", "m2", "Quarterly numbers"),
            pulled("teams", "chat:1", "Release train"),
            pulled("teams", "chat:1", "Release train duplicate"),
            pulled("teams", " ", "No ref"),
        ];
        assert_eq!(s.upsert_plugin_inbox_items(&first).unwrap(), 3);
        let counts = s.inbox_counts_by_plugin().unwrap();
        assert_eq!(counts.get("outlook"), Some(&2));
        assert_eq!(counts.get("teams"), Some(&1));

        let all = s.list_inbox(None, false).unwrap();
        assert_eq!(all.len(), 3);
        let find = |items: &[InboxItem], r: &str| {
            items.iter().find(|i| i.source_ref == r).cloned().unwrap()
        };
        let m1 = find(&all, "m1");
        let m2 = find(&all, "m2");
        let chat = find(&all, "chat:1");
        assert_eq!(m1.id, "C-0001");
        assert_eq!(chat.title, "Release train duplicate");

        s.set_inbox_status(&m1.id, InboxStatus::Dismissed, None)
            .unwrap();
        let task = s.convert_inbox_to_task(&m2.id, Some(Priority::P1)).unwrap();
        assert_eq!(task.title, "Quarterly numbers");
        assert_eq!(task.detail, "summary of Quarterly numbers");
        assert_eq!(task.priority, Priority::P1);
        assert_eq!(task.source_plugin.as_deref(), Some("outlook"));
        assert_eq!(task.source_ref.as_deref(), Some("m2"));
        assert_eq!(task.source_url.as_deref(), Some("https://example.com/m2"));
        let again = s.convert_inbox_to_task(&m2.id, None).unwrap();
        assert_eq!(again.id, task.id);
        assert_eq!(s.list_tasks(None).unwrap().len(), 1);

        let second = vec![
            pulled("outlook", "m1", "Hello (edited)"),
            pulled("outlook", "m2", "Quarterly numbers v2"),
            pulled("outlook", "m3", "Brand new"),
        ];
        assert_eq!(s.upsert_plugin_inbox_items(&second).unwrap(), 1);

        let m1_after = s.get_inbox_item(&m1.id).unwrap().unwrap();
        assert_eq!(m1_after.status, InboxStatus::Dismissed);
        assert_eq!(m1_after.title, "Hello (edited)");
        let m2_after = s.get_inbox_item(&m2.id).unwrap().unwrap();
        assert_eq!(m2_after.status, InboxStatus::Converted);
        assert_eq!(m2_after.linked_task_id.as_deref(), Some(task.id.as_str()));
        assert_eq!(m2_after.title, "Quarterly numbers v2");
        let m3 = s
            .list_inbox(Some("outlook"), false)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        assert_eq!((m3.id.as_str(), m3.source_ref.as_str()), ("C-0004", "m3"));

        assert_eq!(s.inbox_counts_by_plugin().unwrap().get("outlook"), Some(&1));
        assert_eq!(s.list_inbox(Some("OUTLOOK"), true).unwrap().len(), 3);

        let linked = s.link_inbox_to_task(&chat.id, &task.id).unwrap();
        assert_eq!(linked.status, InboxStatus::Linked);
        assert_eq!(linked.linked_task_id.as_deref(), Some(task.id.as_str()));
        assert!(s.link_inbox_to_task(&chat.id, "T-0404").is_err());
        assert!(!s.inbox_counts_by_plugin().unwrap().contains_key("teams"));

        let restored = s
            .set_inbox_status(&chat.id, InboxStatus::Inbox, None)
            .unwrap();
        assert_eq!(restored.status, InboxStatus::Inbox);
        assert!(restored.linked_task_id.is_none());

        let manual = s
            .add_manual_inbox("Call the bank", "", Some("javascript:alert(1)"))
            .unwrap();
        assert_eq!(manual.plugin_id, MANUAL_PLUGIN_ID);
        assert!(manual.source_url.is_none());
        let manual_task = s.convert_inbox_to_task(&manual.id, None).unwrap();
        assert!(manual_task.source_plugin.is_none());
        let with_link = s
            .add_manual_inbox(
                "Read RFC",
                "",
                Some("https://www.rfc-editor.org/rfc/rfc9110"),
            )
            .unwrap();
        assert!(with_link.source_url.is_some());
    }

    #[test]
    fn delete_task_detaches_worklogs_restores_inbox_and_never_reuses_ids() {
        let s = store();
        quick_task(&s, "Keep");
        let secret = quick_task(&s, "Secret project");
        let meta = CheckpointMeta {
            blockers: vec!["legal hold on ACME deal".into()],
            ..Default::default()
        };
        s.add_checkpoint("2026-12-03", &secret.id, "confidential", meta)
            .unwrap();
        let captured = s.add_manual_inbox("Call the bank", "", None).unwrap();
        let converted = s.convert_inbox_to_task(&captured.id, None).unwrap();
        assert!(s.list_inbox(None, false).unwrap().is_empty());

        assert!(s.delete_task(&secret.id).unwrap());
        assert!(s.delete_task(&converted.id).unwrap());

        // The day's history survives, unlinked, and no longer matches the deleted id.
        let day = s.list_worklogs_for_day("2026-12-03").unwrap();
        assert_eq!(day.len(), 1);
        assert!(day[0].task_id.is_none());
        assert!(s
            .search(&secret.id, 10)
            .unwrap()
            .iter()
            .all(|hit| hit.kind != SEARCH_KIND_WORKLOG));
        assert!(!s.search("legal hold", 10).unwrap().is_empty());

        // The converted inbox item is back in the inbox.
        let restored = s.get_inbox_item(&captured.id).unwrap().unwrap();
        assert_eq!(restored.status, InboxStatus::Inbox);
        assert!(restored.linked_task_id.is_none());
        assert_eq!(s.list_inbox(None, false).unwrap().len(), 1);

        // A new task gets a fresh id and inherits nothing.
        let fresh = quick_task(&s, "Brand new task");
        assert_eq!(fresh.id, "T-0004");
        assert!(s
            .get_task_detail(&fresh.id)
            .unwrap()
            .unwrap()
            .worklogs
            .is_empty());

        let o1 = s.create_objective("2026-Q4", "First").unwrap();
        let o2 = s.create_objective("2026-Q4", "Second").unwrap();
        assert!(s.delete_objective(&o2.id).unwrap());
        assert_eq!(s.create_objective("2026-Q4", "Third").unwrap().id, "O-003");
        let kr = s.add_key_result(&o1.id, "Ship", "1").unwrap();
        assert!(s.delete_key_result(&kr.id).unwrap());
        assert_eq!(s.add_key_result(&o1.id, "Ship", "1").unwrap().id, "KR-02");
    }

    #[test]
    fn delete_task_advances_detached_children_and_leaves_others_alone() {
        let s = store();
        let parent = quick_task(&s, "Parent");
        let child = |title: &str| {
            s.create_task(NewTask {
                title: title.into(),
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            })
            .unwrap()
        };
        let (old, ahead) = (child("Old child"), child("Future child"));
        let sibling = quick_task(&s, "Unrelated");
        let old_at = "2026-01-01T09:00:00+09:00".to_string();
        let ahead_at =
            (Local::now() + TimeDelta::hours(1)).to_rfc3339_opts(SecondsFormat::Secs, false);
        s.set_task_timestamps(&old.id, &old.created_at, &old_at, None)
            .unwrap();
        s.set_task_timestamps(&ahead.id, &ahead.created_at, &ahead_at, None)
            .unwrap();

        assert!(s.delete_task(&parent.id).unwrap());

        let parse = |at: &str| DateTime::parse_from_rfc3339(at).unwrap();
        for (id, before) in [(&old.id, &old_at), (&ahead.id, &ahead_at)] {
            let task = s.get_task(id).unwrap().unwrap();
            assert!(task.parent_id.is_none());
            assert!(
                parse(&task.updated_at) > parse(before),
                "{} -> {}",
                before,
                task.updated_at
            );
        }
        assert_eq!(
            s.get_task(&sibling.id).unwrap().unwrap().updated_at,
            sibling.updated_at
        );
        let rename = TaskPatch {
            title: Some("Edited".into()),
            ..Default::default()
        };
        let stale = s
            .update_task_checked(&old.id, rename, Some(&old_at))
            .unwrap_err();
        assert!(stale.is::<StaleTask>(), "{stale:#}");
    }

    #[test]
    fn repeated_pulls_keep_fetched_at_and_inbox_order() {
        let s = store();
        s.upsert_plugin_inbox_items(&[pulled("outlook", "m1", "Hello")])
            .unwrap();
        s.write(|tx| {
            tx.execute(
                "UPDATE inbox_items SET fetched_at = '2026-01-01T09:00:00+09:00', \
                 updated_at = '2026-01-01T09:00:00+09:00'",
                params![],
            )?;
            Ok(())
        })
        .unwrap();
        let manual = s.add_manual_inbox("Manual capture", "", None).unwrap();

        let again = [
            pulled("outlook", "m1", "Hello (edited)"),
            pulled("outlook", "m2", "New"),
        ];
        assert_eq!(s.upsert_plugin_inbox_items(&again).unwrap(), 1);
        let m1 = s
            .list_inbox(None, true)
            .unwrap()
            .into_iter()
            .find(|i| i.source_ref == "m1")
            .unwrap();
        assert_eq!(m1.title, "Hello (edited)");
        assert_eq!(m1.fetched_at, "2026-01-01T09:00:00+09:00");
        assert_ne!(m1.updated_at, "2026-01-01T09:00:00+09:00");

        // The re-pulled item does not jump above the manual capture.
        let order: Vec<String> = s
            .list_inbox(None, false)
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        let pos = |id: &str| order.iter().position(|x| x == id).unwrap();
        assert!(pos(&manual.id) < pos(&m1.id));
    }

    #[test]
    fn next_id_number_uses_only_the_counter_after_delete() {
        let s = store();
        let task = quick_task(&s, "Delete me");
        assert!(s.delete_task(&task.id).unwrap());
        s.write(|tx| {
            // Make any attempt to scan the live task table fail.
            tx.execute("ALTER TABLE tasks RENAME TO archived_tasks", [])?;
            assert_eq!(next_id_number(tx, TASK_PREFIX)?, 2);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn migration_v2_seeds_id_counters_and_sweeps_legacy_teams_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        {
            // A v1 database as written by v0.1.x.
            let pool = SqlitePool::open(&path).unwrap();
            let mut conn = pool.write_conn();
            run_migrations(&mut conn, &[(1, migrate_v1)]).unwrap();
            ensure_fts5_table(&conn, SEARCH_TABLE, SEARCH_COLUMNS, None, None).unwrap();
            let now = now_timestamp();
            conn.execute(
                "INSERT INTO tasks (id, title, created_at, updated_at) \
                 VALUES ('T-0005', 'Newest', ?1, ?1)",
                params![now],
            )
            .unwrap();
            for (id, source_ref, status) in [
                ("C-0001", "https://teams.microsoft.com/l/message/1", "inbox"),
                (
                    "C-0002",
                    "https://teams.microsoft.com/l/message/2",
                    "dismissed",
                ),
                ("C-0003", "chat:19:abc", "inbox"),
            ] {
                conn.execute(
                    "INSERT INTO inbox_items (id, plugin_id, source_ref, title, status, \
                     fetched_at, updated_at) VALUES (?1, 'teams', ?2, ?1, ?3, ?4, ?4)",
                    params![id, source_ref, status, now],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO search_fts (entity_kind, entity_id, title, body) \
                     VALUES ('inbox', ?1, ?1, 'teams\n' || ?2)",
                    params![id, source_ref],
                )
                .unwrap();
            }
        }

        let s = WorkStore::open(&path).unwrap();
        let ids: Vec<String> = s
            .list_inbox(None, true)
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(!ids.contains(&"C-0001".to_string()));
        assert!(s
            .search("C-0001", 10)
            .unwrap()
            .iter()
            .all(|hit| hit.id != "C-0001"));
        let has_activity: bool = s
            .read(|c| {
                Ok(c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('inbox_items') \
                     WHERE name = 'activity')",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert!(has_activity);

        // Counters are seeded from the pre-migration maximum.
        assert!(s.delete_task("T-0005").unwrap());
        assert_eq!(quick_task(&s, "After upgrade").id, "T-0006");
        let item = s.add_manual_inbox("Manual", "", None).unwrap();
        assert_eq!(item.id, "C-0004");
    }

    #[test]
    fn migration_v3_maps_search_rowids_and_keeps_search_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2.db");
        let queries = ["release", "Q3", "outlook", "notes", "회의"];
        let (task_id, before) = {
            let s = WorkStore::open(&path).unwrap();
            let task = quick_task(&s, "Release checklist");
            s.add_subtask(&task.id, "Write release notes").unwrap();
            quick_task(&s, "주간 회의 준비");
            let obj = s.create_objective("2026-Q3", "Ship the release").unwrap();
            s.add_key_result(&obj.id, "Release notes published", "1")
                .unwrap();
            s.upsert_plugin_inbox_items(&[pulled("outlook", "m1", "Release review")])
                .unwrap();
            s.add_worklog("2026-07-01", Some(&task.id), Some(30), "Drafted notes")
                .unwrap();
            // The on-disk v2 shape: the same tables and search_fts rows, without the rowid map.
            s.write(|tx| {
                tx.execute_batch("DROP TABLE search_fts_rowid; PRAGMA user_version = 2;")?;
                Ok(())
            })
            .unwrap();
            let hits: Vec<Vec<SearchHit>> =
                queries.iter().map(|q| s.search(q, 50).unwrap()).collect();
            (task.id, hits)
        };

        let s = WorkStore::open(&path).unwrap();
        let (version, mapped, indexed): (i64, i64, i64) = s
            .read(|c| {
                Ok(c.query_row(
                    "SELECT (SELECT user_version FROM pragma_user_version), \
                     (SELECT COUNT(*) FROM search_fts_rowid r \
                      JOIN search_fts f ON f.rowid = r.fts_rowid), \
                     (SELECT COUNT(*) FROM search_fts)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .unwrap();
        assert_eq!(version, 3);
        assert_eq!(mapped, indexed);
        for (query, hits) in queries.iter().zip(&before) {
            assert!(!hits.is_empty(), "{query} matches seeded rows");
            assert_eq!(&s.search(query, 50).unwrap(), hits, "results for {query}");
        }

        // Deletes after the upgrade find the migrated row by its mapped rowid.
        assert!(s.delete_task(&task_id).unwrap());
        assert!(s.search("checklist", 50).unwrap().is_empty());
    }

    #[test]
    fn dismissed_item_resurfaces_on_new_activity_while_converted_stays_converted() {
        let s = store();
        let mut chat = pulled("teams", "chat:19:release", "Release sync");
        chat.activity = Some("100".into());
        let mut converted = pulled("linear", "ENG-142", "Fix resize");
        converted.activity = Some("notif-1".into());
        assert_eq!(
            s.upsert_plugin_inbox_items(&[chat.clone(), converted.clone()])
                .unwrap(),
            2
        );

        let rows = s.list_inbox(None, false).unwrap();
        let chat_id = rows
            .iter()
            .find(|i| i.plugin_id == "teams")
            .unwrap()
            .id
            .clone();
        let lin_id = rows
            .iter()
            .find(|i| i.plugin_id == "linear")
            .unwrap()
            .id
            .clone();

        s.set_inbox_status(&chat_id, InboxStatus::Dismissed, None)
            .unwrap();
        let task = s.convert_inbox_to_task(&lin_id, None).unwrap();

        // Same activity keeps the dismissed chat dismissed.
        assert_eq!(
            s.upsert_plugin_inbox_items(std::slice::from_ref(&chat))
                .unwrap(),
            0
        );
        assert_eq!(
            s.get_inbox_item(&chat_id).unwrap().unwrap().status,
            InboxStatus::Dismissed
        );

        // New message activity resurfaces the dismissed chat, while the converted item stays converted.
        chat.activity = Some("200".into());
        chat.summary = "New reply".into();
        converted.activity = Some("notif-2".into());
        assert_eq!(s.upsert_plugin_inbox_items(&[chat, converted]).unwrap(), 1);
        let refreshed_chat = s.get_inbox_item(&chat_id).unwrap().unwrap();
        assert_eq!(refreshed_chat.status, InboxStatus::Inbox);
        assert_eq!(refreshed_chat.summary, "New reply");

        let refreshed_lin = s.get_inbox_item(&lin_id).unwrap().unwrap();
        assert_eq!(refreshed_lin.status, InboxStatus::Converted);
        assert_eq!(
            refreshed_lin.linked_task_id.as_deref(),
            Some(task.id.as_str())
        );

        // Legacy dismissed row with NULL activity records the baseline on first pull without
        // falsely resurrecting, then resurfaces on a subsequent activity change.
        let legacy = pulled("teams", "chat:19:legacy", "Legacy chat");
        assert_eq!(
            s.upsert_plugin_inbox_items(std::slice::from_ref(&legacy))
                .unwrap(),
            1
        );
        let legacy_id = s
            .list_inbox(Some("teams"), false)
            .unwrap()
            .into_iter()
            .find(|i| i.source_ref == "chat:19:legacy")
            .unwrap()
            .id;
        s.set_inbox_status(&legacy_id, InboxStatus::Dismissed, None)
            .unwrap();
        let mut legacy_v2 = legacy;
        legacy_v2.activity = Some("msg-a".into());
        assert_eq!(
            s.upsert_plugin_inbox_items(std::slice::from_ref(&legacy_v2))
                .unwrap(),
            0
        );
        assert_eq!(
            s.get_inbox_item(&legacy_id).unwrap().unwrap().status,
            InboxStatus::Dismissed
        );
        legacy_v2.activity = Some("msg-b".into());
        assert_eq!(s.upsert_plugin_inbox_items(&[legacy_v2]).unwrap(), 1);
        assert_eq!(
            s.get_inbox_item(&legacy_id).unwrap().unwrap().status,
            InboxStatus::Inbox
        );
    }

    #[test]
    fn file_backed_store_persists_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspaces").join("personal.db");
        {
            let s = WorkStore::open(&path).unwrap();
            assert_eq!(s.db_path(), path.as_path());
            quick_task(&s, "Persist me");
            s.add_checkin("2026-12-03", "09:15").unwrap();
        }
        let s = WorkStore::open(&path).unwrap();
        assert_eq!(s.list_tasks(None).unwrap().len(), 1);
        assert_eq!(s.list_worklogs_for_day("2026-12-03").unwrap().len(), 1);
        assert_eq!(s.search("persist", 5).unwrap().len(), 1);
        s.rebuild_search_index().unwrap();
        assert_eq!(s.search("persist", 5).unwrap().len(), 1);
    }

    #[test]
    fn task_writes_get_an_updated_at_later_than_the_one_they_replace() {
        // A legacy second-precision value the clock has not passed yet: the next is 1µs on.
        let ahead =
            (Local::now() + TimeDelta::seconds(30)).to_rfc3339_opts(SecondsFormat::Secs, false);
        let next = next_updated_at(&ahead);
        assert!(next > ahead && next.starts_with(&ahead[..10]), "{next}");
        assert!(next_updated_at(&next) > next);

        // Edits within one second still differ, so a stale expected_updated_at is caught.
        let s = WorkStore::open_in_memory().unwrap();
        let task = s
            .create_task(NewTask {
                title: "Draft".into(),
                ..Default::default()
            })
            .unwrap();
        let rename = |title: &str| TaskPatch {
            title: Some(title.into()),
            ..Default::default()
        };
        let mine = s
            .update_task_checked(&task.id, rename("Mine"), Some(&task.updated_at))
            .unwrap();
        assert!(mine.updated_at > task.updated_at);
        let stale = s
            .update_task_checked(&task.id, rename("Theirs"), Some(&task.updated_at))
            .unwrap_err();
        assert!(stale.is::<StaleTask>(), "{stale:#}");
        let started = s.set_task_status(&task.id, TaskStatus::Started).unwrap();
        assert!(started.updated_at > mine.updated_at);
        assert_eq!(s.get_task(&task.id).unwrap().unwrap().title, "Mine");
    }
}
