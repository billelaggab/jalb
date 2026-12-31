use crate::core::state::{EngineKind, Options, Progress, Status, Task, TaskError, TaskId};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::time::Duration;
use thiserror::Error;
use tracing::warn;

/// Errors returned by the storage layer.
#[derive(Debug, Error)]
pub enum DbError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("task {0} was not found")]
    NotFound(TaskId),
    #[error("invalid stored {field}: {value}")]
    InvalidValue { field: &'static str, value: String },
}

/// Migrations in release order. Never edit a released migration.
const MIGRATIONS: &[&str] = &[
    // 1: initial downloads table (docs/DATABASE.md).
    "CREATE TABLE downloads (
        id          INTEGER PRIMARY KEY,
        url         TEXT NOT NULL,
        title       TEXT,
        engine      TEXT NOT NULL,
        status      TEXT NOT NULL,
        output_path TEXT,
        options     TEXT,
        total_bytes INTEGER,
        done_bytes  INTEGER NOT NULL DEFAULT 0,
        error       TEXT,
        created_at  INTEGER NOT NULL
    );",
];

/// SQLite-backed task store. Only the download manager writes to it.
pub struct Database {
    conn: Connection,
}

impl Database {
    /// Opens (and migrates) the database at `path`.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn, true)
    }

    /// Opens a private in-memory database, used by tests.
    pub fn open_in_memory() -> Result<Self, DbError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, false)
    }

    fn from_connection(mut conn: Connection, wal: bool) -> Result<Self, DbError> {
        conn.busy_timeout(Duration::from_secs(5))?;
        if wal {
            // In-memory databases stay in `memory` journal mode; ignore the result.
            let _: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// Inserts a task and returns its assigned id.
    pub fn insert_task(&self, task: &Task) -> Result<TaskId, DbError> {
        let options = serde_json::to_string(&task.options)?;
        let error = match &task.error {
            Some(err) => Some(serde_json::to_string(err)?),
            None => None,
        };
        self.conn.execute(
            "INSERT INTO downloads
                (url, title, engine, status, output_path, options, total_bytes, done_bytes, error, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                task.url,
                task.title,
                task.engine.as_db_str(),
                task.status.as_db_str(),
                task.output_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                options,
                progress_total_to_db(task.progress.total_bytes),
                progress_done_to_db(task.progress.done_bytes),
                error,
                task.created_at,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Saves every mutable field of a task.
    pub fn save_task(&self, task: &Task) -> Result<(), DbError> {
        let options = serde_json::to_string(&task.options)?;
        let error = match &task.error {
            Some(err) => Some(serde_json::to_string(err)?),
            None => None,
        };
        let changed = self.conn.execute(
            "UPDATE downloads SET
                url = ?1, title = ?2, engine = ?3, status = ?4, output_path = ?5,
                options = ?6, total_bytes = ?7, done_bytes = ?8, error = ?9, created_at = ?10
             WHERE id = ?11",
            params![
                task.url,
                task.title,
                task.engine.as_db_str(),
                task.status.as_db_str(),
                task.output_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                options,
                progress_total_to_db(task.progress.total_bytes),
                progress_done_to_db(task.progress.done_bytes),
                error,
                task.created_at,
                task.id,
            ],
        )?;
        if changed == 0 {
            return Err(DbError::NotFound(task.id));
        }
        Ok(())
    }

    /// Updates only the status column.
    pub fn update_status(&self, id: TaskId, status: Status) -> Result<(), DbError> {
        let changed = self.conn.execute(
            "UPDATE downloads SET status = ?1 WHERE id = ?2",
            params![status.as_db_str(), id],
        )?;
        if changed == 0 {
            return Err(DbError::NotFound(id));
        }
        Ok(())
    }

    /// Updates only the persisted byte counters.
    pub fn update_progress(&self, id: TaskId, progress: &Progress) -> Result<(), DbError> {
        let changed = self.conn.execute(
            "UPDATE downloads SET total_bytes = ?1, done_bytes = ?2 WHERE id = ?3",
            params![
                progress_total_to_db(progress.total_bytes),
                progress_done_to_db(progress.done_bytes),
                id
            ],
        )?;
        if changed == 0 {
            return Err(DbError::NotFound(id));
        }
        Ok(())
    }

    /// Deletes a task row. Returns `false` when the row did not exist.
    pub fn delete_task(&self, id: TaskId) -> Result<bool, DbError> {
        let changed = self
            .conn
            .execute("DELETE FROM downloads WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    /// Loads all tasks ordered by creation time.
    pub fn load_tasks(&self) -> Result<Vec<Task>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, url, title, engine, status, output_path, options,
                    total_bytes, done_bytes, error, created_at
             FROM downloads ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(StoredRow {
                id: row.get(0)?,
                url: row.get(1)?,
                title: row.get(2)?,
                engine: row.get(3)?,
                status: row.get(4)?,
                output_path: row.get(5)?,
                options: row.get(6)?,
                total_bytes: row.get(7)?,
                done_bytes: row.get(8)?,
                error: row.get(9)?,
                created_at: row.get(10)?,
            })
        })?;

        let mut tasks = Vec::new();
        for row in rows {
            let row = row?;
            match row.into_task() {
                Ok(task) => tasks.push(task),
                Err(err) => warn!("skipping invalid task row: {err}"),
            }
        }
        Ok(tasks)
    }

    /// Moves tasks interrupted by a previous run back to `Paused`.
    /// Returns the number of recovered tasks.
    pub fn recover_interrupted(&self) -> Result<usize, DbError> {
        let changed = self.conn.execute(
            "UPDATE downloads SET status = 'paused'
             WHERE status IN ('fetching', 'downloading', 'processing')",
            [],
        )?;
        Ok(changed)
    }

    /// Reads a single task, used by tests and diagnostics.
    pub fn get_task(&self, id: TaskId) -> Result<Option<Task>, DbError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, url, title, engine, status, output_path, options,
                        total_bytes, done_bytes, error, created_at
                 FROM downloads WHERE id = ?1",
                params![id],
                |row| {
                    Ok(StoredRow {
                        id: row.get(0)?,
                        url: row.get(1)?,
                        title: row.get(2)?,
                        engine: row.get(3)?,
                        status: row.get(4)?,
                        output_path: row.get(5)?,
                        options: row.get(6)?,
                        total_bytes: row.get(7)?,
                        done_bytes: row.get(8)?,
                        error: row.get(9)?,
                        created_at: row.get(10)?,
                    })
                },
            )
            .optional()?;
        match row {
            Some(row) => Ok(Some(row.into_task()?)),
            None => Ok(None),
        }
    }
}

struct StoredRow {
    id: TaskId,
    url: String,
    title: Option<String>,
    engine: String,
    status: String,
    output_path: Option<String>,
    options: Option<String>,
    total_bytes: Option<i64>,
    done_bytes: i64,
    error: Option<String>,
    created_at: i64,
}

impl StoredRow {
    fn into_task(self) -> Result<Task, DbError> {
        let engine =
            EngineKind::from_db_str(&self.engine).ok_or_else(|| DbError::InvalidValue {
                field: "engine",
                value: self.engine.clone(),
            })?;
        let status = Status::from_db_str(&self.status).ok_or_else(|| DbError::InvalidValue {
            field: "status",
            value: self.status.clone(),
        })?;
        let options = match self.options {
            Some(text) => serde_json::from_str::<Options>(&text).unwrap_or_else(|err| {
                warn!("ignoring invalid options JSON: {err}");
                Options::default()
            }),
            None => Options::default(),
        };
        let error = match self.error {
            Some(text) => match serde_json::from_str::<TaskError>(&text) {
                Ok(err) => Some(err),
                Err(err) => {
                    warn!("ignoring invalid error JSON: {err}");
                    None
                }
            },
            None => None,
        };
        let progress = Progress {
            done_bytes: self.done_bytes.max(0) as u64,
            total_bytes: self.total_bytes.map(|v| v.max(0) as u64),
            ..Default::default()
        };
        Ok(Task {
            id: self.id,
            url: self.url,
            title: self.title,
            engine,
            status,
            output_path: self.output_path.map(Into::into),
            options,
            progress,
            error,
            created_at: self.created_at,
        })
    }
}

fn progress_total_to_db(total: Option<u64>) -> Option<i64> {
    total.map(|v| v.min(i64::MAX as u64) as i64)
}

fn progress_done_to_db(done: u64) -> i64 {
    done.min(i64::MAX as u64) as i64
}

fn migrate(conn: &mut Connection) -> Result<(), DbError> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let target = MIGRATIONS.len() as i64;
    if current >= target {
        return Ok(());
    }
    let tx = conn.transaction()?;
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(current.max(0) as usize) {
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (index + 1) as i64)?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::state::{ErrorCode, TaskError};

    fn sample_task() -> Task {
        let mut task = Task::new_queued(
            "https://example.com/video".into(),
            EngineKind::Ytdlp,
            Options {
                quality: Some("1080p".into()),
                subtitles: true,
                ..Default::default()
            },
        );
        task.title = Some("Example video".into());
        task.progress = Progress {
            done_bytes: 120,
            total_bytes: Some(1000),
            ..Default::default()
        };
        task
    }

    #[test]
    fn schema_version_matches_migrations() {
        let db = Database::open_in_memory().expect("open db");
        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("read version");
        assert_eq!(version as usize, MIGRATIONS.len());

        let columns: Vec<String> = db
            .conn
            .prepare("PRAGMA table_info(downloads)")
            .expect("prepare")
            .query_map([], |row| row.get::<_, String>(1))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("collect");
        assert_eq!(
            columns,
            vec![
                "id",
                "url",
                "title",
                "engine",
                "status",
                "output_path",
                "options",
                "total_bytes",
                "done_bytes",
                "error",
                "created_at"
            ]
        );
    }

    #[test]
    fn insert_save_load_delete_roundtrip() {
        let db = Database::open_in_memory().expect("open db");
        let mut task = sample_task();
        let id = db.insert_task(&task).expect("insert");
        task.id = id;

        let loaded = db.load_tasks().expect("load");
        assert_eq!(loaded, vec![task.clone()]);

        task.status = Status::Downloading;
        task.title = Some("Renamed".into());
        task.output_path = Some("C:\\Downloads\\video.mp4".into());
        task.progress.done_bytes = 500;
        task.progress.total_bytes = Some(2000);
        db.save_task(&task).expect("save");

        let stored = db.get_task(id).expect("get").expect("some");
        assert_eq!(stored.status, Status::Downloading);
        assert_eq!(stored.title.as_deref(), Some("Renamed"));
        assert_eq!(
            stored.output_path.as_deref(),
            Some(std::path::Path::new("C:\\Downloads\\video.mp4"))
        );
        assert_eq!(stored.progress.done_bytes, 500);
        assert_eq!(stored.progress.total_bytes, Some(2000));
        assert!(stored.options.subtitles);

        assert!(db.delete_task(id).expect("delete"));
        assert!(!db.delete_task(id).expect("delete again"));
        assert!(db.load_tasks().expect("load").is_empty());
    }

    #[test]
    fn failed_task_error_roundtrip() {
        let db = Database::open_in_memory().expect("open db");
        let mut task = sample_task();
        task.status = Status::Failed;
        task.error = Some(TaskError::new(ErrorCode::SiteRefused, "HTTP 403"));
        let id = db.insert_task(&task).expect("insert");
        let stored = db.get_task(id).expect("get").expect("some");
        assert_eq!(stored.error, task.error);
        assert_eq!(stored.status, Status::Failed);
    }

    #[test]
    fn recover_interrupted_pauses_active_tasks_only() {
        let db = Database::open_in_memory().expect("open db");
        let mut ids = Vec::new();
        for status in [
            Status::Queued,
            Status::Fetching,
            Status::Downloading,
            Status::Processing,
            Status::Paused,
            Status::Completed,
            Status::Failed,
            Status::Cancelled,
        ] {
            let mut task = sample_task();
            task.status = status;
            ids.push((status, db.insert_task(&task).expect("insert")));
        }

        let recovered = db.recover_interrupted().expect("recover");
        assert_eq!(recovered, 3);

        for (status, id) in ids {
            let stored = db.get_task(id).expect("get").expect("some");
            let expected = match status {
                Status::Fetching | Status::Downloading | Status::Processing => Status::Paused,
                other => other,
            };
            assert_eq!(stored.status, expected, "status {status:?}");
        }
    }

    #[test]
    fn file_database_persists_across_connections() {
        let dir = std::env::temp_dir().join(format!("jalb-db-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("jalb.db");
        {
            let db = Database::open(&path).expect("open file db");
            let task = sample_task();
            db.insert_task(&task).expect("insert");
        }
        {
            let db = Database::open(&path).expect("reopen file db");
            let tasks = db.load_tasks().expect("load");
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].url, "https://example.com/video");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
