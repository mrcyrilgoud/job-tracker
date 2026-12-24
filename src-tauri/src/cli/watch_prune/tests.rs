use super::*;
use crate::cli::args::{Cli, Commands, WatchCommands, WatchesArgs};
use crate::db::migrate::migrate;
use crate::db::paths::DataPaths;
use clap::Parser;
use rusqlite::params;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Default)]
struct PostCommitInject {
    csv_error: Option<String>,
    vacuum_error: Option<String>,
    footprint_error: Option<String>,
    attempts: Vec<String>,
}

thread_local! {
    static POST_COMMIT_INJECT: RefCell<PostCommitInject> =
        RefCell::new(PostCommitInject::default());
}

fn set_post_commit_inject(csv: Option<&str>, vacuum: Option<&str>, footprint: Option<&str>) {
    POST_COMMIT_INJECT.with(|slot| {
        *slot.borrow_mut() = PostCommitInject {
            csv_error: csv.map(str::to_string),
            vacuum_error: vacuum.map(str::to_string),
            footprint_error: footprint.map(str::to_string),
            attempts: Vec::new(),
        };
    });
}

fn clear_post_commit_inject() {
    set_post_commit_inject(None, None, None);
}

fn post_commit_attempts() -> Vec<String> {
    POST_COMMIT_INJECT.with(|slot| slot.borrow().attempts.clone())
}

pub(super) fn injected_post_commit_failure(step: &str) -> Option<String> {
    POST_COMMIT_INJECT.with(|slot| {
        let mut inject = slot.borrow_mut();
        inject.attempts.push(step.to_string());
        match step {
            CSV_REFRESH_STEP => inject.csv_error.clone(),
            VACUUM_STEP => inject.vacuum_error.clone(),
            FOOTPRINT_STEP => inject.footprint_error.clone(),
            _ => None,
        }
    })
}

const CUTOFF: &str = "2026-06-01T00:00:00.000Z";
const BEFORE: &str = "2026-05-01T00:00:00.000Z";
const JUST_BEFORE: &str = "2026-05-31T23:59:59.999Z";
const AFTER: &str = "2026-07-01T00:00:00.000Z";

fn parse_prune(args: &[&str]) -> WatchPruneArgs {
    let mut argv = vec!["job-tracker"];
    argv.extend_from_slice(args);
    match Cli::try_parse_from(argv).unwrap().command.unwrap() {
        Commands::Watches(WatchesArgs {
            command: Some(WatchCommands::Prune(parsed)),
        }) => parsed,
        other => panic!("expected watches prune, got {other:?}"),
    }
}

fn parse_error(args: &[&str]) -> String {
    let mut argv = vec!["job-tracker"];
    argv.extend_from_slice(args);
    Cli::try_parse_from(argv).unwrap_err().to_string()
}

fn refuse_read() -> AppResult<String> {
    panic!("watch prune prompted or read stdin");
}

struct Seed {
    id: &'static str,
    title: &'static str,
    source: &'static str,
    disposition: Option<&'static str>,
    status: &'static str,
    created_at: &'static str,
    favorite: i64,
    applied_at: Option<&'static str>,
    notes: Option<&'static str>,
    description: Option<&'static str>,
    appeal: Option<i64>,
    ease: Option<i64>,
    salary_min: Option<i64>,
    salary_max: Option<i64>,
    tracked: i64,
    events: &'static [&'static str],
    document: bool,
}

fn eligible(id: &'static str) -> Seed {
    Seed {
        id,
        title: id,
        source: "greenhouse",
        disposition: Some("new"),
        status: "wishlist",
        created_at: BEFORE,
        favorite: 0,
        applied_at: None,
        notes: None,
        description: None,
        appeal: None,
        ease: None,
        salary_min: None,
        salary_max: None,
        tracked: 1,
        events: &[],
        document: false,
    }
}

fn insert_seed(conn: &Connection, seed: &Seed) {
    conn.execute(
        "INSERT INTO jobs (
            id, company_id, title, url, canonical_url, status, posting_state, source,
            watch_disposition, is_favorite, applied_at, notes, description,
            appeal, application_ease, salary_min, salary_max,
            is_new_from_watch, missing_from_sync_count, watch_prune_edit_tracked,
            created_at, updated_at
         ) VALUES (
            ?1, 'co', ?2, ?3, ?3, ?4, 'unknown', ?5,
            ?6, ?7, ?8, ?9, ?10,
            ?11, ?12, ?13, ?14,
            ?15, 0, ?16,
            ?17, ?17
         )",
        params![
            seed.id,
            seed.title,
            format!("https://example.test/{}", seed.id),
            seed.status,
            seed.source,
            seed.disposition,
            seed.favorite,
            seed.applied_at,
            seed.notes,
            seed.description,
            seed.appeal,
            seed.ease,
            seed.salary_min,
            seed.salary_max,
            if seed.disposition.is_some() { 1 } else { 0 },
            seed.tracked,
            seed.created_at,
        ],
    )
    .unwrap();
    for (index, event_type) in seed.events.iter().enumerate() {
        conn.execute(
            "INSERT INTO job_events (id, job_id, type, note, occurred_at)
             VALUES (?1, ?2, ?3, NULL, ?4)",
            params![
                format!("ev-{}-{index}", seed.id),
                seed.id,
                event_type,
                seed.created_at,
            ],
        )
        .unwrap();
    }
    if seed.document {
        let doc_id = format!("doc-{}", seed.id);
        conn.execute(
            "INSERT INTO documents (
                id, original_filename, stored_filename, mime_type, checksum, size_bytes, imported_at
             ) VALUES (?1, 'resume.pdf', 'resume.pdf', 'application/pdf', ?1, 12, ?2)",
            params![doc_id, seed.created_at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO job_documents (id, job_id, document_id, kind, used_at)
             VALUES (?1, ?2, ?3, 'resume', ?4)",
            params![
                format!("link-{}", seed.id),
                seed.id,
                doc_id,
                seed.created_at
            ],
        )
        .unwrap();
    }
}

fn matrix_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    migrate(&conn).unwrap();
    conn.execute(
        "INSERT INTO companies (id, name, created_at, updated_at)
         VALUES ('co', 'Acme', ?1, ?1)",
        params![BEFORE],
    )
    .unwrap();
    let seeds = vec![
        Seed {
            title: "Greenhouse New",
            events: &["discovered_from_watch"],
            ..eligible("gh-new")
        },
        Seed {
            source: "lever",
            disposition: Some("dismissed"),
            title: "Lever Dismissed",
            ..eligible("lever-dismissed")
        },
        Seed {
            source: "ashby",
            title: "Ashby New",
            ..eligible("ashby-new")
        },
        Seed {
            notes: Some("   "),
            ..eligible("notes-spaces")
        },
        Seed {
            notes: Some(""),
            ..eligible("notes-empty")
        },
        Seed {
            description: Some("   "),
            ..eligible("desc-spaces")
        },
        Seed {
            description: Some("\n\t "),
            ..eligible("desc-whitespace")
        },
        Seed {
            events: &["posting_state_changed"],
            ..eligible("event-posting")
        },
        Seed {
            events: &["dismissed_from_watch"],
            ..eligible("event-dismissed")
        },
        Seed {
            events: &["discovered_from_watch", "posting_state_changed"],
            ..eligible("event-allowed-mix")
        },
        Seed {
            title: "Favorite Role",
            favorite: 1,
            ..eligible("favorite")
        },
        Seed {
            applied_at: Some("2026-05-02T00:00:00.000Z"),
            ..eligible("applied-at")
        },
        Seed {
            notes: Some("keep me"),
            ..eligible("notes-text")
        },
        Seed {
            appeal: Some(4),
            ..eligible("appeal")
        },
        Seed {
            ease: Some(2),
            ..eligible("ease")
        },
        Seed {
            salary_min: Some(120_000),
            ..eligible("salary-min")
        },
        Seed {
            salary_max: Some(180_000),
            ..eligible("salary-max")
        },
        Seed {
            description: Some("a role"),
            ..eligible("desc-text")
        },
        Seed {
            status: "archived",
            title: "Archived Discovery",
            ..eligible("archived")
        },
        Seed {
            status: "applied",
            ..eligible("status-applied")
        },
        Seed {
            status: "rejected",
            disposition: Some("dismissed"),
            ..eligible("status-rejected")
        },
        Seed {
            status: "closed",
            ..eligible("status-closed")
        },
        Seed {
            tracked: 0,
            title: "Legacy Discovery",
            ..eligible("legacy")
        },
        Seed {
            tracked: 0,
            created_at: AFTER,
            ..eligible("legacy-recent")
        },
        Seed {
            events: &["watch_discovery_edited"],
            ..eligible("event-edited")
        },
        Seed {
            events: &["reset_watch_dismissal"],
            ..eligible("event-reset")
        },
        Seed {
            events: &["note_added"],
            ..eligible("event-other")
        },
        Seed {
            events: &["discovered_from_watch", "status_changed"],
            ..eligible("event-mixed")
        },
        Seed {
            document: true,
            ..eligible("attachment")
        },
        Seed {
            disposition: Some("saved"),
            title: "Saved Role",
            ..eligible("saved")
        },
        Seed {
            source: "manual",
            disposition: Some("new"),
            ..eligible("manual-source")
        },
        Seed {
            disposition: None,
            ..eligible("null-disposition")
        },
        Seed {
            source: "workday",
            ..eligible("source-other")
        },
        Seed {
            created_at: CUTOFF,
            ..eligible("exact-boundary")
        },
        Seed {
            created_at: JUST_BEFORE,
            ..eligible("just-before")
        },
        Seed {
            created_at: AFTER,
            ..eligible("after-cutoff")
        },
    ];
    for seed in &seeds {
        insert_seed(&conn, seed);
    }
    conn
}

fn ids_of(selection: &WatchPruneSelection) -> (BTreeSet<String>, BTreeSet<String>) {
    (
        selection
            .candidates
            .iter()
            .map(|row| row.id.clone())
            .collect(),
        selection
            .protected_rows
            .iter()
            .map(|row| row.id.clone())
            .collect(),
    )
}

fn filter_for(dispositions: &[&str], days: u32, legacy: bool) -> WatchPruneFilter {
    WatchPruneFilter {
        dispositions: dispositions
            .iter()
            .map(|value| (*value).to_string())
            .collect(),
        older_than_days: days,
        cutoff: if days == 0 {
            None
        } else {
            Some(CUTOFF.to_string())
        },
        include_legacy: legacy,
    }
}

fn expect_set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_string()).collect()
}

#[test]
fn arg_defaults_ranges_dispositions_and_recovery_conflicts() {
    let defaults = parse_prune(&["watches", "prune"]);
    assert_eq!(defaults.resolved_older_than_days(), 30);
    assert!(defaults.older_than_days.is_none());
    assert_eq!(
        defaults.resolved_dispositions(),
        vec!["new".to_string(), "dismissed".to_string()]
    );
    assert!(!defaults.include_legacy);
    assert!(!defaults.dry_run);
    assert!(!defaults.yes);
    assert!(!defaults.no_backup);
    assert!(!defaults.vacuum);
    assert!(!defaults.refresh_csv_only);
    assert!(!defaults.vacuum_only);

    for days in ["0", "30", "36500"] {
        let parsed = parse_prune(&["watches", "prune", "--older-than-days", days]);
        assert_eq!(
            parsed.resolved_older_than_days(),
            days.parse::<u32>().unwrap()
        );
    }
    assert!(parse_error(&["watches", "prune", "--older-than-days", "-1"]).len() > 0);
    assert!(parse_error(&["watches", "prune", "--older-than-days", "36501"]).len() > 0);

    let only_new = parse_prune(&["watches", "prune", "--disposition", "new"]);
    assert_eq!(only_new.resolved_dispositions(), vec!["new".to_string()]);
    let flipped = parse_prune(&["watches", "prune", "--disposition", "dismissed,new"]);
    assert_eq!(
        flipped.resolved_dispositions(),
        vec!["dismissed".to_string(), "new".to_string()]
    );
    let deduped = parse_prune(&["watches", "prune", "--disposition", "new,new"]);
    assert_eq!(deduped.resolved_dispositions(), vec!["new".to_string()]);
    for bad in ["saved", "", "new,saved", "unknown", "new,", "New", ","] {
        let err = parse_error(&["watches", "prune", "--disposition", bad]);
        assert!(
            err.contains("saved") || err.contains("disposition") || err.contains("new,dismissed"),
            "disposition {bad:?} should be rejected, got {err}"
        );
    }

    assert!(parse_prune(&["watches", "prune", "--dry-run"]).dry_run);
    assert!(!parse_prune(&["watches", "prune", "--dry-run"]).yes);
    let dry_vacuum = parse_prune(&["watches", "prune", "--dry-run", "--vacuum"]);
    assert!(dry_vacuum.dry_run && dry_vacuum.vacuum && !dry_vacuum.yes);

    assert!(parse_prune(&["watches", "prune", "--refresh-csv-only"]).refresh_csv_only);
    assert!(parse_prune(&["watches", "prune", "--vacuum-only", "--yes"]).vacuum_only);
    assert!(
        parse_error(&["watches", "prune", "--vacuum-only"]).contains("yes")
            || parse_error(&["watches", "prune", "--vacuum-only"]).contains("required")
    );

    let recovery_conflicts = [
        vec!["--refresh-csv-only", "--vacuum-only", "--yes"],
        vec!["--refresh-csv-only", "--older-than-days", "10"],
        vec!["--refresh-csv-only", "--disposition", "new"],
        vec!["--refresh-csv-only", "--include-legacy"],
        vec!["--refresh-csv-only", "--dry-run"],
        vec!["--refresh-csv-only", "--no-backup"],
        vec!["--refresh-csv-only", "--vacuum"],
        vec!["--vacuum-only", "--yes", "--older-than-days", "0"],
        vec!["--vacuum-only", "--yes", "--disposition", "dismissed"],
        vec!["--vacuum-only", "--yes", "--include-legacy"],
        vec!["--vacuum-only", "--yes", "--dry-run"],
        vec!["--vacuum-only", "--yes", "--no-backup"],
        vec!["--vacuum-only", "--yes", "--vacuum"],
    ];
    for extra in recovery_conflicts {
        let mut args = vec!["watches", "prune"];
        args.extend(extra.iter().copied());
        assert!(
            Cli::try_parse_from({
                let mut argv = vec!["job-tracker"];
                argv.extend(args);
                argv
            })
            .is_err(),
            "expected conflict for {extra:?}"
        );
    }

    // Omitted age and disposition stay defaults and do not conflict.
    assert!(parse_prune(&["watches", "prune", "--refresh-csv-only", "--yes"]).refresh_csv_only);
}

#[test]
fn help_describes_protections_legacy_counts_and_recovery() {
    let err = Cli::try_parse_from(["job-tracker", "watches", "prune", "--help"]).unwrap_err();
    let text = err.render().to_string().to_ascii_lowercase();
    assert!(text.contains("recorded"), "{text}");
    assert!(text.contains("salary"), "{text}");
    assert!(text.contains("description"), "{text}");
    assert!(
        text.contains("historical edits that cannot be detected"),
        "{text}"
    );
    assert!(text.contains("not one line per job"), "{text}");
    assert!(text.contains("refresh-csv-only"), "{text}");
    assert!(text.contains("vacuum-only"), "{text}");
    assert!(text.contains("--yes"), "{text}");
}

#[test]
fn bare_watches_and_list_still_parse() {
    match Cli::try_parse_from(["job-tracker", "watches"])
        .unwrap()
        .command
    {
        Some(Commands::Watches(WatchesArgs { command: None })) => {}
        other => panic!("bare watches changed: {other:?}"),
    }
    match Cli::try_parse_from(["job-tracker", "watches", "list", "--new-only"])
        .unwrap()
        .command
    {
        Some(Commands::Watches(WatchesArgs {
            command: Some(WatchCommands::List(args)),
        })) => {
            assert!(args.new_only);
            assert!(!args.dismissed);
        }
        other => panic!("watches list changed: {other:?}"),
    }
}

#[test]
fn shared_query_protects_each_field_status_event_and_attachment() {
    let conn = matrix_db();
    let selection =
        select_watch_prune_rows(&conn, &filter_for(&["new", "dismissed"], 30, false)).unwrap();
    let (candidates, protected) = ids_of(&selection);
    assert!(candidates.is_disjoint(&protected));

    assert_eq!(
        candidates,
        expect_set(&[
            "gh-new",
            "lever-dismissed",
            "ashby-new",
            "notes-spaces",
            "notes-empty",
            "desc-spaces",
            "desc-whitespace",
            "event-posting",
            "event-dismissed",
            "event-allowed-mix",
            "just-before",
        ])
    );
    assert_eq!(
        protected,
        expect_set(&[
            "favorite",
            "applied-at",
            "notes-text",
            "appeal",
            "ease",
            "salary-min",
            "salary-max",
            "desc-text",
            "archived",
            "status-applied",
            "status-rejected",
            "status-closed",
            "legacy",
            "event-edited",
            "event-reset",
            "event-other",
            "event-mixed",
            "attachment",
        ])
    );

    let favorite = selection
        .protected_rows
        .iter()
        .find(|row| row.id == "favorite")
        .unwrap();
    assert_eq!(favorite.title, "Favorite Role");
    assert_eq!(favorite.company_name, "Acme");
    assert_eq!(favorite.disposition, "new");
    let archived = selection
        .protected_rows
        .iter()
        .find(|row| row.id == "archived")
        .unwrap();
    assert_eq!(archived.disposition, "new");
    assert_eq!(archived.company_name, "Acme");

    let legacy =
        select_watch_prune_rows(&conn, &filter_for(&["new", "dismissed"], 30, true)).unwrap();
    let (legacy_candidates, legacy_protected) = ids_of(&legacy);
    assert!(legacy_candidates.contains("legacy"));
    assert!(!legacy_protected.contains("legacy"));
    assert!(legacy_protected.contains("notes-text"));
    assert!(!legacy_candidates.contains("legacy-recent"));
    assert!(!legacy_protected.contains("legacy-recent"));

    let only_new = select_watch_prune_rows(&conn, &filter_for(&["new"], 30, false)).unwrap();
    let (new_candidates, new_protected) = ids_of(&only_new);
    assert!(!new_candidates.contains("lever-dismissed"));
    assert!(!new_protected.contains("lever-dismissed"));
    assert!(!new_protected.contains("status-rejected"));
    assert!(new_candidates.contains("gh-new"));
    assert!(new_protected.contains("archived"));

    let any_age =
        select_watch_prune_rows(&conn, &filter_for(&["new", "dismissed"], 0, false)).unwrap();
    let (aged, aged_protected) = ids_of(&any_age);
    assert!(aged.contains("exact-boundary"));
    assert!(aged.contains("after-cutoff"));
    assert!(aged.contains("just-before"));
    assert!(aged_protected.contains("legacy-recent"));
    assert!(!aged.contains("legacy-recent"));
    assert!(!aged.contains("saved"));
    assert!(!aged_protected.contains("saved"));
    assert!(!aged.contains("manual-source"));
    assert!(!aged_protected.contains("manual-source"));
    assert!(!aged.contains("null-disposition"));
    assert!(!aged_protected.contains("source-other"));

    let plan =
        build_watch_prune_plan(&conn, &filter_for(&["new", "dismissed"], 30, false), true).unwrap();
    assert!(plan.summary.before.db_bytes > 0);
    assert!(plan.summary.after.is_none());
    assert!(!plan.summary.vacuumed);
    assert!(plan.summary.warnings.is_empty());
    assert_eq!(plan.summary.cutoff.as_deref(), Some(CUTOFF));
    let value = serde_json::to_value(&plan.summary).unwrap();
    assert_eq!(value["dryRun"], true);
    assert_eq!(value["mode"], "prune");
    assert_eq!(value["includeLegacy"], false);
    assert_eq!(value["olderThanDays"], 30);
    assert_eq!(value["deleted"]["new"], 10);
    assert_eq!(value["deleted"]["dismissed"], 1);
    assert_eq!(value["totalDeleted"], 11);
    assert_eq!(value["protected"]["new"], 17);
    assert_eq!(value["protected"]["dismissed"], 1);
    assert!(value.get("wouldDelete").is_none());
    assert!(value["backupPath"].is_null());
    assert_eq!(value["vacuumed"], false);
    assert_eq!(value["skippedAfterConfirmation"], 0);
    assert_eq!(value["warnings"], json!([]));
    assert_eq!(value["postCommitErrors"], json!([]));
    assert!(value["after"].is_null());
    assert!(value["protected"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| {
            row["id"] == "favorite"
                && row["title"] == "Favorite Role"
                && row["companyName"] == "Acme"
                && row["disposition"] == "new"
        }));

    let opted_in =
        build_watch_prune_plan(&conn, &filter_for(&["new", "dismissed"], 30, true), true).unwrap();
    assert_eq!(
        opted_in.summary.warnings,
        vec![LEGACY_EDIT_WARNING.to_string()]
    );
    assert!(opted_in.summary.include_legacy);
    let any =
        build_watch_prune_plan(&conn, &filter_for(&["new", "dismissed"], 0, false), true).unwrap();
    assert!(any.summary.cutoff.is_none());
    assert_eq!(any.summary.older_than_days, 0);

    let human = format_watch_prune_human(&plan.summary);
    assert!(!human.contains("Favorite Role"));
    assert!(human.contains("nothing was written"));
    assert!(human.contains("Would delete new: 10"));
    assert!(human.contains("Protected new: 17"));
    assert!(!human.contains(LEGACY_EDIT_WARNING));
    let opted_human = format_watch_prune_human(&opted_in.summary);
    assert!(opted_human.contains(LEGACY_EDIT_WARNING));
    emit_summary(&plan.summary, false, true);
    assert!(take_watch_prune_stdout().is_none());
    emit_summary(&plan.summary, true, true);
    assert!(take_watch_prune_stdout().unwrap().starts_with('{'));

    let counts = watch_prune_count_message(&opted_in.summary);
    assert!(counts.contains(LEGACY_EDIT_WARNING));
    assert!(!counts.contains("favorite"));
    assert!(!counts.contains("Favorite Role"));
}

#[derive(Clone)]
struct Snap {
    bytes: Vec<u8>,
    version: i64,
    schema: Vec<(String, String, Option<String>)>,
    jobs: Vec<String>,
    reported: Vec<(String, i64)>,
    entries: Vec<String>,
    has_edit_column: bool,
    has_tombstones: bool,
}

fn list_entries(dir: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn snap(paths: &DataPaths) -> Snap {
    let bytes = std::fs::read(&paths.db_path).unwrap();
    let conn =
        Connection::open_with_flags(&paths.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    let mut stmt = conn
        .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
        .unwrap();
    let schema = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let jobs = conn
        .prepare("SELECT id FROM jobs ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<String>, _>>()
        .unwrap();
    let reported = conn
        .prepare(
            "SELECT company_id, reported FROM company_stability_backfill_conflicts ORDER BY company_id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let has_edit_column: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('jobs') WHERE name = 'watch_prune_edit_tracked'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let has_tombstones: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'watch_prune_tombstones'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    Snap {
        bytes,
        version,
        schema,
        jobs,
        reported,
        entries: list_entries(&paths.data_dir),
        has_edit_column: has_edit_column == 1,
        has_tombstones: has_tombstones == 1,
    }
}

fn seal(conn: &Connection) {
    conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
}

fn paths_in(dir: &Path) -> DataPaths {
    DataPaths::from_data_dir(dir.join("data"))
}

fn insert_company(conn: &Connection) {
    conn.execute(
        "INSERT INTO companies (id, name, created_at, updated_at)
         VALUES ('co', 'Acme', '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
}

fn insert_simple(
    conn: &Connection,
    id: &str,
    disposition: &str,
    tracked: i64,
    notes: Option<&str>,
) {
    conn.execute(
        "INSERT INTO jobs (
            id, company_id, title, url, canonical_url, status, posting_state, source,
            watch_disposition, is_favorite, is_new_from_watch, missing_from_sync_count,
            watch_prune_edit_tracked, notes, created_at, updated_at
         ) VALUES (
            ?1, 'co', ?2, ?3, ?3, 'wishlist', 'unknown', 'greenhouse',
            ?4, 0, 1, 0, ?5, ?6, '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z'
         )",
        params![
            id,
            format!("Title {id}"),
            format!("https://example.test/{id}"),
            disposition,
            tracked,
            notes,
        ],
    )
    .unwrap();
}

fn downgrade_version_1(conn: &Connection) {
    conn.execute_batch(
        "DROP TABLE IF EXISTS watch_prune_tombstones;
         ALTER TABLE jobs DROP COLUMN watch_prune_edit_tracked;",
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 1).unwrap();
}

fn version_1_fixture(dir: &Path) -> DataPaths {
    let paths = paths_in(dir);
    paths.ensure_dirs().unwrap();
    let conn = Connection::open(&paths.db_path).unwrap();
    migrate(&conn).unwrap();
    insert_company(&conn);
    insert_simple(&conn, "legacy-ok", "new", 1, None);
    insert_simple(&conn, "legacy-noted", "dismissed", 1, Some("keep"));
    conn.execute(
        "INSERT INTO company_stability_backfill_conflicts
         (company_id, company_name, values_json, reported, created_at)
         VALUES ('co', 'Acme', '[1,5]', 0, '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    downgrade_version_1(&conn);
    seal(&conn);
    drop(conn);
    paths
}

fn version_2_with_candidate(dir: &Path) -> DataPaths {
    let paths = paths_in(dir);
    paths.ensure_dirs().unwrap();
    let conn = Connection::open(&paths.db_path).unwrap();
    migrate(&conn).unwrap();
    insert_company(&conn);
    insert_simple(&conn, "tracked", "new", 1, None);
    insert_simple(&conn, "legacy", "new", 0, None);
    conn.execute(
        "INSERT INTO company_stability_backfill_conflicts
         (company_id, company_name, values_json, reported, created_at)
         VALUES ('co', 'Acme', '[1,5]', 0, '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    conn.execute_batch("CREATE TABLE pad (v BLOB)").unwrap();
    conn.execute("INSERT INTO pad VALUES (zeroblob(200000))", [])
        .unwrap();
    conn.execute("DELETE FROM pad", []).unwrap();
    seal(&conn);
    drop(conn);
    paths
}

fn run(
    paths: &DataPaths,
    args: &WatchPruneArgs,
    json: bool,
    quiet: bool,
    terminal: bool,
) -> AppResult<()> {
    handle_watch_prune_with(paths, args, json, quiet, terminal, refuse_read)
}

#[test]
fn version_1_preview_treats_rows_as_legacy_and_does_not_migrate() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_1_fixture(dir.path());
    let before = snap(&paths);
    assert_eq!(before.version, 1);
    assert!(!before.has_edit_column);
    assert!(!before.has_tombstones);
    assert_eq!(before.reported, vec![("co".to_string(), 0)]);

    let summary_err = run(
        &paths,
        &parse_prune(&["watches", "prune", "--dry-run", "--vacuum"]),
        false,
        false,
        false,
    );
    assert!(summary_err.is_ok(), "{summary_err:?}");
    let after_default = snap(&paths);
    assert_eq!(after_default.bytes, before.bytes);
    assert_eq!(after_default.version, 1);
    assert_eq!(after_default.schema, before.schema);
    assert_eq!(after_default.jobs, before.jobs);
    assert_eq!(after_default.reported, before.reported);
    assert_eq!(after_default.entries, before.entries);
    assert!(!after_default.has_edit_column);
    assert!(!paths.data_dir.join("backups").exists());
    assert!(!paths.jobs_csv_path.exists());
    assert!(!paths.db_path.with_extension("db.migration.lock").exists());
    let lock = format!("{}.migration.lock", paths.db_path.display());
    assert!(!Path::new(&lock).exists());

    let conn = open_watch_prune_preview(&paths).unwrap();
    let hidden = build_watch_prune_plan(
        &conn,
        &WatchPruneFilter::from_args(&parse_prune(&["watches", "prune", "--dry-run"]), Utc::now()),
        true,
    )
    .unwrap();
    assert!(hidden.candidates.is_empty());
    assert_eq!(hidden.summary.deleted.new, 0);
    assert_eq!(hidden.summary.deleted.dismissed, 0);
    assert!(hidden.summary.warnings.is_empty());
    let protected_ids: BTreeSet<_> = hidden
        .summary
        .protected
        .rows
        .iter()
        .map(|row| row.id.as_str())
        .collect();
    assert!(protected_ids.contains("legacy-ok"));
    assert!(protected_ids.contains("legacy-noted"));

    let opted = build_watch_prune_plan(
        &conn,
        &WatchPruneFilter::from_args(
            &parse_prune(&["watches", "prune", "--include-legacy", "--dry-run"]),
            Utc::now(),
        ),
        true,
    )
    .unwrap();
    drop(conn);
    assert_eq!(
        opted
            .candidates
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        vec!["legacy-ok"]
    );
    assert_eq!(opted.summary.warnings, vec![LEGACY_EDIT_WARNING]);
    assert!(opted
        .summary
        .protected
        .rows
        .iter()
        .any(|row| row.id == "legacy-noted"
            && row.company_name == "Acme"
            && row.disposition == "dismissed"));
    assert_eq!(snap(&paths).bytes, before.bytes);
}

#[test]
fn version_2_preview_uses_the_edit_tracking_column() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let before = snap(&paths);
    assert_eq!(before.version, crate::db::SCHEMA_VERSION);
    assert!(before.has_edit_column);

    let conn = open_watch_prune_preview(&paths).unwrap();
    let plan = build_watch_prune_plan(
        &conn,
        &WatchPruneFilter::from_args(&parse_prune(&["watches", "prune"]), Utc::now()),
        true,
    )
    .unwrap();
    drop(conn);
    assert_eq!(
        plan.candidates
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        vec!["tracked"]
    );
    assert!(plan
        .summary
        .protected
        .rows
        .iter()
        .any(|row| row.id == "legacy" && row.disposition == "new"));
    assert!(plan.summary.warnings.is_empty());
    assert_eq!(snap(&paths).reported, vec![("co".to_string(), 0)]);
    assert_eq!(snap(&paths).bytes, before.bytes);
}

#[test]
fn missing_database_and_unsupported_version_are_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let missing_parent = dir.path().join("no-such-dir");
    let missing = DataPaths::from_data_dir(missing_parent.clone());
    let err = run(
        &missing,
        &parse_prune(&["watches", "prune", "--dry-run"]),
        false,
        true,
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("does not create a database"));
    assert!(!missing_parent.exists());
    assert!(!missing.db_path.exists());

    let recovery_err = run(
        &missing,
        &parse_prune(&["watches", "prune", "--refresh-csv-only"]),
        true,
        true,
        false,
    )
    .unwrap_err();
    assert!(recovery_err
        .to_string()
        .contains("does not create a database"));
    assert!(!crate::cli::suppresses_followup_json_error(
        &recovery_err.code_parts().code
    ));
    assert!(!missing_parent.exists());
    let vacuum_err = run(
        &missing,
        &parse_prune(&["watches", "prune", "--vacuum-only", "--yes"]),
        false,
        true,
        true,
    )
    .unwrap_err();
    assert!(vacuum_err
        .to_string()
        .contains("does not create a database"));
    assert!(!missing_parent.exists());

    let paths = paths_in(dir.path());
    paths.ensure_dirs().unwrap();
    let conn = Connection::open(&paths.db_path).unwrap();
    conn.execute_batch("CREATE TABLE sentinel (id INTEGER); INSERT INTO sentinel VALUES (1);")
        .unwrap();
    seal(&conn);
    drop(conn);
    let before = std::fs::read(&paths.db_path).unwrap();
    let err = run(
        &paths,
        &parse_prune(&["watches", "prune"]),
        false,
        true,
        false,
    )
    .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("not supported"), "{text}");
    assert!(text.contains("compatible build"), "{text}");
    assert!(text.contains("upgrade the database separately"), "{text}");
    assert_eq!(std::fs::read(&paths.db_path).unwrap(), before);
    let conn = Connection::open(&paths.db_path).unwrap();
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    let sentinel: i64 = conn
        .query_row("SELECT COUNT(*) FROM sentinel", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 0);
    assert_eq!(sentinel, 1);
    assert!(conn.prepare("SELECT id FROM jobs").err().is_some());
    drop(conn);
    let conn = Connection::open(&paths.db_path).unwrap();
    migrate(&conn).unwrap();
    let newer = crate::db::SCHEMA_VERSION + 1;
    conn.pragma_update(None, "user_version", newer).unwrap();
    seal(&conn);
    drop(conn);
    let before = snap(&paths);
    let err = run(
        &paths,
        &parse_prune(&["watches", "prune", "--dry-run"]),
        false,
        true,
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains(&newer.to_string()));
    let after = snap(&paths);
    assert_eq!(after.bytes, before.bytes);
    assert_eq!(after.version, newer);
    assert_eq!(after.schema, before.schema);
}

#[test]
fn dry_run_and_refusal_write_nothing_and_no_backup_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let before = snap(&paths);
    let free_before = {
        let conn = Connection::open(&paths.db_path).unwrap();
        maintenance::footprint(&conn).unwrap().freelist_bytes
    };
    assert!(free_before > 0, "fixture should have free pages");

    run(
        &paths,
        &parse_prune(&["watches", "prune", "--dry-run", "--vacuum"]),
        true,
        true,
        false,
    )
    .unwrap();
    let after_dry = snap(&paths);
    assert_eq!(after_dry.bytes, before.bytes);
    assert_eq!(after_dry.jobs, before.jobs);
    assert_eq!(after_dry.reported, before.reported);
    assert!(!paths.data_dir.join("backups").exists());
    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(
        maintenance::footprint(&conn).unwrap().freelist_bytes,
        free_before
    );
    drop(conn);

    let refused = run(
        &paths,
        &parse_prune(&["watches", "prune"]),
        false,
        false,
        false,
    )
    .unwrap_err();
    let refusal = refused.to_string();
    assert!(refusal.contains("without --yes"), "{refusal}");
    assert!(
        refusal.contains("Would delete 1 new and 0 dismissed"),
        "{refusal}"
    );
    assert!(
        refusal.contains("Protected: 1 new, 0 dismissed"),
        "{refusal}"
    );
    assert!(refusal.contains("Add --yes to the original command"));
    assert!(!refusal.contains("jt watches prune --yes"));
    assert!(!refusal.contains("tracked"));
    assert!(!refusal.contains("Title tracked"));
    assert!(!refusal.contains(LEGACY_EDIT_WARNING));
    assert_eq!(snap(&paths).bytes, before.bytes);

    let quiet_refusal = run(
        &paths,
        &parse_prune(&["watches", "prune"]),
        false,
        true,
        true,
    )
    .unwrap_err();
    assert!(quiet_refusal.to_string().contains("without --yes"));
    assert_eq!(snap(&paths).bytes, before.bytes);

    let json_refusal = run(
        &paths,
        &parse_prune(&["watches", "prune"]),
        true,
        false,
        true,
    )
    .unwrap_err();
    assert!(json_refusal.to_string().contains("without --yes"));

    let legacy_refusal = run(
        &paths,
        &parse_prune(&["watches", "prune", "--include-legacy"]),
        false,
        true,
        false,
    )
    .unwrap_err();
    let legacy_text = legacy_refusal.to_string();
    assert!(legacy_text.contains(LEGACY_EDIT_WARNING), "{legacy_text}");
    assert!(
        legacy_text.contains("Would delete 2 new and 0 dismissed"),
        "{legacy_text}"
    );

    let interactive_no = handle_watch_prune_with(
        &paths,
        &parse_prune(&["watches", "prune"]),
        false,
        false,
        true,
        || Ok("n\n".to_string()),
    )
    .unwrap_err();
    assert!(interactive_no.to_string().contains("cancelled"));
    assert_eq!(snap(&paths).jobs, before.jobs);
    assert_eq!(snap(&paths).bytes, before.bytes);

    run(
        &paths,
        &parse_prune(&["watches", "prune", "--yes", "--vacuum", "--no-backup"]),
        true,
        true,
        false,
    )
    .unwrap();
    let after_yes = snap(&paths);
    assert_eq!(after_yes.version, crate::db::SCHEMA_VERSION);
    assert_eq!(after_yes.jobs, vec!["legacy".to_string()]);
    assert_eq!(after_yes.reported, vec![("co".to_string(), 0)]);
    assert!(!paths.data_dir.join("backups").exists());
    assert!(paths.jobs_csv_path.exists());
    let conn = Connection::open(&paths.db_path).unwrap();
    let tombstones: i64 = conn
        .query_row("SELECT COUNT(*) FROM watch_prune_tombstones", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(tombstones, 1);
    let footprint = maintenance::footprint(&conn).unwrap();
    assert_eq!(
        footprint.freelist_bytes, 0,
        "explicit --vacuum reclaims free pages, freelist was {}",
        footprint.freelist_bytes
    );
    assert!(
        maintenance::get_setting(&conn, maintenance::LAST_VACUUM_KEY)
            .unwrap()
            .is_none()
    );
    assert!(maintenance::get_setting(&conn, maintenance::LAST_PRUNE_KEY)
        .unwrap()
        .is_none());
    drop(conn);
}

#[test]
fn zero_candidates_succeed_without_yes_or_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_1_fixture(dir.path());
    let before = snap(&paths);
    run(
        &paths,
        &parse_prune(&["watches", "prune"]),
        true,
        true,
        false,
    )
    .unwrap();
    let summary = summary_object(&take_watch_prune_stdout().unwrap());
    assert_eq!(summary["dryRun"], false);
    assert!(summary["after"].is_object());
    assert_eq!(summary["after"], summary["before"]);
    let after = snap(&paths);
    assert_eq!(after.version, 1);
    assert_eq!(after.bytes, before.bytes);
    assert_eq!(after.schema, before.schema);
    assert!(!after.has_edit_column);
    assert_eq!(after.reported, before.reported);

    let empty_dir = tempfile::tempdir().unwrap();
    let empty = paths_in(empty_dir.path());
    empty.ensure_dirs().unwrap();
    let conn = Connection::open(&empty.db_path).unwrap();
    migrate(&conn).unwrap();
    seal(&conn);
    drop(conn);
    let before_empty = snap(&empty);
    run(
        &empty,
        &parse_prune(&["watches", "prune", "--vacuum"]),
        false,
        true,
        false,
    )
    .unwrap();
    assert_eq!(snap(&empty).bytes, before_empty.bytes);
    assert_eq!(snap(&empty).version, crate::db::SCHEMA_VERSION);
}

#[test]
fn version_1_confirmed_include_legacy_migrates_then_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_1_fixture(dir.path());
    let before = snap(&paths);

    run(
        &paths,
        &parse_prune(&["watches", "prune", "--include-legacy", "--dry-run"]),
        false,
        true,
        false,
    )
    .unwrap();
    assert_eq!(snap(&paths).version, 1);
    assert_eq!(snap(&paths).bytes, before.bytes);

    let refused = run(
        &paths,
        &parse_prune(&["watches", "prune", "--include-legacy"]),
        false,
        true,
        false,
    )
    .unwrap_err();
    assert!(refused.to_string().contains("without --yes"));
    assert!(refused.to_string().contains(LEGACY_EDIT_WARNING));
    let after_refusal = snap(&paths);
    assert_eq!(after_refusal.version, 1);
    assert_eq!(after_refusal.bytes, before.bytes);
    assert!(!after_refusal.has_edit_column);
    assert!(!after_refusal.has_tombstones);

    let args = parse_prune(&["watches", "prune", "--include-legacy", "--yes"]);
    let plan = preview_plan(&paths, &args);
    let summary = execute_confirmed_watch_prune(&paths, &args, &plan).unwrap();
    assert!(!summary.dry_run);
    assert_eq!(summary.deleted.new, 1);
    assert_eq!(summary.deleted.dismissed, 0);
    assert_eq!(summary.total_deleted, 1);
    assert_eq!(summary.skipped_after_confirmation, 0);
    assert!(!summary.vacuumed);
    assert!(summary.post_commit_errors.is_empty());
    assert_eq!(summary.warnings, vec![LEGACY_EDIT_WARNING.to_string()]);
    assert!(summary.after.is_some());
    assert_eq!(summary.protected.dismissed, 1);
    assert!(summary
        .protected
        .rows
        .iter()
        .any(|row| row.id == "legacy-noted" && row.disposition == "dismissed"));
    let after = snap(&paths);
    assert_eq!(after.version, crate::db::SCHEMA_VERSION);
    assert!(after.has_edit_column);
    assert!(after.has_tombstones);
    assert_eq!(after.jobs, vec!["legacy-noted".to_string()]);
    assert_eq!(after.reported, vec![("co".to_string(), 0)]);
    assert!(paths.jobs_csv_path.exists());
    let backups = backup_files(&paths);
    assert_eq!(backups.len(), 1, "{backups:?}");
    assert_eq!(
        summary
            .backup_path
            .as_deref()
            .map(Path::new)
            .and_then(Path::file_name),
        backups[0].file_name()
    );
    let backup = Connection::open(backups[0].as_path()).unwrap();
    let backed_jobs = job_ids(&backup);
    assert!(backed_jobs.contains(&"legacy-ok".to_string()));
    assert!(backed_jobs.contains(&"legacy-noted".to_string()));
    let backed_tombstones: i64 = backup
        .query_row("SELECT COUNT(*) FROM watch_prune_tombstones", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(backed_tombstones, 0);
    drop(backup);
    let conn = Connection::open(&paths.db_path).unwrap();
    let tombstone: (String, String, Option<String>, String) = conn
        .query_row(
            "SELECT canonical_url, disposition, source_external_id, company_id
             FROM watch_prune_tombstones",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(tombstone.0, "https://example.test/legacy-ok");
    assert_eq!(tombstone.1, "new");
    assert_eq!(tombstone.2, None);
    assert_eq!(tombstone.3, "co");
}

fn backup_files(paths: &DataPaths) -> Vec<std::path::PathBuf> {
    let dir = paths.data_dir.join("backups");
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

fn job_ids(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT id FROM jobs ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn preview_plan(paths: &DataPaths, args: &WatchPruneArgs) -> WatchPrunePlan {
    let conn = open_watch_prune_preview(paths).unwrap();
    build_watch_prune_plan(
        &conn,
        &WatchPruneFilter::from_args(args, Utc::now()),
        args.dry_run,
    )
    .unwrap()
}

fn insert_company_id(conn: &Connection, id: &str, name: &str) {
    conn.execute(
        "INSERT INTO companies (id, name, created_at, updated_at)
         VALUES (?1, ?2, '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z')",
        params![id, name],
    )
    .unwrap();
}

fn insert_watch(conn: &Connection, company_id: &str) {
    conn.execute(
        "INSERT INTO company_watches (
            id, company_id, provider, board_slug, consecutive_sync_failures,
            created_at, updated_at
         ) VALUES (
            ?1, ?2, 'greenhouse', 'acme', 0,
            '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z'
         )",
        params![format!("watch-{company_id}"), company_id],
    )
    .unwrap();
}

fn insert_prune_job(
    conn: &Connection,
    id: &str,
    company_id: &str,
    source: &str,
    disposition: Option<&str>,
    status: &str,
    tracked: i64,
    notes: Option<&str>,
    external_id: Option<&str>,
    canonical_url: &str,
) {
    conn.execute(
        "INSERT INTO jobs (
            id, company_id, title, url, canonical_url, source_external_id, status,
            posting_state, source, watch_disposition, is_favorite, is_new_from_watch,
            missing_from_sync_count, watch_prune_edit_tracked, notes, created_at, updated_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?4, ?5, ?6,
            'unknown', ?7, ?8, 0, ?9,
            0, ?10, ?11, '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z'
         )",
        params![
            id,
            company_id,
            format!("Title {id}"),
            canonical_url,
            external_id,
            status,
            source,
            disposition,
            if disposition.is_some() { 1 } else { 0 },
            tracked,
            notes,
        ],
    )
    .unwrap();
}

fn open_migrated(dir: &Path) -> (DataPaths, Connection) {
    let paths = paths_in(dir);
    paths.ensure_dirs().unwrap();
    let conn = Connection::open(&paths.db_path).unwrap();
    migrate(&conn).unwrap();
    (paths, conn)
}

fn count_sql(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[test]
fn confirmed_prune_deletes_frozen_rows_and_snapshots_the_pre_delete_state() {
    let dir = tempfile::tempdir().unwrap();
    let (paths, conn) = open_migrated(dir.path());
    insert_company_id(&conn, "co", "Acme");
    insert_company_id(&conn, "solo", "Solo Co");
    insert_watch(&conn, "co");
    insert_prune_job(
        &conn,
        "delete-new",
        "co",
        "greenhouse",
        Some("new"),
        "wishlist",
        1,
        None,
        Some("ext-new"),
        "https://boards.example/delete-new",
    );
    insert_prune_job(
        &conn,
        "delete-dismissed",
        "co",
        "greenhouse",
        Some("dismissed"),
        "wishlist",
        1,
        None,
        Some("ext-dis"),
        "https://boards.example/delete-dismissed",
    );
    insert_prune_job(
        &conn,
        "delete-solo",
        "solo",
        "lever",
        Some("new"),
        "wishlist",
        1,
        None,
        None,
        "https://boards.example/delete-solo",
    );
    insert_prune_job(
        &conn,
        "keep-saved",
        "co",
        "greenhouse",
        Some("saved"),
        "wishlist",
        1,
        None,
        None,
        "https://boards.example/keep-saved",
    );
    insert_prune_job(
        &conn,
        "keep-manual",
        "co",
        "manual",
        Some("new"),
        "wishlist",
        1,
        None,
        None,
        "https://boards.example/keep-manual",
    );
    insert_prune_job(
        &conn,
        "keep-archived",
        "co",
        "greenhouse",
        Some("new"),
        "archived",
        1,
        None,
        None,
        "https://boards.example/keep-archived",
    );
    insert_prune_job(
        &conn,
        "keep-noted",
        "co",
        "greenhouse",
        Some("new"),
        "wishlist",
        1,
        Some("keep me"),
        None,
        "https://boards.example/keep-noted",
    );
    conn.execute(
        "INSERT INTO job_events (id, job_id, type, note, occurred_at)
         VALUES ('ev-new', 'delete-new', 'discovered_from_watch', NULL, '2020-01-01T00:00:00.000Z'),
                ('ev-dis', 'delete-dismissed', 'dismissed_from_watch', NULL, '2020-01-01T00:00:00.000Z'),
                ('ev-saved', 'keep-saved', 'discovered_from_watch', NULL, '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO runs (id, run_type, status, trigger, owner_pid, owns_runner_lock,
                           started_at, stages_json, updated_at)
         VALUES ('run-1', 'posting_check', 'completed', 'desktop', 1, 0,
                 '2020-01-01T00:00:00.000Z', '[]', '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO run_postings (
            run_id, job_id, ordinal, job_title, company_name, posting_url,
            state_at_start, status, posting_state
         ) VALUES (
            'run-1', 'delete-new', 0, 'Title delete-new', 'Acme',
            'https://boards.example/delete-new', 'unknown', 'completed', 'active'
         )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO posting_check_evidence (
            id, run_id, job_id, kind, attempted_at, posting_state, reason_code, reason,
            evidence_version, evidence_json, created_at
         ) VALUES (
            'pce-1', 'run-1', 'delete-new', 'authoritative', '2020-01-01T00:00:00.000Z',
            'active', 'provider_listed_open', 'Open', 1, '{}', '2020-01-01T00:00:00.000Z'
         )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO documents (
            id, original_filename, stored_filename, mime_type, checksum, size_bytes, imported_at
         ) VALUES (
            'doc-saved', 'resume.pdf', 'resume.pdf', 'application/pdf', 'doc-saved', 12,
            '2020-01-01T00:00:00.000Z'
         )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO job_documents (id, job_id, document_id, kind, used_at)
         VALUES ('link-saved', 'keep-saved', 'doc-saved', 'resume', '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO company_stability_backfill_conflicts
         (company_id, company_name, values_json, reported, created_at)
         VALUES ('co', 'Acme', '[1,5]', 0, '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    conn.execute_batch("CREATE TABLE pad (v BLOB)").unwrap();
    conn.execute("INSERT INTO pad VALUES (zeroblob(200000))", [])
        .unwrap();
    conn.execute("DELETE FROM pad", []).unwrap();
    seal(&conn);
    drop(conn);

    let args = parse_prune(&["watches", "prune", "--yes", "--vacuum"]);
    let plan = preview_plan(&paths, &args);
    let summary = execute_confirmed_watch_prune(&paths, &args, &plan).unwrap();
    assert!(!summary.dry_run);
    assert_eq!(summary.mode, WatchPruneMode::Prune);
    assert!(!summary.include_legacy);
    assert!(summary.warnings.is_empty());
    assert_eq!(summary.deleted.new, 2);
    assert_eq!(summary.deleted.dismissed, 1);
    assert_eq!(summary.total_deleted, 3);
    assert_eq!(summary.skipped_after_confirmation, 0);
    assert_eq!(summary.protected.new, 2);
    assert_eq!(summary.protected.dismissed, 0);
    assert!(summary.vacuumed);
    assert!(summary.post_commit_errors.is_empty());
    assert!(summary.after.is_some());
    assert!(summary.backup_path.is_some());
    let human = format_watch_prune_human(&summary);
    assert!(human.contains("Deleted new: 2"), "{human}");
    assert!(human.contains("Deleted dismissed: 1"), "{human}");
    assert!(human.contains("VACUUM: completed"), "{human}");
    assert!(!human.contains("nothing was written"), "{human}");
    emit_summary(&summary, false, true);
    assert!(take_watch_prune_stdout().is_none());
    emit_summary(&summary, true, true);
    assert!(take_watch_prune_stdout().unwrap().starts_with('{'));
    let value = serde_json::to_value(&summary).unwrap();
    assert_eq!(value["dryRun"], false);
    assert_eq!(value["vacuumed"], true);
    assert_eq!(value["postCommitErrors"], json!([]));
    assert!(value["backupPath"].is_string());
    assert!(value["after"].is_object());

    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(
        job_ids(&conn),
        vec![
            "keep-archived".to_string(),
            "keep-manual".to_string(),
            "keep-noted".to_string(),
            "keep-saved".to_string(),
        ]
    );
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM companies WHERE id = 'co'"),
        1
    );
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM companies WHERE id = 'solo'"),
        0
    );
    assert_eq!(
        count_sql(
            &conn,
            "SELECT COUNT(*) FROM company_watches WHERE company_id = 'co'"
        ),
        1
    );
    assert_eq!(
        count_sql(
            &conn,
            "SELECT COUNT(*) FROM job_events WHERE job_id = 'delete-new'"
        ),
        0
    );
    assert_eq!(
        count_sql(
            &conn,
            "SELECT COUNT(*) FROM job_events WHERE job_id = 'keep-saved'"
        ),
        1
    );
    assert_eq!(
        count_sql(
            &conn,
            "SELECT COUNT(*) FROM posting_check_evidence WHERE job_id = 'delete-new'"
        ),
        0
    );
    assert_eq!(
        count_sql(
            &conn,
            "SELECT COUNT(*) FROM run_postings WHERE job_id = 'delete-new'"
        ),
        1
    );
    assert_eq!(
        count_sql(
            &conn,
            "SELECT COUNT(*) FROM job_documents WHERE job_id = 'keep-saved'"
        ),
        1
    );
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        3
    );
    let tombstone: (Option<String>, String, String) = conn
        .query_row(
            "SELECT source_external_id, company_id, disposition
             FROM watch_prune_tombstones WHERE canonical_url = ?1",
            params!["https://boards.example/delete-new"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(tombstone.0.as_deref(), Some("ext-new"));
    assert_eq!(tombstone.1, "co");
    assert_eq!(tombstone.2, "new");
    let solo_tombstone: (Option<String>, Option<String>, String) = conn
        .query_row(
            "SELECT source, source_external_id, disposition
             FROM watch_prune_tombstones WHERE canonical_url = ?1",
            params!["https://boards.example/delete-solo"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(solo_tombstone.0.as_deref(), Some("lever"));
    assert_eq!(solo_tombstone.1, None);
    assert_eq!(solo_tombstone.2, "new");
    let reported: i64 = conn
        .query_row(
            "SELECT reported FROM company_stability_backfill_conflicts WHERE company_id = 'co'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reported, 0);
    let freelist = maintenance::footprint(&conn).unwrap().freelist_bytes;
    assert_eq!(freelist, 0, "explicit --vacuum reclaims free pages");
    assert!(paths.jobs_csv_path.exists());
    assert!(
        maintenance::get_setting(&conn, maintenance::LAST_VACUUM_KEY)
            .unwrap()
            .is_none()
    );
    assert!(maintenance::get_setting(&conn, maintenance::LAST_PRUNE_KEY)
        .unwrap()
        .is_none());
    drop(conn);

    let backups = backup_files(&paths);
    assert_eq!(backups.len(), 1, "{backups:?}");
    let backup = Connection::open(&backups[0]).unwrap();
    let backed = job_ids(&backup);
    for id in [
        "delete-new",
        "delete-dismissed",
        "delete-solo",
        "keep-saved",
    ] {
        assert!(backed.iter().any(|job| job == id), "{backed:?}");
    }
    assert_eq!(
        count_sql(&backup, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        0
    );
}

#[test]
fn revalidation_drops_changed_rows_and_ignores_newly_eligible_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (paths, conn) = open_migrated(dir.path());
    insert_company_id(&conn, "co", "Acme");
    insert_watch(&conn, "co");
    for id in [
        "protect-me",
        "status-me",
        "change-me",
        "to-saved",
        "delete-me",
    ] {
        insert_prune_job(
            &conn,
            id,
            "co",
            "greenhouse",
            Some("new"),
            "wishlist",
            1,
            None,
            None,
            &format!("https://boards.example/{id}"),
        );
    }
    seal(&conn);
    drop(conn);

    let args = parse_prune(&["watches", "prune", "--yes"]);
    let plan = preview_plan(&paths, &args);
    let mut frozen: Vec<_> = plan.candidates.iter().map(|row| row.id.as_str()).collect();
    frozen.sort();
    assert_eq!(
        frozen,
        vec![
            "change-me",
            "delete-me",
            "protect-me",
            "status-me",
            "to-saved"
        ]
    );

    let conn = Connection::open(&paths.db_path).unwrap();
    conn.execute(
        "UPDATE jobs SET notes = 'user note' WHERE id = 'protect-me'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE jobs SET status = 'applied' WHERE id = 'status-me'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE jobs SET watch_disposition = 'dismissed' WHERE id = 'change-me'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE jobs SET watch_disposition = 'saved' WHERE id = 'to-saved'",
        [],
    )
    .unwrap();
    insert_prune_job(
        &conn,
        "late-me",
        "co",
        "ashby",
        Some("new"),
        "wishlist",
        1,
        None,
        Some("late-ext"),
        "https://boards.example/late-me",
    );
    drop(conn);

    let summary = execute_confirmed_watch_prune(&paths, &args, &plan).unwrap();
    assert_eq!(summary.total_deleted, 1);
    assert_eq!(summary.deleted.new, 1);
    assert_eq!(summary.deleted.dismissed, 0);
    assert_eq!(summary.skipped_after_confirmation, 4);
    assert_eq!(summary.protected.new, 2);
    let mut protected: Vec<_> = summary
        .protected
        .rows
        .iter()
        .map(|row| row.id.as_str())
        .collect();
    protected.sort();
    assert_eq!(protected, vec!["protect-me", "status-me"]);
    assert!(summary.backup_path.is_some());

    let conn = Connection::open(&paths.db_path).unwrap();
    let live = job_ids(&conn);
    for id in [
        "protect-me",
        "status-me",
        "change-me",
        "to-saved",
        "late-me",
    ] {
        assert!(live.iter().any(|job| job == id), "{live:?}");
    }
    assert!(!live.iter().any(|job| job == "delete-me"));
    let change: String = conn
        .query_row(
            "SELECT watch_disposition FROM jobs WHERE id = 'change-me'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(change, "dismissed");
    let saved: String = conn
        .query_row(
            "SELECT watch_disposition FROM jobs WHERE id = 'to-saved'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(saved, "saved");
    let tombstones: Vec<String> = conn
        .prepare("SELECT canonical_url FROM watch_prune_tombstones ORDER BY canonical_url")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        tombstones,
        vec!["https://boards.example/delete-me".to_string()]
    );
    drop(conn);

    let backup = Connection::open(backup_files(&paths)[0].as_path()).unwrap();
    let backed = job_ids(&backup);
    assert!(backed.iter().any(|job| job == "delete-me"), "{backed:?}");
    assert!(backed.iter().any(|job| job == "late-me"), "{backed:?}");
    assert!(backed.iter().any(|job| job == "change-me"), "{backed:?}");
    assert_eq!(
        count_sql(&backup, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        0
    );
    let backed_notes: Option<String> = backup
        .query_row(
            "SELECT notes FROM jobs WHERE id = 'protect-me'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(backed_notes.as_deref(), Some("user note"));
}

#[test]
fn all_frozen_rows_failing_revalidation_skips_backup_and_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let (paths, conn) = open_migrated(dir.path());
    insert_company_id(&conn, "co", "Acme");
    insert_prune_job(
        &conn,
        "protect-me",
        "co",
        "greenhouse",
        Some("new"),
        "wishlist",
        1,
        None,
        None,
        "https://boards.example/protect-me",
    );
    conn.execute(
        "INSERT INTO company_stability_backfill_conflicts
         (company_id, company_name, values_json, reported, created_at)
         VALUES ('co', 'Acme', '[1,5]', 0, '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    seal(&conn);
    drop(conn);

    let args = parse_prune(&["watches", "prune", "--yes"]);
    let plan = preview_plan(&paths, &args);
    assert_eq!(plan.candidates.len(), 1);
    let conn = Connection::open(&paths.db_path).unwrap();
    conn.execute(
        "UPDATE jobs SET notes = 'kept after preview' WHERE id = 'protect-me'",
        [],
    )
    .unwrap();
    drop(conn);

    let summary = execute_confirmed_watch_prune(&paths, &args, &plan).unwrap();
    assert!(!summary.dry_run);
    assert_eq!(summary.total_deleted, 0);
    assert_eq!(summary.deleted.new, 0);
    assert_eq!(summary.skipped_after_confirmation, 1);
    assert!(summary.backup_path.is_none());
    assert!(!summary.vacuumed);
    assert!(summary.after.is_some());
    let human = format_watch_prune_human(&summary);
    assert!(human.contains("nothing was written"), "{human}");
    assert!(human.contains("Skipped after confirmation: 1"), "{human}");
    assert!(backup_files(&paths).is_empty());
    assert!(!paths.jobs_csv_path.exists());

    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(job_ids(&conn), vec!["protect-me".to_string()]);
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        0
    );
    let reported: i64 = conn
        .query_row(
            "SELECT reported FROM company_stability_backfill_conflicts WHERE company_id = 'co'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reported, 0);
}

#[test]
fn interactive_yes_deletes_and_quiet_json_does_not_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    handle_watch_prune_with(
        &paths,
        &parse_prune(&["watches", "prune"]),
        false,
        false,
        true,
        || Ok("yes\n".to_string()),
    )
    .unwrap();
    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(job_ids(&conn), vec!["legacy".to_string()]);
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        1
    );
    drop(conn);
    assert_eq!(backup_files(&paths).len(), 1);

    let quiet_dir = tempfile::tempdir().unwrap();
    let quiet_paths = version_2_with_candidate(quiet_dir.path());
    run(
        &quiet_paths,
        &parse_prune(&["watches", "prune", "--yes", "--no-backup"]),
        true,
        true,
        false,
    )
    .unwrap();
    let conn = Connection::open(&quiet_paths.db_path).unwrap();
    assert_eq!(job_ids(&conn), vec!["legacy".to_string()]);
    assert!(backup_files(&quiet_paths).is_empty());
}

#[test]
fn backup_failure_rolls_back_and_keeps_the_previous_backup() {
    let dir = tempfile::tempdir().unwrap();
    let (paths, conn) = open_migrated(dir.path());
    insert_company_id(&conn, "co", "Acme");
    insert_prune_job(
        &conn,
        "delete-me",
        "co",
        "greenhouse",
        Some("new"),
        "wishlist",
        1,
        None,
        Some("ext-1"),
        "https://boards.example/delete-me",
    );
    seal(&conn);
    drop(conn);

    let backup_dir = paths.data_dir.join("backups");
    std::fs::create_dir_all(&backup_dir).unwrap();
    let previous = backup_dir.join("job-tracker-2020-01-01T00-00-00Z.db");
    std::fs::write(&previous, b"keep-me").unwrap();
    std::fs::write(backup_dir.join("keep.txt"), b"notes").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&backup_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    struct ResetMode<'a>(&'a std::path::Path);
    impl Drop for ResetMode<'_> {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
    }
    let _reset = ResetMode(&backup_dir);

    let args = parse_prune(&["watches", "prune", "--yes"]);
    let plan = preview_plan(&paths, &args);
    let err = execute_confirmed_watch_prune(&paths, &args, &plan).unwrap_err();
    let message = err.to_string();
    assert!(message.to_ascii_lowercase().contains("backup"), "{message}");

    assert_eq!(std::fs::read(&previous).unwrap(), b"keep-me");
    assert_eq!(
        std::fs::read(backup_dir.join("keep.txt")).unwrap(),
        b"notes"
    );
    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(job_ids(&conn), vec!["delete-me".to_string()]);
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        0
    );
}

#[test]
fn mid_batch_failure_rolls_back_tombstones_and_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let (paths, conn) = open_migrated(dir.path());
    insert_company_id(&conn, "co", "Acme");
    insert_watch(&conn, "co");
    for id in ["delete-a", "delete-b"] {
        insert_prune_job(
            &conn,
            id,
            "co",
            "greenhouse",
            Some("new"),
            "wishlist",
            1,
            None,
            None,
            &format!("https://boards.example/{id}"),
        );
    }
    conn.execute(
        "INSERT INTO job_events (id, job_id, type, note, occurred_at)
         VALUES ('ev-a', 'delete-a', 'discovered_from_watch', NULL, '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    conn.execute_batch(
        "CREATE TRIGGER watch_prune_tombstone_fail_second
         BEFORE INSERT ON watch_prune_tombstones
         WHEN (SELECT COUNT(*) FROM watch_prune_tombstones) >= 1
         BEGIN
           SELECT RAISE(ABORT, 'injected tombstone failure');
         END;",
    )
    .unwrap();
    seal(&conn);
    drop(conn);

    let args = parse_prune(&["watches", "prune", "--yes", "--no-backup"]);
    let plan = preview_plan(&paths, &args);
    assert_eq!(plan.candidates.len(), 2);
    let err = execute_confirmed_watch_prune(&paths, &args, &plan).unwrap_err();
    assert!(
        err.to_string().contains("injected tombstone failure"),
        "{err}"
    );
    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(
        job_ids(&conn),
        vec!["delete-a".to_string(), "delete-b".to_string()]
    );
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        0
    );
    assert_eq!(
        count_sql(
            &conn,
            "SELECT COUNT(*) FROM job_events WHERE job_id = 'delete-a'"
        ),
        1
    );
    assert!(backup_files(&paths).is_empty());
}

#[test]
fn tombstone_upsert_is_idempotent_for_the_same_canonical_url() {
    let dir = tempfile::tempdir().unwrap();
    let (paths, conn) = open_migrated(dir.path());
    insert_company_id(&conn, "co", "Acme");
    insert_watch(&conn, "co");
    insert_prune_job(
        &conn,
        "first",
        "co",
        "greenhouse",
        Some("new"),
        "wishlist",
        1,
        None,
        Some("111"),
        "https://boards.example/same-role",
    );
    seal(&conn);
    drop(conn);

    let args = parse_prune(&["watches", "prune", "--yes", "--no-backup"]);
    let plan = preview_plan(&paths, &args);
    execute_confirmed_watch_prune(&paths, &args, &plan).unwrap();

    let conn = Connection::open(&paths.db_path).unwrap();
    conn.execute(
        "UPDATE watch_prune_tombstones
         SET pruned_at = '2000-01-01T00:00:00.000Z',
             source_external_id = 'old',
             disposition = 'new'
         WHERE canonical_url = 'https://boards.example/same-role'",
        [],
    )
    .unwrap();
    insert_prune_job(
        &conn,
        "second",
        "co",
        "lever",
        Some("dismissed"),
        "wishlist",
        1,
        None,
        Some("222"),
        "https://boards.example/same-role",
    );
    drop(conn);

    let again = parse_prune(&["watches", "prune", "--yes", "--no-backup"]);
    let plan = preview_plan(&paths, &again);
    assert_eq!(
        plan.candidates
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        vec!["second"]
    );
    let summary = execute_confirmed_watch_prune(&paths, &again, &plan).unwrap();
    assert_eq!(summary.total_deleted, 1);
    assert_eq!(summary.deleted.dismissed, 1);
    assert!(backup_files(&paths).is_empty());

    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        1
    );
    let row: (Option<String>, Option<String>, String, String, String) = conn
        .query_row(
            "SELECT source, source_external_id, company_id, disposition, pruned_at
             FROM watch_prune_tombstones",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row.0.as_deref(), Some("lever"));
    assert_eq!(row.1.as_deref(), Some("222"));
    assert_eq!(row.2, "co");
    assert_eq!(row.3, "dismissed");
    assert_ne!(row.4, "2000-01-01T00:00:00.000Z");
    assert!(job_ids(&conn).is_empty());
}

#[tokio::test]
async fn run_cli_preserves_list_dispatch_and_version_1_preview() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let data = paths.data_dir.to_str().unwrap();
    let list = Cli::try_parse_from([
        "job-tracker",
        "--data-dir",
        data,
        "--quiet",
        "watches",
        "list",
    ])
    .unwrap();
    assert_eq!(crate::cli::run_cli(list).await.unwrap(), 0);
    let bare =
        Cli::try_parse_from(["job-tracker", "--data-dir", data, "--quiet", "watches"]).unwrap();
    assert_eq!(crate::cli::run_cli(bare).await.unwrap(), 0);
    assert_eq!(snap(&paths).version, crate::db::SCHEMA_VERSION);

    let v1_dir = tempfile::tempdir().unwrap();
    let v1 = version_1_fixture(v1_dir.path());
    let before = snap(&v1);
    let data = v1.data_dir.to_str().unwrap();
    let preview = Cli::try_parse_from([
        "job-tracker",
        "--data-dir",
        data,
        "--quiet",
        "watches",
        "prune",
        "--dry-run",
        "--vacuum",
    ])
    .unwrap();
    assert_eq!(crate::cli::run_cli(preview).await.unwrap(), 0);
    assert_eq!(snap(&v1).version, 1);
    assert_eq!(snap(&v1).bytes, before.bytes);
    assert_eq!(snap(&v1).schema, before.schema);
}

struct InjectGuard;

impl Drop for InjectGuard {
    fn drop(&mut self) {
        clear_post_commit_inject();
    }
}

fn inject(csv: Option<&str>, vacuum: Option<&str>, footprint: Option<&str>) -> InjectGuard {
    set_post_commit_inject(csv, vacuum, footprint);
    InjectGuard
}

fn csv_ids(path: &Path) -> Vec<String> {
    if !path.is_file() {
        return Vec::new();
    }
    crate::jobs::csv::parse_csv(&std::fs::read_to_string(path).unwrap())
        .into_iter()
        .skip(1)
        .filter_map(|row| row.into_iter().next())
        .collect()
}

fn insert_pipeline(conn: &Connection) {
    conn.execute(
        "INSERT INTO jobs (
            id, company_id, title, url, canonical_url, status, posting_state, source,
            watch_disposition, is_favorite, is_new_from_watch, missing_from_sync_count,
            watch_prune_edit_tracked, created_at, updated_at
         ) VALUES (
            'pipeline', 'co', 'Pipeline role', 'https://example.test/pipeline',
            'https://example.test/pipeline', 'wishlist', 'unknown', 'manual',
            NULL, 0, 0, 0, 0, '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z'
         )",
        [],
    )
    .unwrap();
}

fn summary_object(printed: &str) -> serde_json::Value {
    serde_json::from_str(printed).expect("one JSON summary")
}

fn assert_summary_keys(value: &serde_json::Value) {
    let keys = value
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    let expected = [
        "after",
        "backupPath",
        "before",
        "cutoff",
        "deleted",
        "dispositions",
        "dryRun",
        "includeLegacy",
        "mode",
        "olderThanDays",
        "postCommitErrors",
        "protected",
        "skippedAfterConfirmation",
        "totalDeleted",
        "vacuumed",
        "warnings",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<BTreeSet<_>>();
    assert_eq!(keys, expected);
}

#[test]
fn csv_failure_reports_the_committed_delete_and_recovery_does_not_import() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let conn = Connection::open(&paths.db_path).unwrap();
    insert_pipeline(&conn);
    maintenance::set_setting(
        &conn,
        maintenance::LAST_VACUUM_KEY,
        "sentinel-vacuum",
        "sentinel-vacuum",
    )
    .unwrap();
    maintenance::set_setting(
        &conn,
        maintenance::LAST_PRUNE_KEY,
        "sentinel-prune",
        "sentinel-prune",
    )
    .unwrap();
    drop(conn);

    {
        let _guard = inject(Some("injected csv failure"), None, None);
        let err = run(
            &paths,
            &parse_prune(&["watches", "prune", "--yes"]),
            true,
            true,
            false,
        )
        .unwrap_err();
        assert_eq!(
            err.code_parts().code,
            crate::cli::WATCH_PRUNE_POST_COMMIT_FAILED_CODE
        );
        assert!(crate::cli::suppresses_followup_json_error(
            &err.code_parts().code
        ));
        let text = crate::cli::cli_error_text(&err);
        assert!(text.contains("1 deletion(s) already committed"), "{text}");
        assert!(text.contains(CSV_RECOVERY_ARGS), "{text}");
        assert!(!text.contains(VACUUM_RECOVERY_ARGS), "{text}");
        assert_eq!(
            post_commit_attempts(),
            vec!["csvRefresh".to_string(), "footprint".to_string()]
        );
        let printed = take_watch_prune_stdout().unwrap();
        let value = summary_object(&printed);
        assert!(value.get("ok").is_none(), "{printed}");
        assert_summary_keys(&value);
        assert_eq!(value["mode"], "prune");
        assert_eq!(value["dryRun"], false);
        assert_eq!(value["totalDeleted"], 1);
        assert_eq!(value["deleted"]["new"], 1);
        assert_eq!(value["vacuumed"], false);
        assert!(value["backupPath"].is_string());
        assert!(value["after"].is_object());
        assert_eq!(value["postCommitErrors"].as_array().unwrap().len(), 1);
        assert_eq!(value["postCommitErrors"][0]["step"], "csvRefresh");
        assert!(value["postCommitErrors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("injected csv failure"));
        assert!(!paths.jobs_csv_path.exists());
    }
    std::fs::write(&paths.jobs_csv_path, "id,company\nghost-job,Stale Co\n").unwrap();

    let conn = Connection::open(&paths.db_path).unwrap();
    let jobs_before_recovery = job_ids(&conn);
    assert_eq!(
        jobs_before_recovery,
        vec!["legacy".to_string(), "pipeline".to_string()]
    );
    assert!(!jobs_before_recovery.iter().any(|id| id == "ghost-job"));
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        1
    );
    assert_eq!(
        maintenance::get_setting(&conn, maintenance::LAST_VACUUM_KEY)
            .unwrap()
            .as_deref(),
        Some("sentinel-vacuum")
    );
    drop(conn);
    let backups = backup_files(&paths);
    assert_eq!(backups.len(), 1, "{backups:?}");

    let custom_dir = dir.path().join("custom");
    std::fs::create_dir_all(&custom_dir).unwrap();
    let custom = custom_dir.join("jobs.csv");
    let conn = Connection::open(&paths.db_path).unwrap();
    crate::jobs::csv_config::set_custom_csv_path(&conn, &paths.jobs_csv_path, &custom).unwrap();
    let custom = crate::jobs::csv_config::active_csv_path(&conn, &paths.jobs_csv_path).unwrap();
    drop(conn);
    std::fs::write(&custom, "id,company\nghost-job,Imported?\n").unwrap();

    let quiet_ok = run(
        &paths,
        &parse_prune(&["watches", "prune", "--refresh-csv-only"]),
        false,
        true,
        false,
    );
    assert!(quiet_ok.is_ok(), "{quiet_ok:?}");
    assert!(take_watch_prune_stdout().is_none());

    let human_ok = run(
        &paths,
        &parse_prune(&["watches", "prune", "--refresh-csv-only"]),
        false,
        false,
        false,
    );
    assert!(human_ok.is_ok(), "{human_ok:?}");
    let human = take_watch_prune_stdout().unwrap();
    assert!(human.contains("Nothing was deleted"), "{human}");
    assert!(!human.contains("nothing was written"), "{human}");

    let json_ok = run(
        &paths,
        &parse_prune(&["watches", "prune", "--refresh-csv-only"]),
        true,
        true,
        false,
    );
    assert!(json_ok.is_ok(), "{json_ok:?}");
    let value = summary_object(&take_watch_prune_stdout().unwrap());
    assert_summary_keys(&value);
    assert_eq!(value["mode"], "refreshCsvOnly");
    assert_eq!(value["dryRun"], false);
    assert_eq!(value["includeLegacy"], false);
    assert_eq!(value["olderThanDays"], 30);
    assert!(value["cutoff"].is_null());
    assert_eq!(value["dispositions"], json!([]));
    assert_eq!(value["deleted"], json!({"new": 0, "dismissed": 0}));
    assert_eq!(value["totalDeleted"], 0);
    assert_eq!(value["protected"]["rows"], json!([]));
    assert!(value["backupPath"].is_null());
    assert_eq!(value["vacuumed"], false);
    assert_eq!(value["warnings"], json!([]));
    assert_eq!(value["postCommitErrors"], json!([]));
    assert!(value["after"].is_object());

    assert_eq!(backup_files(&paths).len(), 1);
    let exported = csv_ids(&custom);
    assert_eq!(exported, vec!["pipeline".to_string()]);
    assert!(!exported.iter().any(|id| id == "ghost-job"));
    assert!(crate::jobs::csv_config::csv_lock_path(&custom).is_file());
    let untouched = std::fs::read_to_string(&paths.jobs_csv_path).unwrap();
    assert!(
        untouched.contains("ghost-job"),
        "recovery must export the configured path, not import or rewrite a different mirror: {untouched}"
    );
    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(job_ids(&conn), jobs_before_recovery);
    assert!(!job_ids(&conn).iter().any(|id| id == "ghost-job"));
    drop(conn);
}

#[test]
fn csv_failure_does_not_skip_a_requested_vacuum() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let _guard = inject(Some("injected csv failure"), None, None);
    let err = run(
        &paths,
        &parse_prune(&["watches", "prune", "--yes", "--vacuum"]),
        true,
        false,
        false,
    )
    .unwrap_err();
    assert_eq!(
        post_commit_attempts(),
        vec![
            "csvRefresh".to_string(),
            "vacuum".to_string(),
            "footprint".to_string()
        ]
    );
    let value = summary_object(&take_watch_prune_stdout().unwrap());
    assert_eq!(value["vacuumed"], true);
    assert_eq!(value["totalDeleted"], 1);
    assert!(value["backupPath"].is_string());
    assert_eq!(value["postCommitErrors"][0]["step"], "csvRefresh");
    assert_eq!(value["postCommitErrors"].as_array().unwrap().len(), 1);
    let text = crate::cli::cli_error_text(&err);
    assert!(text.contains("already committed"), "{text}");
    assert!(text.contains(CSV_RECOVERY_ARGS), "{text}");
    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(maintenance::footprint(&conn).unwrap().freelist_bytes, 0);
    assert_eq!(job_ids(&conn), vec!["legacy".to_string()]);
    assert!(
        maintenance::get_setting(&conn, maintenance::LAST_VACUUM_KEY)
            .unwrap()
            .is_none()
    );
    drop(conn);
    assert!(!paths.jobs_csv_path.exists());
}

#[test]
fn vacuum_failure_can_be_retried_without_deleting_more_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let conn = Connection::open(&paths.db_path).unwrap();
    insert_pipeline(&conn);
    drop(conn);
    {
        let _guard = inject(None, Some("injected vacuum failure"), None);
        let err = run(
            &paths,
            &parse_prune(&["watches", "prune", "--yes", "--vacuum"]),
            false,
            false,
            false,
        )
        .unwrap_err();
        let human = take_watch_prune_stdout().unwrap();
        assert!(human.contains("Deleted new: 1"), "{human}");
        assert!(human.contains("VACUUM: failed"), "{human}");
        assert!(!human.contains(VACUUM_RECOVERY_ARGS), "{human}");
        let text = crate::cli::cli_error_text(&err);
        assert!(text.contains("already committed"), "{text}");
        assert!(text.contains(VACUUM_RECOVERY_ARGS), "{text}");
        assert!(text.contains("injected vacuum failure"), "{text}");
        assert_eq!(
            post_commit_attempts(),
            vec![
                "csvRefresh".to_string(),
                "vacuum".to_string(),
                "footprint".to_string()
            ]
        );
    }
    let conn = Connection::open(&paths.db_path).unwrap();
    let jobs = job_ids(&conn);
    assert_eq!(jobs, vec!["legacy".to_string(), "pipeline".to_string()]);
    let tombstones = count_sql(&conn, "SELECT COUNT(*) FROM watch_prune_tombstones");
    assert_eq!(tombstones, 1);
    assert!(csv_ids(&paths.jobs_csv_path).contains(&"pipeline".to_string()));
    assert!(!csv_ids(&paths.jobs_csv_path).contains(&"tracked".to_string()));
    drop(conn);
    let backups = backup_files(&paths).len();

    let recovered = run(
        &paths,
        &parse_prune(&["watches", "prune", "--vacuum-only", "--yes"]),
        true,
        true,
        false,
    );
    assert!(recovered.is_ok(), "{recovered:?}");
    let value = summary_object(&take_watch_prune_stdout().unwrap());
    assert_eq!(value["mode"], "vacuumOnly");
    assert_eq!(value["dryRun"], false);
    assert_eq!(value["vacuumed"], true);
    assert_eq!(value["totalDeleted"], 0);
    assert!(value["backupPath"].is_null());
    assert!(value["cutoff"].is_null());
    assert_eq!(value["includeLegacy"], false);
    assert_eq!(value["olderThanDays"], 30);
    assert_eq!(value["postCommitErrors"], json!([]));
    assert!(value["after"].is_object());
    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(job_ids(&conn), jobs);
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        tombstones
    );
    assert_eq!(maintenance::footprint(&conn).unwrap().freelist_bytes, 0);
    assert!(
        maintenance::get_setting(&conn, maintenance::LAST_VACUUM_KEY)
            .unwrap()
            .is_none()
    );
    assert!(maintenance::get_setting(&conn, maintenance::LAST_PRUNE_KEY)
        .unwrap()
        .is_none());
    drop(conn);
    assert_eq!(backup_files(&paths).len(), backups);
    assert!(csv_ids(&paths.jobs_csv_path).contains(&"pipeline".to_string()));
}

#[test]
fn footprint_failure_keeps_committed_counts_and_null_after() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let _guard = inject(None, None, Some("injected footprint failure"));
    let err = run(
        &paths,
        &parse_prune(&["watches", "prune", "--yes"]),
        true,
        false,
        false,
    )
    .unwrap_err();
    let value = summary_object(&take_watch_prune_stdout().unwrap());
    assert_summary_keys(&value);
    assert_eq!(value["totalDeleted"], 1);
    assert_eq!(value["deleted"]["new"], 1);
    assert!(value["backupPath"].is_string());
    assert!(value["after"].is_null());
    assert_eq!(value["vacuumed"], false);
    assert_eq!(value["postCommitErrors"][0]["step"], "footprint");
    assert!(value["postCommitErrors"][0]["message"]
        .as_str()
        .unwrap()
        .contains("injected footprint failure"));
    assert_eq!(value["postCommitErrors"].as_array().unwrap().len(), 1);
    let text = crate::cli::cli_error_text(&err);
    assert!(text.contains("1 deletion(s) already committed"), "{text}");
    assert!(text.contains("could not be measured"), "{text}");
    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(job_ids(&conn), vec!["legacy".to_string()]);
    assert_eq!(
        count_sql(&conn, "SELECT COUNT(*) FROM watch_prune_tombstones"),
        1
    );
    drop(conn);

    let quiet = run(
        &paths,
        &parse_prune(&["watches", "prune", "--yes"]),
        false,
        true,
        false,
    );
    assert!(quiet.is_ok(), "{quiet:?}");
    assert!(take_watch_prune_stdout().is_none());
    let conn = Connection::open(&paths.db_path).unwrap();
    assert_eq!(job_ids(&conn), vec!["legacy".to_string()]);
    drop(conn);
}

#[test]
fn ordinary_zero_delete_with_vacuum_skips_csv_and_vacuum() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let conn = Connection::open(&paths.db_path).unwrap();
    conn.execute("UPDATE jobs SET notes = 'keep' WHERE id = 'tracked'", [])
        .unwrap();
    drop(conn);
    let before = snap(&paths);
    let _guard = inject(None, None, None);
    run(
        &paths,
        &parse_prune(&["watches", "prune", "--yes", "--vacuum"]),
        false,
        true,
        false,
    )
    .unwrap();
    assert!(post_commit_attempts().is_empty());
    assert!(!paths.jobs_csv_path.exists());
    assert_eq!(snap(&paths).bytes, before.bytes);
    assert!(take_watch_prune_stdout().is_none());

    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let args = parse_prune(&["watches", "prune", "--yes", "--vacuum"]);
    let plan = preview_plan(&paths, &args);
    let conn = Connection::open(&paths.db_path).unwrap();
    conn.execute(
        "UPDATE jobs SET notes = 'kept after preview' WHERE id = 'tracked'",
        [],
    )
    .unwrap();
    drop(conn);
    clear_post_commit_inject();
    let _guard = inject(None, None, None);
    let summary = execute_confirmed_watch_prune(&paths, &args, &plan).unwrap();
    assert_eq!(summary.total_deleted, 0);
    assert!(!summary.vacuumed);
    assert!(summary.post_commit_errors.is_empty());
    assert!(summary.after.is_some());
    assert!(post_commit_attempts().is_empty());
    assert!(!paths.jobs_csv_path.exists());
    assert!(backup_files(&paths).is_empty());
}

#[test]
fn recovery_failure_uses_one_summary_and_deletes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let before = snap(&paths);
    let _guard = inject(Some("injected csv failure"), None, None);
    let err = run(
        &paths,
        &parse_prune(&["watches", "prune", "--refresh-csv-only"]),
        true,
        true,
        false,
    )
    .unwrap_err();
    let text = crate::cli::cli_error_text(&err);
    assert!(text.contains("No deletions were committed"), "{text}");
    assert!(text.contains(CSV_RECOVERY_ARGS), "{text}");
    let value = summary_object(&take_watch_prune_stdout().unwrap());
    assert_eq!(value["mode"], "refreshCsvOnly");
    assert_eq!(value["totalDeleted"], 0);
    assert!(value["backupPath"].is_null());
    assert_eq!(value["postCommitErrors"][0]["step"], "csvRefresh");
    assert!(value.get("ok").is_none());
    assert_eq!(snap(&paths).jobs, before.jobs);
    assert!(backup_files(&paths).is_empty());

    clear_post_commit_inject();
    let _guard = inject(None, Some("injected vacuum failure"), None);
    let err = run(
        &paths,
        &parse_prune(&["watches", "prune", "--vacuum-only", "--yes"]),
        false,
        true,
        false,
    )
    .unwrap_err();
    assert!(take_watch_prune_stdout().is_none());
    let text = crate::cli::cli_error_text(&err);
    assert!(text.contains("No deletions were committed"), "{text}");
    assert!(text.contains(VACUUM_RECOVERY_ARGS), "{text}");
    assert_eq!(snap(&paths).jobs, before.jobs);
    assert!(backup_files(&paths).is_empty());
    assert!(!paths.jobs_csv_path.exists());
}

#[tokio::test(flavor = "current_thread")]
async fn run_cli_post_commit_failure_suppresses_a_second_json_object() {
    let dir = tempfile::tempdir().unwrap();
    let paths = version_2_with_candidate(dir.path());
    let _guard = inject(Some("injected csv failure"), None, None);
    let data = paths.data_dir.to_str().unwrap();
    let cli = Cli::try_parse_from([
        "job-tracker",
        "--data-dir",
        data,
        "--json",
        "--quiet",
        "watches",
        "prune",
        "--yes",
    ])
    .unwrap();
    let err = crate::cli::run_cli(cli).await.unwrap_err();
    assert_eq!(
        err.code_parts().code,
        crate::cli::WATCH_PRUNE_POST_COMMIT_FAILED_CODE
    );
    assert!(crate::cli::suppresses_followup_json_error(
        &err.code_parts().code
    ));
    let printed = take_watch_prune_stdout().unwrap();
    let value = summary_object(&printed);
    assert_eq!(value["totalDeleted"], 1);
    assert_eq!(value["postCommitErrors"][0]["step"], "csvRefresh");
    assert!(value.get("ok").is_none(), "{printed}");
    assert!(
        serde_json::from_str::<serde_json::Value>(&format!("{printed}\n{{\"ok\":false}}")).is_err()
    );
}

#[test]
fn prune_preserves_pending_csv_edits_and_background_merge_skips_pruned_rows() {
    let dir = tempfile::Builder::new()
        .prefix("jt's csv ")
        .tempdir()
        .unwrap();
    let paths = version_2_with_candidate(dir.path());
    let conn = Connection::open(&paths.db_path).unwrap();
    insert_pipeline(&conn);
    export_jobs_csv(&conn, &paths.jobs_csv_path, None).unwrap();
    let pruned_url: String = conn
        .query_row("SELECT url FROM jobs WHERE id = 'tracked'", [], |row| {
            row.get(0)
        })
        .unwrap();
    let edited_csv = "id,company,url,title,status,notes\n\
         pipeline,Acme,https://example.test/pipeline,Pipeline role,wishlist,Keep this edit\n";
    let edit_mirror = |content: &str| {
        std::fs::write(&paths.jobs_csv_path, content).unwrap();
        std::fs::File::open(&paths.jobs_csv_path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
    };
    edit_mirror(edited_csv);
    let args = parse_prune(&["watches", "prune", "--yes"]);
    let error = run(&paths, &args, true, true, false).unwrap_err();
    assert!(error
        .to_string()
        .contains("pending edits and was preserved"));
    assert!(error.to_string().contains("jt'\"'\"'s csv "));
    assert_eq!(
        std::fs::read_to_string(&paths.jobs_csv_path).unwrap(),
        edited_csv
    );
    assert!(job_ids(&conn).contains(&"tracked".to_string()));
    assert!(backup_files(&paths).is_empty());

    crate::jobs::csv::sync_jobs_csv_with_disk(&paths.db_path, &paths.jobs_csv_path).unwrap();
    run(&paths, &args, true, true, false).unwrap();
    let report = summary_object(&take_watch_prune_stdout().unwrap());
    assert_eq!(report["totalDeleted"], 1);
    edit_mirror(&format!(
        "{edited_csv}tracked,Acme,{pruned_url},Stale discovery,wishlist,\n"
    ));
    let (imported, _) =
        crate::jobs::csv::sync_jobs_csv_with_disk(&paths.db_path, &paths.jobs_csv_path).unwrap();
    assert_eq!(imported.unwrap().summary.created, 0);
    assert_eq!(
        conn.query_row("SELECT notes FROM jobs WHERE id = 'pipeline'", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap(),
        "Keep this edit"
    );
    assert!(crate::jobs::service::watch_prune_blocks_url(&conn, &pruned_url).unwrap());
    assert_eq!(
        job_ids(&conn),
        vec!["legacy".to_string(), "pipeline".to_string()]
    );
}
