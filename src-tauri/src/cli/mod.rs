mod add_batch;
pub mod apply;
pub mod args;
pub mod handlers;
pub mod importer;
pub mod maintenance;
pub mod output;
#[cfg(test)]
mod performance_tests;
pub mod project;
pub(crate) mod read;
pub mod watch_prune;

use std::io::IsTerminal;

use rusqlite::Connection;

use crate::cli::args::{Cli, Commands, ScoresCommands};
use crate::db::configure_app_connection;
use crate::db::paths::{resolve_data_dir, DataPaths};
use crate::error::AppResult;

/// Returns the nearest ancestor (inclusive) of `dir` containing a `.git` entry.
pub(crate) fn enclosing_git_repo(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let start = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    start
        .ancestors()
        .find(|p| p.join(".git").exists())
        .map(|p| p.to_path_buf())
}

fn canon(p: &std::path::Path) -> std::path::PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// Returns the git repo that makes `data_dir` "dev-only" data, if any.
///
/// A git root that is the user's home directory (or an ancestor of it, e.g. `/`)
/// is never treated as a dev repo: people accidentally `git init` their home
/// folder. The standard app data dir (~/Library/Application Support/
/// com.jobtracker.local) is always allowed.
pub(crate) fn dev_data_repo(
    data_dir: &std::path::Path,
    home: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    let data = canon(data_dir);
    if let Some(home) = home {
        let home = canon(home);
        if data == canon(&home.join("Library/Application Support/com.jobtracker.local")) {
            return None;
        }
        let repo = enclosing_git_repo(&data)?;
        if home.starts_with(&repo) {
            return None;
        }
        return Some(repo);
    }
    enclosing_git_repo(&data).filter(|r| r.parent().is_some())
}

fn open_cli_connection(paths: &DataPaths) -> AppResult<Connection> {
    paths.ensure_dirs()?;
    let conn = Connection::open(&paths.db_path)?;
    configure_app_connection(&conn)?;
    Ok(conn)
}

/// `jt scores import` already printed its summary. `main` must not add a second
/// JSON error object.
pub const SCORE_IMPORT_FAILED_CODE: &str = "score_import_failed";

/// A batch update or `jt apply` already printed its summary. `main` must not
/// add a second JSON error object (`--quiet --json` is only that summary).
pub const BATCH_UPDATE_FAILED_CODE: &str = "batch_update_failed";

/// A watch prune already printed its one summary, including after a committed
/// delete whose CSV refresh, VACUUM, or footprint measurement failed.
pub const WATCH_PRUNE_POST_COMMIT_FAILED_CODE: &str = "watch_prune_post_commit_failed";

/// True when the command already printed the only JSON object the caller
/// should see. Backup I/O failures and one-target update errors stay false so
/// they still get the normal error envelope.
pub fn suppresses_followup_json_error(code: &str) -> bool {
    matches!(
        code,
        SCORE_IMPORT_FAILED_CODE | BATCH_UPDATE_FAILED_CODE | WATCH_PRUNE_POST_COMMIT_FAILED_CODE
    )
}

/// Text for the stderr `Error:` line. A watch-prune post-commit failure already
/// printed its summary, so this is the recovery message rather than `code:category`.
pub fn cli_error_text(error: &crate::error::AppError) -> String {
    let parts = error.code_parts();
    if parts.code == WATCH_PRUNE_POST_COMMIT_FAILED_CODE {
        parts.message
    } else {
        error.to_string()
    }
}

/// Exit status for a CLI failure. `jt exists` uses 2 so exit 1 stays reserved
/// for "at least one URL is not tracked". Every other command keeps exit 1.
pub const EXISTS_CHECK_FAILED_EXIT_CODE: i32 = 2;

pub fn cli_failure_exit_code(exists_command: bool) -> i32 {
    if exists_command {
        EXISTS_CHECK_FAILED_EXIT_CODE
    } else {
        1
    }
}

/// Open an existing database without creating directories, migrating, or
/// writing. `jt exists` is a read-only check against the database the user
/// already has.
fn open_cli_readonly_connection(paths: &DataPaths) -> AppResult<Connection> {
    if !paths.db_path.is_file() {
        return Err(crate::error::AppError::from(format!(
            "database not found at {} (jt exists is read-only and does not create a database).\n  \
             jt exists \"https://example.com/jobs/1\" --data-dir <path> --json",
            paths.db_path.display()
        )));
    }
    let conn =
        Connection::open_with_flags(&paths.db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "query_only", true)?;
    Ok(conn)
}

fn open_cli_read_connection(paths: &DataPaths, json: bool, quiet: bool) -> AppResult<Connection> {
    let current = if paths.db_path.is_file() {
        let conn = open_cli_readonly_connection(paths)?;
        crate::db::schema_is_current(&conn)?
    } else {
        false
    };
    if !current {
        drop(open_cli_connection(paths)?);
    }
    let conn = open_cli_readonly_connection(paths)?;
    if !json && !quiet {
        let pending: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM company_stability_backfill_conflicts WHERE reported = 0)",
            [],
            |row| row.get(0),
        )?;
        if pending {
            let writer = open_cli_connection(paths)?;
            handlers::report_unreported_backfill_conflicts(&writer)?;
        }
    }
    Ok(conn)
}

pub(crate) fn open_cli_connection_for_command(
    paths: &DataPaths,
    json: bool,
    quiet: bool,
) -> AppResult<Connection> {
    let conn = open_cli_connection(paths)?;
    if !json && !quiet {
        handlers::report_unreported_backfill_conflicts(&conn)?;
    }
    Ok(conn)
}

/// Open an existing database read-only for add-file planning.
///
/// A missing database is not created: there is no existing job to find, and
/// this step must not insert jobs or refresh the CSV. An existing database
/// whose schema is older than this build is migrated first, the same way
/// other CLI reads do, so the duplicate lookup can see current columns.
/// Callers still read the add file before calling this.
fn open_existing_add_plan_connection(paths: &DataPaths) -> AppResult<Option<Connection>> {
    if !paths.db_path.is_file() {
        return Ok(None);
    }
    let current = {
        let probe = Connection::open_with_flags(
            &paths.db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        probe.busy_timeout(std::time::Duration::from_secs(5))?;
        crate::db::schema_is_current(&probe)?
    };
    if !current {
        // The file already exists. Migrating it does not create a database
        // for a missing path, and it does not insert jobs.
        drop(open_cli_connection(paths)?);
    }
    let conn =
        Connection::open_with_flags(&paths.db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "query_only", true)?;
    Ok(Some(conn))
}

/// Read an add JSONL file, or stdin when the path is `-`.
/// Callers must do this before opening SQLite so a missing file cannot
/// create or migrate a database. Same messages as `jt apply`.
fn read_add_file(file: &std::path::Path) -> AppResult<String> {
    if file.as_os_str() == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf).map_err(|err| {
            crate::error::AppError::from(format!("Failed to read JSONL from stdin: {err}"))
        })?;
        return Ok(buf);
    }
    std::fs::read_to_string(file).map_err(|err| {
        crate::error::AppError::from(format!(
            "Failed to read JSONL file {}: {err}",
            file.display()
        ))
    })
}

pub async fn run_cli(cli: Cli) -> AppResult<i32> {
    let paths = if let Some(dir) = cli.data_dir {
        DataPaths::from_data_dir(dir)
    } else {
        resolve_data_dir(None)
    };

    let json = cli.json;
    let quiet = cli.quiet;

    if cli.run_jobs {
        if !cfg!(debug_assertions) && !cli.allow_dev_data {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            if let Some(repo) = dev_data_repo(&paths.data_dir, home.as_deref()) {
                return Err(crate::error::AppError::Message(format!(
                    "refusing --run-jobs: data dir {} is inside git repo {} (dev-only data). \
                     Use ~/Library/Application Support/com.jobtracker.local, or pass --allow-dev-data.",
                    paths.data_dir.display(),
                    repo.display()
                )));
            }
        }
        handlers::handle_sync(&paths, json, quiet).await?;
        return Ok(0);
    }

    let command = match cli.command {
        Some(cmd) => cmd,
        None => {
            // Default to list if no subcommand is given
            Commands::List(args::ListArgs {
                status: Vec::new(),
                company: None,
                search: None,
                location: None,
                date_field: None,
                date_from: None,
                date_to: None,
                remote: None,
                favorites: false,
                archived: false,
                limit: None,
                min_company_stability: None,
                min_employment_stability: None,
                updated_since: None,
                created_since: None,
                projection: args::ProjectionArgs {
                    fields: Vec::new(),
                    compact: false,
                },
            })
        }
    };

    if let Commands::Scores(scores) = &command {
        let import_args = match &scores.command {
            ScoresCommands::Import(import_args) => import_args,
        };
        // Parse the envelope before opening SQLite so file-level failures
        // cannot create migration, marker, or CSV side effects.
        let file = importer::read_score_file(&import_args.path)?;
        let conn = open_cli_connection_for_command(&paths, json, quiet)?;
        handlers::handle_score_import(&conn, &paths, file, import_args.yes, json, quiet)?;
        return Ok(0);
    }

    match command {
        Commands::List(args) => {
            let conn = open_cli_read_connection(&paths, json, quiet)?;
            handlers::handle_list(&conn, &paths, args, json)?;
        }
        Commands::Get(args) => {
            let conn = open_cli_read_connection(&paths, json, quiet)?;
            handlers::handle_get(&conn, args, json)?;
        }
        Commands::Exists(args) => {
            let conn = open_cli_readonly_connection(&paths)?;
            let code = handlers::handle_exists(&conn, args, json)?;
            if code != 0 {
                return Ok(code);
            }
        }
        Commands::Add(args) => {
            if let Some(file) = args.file.as_ref() {
                // Match `jt apply`: read before SQLite so a missing file does
                // not create or migrate a database. Planning still finishes
                // before BEGIN IMMEDIATE. A pre-write failure does not open a
                // write transaction, take a backup, or refresh the CSV.
                let text = read_add_file(file)?;
                add_batch::execute_add_batch(
                    &paths,
                    &text,
                    add_batch::AddBatchOptions {
                        skip_scrape: args.skip_scrape,
                        dry_run: args.dry_run,
                        continue_on_error: args.continue_on_error,
                        no_backup: args.no_backup,
                        json,
                        quiet,
                    },
                    |url| async move { crate::jobs::metadata::resolve_job_metadata(&url).await },
                )
                .await?;
            } else {
                let mut conn = open_cli_connection_for_command(&paths, json, quiet)?;
                handlers::handle_add(&mut conn, &paths, args, json, quiet).await?;
            }
        }
        Commands::Update(args) => {
            let conn = open_cli_connection_for_command(&paths, json, quiet)?;
            handlers::handle_update(&conn, &paths, args, json, quiet)?;
        }
        Commands::Apply(args) => {
            // Apply reads the JSONL file first, then opens SQLite itself.
            // A missing file must not create or migrate the database.
            handlers::handle_apply(&paths, args, json, quiet)?;
        }
        Commands::Delete(args) => {
            let conn = open_cli_connection_for_command(&paths, json, quiet)?;
            let stdin_is_terminal = std::io::stdin().is_terminal();
            handlers::handle_delete(&conn, &paths, args, json, quiet, stdin_is_terminal)?;
        }
        Commands::Note(args) => {
            let conn = open_cli_connection_for_command(&paths, json, quiet)?;
            handlers::handle_note(&conn, &paths, args, json, quiet)?;
        }
        Commands::Description(args) => {
            let conn = open_cli_connection_for_command(&paths, json, quiet)?;
            handlers::handle_description(&conn, &paths, args, json, quiet)?;
        }
        Commands::Stats(_) => {
            let conn = open_cli_read_connection(&paths, json, quiet)?;
            handlers::handle_stats(&conn, json)?;
        }
        Commands::Watches(args) => match args.command {
            // Preview opens its own read-only connection before any Watches
            // writer. Do not fall through to handle_watches.
            Some(args::WatchCommands::Prune(prune_args)) => {
                let stdin_is_terminal = std::io::stdin().is_terminal();
                watch_prune::handle_watch_prune(
                    &paths,
                    &prune_args,
                    json,
                    quiet,
                    stdin_is_terminal,
                )?;
            }
            command => {
                let reading = matches!(command, None | Some(args::WatchCommands::List(_)));
                let mut conn = if reading {
                    open_cli_read_connection(&paths, json, quiet)?
                } else {
                    open_cli_connection_for_command(&paths, json, quiet)?
                };
                handlers::handle_watches(&mut conn, &paths, command, json, quiet).await?;
            }
        },
        Commands::Sync(_) => {
            let _conn = open_cli_connection_for_command(&paths, json, quiet)?;
            handlers::handle_sync(&paths, json, quiet).await?;
        }
        Commands::Maintenance(args) => {
            let conn = open_cli_connection_for_command(&paths, json, quiet)?;
            maintenance::handle_maintenance(&conn, &paths, args.command, json, quiet)?;
        }
        Commands::Scores(_) => unreachable!("score import is handled before command dispatch"),
    }

    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::args::*;
    use super::handlers;
    use crate::db::migrate;
    use crate::db::paths::DataPaths;
    use crate::models::EMPLOYMENT_STABILITY_RANGE_MESSAGE;
    use clap::Parser;
    use rusqlite::Connection;
    use std::path::PathBuf;

    #[test]
    fn parses_list_args() {
        let cli =
            Cli::try_parse_from(["job-tracker", "list", "--status", "applied", "-f"]).unwrap();
        match cli.command {
            Some(Commands::List(args)) => {
                assert_eq!(args.status, vec!["applied".to_string()]);
                assert!(args.favorites);
            }
            _ => panic!("Expected List command"),
        }
    }

    #[test]
    fn parses_list_compact_and_fields_and_updated_since() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "list",
            "--json",
            "--compact",
            "--updated-since",
            "2026-11-01",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::List(args)) => {
                assert!(args.projection.compact);
                assert_eq!(args.updated_since.as_deref(), Some("2026-11-01"));
                assert!(args.projection.fields.is_empty());
            }
            _ => panic!("Expected List command"),
        }

        let fields = Cli::try_parse_from([
            "job-tracker",
            "list",
            "--fields",
            "id,canonicalUrl,appeal",
            "--json",
        ])
        .unwrap();
        match fields.command {
            Some(Commands::List(args)) => {
                assert_eq!(
                    args.projection.fields,
                    vec![
                        "id".to_string(),
                        "canonicalUrl".to_string(),
                        "appeal".to_string()
                    ]
                );
                assert!(!args.projection.compact);
            }
            _ => panic!("Expected List command"),
        }
    }
    #[test]
    fn projection_help_lists_compact_preset_keys() {
        use clap::CommandFactory;
        let mut cmd = Cli::command();
        for sub in ["list", "get"] {
            let help = cmd
                .find_subcommand_mut(sub)
                .unwrap()
                .render_long_help()
                .to_string();
            assert!(help.contains("--compact"), "{sub} help missing --compact");
            assert!(help.contains("--fields"), "{sub} help missing --fields");
            for key in [
                "companyName",
                "canonicalUrl",
                "applicationEase",
                "companyStability",
                "employmentStability",
                "updatedAt",
            ] {
                assert!(help.contains(key), "{sub} help missing preset key {key}");
            }
        }
        // watches list: compact keys + --full + --updated-since.
        let watches_help = cmd
            .find_subcommand_mut("watches")
            .unwrap()
            .find_subcommand_mut("list")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(watches_help.contains("--full"));
        assert!(watches_help.contains("--compact"));
        assert!(watches_help.contains("--updated-since"));
        assert!(watches_help.contains("--created-since"));
        assert!(watches_help.contains("watchDisposition"));
    }

    #[test]
    fn parses_get_projection_flags() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "get",
            "job_123",
            "--json",
            "--fields",
            "id,title",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Get(args)) => {
                assert_eq!(args.target, "job_123");
                assert_eq!(
                    args.projection.fields,
                    vec!["id".to_string(), "title".to_string()]
                );
            }
            _ => panic!("Expected Get command"),
        }
    }

    #[test]
    fn parses_watch_list_full_and_compact_conflict() {
        let full = Cli::try_parse_from([
            "job-tracker",
            "watches",
            "list",
            "--json",
            "--full",
            "--updated-since",
            "2026-11-01T00:00:00Z",
        ])
        .unwrap();
        match full.command {
            Some(Commands::Watches(WatchesArgs {
                command: Some(WatchCommands::List(args)),
            })) => {
                assert!(args.full);
                assert!(!args.projection.compact);
                assert_eq!(args.updated_since.as_deref(), Some("2026-11-01T00:00:00Z"));
            }
            _ => panic!("Expected watches list command"),
        }

        // --full conflicts with both --compact and --fields.
        assert!(Cli::try_parse_from([
            "job-tracker",
            "watches",
            "list",
            "--json",
            "--full",
            "--compact",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "job-tracker",
            "watches",
            "list",
            "--json",
            "--full",
            "--fields",
            "id",
        ])
        .is_err());
    }

    #[test]
    fn parses_watch_list_search_arg() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "watches",
            "list",
            "--search",
            "distributed systems",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Watches(WatchesArgs {
                command: Some(WatchCommands::List(args)),
            })) => assert_eq!(args.search.as_deref(), Some("distributed systems")),
            _ => panic!("Expected watches list command"),
        }
    }

    #[test]
    fn parses_add_args() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "add",
            "https://example.com/job/123",
            "--title",
            "Staff Engineer",
            "--company",
            "Stripe",
            "--notes",
            "Referred by Alex",
            "--description",
            "Design distributed ledgers",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Add(args)) => {
                assert_eq!(args.url.as_deref(), Some("https://example.com/job/123"));
                assert_eq!(args.title.as_deref(), Some("Staff Engineer"));
                assert_eq!(args.company.as_deref(), Some("Stripe"));
                assert_eq!(args.notes.as_deref(), Some("Referred by Alex"));
                assert_eq!(
                    args.description.as_deref(),
                    Some("Design distributed ledgers")
                );
                assert_eq!(args.status, "wishlist");
                assert_eq!(args.appeal, None);
                assert_eq!(args.application_ease, None);
                assert_eq!(args.salary_min, None);
                assert_eq!(args.salary_max, None);
                assert!(args.file.is_none());
                assert!(!args.dry_run);
                assert!(!args.continue_on_error);
                assert!(!args.no_backup);
                assert!(!args.skip_scrape);
            }
            _ => panic!("Expected Add command"),
        }
        assert!(Cli::try_parse_from(["job-tracker", "add"]).is_err());
    }

    #[test]
    fn parses_scored_add_args() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "add",
            "https://example.com/job/123",
            "--appeal",
            "4",
            "--application-ease",
            "5",
            "--salary-min",
            "0",
            "--salary-max",
            "180000",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Add(args)) => {
                assert_eq!(args.url.as_deref(), Some("https://example.com/job/123"));
                assert_eq!(args.appeal, Some(4));
                assert_eq!(args.application_ease, Some(5));
                assert_eq!(args.salary_min, Some(0));
                assert_eq!(args.salary_max, Some(180000));
                assert!(args.file.is_none());
            }
            _ => panic!("Expected Add command"),
        }
    }

    #[test]
    fn rejects_add_appeal_outside_clap_range() {
        let err = Cli::try_parse_from([
            "job-tracker",
            "add",
            "https://example.com/job/123",
            "--appeal",
            "6",
        ])
        .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("1..=5"),
            "expected clap's range error, got {message}"
        );
        assert!(
            !message.contains(crate::jobs::service::SALARY_BOUNDS_MESSAGE),
            "{message}"
        );
    }

    #[test]
    fn rejects_add_salary_with_salary_bounds_message() {
        for value in ["-1", "1.5", ""] {
            let err = Cli::try_parse_from([
                "job-tracker",
                "add",
                "https://example.com/job/123",
                "--salary-min",
                value,
            ])
            .unwrap_err();
            let message = err.to_string();
            assert!(
                message.contains(crate::jobs::service::SALARY_BOUNDS_MESSAGE),
                "value {value:?}: {message}"
            );
            assert!(
                !message.contains("not in"),
                "value {value:?} used clap range text: {message}"
            );
        }
    }

    #[test]
    fn parses_add_file_and_rejects_batch_flags_without_file() {
        for argv in [
            ["add", "--file", "keepers.jsonl"],
            ["add", "-F", "keepers.jsonl"],
            ["add", "--file", "-"],
        ] {
            let mut full = vec!["job-tracker"];
            full.extend_from_slice(&argv);
            let cli = Cli::try_parse_from(full).unwrap_or_else(|err| panic!("{argv:?}: {err}"));
            match cli.command {
                Some(Commands::Add(args)) => {
                    let expected = if argv[1] == "--file" && argv[2] == "-" {
                        "-"
                    } else {
                        "keepers.jsonl"
                    };
                    assert_eq!(
                        args.file.as_deref(),
                        Some(std::path::Path::new(expected)),
                        "{argv:?}"
                    );
                    assert!(args.url.is_none(), "{argv:?}");
                    // Defaulted --status is not an explicit flag, so it must
                    // not conflict with --file.
                    assert_eq!(args.status, "wishlist", "{argv:?}");
                    assert!(!args.dry_run);
                }
                _ => panic!("Expected Add command for {argv:?}"),
            }
        }

        let with_batch_flags = Cli::try_parse_from([
            "job-tracker",
            "add",
            "-F",
            "-",
            "--dry-run",
            "--continue-on-error",
            "--no-backup",
            "--skip-scrape",
        ])
        .unwrap();
        match with_batch_flags.command {
            Some(Commands::Add(args)) => {
                assert_eq!(args.file.as_deref(), Some(std::path::Path::new("-")));
                assert!(args.dry_run);
                assert!(args.continue_on_error);
                assert!(args.no_backup);
                assert!(args.skip_scrape);
                assert!(args.url.is_none());
            }
            _ => panic!("Expected Add command"),
        }

        for flag in [
            "--dry-run",
            "--continue-on-error",
            "--no-backup",
            "--skip-scrape",
        ] {
            for argv in [
                vec!["job-tracker", "add", flag],
                vec!["job-tracker", "add", "https://example.com/job/123", flag],
            ] {
                let err = Cli::try_parse_from(argv).unwrap_err();
                let message = err.to_string();
                assert!(
                    message.contains(flag)
                        || message.contains("file")
                        || message.contains("required"),
                    "{flag}: {message}"
                );
            }
        }
    }

    #[test]
    fn add_file_rejects_url_and_explicit_single_add_flags() {
        // Proves clap does not treat the defaulted status as present: the
        // case above parses. An explicit --status still conflicts.
        let rejected: &[&[&str]] = &[
            &["add", "https://example.com/job", "--file", "keepers.jsonl"],
            &["add", "--file", "keepers.jsonl", "--title", "Role"],
            &["add", "--file", "keepers.jsonl", "--company", "Acme"],
            &["add", "--file", "keepers.jsonl", "--status", "wishlist"],
            &["add", "--file", "keepers.jsonl", "--status", "applied"],
            &["add", "--file", "keepers.jsonl", "--applied-at", "today"],
            &["add", "--file", "keepers.jsonl", "--notes", "n"],
            &["add", "--file", "keepers.jsonl", "--description", "d"],
            &["add", "--file", "keepers.jsonl", "--location", "Remote"],
            &["add", "--file", "keepers.jsonl", "--favorite"],
            &["add", "--file", "keepers.jsonl", "--appeal", "3"],
            &["add", "--file", "keepers.jsonl", "--application-ease", "3"],
            &["add", "--file", "keepers.jsonl", "--salary-min", "1"],
            &["add", "--file", "keepers.jsonl", "--salary-max", "2"],
        ];
        for argv in rejected {
            let mut full = vec!["job-tracker"];
            full.extend_from_slice(argv);
            assert!(
                Cli::try_parse_from(full).is_err(),
                "expected conflict for {argv:?}"
            );
        }
    }

    #[tokio::test]
    async fn add_file_is_read_before_sqlite_and_a_valid_file_inserts() {
        let temp_dir = tempfile::tempdir().unwrap();
        let missing_dir = temp_dir.path().join("no-db");
        let missing_file = temp_dir.path().join("absent.jsonl");
        let missing = Cli::try_parse_from([
            "job-tracker",
            "--data-dir",
            missing_dir.to_str().unwrap(),
            "add",
            "--file",
            missing_file.to_str().unwrap(),
        ])
        .unwrap();
        let missing_err = super::run_cli(missing).await.unwrap_err();
        assert!(
            missing_err
                .to_string()
                .contains("Failed to read JSONL file"),
            "{missing_err}"
        );
        assert!(
            !missing_dir.exists(),
            "a missing add file created {missing_dir:?}"
        );

        let data_dir = temp_dir.path().join("data");
        let file = temp_dir.path().join("keepers.jsonl");
        std::fs::write(
            &file,
            "{\"url\":\"https://example.com/jobs/1\",\"title\":\"Role\",\"company\":\"Acme\"}\n",
        )
        .unwrap();
        let present = Cli::try_parse_from([
            "job-tracker",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "add",
            "-F",
            file.to_str().unwrap(),
        ])
        .unwrap();
        let code = super::run_cli(present)
            .await
            .expect("adding a readable file should succeed");
        assert_eq!(code, 0);
        let paths = DataPaths::from_data_dir(data_dir.clone());
        assert!(
            paths.db_path.is_file(),
            "a valid add file should create SQLite"
        );
        let conn = Connection::open(&paths.db_path).unwrap();
        let jobs: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(jobs, 1);
        let backups = std::fs::read_dir(paths.data_dir.join("backups"))
            .unwrap()
            .flatten()
            .filter(|entry| handlers::is_cli_backup_file_name(&entry.file_name().to_string_lossy()))
            .count();
        assert_eq!(backups, 1);
        assert!(paths.jobs_csv_path.is_file());
    }

    #[tokio::test]
    async fn add_file_migrates_an_existing_legacy_database_before_planning() {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE companies (
              id TEXT PRIMARY KEY NOT NULL,
              name TEXT NOT NULL,
              careers_url TEXT,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE jobs (
              id TEXT PRIMARY KEY NOT NULL,
              company_id TEXT NOT NULL,
              title TEXT NOT NULL,
              url TEXT NOT NULL,
              canonical_url TEXT NOT NULL,
              source_external_id TEXT,
              status TEXT NOT NULL DEFAULT 'wishlist',
              posting_state TEXT NOT NULL DEFAULT 'unknown',
              source TEXT NOT NULL DEFAULT 'manual',
              is_new_from_watch INTEGER NOT NULL DEFAULT 0,
              missing_from_sync_count INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
            INSERT INTO companies (id, name, created_at, updated_at)
              VALUES ('c1', 'Legacy Co', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            INSERT INTO jobs (
              id, company_id, title, url, canonical_url, status, posting_state, source,
              is_new_from_watch, missing_from_sync_count, created_at, updated_at
            ) VALUES (
              'j1', 'c1', 'Engineer', 'https://example.com/jobs/legacy', 'https://example.com/jobs/legacy',
              'wishlist', 'unknown', 'manual', 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
            );
            PRAGMA user_version = 0;
            "#,
        )
        .unwrap();
        let columns_before: Vec<String> = conn
            .prepare("PRAGMA table_info(jobs)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            !columns_before
                .iter()
                .any(|name| name == "watch_disposition"),
            "fixture must predate watch_disposition"
        );
        drop(conn);

        let text = "{\"url\":\"https://example.com/jobs/legacy?utm_source=x\",\"title\":\"Ignored\",\"company\":\"Other\"}\n";
        super::add_batch::execute_add_batch(
            &paths,
            text,
            super::add_batch::AddBatchOptions {
                skip_scrape: true,
                dry_run: true,
                continue_on_error: false,
                no_backup: true,
                json: true,
                quiet: true,
            },
            |_url| async { Err(crate::error::AppError::from("must not fetch")) },
        )
        .await
        .expect("legacy database should be migrated before planning");

        let summary = super::add_batch::take_add_batch_summary().expect("summary");
        assert_eq!(summary["dryRun"], true);
        assert_eq!(summary["added"], 0);
        assert_eq!(summary["results"][0]["outcome"], "exists");
        assert_eq!(summary["results"][0]["ok"], true);
        assert_eq!(summary["results"][0]["id"], "j1");
        assert_eq!(summary["results"][0]["status"], "wishlist");

        let conn = Connection::open(&paths.db_path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(jobs)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(columns.iter().any(|name| name == "watch_disposition"));
        let jobs: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(jobs, 1, "dry-run must not insert");
    }

    #[test]
    fn parses_update_args() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_123",
            "--status",
            "interviewing",
            "--description",
            "Updated role scope",
            "-f",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Update(args)) => {
                assert_eq!(args.targets, vec!["job_123".to_string()]);
                assert_eq!(args.status.as_deref(), Some("interviewing"));
                assert_eq!(args.description.as_deref(), Some("Updated role scope"));
                assert!(args.favorite);
                assert!(!args.unfavorite);
                assert_eq!(args.appeal, None);
                assert!(!args.clear_appeal);
                assert_eq!(args.application_ease, None);
                assert!(!args.clear_application_ease);
                assert!(!args.dry_run);
                assert!(!args.continue_on_error);
                assert!(!args.no_backup);
            }
            _ => panic!("Expected Update command"),
        }
    }

    #[test]
    fn parses_update_multiple_targets_and_batch_flags() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_abc",
            "job_def",
            "--status",
            "applied",
            "--dry-run",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Update(args)) => {
                assert_eq!(
                    args.targets,
                    vec!["job_abc".to_string(), "job_def".to_string()]
                );
                assert_eq!(args.status.as_deref(), Some("applied"));
                assert!(args.dry_run);
                assert!(!args.continue_on_error);
                assert!(!args.no_backup);
                assert!(!args.favorite);
            }
            _ => panic!("Expected Update command"),
        }

        use clap::CommandFactory;
        let mut cmd = Cli::command();
        let update_help = cmd
            .find_subcommand_mut("update")
            .unwrap()
            .render_long_help()
            .to_string();
        for needle in [
            "Repeat to apply the same flags to several jobs",
            "same flags to every job",
            "--dry-run",
            "--continue-on-error",
            "--no-backup",
        ] {
            assert!(
                update_help.contains(needle),
                "update help missing {needle:?}"
            );
        }
    }

    #[test]
    fn parses_apply_file_and_stdin() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "apply",
            "--file",
            "triage.jsonl",
            "--continue-on-error",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Apply(args)) => {
                assert_eq!(args.file, std::path::PathBuf::from("triage.jsonl"));
                assert!(args.continue_on_error);
                assert!(!args.dry_run);
                assert!(!args.no_backup);
            }
            _ => panic!("Expected Apply command"),
        }

        let stdin = Cli::try_parse_from(["job-tracker", "apply", "--file", "-"]).unwrap();
        match stdin.command {
            Some(Commands::Apply(args)) => {
                assert_eq!(args.file, std::path::PathBuf::from("-"));
                assert!(!args.dry_run);
                assert!(!args.continue_on_error);
                assert!(!args.no_backup);
            }
            _ => panic!("Expected Apply command"),
        }

        let short = Cli::try_parse_from(["job-tracker", "apply", "-F", "-"]).unwrap();
        match short.command {
            Some(Commands::Apply(args)) => {
                assert_eq!(args.file, std::path::PathBuf::from("-"));
            }
            _ => panic!("Expected Apply command"),
        }

        assert!(Cli::try_parse_from(["job-tracker", "apply"]).is_err());
    }

    fn flatten_help(help: &str) -> String {
        help.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn update_and_apply_help_describe_batch_backup_and_no_delete() {
        use clap::CommandFactory;
        let mut cmd = Cli::command();
        let update_help = flatten_help(
            &cmd.find_subcommand_mut("update")
                .unwrap()
                .render_long_help()
                .to_string(),
        );
        for needle in [
            "same flags to every job",
            "one transaction",
            "one CSV rewrite",
            "about 117 MB",
            "history-retention",
            "--no-backup",
            "--dry-run",
            "--continue-on-error",
            "does not delete",
            "jt delete",
            "unless --favorite or --unfavorite is explicit",
            "--url",
            "canonicalUrl",
        ] {
            assert!(
                update_help.contains(needle),
                "update help missing {needle:?}\n{update_help}"
            );
        }

        let mut cmd = Cli::command();
        let apply_help = flatten_help(
            &cmd.find_subcommand_mut("apply")
                .unwrap()
                .render_long_help()
                .to_string(),
        );
        for needle in [
            "one transaction",
            "one CSV rewrite",
            "about 117 MB",
            "history-retention",
            "--no-backup",
            "--dry-run",
            "--continue-on-error",
            "cannot delete",
            "jt delete",
            "omitted favorite key does not change is_favorite",
            "newUrl",
            "url key still identifies",
        ] {
            assert!(
                apply_help.contains(needle),
                "apply help missing {needle:?}\n{apply_help}"
            );
        }
    }

    #[test]
    fn parses_appeal_bounds() {
        let cli =
            Cli::try_parse_from(["job-tracker", "update", "job_123", "--appeal", "5"]).unwrap();
        match cli.command {
            Some(Commands::Update(args)) => {
                assert_eq!(args.appeal, Some(5));
                assert!(!args.clear_appeal);
            }
            _ => panic!("Expected Update command"),
        }

        let cleared =
            Cli::try_parse_from(["job-tracker", "update", "job_123", "--clear-appeal"]).unwrap();
        match cleared.command {
            Some(Commands::Update(args)) => {
                assert_eq!(args.appeal, None);
                assert!(args.clear_appeal);
            }
            _ => panic!("Expected Update command"),
        }

        assert!(
            Cli::try_parse_from(["job-tracker", "update", "job_123", "--appeal", "0"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["job-tracker", "update", "job_123", "--appeal", "6"]).is_err()
        );
        assert!(Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_123",
            "--appeal",
            "5",
            "--clear-appeal"
        ])
        .is_err());
    }

    #[test]
    fn parses_application_ease_bounds() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_123",
            "--application-ease",
            "5",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Update(args)) => {
                assert_eq!(args.application_ease, Some(5));
                assert!(!args.clear_application_ease);
                assert_eq!(args.appeal, None);
            }
            _ => panic!("Expected Update command"),
        }

        let cleared = Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_123",
            "--clear-application-ease",
        ])
        .unwrap();
        match cleared.command {
            Some(Commands::Update(args)) => {
                assert_eq!(args.application_ease, None);
                assert!(args.clear_application_ease);
            }
            _ => panic!("Expected Update command"),
        }

        assert!(Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_123",
            "--application-ease",
            "0"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_123",
            "--application-ease",
            "6"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_123",
            "--application-ease",
            "1",
            "--clear-application-ease"
        ])
        .is_err());
    }

    #[test]
    fn parses_delete_args() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "delete",
            "job_abc",
            "job_def",
            "--yes",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Delete(args)) => {
                assert_eq!(
                    args.targets,
                    vec!["job_abc".to_string(), "job_def".to_string()]
                );
                assert!(args.yes);
                assert!(!args.dry_run);
            }
            _ => panic!("Expected Delete command"),
        }
        assert!(cli.json);

        let dry_run =
            Cli::try_parse_from(["job-tracker", "delete", "job_abc", "--dry-run"]).unwrap();
        match dry_run.command {
            Some(Commands::Delete(args)) => {
                assert!(!args.yes);
                assert!(args.dry_run);
            }
            _ => panic!("Expected Delete command"),
        }

        assert!(Cli::try_parse_from(["job-tracker", "delete"]).is_err());
    }

    #[test]
    fn delete_help_includes_examples() {
        use clap::CommandFactory;
        let mut cmd = Cli::command();
        let help = cmd
            .find_subcommand_mut("delete")
            .expect("delete subcommand")
            .render_long_help()
            .to_string();
        assert!(help.contains("jt delete <job_id> --yes"));
        assert!(help.contains("--dry-run"));
        assert!(help.contains("closed"));
    }

    #[test]
    fn parses_description_args() {
        let cli =
            Cli::try_parse_from(["job-tracker", "desc", "job_123", "Direct description text"])
                .unwrap();
        match cli.command {
            Some(Commands::Description(args)) => {
                assert_eq!(args.target, "job_123");
                assert_eq!(args.description.as_deref(), Some("Direct description text"));
                assert!(!args.show);
                assert!(!args.clear);
            }
            _ => panic!("Expected Description command"),
        }

        let cli_show =
            Cli::try_parse_from(["job-tracker", "description", "job_123", "--show"]).unwrap();
        match cli_show.command {
            Some(Commands::Description(args)) => {
                assert_eq!(args.target, "job_123");
                assert!(args.show);
            }
            _ => panic!("Expected Description command"),
        }
    }

    #[tokio::test]
    async fn test_cli_crud_workflow() {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let mut conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();

        // 1. Add job with description and notes
        let add_args = AddArgs {
            url: Some("https://example.com/jobs/staff-eng".to_string()),
            title: Some("Staff Engineer".to_string()),
            company: Some("Acme Corp".to_string()),
            status: "wishlist".to_string(),
            applied_at: None,
            notes: Some("Initial note".to_string()),
            description: Some("Original job requirements and responsibilities".to_string()),
            location: Some("Remote".to_string()),
            favorite: true,
            appeal: None,
            application_ease: None,
            salary_min: None,
            salary_max: None,
            file: None,
            dry_run: false,
            continue_on_error: false,
            no_backup: false,
            skip_scrape: false,
        };
        handlers::handle_add(&mut conn, &paths, add_args, true, true)
            .await
            .unwrap();

        // 2. Resolve job ID by prefix / URL
        let job_id =
            handlers::resolve_target_job_id(&conn, "https://example.com/jobs/staff-eng").unwrap();
        assert!(!job_id.is_empty());

        let prefix = &job_id[..6];
        let resolved_by_prefix = handlers::resolve_target_job_id(&conn, prefix).unwrap();
        assert_eq!(resolved_by_prefix, job_id);

        // 3. Update job (including description)
        let update_args = UpdateArgs {
            targets: vec![job_id.clone()],
            dry_run: false,
            continue_on_error: false,
            no_backup: false,
            status: Some("interviewing".to_string()),
            applied_at: Some("today".to_string()),
            notes: None,
            append_note: Some("Passed initial screen".to_string()),
            description: Some("Updated responsibilities".to_string()),
            clear_description: false,
            title: None,
            company: None,
            location: None,
            favorite: false,
            unfavorite: false,
            archive: false,
            unarchive: false,
            appeal: None,
            clear_appeal: false,
            application_ease: None,
            clear_application_ease: false,
            company_stability: None,
            clear_company_stability: false,
            employment_stability: None,
            clear_employment_stability: false,
            company_stability_rationale: None,
            clear_company_stability_rationale: false,
            employment_stability_rationale: None,
            clear_employment_stability_rationale: false,
            salary_min: None,
            salary_max: None,
            clear_salary_min: false,
            clear_salary_max: false,
            url: None,
        };
        handlers::handle_update(&conn, &paths, update_args, true, true).unwrap();

        // 4. Add Note
        let note_args = NoteArgs {
            target: job_id.clone(),
            note: "Technical interview on Friday".to_string(),
        };
        handlers::handle_note(&conn, &paths, note_args, true, true).unwrap();

        // 5. Test CLI description subcommand directly
        let desc_args = DescriptionArgs {
            target: job_id.clone(),
            description: Some("Final edited job description via CLI".to_string()),
            file: None,
            stdin: false,
            show: false,
            clear: false,
        };
        handlers::handle_description(&conn, &paths, desc_args, true, true).unwrap();

        // 6. Get detail & verify description + notes + events
        let detail = crate::jobs::service::get_job_detail(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(detail.job.status, "interviewing");
        assert!(detail.job.is_favorite);
        assert_eq!(
            detail.job.description.as_deref(),
            Some("Final edited job description via CLI")
        );
        assert!(detail
            .job
            .notes
            .as_ref()
            .unwrap()
            .contains("Passed initial screen"));
        assert!(detail
            .job
            .notes
            .as_ref()
            .unwrap()
            .contains("Technical interview on Friday"));
        assert_eq!(detail.events.len(), 4); // created, favorited, status_changed, note_added
        assert!(detail.events.iter().any(|e| e.event_type == "note_added"));

        // 7. Clear description via CLI
        let clear_desc_args = DescriptionArgs {
            target: job_id.clone(),
            description: None,
            file: None,
            stdin: false,
            show: false,
            clear: true,
        };
        handlers::handle_description(&conn, &paths, clear_desc_args, true, true).unwrap();
        let cleared_detail = crate::jobs::service::get_job_detail(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(cleared_detail.job.description, None);

        // 8. List jobs with search across description
        let set_desc_again = DescriptionArgs {
            target: job_id.clone(),
            description: Some("Quantum cryptography experience required".to_string()),
            file: None,
            stdin: false,
            show: false,
            clear: false,
        };
        handlers::handle_description(&conn, &paths, set_desc_again, true, true).unwrap();

        let list_args = ListArgs {
            status: vec!["interviewing".to_string()],
            company: None,
            search: Some("Quantum".to_string()),
            location: None,
            date_field: None,
            date_from: None,
            date_to: None,
            remote: None,
            favorites: false,
            archived: false,
            limit: None,
            min_company_stability: None,
            min_employment_stability: None,
            updated_since: None,
            created_since: None,
            projection: ProjectionArgs {
                fields: Vec::new(),
                compact: false,
            },
        };
        let search_results = crate::jobs::service::list_jobs(
            &conn,
            crate::jobs::service::JobFilters {
                statuses: Some(list_args.status.clone()),
                company_id: list_args.company.clone(),
                posting_state: None,
                search: list_args.search.clone(),
                salary_min: None,
                salary_max: None,
                location: list_args.location.clone(),
                new_from_watch: None,
                is_favorite: None,
                is_archived: Some(false),
                limit: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(search_results.len(), 1);
        assert_eq!(search_results[0].job.id, job_id);

        // 9. Stats
        handlers::handle_stats(&conn, true).unwrap();

        // 10. Set, export, and clear overall appeal without touching favorite.
        let set_appeal = UpdateArgs {
            targets: vec![job_id.clone()],
            dry_run: false,
            continue_on_error: false,
            no_backup: false,
            status: None,
            applied_at: None,
            notes: None,
            append_note: None,
            description: None,
            clear_description: false,
            title: None,
            company: None,
            location: None,
            favorite: false,
            unfavorite: false,
            archive: false,
            unarchive: false,
            appeal: Some(4),
            clear_appeal: false,
            application_ease: None,
            clear_application_ease: false,
            company_stability: None,
            clear_company_stability: false,
            employment_stability: None,
            clear_employment_stability: false,
            company_stability_rationale: None,
            clear_company_stability_rationale: false,
            employment_stability_rationale: None,
            clear_employment_stability_rationale: false,
            salary_min: None,
            salary_max: None,
            clear_salary_min: false,
            clear_salary_max: false,
            url: None,
        };
        handlers::handle_update(&conn, &paths, set_appeal, true, true).unwrap();
        let scored = crate::jobs::service::get_job_detail(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(scored.job.appeal, Some(4));
        assert!(scored.job.is_favorite);
        let csv = std::fs::read_to_string(&paths.jobs_csv_path).unwrap();
        let parsed = crate::jobs::csv::parse_csv(&csv);
        let appeal_idx = parsed[0]
            .iter()
            .position(|header| header == "appeal")
            .unwrap();
        assert_eq!(
            parsed[0]
                .get(parsed[0].len().saturating_sub(2))
                .map(String::as_str),
            Some("company_stability")
        );
        assert_eq!(
            parsed[0].last().map(String::as_str),
            Some("employment_stability")
        );
        assert_eq!(parsed[1][appeal_idx], "4");
        let ease_idx = parsed[0]
            .iter()
            .position(|header| header == "application_ease")
            .unwrap();
        assert_eq!(parsed[1][ease_idx], "");

        let clear_appeal = UpdateArgs {
            targets: vec![job_id.clone()],
            dry_run: false,
            continue_on_error: false,
            no_backup: false,
            status: None,
            applied_at: None,
            notes: None,
            append_note: None,
            description: None,
            clear_description: false,
            title: None,
            company: None,
            location: None,
            favorite: false,
            unfavorite: false,
            archive: false,
            unarchive: false,
            appeal: None,
            clear_appeal: true,
            application_ease: None,
            clear_application_ease: false,
            company_stability: None,
            clear_company_stability: false,
            employment_stability: None,
            clear_employment_stability: false,
            company_stability_rationale: None,
            clear_company_stability_rationale: false,
            employment_stability_rationale: None,
            clear_employment_stability_rationale: false,
            salary_min: None,
            salary_max: None,
            clear_salary_min: false,
            clear_salary_max: false,
            url: None,
        };
        handlers::handle_update(&conn, &paths, clear_appeal, true, true).unwrap();
        let cleared = crate::jobs::service::get_job_detail(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(cleared.job.appeal, None);
        assert!(cleared.job.is_favorite);
        let cleared_csv = std::fs::read_to_string(&paths.jobs_csv_path).unwrap();
        let cleared_rows = crate::jobs::csv::parse_csv(&cleared_csv);
        assert_eq!(cleared_rows[1][appeal_idx], "");

        // 11. Set and clear application ease without touching favorite or appeal.
        let set_ease = UpdateArgs {
            targets: vec![job_id.clone()],
            dry_run: false,
            continue_on_error: false,
            no_backup: false,
            status: None,
            applied_at: None,
            notes: None,
            append_note: None,
            description: None,
            clear_description: false,
            title: None,
            company: None,
            location: None,
            favorite: false,
            unfavorite: false,
            archive: false,
            unarchive: false,
            appeal: None,
            clear_appeal: false,
            application_ease: Some(2),
            clear_application_ease: false,
            company_stability: None,
            clear_company_stability: false,
            employment_stability: None,
            clear_employment_stability: false,
            company_stability_rationale: None,
            clear_company_stability_rationale: false,
            employment_stability_rationale: None,
            clear_employment_stability_rationale: false,
            salary_min: None,
            salary_max: None,
            clear_salary_min: false,
            clear_salary_max: false,
            url: None,
        };
        handlers::handle_update(&conn, &paths, set_ease, true, true).unwrap();
        let eased = crate::jobs::service::get_job_detail(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(eased.job.application_ease, Some(2));
        assert_eq!(eased.job.appeal, None);
        assert!(eased.job.is_favorite);
        let eased_json = serde_json::to_value(&eased).unwrap();
        assert_eq!(eased_json["job"]["applicationEase"], 2);
        let listed = crate::jobs::service::list_jobs(
            &conn,
            crate::jobs::service::JobFilters {
                status: Some("interviewing".to_string()),
                ..crate::jobs::service::JobFilters::default()
            },
        )
        .unwrap();
        let listed_json = serde_json::to_value(&listed).unwrap();
        assert_eq!(listed_json[0]["job"]["applicationEase"], 2);
        let eased_csv = std::fs::read_to_string(&paths.jobs_csv_path).unwrap();
        let eased_rows = crate::jobs::csv::parse_csv(&eased_csv);
        assert_eq!(eased_rows[1][ease_idx], "2");

        let clear_ease = UpdateArgs {
            targets: vec![job_id.clone()],
            dry_run: false,
            continue_on_error: false,
            no_backup: false,
            status: None,
            applied_at: None,
            notes: None,
            append_note: None,
            description: None,
            clear_description: false,
            title: None,
            company: None,
            location: None,
            favorite: false,
            unfavorite: false,
            archive: false,
            unarchive: false,
            appeal: None,
            clear_appeal: false,
            application_ease: None,
            clear_application_ease: true,
            company_stability: None,
            clear_company_stability: false,
            employment_stability: None,
            clear_employment_stability: false,
            company_stability_rationale: None,
            clear_company_stability_rationale: false,
            employment_stability_rationale: None,
            clear_employment_stability_rationale: false,
            salary_min: None,
            salary_max: None,
            clear_salary_min: false,
            clear_salary_max: false,
            url: None,
        };
        handlers::handle_update(&conn, &paths, clear_ease, true, true).unwrap();
        let ease_cleared = crate::jobs::service::get_job_detail(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(ease_cleared.job.application_ease, None);
        assert!(ease_cleared.job.is_favorite);
        let ease_cleared_rows =
            crate::jobs::csv::parse_csv(&std::fs::read_to_string(&paths.jobs_csv_path).unwrap());
        assert_eq!(ease_cleared_rows[1][ease_idx], "");
    }

    fn insert_job(conn: &Connection, url: &str, title: &str) -> String {
        crate::jobs::service::create_job_from_url(
            conn,
            url,
            title,
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap()
        .0
        .id
    }

    fn rename_job_id(conn: &Connection, from: &str, to: &str) {
        conn.pragma_update(None, "foreign_keys", false).unwrap();
        conn.execute(
            "UPDATE job_events SET job_id = ?1 WHERE job_id = ?2",
            rusqlite::params![to, from],
        )
        .unwrap();
        conn.execute(
            "UPDATE jobs SET id = ?1 WHERE id = ?2",
            rusqlite::params![to, from],
        )
        .unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
    }

    fn csv_ids(csv: &str) -> Vec<String> {
        crate::jobs::csv::parse_csv(csv)
            .into_iter()
            .skip(1)
            .filter_map(|row| row.first().cloned())
            .collect()
    }

    fn delete_args(targets: &[&str], yes: bool, dry_run: bool) -> DeleteArgs {
        DeleteArgs {
            targets: targets.iter().map(|target| (*target).to_string()).collect(),
            yes,
            dry_run,
        }
    }

    #[test]
    fn delete_command_removes_jobs_from_db_and_csv() {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();

        let keep_id = insert_job(&conn, "https://example.com/jobs/keep", "Keep role");
        let prefix_id = insert_job(&conn, "https://example.com/jobs/prefix", "Prefix role");
        rename_job_id(&conn, &prefix_id, "pref2222-1111-1111-1111-111111111111");
        let prefix_id = "pref2222-1111-1111-1111-111111111111".to_string();
        let url_id = insert_job(&conn, "https://example.com/jobs/delete-by-url", "URL role");
        let first_shared = insert_job(&conn, "https://example.com/jobs/shared-a", "Shared A");
        let second_shared = insert_job(&conn, "https://example.com/jobs/shared-b", "Shared B");
        rename_job_id(&conn, &first_shared, "abc11111-1111-1111-1111-111111111111");
        rename_job_id(
            &conn,
            &second_shared,
            "abc11111-2222-2222-2222-222222222222",
        );
        let first_shared = "abc11111-1111-1111-1111-111111111111".to_string();
        let second_shared = "abc11111-2222-2222-2222-222222222222".to_string();

        crate::jobs::csv::export_jobs_csv(&conn, &paths.jobs_csv_path, None).unwrap();
        let before = csv_ids(&std::fs::read_to_string(&paths.jobs_csv_path).unwrap());
        assert!(before.contains(&prefix_id));
        assert!(before.contains(&keep_id));

        let missing = handlers::handle_delete(
            &conn,
            &paths,
            delete_args(&["missing-job"], true, false),
            true,
            true,
            false,
        );
        assert!(missing.unwrap_err().to_string().contains("No job found"));
        assert!(crate::jobs::service::get_job_by_id(&conn, &keep_id)
            .unwrap()
            .is_some());

        let ambiguous = handlers::handle_delete(
            &conn,
            &paths,
            delete_args(&["abc11111"], true, false),
            true,
            true,
            false,
        );
        assert!(ambiguous.unwrap_err().to_string().contains("Ambiguous"));
        assert!(crate::jobs::service::get_job_by_id(&conn, &first_shared)
            .unwrap()
            .is_some());
        assert!(crate::jobs::service::get_job_by_id(&conn, &second_shared)
            .unwrap()
            .is_some());

        let needs_yes = handlers::handle_delete(
            &conn,
            &paths,
            delete_args(&[&prefix_id], false, false),
            true,
            true,
            true,
        );
        assert!(needs_yes.unwrap_err().to_string().contains("without --yes"));
        assert!(crate::jobs::service::get_job_by_id(&conn, &prefix_id)
            .unwrap()
            .is_some());

        handlers::handle_delete(
            &conn,
            &paths,
            delete_args(&[&prefix_id], false, true),
            true,
            true,
            false,
        )
        .unwrap();
        assert!(crate::jobs::service::get_job_by_id(&conn, &prefix_id)
            .unwrap()
            .is_some());

        handlers::handle_delete(
            &conn,
            &paths,
            delete_args(&["pref2222", "pref2222"], true, false),
            true,
            true,
            false,
        )
        .unwrap();
        assert!(crate::jobs::service::get_job_by_id(&conn, &prefix_id)
            .unwrap()
            .is_none());
        assert!(crate::jobs::service::get_job_by_id(&conn, &keep_id)
            .unwrap()
            .is_some());

        handlers::handle_delete(
            &conn,
            &paths,
            delete_args(&["https://example.com/jobs/delete-by-url"], true, false),
            true,
            true,
            false,
        )
        .unwrap();
        assert!(crate::jobs::service::get_job_by_id(&conn, &url_id)
            .unwrap()
            .is_none());

        let partial = handlers::handle_delete(
            &conn,
            &paths,
            delete_args(&[&keep_id, "still-missing"], true, false),
            true,
            true,
            false,
        );
        assert!(partial.is_err());
        assert!(crate::jobs::service::get_job_by_id(&conn, &keep_id)
            .unwrap()
            .is_some());

        handlers::handle_delete(
            &conn,
            &paths,
            delete_args(&[&first_shared, &second_shared], true, false),
            true,
            true,
            false,
        )
        .unwrap();
        assert!(crate::jobs::service::get_job_by_id(&conn, &first_shared)
            .unwrap()
            .is_none());
        assert!(crate::jobs::service::get_job_by_id(&conn, &second_shared)
            .unwrap()
            .is_none());

        let csv = std::fs::read_to_string(&paths.jobs_csv_path).unwrap();
        let remaining = csv_ids(&csv);
        assert_eq!(remaining, vec![keep_id.clone()]);
        assert!(!csv.contains(&prefix_id));
        assert!(!csv.contains(&url_id));
        assert!(!csv.contains(&first_shared));

        let (_imported, exported) =
            crate::jobs::csv::sync_jobs_csv_with_disk(&paths.db_path, &paths.jobs_csv_path)
                .unwrap();
        assert_eq!(exported.row_count, 1);
        let after_sync = csv_ids(&std::fs::read_to_string(&paths.jobs_csv_path).unwrap());
        assert_eq!(after_sync, vec![keep_id.clone()]);
        assert!(crate::jobs::service::get_job_by_id(&conn, &prefix_id)
            .unwrap()
            .is_none());
        assert!(crate::jobs::service::get_job_by_id(&conn, &keep_id)
            .unwrap()
            .is_some());

        crate::jobs::service::delete_job(&conn, &keep_id).unwrap();
        assert!(
            csv_ids(&std::fs::read_to_string(&paths.jobs_csv_path).unwrap()).contains(&keep_id)
        );
        let (_imported, exported) =
            crate::jobs::csv::sync_jobs_csv_with_disk(&paths.db_path, &paths.jobs_csv_path)
                .unwrap();
        assert_eq!(exported.row_count, 0);
        assert!(csv_ids(&std::fs::read_to_string(&paths.jobs_csv_path).unwrap()).is_empty());
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn closed_status_keeps_the_job() {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();
        let job_id = insert_job(&conn, "https://example.com/jobs/close-me", "Close role");

        handlers::handle_update(
            &conn,
            &paths,
            UpdateArgs {
                targets: vec![job_id.clone()],
                dry_run: false,
                continue_on_error: false,
                no_backup: false,
                status: Some("closed".to_string()),
                applied_at: None,
                notes: None,
                append_note: None,
                description: None,
                clear_description: false,
                title: None,
                company: None,
                location: None,
                favorite: false,
                unfavorite: false,
                archive: false,
                unarchive: false,
                appeal: None,
                clear_appeal: false,
                application_ease: None,
                clear_application_ease: false,
                company_stability: None,
                clear_company_stability: false,
                employment_stability: None,
                clear_employment_stability: false,
                company_stability_rationale: None,
                clear_company_stability_rationale: false,
                employment_stability_rationale: None,
                clear_employment_stability_rationale: false,
                salary_min: None,
                salary_max: None,
                clear_salary_min: false,
                clear_salary_max: false,
                url: None,
            },
            true,
            true,
        )
        .unwrap();

        let job = crate::jobs::service::get_job_by_id(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(job.status, "closed");
        let rows =
            crate::jobs::csv::parse_csv(&std::fs::read_to_string(&paths.jobs_csv_path).unwrap());
        let status_idx = rows[0]
            .iter()
            .position(|header| header == "status")
            .unwrap();
        let row = rows
            .iter()
            .find(|row| row.first().map(String::as_str) == Some(job_id.as_str()))
            .unwrap();
        assert_eq!(row[status_idx], "closed");
    }

    /// Parse `jt <argv...>` and return the subcommand, so tests build args the
    /// same way the binary does.
    fn parse_command(argv: &[&str]) -> Commands {
        let mut full = vec!["job-tracker"];
        full.extend_from_slice(argv);
        Cli::try_parse_from(full).unwrap().command.unwrap()
    }

    #[test]
    fn parses_created_since_and_salary_flags() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "list",
            "--created-since",
            "2026-11-01T08:00:00Z",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::List(args)) => {
                assert_eq!(args.created_since.as_deref(), Some("2026-11-01T08:00:00Z"));
            }
            _ => panic!("Expected List command"),
        }
        let watches = Cli::try_parse_from([
            "job-tracker",
            "watches",
            "list",
            "--new-only",
            "--created-since",
            "2026-11-01",
        ])
        .unwrap();
        match watches.command {
            Some(Commands::Watches(WatchesArgs {
                command: Some(WatchCommands::List(args)),
            })) => {
                assert!(args.new_only);
                assert_eq!(args.created_since.as_deref(), Some("2026-11-01"));
            }
            _ => panic!("Expected watches list command"),
        }
        let update = update_args(&["job-1", "--salary-min", "120000", "--salary-max", "180000"]);
        assert_eq!(update.salary_min, Some(120000));
        assert_eq!(update.salary_max, Some(180000));
        assert!(!update.favorite);
        assert!(
            Cli::try_parse_from(["job-tracker", "update", "job-1", "--salary-min", "-5",]).is_err()
        );
        assert!(Cli::try_parse_from([
            "job-tracker",
            "update",
            "job-1",
            "--salary-min",
            "10",
            "--clear-salary-min",
        ])
        .is_err());
    }

    #[test]
    fn update_and_apply_round_trip_salary_bounds() {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();
        let job_id = insert_job(&conn, "https://example.com/jobs/comp", "Comp role");

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&job_id, "--salary-min", "100000", "--salary-max", "150000"]),
            true,
            true,
        )
        .unwrap();
        let saved = crate::jobs::service::get_job_by_id(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(saved.salary_min, Some(100000));
        assert_eq!(saved.salary_max, Some(150000));
        assert!(!saved.is_favorite);

        let projection = crate::cli::read::ReadProjection::new(
            &[
                "id".to_string(),
                "salaryMin".to_string(),
                "salaryMax".to_string(),
            ],
            false,
        )
        .unwrap();
        let listed = projection
            .list(
                &conn,
                &crate::jobs::service::JobFilters {
                    is_archived: Some(false),
                    ..crate::jobs::service::JobFilters::default()
                },
            )
            .unwrap();
        assert_eq!(listed[0]["salaryMin"], 100000);
        assert_eq!(listed[0]["salaryMax"], 150000);

        let inverted = handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&job_id, "--salary-min", "200000", "--salary-max", "100000"]),
            true,
            true,
        );
        assert!(inverted
            .unwrap_err()
            .to_string()
            .contains("Salary must use non-negative"));
        let unchanged = crate::jobs::service::get_job_by_id(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.salary_min, Some(100000));
        assert_eq!(unchanged.salary_max, Some(150000));

        handlers::apply_text(
            &conn,
            &paths,
            &format!(r#"{{"id":"{job_id}","salary_min":180000,"salaryMax":null}}"#),
            &ApplyArgs {
                file: PathBuf::from("-"),
                dry_run: false,
                continue_on_error: false,
                no_backup: true,
            },
            true,
            true,
        )
        .unwrap();
        let applied = crate::jobs::service::get_job_by_id(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(applied.salary_min, Some(180000));
        assert_eq!(applied.salary_max, None);
        assert!(!applied.is_favorite);

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&job_id, "--clear-salary-min"]),
            true,
            true,
        )
        .unwrap();
        let cleared = crate::jobs::service::get_job_by_id(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(cleared.salary_min, None);
        assert_eq!(cleared.salary_max, None);
        assert!(!cleared.is_favorite);
    }

    fn update_args(argv: &[&str]) -> UpdateArgs {
        let mut full = vec!["update"];
        full.extend_from_slice(argv);
        match parse_command(&full) {
            Commands::Update(args) => args,
            _ => panic!("Expected Update command"),
        }
    }

    #[test]
    fn single_target_rejects_batch_only_flags_without_writing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();
        let job_id = insert_job(&conn, "https://example.com/jobs/one-flag", "One role");

        for flag in ["--continue-on-error", "--no-backup"] {
            let err = handlers::handle_update(
                &conn,
                &paths,
                update_args(&[&job_id, "--status", "applied", flag]),
                true,
                true,
            )
            .unwrap_err();
            let message = err.to_string();
            assert!(message.contains(flag), "expected {flag} in {message}");
        }

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&job_id, "--status", "applied", "--dry-run"]),
            true,
            true,
        )
        .unwrap();
        let summary = handlers::take_batch_summary().expect("one-target dry-run summary");
        assert_eq!(summary["dryRun"], true);
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["applied"], 0);

        let job = crate::jobs::service::get_job_by_id(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(job.status, "wishlist");
        assert!(!paths.data_dir.join("backups").exists());
    }

    #[test]
    fn update_url_rewrites_canonical_url_and_preserves_job_fields() {
        let (_temp, paths, conn) = batch_fixture();
        let old_url = "https://boards.greenhouse.io/acme/jobs/111?utm_source=old";
        let job_id = insert_job(&conn, old_url, "Reposted role");
        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[
                &job_id,
                "--notes",
                "Keep this note",
                "--appeal",
                "4",
                "--favorite",
            ]),
            true,
            true,
        )
        .unwrap();
        seed_csv(&conn, &paths);

        let new_url = "https://job-boards.greenhouse.io/acme/jobs/222/?utm_campaign=repost";
        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&job_id, "--url", new_url]),
            true,
            true,
        )
        .unwrap();

        let saved = crate::jobs::service::get_job_by_id(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(saved.id, job_id);
        assert_eq!(saved.url, new_url);
        assert_eq!(
            saved.canonical_url,
            crate::util::normalize_canonical_url(new_url).unwrap()
        );
        assert_eq!(saved.status, "wishlist");
        assert_eq!(saved.notes.as_deref(), Some("Keep this note"));
        assert_eq!(saved.appeal, Some(4));
        assert!(saved.is_favorite);
        assert_eq!(saved.title, "Reposted role");

        let csv = csv_text(&paths);
        assert!(csv.contains(&saved.canonical_url), "{csv}");
        assert!(!csv.contains("jobs/111"), "{csv}");

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[
                "https://job-boards.greenhouse.io/acme/jobs/222",
                "--url",
                "https://job-boards.greenhouse.io/acme/jobs/333",
            ]),
            true,
            true,
        )
        .unwrap();
        let moved = crate::jobs::service::get_job_by_id(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(moved.id, job_id);
        assert_eq!(
            moved.canonical_url,
            "https://job-boards.greenhouse.io/acme/jobs/333"
        );
        assert!(moved.is_favorite);
    }

    #[test]
    fn update_url_dry_run_invalid_and_collision_write_nothing() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/keep", "Keep role");
        let second = insert_job(&conn, "https://example.com/jobs/other", "Other role");
        seed_csv(&conn, &paths);
        let before = csv_text(&paths);

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[
                &first,
                "--url",
                "https://example.com/jobs/moved?utm_source=x",
                "--dry-run",
            ]),
            true,
            true,
        )
        .unwrap();
        let summary = handlers::take_batch_summary().expect("url dry-run summary");
        assert_eq!(summary["dryRun"], true);
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["applied"], 0);
        let unchanged = crate::jobs::service::get_job_by_id(&conn, &first)
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.url, "https://example.com/jobs/keep");
        assert_eq!(csv_text(&paths), before);
        assert!(!paths.data_dir.join("backups").exists());

        let invalid = handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&first, "--url", "not-a-url"]),
            true,
            true,
        )
        .unwrap_err();
        assert!(invalid.to_string().contains("Invalid URL"), "{invalid}");

        let collision = handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&first, "--url", "https://example.com/jobs/other"]),
            true,
            true,
        )
        .unwrap_err();
        assert!(
            collision
                .to_string()
                .contains("A job with this URL is already tracked"),
            "{collision}"
        );
        let still = crate::jobs::service::get_job_by_id(&conn, &first)
            .unwrap()
            .unwrap();
        assert_eq!(still.canonical_url, "https://example.com/jobs/keep");
        assert_eq!(
            crate::jobs::service::get_job_by_id(&conn, &second)
                .unwrap()
                .unwrap()
                .canonical_url,
            "https://example.com/jobs/other"
        );
        assert_eq!(csv_text(&paths), before);
    }

    #[test]
    fn batch_url_dry_run_rejects_two_jobs_claiming_the_same_new_url() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/share-a", "First role");
        let second = insert_job(&conn, "https://example.com/jobs/share-b", "Second role");
        seed_csv(&conn, &paths);
        let before = csv_text(&paths);

        let err = handlers::handle_update(
            &conn,
            &paths,
            update_args(&[
                &first,
                &second,
                "--url",
                "https://example.com/jobs/shared?utm_source=x",
                "--dry-run",
            ]),
            true,
            true,
        )
        .unwrap_err();
        let (_message, summary) = batch_summary_failure(err);
        assert_eq!(summary["dryRun"], true);
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["applied"], 0);
        let failed = summary["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["ok"] == false)
            .expect("duplicate planned URL should fail a row");
        assert!(
            failed["error"]
                .as_str()
                .unwrap()
                .contains("A job with this URL is already tracked"),
            "{failed}"
        );
        assert_eq!(
            crate::jobs::service::get_job_by_id(&conn, &first)
                .unwrap()
                .unwrap()
                .canonical_url,
            "https://example.com/jobs/share-a"
        );
        assert_eq!(
            crate::jobs::service::get_job_by_id(&conn, &second)
                .unwrap()
                .unwrap()
                .canonical_url,
            "https://example.com/jobs/share-b"
        );
        assert_eq!(csv_text(&paths), before);
        assert!(!paths.data_dir.join("backups").exists());

        let write_err = handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&first, &second, "--url", "https://example.com/jobs/shared"]),
            true,
            true,
        )
        .unwrap_err();
        let (_write_message, write_summary) = batch_summary_failure(write_err);
        assert_eq!(write_summary["dryRun"], false);
        assert!(write_summary["backupPath"].is_null());
        assert_eq!(
            crate::jobs::service::get_job_by_id(&conn, &first)
                .unwrap()
                .unwrap()
                .canonical_url,
            "https://example.com/jobs/share-a"
        );
        assert!(!paths.data_dir.join("backups").exists());

        let apply_err = handlers::apply_text(
            &conn,
            &paths,
            &format!(
                "{{\"id\":\"{first}\",\"newUrl\":\"https://example.com/jobs/shared\"}}\n{{\"id\":\"{second}\",\"newUrl\":\"https://example.com/jobs/shared/?utm_medium=x\"}}\n"
            ),
            &ApplyArgs {
                file: PathBuf::from("-"),
                dry_run: true,
                continue_on_error: false,
                no_backup: false,
            },
            true,
            true,
        )
        .unwrap_err();
        let (_apply_message, apply_summary) = batch_summary_failure(apply_err);
        assert_eq!(apply_summary["dryRun"], true);
        assert!(apply_summary["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["ok"] == false
                && row["error"]
                    .as_str()
                    .unwrap()
                    .contains("A job with this URL is already tracked")));
        assert_eq!(csv_text(&paths), before);
    }

    #[test]
    fn apply_new_url_changes_link_and_url_key_still_identifies() {
        let (_temp, paths, conn) = batch_fixture();
        let job_id = insert_job(&conn, "https://example.com/jobs/apply-old", "Apply role");
        seed_csv(&conn, &paths);

        handlers::apply_text(
            &conn,
            &paths,
            &format!(
                r#"{{"url":"https://example.com/jobs/apply-old","newUrl":"https://example.com/jobs/apply-new/?utm_medium=x"}}"#
            ),
            &ApplyArgs {
                file: PathBuf::from("-"),
                dry_run: true,
                continue_on_error: false,
                no_backup: false,
            },
            true,
            true,
        )
        .unwrap();
        let dry = handlers::take_batch_summary().expect("apply dry-run");
        assert_eq!(dry["dryRun"], true);
        assert_eq!(
            crate::jobs::service::get_job_by_id(&conn, &job_id)
                .unwrap()
                .unwrap()
                .url,
            "https://example.com/jobs/apply-old"
        );

        handlers::apply_text(
            &conn,
            &paths,
            &format!(
                r#"{{"id":"{job_id}","new_url":"https://example.com/jobs/apply-new/?utm_medium=x","status":"wishlist"}}"#
            ),
            &ApplyArgs {
                file: PathBuf::from("-"),
                dry_run: false,
                continue_on_error: false,
                no_backup: true,
            },
            true,
            true,
        )
        .unwrap();
        let saved = crate::jobs::service::get_job_by_id(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.url,
            "https://example.com/jobs/apply-new/?utm_medium=x"
        );
        assert_eq!(saved.canonical_url, "https://example.com/jobs/apply-new");
        assert_eq!(saved.status, "wishlist");
        assert!(csv_text(&paths).contains("https://example.com/jobs/apply-new"));

        let rejected = crate::cli::apply::parse_apply_line(
            r#"{"id":"job-1","canonicalUrl":"https://example.com/jobs/x"}"#,
        )
        .unwrap_err();
        assert!(rejected.to_string().contains("newUrl"), "{rejected}");
    }

    #[test]
    fn update_url_refreshes_watch_posting_id_for_sync() {
        let (_temp, paths, conn) = batch_fixture();
        let job_id = insert_job(
            &conn,
            "https://boards.greenhouse.io/acme/jobs/111",
            "Watch role",
        );
        conn.execute(
            "UPDATE jobs SET source = 'greenhouse', source_external_id = '111' WHERE id = ?1",
            rusqlite::params![job_id],
        )
        .unwrap();

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[
                &job_id,
                "--url",
                "https://boards.greenhouse.io/acme/jobs/222",
            ]),
            true,
            true,
        )
        .unwrap();
        let saved = crate::jobs::service::get_job_by_id(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(saved.source_external_id.as_deref(), Some("222"));
        assert_eq!(saved.source, "greenhouse");
    }

    fn batch_fixture() -> (tempfile::TempDir, DataPaths, Connection) {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();
        handlers::reset_csv_sync_count();
        (temp_dir, paths, conn)
    }

    fn seed_csv(conn: &Connection, paths: &DataPaths) {
        crate::jobs::csv::export_jobs_csv(conn, &paths.jobs_csv_path, None).unwrap();
    }

    fn csv_text(paths: &DataPaths) -> String {
        std::fs::read_to_string(&paths.jobs_csv_path).unwrap()
    }

    fn job_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .unwrap()
    }

    fn job_status(conn: &Connection, job_id: &str) -> String {
        crate::jobs::service::get_job_by_id(conn, job_id)
            .unwrap()
            .unwrap()
            .status
    }

    fn status_changed_count(conn: &Connection, job_id: &str) -> i64 {
        event_type_count(conn, job_id, "status_changed")
    }

    fn event_type_count(conn: &Connection, job_id: &str, event_type: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM job_events WHERE job_id = ?1 AND type = ?2",
            rusqlite::params![job_id, event_type],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn apply_command(file: &str, extra: &[&str]) -> ApplyArgs {
        let mut argv = vec!["job-tracker", "apply", "--file", file];
        argv.extend_from_slice(extra);
        match Cli::try_parse_from(argv).unwrap().command.unwrap() {
            Commands::Apply(args) => args,
            _ => panic!("Expected Apply command"),
        }
    }

    fn assert_batch_connection_closed(conn: &Connection) {
        assert!(conn.is_autocommit());
        assert!(
            conn.execute_batch("RELEASE batch_row").is_err(),
            "batch_row savepoint was left open"
        );
    }

    fn backup_names(paths: &DataPaths) -> Vec<String> {
        let dir = paths.data_dir.join("backups");
        let mut names = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        names.sort();
        names
    }

    fn backup_main_files(paths: &DataPaths) -> Vec<std::path::PathBuf> {
        let dir = paths.data_dir.join("backups");
        let mut files = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("job-tracker-") && name.ends_with(".db") {
                    files.push(entry.path());
                }
            }
        }
        files.sort();
        files
    }

    fn sidecar(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        std::path::PathBuf::from(name)
    }

    fn assert_timestamped_backup(path: &std::path::Path) {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        assert!(
            name.starts_with("job-tracker-") && name.ends_with(".db") && !name.contains(':'),
            "backup path {name} is not a filesystem-safe timestamped name"
        );
        let stamp = name
            .trim_start_matches("job-tracker-")
            .trim_end_matches(".db");
        assert!(
            stamp.contains('T') && stamp.contains('Z'),
            "backup stamp {stamp} is not ISO-like"
        );
    }

    /// Row failures already printed the summary. The error code is what stops
    /// `main` from printing a second JSON object.
    fn batch_summary_failure(err: crate::error::AppError) -> (String, serde_json::Value) {
        let parts = err.code_parts();
        assert_eq!(parts.code, super::BATCH_UPDATE_FAILED_CODE, "{err}");
        assert_eq!(parts.category, "summary");
        assert!(super::suppresses_followup_json_error(&parts.code));
        let summary = handlers::take_batch_summary().expect("printed batch summary");
        (parts.message, summary)
    }

    #[test]
    fn batch_update_two_ids_writes_two_status_events_and_one_csv() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/batch-1", "First role");
        let second = insert_job(&conn, "https://example.com/jobs/batch-2", "Second role");
        seed_csv(&conn, &paths);
        handlers::reset_csv_sync_count();

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&first, &second, "--status", "applied", "--no-backup"]),
            true,
            true,
        )
        .unwrap();

        assert_eq!(handlers::csv_sync_count(), 1);
        assert_batch_connection_closed(&conn);
        assert!(!paths.data_dir.join("backups").exists());
        let summary = handlers::take_batch_summary().expect("batch summary");
        assert_eq!(summary["dryRun"], false);
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["applied"], 2);
        assert_eq!(summary["failed"], 0);
        let results = summary["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert!(results
            .iter()
            .all(|row| row["ok"] == true && row["error"].is_null()));
        assert_eq!(job_count(&conn), 2);
        for id in [&first, &second] {
            let job = crate::jobs::service::get_job_by_id(&conn, id)
                .unwrap()
                .unwrap();
            assert_eq!(job.status, "applied");
            assert!(!job.is_favorite);
            assert_eq!(status_changed_count(&conn, id), 1);
            assert_eq!(csv_cell(&paths, id, "status"), "applied");
        }
    }

    /// Req 9.4: a status/score batch leaves stored favorites alone unless
    /// `--favorite` or a JSONL `favorite` key is explicit.
    #[test]
    fn batch_status_and_score_leaves_favorites_unless_explicit() {
        let (_temp, paths, conn) = batch_fixture();
        let favorited = insert_job(&conn, "https://example.com/jobs/fav-keep", "Favorited role");
        let plain = insert_job(&conn, "https://example.com/jobs/fav-plain", "Plain role");
        let explicit = insert_job(
            &conn,
            "https://example.com/jobs/fav-explicit",
            "Explicit role",
        );
        crate::jobs::service::set_job_favorite(&conn, &favorited, true).unwrap();
        seed_csv(&conn, &paths);
        handlers::reset_csv_sync_count();

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[
                &favorited,
                &plain,
                "--status",
                "applied",
                "--application-ease",
                "4",
                "--no-backup",
            ]),
            true,
            true,
        )
        .unwrap();

        assert_eq!(handlers::csv_sync_count(), 1);
        assert!(!paths.data_dir.join("backups").exists());
        let summary = handlers::take_batch_summary().expect("status batch summary");
        assert_eq!(summary["applied"], 2);
        assert_eq!(summary["failed"], 0);

        let kept = crate::jobs::service::get_job_by_id(&conn, &favorited)
            .unwrap()
            .unwrap();
        assert_eq!(kept.status, "applied");
        assert_eq!(kept.application_ease, Some(4));
        assert!(kept.is_favorite);
        assert_eq!(event_type_count(&conn, &favorited, "favorited"), 1);
        assert_eq!(event_type_count(&conn, &favorited, "unfavorited"), 0);
        assert_eq!(csv_cell(&paths, &favorited, "status"), "applied");
        assert_eq!(csv_cell(&paths, &favorited, "application_ease"), "4");

        let still_plain = crate::jobs::service::get_job_by_id(&conn, &plain)
            .unwrap()
            .unwrap();
        assert_eq!(still_plain.status, "applied");
        assert_eq!(still_plain.application_ease, Some(4));
        assert!(!still_plain.is_favorite);
        assert_eq!(event_type_count(&conn, &plain, "favorited"), 0);
        assert_eq!(csv_cell(&paths, &plain, "status"), "applied");
        assert_eq!(csv_cell(&paths, &plain, "application_ease"), "4");

        let untouched = crate::jobs::service::get_job_by_id(&conn, &explicit)
            .unwrap()
            .unwrap();
        assert_eq!(untouched.status, "wishlist");
        assert!(!untouched.is_favorite);
        assert_eq!(job_count(&conn), 3);

        handlers::reset_csv_sync_count();
        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[
                &plain,
                &explicit,
                "--favorite",
                "--appeal",
                "3",
                "--no-backup",
            ]),
            true,
            true,
        )
        .unwrap();
        assert_eq!(handlers::csv_sync_count(), 1);
        for id in [&plain, &explicit] {
            let job = crate::jobs::service::get_job_by_id(&conn, id)
                .unwrap()
                .unwrap();
            assert!(job.is_favorite, "{id}");
            assert_eq!(job.appeal, Some(3), "{id}");
            assert_eq!(event_type_count(&conn, id, "favorited"), 1, "{id}");
        }
        let still_kept = crate::jobs::service::get_job_by_id(&conn, &favorited)
            .unwrap()
            .unwrap();
        assert!(still_kept.is_favorite);
        assert_eq!(still_kept.appeal, None);
        assert_eq!(still_kept.status, "applied");
        assert_eq!(still_kept.application_ease, Some(4));

        let omitted = insert_job(&conn, "https://example.com/jobs/fav-omit", "Omitted role");
        let marked = insert_job(&conn, "https://example.com/jobs/fav-mark", "Marked role");
        handlers::reset_csv_sync_count();
        let text = format!(
            "{{\"id\":\"{favorited}\",\"status\":\"interviewing\"}}\n\
             {{\"id\":\"{omitted}\",\"status\":\"closed\",\"applicationEase\":2}}\n\
             {{\"id\":\"{marked}\",\"favorite\":true,\"appeal\":5}}\n"
        );
        handlers::apply_text(
            &conn,
            &paths,
            &text,
            &apply_command("favorites.jsonl", &["--no-backup"]),
            true,
            true,
        )
        .unwrap();

        assert_eq!(handlers::csv_sync_count(), 1);
        assert!(!paths.data_dir.join("backups").exists());
        assert_eq!(job_count(&conn), 5);
        let summary = handlers::take_batch_summary().expect("apply summary");
        assert_eq!(summary["applied"], 3);
        assert_eq!(summary["failed"], 0);

        let after_favorited = crate::jobs::service::get_job_by_id(&conn, &favorited)
            .unwrap()
            .unwrap();
        assert_eq!(after_favorited.status, "interviewing");
        assert!(after_favorited.is_favorite);
        assert_eq!(after_favorited.application_ease, Some(4));
        assert_eq!(event_type_count(&conn, &favorited, "favorited"), 1);

        let after_omitted = crate::jobs::service::get_job_by_id(&conn, &omitted)
            .unwrap()
            .unwrap();
        assert_eq!(after_omitted.status, "closed");
        assert_eq!(after_omitted.application_ease, Some(2));
        assert!(!after_omitted.is_favorite);
        assert_eq!(event_type_count(&conn, &omitted, "favorited"), 0);

        let after_marked = crate::jobs::service::get_job_by_id(&conn, &marked)
            .unwrap()
            .unwrap();
        assert!(after_marked.is_favorite);
        assert_eq!(after_marked.appeal, Some(5));
        assert_eq!(after_marked.status, "wishlist");
        assert_eq!(event_type_count(&conn, &marked, "favorited"), 1);
        assert_batch_connection_closed(&conn);
    }

    #[test]
    fn batch_all_or_nothing_missing_target_leaves_db_and_csv_untouched() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/miss-1", "First role");
        let second = insert_job(&conn, "https://example.com/jobs/miss-2", "Second role");
        seed_csv(&conn, &paths);
        let before = csv_text(&paths);
        handlers::reset_csv_sync_count();

        let err = handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&first, "missing-job", &second, "--status", "applied"]),
            true,
            true,
        )
        .unwrap_err();

        let (message, summary) = batch_summary_failure(err);
        assert!(message.contains("missing-job"), "{message}");
        assert_eq!(summary["dryRun"], false);
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["applied"], 0);
        assert_eq!(summary["failed"], 3);
        let results = summary["results"].as_array().unwrap();
        let missing = results
            .iter()
            .find(|row| row["target"] == "missing-job")
            .unwrap();
        assert_eq!(missing["ok"], false);
        assert!(missing["error"].as_str().unwrap().contains("missing-job"));
        assert!(results.iter().all(|row| row["ok"] == false));
        assert_eq!(handlers::csv_sync_count(), 0);
        assert_eq!(csv_text(&paths), before);
        assert_eq!(job_status(&conn, &first), "wishlist");
        assert_eq!(job_status(&conn, &second), "wishlist");
        assert_eq!(status_changed_count(&conn, &first), 0);
        assert_eq!(status_changed_count(&conn, &second), 0);
        assert_eq!(job_count(&conn), 2);
        assert_batch_connection_closed(&conn);
        assert!(!paths.data_dir.join("backups").exists());
    }

    #[test]
    fn batch_all_or_nothing_write_failure_rolls_back_and_skips_csv() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/roll-1", "First role");
        let second = insert_job(&conn, "https://example.com/jobs/roll-2", "Second role");
        seed_csv(&conn, &paths);
        let before = csv_text(&paths);
        handlers::reset_csv_sync_count();

        let text = format!(
            "{{\"id\":\"{first}\",\"status\":\"applied\"}}\n{{\"id\":\"{second}\",\"company\":\" \"}}\n"
        );
        let err = handlers::apply_text(
            &conn,
            &paths,
            &text,
            &apply_command("batch.jsonl", &[]),
            true,
            true,
        )
        .unwrap_err();

        let (message, summary) = batch_summary_failure(err);
        assert!(
            message.contains("Company name cannot be empty"),
            "{message}"
        );
        let results = summary["results"].as_array().unwrap();
        assert!(results.iter().any(|row| {
            !row["ok"].as_bool().unwrap()
                && row["error"]
                    .as_str()
                    .unwrap()
                    .contains("Company name cannot be empty")
        }));
        assert_eq!(summary["applied"], 0);
        assert!(summary["failed"].as_u64().unwrap() >= 1);
        // The copy is taken before BEGIN, so a later rollback still leaves one backup.
        let backups = backup_main_files(&paths);
        assert_eq!(backups.len(), 1, "{:?}", backup_names(&paths));
        assert_timestamped_backup(&backups[0]);
        assert_eq!(summary["backupPath"], backups[0].display().to_string());
        assert_eq!(backup_names(&paths).len(), 1);
        let snapshot = Connection::open(&backups[0]).unwrap();
        assert_eq!(job_status(&snapshot, &first), "wishlist");
        assert_eq!(handlers::csv_sync_count(), 0);
        assert_eq!(csv_text(&paths), before);
        assert_eq!(job_status(&conn, &first), "wishlist");
        assert_eq!(job_status(&conn, &second), "wishlist");
        assert_eq!(status_changed_count(&conn, &first), 0);
        assert_eq!(job_count(&conn), 2);
        assert_batch_connection_closed(&conn);
    }

    #[test]
    fn batch_continue_on_error_commits_successes_and_syncs_csv_once() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/keep-1", "First role");
        let second = insert_job(&conn, "https://example.com/jobs/keep-2", "Second role");
        let third = insert_job(&conn, "https://example.com/jobs/keep-3", "Third role");
        seed_csv(&conn, &paths);
        handlers::reset_csv_sync_count();

        let text = format!(
            "{{\"id\":\"{first}\",\"status\":\"applied\"}}\n\
             {{\"id\":\"missing-job\",\"status\":\"interviewing\"}}\n\
             {{\"id\":\"{second}\",\"company\":\" \"}}\n\
             {{\"id\":\"{third}\",\"status\":\"closed\"}}\n"
        );
        let err = handlers::apply_text(
            &conn,
            &paths,
            &text,
            &apply_command("batch.jsonl", &["--continue-on-error", "--no-backup"]),
            true,
            true,
        )
        .unwrap_err();

        let (message, summary) = batch_summary_failure(err);
        assert!(message.contains("missing-job"), "{message}");
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["applied"], 2);
        assert_eq!(summary["failed"], 2);
        let results = summary["results"].as_array().unwrap();
        assert_eq!(results.len(), 4);
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[0]["status"], "applied");
        assert!(results[0]["error"].is_null());
        assert_eq!(results[1]["ok"], false);
        assert_eq!(results[1]["target"], "missing-job");
        assert!(results[1]["error"]
            .as_str()
            .unwrap()
            .contains("missing-job"));
        assert_eq!(results[2]["ok"], false);
        assert!(results[2]["error"]
            .as_str()
            .unwrap()
            .contains("Company name cannot be empty"));
        assert_eq!(results[3]["ok"], true);
        assert_eq!(results[3]["status"], "closed");
        assert_eq!(handlers::csv_sync_count(), 1);
        assert_eq!(job_status(&conn, &first), "applied");
        assert_eq!(status_changed_count(&conn, &first), 1);
        assert_eq!(csv_cell(&paths, &first, "status"), "applied");
        assert_eq!(job_status(&conn, &second), "wishlist");
        assert_eq!(status_changed_count(&conn, &second), 0);
        assert_eq!(csv_cell(&paths, &second, "status"), "wishlist");
        assert_eq!(job_status(&conn, &third), "closed");
        assert_eq!(status_changed_count(&conn, &third), 1);
        assert_eq!(csv_cell(&paths, &third, "status"), "closed");
        assert_eq!(job_count(&conn), 3);
        assert_batch_connection_closed(&conn);
        assert!(!paths.data_dir.join("backups").exists());
    }

    #[test]
    fn apply_jsonl_delete_does_not_remove_the_job() {
        let (temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/del-1", "Keep one");
        let second = insert_job(&conn, "https://example.com/jobs/del-2", "Keep two");
        seed_csv(&conn, &paths);
        let before = csv_text(&paths);
        drop(conn);

        let file = temp.path().join("delete.jsonl");
        std::fs::write(
            &file,
            format!(
                "{{\"id\":\"{first}\",\"delete\":true}}\n{{\"id\":\"{second}\",\"hard_delete\":true}}\n"
            ),
        )
        .unwrap();
        handlers::reset_csv_sync_count();
        let err = handlers::handle_apply(
            &paths,
            apply_command(file.to_str().unwrap(), &[]),
            true,
            true,
        )
        .unwrap_err();

        let (message, summary) = batch_summary_failure(err);
        assert!(message.contains("cannot delete"), "{message}");
        assert_eq!(summary["applied"], 0);
        assert!(summary["backupPath"].is_null());
        let results = summary["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|row| {
            row["ok"] == false && row["error"].as_str().unwrap().contains("cannot delete")
        }));
        assert_eq!(handlers::csv_sync_count(), 0);
        assert_eq!(csv_text(&paths), before);
        assert!(!paths.data_dir.join("backups").exists());
        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(job_count(&conn), 2);
        assert_eq!(job_status(&conn, &first), "wishlist");
        assert_eq!(job_status(&conn, &second), "wishlist");
    }

    #[test]
    fn apply_closed_and_archive_keep_the_job() {
        let (_temp, paths, conn) = batch_fixture();
        let closed = insert_job(&conn, "https://example.com/jobs/closed-1", "Close role");
        let archived = insert_job(&conn, "https://example.com/jobs/arch-1", "Archive role");
        seed_csv(&conn, &paths);
        handlers::reset_csv_sync_count();

        let text = format!(
            "{{\"id\":\"{closed}\",\"url\":\"https://example.com/jobs/closed-1\",\"status\":\"closed\"}}\n\
             {{\"id\":\"{archived}\",\"archive\":true}}\n"
        );
        handlers::apply_text(
            &conn,
            &paths,
            &text,
            &apply_command("batch.jsonl", &["--no-backup"]),
            true,
            true,
        )
        .unwrap();

        assert_eq!(handlers::csv_sync_count(), 1);
        assert_eq!(job_count(&conn), 2);
        assert_eq!(job_status(&conn, &closed), "closed");
        assert_eq!(status_changed_count(&conn, &closed), 1);
        assert_eq!(csv_cell(&paths, &closed, "status"), "closed");
        assert_eq!(job_status(&conn, &archived), "archived");
        assert_eq!(status_changed_count(&conn, &archived), 1);
        assert_eq!(csv_cell(&paths, &archived, "status"), "archived");
        assert_batch_connection_closed(&conn);
        assert!(!paths.data_dir.join("backups").exists());
    }

    #[test]
    fn apply_id_and_url_must_resolve_to_the_same_job() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/same-1", "First role");
        let second = insert_job(&conn, "https://example.com/jobs/same-2", "Second role");
        seed_csv(&conn, &paths);
        let before = csv_text(&paths);
        handlers::reset_csv_sync_count();

        let disagree = format!(
            "{{\"id\":\"{first}\",\"status\":\"applied\"}}\n\
             {{\"id\":\"{first}\",\"url\":\"https://example.com/jobs/same-2\",\"status\":\"interviewing\"}}\n"
        );
        let err = handlers::apply_text(
            &conn,
            &paths,
            &disagree,
            &apply_command("batch.jsonl", &[]),
            true,
            true,
        )
        .unwrap_err();
        let (message, _summary) = batch_summary_failure(err);
        assert!(message.contains("different jobs"), "{message}");
        assert_eq!(handlers::csv_sync_count(), 0);
        assert_eq!(csv_text(&paths), before);
        assert_eq!(job_status(&conn, &first), "wishlist");
        assert_eq!(job_status(&conn, &second), "wishlist");

        handlers::reset_csv_sync_count();
        let agree = format!(
            "{{\"id\":\"{first}\",\"url\":\"https://example.com/jobs/same-1\",\"status\":\"applied\"}}\n"
        );
        handlers::apply_text(
            &conn,
            &paths,
            &agree,
            &apply_command("batch.jsonl", &[]),
            true,
            true,
        )
        .unwrap();
        assert_eq!(handlers::csv_sync_count(), 1);
        assert_eq!(job_status(&conn, &first), "applied");
        assert_eq!(job_status(&conn, &second), "wishlist");
        assert_eq!(status_changed_count(&conn, &first), 1);
        assert_eq!(job_count(&conn), 2);
    }

    #[test]
    fn batch_dry_run_writes_nothing_and_duplicate_ids_reject_before_write() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/dry-1", "First role");
        let second = insert_job(&conn, "https://example.com/jobs/dry-2", "Second role");
        seed_csv(&conn, &paths);
        let before = csv_text(&paths);
        handlers::reset_csv_sync_count();

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&first, &second, "--status", "applied", "--dry-run"]),
            true,
            true,
        )
        .unwrap();
        let summary = handlers::take_batch_summary().expect("dry-run summary");
        assert_eq!(summary["dryRun"], true);
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["applied"], 0);
        assert_eq!(summary["failed"], 0);
        let results = summary["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|row| {
            row["ok"] == true
                && row["status"] == "applied"
                && row["error"].is_null()
                && row["id"].is_string()
        }));
        assert_eq!(handlers::csv_sync_count(), 0);
        assert_eq!(csv_text(&paths), before);
        assert_eq!(job_status(&conn, &first), "wishlist");
        assert_eq!(job_status(&conn, &second), "wishlist");
        assert!(!paths.data_dir.join("backups").exists());

        let err = handlers::handle_update(
            &conn,
            &paths,
            update_args(&[
                &first,
                "missing-job",
                "--status",
                "applied",
                "--dry-run",
                "--continue-on-error",
            ]),
            true,
            true,
        )
        .unwrap_err();
        let (message, summary) = batch_summary_failure(err);
        assert!(message.contains("missing-job"), "{message}");
        assert_eq!(summary["dryRun"], true);
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["applied"], 0);
        let bad = summary["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["target"] == "missing-job")
            .unwrap();
        assert_eq!(bad["ok"], false);
        assert!(bad["error"].as_str().unwrap().contains("missing-job"));
        assert_eq!(handlers::csv_sync_count(), 0);
        assert_eq!(job_status(&conn, &first), "wishlist");

        let err = handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&first, &first, "--status", "applied", "--continue-on-error"]),
            true,
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains(&first), "{err}");
        assert_ne!(err.code_parts().code, super::BATCH_UPDATE_FAILED_CODE);
        assert!(!super::suppresses_followup_json_error(
            &err.code_parts().code
        ));
        assert!(handlers::take_batch_summary().is_none());
        assert_eq!(job_status(&conn, &first), "wishlist");
        assert_eq!(status_changed_count(&conn, &first), 0);
        assert_eq!(handlers::csv_sync_count(), 0);
        assert_eq!(csv_text(&paths), before);

        let err = handlers::handle_update(
            &conn,
            &paths,
            update_args(&[
                &first,
                "https://example.com/jobs/dry-1",
                "--status",
                "interviewing",
            ]),
            true,
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains(&first), "{err}");
        assert_eq!(job_status(&conn, &first), "wishlist");
        assert_eq!(job_status(&conn, &second), "wishlist");
        assert_eq!(handlers::csv_sync_count(), 0);
        assert!(!paths.data_dir.join("backups").exists());
        assert_batch_connection_closed(&conn);
    }

    #[test]
    fn two_row_apply_creates_exactly_one_backup_and_writes_both_rows() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/bak-1", "First role");
        let second = insert_job(&conn, "https://example.com/jobs/bak-2", "Second role");
        seed_csv(&conn, &paths);
        handlers::reset_csv_sync_count();
        assert!(!PathBuf::from(format!("{}-wal", paths.db_path.display())).exists());
        assert!(!PathBuf::from(format!("{}-shm", paths.db_path.display())).exists());

        let text = format!(
            "{{\"id\":\"{first}\",\"status\":\"applied\"}}\n{{\"id\":\"{second}\",\"status\":\"interviewing\"}}\n"
        );
        handlers::apply_text(
            &conn,
            &paths,
            &text,
            &apply_command("batch.jsonl", &[]),
            true,
            true,
        )
        .unwrap();

        let backups = backup_main_files(&paths);
        assert_eq!(backups.len(), 1, "{:?}", backup_names(&paths));
        assert_eq!(backup_names(&paths).len(), 1);
        assert_timestamped_backup(&backups[0]);
        let summary = handlers::take_batch_summary().expect("batch summary");
        assert_eq!(summary["dryRun"], false);
        assert_eq!(summary["backupPath"], backups[0].display().to_string());
        assert_eq!(summary["applied"], 2);
        assert_eq!(summary["failed"], 0);
        let results = summary["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert!(results
            .iter()
            .all(|row| row["ok"] == true && row["error"].is_null()));
        assert_eq!(results[0]["status"], "applied");
        assert_eq!(results[1]["status"], "interviewing");

        let snapshot = Connection::open(&backups[0]).unwrap();
        assert_eq!(job_status(&snapshot, &first), "wishlist");
        assert_eq!(job_status(&snapshot, &second), "wishlist");
        assert_eq!(job_status(&conn, &first), "applied");
        assert_eq!(job_status(&conn, &second), "interviewing");
        assert_eq!(status_changed_count(&conn, &first), 1);
        assert_eq!(status_changed_count(&conn, &second), 1);
        assert_eq!(handlers::csv_sync_count(), 1);
        assert_eq!(csv_cell(&paths, &first, "status"), "applied");
        assert_eq!(csv_cell(&paths, &second, "status"), "interviewing");
        assert_eq!(job_count(&conn), 2);
        assert_batch_connection_closed(&conn);
    }

    #[test]
    fn backup_db_once_snapshots_wal_without_copying_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch(
            "CREATE TABLE t (v TEXT NOT NULL); INSERT INTO t (v) VALUES ('in-wal');",
        )
        .unwrap();

        let raw = temp.path().join("raw-main.db");
        std::fs::copy(&paths.db_path, &raw).unwrap();
        let raw_conn = Connection::open(&raw).unwrap();
        let raw_seen: Result<String, _> =
            raw_conn.query_row("SELECT v FROM t", [], |row| row.get(0));
        assert!(
            raw_seen.as_deref() != Ok("in-wal"),
            "fixture checkpointed the WAL into the main file, so this test no longer proves the snapshot includes uncheckpointed frames"
        );

        let dest = handlers::backup_db_once(&conn, &paths).unwrap();
        assert_timestamped_backup(&dest);
        assert!(!sidecar(&dest, "-wal").exists());
        assert!(!sidecar(&dest, "-shm").exists());
        let snap = Connection::open(&dest).unwrap();
        let seen: String = snap
            .query_row("SELECT v FROM t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(seen, "in-wal");

        conn.execute("UPDATE t SET v = 'after'", []).unwrap();
        let still: String = Connection::open(&dest)
            .unwrap()
            .query_row("SELECT v FROM t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(still, "in-wal");
        assert_eq!(backup_main_files(&paths).len(), 1);
    }

    #[test]
    fn cli_backup_file_name_matches_only_what_backup_db_once_writes() {
        for good in [
            "job-tracker-2026-11-28T08-07-19Z.db",
            "job-tracker-2026-11-28T08-07-19Z-2.db",
            "job-tracker-2026-11-28T08-07-19Z-137.db",
        ] {
            assert!(handlers::is_cli_backup_file_name(good), "{good}");
        }
        for bad in [
            "job-tracker.db",
            "job-tracker-20261128-120719.db",
            "job-tracker-2026-11-28T08-07-19Z.db-wal",
            "job-tracker-2026-11-28T08-07-19Z-.db",
            "job-tracker-2026-11-28T08-07-19Z-x.db",
            "job-tracker-2026-11-28T08-07-19Z.json",
            "job-tracker-2026-11-28T08:07:19Z.db",
            "backup-20261009-115640",
            "jobs.csv",
            "my-job-tracker-2026-11-28T08-07-19Z.db",
        ] {
            assert!(!handlers::is_cli_backup_file_name(bad), "{bad}");
        }
    }

    #[test]
    fn new_backup_removes_older_cli_backups_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        conn.execute_batch("CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('x');")
            .unwrap();

        let dir = paths.data_dir.join("backups");
        std::fs::create_dir_all(&dir).unwrap();
        let old_a = dir.join("job-tracker-2020-01-01T00-00-00Z.db");
        let old_b = dir.join("job-tracker-2020-01-01T00-00-00Z-2.db");
        let old_wal = dir.join("job-tracker-2020-01-01T00-00-00Z.db-wal");
        let keep_other_file = dir.join("job-tracker-notes.txt");
        let keep_manual = dir.join("job-tracker-20201231-120000.db");
        let keep_dir = dir.join("job-tracker-2020-01-01T00-00-00Z-3.db");
        for f in [&old_a, &old_b, &old_wal, &keep_other_file, &keep_manual] {
            std::fs::write(f, b"old").unwrap();
        }
        std::fs::create_dir(&keep_dir).unwrap();
        // Sibling housekeeping that must never be touched.
        let old_folder = paths.data_dir.join("backup-20261009-115640");
        std::fs::create_dir_all(&old_folder).unwrap();
        std::fs::write(old_folder.join("job-tracker.db"), b"oct").unwrap();

        let dest = handlers::backup_db_once(&conn, &paths).unwrap();

        assert!(dest.is_file());
        assert!(!old_a.exists() && !old_b.exists() && !old_wal.exists());
        assert!(keep_other_file.is_file());
        assert!(keep_manual.is_file());
        assert!(keep_dir.is_dir());
        assert!(old_folder.join("job-tracker.db").is_file());
        let snap = Connection::open(&dest).unwrap();
        let v: String = snap.query_row("SELECT v FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(v, "x");

        // A second backup replaces the first: only the newest remains.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let second = handlers::backup_db_once(&conn, &paths).unwrap();
        assert_ne!(second, dest);
        assert!(second.is_file());
        assert!(!dest.exists());
        let remaining: Vec<_> = backup_main_files(&paths)
            .into_iter()
            .filter(|p| {
                p.is_file()
                    && handlers::is_cli_backup_file_name(&p.file_name().unwrap().to_string_lossy())
            })
            .collect();
        assert_eq!(remaining, vec![second]);
    }

    #[test]
    fn concurrent_backups_publish_one_complete_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp.path().to_path_buf());
        let conn = Connection::open(&paths.db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('snapshot');")
            .unwrap();
        let first = handlers::backup_db_once(&conn, &paths).unwrap();

        let lock = std::fs::OpenOptions::new()
            .write(true)
            .open(paths.data_dir.join(".cli-backup.lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let (ready, started) = std::sync::mpsc::channel();
        let (completed, results) = std::sync::mpsc::channel();
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let paths = paths.clone();
                let ready = ready.clone();
                let completed = completed.clone();
                std::thread::spawn(move || {
                    let conn = Connection::open(&paths.db_path).unwrap();
                    ready.send(()).unwrap();
                    completed
                        .send(handlers::backup_db_once(&conn, &paths))
                        .unwrap();
                })
            })
            .collect();
        started.recv().unwrap();
        started.recv().unwrap();
        assert!(results
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err());
        assert_eq!(backup_main_files(&paths), vec![first]);
        drop(lock);
        for worker in workers {
            worker.join().unwrap();
        }
        let completed = [
            results.recv().unwrap().unwrap(),
            results.recv().unwrap().unwrap(),
        ];
        assert_ne!(completed[0], completed[1]);
        let remaining = backup_main_files(&paths);
        assert_eq!(remaining.len(), 1);
        assert!(completed.contains(&remaining[0]));
        let conn = Connection::open(&remaining[0]).unwrap();
        let saved: String = conn
            .query_row("SELECT v FROM t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(saved, "snapshot");
    }

    #[cfg(unix)]
    #[test]
    fn failed_backup_keeps_the_previous_backup() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        conn.execute_batch("CREATE TABLE t (v TEXT);").unwrap();
        let first = handlers::backup_db_once(&conn, &paths).unwrap();

        let dir = paths.data_dir.join("backups");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let result = handlers::backup_db_once(&conn, &paths);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        if result.is_ok() {
            // Running as a user that ignores directory permissions (e.g. root):
            // nothing to assert about the failure path.
            return;
        }
        assert!(
            first.is_file(),
            "previous backup must survive a failed backup"
        );
        assert_eq!(backup_main_files(&paths), vec![first]);
    }

    #[test]
    fn no_backup_and_dry_run_create_no_backup_files() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/skip-1", "First role");
        let second = insert_job(&conn, "https://example.com/jobs/skip-2", "Second role");
        seed_csv(&conn, &paths);
        let before = csv_text(&paths);
        handlers::reset_csv_sync_count();

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&first, &second, "--status", "applied", "--no-backup"]),
            true,
            true,
        )
        .unwrap();
        assert!(backup_names(&paths).is_empty());
        assert!(!paths.data_dir.join("backups").exists());
        let summary = handlers::take_batch_summary().unwrap();
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["applied"], 2);
        assert_eq!(summary["failed"], 0);
        assert_eq!(job_status(&conn, &first), "applied");
        assert_eq!(handlers::csv_sync_count(), 1);

        handlers::reset_csv_sync_count();
        let csv_after_write = csv_text(&paths);
        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&first, &second, "--status", "closed", "--dry-run"]),
            true,
            true,
        )
        .unwrap();
        assert!(!paths.data_dir.join("backups").exists());
        assert_eq!(csv_text(&paths), csv_after_write);
        assert_eq!(job_status(&conn, &first), "applied");
        assert_eq!(job_status(&conn, &second), "applied");
        assert_eq!(handlers::csv_sync_count(), 0);
        let dry = handlers::take_batch_summary().unwrap();
        assert_eq!(dry["dryRun"], true);
        assert!(dry["backupPath"].is_null());
        assert_eq!(dry["applied"], 0);
        assert_eq!(dry["failed"], 0);
        assert_eq!(dry["results"].as_array().unwrap().len(), 2);
        assert!(dry["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["ok"] == true && row["status"] == "closed" && row["error"].is_null()));
        assert_eq!(csv_text(&paths), csv_after_write);
        assert_ne!(before, csv_after_write);
        assert_batch_connection_closed(&conn);
    }

    #[test]
    fn backup_io_failure_aborts_before_any_row_write() {
        let (_temp, paths, conn) = batch_fixture();
        let first = insert_job(&conn, "https://example.com/jobs/io-1", "First role");
        let second = insert_job(&conn, "https://example.com/jobs/io-2", "Second role");
        seed_csv(&conn, &paths);
        let before = csv_text(&paths);
        handlers::reset_csv_sync_count();
        std::fs::write(paths.data_dir.join("backups"), b"not a directory").unwrap();

        let err = handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&first, &second, "--status", "applied"]),
            true,
            true,
        )
        .unwrap_err();

        let message = err.to_string();
        assert!(message.contains("backup"), "{message}");
        assert_ne!(err.code_parts().code, super::BATCH_UPDATE_FAILED_CODE);
        assert!(!super::suppresses_followup_json_error(
            &err.code_parts().code
        ));
        assert!(handlers::take_batch_summary().is_none());
        assert_eq!(handlers::csv_sync_count(), 0);
        assert_eq!(csv_text(&paths), before);
        assert_eq!(job_status(&conn, &first), "wishlist");
        assert_eq!(job_status(&conn, &second), "wishlist");
        assert_eq!(status_changed_count(&conn, &first), 0);
        assert_eq!(status_changed_count(&conn, &second), 0);
        assert_eq!(job_count(&conn), 2);
        assert_batch_connection_closed(&conn);
        assert!(paths.data_dir.join("backups").is_file());
    }

    #[test]
    fn single_target_update_does_not_create_a_backup() {
        let (_temp, paths, conn) = batch_fixture();
        let job_id = insert_job(&conn, "https://example.com/jobs/solo-backup", "Solo role");
        seed_csv(&conn, &paths);
        handlers::reset_csv_sync_count();

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&job_id, "--status", "applied"]),
            true,
            true,
        )
        .unwrap();

        assert_eq!(job_status(&conn, &job_id), "applied");
        assert_eq!(status_changed_count(&conn, &job_id), 1);
        assert_eq!(handlers::csv_sync_count(), 1);
        assert_eq!(csv_cell(&paths, &job_id, "status"), "applied");
        assert!(!paths.data_dir.join("backups").exists());
        assert!(handlers::take_batch_summary().is_none());
        assert_eq!(job_count(&conn), 1);

        let printed = handlers::take_single_update_json().expect("one-target JSON");
        for batch_key in ["dryRun", "backupPath", "applied", "failed", "results"] {
            assert!(
                printed.get(batch_key).is_none(),
                "one-target JSON must be a JobDetail, not the batch envelope (has {batch_key})"
            );
        }
        let detail: crate::models::JobDetail =
            serde_json::from_value(printed).expect("one-target JSON is a JobDetail");
        assert_eq!(detail.job.id, job_id);
        assert_eq!(detail.job.status, "applied");
        assert_eq!(detail.job.title, "Solo role");
        assert_eq!(detail.company.name, "Acme");
        assert!(detail.attached.is_empty());
        assert!(detail
            .events
            .iter()
            .any(|event| event.event_type == "status_changed"));
    }

    #[test]
    fn followup_json_error_is_suppressed_only_after_a_summary() {
        assert!(super::suppresses_followup_json_error(
            super::BATCH_UPDATE_FAILED_CODE
        ));
        assert!(super::suppresses_followup_json_error(
            super::SCORE_IMPORT_FAILED_CODE
        ));
        assert!(super::suppresses_followup_json_error(
            super::WATCH_PRUNE_POST_COMMIT_FAILED_CODE
        ));
        assert!(!super::suppresses_followup_json_error("error"));
        assert!(!super::suppresses_followup_json_error("io"));
        let ordinary = crate::error::AppError::from("database not found");
        assert_eq!(super::cli_error_text(&ordinary), ordinary.to_string());
        let post_commit = crate::error::AppError::coded(
            super::WATCH_PRUNE_POST_COMMIT_FAILED_CODE,
            "summary",
            "1 deletion(s) already committed\nRepair the jobs CSV from the database: jt watches prune --refresh-csv-only",
        );
        assert_eq!(
            super::cli_error_text(&post_commit),
            post_commit.code_parts().message
        );
        assert!(super::cli_error_text(&post_commit).contains("already committed"));
        assert_ne!(super::cli_error_text(&post_commit), post_commit.to_string());
    }

    #[test]
    fn apply_missing_file_does_not_create_a_database() {
        let temp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp.path().to_path_buf());
        let missing = temp.path().join("missing.jsonl");
        let err = handlers::handle_apply(
            &paths,
            apply_command(missing.to_str().unwrap(), &[]),
            true,
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Failed to read JSONL"), "{err}");
        assert!(!paths.db_path.exists());
        assert!(!paths.data_dir.join("backups").exists());
    }

    fn list_args(argv: &[&str]) -> ListArgs {
        let mut full = vec!["list"];
        full.extend_from_slice(argv);
        match parse_command(&full) {
            Commands::List(args) => args,
            _ => panic!("Expected List command"),
        }
    }

    fn csv_cell(paths: &DataPaths, job_id: &str, column: &str) -> String {
        let rows =
            crate::jobs::csv::parse_csv(&std::fs::read_to_string(&paths.jobs_csv_path).unwrap());
        let idx = rows[0].iter().position(|h| h == column).unwrap();
        rows.iter()
            .find(|row| row.first().map(String::as_str) == Some(job_id))
            .unwrap()[idx]
            .clone()
    }

    #[test]
    fn company_stability_flag_errors_and_help() {
        use clap::CommandFactory;
        let message = crate::models::COMPANY_STABILITY_RANGE_MESSAGE;
        for argv in [
            ["update", "job_1", "--company-stability", "0"],
            ["update", "job_1", "--company-stability", "3.5"],
            ["list", "--min-company-stability", "6", "--json"],
            ["list", "--min-company-stability", "x", "--json"],
        ] {
            let mut full = vec!["job-tracker"];
            full.extend_from_slice(&argv);
            let error = Cli::try_parse_from(full).unwrap_err().to_string();
            assert!(error.contains(message), "{argv:?}: {error}");
        }
        assert!(Cli::try_parse_from(["job-tracker", "list", "--min-company-stability"]).is_err());

        // Req 3.5: both flags together is a conflict naming both.
        let conflict = Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_1",
            "--company-stability",
            "3",
            "--clear-company-stability",
        ])
        .unwrap_err();
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
        let conflict = conflict.to_string();
        assert!(conflict.contains("--company-stability"));
        assert!(conflict.contains("--clear-company-stability"));

        let mut cmd = Cli::command();
        let update_help = cmd
            .find_subcommand_mut("update")
            .unwrap()
            .render_long_help()
            .to_string();
        for needle in [
            "--company-stability",
            "--clear-company-stability",
            "1 (least stable) to 5 (most stable)",
            "applied to every job at the job's company",
            "--employment-stability",
            "--clear-employment-stability",
            "--company-stability-rationale",
            "--clear-company-stability-rationale",
            "--employment-stability-rationale",
            "--clear-employment-stability-rationale",
        ] {
            assert!(
                update_help.contains(needle),
                "update help missing {needle:?}"
            );
        }
        let list_help = cmd
            .find_subcommand_mut("list")
            .unwrap()
            .render_long_help()
            .to_string();
        for needle in [
            "--min-company-stability",
            ">= N",
            "1-5",
            "5 = most stable",
            "unscored companies are excluded",
            "--min-employment-stability",
            "5 = most secure",
        ] {
            assert!(list_help.contains(needle), "list help missing {needle:?}");
        }
    }

    #[test]
    fn employment_score_flags_parse_strictly_and_conflicts_are_named() {
        let parsed = Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_1",
            "--company-stability",
            "03",
            "--employment-stability",
            "5",
            "--company-stability-rationale",
            "  steady  ",
        ])
        .unwrap();
        match parsed.command.unwrap() {
            Commands::Update(args) => {
                assert_eq!(args.company_stability, Some(3));
                assert_eq!(args.employment_stability, Some(5));
                assert_eq!(
                    args.company_stability_rationale.as_deref(),
                    Some("  steady  ")
                );
            }
            _ => panic!("Expected Update command"),
        }

        for argv in [
            vec!["job-tracker", "list", "--min-employment-stability", "0"],
            vec![
                "job-tracker",
                "update",
                "job_1",
                "--employment-stability",
                "+3",
            ],
        ] {
            let error = Cli::try_parse_from(argv).unwrap_err().to_string();
            assert!(
                error.contains(EMPLOYMENT_STABILITY_RANGE_MESSAGE),
                "{error}"
            );
        }

        let dual_invalid = Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_1",
            "--company-stability",
            "0",
            "--employment-stability",
            "0",
        ])
        .unwrap_err()
        .to_string();
        assert!(
            dual_invalid.contains(crate::models::COMPANY_STABILITY_RANGE_MESSAGE)
                || dual_invalid.contains(EMPLOYMENT_STABILITY_RANGE_MESSAGE)
        );

        let conflict = Cli::try_parse_from([
            "job-tracker",
            "update",
            "job_1",
            "--company-stability-rationale",
            "why",
            "--clear-company-stability",
        ])
        .unwrap_err();
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
        let message = conflict.to_string();
        assert!(message.contains("--company-stability-rationale"));
        assert!(message.contains("--clear-company-stability"));
    }

    #[test]
    fn backfill_conflicts_report_once_after_stderr_write() {
        let conn = Connection::open_in_memory().unwrap();
        migrate::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO company_stability_backfill_conflicts
             (company_id, company_name, values_json, reported, created_at)
             VALUES (?1, ?2, ?3, 0, ?4)",
            rusqlite::params!["conflict-id", "Acme", "[1,5]", crate::util::now_iso()],
        )
        .unwrap();

        handlers::report_unreported_backfill_conflicts(&conn).unwrap();
        let reported: i64 = conn
            .query_row(
                "SELECT reported FROM company_stability_backfill_conflicts WHERE company_id = 'conflict-id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reported, 1);
        handlers::report_unreported_backfill_conflicts(&conn).unwrap();
    }

    #[test]
    fn company_stability_update_set_keep_clear_and_csv_mirror() {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();
        let job_id = insert_job(&conn, "https://example.com/jobs/stable", "Stable role");
        let other_id = insert_job(&conn, "https://example.com/jobs/other", "Other role");
        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&job_id, "--appeal", "2", "--application-ease", "5"]),
            true,
            true,
        )
        .unwrap();
        let get = |id: &str| {
            crate::jobs::service::get_job_by_id(&conn, id)
                .unwrap()
                .unwrap()
        };

        // Set (Req 3.1, 3.12): only Company_Stability changes; CSV shows it.
        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&job_id, "--company-stability", "4"]),
            true,
            true,
        )
        .unwrap();
        let job = get(&job_id);
        assert_eq!(job.company_stability, Some(4));
        assert_eq!((job.appeal, job.application_ease), (Some(2), Some(5)));
        assert_eq!(job.status, "wishlist");
        assert!(!job.is_favorite);
        assert_eq!(csv_cell(&paths, &job_id, "company_stability"), "4");

        // Employment and rationale flags share the same company-scoped write.
        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[
                &job_id,
                "--employment-stability",
                "03",
                "--company-stability-rationale",
                "  durable cash flow  ",
            ]),
            true,
            true,
        )
        .unwrap();
        let detail = crate::jobs::service::get_job_detail(&conn, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(detail.job.employment_stability, Some(3));
        assert_eq!(
            detail.company.scores.company_stability_rationale.as_deref(),
            Some("durable cash flow")
        );
        assert_eq!(csv_cell(&paths, &job_id, "employment_stability"), "3");

        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&job_id, "--clear-company-stability-rationale"]),
            true,
            true,
        )
        .unwrap();
        assert_eq!(
            crate::jobs::service::get_job_detail(&conn, &job_id)
                .unwrap()
                .unwrap()
                .company
                .scores
                .company_stability_rationale,
            None
        );

        // Keep (Req 3.3): an update without either flag leaves the score.
        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&job_id, "--status", "applied"]),
            true,
            true,
        )
        .unwrap();
        assert_eq!(get(&job_id).company_stability, Some(4));
        assert_eq!(csv_cell(&paths, &job_id, "company_stability"), "4");

        // Missing id (Req 3.6): fails, nothing changes.
        let missing = handlers::handle_update(
            &conn,
            &paths,
            update_args(&["missing-job", "--company-stability", "1"]),
            true,
            true,
        );
        assert!(missing.unwrap_err().to_string().contains("No job found"));
        assert_eq!(get(&job_id).company_stability, Some(4));
        assert_eq!(get(&other_id).company_stability, Some(4));

        // Table and detail output print to stdout, which libtest captures and
        // the tests cannot read; run them as smoke checks only (Req 3.8, 3.9).
        let listed =
            crate::jobs::service::list_jobs(&conn, crate::jobs::service::JobFilters::default())
                .unwrap();
        super::output::format_jobs_table(&listed);
        let detail = crate::jobs::service::get_job_detail(&conn, &job_id)
            .unwrap()
            .unwrap();
        super::output::format_job_detail(&detail);
        handlers::handle_update(&conn, &paths, update_args(&[&job_id]), false, false).unwrap();

        // Clear (Req 3.2): twice, the second time on an already-unscored job.
        for _ in 0..2 {
            handlers::handle_update(
                &conn,
                &paths,
                {
                    let args = update_args(&[&job_id, "--clear-company-stability"]);
                    assert!(args.clear_company_stability);
                    args
                },
                true,
                true,
            )
            .unwrap();
            let job = get(&job_id);
            let raw_company: Option<i64> = conn
                .query_row(
                    "SELECT company_stability FROM companies WHERE id = (SELECT company_id FROM jobs WHERE id = ?1)",
                    rusqlite::params![job_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(raw_company, None);
            assert_eq!(job.company_stability, None);
            assert_eq!((job.appeal, job.application_ease), (Some(2), Some(5)));
            assert_eq!(csv_cell(&paths, &job_id, "company_stability"), "");
        }
    }

    #[test]
    fn list_min_company_stability_filter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();
        let scored = insert_job(&conn, "https://example.com/jobs/scored", "Scored");
        let unscored = insert_job(&conn, "https://example.com/jobs/unscored", "Unscored");
        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&unscored, "--company", "Other"]),
            true,
            true,
        )
        .unwrap();
        handlers::handle_update(
            &conn,
            &paths,
            update_args(&[&scored, "--company-stability", "3"]),
            true,
            true,
        )
        .unwrap();

        // Without the flag (Req 8.2) the parsed args carry no minimum, and the
        // same filters handle_list builds include unscored jobs.
        let plain = list_args(&["--json"]);
        assert_eq!(plain.min_company_stability, None);
        handlers::handle_list(&conn, &paths, plain, true).unwrap();
        let ids = |min: Option<i64>| -> Vec<String> {
            crate::jobs::service::list_jobs(
                &conn,
                crate::jobs::service::JobFilters {
                    is_archived: Some(false),
                    min_company_stability: min,
                    ..Default::default()
                },
            )
            .unwrap()
            .into_iter()
            .map(|item| item.job.id)
            .collect()
        };
        let all = ids(None);
        assert!(all.contains(&scored) && all.contains(&unscored));
        assert_eq!(ids(Some(3)), vec![scored.clone()]);

        // No matches with --json (Req 8.3): succeeds and the payload is `[]`.
        let strict = list_args(&["--min-company-stability", "5", "--json"]);
        assert_eq!(strict.min_company_stability, Some(5));
        handlers::handle_list(&conn, &paths, strict, true).unwrap();
        let empty = ids(Some(5));
        assert!(empty.is_empty());
        let none: Vec<crate::models::JobListItem> = Vec::new();
        assert_eq!(serde_json::to_string_pretty(&none).unwrap(), "[]");
    }
    #[test]
    fn ordinary_conflict_startup_reports_and_marks_once() {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO company_stability_backfill_conflicts
             (company_id, company_name, values_json, reported, created_at)
             VALUES ('conflict-id', 'Acme', '[1,5]', 0, ?1)",
            [crate::util::now_iso()],
        )
        .unwrap();
        drop(conn);

        let connection = super::open_cli_connection_for_command(&paths, false, false).unwrap();
        let reported: i64 = connection
            .query_row(
                "SELECT reported FROM company_stability_backfill_conflicts WHERE company_id = 'conflict-id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reported, 1);
        drop(connection);
        let connection = super::open_cli_connection_for_command(&paths, false, false).unwrap();
        let reported_again: i64 = connection
            .query_row(
                "SELECT reported FROM company_stability_backfill_conflicts WHERE company_id = 'conflict-id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reported_again, 1);
    }

    #[test]
    fn json_and_quiet_startup_suppress_backfill_conflict_reporting() {
        for (json, quiet) in [(true, false), (false, true)] {
            let temp_dir = tempfile::tempdir().unwrap();
            let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
            paths.ensure_dirs().unwrap();
            let conn = Connection::open(&paths.db_path).unwrap();
            migrate::migrate(&conn).unwrap();
            conn.execute(
                "INSERT INTO company_stability_backfill_conflicts
                 (company_id, company_name, values_json, reported, created_at)
                 VALUES ('conflict-id', 'Acme', '[1,5]', 0, ?1)",
                [crate::util::now_iso()],
            )
            .unwrap();
            drop(conn);

            let connection = super::open_cli_connection_for_command(&paths, json, quiet).unwrap();
            let reported: i64 = connection
                .query_row(
                    "SELECT reported FROM company_stability_backfill_conflicts WHERE company_id = 'conflict-id'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(reported, 0, "json={json}, quiet={quiet}");
        }
    }

    #[tokio::test]
    async fn run_jobs_path_suppresses_backfill_conflict_reporting() {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO company_stability_backfill_conflicts
             (company_id, company_name, values_json, reported, created_at)
             VALUES ('conflict-id', 'Acme', '[1,5]', 0, ?1)",
            [crate::util::now_iso()],
        )
        .unwrap();
        drop(conn);

        let cli = Cli::try_parse_from([
            "job-tracker",
            "--data-dir",
            paths.data_dir.to_str().unwrap(),
            "--run-jobs",
        ])
        .unwrap();
        let _ = super::run_cli(cli).await;
        let conn = Connection::open(&paths.db_path).unwrap();
        let reported: i64 = conn
            .query_row(
                "SELECT reported FROM company_stability_backfill_conflicts WHERE company_id = 'conflict-id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reported, 0);
    }

    #[test]
    fn dual_invalid_cli_scores_fail_before_opening_database() {
        let temp_dir = tempfile::tempdir().unwrap();
        let data_dir = temp_dir.path().join("data");
        let error = Cli::try_parse_from([
            "job-tracker",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "update",
            "job-1",
            "--company-stability",
            "0",
            "--employment-stability",
            "6",
        ])
        .unwrap_err()
        .to_string();
        assert!(error.contains("stability"));
        assert!(!data_dir.join("job-tracker.db").exists());
    }

    #[test]
    fn scores_import_help_and_human_summary_contract() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        let scores_help = command
            .find_subcommand_mut("scores")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(scores_help.contains("import"));
        assert!(scores_help.contains("company score files"));
        let import_help = command
            .find_subcommand_mut("scores")
            .unwrap()
            .find_subcommand_mut("import")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(import_help.contains("JSON score file to read"));
        assert!(import_help.contains("--yes"));

        let mut summary = crate::cli::importer::ImportSummary::new(true);
        summary.conflicts.push(crate::cli::importer::ImportItem {
            position: Some(2),
            name: "Acme entry".to_string(),
            company_id: Some("acme-id".to_string()),
            company_name: Some("Acme".to_string()),
            reason: Some("duplicate entries".to_string()),
        });
        let output = crate::cli::importer::format_summary(&summary, false, false).unwrap();
        assert!(output.contains("Score import plan (dry run):"));
        assert!(output.contains("Conflicts (1):"));
        assert!(output.contains("[2] Acme entry: Acme: duplicate entries"));
    }

    fn exists_db() -> (tempfile::TempDir, DataPaths, Connection) {
        let temp_dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp_dir.path().join("data"));
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate::migrate(&conn).unwrap();
        (temp_dir, paths, conn)
    }

    fn set_status(conn: &Connection, id: &str, status: &str) {
        conn.execute(
            "UPDATE jobs SET status = ?1 WHERE id = ?2",
            rusqlite::params![status, id],
        )
        .unwrap();
    }

    #[test]
    fn parses_exists_args() {
        let cli = Cli::try_parse_from([
            "job-tracker",
            "--json",
            "exists",
            "https://example.com/a",
            "https://example.com/b",
            "--stdin",
        ])
        .unwrap();
        assert!(cli.json);
        match cli.command {
            Some(Commands::Exists(args)) => {
                assert_eq!(
                    args.urls,
                    vec![
                        "https://example.com/a".to_string(),
                        "https://example.com/b".to_string()
                    ]
                );
                assert!(args.stdin);
            }
            _ => panic!("Expected Exists command"),
        }
    }

    #[test]
    fn exists_help_documents_examples_and_exit_codes() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        let help = command
            .find_subcommand_mut("exists")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(help.contains("Examples:"));
        assert!(help.contains("jt exists \"https://boards.greenhouse.io/stripe/jobs/123\" --json"));
        assert!(help.contains("--stdin"));
        assert!(help.contains("Exit status"));
        assert!(help.contains("archived"));
        assert!(help.contains("read-only"));
    }

    #[test]
    fn collect_exists_urls_trims_positionals_and_skips_blank_stdin_lines() {
        let urls = handlers::collect_exists_urls(
            &["  https://example.com/a  ".to_string()],
            Some("\nhttps://example.com/b/\n\n  https://example.com/c  \n"),
        )
        .unwrap();
        assert_eq!(
            urls,
            vec![
                "https://example.com/a".to_string(),
                "https://example.com/b/".to_string(),
                "https://example.com/c".to_string(),
            ]
        );
        assert!(handlers::collect_exists_urls(&[], None).is_err());
        assert!(handlers::collect_exists_urls(&[String::new()], None).is_err());
        assert!(handlers::collect_exists_urls(&[], Some("\n  \n")).is_err());
    }

    #[test]
    fn exists_matches_canonical_url_including_archived_and_closed() {
        let (_temp, _paths, conn) = exists_db();
        let stored = "https://jobs.example.com/role/design";
        let id = insert_job(&conn, stored, "Design");
        let variant = "https://Jobs.Example.com/role/design/?utm_source=x&gh_src=y#frag";
        let trailing = "https://jobs.example.com/role/design/";

        let hit = handlers::lookup_url_exists(&conn, variant).unwrap();
        assert!(hit.exists);
        assert_eq!(hit.id.as_deref(), Some(id.as_str()));
        assert_eq!(hit.status.as_deref(), Some("wishlist"));
        assert_eq!(hit.canonical_url.as_deref(), Some(stored));
        assert_eq!(hit.url, variant);
        assert_eq!(handlers::resolve_target_job_id(&conn, variant).unwrap(), id);
        assert_eq!(
            handlers::lookup_url_exists(&conn, trailing)
                .unwrap()
                .id
                .as_deref(),
            Some(id.as_str())
        );

        set_status(&conn, &id, "closed");
        assert_eq!(
            handlers::lookup_url_exists(&conn, stored)
                .unwrap()
                .status
                .as_deref(),
            Some("closed")
        );

        let archived_url = "https://jobs.example.com/role/archived";
        let archived_id = insert_job(&conn, archived_url, "Archived role");
        set_status(&conn, &archived_id, "archived");
        let archived = handlers::lookup_url_exists(&conn, archived_url).unwrap();
        assert!(archived.exists);
        assert_eq!(archived.status.as_deref(), Some("archived"));
        assert_eq!(archived.id.as_deref(), Some(archived_id.as_str()));
    }

    #[test]
    fn exists_reports_missing_urls_and_falls_back_to_exact_raw_url() {
        let (_temp, _paths, conn) = exists_db();
        let missing = handlers::lookup_url_exists(&conn, "https://example.com/missing").unwrap();
        assert!(!missing.exists);
        assert_eq!(
            missing.canonical_url.as_deref(),
            Some("https://example.com/missing")
        );
        assert!(missing.id.is_none());
        assert!(missing.status.is_none());
        let missing_json = serde_json::to_value(&missing).unwrap();
        assert!(missing_json.get("id").is_none());
        assert!(missing_json.get("status").is_none());
        assert_eq!(missing_json["exists"], false);
        assert_eq!(missing_json["url"], "https://example.com/missing");

        let unparsed = handlers::lookup_url_exists(&conn, "not a url").unwrap();
        assert!(!unparsed.exists);
        assert!(unparsed.canonical_url.is_none());
        assert_eq!(
            handlers::format_exists_line(&unparsed),
            "not a url not-found"
        );

        let raw = "https://example.com/jobs/1";
        let id = insert_job(&conn, raw, "Role");
        conn.execute(
            "UPDATE jobs SET canonical_url = ?1 WHERE id = ?2",
            rusqlite::params!["https://example.com/jobs/legacy", id],
        )
        .unwrap();
        let hit = handlers::lookup_url_exists(&conn, raw).unwrap();
        assert!(hit.exists);
        assert_eq!(hit.id.as_deref(), Some(id.as_str()));
        assert_eq!(
            hit.canonical_url.as_deref(),
            Some("https://example.com/jobs/legacy")
        );
        assert_eq!(
            handlers::format_exists_line(&hit),
            format!("{raw} found {id} wishlist canonical=https://example.com/jobs/legacy")
        );
        let favorite: i64 = conn
            .query_row(
                "SELECT is_favorite FROM jobs WHERE id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(favorite, 0);
    }

    #[test]
    fn exists_multiple_urls_keep_order_and_shape_json() {
        let (_temp, _paths, conn) = exists_db();
        let found_url = "https://example.com/jobs/found";
        let id = insert_job(&conn, found_url, "Found");
        let missing_url = "https://example.com/jobs/missing";
        let results = vec![
            handlers::lookup_url_exists(&conn, found_url).unwrap(),
            handlers::lookup_url_exists(&conn, missing_url).unwrap(),
        ];
        assert_eq!(results[0].id.as_deref(), Some(id.as_str()));
        assert!(!results[1].exists);
        assert_eq!(handlers::exists_status_code(&results), 1);
        assert_eq!(handlers::exists_status_code(&results[..1]), 0);

        let one = handlers::exists_json_value(&results[..1]).unwrap();
        assert!(one.is_object());
        assert_eq!(one["exists"], true);
        assert_eq!(one["id"], id);
        assert_eq!(one["status"], "wishlist");
        assert_eq!(one["canonicalUrl"], found_url);

        let many = handlers::exists_json_value(&results).unwrap();
        assert!(many.is_array());
        assert_eq!(many.as_array().unwrap().len(), 2);
        assert_eq!(many[0]["exists"], true);
        assert_eq!(many[1]["exists"], false);
        assert!(many[1].get("id").is_none());
    }

    #[test]
    fn exists_ambiguous_raw_url_is_an_error() {
        let (_temp, _paths, conn) = exists_db();
        let first = insert_job(&conn, "https://example.com/jobs/a", "A");
        let second = insert_job(&conn, "https://example.com/jobs/b", "B");
        let shared = "https://example.com/jobs/same";
        conn.execute(
            "UPDATE jobs SET url = ?1, canonical_url = ?2 WHERE id = ?3",
            rusqlite::params![shared, "https://example.com/jobs/canon-a", first],
        )
        .unwrap();
        conn.execute(
            "UPDATE jobs SET url = ?1, canonical_url = ?2 WHERE id = ?3",
            rusqlite::params![shared, "https://example.com/jobs/canon-b", second],
        )
        .unwrap();
        let err = handlers::lookup_url_exists(&conn, shared).unwrap_err();
        assert!(err.to_string().contains("ambiguous"));
        assert!(err.to_string().contains(&first));
        assert!(err.to_string().contains(&second));
        assert_eq!(super::cli_failure_exit_code(true), 2);
        assert_eq!(super::cli_failure_exit_code(false), 1);
    }

    #[tokio::test]
    async fn exists_exit_codes_are_zero_when_found_and_one_when_any_is_missing() {
        let (_temp, paths, conn) = exists_db();
        let found = "https://example.com/jobs/found";
        insert_job(&conn, found, "Found");
        drop(conn);

        let data_dir = paths.data_dir.to_str().unwrap();
        let found_cli = Cli::try_parse_from([
            "job-tracker",
            "--data-dir",
            data_dir,
            "--json",
            "exists",
            found,
        ])
        .unwrap();
        assert_eq!(super::run_cli(found_cli).await.unwrap(), 0);

        let mixed_cli = Cli::try_parse_from([
            "job-tracker",
            "--data-dir",
            data_dir,
            "--json",
            "exists",
            found,
            "https://example.com/jobs/missing",
        ])
        .unwrap();
        assert_eq!(super::run_cli(mixed_cli).await.unwrap(), 1);

        let unparsed_cli =
            Cli::try_parse_from(["job-tracker", "--data-dir", data_dir, "exists", "not a url"])
                .unwrap();
        assert_eq!(super::run_cli(unparsed_cli).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn exists_is_read_only_and_does_not_create_a_missing_database() {
        let temp_dir = tempfile::tempdir().unwrap();
        let missing = temp_dir.path().join("missing-data");
        let cli = Cli::try_parse_from([
            "job-tracker",
            "--data-dir",
            missing.to_str().unwrap(),
            "exists",
            "https://example.com/jobs/1",
        ])
        .unwrap();
        let err = super::run_cli(cli).await.unwrap_err();
        assert!(err.to_string().contains("read-only"));
        assert!(!missing.exists());

        let (_temp, paths, conn) = exists_db();
        std::fs::remove_dir_all(&paths.documents_dir).unwrap();
        let url = "https://example.com/jobs/readonly";
        let id = insert_job(&conn, url, "Readonly");
        conn.execute(
            "INSERT INTO company_stability_backfill_conflicts
             (company_id, company_name, values_json, reported, created_at)
             VALUES ('conflict-id', 'Acme', '[1,5]', 0, ?1)",
            [crate::util::now_iso()],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(conn);

        let db_before = std::fs::read(&paths.db_path).unwrap();
        let wal_path = {
            let mut name = paths.db_path.as_os_str().to_os_string();
            name.push("-wal");
            std::path::PathBuf::from(name)
        };
        let wal_before = std::fs::read(&wal_path).ok();

        let cli = Cli::try_parse_from([
            "job-tracker",
            "--data-dir",
            paths.data_dir.to_str().unwrap(),
            "exists",
            url,
        ])
        .unwrap();
        assert_eq!(super::run_cli(cli).await.unwrap(), 0);
        assert_eq!(std::fs::read(&paths.db_path).unwrap(), db_before);
        assert_eq!(std::fs::read(&wal_path).ok(), wal_before);
        assert!(!paths.jobs_csv_path.exists());
        assert!(!paths.documents_dir.exists());

        let readonly = super::open_cli_readonly_connection(&paths).unwrap();
        let write = readonly.execute(
            "UPDATE jobs SET notes = 'touched' WHERE id = ?1",
            [id.as_str()],
        );
        assert!(write.is_err());
        let reported: i64 = readonly
            .query_row(
                "SELECT reported FROM company_stability_backfill_conflicts WHERE company_id = 'conflict-id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reported, 0);
        let favorite: i64 = readonly
            .query_row(
                "SELECT is_favorite FROM jobs WHERE id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(favorite, 0);
    }
}

#[cfg(test)]
mod dev_data_guard_tests {
    use super::{dev_data_repo, enclosing_git_repo};
    use crate::cli::args::Cli;
    use clap::Parser;

    #[test]
    fn home_dir_git_root_is_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".git")).unwrap();
        let other = home.join("some/data");
        std::fs::create_dir_all(&other).unwrap();
        assert!(dev_data_repo(&other, Some(&home)).is_none());
        // git root above home is also ignored
        let home2 = tmp.path().join("home/nested-user");
        std::fs::create_dir_all(home2.join("x")).unwrap();
        assert!(dev_data_repo(&home2.join("x"), Some(&home2)).is_none());
    }

    #[test]
    fn application_support_is_allowed_even_under_home_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".git")).unwrap();
        let app = home.join("Library/Application Support/com.jobtracker.local");
        std::fs::create_dir_all(&app).unwrap();
        assert!(dev_data_repo(&app, Some(&home)).is_none());
    }

    #[test]
    fn project_repo_data_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".git")).unwrap();
        let repo = home.join("repos/Job-Tracker");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("data")).unwrap();
        let found = dev_data_repo(&repo.join("data"), Some(&home)).unwrap();
        assert_eq!(found, repo.canonicalize().unwrap());
    }

    #[test]
    fn allow_dev_data_flag_bypasses() {
        let cli = Cli::try_parse_from(["job-tracker", "--run-jobs", "--allow-dev-data"]).unwrap();
        assert!(cli.allow_dev_data);
    }

    #[test]
    fn detects_data_dir_inside_git_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("data")).unwrap();
        let found = enclosing_git_repo(&repo.join("data")).unwrap();
        assert_eq!(found, repo.canonicalize().unwrap());
    }

    #[test]
    fn ignores_data_dir_outside_git_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Application Support/com.jobtracker.local");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(enclosing_git_repo(&dir).is_none());
    }
}
