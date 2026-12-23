use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

pub const PAGE_SIZE: usize = 150;
pub const START_PAGES: &[(&str, &str)] = &[
    ("controls", "Controls"),
    ("clean", "Clean"),
    ("apps", "Apps"),
    ("optimize", "Optimize"),
    ("analyze", "Analyze"),
    ("status", "Status"),
    ("network", "Network"),
    ("storage", "Storage"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preferences {
    pub start_page: String,
    pub keep_days: u32,
    pub scans: bool,
    pub operations: bool,
    pub run_in_background: bool,
    pub start_minimized: bool,
    /// Space explorer view settings (`view=map;color=age;…`), opaque to Local Storage.
    pub space_explorer: String,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            start_page: "controls".into(),
            keep_days: 90,
            scans: true,
            operations: true,
            run_in_background: true,
            start_minimized: false,
            space_explorer: String::new(),
        }
    }
}

impl Preferences {
    /// Defaults for the Storage recording form. Background and Space explorer settings are edited elsewhere.
    pub fn restore_recording_defaults(&self) -> Self {
        Self {
            run_in_background: self.run_in_background,
            start_minimized: self.start_minimized,
            space_explorer: self.space_explorer.clone(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Scan = 1,
    Operation = 2,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Scan => "Scan history",
            Self::Operation => "Operation logs",
        }
    }
}

pub struct Entry {
    pub date: String,
    pub title: String,
    pub path: Option<PathBuf>,
    pub detail: String,
}

pub struct Snapshot {
    pub kind: Kind,
    pub preferences: Preferences,
    pub scans: usize,
    pub operations: usize,
    pub bytes: u64,
    pub entries: Vec<Entry>,
    pub matches: usize,
    pub notice: Option<String>,
}

#[derive(Clone)]
pub struct Query {
    pub kind: Kind,
    pub search: String,
    pub page: usize,
}

pub enum Change {
    Read,
    Save(Preferences),
    Clear { scans: bool, operations: bool },
    Compact,
}

type Reply = Result<Snapshot, String>;

enum Command {
    Shutdown,
    Record(Kind, String, Option<PathBuf>, String),
    SavePreferences(Preferences, Sender<Result<Preferences, String>>),
    Request(Query, Change, Sender<Reply>),
}

#[derive(Clone)]
pub struct LocalStorage {
    worker: Arc<Worker>,
    path: PathBuf,
    record_error: Arc<Mutex<Option<String>>>,
}

struct Worker {
    sender: Sender<Command>,
    task: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.sender.send(Command::Shutdown);
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

impl LocalStorage {
    pub fn open() -> Result<(Self, Preferences)> {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .context("Windows Local AppData is unavailable")?;
        anyhow::ensure!(
            crate::cleaner::is_plain_path(&base),
            "Local AppData redirects to another location"
        );
        let directory = base.join("LuminaPro");
        std::fs::create_dir_all(&directory).context("Create the Lumina data folder")?;
        anyhow::ensure!(
            crate::cleaner::is_plain_path(&directory),
            "Lumina data folder redirects to another location"
        );
        let path = directory.join("local-storage.sqlite3");
        for name in [
            "local-storage.sqlite3",
            "local-storage.sqlite3-journal",
            "local-storage.sqlite3-wal",
            "local-storage.sqlite3-shm",
        ] {
            let candidate = directory.join(name);
            if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
                anyhow::ensure!(
                    meta.is_file() && crate::cleaner::is_plain_path(&candidate),
                    "Local database path is not a regular file"
                );
            }
        }
        let mut db = Database::open(&path)?;
        let preferences = db.preferences()?;
        let (sender, receiver) = mpsc::channel();
        let record_error = Arc::new(Mutex::new(None));
        let worker_error = Arc::clone(&record_error);
        let task = std::thread::Builder::new()
            .name("lumina-local-storage".into())
            .spawn(move || {
                // Defer startup retention pruning off the UI thread for faster app launch.
                let _ = db.prune();
                while let Ok(command) = receiver.recv() {
                    match command {
                        Command::Shutdown => break,
                        Command::Record(kind, title, path, detail) => {
                            if let Err(error) = db.record(kind, &title, path.as_deref(), &detail) {
                                *worker_error.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(error.to_string());
                            }
                        }
                        Command::SavePreferences(prefs, reply) => {
                            let _ = reply.send(
                                db.save_preferences(prefs).map_err(|e| e.to_string()),
                            );
                        }
                        Command::Request(query, change, reply) => {
                            let _ =
                                reply.send(db.request(&query, change).map_err(|e| e.to_string()));
                        }
                    }
                }
            })?;
        Ok((
            Self {
                worker: Arc::new(Worker {
                    sender,
                    task: Some(task),
                }),
                path,
                record_error,
            },
            preferences,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn take_record_error(&self) -> Option<String> {
        self.record_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub fn request(&self, query: Query, change: Change) -> Receiver<Reply> {
        let (tx, rx) = mpsc::channel();
        let _ = self.worker.sender.send(Command::Request(query, change, tx));
        rx
    }

    /// Saves user preferences directly on the background SQLite thread without requiring a `Query`.
    pub fn save_preferences(&self, preferences: Preferences) -> Receiver<Result<Preferences, String>> {
        let (tx, rx) = mpsc::channel();
        let _ = self
            .worker
            .sender
            .send(Command::SavePreferences(preferences, tx));
        rx
    }

    pub fn record(
        &self,
        kind: Kind,
        title: impl Into<String>,
        path: Option<&Path>,
        detail: impl Into<String>,
    ) {
        let _ = self.worker.sender.send(Command::Record(
            kind,
            title.into(),
            path.map(Path::to_path_buf),
            detail.into(),
        ));
    }
}

struct Database {
    conn: Connection,
    path: PathBuf,
}

impl Database {
    fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path).context("Open the Lumina SQLite database")?;
        conn.busy_timeout(Duration::from_millis(3000))?;
        let _ = conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        });
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        conn.pragma_update(None, "secure_delete", true)?;
        let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        anyhow::ensure!(
            version <= 1,
            "Local Storage was created by a newer version of Lumina"
        );
        if version == 0 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS preferences (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    start_page TEXT NOT NULL,
                    keep_days INTEGER NOT NULL,
                    scans INTEGER NOT NULL,
                    operations INTEGER NOT NULL,
                    run_in_background INTEGER NOT NULL DEFAULT 1,
                    start_minimized INTEGER NOT NULL DEFAULT 0
                );
                INSERT OR IGNORE INTO preferences VALUES (1, 'controls', 90, 1, 1, 1, 0);
                CREATE TABLE IF NOT EXISTS activity (
                    id INTEGER PRIMARY KEY,
                    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
                    created INTEGER NOT NULL DEFAULT (unixepoch()),
                    title TEXT NOT NULL,
                    path TEXT,
                    detail TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS activity_kind_id ON activity(kind, id DESC);
                PRAGMA user_version = 1;",
            )?;
            tx.commit()?;
        }
        // Additive column migrations for existing v1 databases (100% backward-compatible).
        let has_bg: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('preferences') WHERE name = 'run_in_background')",
            [],
            |row| row.get(0),
        )?;
        if !has_bg {
            conn.execute_batch(
                "ALTER TABLE preferences ADD COLUMN run_in_background INTEGER NOT NULL DEFAULT 1;",
            )?;
        }
        let has_min: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('preferences') WHERE name = 'start_minimized')",
            [],
            |row| row.get(0),
        )?;
        if !has_min {
            conn.execute_batch(
                "ALTER TABLE preferences ADD COLUMN start_minimized INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        let has_space: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('preferences') WHERE name = 'space_explorer')",
            [],
            |row| row.get(0),
        )?;
        if !has_space {
            conn.execute_batch(
                "ALTER TABLE preferences ADD COLUMN space_explorer TEXT NOT NULL DEFAULT '';",
            )?;
        }
        conn.execute(
            "INSERT OR IGNORE INTO preferences (
                id, start_page, keep_days, scans, operations,
                run_in_background, start_minimized, space_explorer
             ) VALUES (1, 'controls', 90, 1, 1, 1, 0, '')",
            [],
        )?;
        Ok(Self {
            conn,
            path: path.to_owned(),
        })
    }

    fn preferences(&self) -> rusqlite::Result<Preferences> {
        self.conn.query_row(
            "SELECT start_page, keep_days, scans, operations, run_in_background, start_minimized,
                    space_explorer
             FROM preferences WHERE id = 1",
            [],
            |row| {
                Ok(Preferences {
                    start_page: row.get(0)?,
                    keep_days: row.get(1)?,
                    scans: row.get(2)?,
                    operations: row.get(3)?,
                    run_in_background: row.get(4)?,
                    start_minimized: row.get(5)?,
                    space_explorer: row.get(6)?,
                })
            },
        )
    }

    fn save_preferences(&mut self, value: Preferences) -> Result<Preferences> {
        anyhow::ensure!(
            START_PAGES
                .iter()
                .any(|(page, _)| *page == value.start_page),
            "Invalid opening page"
        );
        anyhow::ensure!(
            [30, 90, 365].contains(&value.keep_days),
            "Invalid retention period"
        );
        anyhow::ensure!(
            value.space_explorer.len() <= 256
                && value
                    .space_explorer
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"=;_-".contains(&b)),
            "Invalid Space explorer settings"
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE preferences
             SET start_page = ?1, keep_days = ?2, scans = ?3, operations = ?4,
                 run_in_background = ?5, start_minimized = ?6, space_explorer = ?7
             WHERE id = 1",
            params![
                value.start_page,
                value.keep_days,
                value.scans,
                value.operations,
                value.run_in_background,
                value.start_minimized,
                value.space_explorer
            ],
        )?;
        prune_rows(&tx)?;
        tx.commit()?;
        Ok(self.preferences()?)
    }

    fn prune(&mut self) -> rusqlite::Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        prune_rows(&tx)?;
        tx.commit()
    }

    fn record(
        &mut self,
        kind: Kind,
        title: &str,
        path: Option<&Path>,
        detail: &str,
    ) -> rusqlite::Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let path = path.map(|p| p.to_string_lossy());
        let inserted = tx.execute(
            "INSERT INTO activity(kind, title, path, detail)
             SELECT ?1, ?2, ?3, ?4 FROM preferences
             WHERE CASE ?1 WHEN 1 THEN scans ELSE operations END",
            params![kind as u8, title, path.as_deref(), detail],
        )?;
        if inserted != 0 {
            prune_rows(&tx)?;
        }
        tx.commit()
    }

    fn request(&mut self, query: &Query, change: Change) -> Result<Snapshot> {
        let notice = match change {
            Change::Read => {
                self.prune()?;
                None
            }
            Change::Save(value) => {
                self.save_preferences(value)?;
                Some("Preferences saved.".into())
            }
            Change::Clear { scans, operations } => {
                let tx = self
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                let removed = tx.execute(
                    "DELETE FROM activity WHERE (kind = 1 AND ?1) OR (kind = 2 AND ?2)",
                    params![scans, operations],
                )?;
                tx.commit()?;
                Some(format!(
                    "{removed} records cleared. Compact SQLite to reclaim unused database space."
                ))
            }
            Change::Compact => {
                self.conn.execute_batch("VACUUM")?;
                Some("SQLite database compacted.".into())
            }
        };
        let kind = query.kind as u8;
        let search = query.search.trim();
        let tx = self.conn.transaction()?;
        let (matches, entries) = if search.is_empty() {
            let matches: i64 = tx.query_row(
                "SELECT count(*) FROM activity WHERE kind = ?1",
                params![kind],
                |row| row.get(0),
            )?;
            let entries = {
                let mut stmt = tx.prepare_cached(
                    "SELECT datetime(created, 'unixepoch', 'localtime'), title, path, detail FROM activity
                     WHERE kind = ?1 ORDER BY id DESC LIMIT ?2 OFFSET ?3",
                )?;
                let rows = stmt.query_map(
                    params![
                        kind,
                        PAGE_SIZE as i64,
                        query.page.saturating_mul(PAGE_SIZE) as i64
                    ],
                    |row| {
                        Ok(Entry {
                            date: row.get(0)?,
                            title: row.get(1)?,
                            path: row.get::<_, Option<String>>(2)?.map(PathBuf::from),
                            detail: row.get(3)?,
                        })
                    },
                )?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            (matches, entries)
        } else {
            let predicate = "kind = ?1 AND instr(lower(title || ' ' || ifnull(path, '') || ' ' || detail), lower(?2)) > 0";
            let matches: i64 = tx.query_row(
                &format!("SELECT count(*) FROM activity WHERE {predicate}"),
                params![kind, search],
                |row| row.get(0),
            )?;
            let entries = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT datetime(created, 'unixepoch', 'localtime'), title, path, detail FROM activity
                     WHERE {predicate} ORDER BY id DESC LIMIT ?3 OFFSET ?4",
                ))?;
                let rows = stmt.query_map(
                    params![
                        kind,
                        search,
                        PAGE_SIZE as i64,
                        query.page.saturating_mul(PAGE_SIZE) as i64
                    ],
                    |row| {
                        Ok(Entry {
                            date: row.get(0)?,
                            title: row.get(1)?,
                            path: row.get::<_, Option<String>>(2)?.map(PathBuf::from),
                            detail: row.get(3)?,
                        })
                    },
                )?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            (matches, entries)
        };
        let (scans, operations): (i64, i64) = tx.query_row(
            "SELECT count(CASE WHEN kind = 1 THEN 1 END), count(CASE WHEN kind = 2 THEN 1 END) FROM activity",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        tx.commit()?;
        Ok(Snapshot {
            kind: query.kind,
            preferences: self.preferences()?,
            scans: scans.max(0) as usize,
            operations: operations.max(0) as usize,
            bytes: std::fs::metadata(&self.path).map_or(0, |m| m.len()),
            entries,
            matches: matches.max(0) as usize,
            notice,
        })
    }
}

fn prune_rows(tx: &Connection) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM activity WHERE created < unixepoch() - (SELECT keep_days * 86400 FROM preferences WHERE id = 1)",
        [],
    )?;
    for kind in [Kind::Scan, Kind::Operation] {
        let cutoff: Option<i64> = tx
            .query_row(
                "SELECT id FROM activity WHERE kind = ?1 ORDER BY id DESC LIMIT 1 OFFSET 1999",
                [kind as u8],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(cutoff) = cutoff {
            tx.execute(
                "DELETE FROM activity WHERE kind = ?1 AND id < ?2",
                params![kind as u8, cutoff],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_recording_defaults_keeps_background_and_space_explorer() {
        let current = Preferences {
            start_page: "analyze".into(),
            keep_days: 30,
            scans: false,
            operations: false,
            run_in_background: false,
            start_minimized: true,
            space_explorer: "view=rings;color=age".into(),
        };
        let restored = current.restore_recording_defaults();
        assert_eq!(restored.start_page, "controls");
        assert_eq!(restored.keep_days, 90);
        assert!(restored.scans && restored.operations);
        assert!(!restored.run_in_background);
        assert!(restored.start_minimized);
        assert_eq!(restored.space_explorer, current.space_explorer);
    }

    #[test]
    fn preferences_history_clear_and_compaction_are_independent() {
        let mut db = Database::open(Path::new(":memory:")).unwrap();
        let query = Query {
            kind: Kind::Operation,
            search: "CARGO".into(),
            page: 0,
        };
        db.record(Kind::Scan, "Analyze", None, "10 files").unwrap();
        db.record(Kind::Operation, "Cleanup", None, "Cargo cache")
            .unwrap();
        let prefs = Preferences {
            start_page: "storage".into(),
            scans: false,
            keep_days: 30,
            ..Preferences::default()
        };
        let saved = db.request(&query, Change::Save(prefs.clone())).unwrap();
        assert_eq!(saved.preferences, prefs);
        assert_eq!(saved.matches, 1);
        db.record(Kind::Scan, "Hidden scan", None, "").unwrap();
        db.conn
            .execute("UPDATE activity SET created = 0 WHERE kind = 2", [])
            .unwrap();
        db.prune().unwrap();
        let state = db
            .request(
                &query,
                Change::Clear {
                    scans: false,
                    operations: true,
                },
            )
            .unwrap();
        assert_eq!((state.scans, state.operations), (1, 0));
        let state = db
            .request(
                &query,
                Change::Clear {
                    scans: true,
                    operations: false,
                },
            )
            .unwrap();
        assert_eq!((state.scans, state.operations), (0, 0));
        let state = db.request(&query, Change::Compact).unwrap();
        assert_eq!(state.preferences, prefs);
        let bad = Preferences {
            space_explorer: "view=map'; DROP TABLE activity; --".into(),
            ..prefs.clone()
        };
        assert!(db.save_preferences(bad).is_err());
    }

    #[test]
    fn legacy_v1_database_migrates_background_preferences_with_safe_defaults() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!(
            "lumina-local-storage-migrate-{}-{stamp}.sqlite3",
            std::process::id()
        ));
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE preferences (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    start_page TEXT NOT NULL,
                    keep_days INTEGER NOT NULL,
                    scans INTEGER NOT NULL,
                    operations INTEGER NOT NULL
                );
                INSERT INTO preferences VALUES (1, 'status', 365, 1, 0);
                CREATE TABLE activity (
                    id INTEGER PRIMARY KEY,
                    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
                    created INTEGER NOT NULL DEFAULT (unixepoch()),
                    title TEXT NOT NULL,
                    path TEXT,
                    detail TEXT NOT NULL
                );
                PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let mut db = Database::open(&db_path).unwrap();
        let loaded = db.preferences().unwrap();
        assert_eq!(loaded.start_page, "status");
        assert_eq!(loaded.keep_days, 365);
        assert!(loaded.scans);
        assert!(!loaded.operations);
        assert!(loaded.run_in_background);
        assert!(!loaded.start_minimized);

        assert_eq!(
            loaded.space_explorer, "",
            "older databases get the default view"
        );

        let updated = Preferences {
            run_in_background: false,
            start_minimized: true,
            space_explorer: "view=rings;color=age;size=disk;tree=0;open=1".into(),
            ..loaded
        };
        let saved = db.save_preferences(updated.clone()).unwrap();
        assert_eq!(saved, updated);
        drop(db);

        let reopened = Database::open(&db_path).unwrap();
        let busy_ms: i64 = reopened
            .conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(busy_ms, 3000);
        let journal_mode: String = reopened
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert!(journal_mode.eq_ignore_ascii_case("wal"));
        assert_eq!(reopened.preferences().unwrap(), updated);
        drop(reopened);

        for suffix in ["", "-wal", "-shm"] {
            let candidate = PathBuf::from(format!("{}{suffix}", db_path.display()));
            let _ = std::fs::remove_file(candidate);
        }
    }

    #[test]
    fn database_open_heals_missing_preferences_singleton_row() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!(
            "lumina-local-storage-heal-{}-{stamp}.sqlite3",
            std::process::id()
        ));
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE preferences (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    start_page TEXT NOT NULL,
                    keep_days INTEGER NOT NULL,
                    scans INTEGER NOT NULL,
                    operations INTEGER NOT NULL,
                    run_in_background INTEGER NOT NULL DEFAULT 1,
                    start_minimized INTEGER NOT NULL DEFAULT 0,
                    space_explorer TEXT NOT NULL DEFAULT ''
                );
                CREATE TABLE activity (
                    id INTEGER PRIMARY KEY,
                    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
                    created INTEGER NOT NULL DEFAULT (unixepoch()),
                    title TEXT NOT NULL,
                    path TEXT,
                    detail TEXT NOT NULL
                );
                PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let db = Database::open(&db_path).unwrap();
        assert_eq!(db.preferences().unwrap(), Preferences::default());
        drop(db);
        for suffix in ["", "-wal", "-shm"] {
            let candidate = PathBuf::from(format!("{}{suffix}", db_path.display()));
            let _ = std::fs::remove_file(candidate);
        }
    }
}
