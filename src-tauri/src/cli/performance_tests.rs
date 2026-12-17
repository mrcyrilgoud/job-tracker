use super::*;
use crate::jobs::service::{create_job_from_url, get_job_detail, JobFilters};
use clap::Parser;

fn fixture() -> (tempfile::TempDir, DataPaths, Connection, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let paths = DataPaths::from_data_dir(dir.path().to_path_buf());
    let conn = open_cli_connection(&paths).unwrap();
    let ids = (0..2)
        .map(|i| {
            create_job_from_url(
                &conn,
                &format!("https://example.test/jobs/{i}"),
                "Engineer",
                Some("Acme"),
                None,
                None,
                None,
                Some("Remote"),
            )
            .unwrap()
            .0
            .id
        })
        .collect();
    conn.execute("UPDATE jobs SET updated_at = '2020-01-01T00:00:00Z'", [])
        .unwrap();
    (dir, paths, conn, ids)
}

fn update(conn: &Connection, paths: &DataPaths, tokens: &[&str]) {
    let mut argv = vec!["jt", "update"];
    argv.extend_from_slice(tokens);
    let args::Commands::Update(args) = args::Cli::try_parse_from(argv).unwrap().command.unwrap()
    else {
        unreachable!()
    };
    handlers::handle_update(conn, paths, args, true, true).unwrap();
}

fn apply(conn: &Connection, paths: &DataPaths, text: &str) {
    let args::Commands::Apply(args) = args::Cli::try_parse_from(["jt", "apply", "--file", "-"])
        .unwrap()
        .command
        .unwrap()
    else {
        unreachable!()
    };
    handlers::apply_text(conn, paths, text, &args, true, true).unwrap();
}

#[test]
fn current_schema_reads_finish_while_writer_remains_reserved() {
    let (_dir, paths, conn, ids) = fixture();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn.execute("UPDATE jobs SET title = 'uncommitted'", [])
        .unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let reader = open_cli_read_connection(&paths, true, true).unwrap();
        let projection = read::ReadProjection::new(&[], false).unwrap();
        assert_eq!(
            projection
                .list(&reader, &JobFilters::default())
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            projection.detail(&reader, &ids[0]).unwrap()["title"],
            "Engineer"
        );
        handlers::handle_stats(&reader, true).unwrap();
        assert!(reader
            .execute("UPDATE jobs SET title = 'forbidden'", [])
            .is_err());
        sender.send(()).unwrap();
    });
    let completed = receiver.recv_timeout(std::time::Duration::from_secs(2));
    conn.execute_batch("ROLLBACK").unwrap();
    thread.join().unwrap();
    assert!(completed.is_ok(), "reads waited for the writer to finish");
}

#[test]
fn migrations_resume_without_marking_failure_current_and_reject_newer_versions() {
    let (_dir, paths, conn, _) = fixture();
    conn.execute_batch("PRAGMA user_version=0;
        ALTER TABLE jobs DROP COLUMN application_ease;
        DELETE FROM app_settings WHERE key='company_employment_stability_backfill_v1';
        CREATE TRIGGER fail_backfill BEFORE INSERT ON app_settings
        WHEN NEW.key='company_employment_stability_backfill_v1' BEGIN SELECT RAISE(FAIL, 'injected migration failure'); END;").unwrap();
    assert!(open_cli_connection(&paths).is_err());
    assert!(!crate::db::schema_is_current(&conn).unwrap());
    conn.execute_batch("DROP TRIGGER fail_backfill").unwrap();
    let resumed = open_cli_read_connection(&paths, true, true).unwrap();
    assert!(crate::db::schema_is_current(&resumed).unwrap());
    resumed
        .prepare("SELECT application_ease FROM jobs")
        .unwrap();
    conn.pragma_update(None, "user_version", crate::db::SCHEMA_VERSION + 1)
        .unwrap();
    assert!(open_cli_read_connection(&paths, true, true)
        .unwrap_err()
        .to_string()
        .contains("newer"));
}

#[test]
fn simultaneous_first_use_serializes_the_complete_migration() {
    let dir = tempfile::tempdir().unwrap();
    let paths = DataPaths::from_data_dir(dir.path().to_path_buf());
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let paths = paths.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let conn = open_cli_connection(&paths).unwrap();
                assert!(crate::db::schema_is_current(&conn).unwrap());
                conn.prepare("SELECT application_ease FROM jobs").unwrap();
                conn.prepare("SELECT employment_stability FROM companies")
                    .unwrap();
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn restored_current_schema_reenables_wal_without_running_migrations() {
    let (_dir, paths, conn, _) = fixture();
    conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
    // Migrations would delete this legacy setting. The current-schema path
    // must only restore WAL, leaving stored content untouched.
    conn.execute("INSERT INTO app_settings(key,value,updated_at) VALUES('gmail_client_id','sentinel','2020')", []).unwrap();
    let restored = open_cli_connection(&paths).unwrap();
    let mode: String = restored
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    assert_eq!(
        restored
            .query_row(
                "SELECT value FROM app_settings WHERE key='gmail_client_id'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "sentinel"
    );
}

#[test]
fn unchanged_single_and_batch_leave_database_csv_and_backups_untouched() {
    let (_dir, paths, conn, ids) = fixture();
    crate::jobs::csv::export_jobs_csv(&conn, &paths.jobs_csv_path, None).unwrap();
    let before_csv = std::fs::read(&paths.jobs_csv_path).unwrap();
    let before_mtime = std::fs::metadata(&paths.jobs_csv_path)
        .unwrap()
        .modified()
        .unwrap();
    let before_details: Vec<_> = ids
        .iter()
        .map(|id| serde_json::to_value(get_job_detail(&conn, id).unwrap()).unwrap())
        .collect();
    let before = conn.total_changes();
    handlers::reset_csv_sync_count();
    for flags in [
        vec!["--status", "wishlist"],
        vec!["--clear-appeal"],
        vec!["--clear-application-ease"],
        vec!["--unarchive"],
    ] {
        let mut tokens = vec![ids[0].as_str()];
        tokens.extend(flags);
        update(&conn, &paths, &tokens);
    }
    update(&conn, &paths, &[&ids[0], &ids[1], "--status", "wishlist"]);
    apply(
        &conn,
        &paths,
        &format!(
            "{{\"id\":\"{}\",\"location\":\"Remote\"}}\n{{\"id\":\"{}\",\"status\":\"wishlist\"}}",
            ids[0], ids[1]
        ),
    );
    assert_eq!(conn.total_changes(), before);
    assert_eq!(handlers::csv_sync_count(), 0);
    assert!(!paths.data_dir.join("backups").exists());
    assert_eq!(std::fs::read(&paths.jobs_csv_path).unwrap(), before_csv);
    assert_eq!(
        std::fs::metadata(&paths.jobs_csv_path)
            .unwrap()
            .modified()
            .unwrap(),
        before_mtime
    );
    for (id, before) in ids.iter().zip(before_details) {
        assert_eq!(
            serde_json::to_value(get_job_detail(&conn, id).unwrap()).unwrap(),
            before
        );
    }
    let summary = handlers::take_batch_summary().unwrap();
    assert_eq!(summary["applied"], 2);
    assert!(summary["backupPath"].is_null());
}

#[test]
fn shared_company_updates_are_sequential_and_normalized_scores_are_noops() {
    let (_dir, paths, conn, ids) = fixture();
    handlers::reset_csv_sync_count();
    apply(
        &conn,
        &paths,
        &format!(
            "{{\"id\":\"{}\",\"company_stability\":4}}\n{{\"id\":\"{}\",\"company_stability\":4}}",
            ids[0], ids[1]
        ),
    );
    assert_eq!(handlers::csv_sync_count(), 1);
    assert_eq!(
        get_job_detail(&conn, &ids[1])
            .unwrap()
            .unwrap()
            .job
            .updated_at,
        "2020-01-01T00:00:00Z"
    );
    let company_id = get_job_detail(&conn, &ids[0]).unwrap().unwrap().company.id;
    update(
        &conn,
        &paths,
        &[&ids[0], "--company-stability-rationale", " Evidence "],
    );
    let before = conn.total_changes();
    update(
        &conn,
        &paths,
        &[
            &ids[0],
            &ids[1],
            "--company-stability",
            "4",
            "--company-stability-rationale",
            "Evidence",
        ],
    );
    assert_eq!(conn.total_changes(), before);
    assert!(handlers::take_batch_summary().unwrap()["backupPath"].is_null());
    // Repairing a stale legacy cache is a real write.
    conn.execute("UPDATE jobs SET company_stability=1 WHERE id=?1", [&ids[1]])
        .unwrap();
    assert!(crate::company_scores::would_change(
        &conn,
        &company_id,
        &crate::company_scores::ScoreWriteInput {
            company_stability: crate::company_scores::OptionalField::Present(Some(4)),
            ..Default::default()
        }
    )
    .unwrap());
    update(
        &conn,
        &paths,
        &[&ids[0], &ids[1], "--company-stability", "4"],
    );
    assert!(!handlers::take_batch_summary().unwrap()["backupPath"].is_null());
    let cache: i64 = conn
        .query_row(
            "SELECT company_stability FROM jobs WHERE id=?1",
            [&ids[1]],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cache, 4);
}

#[test]
fn mixed_batch_backups_capture_prewrite_state_and_implicit_dates_are_changes() {
    let (_dir, paths, conn, ids) = fixture();
    handlers::reset_csv_sync_count();
    apply(
        &conn,
        &paths,
        &format!(
            "{{\"id\":\"{}\",\"status\":\"wishlist\"}}\n{{\"id\":\"{}\",\"status\":\"applied\"}}",
            ids[0], ids[1]
        ),
    );
    let summary = handlers::take_batch_summary().unwrap();
    let backup = Connection::open(summary["backupPath"].as_str().unwrap()).unwrap();
    assert_eq!(
        get_job_detail(&backup, &ids[1])
            .unwrap()
            .unwrap()
            .job
            .status,
        "wishlist"
    );
    assert_eq!(handlers::csv_sync_count(), 1);
    let detail = get_job_detail(&conn, &ids[1]).unwrap().unwrap();
    assert!(detail.job.applied_at.is_some());
    conn.execute("UPDATE jobs SET applied_at=NULL WHERE id=?1", [&ids[1]])
        .unwrap();
    update(&conn, &paths, &[&ids[1], "--status", "applied"]);
    assert!(get_job_detail(&conn, &ids[1])
        .unwrap()
        .unwrap()
        .job
        .applied_at
        .is_some());
}

#[test]
fn sql_projections_match_all_legacy_fields_and_load_only_requested_sections() {
    let (_dir, _paths, conn, ids) = fixture();
    let detail = get_job_detail(&conn, &ids[0]).unwrap().unwrap();
    let items = crate::jobs::service::list_jobs(&conn, JobFilters::default()).unwrap();
    let mut fields: Vec<String> = crate::jobs::service::JOB_COLUMNS
        .iter()
        .map(|s| s.to_string())
        .collect();
    fields.extend([
        "company".into(),
        "events".into(),
        "attached".into(),
        "job.id".into(),
    ]);
    for fields in [vec![], fields] {
        let projection = read::ReadProjection::new(&fields, false).unwrap();
        assert_eq!(
            projection.list(&conn, &JobFilters::default()).unwrap(),
            super::project::project_list(&items, &fields, fields.is_empty(), false).unwrap()
        );
        assert_eq!(
            projection.detail(&conn, &ids[0]).unwrap(),
            super::project::project_detail(&detail, &fields, fields.is_empty()).unwrap()
        );
    }
    assert!(read::ReadProjection::new(&["invalid".into()], false).is_err());
    let narrow = read::ReadProjection::new(&[], false).unwrap();
    assert!(!narrow.sql().contains("description"));
    assert!(!narrow.sql().contains("notes"));
    conn.execute_batch("DROP TABLE job_documents; DROP TABLE job_events;")
        .unwrap();
    assert!(narrow.detail(&conn, &ids[0]).is_ok());
    assert!(read::ReadProjection::new(&["events".into()], false)
        .unwrap()
        .detail(&conn, &ids[0])
        .is_err());
}

#[test]
fn watch_cursor_uses_an_index_without_sorting_timestamp_ties() {
    let (_dir, _paths, conn, _) = fixture();
    let mut statement = conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT j.id FROM jobs j JOIN companies c ON j.company_id=c.id
         WHERE j.posting_state='active' AND j.source IN ('greenhouse','lever','ashby')
           AND (j.updated_at,j.id) < ('2099','zzz')
         ORDER BY j.updated_at DESC,j.id DESC LIMIT 100",
        )
        .unwrap();
    let plan = statement
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join("\n");
    assert!(plan.contains("jobs_open_watch_cursor_idx"), "{plan}");
    assert!(!plan.contains("TEMP B-TREE"), "{plan}");
}

#[test]
fn failed_changed_row_followed_by_noop_does_not_export_rolled_back_changes() {
    let (_dir, paths, conn, ids) = fixture();
    crate::jobs::csv::export_jobs_csv(&conn, &paths.jobs_csv_path, None).unwrap();
    let csv_before = std::fs::read(&paths.jobs_csv_path).unwrap();
    // The company score changes before this injected job-write failure. Its
    // savepoint must roll back, and a later no-op must not trigger CSV export.
    conn.execute_batch(
        "CREATE TRIGGER fail_job_update BEFORE UPDATE ON jobs
        WHEN NEW.title='Fail' BEGIN SELECT RAISE(FAIL,'injected row failure'); END;",
    )
    .unwrap();
    handlers::reset_csv_sync_count();
    let text = format!("{{\"id\":\"{}\",\"title\":\"Fail\",\"company_stability\":4}}\n{{\"id\":\"{}\",\"status\":\"wishlist\"}}", ids[0], ids[1]);
    let args::Commands::Apply(args) =
        args::Cli::try_parse_from(["jt", "apply", "--file", "-", "--continue-on-error"])
            .unwrap()
            .command
            .unwrap()
    else {
        unreachable!()
    };
    assert!(handlers::apply_text(&conn, &paths, &text, &args, true, true).is_err());
    assert_eq!(handlers::csv_sync_count(), 0);
    assert_eq!(std::fs::read(&paths.jobs_csv_path).unwrap(), csv_before);
    assert!(get_job_detail(&conn, &ids[0])
        .unwrap()
        .unwrap()
        .company
        .scores
        .company_stability
        .is_none());
    let summary = handlers::take_batch_summary().unwrap();
    assert_eq!(summary["applied"], 1);
    assert_eq!(summary["failed"], 1);
    assert!(!summary["backupPath"].is_null());
    assert!(conn.is_autocommit());
}
