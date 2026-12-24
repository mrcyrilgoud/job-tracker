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
//
// Version 2 adds `watch_prune_tombstones` and `jobs.watch_prune_edit_tracked`.
// Version 3 adds composite cursor and careers-page indexes.
// Restart the desktop app and replace any active runner still using the old
// binary before the first destructive watch prune, so older sync code cannot
// bypass tombstones.
pub(crate) const SCHEMA_VERSION: i64 = 3;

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
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rusqlite::Connection;

    use super::*;

    fn user_version(conn: &Connection) -> i64 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn table_names(conn: &Connection) -> BTreeSet<String> {
        conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<BTreeSet<_>, _>>()
            .unwrap()
    }

    /// id, title, canonical URL, status, notes, watch disposition.
    fn job_rows(
        conn: &Connection,
    ) -> Vec<(
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
    )> {
        conn.prepare(
            "SELECT id, title, canonical_url, status, notes, watch_disposition
             FROM jobs ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>, _>>()
        .unwrap()
    }

    fn assert_schema_version_2(conn: &Connection) {
        assert_eq!(user_version(conn), SCHEMA_VERSION);
        assert_eq!(SCHEMA_VERSION, 3);
        assert_eq!(
            count(
                conn,
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'watch_prune_tombstones'",
            ),
            1
        );
        let index_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'index' AND name = 'watch_prune_tombstones_source_ext_idx'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(index_sql.contains("source_external_id"), "{index_sql}");
        assert!(
            index_sql.contains("(source, source_external_id)"),
            "{index_sql}"
        );
        let (notnull, default_value): (i64, String) = conn
            .query_row(
                "SELECT \"notnull\", dflt_value
                 FROM pragma_table_info('jobs')
                 WHERE name = 'watch_prune_edit_tracked'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(notnull, 1);
        assert_eq!(default_value, "0");
        assert_eq!(
            count(
                conn,
                "SELECT COUNT(*) FROM pragma_table_info('jobs')
                 WHERE name = 'watch_prune_edit_tracked'",
            ),
            1
        );
    }

    /// A file whose schema and `user_version` match the version-1 binary.
    ///
    /// Built from the canonical schema, then the version-2 objects are removed
    /// and the version is stamped back to 1. Callers must open it with
    /// [`AppState::open`], not `migrate` directly.
    fn write_version_1_fixture(
        paths: &DataPaths,
    ) -> (
        BTreeSet<String>,
        Vec<(
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
        )>,
        (i64, i64, i64, i64),
    ) {
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();
        conn.execute_batch(
            r#"
            INSERT INTO companies (id, name, created_at, updated_at)
            VALUES ('co-keep', 'Kept Co', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            INSERT INTO jobs (
              id, company_id, title, url, canonical_url, status, posting_state, source,
              notes, watch_disposition, is_new_from_watch, missing_from_sync_count,
              created_at, updated_at
            ) VALUES
              ('job-manual', 'co-keep', 'Manual Role', 'https://example.test/manual',
               'https://example.test/manual', 'wishlist', 'unknown', 'manual',
               'keep this note', NULL, 0, 0, '2026-01-02T00:00:00Z', '2026-01-03T00:00:00Z'),
              ('job-watch', 'co-keep', 'Watch Role', 'https://example.test/watch',
               'https://example.test/watch', 'applied', 'active', 'greenhouse',
               NULL, 'saved', 0, 0, '2026-01-04T00:00:00Z', '2026-01-05T00:00:00Z');
            INSERT INTO job_events (id, job_id, type, note, occurred_at)
            VALUES ('ev-keep', 'job-manual', 'note', 'kept event', '2026-01-06T00:00:00Z');
            "#,
        )
        .unwrap();
        conn.execute_batch(
            "DROP TABLE watch_prune_tombstones;
             ALTER TABLE jobs DROP COLUMN watch_prune_edit_tracked;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();

        assert_eq!(user_version(&conn), 1);
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'watch_prune_tombstones'",
            ),
            0
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM pragma_table_info('jobs')
                 WHERE name = 'watch_prune_edit_tracked'",
            ),
            0
        );
        let tables = table_names(&conn);
        let jobs = job_rows(&conn);
        let counts = (
            count(&conn, "SELECT COUNT(*) FROM companies"),
            count(&conn, "SELECT COUNT(*) FROM jobs"),
            count(&conn, "SELECT COUNT(*) FROM job_events"),
            count(&conn, "SELECT COUNT(*) FROM app_settings"),
        );
        assert_eq!(counts.0, 1);
        assert_eq!(counts.1, 2);
        assert_eq!(counts.2, 1);
        drop(conn);
        (tables, jobs, counts)
    }

    fn assert_rows_preserved(
        conn: &Connection,
        tables_before: &BTreeSet<String>,
        jobs_before: &[(
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
        )],
        counts_before: (i64, i64, i64, i64),
    ) {
        let mut tables_after = table_names(conn);
        assert!(tables_after.remove("watch_prune_tombstones"));
        assert_eq!(&tables_after, tables_before);
        assert_eq!(job_rows(conn), jobs_before);
        assert_eq!(
            (
                count(conn, "SELECT COUNT(*) FROM companies"),
                count(conn, "SELECT COUNT(*) FROM jobs"),
                count(conn, "SELECT COUNT(*) FROM job_events"),
                count(conn, "SELECT COUNT(*) FROM app_settings"),
            ),
            counts_before
        );
        assert_eq!(
            count(
                conn,
                "SELECT COUNT(*) FROM companies WHERE name = 'Kept Co'"
            ),
            1
        );
        let tracked: Vec<i64> = conn
            .prepare("SELECT watch_prune_edit_tracked FROM jobs ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(tracked, vec![0, 0]);
        assert_eq!(
            count(conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
            0
        );
    }

    #[test]
    fn version_1_file_upgrades_through_app_open_and_reopen_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(dir.path().to_path_buf());
        let (tables_before, jobs_before, counts_before) = write_version_1_fixture(&paths);

        let state = AppState::open(paths.clone()).expect("version-1 database should upgrade");
        state
            .with_db(|conn| {
                assert_schema_version_2(conn);
                assert_rows_preserved(conn, &tables_before, &jobs_before, counts_before);
                Ok(())
            })
            .unwrap();
        drop(state);

        let reopened = AppState::open(paths).expect("reopen of version 2 should succeed");
        reopened
            .with_db(|conn| {
                assert_schema_version_2(conn);
                assert_rows_preserved(conn, &tables_before, &jobs_before, counts_before);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn fresh_app_open_initializes_schema_version_2() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(dir.path().to_path_buf());
        assert!(!paths.db_path.exists());

        let state = AppState::open(paths).expect("fresh database should initialize");
        state
            .with_db(|conn| {
                assert_schema_version_2(conn);
                assert_eq!(count(conn, "SELECT COUNT(*) FROM jobs"), 0);
                assert_eq!(
                    count(conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
                    0
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn newer_schema_version_is_rejected_by_app_open() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(dir.path().to_path_buf());
        drop(AppState::open(paths.clone()).unwrap());

        let conn = Connection::open(&paths.db_path).unwrap();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at)
             VALUES ('co-new', 'Future Co', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (
               id, company_id, title, url, canonical_url, status, posting_state, source,
               created_at, updated_at
             ) VALUES (
               'job-new', 'co-new', 'Future Role', 'https://example.test/future',
               'https://example.test/future', 'wishlist', 'unknown', 'manual',
               '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'
             )",
            [],
        )
        .unwrap();
        let newer = SCHEMA_VERSION + 1;
        conn.pragma_update(None, "user_version", newer).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        drop(conn);

        let error = match AppState::open(paths.clone()) {
            Ok(_) => panic!("newer schema must be rejected"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(
            message.contains("newer"),
            "rejection should keep the existing newer-schema error, got {message}"
        );
        assert!(message.contains(&newer.to_string()), "{message}");

        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(user_version(&conn), newer);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM jobs"), 1);
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM companies WHERE name = 'Future Co'"
            ),
            1
        );
    }
}
