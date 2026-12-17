//! Time-based history retention (`jt maintenance prune` and the automatic
//! once-a-day pass after background runs).
//!
//! Automatic VACUUM is decided separately from that 24-hour prune gate.
//! LaunchAgent and CLI runs evaluate it on every automatic pass, including
//! when pruning is skipped. It still waits 7 days after the last successful
//! history-maintenance VACUUM and still requires 16 MiB of free pages.
//! Desktop runs never VACUUM automatically. A manual `jt maintenance prune`
//! without `--no-vacuum` still VACUUMs every time.
//!
//! Only history tables are touched: `runs` + `run_postings`,
//! `careers_page_snapshots`, and `posting_check_evidence`. Jobs, job events
//! (status history), companies, watches, reviews, documents and settings are
//! never deleted. The newest row per entity is always kept so current state and
//! diffing keep working:
//!
//! - **runs** — only terminal runs are pruned. The newest `keep_runs` terminal
//!   runs are kept, and so is the newest terminal run regardless of age. Older
//!   runs (beyond `keep_runs`, or older than the cutoff) are deleted with their
//!   `run_postings`; `source_run_id` references to pruned runs are cleared.
//! - **careers_page_snapshots** — the newest snapshot per company is kept (the
//!   careers check diffs against it); older snapshots past the cutoff go.
//! - **posting_check_evidence** — per job, the newest row and the newest
//!   conclusive (authoritative, non-`unknown`) row are kept; other rows older
//!   than the cutoff go.
//!
//! `runs::store::prune_history` (count-based, runs after every run) keeps
//! doing its own work; this pass adds the age cutoff and the snapshot table it
//! does not cover.

use std::path::Path;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::error::{map_sqlite, AppError, AppResult};

pub const DEFAULT_KEEP_DAYS: u32 = 30;
/// Same cap the per-run retention already uses.
pub const DEFAULT_KEEP_RUNS: usize = crate::runs::store::DEFAULT_KEEP_RUNS;

/// `app_settings` key holding the RFC 3339 time of the last prune.
pub const LAST_PRUNE_KEY: &str = "maintenance_last_prune_at";
/// `app_settings` key holding the RFC 3339 time of the last automatic VACUUM.
pub const LAST_VACUUM_KEY: &str = "maintenance_last_vacuum_at";
/// The automatic pass runs at most once per this many hours.
pub const AUTO_PRUNE_INTERVAL_HOURS: i64 = 24;
/// The automatic pass VACUUMs at most once per this many days...
pub const AUTO_VACUUM_INTERVAL_DAYS: i64 = 7;
/// ...and only when at least this much space is reclaimable (free pages).
pub const AUTO_VACUUM_MIN_FREE_BYTES: u64 = 16 * 1024 * 1024;

const TERMINAL_RUN_STATUSES: &str = crate::runs::store::TERMINAL_RUN_STATUSES;

#[derive(Debug, Clone)]
pub struct PrunePolicy {
    pub keep_days: u32,
    pub keep_runs: usize,
    pub now: DateTime<Utc>,
}

impl PrunePolicy {
    pub fn new(keep_days: u32, keep_runs: usize, now: DateTime<Utc>) -> Self {
        Self {
            keep_days,
            keep_runs: keep_runs.max(1),
            now,
        }
    }

    pub fn cutoff(&self) -> String {
        (self.now - Duration::days(i64::from(self.keep_days)))
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    }
}

/// Rows deleted (or, for a dry run, that would be deleted) per table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneCounts {
    pub runs: usize,
    pub run_postings: usize,
    pub careers_page_snapshots: usize,
    pub posting_check_evidence: usize,
}

impl PruneCounts {
    pub fn total(&self) -> usize {
        self.runs + self.run_postings + self.careers_page_snapshots + self.posting_check_evidence
    }
}

/// On-disk footprint of the database.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbFootprint {
    pub db_bytes: u64,
    pub wal_bytes: u64,
    /// Free pages inside the file: reclaimable by VACUUM, reused otherwise.
    pub freelist_bytes: u64,
}

pub fn footprint(conn: &Connection) -> AppResult<DbFootprint> {
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .map_err(map_sqlite)?;
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .map_err(map_sqlite)?;
    let free: i64 = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .map_err(map_sqlite)?;
    let freelist_bytes = (free.max(0) as u64) * (page_size.max(0) as u64);
    let (db_bytes, wal_bytes) = match conn.path().filter(|p| !p.is_empty()) {
        Some(path) => (file_len(Path::new(path)), file_len(&wal_path(path))),
        None => ((page_count.max(0) as u64) * (page_size.max(0) as u64), 0),
    };
    Ok(DbFootprint {
        db_bytes,
        wal_bytes,
        freelist_bytes,
    })
}

fn wal_path(path: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("{path}-wal"))
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Delete (or, with `dry_run`, count and roll back) history older than the
/// policy allows. One transaction. A dry run performs the same deletes inside
/// the transaction and rolls it back, so its counts are exactly what a real run
/// would delete and nothing is written.
pub fn prune_history(
    conn: &Connection,
    policy: &PrunePolicy,
    dry_run: bool,
) -> AppResult<PruneCounts> {
    conn.execute_batch("BEGIN IMMEDIATE").map_err(map_sqlite)?;
    match prune_in_transaction(conn, policy) {
        Ok(counts) => {
            let finish = if dry_run { "ROLLBACK" } else { "COMMIT" };
            if let Err(err) = conn.execute_batch(finish) {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(map_sqlite(err));
            }
            Ok(counts)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(err)
        }
    }
}

fn prune_in_transaction(conn: &Connection, policy: &PrunePolicy) -> AppResult<PruneCounts> {
    let cutoff = policy.cutoff();
    let keep_runs = i64::try_from(policy.keep_runs.max(1)).unwrap_or(i64::MAX);
    let mut counts = PruneCounts::default();

    let pruned_runs: Vec<String> = {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id FROM (
                   SELECT id,
                          COALESCE(finished_at, started_at) AS ts,
                          ROW_NUMBER() OVER (
                            ORDER BY COALESCE(finished_at, started_at) DESC,
                                     started_at DESC, rowid DESC) AS rn
                   FROM runs WHERE status IN {TERMINAL_RUN_STATUSES}
                 )
                 WHERE rn > ?1 OR (rn > 1 AND julianday(ts) < julianday(?2))"
            ))
            .map_err(map_sqlite)?;
        let rows = stmt
            .query_map(params![keep_runs, cutoff], |r| r.get(0))
            .map_err(map_sqlite)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(map_sqlite)?;
        rows
    };
    for id in &pruned_runs {
        conn.execute(
            "UPDATE runs SET source_run_id = NULL WHERE source_run_id = ?1",
            params![id],
        )
        .map_err(map_sqlite)?;
    }
    for id in &pruned_runs {
        counts.run_postings += conn
            .execute("DELETE FROM run_postings WHERE run_id = ?1", params![id])
            .map_err(map_sqlite)?;
        counts.runs += conn
            .execute("DELETE FROM runs WHERE id = ?1", params![id])
            .map_err(map_sqlite)?;
    }

    counts.careers_page_snapshots = conn
        .execute(
            "DELETE FROM careers_page_snapshots WHERE id IN (
               SELECT id FROM (
                 SELECT id, captured_at,
                        ROW_NUMBER() OVER (PARTITION BY company_id
                          ORDER BY captured_at DESC, id DESC) AS rn
                 FROM careers_page_snapshots
               )
               WHERE rn > 1 AND julianday(captured_at) < julianday(?1)
             )",
            params![cutoff],
        )
        .map_err(map_sqlite)?;

    counts.posting_check_evidence = conn
        .execute(
            "DELETE FROM posting_check_evidence WHERE id IN (
               SELECT id FROM (
                 SELECT id, attempted_at,
                        (kind = 'authoritative' AND posting_state != 'unknown') AS conclusive,
                        ROW_NUMBER() OVER (PARTITION BY job_id
                          ORDER BY attempted_at DESC, created_at DESC, id DESC) AS rn,
                        ROW_NUMBER() OVER (
                          PARTITION BY job_id,
                                       (kind = 'authoritative' AND posting_state != 'unknown')
                          ORDER BY attempted_at DESC, created_at DESC, id DESC) AS conclusive_rn
                 FROM posting_check_evidence
               )
               WHERE rn > 1
                 AND NOT (conclusive = 1 AND conclusive_rn = 1)
                 AND julianday(attempted_at) < julianday(?1)
             )",
            params![cutoff],
        )
        .map_err(map_sqlite)?;

    Ok(counts)
}

/// Fold the WAL into the main file, then `VACUUM` to give free pages back to
/// the filesystem, then truncate the WAL again.
pub fn vacuum(conn: &Connection) -> AppResult<()> {
    truncate_wal(conn)?;
    conn.execute_batch("VACUUM").map_err(map_sqlite)?;
    truncate_wal(conn)
}

fn truncate_wal(conn: &Connection) -> AppResult<()> {
    let busy = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(map_sqlite)?;
    if busy != 0 {
        return Err(AppError::from(
            "WAL checkpoint is busy. Retry VACUUM after the other database operation finishes.",
        ));
    }
    Ok(())
}

pub fn get_setting(conn: &Connection, key: &str) -> AppResult<Option<String>> {
    conn.query_row(
        "SELECT value FROM app_settings WHERE key = ?1",
        params![key],
        |r| r.get(0),
    )
    .optional()
    .map_err(map_sqlite)
}

pub fn set_setting(conn: &Connection, key: &str, value: &str, now: &str) -> AppResult<()> {
    conn.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![key, value, now],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

pub fn stamp_prune(conn: &Connection, now: DateTime<Utc>) -> AppResult<()> {
    let stamp = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    set_setting(conn, LAST_PRUNE_KEY, &stamp, &stamp)
}

fn older_than(setting: Option<String>, now: DateTime<Utc>, age: Duration) -> bool {
    match setting.and_then(|v| DateTime::parse_from_rfc3339(v.trim()).ok()) {
        Some(last) => now.signed_duration_since(last.with_timezone(&Utc)) >= age,
        None => true,
    }
}

/// What the automatic pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutoOutcome {
    /// History rows removed by this pass. `None` when the 24-hour prune gate
    /// skipped deletion. Vacuum may still have run.
    pub pruned: Option<PruneCounts>,
    /// Set only after automatic VACUUM finishes and its timestamp is stored.
    pub vacuumed: bool,
}

/// Automatic pass for background runs.
///
/// History pruning stays on the [`AUTO_PRUNE_INTERVAL_HOURS`] gate and stamps
/// [`LAST_PRUNE_KEY`] only after that prune commits. Automatic VACUUM is then
/// evaluated whether or not this pass pruned. It runs only when `allow_vacuum`
/// is set (LaunchAgent and CLI; callers pass `false` for the desktop app), at
/// least [`AUTO_VACUUM_INTERVAL_DAYS`] after the last successful
/// history-maintenance VACUUM, and only when free pages are at least
/// [`AUTO_VACUUM_MIN_FREE_BYTES`]. The vacuum timestamp is written only after
/// VACUUM returns, so a failure leaves the previous success stamp unchanged.
///
/// When a due prune ran and VACUUM was skipped, the WAL gets a non-blocking
/// `PASSIVE` checkpoint. A skipped prune does not checkpoint by itself.
pub fn run_auto_maintenance(
    conn: &Connection,
    now: DateTime<Utc>,
    allow_vacuum: bool,
) -> AppResult<AutoOutcome> {
    let mut outcome = AutoOutcome::default();

    let prune_due = older_than(
        get_setting(conn, LAST_PRUNE_KEY)?,
        now,
        Duration::hours(AUTO_PRUNE_INTERVAL_HOURS),
    );
    if prune_due {
        let policy = PrunePolicy::new(DEFAULT_KEEP_DAYS, DEFAULT_KEEP_RUNS, now);
        let counts = prune_history(conn, &policy, false)?;
        stamp_prune(conn, now)?;
        outcome.pruned = Some(counts);
    }

    let vacuum_due = allow_vacuum
        && footprint(conn)?.freelist_bytes >= AUTO_VACUUM_MIN_FREE_BYTES
        && older_than(
            get_setting(conn, LAST_VACUUM_KEY)?,
            now,
            Duration::days(AUTO_VACUUM_INTERVAL_DAYS),
        );
    if vacuum_due {
        vacuum(conn)?;
        let stamp = now.to_rfc3339_opts(SecondsFormat::Millis, true);
        set_setting(conn, LAST_VACUUM_KEY, &stamp, &stamp)?;
        outcome.vacuumed = true;
    } else if prune_due {
        // Best effort and non-blocking; a busy reader just defers it.
        let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
    }
    Ok(outcome)
}

/// Allocate free pages until `freelist_bytes` is at least `min_free`.
///
/// Inserting only as much as the current freelist reuses those pages and does
/// not grow it, so each round allocates more than the pages already free.
#[cfg(test)]
pub(crate) fn pad_freelist_at_least(conn: &Connection, min_free: u64) {
    let _ = conn.pragma_update(None, "synchronous", "OFF");
    conn.execute_batch("CREATE TABLE IF NOT EXISTS reclaim_pad (v BLOB)")
        .expect("reclaim pad table");
    let mut spins = 0;
    while footprint(conn).expect("footprint").freelist_bytes < min_free {
        spins += 1;
        assert!(spins <= 4, "freelist did not reach {min_free}");
        let free = footprint(conn).expect("footprint").freelist_bytes;
        let deficit = min_free - free;
        let chunk = free.saturating_add(deficit).saturating_add(64 * 1024);
        conn.execute(
            "INSERT INTO reclaim_pad VALUES (zeroblob(?1))",
            params![i64::try_from(chunk).expect("pad chunk fits i64")],
        )
        .expect("allocate pad pages");
        conn.execute("DELETE FROM reclaim_pad", [])
            .expect("free pad pages");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrate::migrate;

    fn ts(days_ago: i64, now: DateTime<Utc>) -> String {
        (now - Duration::days(days_ago)).to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-28T12:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn automatic_vacuum_leaves_cooldown_unchanged_while_wal_is_pinned() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("vacuum.db");
        let writer = Connection::open(&path).unwrap();
        migrate(&writer).unwrap();
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        writer.busy_timeout(std::time::Duration::ZERO).unwrap();
        stamp_prune(&writer, now()).unwrap();

        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        get_setting(&reader, LAST_PRUNE_KEY).unwrap();
        pad_freelist_at_least(&writer, AUTO_VACUUM_MIN_FREE_BYTES);
        let error = run_auto_maintenance(&writer, now(), true).unwrap_err();
        assert!(error.to_string().contains("WAL checkpoint is busy"));
        assert!(get_setting(&writer, LAST_VACUUM_KEY).unwrap().is_none());

        drop(reader);
        let recovered = run_auto_maintenance(&writer, now(), true).unwrap();
        assert!(recovered.pruned.is_none());
        assert!(recovered.vacuumed);
        assert_eq!(footprint(&writer).unwrap().freelist_bytes, 0);
        assert!(get_setting(&writer, LAST_VACUUM_KEY).unwrap().is_some());
    }

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES ('c1','Acme','x','x'), ('c2','Beta','x','x')",
            [],
        )
        .unwrap();
        for id in ["j1", "j2"] {
            conn.execute(
                "INSERT INTO jobs (id, company_id, title, url, canonical_url, status, posting_state, source, created_at, updated_at)
                 VALUES (?1,'c1','T',?1,?1,'wishlist','active','manual','x','x')",
                params![id],
            )
            .unwrap();
        }
        conn
    }

    fn add_run(conn: &Connection, id: &str, status: &str, finished: &str, source: Option<&str>) {
        conn.execute(
            "INSERT INTO runs (id, run_type, status, trigger, source_run_id, owner_pid, owns_runner_lock,
                               started_at, finished_at, stages_json, last_seq, updated_at)
             VALUES (?1,'jobs_cycle',?2,'cli',?3,1,0,?4,?4,'[]',0,?4)",
            params![id, status, source, finished],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO run_postings (run_id, job_id, ordinal, job_title, company_name, posting_url,
                                       state_at_start, status)
             VALUES (?1,'j1',0,'T','Acme','u','active','done'), (?1,'j2',1,'T','Acme','u','active','done')",
            params![id],
        )
        .unwrap();
    }

    fn add_snapshot(conn: &Connection, id: &str, company: &str, at: &str) {
        conn.execute(
            "INSERT INTO careers_page_snapshots (id, company_id, content_hash, normalized_text, captured_at)
             VALUES (?1,?2,'h','t',?3)",
            params![id, company, at],
        )
        .unwrap();
    }

    fn add_evidence(conn: &Connection, id: &str, job: &str, state: &str, kind: &str, at: &str) {
        conn.execute(
            "INSERT INTO posting_check_evidence (id, run_id, job_id, kind, attempted_at, posting_state,
                 reason_code, reason, evidence_version, evidence_json, created_at)
             VALUES (?1,NULL,?2,?3,?4,?5,'r','r',1,'{}',?4)",
            params![id, job, kind, at, state],
        )
        .unwrap();
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    fn ids(conn: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn.prepare(sql).unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Jobs, status history, companies, watches, and careers reviews. Maintenance
    /// may stamp its own settings, but it must not touch these rows.
    fn user_rows(conn: &Connection) -> (i64, i64, i64, i64, i64) {
        (
            count(conn, "jobs"),
            count(conn, "job_events"),
            count(conn, "companies"),
            count(conn, "company_watches"),
            count(conn, "careers_page_reviews"),
        )
    }

    fn seed_user_data(conn: &Connection, n: DateTime<Utc>) {
        conn.execute(
            "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES ('ev','j1','status_changed','n',?1)",
            params![ts(400, n)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO company_watches (id, company_id, provider, board_slug, created_at, updated_at)
             VALUES ('w1','c1','greenhouse','acme',?1,?1)",
            params![ts(10, n)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO careers_page_reviews (id, company_id, previous_hash, current_hash, summary, status, created_at)
             VALUES ('rev1','c1',NULL,'h','summary','pending',?1)",
            params![ts(20, n)],
        )
        .unwrap();
        set_setting(conn, "unrelated", "keep", &ts(1, n)).unwrap();
        add_snapshot(conn, "s-old", "c1", &ts(60, n));
        add_snapshot(conn, "s-new", "c1", &ts(2, n));
        add_snapshot(conn, "c2-only", "c2", &ts(90, n));
        add_evidence(conn, "e-old", "j1", "active", "authoritative", &ts(50, n));
        add_evidence(conn, "e-mid", "j1", "unknown", "authoritative", &ts(40, n));
        add_evidence(conn, "e-new", "j1", "unknown", "authoritative", &ts(1, n));
    }

    fn assert_history_protections(conn: &Connection) {
        let mut snaps = ids(conn, "SELECT id FROM careers_page_snapshots");
        snaps.sort();
        assert_eq!(snaps, vec!["c2-only".to_string(), "s-new".to_string()]);
        let mut ev = ids(conn, "SELECT id FROM posting_check_evidence");
        ev.sort();
        assert_eq!(ev, vec!["e-new".to_string(), "e-old".to_string()]);
        assert_eq!(
            get_setting(conn, "unrelated").unwrap().as_deref(),
            Some("keep")
        );
    }

    #[test]
    fn cutoff_deletes_old_history_but_keeps_recent_rows() {
        let conn = db();
        let n = now();
        add_run(&conn, "old", "completed", &ts(40, n), None);
        add_run(&conn, "mid", "completed", &ts(31, n), None);
        add_run(&conn, "new", "completed", &ts(1, n), None);
        add_snapshot(&conn, "s-old", "c1", &ts(60, n));
        add_snapshot(&conn, "s-mid", "c1", &ts(45, n));
        add_snapshot(&conn, "s-new", "c1", &ts(2, n));
        add_evidence(&conn, "e-old", "j1", "active", "authoritative", &ts(50, n));
        add_evidence(&conn, "e-old2", "j1", "active", "authoritative", &ts(40, n));
        add_evidence(&conn, "e-new", "j1", "active", "authoritative", &ts(1, n));

        let counts = prune_history(&conn, &PrunePolicy::new(30, 50, n), false).unwrap();

        assert_eq!(counts.runs, 2);
        assert_eq!(counts.run_postings, 4);
        assert_eq!(counts.careers_page_snapshots, 2);
        assert_eq!(counts.posting_check_evidence, 2);
        assert_eq!(ids(&conn, "SELECT id FROM runs"), vec!["new"]);
        assert_eq!(
            ids(&conn, "SELECT id FROM careers_page_snapshots"),
            vec!["s-new"]
        );
        assert_eq!(
            ids(&conn, "SELECT id FROM posting_check_evidence"),
            vec!["e-new"]
        );
    }

    #[test]
    fn keeps_latest_per_entity_even_when_older_than_cutoff() {
        let conn = db();
        let n = now();
        // Newest terminal run is kept even though it is 90 days old.
        add_run(&conn, "r1", "completed", &ts(100, n), None);
        add_run(&conn, "r2", "completed", &ts(90, n), None);
        // Each company keeps its newest snapshot.
        add_snapshot(&conn, "c1-a", "c1", &ts(200, n));
        add_snapshot(&conn, "c1-b", "c1", &ts(100, n));
        add_snapshot(&conn, "c2-a", "c2", &ts(300, n));
        // j1: newest is `unknown`; the latest conclusive row must survive too.
        add_evidence(
            &conn,
            "j1-act-old",
            "j1",
            "active",
            "authoritative",
            &ts(300, n),
        );
        add_evidence(
            &conn,
            "j1-closed",
            "j1",
            "inactive",
            "authoritative",
            &ts(120, n),
        );
        add_evidence(
            &conn,
            "j1-unknown",
            "j1",
            "unknown",
            "authoritative",
            &ts(100, n),
        );
        // j2: only unknown rows -> only the newest survives.
        add_evidence(
            &conn,
            "j2-u1",
            "j2",
            "unknown",
            "authoritative",
            &ts(200, n),
        );
        add_evidence(
            &conn,
            "j2-u2",
            "j2",
            "unknown",
            "authoritative",
            &ts(150, n),
        );

        prune_history(&conn, &PrunePolicy::new(30, 50, n), false).unwrap();

        assert_eq!(ids(&conn, "SELECT id FROM runs"), vec!["r2"]);
        let mut snaps = ids(&conn, "SELECT id FROM careers_page_snapshots");
        snaps.sort();
        assert_eq!(snaps, vec!["c1-b", "c2-a"]);
        let mut ev = ids(&conn, "SELECT id FROM posting_check_evidence");
        ev.sort();
        assert_eq!(ev, vec!["j1-closed", "j1-unknown", "j2-u2"]);
    }

    #[test]
    fn keep_runs_caps_recent_runs_and_never_touches_running_runs() {
        let conn = db();
        let n = now();
        for i in 0..5 {
            add_run(&conn, &format!("t{i}"), "completed", &ts(i, n), None);
        }
        add_run(&conn, "running", "running", &ts(90, n), None);

        let counts = prune_history(&conn, &PrunePolicy::new(30, 2, n), false).unwrap();

        assert_eq!(counts.runs, 3);
        let mut left = ids(&conn, "SELECT id FROM runs");
        left.sort();
        assert_eq!(left, vec!["running", "t0", "t1"]);
        assert_eq!(count(&conn, "run_postings"), 6);
    }

    #[test]
    fn default_keep_runs_is_ten_on_both_automatic_paths() {
        assert_eq!(DEFAULT_KEEP_RUNS, 10);
        assert_eq!(crate::runs::store::DEFAULT_KEEP_RUNS, DEFAULT_KEEP_RUNS);
        assert_eq!(DEFAULT_KEEP_DAYS, 30);

        let n = now();
        let newest_ten: Vec<String> = (0..10).map(|i| format!("t{i:02}")).collect();

        // Daily pass: the shared default caps recent terminal runs at 10, still
        // deletes terminal runs past 30 days, and leaves active runs and user
        // data alone.
        {
            let conn = db();
            seed_user_data(&conn, n);
            for i in 0..15 {
                add_run(&conn, &format!("t{i:02}"), "completed", &ts(i, n), None);
            }
            add_run(&conn, "ancient", "completed", &ts(40, n), None);
            add_run(&conn, "live", "active", &ts(90, n), None);
            let before = user_rows(&conn);

            let outcome = run_auto_maintenance(&conn, n, false).unwrap();

            assert_eq!(outcome.pruned.map(|c| c.runs), Some(6));
            let mut left = ids(&conn, "SELECT id FROM runs");
            left.sort();
            let mut expected = newest_ten.clone();
            expected.push("live".to_string());
            expected.sort();
            assert_eq!(left, expected);
            assert_eq!(user_rows(&conn), before);
            assert_history_protections(&conn);
            assert!(get_setting(&conn, LAST_PRUNE_KEY).unwrap().is_some());
        }

        // Per-run prune uses the same constant. It is count-only, so the 30-day
        // cutoff does not apply, but more than 10 terminal runs still shrink
        // to the newest 10 and the active run stays.
        {
            let conn = db();
            seed_user_data(&conn, n);
            for i in 0..15 {
                add_run(&conn, &format!("t{i:02}"), "completed", &ts(i, n), None);
            }
            add_run(&conn, "ancient", "completed", &ts(40, n), None);
            add_run(&conn, "live", "active", &ts(90, n), None);
            let before = user_rows(&conn);
            let snapshots_before = count(&conn, "careers_page_snapshots");

            crate::runs::store::prune_history(
                &conn,
                crate::runs::store::DEFAULT_KEEP_RUNS,
                crate::runs::store::DEFAULT_KEEP_EVIDENCE_PER_JOB,
                &n.to_rfc3339_opts(SecondsFormat::Millis, true),
            )
            .unwrap();

            let mut left = ids(&conn, "SELECT id FROM runs");
            left.sort();
            let mut expected = newest_ten.clone();
            expected.push("live".to_string());
            expected.sort();
            assert_eq!(left, expected);
            assert_eq!(user_rows(&conn), before);
            assert_eq!(count(&conn, "careers_page_snapshots"), snapshots_before);
            assert_eq!(
                get_setting(&conn, "unrelated").unwrap().as_deref(),
                Some("keep")
            );
            assert!(get_setting(&conn, LAST_PRUNE_KEY).unwrap().is_none());
        }

        // An explicit cap still overrides the default of 10.
        {
            let conn = db();
            for i in 0..15 {
                add_run(&conn, &format!("t{i:02}"), "completed", &ts(i, n), None);
            }
            add_run(&conn, "live", "active", &ts(1, n), None);
            let counts =
                prune_history(&conn, &PrunePolicy::new(DEFAULT_KEEP_DAYS, 4, n), false).unwrap();
            assert_eq!(counts.runs, 11);
            let mut left = ids(&conn, "SELECT id FROM runs");
            left.sort();
            assert_eq!(
                left,
                vec![
                    "live".to_string(),
                    "t00".to_string(),
                    "t01".to_string(),
                    "t02".to_string(),
                    "t03".to_string()
                ]
            );
        }

        // With the default cap, age still drops terminal runs older than 30 days
        // except the newest one, and snapshot/evidence protections still hold.
        {
            let conn = db();
            seed_user_data(&conn, n);
            for i in 0..12 {
                add_run(
                    &conn,
                    &format!("o{i:02}"),
                    "completed",
                    &ts(31 + i, n),
                    None,
                );
            }
            add_run(&conn, "live", "active", &ts(2, n), None);
            let before = user_rows(&conn);

            let counts = prune_history(
                &conn,
                &PrunePolicy::new(DEFAULT_KEEP_DAYS, DEFAULT_KEEP_RUNS, n),
                false,
            )
            .unwrap();

            assert_eq!(counts.runs, 11);
            let mut left = ids(&conn, "SELECT id FROM runs");
            left.sort();
            assert_eq!(left, vec!["live".to_string(), "o00".to_string()]);
            assert_eq!(user_rows(&conn), before);
            assert_history_protections(&conn);
        }
    }

    #[test]
    fn pruned_run_references_are_cleared_not_orphaned() {
        let conn = db();
        let n = now();
        add_run(&conn, "old", "completed", &ts(60, n), None);
        add_run(&conn, "new", "completed", &ts(1, n), Some("old"));

        prune_history(&conn, &PrunePolicy::new(30, 50, n), false).unwrap();

        let source: Option<String> = conn
            .query_row("SELECT source_run_id FROM runs WHERE id = 'new'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(source, None);
    }

    #[test]
    fn never_deletes_jobs_events_companies_or_watches() {
        let conn = db();
        let n = now();
        conn.execute(
            "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES ('ev','j1','status_changed','n',?1)",
            params![ts(400, n)],
        )
        .unwrap();
        add_run(&conn, "old", "completed", &ts(60, n), None);
        add_run(&conn, "new", "completed", &ts(1, n), None);
        let before = (
            count(&conn, "jobs"),
            count(&conn, "job_events"),
            count(&conn, "companies"),
            count(&conn, "company_watches"),
            count(&conn, "app_settings"),
        );

        prune_history(&conn, &PrunePolicy::new(0, 1, n), false).unwrap();

        let after = (
            count(&conn, "jobs"),
            count(&conn, "job_events"),
            count(&conn, "companies"),
            count(&conn, "company_watches"),
            count(&conn, "app_settings"),
        );
        assert_eq!(before, after);
    }

    #[test]
    fn dry_run_reports_real_counts_and_writes_nothing() {
        let conn = db();
        let n = now();
        add_run(&conn, "old", "completed", &ts(60, n), None);
        add_run(&conn, "new", "completed", &ts(1, n), None);
        add_snapshot(&conn, "s-old", "c1", &ts(60, n));
        add_snapshot(&conn, "s-new", "c1", &ts(1, n));
        add_evidence(&conn, "e-old", "j1", "active", "authoritative", &ts(60, n));
        add_evidence(&conn, "e-new", "j1", "active", "authoritative", &ts(1, n));
        let before = (
            count(&conn, "runs"),
            count(&conn, "run_postings"),
            count(&conn, "careers_page_snapshots"),
            count(&conn, "posting_check_evidence"),
        );

        let dry = prune_history(&conn, &PrunePolicy::new(30, 50, n), true).unwrap();

        assert_eq!(
            (
                dry.runs,
                dry.run_postings,
                dry.careers_page_snapshots,
                dry.posting_check_evidence
            ),
            (1, 2, 1, 1)
        );
        let after = (
            count(&conn, "runs"),
            count(&conn, "run_postings"),
            count(&conn, "careers_page_snapshots"),
            count(&conn, "posting_check_evidence"),
        );
        assert_eq!(before, after);
        assert!(conn.is_autocommit(), "dry run left a transaction open");

        let real = prune_history(&conn, &PrunePolicy::new(30, 50, n), false).unwrap();
        assert_eq!(dry, real);
    }

    #[test]
    fn auto_pass_runs_once_per_24_hours() {
        let conn = db();
        let n = now();
        add_run(&conn, "old", "completed", &ts(60, n), None);
        add_run(&conn, "new", "completed", &ts(1, n), None);

        let first = run_auto_maintenance(&conn, n, false).unwrap();
        assert_eq!(first.pruned.map(|c| c.runs), Some(1));
        assert!(get_setting(&conn, LAST_PRUNE_KEY).unwrap().is_some());

        // New old history appears, but the gate is still closed 23h later.
        add_run(&conn, "old2", "completed", &ts(70, n), None);
        let soon = run_auto_maintenance(&conn, n + Duration::hours(23), false).unwrap();
        assert_eq!(soon, AutoOutcome::default());
        assert_eq!(count(&conn, "runs"), 2);

        // It reopens after 24h.
        let later = run_auto_maintenance(&conn, n + Duration::hours(24), false).unwrap();
        assert_eq!(later.pruned.map(|c| c.runs), Some(1));
        assert_eq!(count(&conn, "runs"), 1);
    }

    #[test]
    fn auto_pass_treats_a_garbled_stamp_as_never_run() {
        let conn = db();
        let n = now();
        set_setting(&conn, LAST_PRUNE_KEY, "not a date", "x").unwrap();
        let outcome = run_auto_maintenance(&conn, n, false).unwrap();
        assert!(outcome.pruned.is_some());
    }

    #[test]
    fn auto_vacuum_needs_permission_free_space_and_a_week_since_the_last_one() {
        // The in-memory fixture has no reclaimable pages, so the free-space
        // threshold keeps VACUUM off even when allowed.
        let conn = db();
        let outcome = run_auto_maintenance(&conn, now(), true).unwrap();
        assert!(!outcome.vacuumed);
        assert!(get_setting(&conn, LAST_VACUUM_KEY).unwrap().is_none());
    }

    #[test]
    fn explicit_vacuum_shrinks_a_file_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE blob (v TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
             INSERT INTO blob SELECT hex(zeroblob(4000)) FROM n;",
        )
        .unwrap();
        conn.execute_batch("DELETE FROM blob").unwrap();
        let before = footprint(&conn).unwrap();
        assert!(before.freelist_bytes > 0);

        vacuum(&conn).unwrap();

        let after = footprint(&conn).unwrap();
        assert_eq!(after.freelist_bytes, 0);
        assert!(after.db_bytes + after.wal_bytes < before.db_bytes + before.wal_bytes);
    }

    fn iso(at: DateTime<Utc>) -> String {
        at.to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    fn file_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("t.db")).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES ('c1','Acme','x','x'), ('c2','Beta','x','x')",
            [],
        )
        .unwrap();
        for id in ["j1", "j2"] {
            conn.execute(
                "INSERT INTO jobs (id, company_id, title, url, canonical_url, status, posting_state, source, created_at, updated_at)
                 VALUES (?1,'c1','T',?1,?1,'wishlist','active','manual','x','x')",
                params![id],
            )
            .unwrap();
        }
        (dir, conn)
    }

    /// Free as many pages as possible without reaching `ceiling`.
    fn pad_freelist_below(conn: &Connection, ceiling: u64) {
        let _ = conn.pragma_update(None, "synchronous", "OFF");
        conn.execute_batch("CREATE TABLE IF NOT EXISTS reclaim_pad (v BLOB)")
            .unwrap();
        let slack = 256 * 1024;
        assert!(ceiling > slack);
        conn.execute(
            "INSERT INTO reclaim_pad VALUES (zeroblob(?1))",
            params![i64::try_from(ceiling - slack).unwrap()],
        )
        .unwrap();
        conn.execute("DELETE FROM reclaim_pad", []).unwrap();
        let free = footprint(conn).unwrap().freelist_bytes;
        assert!(
            free < ceiling,
            "below-threshold pad crossed {ceiling}: freelist {free}"
        );
        assert!(
            ceiling - free <= 1024 * 1024,
            "below-threshold pad is not near the boundary: freelist {free}, ceiling {ceiling}"
        );
    }

    fn add_triggered_run(conn: &Connection, id: &str, status: &str, trigger: &str, finished: &str) {
        conn.execute(
            "INSERT INTO runs (id, run_type, status, trigger, owner_pid, owns_runner_lock, started_at,
                               finished_at, stages_json, last_seq, updated_at)
             VALUES (?1,'jobs_cycle',?2,?3,1,0,?4,?4,'[]',0,?4)",
            params![id, status, trigger, finished],
        )
        .unwrap();
    }

    #[test]
    fn closed_prune_gate_leaves_the_prune_stamp_when_vacuum_is_not_eligible() {
        let conn = db();
        let n = now();
        stamp_prune(&conn, n).unwrap();

        let outcome = run_auto_maintenance(&conn, n + Duration::hours(23), true).unwrap();

        assert_eq!(outcome, AutoOutcome::default());
        assert_eq!(
            get_setting(&conn, LAST_PRUNE_KEY).unwrap().as_deref(),
            Some(iso(n).as_str())
        );
        assert!(get_setting(&conn, LAST_VACUUM_KEY).unwrap().is_none());
    }

    #[test]
    fn auto_vacuum_threshold_is_sixteen_mib_and_stamps_only_after_success() {
        let (_dir, conn) = file_db();
        let n = now();
        stamp_prune(&conn, n).unwrap();
        pad_freelist_below(&conn, AUTO_VACUUM_MIN_FREE_BYTES);
        let below = footprint(&conn).unwrap().freelist_bytes;

        let skipped = run_auto_maintenance(&conn, n, true).unwrap();

        assert_eq!(skipped, AutoOutcome::default());
        assert!(get_setting(&conn, LAST_VACUUM_KEY).unwrap().is_none());
        assert_eq!(footprint(&conn).unwrap().freelist_bytes, below);

        set_setting(&conn, LAST_VACUUM_KEY, "not a date", "x").unwrap();
        pad_freelist_at_least(&conn, AUTO_VACUUM_MIN_FREE_BYTES);
        assert!(footprint(&conn).unwrap().freelist_bytes >= AUTO_VACUUM_MIN_FREE_BYTES);

        let outcome = run_auto_maintenance(&conn, n, true).unwrap();

        assert_eq!(outcome.pruned, None);
        assert!(outcome.vacuumed);
        assert_eq!(
            get_setting(&conn, LAST_VACUUM_KEY).unwrap().as_deref(),
            Some(iso(n).as_str())
        );
        assert_eq!(footprint(&conn).unwrap().freelist_bytes, 0);
        assert_eq!(
            get_setting(&conn, LAST_PRUNE_KEY).unwrap().as_deref(),
            Some(iso(n).as_str())
        );
    }

    #[test]
    fn auto_vacuum_cooldown_includes_the_seventh_day_boundary() {
        let (_dir, conn) = file_db();
        let n = now();
        stamp_prune(&conn, n).unwrap();
        pad_freelist_at_least(&conn, AUTO_VACUUM_MIN_FREE_BYTES);
        let too_soon = n - Duration::days(AUTO_VACUUM_INTERVAL_DAYS) + Duration::milliseconds(1);
        set_setting(&conn, LAST_VACUUM_KEY, &iso(too_soon), &iso(too_soon)).unwrap();

        let blocked = run_auto_maintenance(&conn, n, true).unwrap();

        assert!(!blocked.vacuumed);
        assert_eq!(
            get_setting(&conn, LAST_VACUUM_KEY).unwrap().as_deref(),
            Some(iso(too_soon).as_str())
        );

        let due = n - Duration::days(AUTO_VACUUM_INTERVAL_DAYS);
        set_setting(&conn, LAST_VACUUM_KEY, &iso(due), &iso(due)).unwrap();
        let first = run_auto_maintenance(&conn, n, true).unwrap();
        assert!(first.vacuumed);
        assert_eq!(first.pruned, None);
        assert_eq!(
            get_setting(&conn, LAST_VACUUM_KEY).unwrap().as_deref(),
            Some(iso(n).as_str())
        );
        assert_eq!(footprint(&conn).unwrap().freelist_bytes, 0);

        pad_freelist_at_least(&conn, AUTO_VACUUM_MIN_FREE_BYTES);
        let still_cooling =
            n + Duration::days(AUTO_VACUUM_INTERVAL_DAYS) - Duration::milliseconds(1);
        let cooled = run_auto_maintenance(&conn, still_cooling, true).unwrap();
        assert!(!cooled.vacuumed);
        assert_eq!(
            get_setting(&conn, LAST_VACUUM_KEY).unwrap().as_deref(),
            Some(iso(n).as_str())
        );

        let retry_at = n + Duration::days(AUTO_VACUUM_INTERVAL_DAYS);
        let second = run_auto_maintenance(&conn, retry_at, true).unwrap();
        assert!(second.vacuumed);
        assert_eq!(
            get_setting(&conn, LAST_VACUUM_KEY).unwrap().as_deref(),
            Some(iso(retry_at).as_str())
        );
        assert_eq!(footprint(&conn).unwrap().freelist_bytes, 0);
    }

    #[test]
    fn failed_auto_vacuum_keeps_the_last_success_stamp_so_a_later_run_can_retry() {
        let (dir, conn) = file_db();
        let n = now();
        stamp_prune(&conn, n).unwrap();
        let previous = n - Duration::days(30);
        set_setting(&conn, LAST_VACUUM_KEY, &iso(previous), &iso(previous)).unwrap();
        pad_freelist_at_least(&conn, AUTO_VACUUM_MIN_FREE_BYTES);
        let before = footprint(&conn).unwrap();
        assert!(before.freelist_bytes >= AUTO_VACUUM_MIN_FREE_BYTES);

        let failure = {
            let ro = Connection::open_with_flags(
                dir.path().join("t.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            run_auto_maintenance(&ro, n, true).unwrap_err()
        };
        assert!(!failure.to_string().is_empty());
        assert_eq!(
            get_setting(&conn, LAST_VACUUM_KEY).unwrap().as_deref(),
            Some(iso(previous).as_str())
        );
        assert_eq!(
            get_setting(&conn, LAST_PRUNE_KEY).unwrap().as_deref(),
            Some(iso(n).as_str())
        );
        let after_failure = footprint(&conn).unwrap();
        assert_eq!(after_failure.db_bytes, before.db_bytes);
        assert!(after_failure.freelist_bytes >= AUTO_VACUUM_MIN_FREE_BYTES);

        let retried = run_auto_maintenance(&conn, n, true).unwrap();

        assert_eq!(retried.pruned, None);
        assert!(retried.vacuumed);
        assert_eq!(
            get_setting(&conn, LAST_VACUUM_KEY).unwrap().as_deref(),
            Some(iso(n).as_str())
        );
        assert_eq!(footprint(&conn).unwrap().freelist_bytes, 0);
    }

    #[test]
    fn desktop_pass_then_cli_inside_24_hours_vacuums_and_keeps_protected_rows() {
        let (_dir, conn) = file_db();
        let n = now();
        seed_user_data(&conn, n);
        let desktop_at = iso(n);
        add_triggered_run(
            &conn,
            "desk",
            "completed",
            crate::runs::model::Trigger::Desktop.as_str(),
            &desktop_at,
        );
        for i in 1..12 {
            add_run(&conn, &format!("t{i:02}"), "completed", &ts(i, n), None);
        }
        add_run(&conn, "ancient", "completed", &ts(40, n), None);
        add_run(&conn, "live", "active", &ts(90, n), None);
        pad_freelist_at_least(&conn, AUTO_VACUUM_MIN_FREE_BYTES);
        let before_users = user_rows(&conn);
        let before_file = footprint(&conn).unwrap();

        crate::runs::coordinator::run_auto_maintenance_best_effort(&conn, "desk", &desktop_at);

        assert_eq!(
            get_setting(&conn, LAST_PRUNE_KEY).unwrap().as_deref(),
            Some(desktop_at.as_str())
        );
        assert!(get_setting(&conn, LAST_VACUUM_KEY).unwrap().is_none());
        let after_desktop = footprint(&conn).unwrap();
        assert!(after_desktop.freelist_bytes >= AUTO_VACUUM_MIN_FREE_BYTES);
        assert_eq!(user_rows(&conn), before_users);
        assert_history_protections(&conn);
        assert_eq!(
            ids(&conn, "SELECT id FROM runs WHERE status = 'active'"),
            vec!["live".to_string()]
        );
        let runs_after_desktop = count(&conn, "runs");
        assert!(
            runs_after_desktop < 14,
            "desktop pass should have pruned history"
        );

        let cli_at = iso(n + Duration::hours(1));
        add_triggered_run(
            &conn,
            "cli-run",
            "completed",
            crate::runs::model::Trigger::Cli.as_str(),
            &cli_at,
        );
        crate::runs::coordinator::run_auto_maintenance_best_effort(&conn, "cli-run", &cli_at);

        assert_eq!(
            get_setting(&conn, LAST_PRUNE_KEY).unwrap().as_deref(),
            Some(desktop_at.as_str()),
            "a CLI pass inside 24 hours must not prune again"
        );
        assert_eq!(
            get_setting(&conn, LAST_VACUUM_KEY).unwrap().as_deref(),
            Some(cli_at.as_str())
        );
        assert_eq!(count(&conn, "runs"), runs_after_desktop + 1);
        assert_eq!(user_rows(&conn), before_users);
        assert_history_protections(&conn);
        assert_eq!(
            ids(&conn, "SELECT id FROM runs WHERE status = 'active'"),
            vec!["live".to_string()]
        );
        let after_cli = footprint(&conn).unwrap();
        assert_eq!(after_cli.freelist_bytes, 0);
        assert!(after_cli.db_bytes < before_file.db_bytes);
        assert!(after_cli.db_bytes < after_desktop.db_bytes);
    }

    #[test]
    fn manual_prune_then_unconditional_vacuum_keeps_the_same_protected_rows() {
        let conn = db();
        let n = now();
        seed_user_data(&conn, n);
        for i in 0..12 {
            add_run(&conn, &format!("t{i:02}"), "completed", &ts(i, n), None);
        }
        add_run(&conn, "ancient", "completed", &ts(40, n), None);
        add_run(&conn, "live", "active", &ts(90, n), None);
        let before_users = user_rows(&conn);

        let counts = prune_history(
            &conn,
            &PrunePolicy::new(DEFAULT_KEEP_DAYS, DEFAULT_KEEP_RUNS, n),
            false,
        )
        .unwrap();
        vacuum(&conn).unwrap();

        assert_eq!(counts.runs, 3);
        assert_eq!(user_rows(&conn), before_users);
        assert_history_protections(&conn);
        assert_eq!(
            ids(&conn, "SELECT id FROM runs WHERE status = 'active'"),
            vec!["live".to_string()]
        );
        let mut left = ids(&conn, "SELECT id FROM runs");
        left.sort();
        let mut expected: Vec<String> = (0..10).map(|i| format!("t{i:02}")).collect();
        expected.push("live".to_string());
        expected.sort();
        assert_eq!(left, expected);
        assert_eq!(footprint(&conn).unwrap().freelist_bytes, 0);
    }

    #[test]
    #[ignore = "local snapshot measurement; set JT_RETENTION_SNAPSHOT to a backup copy, never the live Application Support database"]
    fn live_snapshot_dry_run_manual_prune_and_auto_vacuum() {
        let snap = std::env::var("JT_RETENTION_SNAPSHOT")
            .unwrap_or_else(|_| panic!("set JT_RETENTION_SNAPSHOT to a consistent backup copy"));
        let snap = std::path::PathBuf::from(snap);
        let canonical = std::fs::canonicalize(&snap).unwrap();
        let live = std::path::PathBuf::from(std::env::var("HOME").unwrap())
            .join("Library/Application Support/com.jobtracker.local");
        assert!(
            !canonical.starts_with(&live),
            "refusing to open the live database at {}",
            canonical.display()
        );

        let manual_dir = tempfile::tempdir().unwrap();
        let paths = crate::db::paths::DataPaths::from_data_dir(manual_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        std::fs::copy(&canonical, &paths.db_path).unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        let protected_before = protected_counts(&conn);
        let before = footprint(&conn).unwrap();
        let prune_stamp_before = get_setting(&conn, LAST_PRUNE_KEY).unwrap();
        let vacuum_stamp_before = get_setting(&conn, LAST_VACUUM_KEY).unwrap();
        let dry = crate::cli::maintenance::run_prune(
            &conn,
            &paths,
            &crate::cli::args::PruneArgs {
                keep_days: DEFAULT_KEEP_DAYS,
                keep_runs: u32::try_from(DEFAULT_KEEP_RUNS).unwrap(),
                dry_run: true,
                no_vacuum: false,
                no_backup: true,
            },
        )
        .unwrap();
        assert!(dry.dry_run && !dry.vacuumed && dry.after.is_none());
        assert_eq!(protected_counts(&conn), protected_before);
        assert_eq!(
            get_setting(&conn, LAST_PRUNE_KEY).unwrap(),
            prune_stamp_before
        );
        assert_eq!(
            get_setting(&conn, LAST_VACUUM_KEY).unwrap(),
            vacuum_stamp_before
        );
        let after_dry = footprint(&conn).unwrap();

        let manual = crate::cli::maintenance::run_prune(
            &conn,
            &paths,
            &crate::cli::args::PruneArgs {
                keep_days: DEFAULT_KEEP_DAYS,
                keep_runs: u32::try_from(DEFAULT_KEEP_RUNS).unwrap(),
                dry_run: false,
                no_vacuum: false,
                no_backup: false,
            },
        )
        .unwrap();
        assert!(!manual.dry_run && manual.vacuumed);
        assert_eq!(manual.deleted, dry.deleted);
        assert_eq!(protected_counts(&conn), protected_before);
        let manual_after = footprint(&conn).unwrap();
        eprintln!(
            "manual dry-run deleted runs={} run_postings={} snapshots={} evidence={} total={}",
            dry.deleted.runs,
            dry.deleted.run_postings,
            dry.deleted.careers_page_snapshots,
            dry.deleted.posting_check_evidence,
            dry.total_rows_deleted
        );
        eprintln!(
            "manual footprint before db={} wal={} free={} after_dry db={} wal={} free={} after db={} wal={} free={} main_reclaimed={} prune_stamp_before={prune_stamp_before:?} vacuum_stamp_before={vacuum_stamp_before:?}",
            before.db_bytes,
            before.wal_bytes,
            before.freelist_bytes,
            after_dry.db_bytes,
            after_dry.wal_bytes,
            after_dry.freelist_bytes,
            manual_after.db_bytes,
            manual_after.wal_bytes,
            manual_after.freelist_bytes,
            before.db_bytes as i64 - manual_after.db_bytes as i64
        );

        let auto_dir = tempfile::tempdir().unwrap();
        let auto_path = auto_dir.path().join("auto.db");
        std::fs::copy(&canonical, &auto_path).unwrap();
        let auto = Connection::open(&auto_path).unwrap();
        let auto_protected = protected_counts(&auto);
        let auto_before = footprint(&auto).unwrap();
        let mut base = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        for key in [LAST_PRUNE_KEY, LAST_VACUUM_KEY] {
            if let Some(value) = get_setting(&auto, key).unwrap() {
                if let Ok(parsed) = DateTime::parse_from_rfc3339(value.trim()) {
                    let parsed = parsed.with_timezone(&Utc);
                    if parsed > base {
                        base = parsed;
                    }
                }
            }
        }
        let desktop_at = base + Duration::days(8);
        let cli_at = desktop_at + Duration::hours(1);
        let vacuum_before = get_setting(&auto, LAST_VACUUM_KEY).unwrap();
        add_triggered_run(
            &auto,
            "retention-probe-desktop",
            "completed",
            crate::runs::model::Trigger::Desktop.as_str(),
            &iso(desktop_at),
        );
        crate::runs::coordinator::run_auto_maintenance_best_effort(
            &auto,
            "retention-probe-desktop",
            &iso(desktop_at),
        );
        let after_desktop = footprint(&auto).unwrap();
        assert_eq!(get_setting(&auto, LAST_VACUUM_KEY).unwrap(), vacuum_before);
        assert!(get_setting(&auto, LAST_PRUNE_KEY).unwrap().is_some());
        assert_eq!(protected_counts(&auto), auto_protected);

        add_triggered_run(
            &auto,
            "retention-probe-cli",
            "completed",
            crate::runs::model::Trigger::Cli.as_str(),
            &iso(cli_at),
        );
        crate::runs::coordinator::run_auto_maintenance_best_effort(
            &auto,
            "retention-probe-cli",
            &iso(cli_at),
        );
        let after_cli = footprint(&auto).unwrap();
        assert_eq!(protected_counts(&auto), auto_protected);
        if after_desktop.freelist_bytes >= AUTO_VACUUM_MIN_FREE_BYTES {
            assert_eq!(
                get_setting(&auto, LAST_VACUUM_KEY).unwrap().as_deref(),
                Some(iso(cli_at).as_str())
            );
            assert!(after_cli.freelist_bytes < AUTO_VACUUM_MIN_FREE_BYTES);
        } else {
            assert_eq!(get_setting(&auto, LAST_VACUUM_KEY).unwrap(), vacuum_before);
        }
        eprintln!(
            "auto before db={} wal={} free={} after_desktop db={} wal={} free={} after_cli db={} wal={} free={} main_reclaimed={}",
            auto_before.db_bytes,
            auto_before.wal_bytes,
            auto_before.freelist_bytes,
            after_desktop.db_bytes,
            after_desktop.wal_bytes,
            after_desktop.freelist_bytes,
            after_cli.db_bytes,
            after_cli.wal_bytes,
            after_cli.freelist_bytes,
            auto_before.db_bytes as i64 - after_cli.db_bytes as i64
        );
        eprintln!(
            "auto retained jobs={} events={} companies={} watches={} reviews={} runs={} run_postings={} snapshots={} evidence={}",
            auto_protected.0,
            auto_protected.1,
            auto_protected.2,
            auto_protected.3,
            auto_protected.4,
            count(&auto, "runs"),
            count(&auto, "run_postings"),
            count(&auto, "careers_page_snapshots"),
            count(&auto, "posting_check_evidence")
        );
    }

    fn protected_counts(conn: &Connection) -> (i64, i64, i64, i64, i64) {
        (
            count(conn, "jobs"),
            count(conn, "job_events"),
            count(conn, "companies"),
            count(conn, "company_watches"),
            count(conn, "careers_page_reviews"),
        )
    }
}
