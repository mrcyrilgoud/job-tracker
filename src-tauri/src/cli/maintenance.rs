//! `jt maintenance prune`: history retention for the CLI.

use chrono::{SecondsFormat, Utc};
use rusqlite::Connection;
use serde::Serialize;

use crate::cli::args::{MaintenanceCommands, PruneArgs};
use crate::cli::handlers::backup_db_once;
use crate::cli::output::{print_json, write_stdout_line};
use crate::db::paths::DataPaths;
use crate::error::{AppError, AppResult};
use crate::maintenance::{self, DbFootprint, PruneCounts, PrunePolicy};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    pub dry_run: bool,
    pub keep_days: u32,
    pub keep_runs: u32,
    pub cutoff: String,
    pub deleted: PruneCounts,
    pub total_rows_deleted: usize,
    pub backup_path: Option<String>,
    pub vacuumed: bool,
    pub before: DbFootprint,
    /// `null` for a dry run (nothing changed).
    pub after: Option<DbFootprint>,
    /// Bytes of db + WAL given back to the filesystem (`null` for a dry run).
    pub bytes_freed: Option<i64>,
}

pub fn handle_maintenance(
    conn: &Connection,
    paths: &DataPaths,
    command: MaintenanceCommands,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    match command {
        MaintenanceCommands::Prune(args) => {
            let report = run_prune(conn, paths, &args)?;
            if json {
                print_json(&report);
            } else if !quiet {
                print_report(&report);
            }
            Ok(())
        }
    }
}

pub fn run_prune(conn: &Connection, paths: &DataPaths, args: &PruneArgs) -> AppResult<PruneReport> {
    let now = Utc::now();
    let policy = PrunePolicy::new(args.keep_days, args.keep_runs as usize, now);
    let before = maintenance::footprint(conn)?;

    if args.dry_run {
        let deleted = maintenance::prune_history(conn, &policy, true)?;
        return Ok(PruneReport {
            dry_run: true,
            keep_days: args.keep_days,
            keep_runs: args.keep_runs,
            cutoff: policy.cutoff(),
            total_rows_deleted: deleted.total(),
            deleted,
            backup_path: None,
            vacuumed: false,
            before,
            after: None,
            bytes_freed: None,
        });
    }

    // The snapshot happens before the transaction opens, so a failed backup
    // aborts before anything is deleted.
    let backup_path = if args.no_backup {
        None
    } else {
        Some(backup_db_once(conn, paths)?.display().to_string())
    };

    let deleted = maintenance::prune_history(conn, &policy, false)?;
    maintenance::stamp_prune(conn, now)?;

    let vacuumed = if args.no_vacuum {
        false
    } else {
        maintenance::vacuum(conn).map_err(|err| {
            AppError::from(format!(
                "History was pruned, but VACUUM failed: {err}. Re-run with `jt maintenance prune` later or pass --no-vacuum."
            ))
        })?;
        let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        maintenance::set_setting(conn, maintenance::LAST_VACUUM_KEY, &stamp, &stamp)?;
        true
    };

    let after = maintenance::footprint(conn)?;
    let size = |f: &DbFootprint| (f.db_bytes + f.wal_bytes) as i64;
    Ok(PruneReport {
        dry_run: false,
        keep_days: args.keep_days,
        keep_runs: args.keep_runs,
        cutoff: policy.cutoff(),
        total_rows_deleted: deleted.total(),
        deleted,
        backup_path,
        vacuumed,
        before,
        after: Some(after),
        bytes_freed: Some(size(&before) - size(&after)),
    })
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn print_report(r: &PruneReport) {
    let verb = if r.dry_run { "Would delete" } else { "Deleted" };
    let lines = [
        format!(
            "{}history older than {} days (before {}), keeping at most {} runs{}",
            if r.dry_run { "[dry run] " } else { "" },
            r.keep_days,
            r.cutoff,
            r.keep_runs,
            if r.dry_run { "; nothing written" } else { "" }
        ),
        format!("  {verb} runs:                   {}", r.deleted.runs),
        format!(
            "  {verb} run_postings:           {}",
            r.deleted.run_postings
        ),
        format!(
            "  {verb} careers_page_snapshots: {}",
            r.deleted.careers_page_snapshots
        ),
        format!(
            "  {verb} posting_check_evidence: {}",
            r.deleted.posting_check_evidence
        ),
        format!("  Total rows: {}", r.total_rows_deleted),
        format!(
            "  Database before: {} (+ {} WAL, {} free pages)",
            mib(r.before.db_bytes),
            mib(r.before.wal_bytes),
            mib(r.before.freelist_bytes)
        ),
    ];
    for line in lines {
        let _ = write_stdout_line(&line);
    }
    if let Some(after) = &r.after {
        let _ = write_stdout_line(&format!(
            "  Database after:  {} (+ {} WAL, {} free pages){}",
            mib(after.db_bytes),
            mib(after.wal_bytes),
            mib(after.freelist_bytes),
            if r.vacuumed {
                ", vacuumed"
            } else {
                ", not vacuumed"
            }
        ));
    }
    if let Some(path) = &r.backup_path {
        let _ = write_stdout_line(&format!("  Backup: {path}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrate::migrate;
    use clap::Parser;
    use rusqlite::params;

    use crate::cli::args::{Cli, Commands};

    fn fixture() -> (tempfile::TempDir, DataPaths, Connection) {
        let temp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES ('c1','Acme','x','x')",
            [],
        )
        .unwrap();
        for (id, at) in [
            ("old", "2020-01-01T00:00:00.000Z"),
            ("recent", "2099-01-01T00:00:00.000Z"),
        ] {
            conn.execute(
                "INSERT INTO runs (id, run_type, status, trigger, owner_pid, owns_runner_lock, started_at,
                                   finished_at, stages_json, last_seq, updated_at)
                 VALUES (?1,'jobs_cycle','completed','cli',1,0,?2,?2,'[]',0,?2)",
                params![id, at],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO careers_page_snapshots (id, company_id, content_hash, normalized_text, captured_at)
             VALUES ('s1','c1','h','t','2020-01-01T00:00:00.000Z'), ('s2','c1','h','t','2020-02-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        (temp, paths, conn)
    }

    fn prune_args(extra: &[&str]) -> PruneArgs {
        let mut argv = vec!["job-tracker", "maintenance", "prune"];
        argv.extend_from_slice(extra);
        match Cli::try_parse_from(argv).unwrap().command {
            Some(Commands::Maintenance(m)) => match m.command {
                MaintenanceCommands::Prune(a) => a,
            },
            _ => panic!("expected maintenance prune"),
        }
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn parses_flags_and_defaults() {
        let a = prune_args(&[]);
        assert_eq!((a.keep_days, a.keep_runs), (30, 10));
        assert!(!a.dry_run && !a.no_vacuum && !a.no_backup);
        let b = prune_args(&[
            "--keep-days",
            "7",
            "--keep-runs",
            "3",
            "--dry-run",
            "--no-vacuum",
            "--no-backup",
        ]);
        assert_eq!((b.keep_days, b.keep_runs), (7, 3));
        assert!(b.dry_run && b.no_vacuum && b.no_backup);
        assert!(
            Cli::try_parse_from(["job-tracker", "maintenance", "prune", "--keep-days", "0"])
                .is_err()
        );
    }

    #[test]
    fn dry_run_reports_counts_and_writes_nothing_not_even_a_backup() {
        let (_t, paths, conn) = fixture();
        let report = run_prune(&conn, &paths, &prune_args(&["--dry-run"])).unwrap();
        assert!(report.dry_run);
        assert_eq!(report.deleted.careers_page_snapshots, 1);
        assert_eq!(report.deleted.runs, 1);
        assert!(report.after.is_none() && report.backup_path.is_none());
        assert_eq!(count(&conn, "runs"), 2);
        assert_eq!(count(&conn, "careers_page_snapshots"), 2);
        assert!(!paths.data_dir.join("backups").exists());
        assert!(maintenance::get_setting(&conn, maintenance::LAST_PRUNE_KEY)
            .unwrap()
            .is_none());
    }

    #[test]
    fn real_run_backs_up_prunes_stamps_and_vacuums() {
        let (_t, paths, conn) = fixture();
        let report = run_prune(&conn, &paths, &prune_args(&[])).unwrap();
        assert!(!report.dry_run && report.vacuumed);
        assert_eq!(report.total_rows_deleted, report.deleted.total());
        let backup = report.backup_path.expect("backup path");
        assert!(std::path::Path::new(&backup).is_file());
        // The backup holds the pre-prune data.
        let snap = Connection::open(&backup).unwrap();
        assert_eq!(count(&snap, "careers_page_snapshots"), 2);
        assert_eq!(count(&conn, "careers_page_snapshots"), 1);
        assert_eq!(count(&conn, "runs"), 1);
        assert!(maintenance::get_setting(&conn, maintenance::LAST_PRUNE_KEY)
            .unwrap()
            .is_some());
        assert!(report.after.is_some() && report.bytes_freed.is_some());
    }

    #[test]
    fn no_backup_and_no_vacuum_are_honored() {
        let (_t, paths, conn) = fixture();
        let report =
            run_prune(&conn, &paths, &prune_args(&["--no-backup", "--no-vacuum"])).unwrap();
        assert!(report.backup_path.is_none() && !report.vacuumed);
        assert!(!paths.data_dir.join("backups").exists());
        assert_eq!(count(&conn, "careers_page_snapshots"), 1);
    }

    #[test]
    fn failed_backup_aborts_before_deleting_anything() {
        let (_t, paths, conn) = fixture();
        std::fs::write(paths.data_dir.join("backups"), b"not a directory").unwrap();
        let err = run_prune(&conn, &paths, &prune_args(&[])).unwrap_err();
        assert!(err.to_string().contains("backup"), "{err}");
        assert_eq!(count(&conn, "careers_page_snapshots"), 2);
        assert_eq!(count(&conn, "runs"), 2);
    }

    #[test]
    fn manual_prune_vacuums_even_when_automatic_gates_would_skip() {
        let (_t, paths, conn) = fixture();
        let recent = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        maintenance::set_setting(&conn, maintenance::LAST_VACUUM_KEY, &recent, &recent).unwrap();
        let free = maintenance::footprint(&conn).unwrap().freelist_bytes;
        assert!(free < maintenance::AUTO_VACUUM_MIN_FREE_BYTES);

        let report = run_prune(&conn, &paths, &prune_args(&["--no-backup"])).unwrap();

        assert!(report.vacuumed);
        let stamp = maintenance::get_setting(&conn, maintenance::LAST_VACUUM_KEY)
            .unwrap()
            .unwrap();
        assert_ne!(stamp, recent);
    }
}
