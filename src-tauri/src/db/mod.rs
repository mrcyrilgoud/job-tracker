use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use parking_lot::Mutex;
use rusqlite::Connection;

use crate::error::{AppError, AppResult};
use crate::jobs::csv_export::CsvExportCoordinator;

pub mod migrate;
pub mod paths;

pub use paths::{resolve_data_dir, DataPaths};

// Version 0 is the unversioned legacy schema. Bump this when adding schema
// or bootstrap work so existing databases run the complete migration again.
pub(crate) const SCHEMA_VERSION: i64 = 1;

pub(crate) fn schema_is_current(conn: &Connection) -> AppResult<bool> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(AppError::from(format!(
            "Database schema version {version} is newer than supported version {SCHEMA_VERSION}"
        )));
    }
    Ok(version == SCHEMA_VERSION)
}

/// Apply the standard SQLite settings and schema used by app database handles.
pub(crate) fn configure_app_connection(conn: &Connection) -> AppResult<()> {
    conn.pragma_update(None, "busy_timeout", 5000i32)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    if schema_is_current(conn)? {
        // Online backups use a standalone rollback-journal database. Restoring
        // one must still restore the app's WAL setting, without rerunning DDL.
        let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if mode != "wal" && conn.path().is_some_and(|path| !path.is_empty()) {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        return Ok(());
    }
    // Existing schemas have no version marker. Serialize their additive
    // migration across app/CLI processes, then recheck after taking the lock.
    let _lock = if let Some(path) = conn.path().filter(|path| !path.is_empty()) {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(format!("{path}.migration.lock"))?;
        fs2::FileExt::lock_exclusive(&file)?;
        Some(file)
    } else {
        None
    };
    if !schema_is_current(conn)? {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        migrate::migrate(conn)?;
    }
    Ok(())
}

/// Shared app state. The runner mutex is held across background-operation
/// awaits to provide in-process single-flight.
#[derive(Clone)]
pub struct AppState {
    pub paths: DataPaths,
    pub db: Arc<Mutex<Connection>>,
    pub runner_lock: Arc<tokio::sync::Mutex<()>>,
    pub csv_export: CsvExportCoordinator,
}

impl AppState {
    pub fn open(paths: DataPaths) -> AppResult<Self> {
        paths.ensure_dirs()?;
        let conn = Connection::open(&paths.db_path)
            .with_context(|| format!("open db {}", paths.db_path.display()))
            .map_err(AppError::from)?;
        configure_app_connection(&conn)?;
        let csv_export =
            CsvExportCoordinator::new(paths.db_path.clone(), paths.jobs_csv_path.clone());
        Ok(Self {
            paths,
            db: Arc::new(Mutex::new(conn)),
            runner_lock: Arc::new(tokio::sync::Mutex::new(())),
            csv_export,
        })
    }

    pub fn with_db<T>(&self, f: impl FnOnce(&Connection) -> AppResult<T>) -> AppResult<T> {
        let guard = self.db.lock();
        f(&guard)
    }

    pub fn with_db_tx<T>(&self, f: impl FnOnce(&Connection) -> AppResult<T>) -> AppResult<T> {
        let guard = self.db.lock();
        guard.execute_batch("BEGIN IMMEDIATE")?;
        match f(&guard) {
            Ok(value) => {
                guard.execute_batch("COMMIT")?;
                Ok(value)
            }
            Err(err) => {
                let _ = guard.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }
}

/// WAL-safe copy of a SQLite database (+ wal/shm) into `dest_dir`.
pub fn migrate_legacy_data(legacy_dir: &Path, dest: &DataPaths) -> AppResult<bool> {
    let legacy_db = legacy_dir.join("job-tracker.db");
    if !legacy_db.exists() {
        return Ok(false);
    }
    if dest.db_path.exists() {
        return Ok(false);
    }

    dest.ensure_dirs()?;

    // Checkpoint if we can open the legacy DB exclusively enough.
    if let Ok(conn) = Connection::open(&legacy_db) {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        drop(conn);
    }

    copy_if_exists(&legacy_db, &dest.db_path)?;
    copy_if_exists(
        &legacy_dir.join("job-tracker.db-wal"),
        &PathBuf::from(format!("{}-wal", dest.db_path.display())),
    )?;
    copy_if_exists(
        &legacy_dir.join("job-tracker.db-shm"),
        &PathBuf::from(format!("{}-shm", dest.db_path.display())),
    )?;

    let legacy_docs = legacy_dir.join("documents");
    if legacy_docs.is_dir() {
        copy_dir_recursive(&legacy_docs, &dest.documents_dir)?;
    }

    for name in ["jobs.csv", "jobs.csv.sync.json"] {
        let src = legacy_dir.join(name);
        let dst = dest.data_dir.join(name);
        copy_if_exists(&src, &dst)?;
    }

    Ok(true)
}

fn copy_if_exists(src: &Path, dst: &Path) -> AppResult<()> {
    if src.exists() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dst)
            .with_context(|| format!("copy {} -> {}", src.display(), dst.display()))
            .map_err(AppError::from)?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> AppResult<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
