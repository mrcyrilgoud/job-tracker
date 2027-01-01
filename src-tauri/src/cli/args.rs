use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

use crate::models::{COMPANY_STABILITY_RANGE_MESSAGE, EMPLOYMENT_STABILITY_RANGE_MESSAGE};

/// Strict value parser for company stability flags: accepts only base-10
/// integers 1-5 (ASCII digits, no sign or whitespace) and otherwise returns
/// the Stability_Range_Message so clap's error says "5 = most stable".
pub fn parse_company_stability(raw: &str) -> Result<i64, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(COMPANY_STABILITY_RANGE_MESSAGE.to_string());
    }
    match raw.parse::<i64>() {
        Ok(n) if (1..=5).contains(&n) => Ok(n),
        _ => Err(COMPANY_STABILITY_RANGE_MESSAGE.to_string()),
    }
}

/// Non-negative integer salary bound. Signs, whitespace, decimals, and empty
/// values use the same message as a min/max inversion in `update_job`.
pub fn parse_salary_bound(raw: &str) -> Result<i64, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(crate::jobs::service::SALARY_BOUNDS_MESSAGE.to_string());
    }
    raw.parse::<i64>()
        .map_err(|_| crate::jobs::service::SALARY_BOUNDS_MESSAGE.to_string())
}

/// Strict value parser for employment stability flags. It deliberately has the
/// same grammar as [`parse_company_stability`] but keeps the employment scale's
/// exact boundary error for CLI and filter callers.
pub fn parse_employment_stability(raw: &str) -> Result<i64, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(EMPLOYMENT_STABILITY_RANGE_MESSAGE.to_string());
    }
    match raw.parse::<i64>() {
        Ok(n) if (1..=5).contains(&n) => Ok(n),
        _ => Err(EMPLOYMENT_STABILITY_RANGE_MESSAGE.to_string()),
    }
}

/// Shared JSON projection flags for `list`, `get`, and `watches list`. Keep the
/// names identical across subcommands so `--help` matches. These apply to
/// `--json` output only; table / human output is unaffected.
#[derive(Debug, Args)]
pub struct ProjectionArgs {
    #[arg(
        long,
        value_delimiter = ',',
        num_args = 1..,
        value_name = "FIELDS",
        help = "JSON keys to include (camelCase). Applies to --json only. \
                Aliases accepted: company, snake_case, job.<name>. \
                Example: id,companyName,title,status,canonicalUrl"
    )]
    pub fields: Vec<String>,

    #[arg(
        long,
        help = "JSON compact preset keys: id, companyName, title, status, \
                canonicalUrl, appeal, applicationEase, companyStability, \
                employmentStability, updatedAt (plus watchDisposition, source on \
                watches list). Omits notes, description, and lastCheckResult. \
                Applies to --json only"
    )]
    pub compact: bool,
}

#[derive(Debug, Parser)]
#[command(
    name = "job-tracker",
    about = "Personal local Job Tracker CLI",
    version
)]
pub struct Cli {
    #[arg(
        long,
        global = true,
        env = "JOB_TRACKER_DATA_DIR",
        help = "Path to data directory containing job-tracker.db"
    )]
    pub data_dir: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        help = "Output results in JSON format (machine-readable)"
    )]
    pub json: bool,

    #[arg(
        short = 'q',
        long,
        global = true,
        help = "Suppress informative status messages"
    )]
    pub quiet: bool,

    #[arg(long, help = "Run the background jobs cycle (LaunchAgent worker mode)")]
    pub run_jobs: bool,

    #[arg(
        long,
        env = "JOB_TRACKER_ALLOW_DEV_DATA",
        help = "Allow --run-jobs against a data dir inside a git repo (release builds refuse by default)"
    )]
    pub allow_dev_data: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    #[command(name = "list", alias = "ls", about = "List tracked jobs with filters")]
    List(ListArgs),

    #[command(name = "get", about = "Show full details, notes, and events for a job")]
    Get(GetArgs),

    #[command(
        name = "exists",
        about = "Check whether posting URLs are already tracked",
        long_about = "Check each posting URL against tracked jobs, including archived and closed jobs.\n\n\
Matches the canonical URL stored for the job, using the same normalization as job create and `jt get`. \
If that misses, an exact match on the stored raw URL is used. The command is read-only: it does not migrate, \
write, refresh the CSV mirror, or report backfill conflicts.\n\n\
Exit status: 0 when every URL is already tracked, 1 when any URL is not tracked, 2 when the check cannot run \
(database missing or unreadable, stdin unreadable, or more than one job matches a URL). \
A value that does not parse as a URL is reported as not tracked. \
Argument-parsing failures still use the CLI parser's exit status.",
        after_help = "Examples:\n  \
jt exists \"https://boards.greenhouse.io/stripe/jobs/123\" --json\n  \
jt exists \"https://example.com/a\" \"https://example.com/b/?utm_source=x\" --json\n  \
jt exists --stdin --json"
    )]
    Exists(ExistsArgs),

    #[command(name = "add", about = "Add a job posting by URL (with auto-scraping)")]
    Add(AddArgs),

    #[command(
        name = "update",
        about = "Update a job's status, notes, description, posting URL, applied date, appeal, application ease, company stability, or favorite",
        long_about = "Update a job's status, notes, description, posting URL, applied date, appeal, application ease, company stability, or favorite.\n\n\
--url replaces the stored posting URL and recomputes canonicalUrl with the same normalization as job create. The job id, status, favorite flag, notes, scores, and other fields stay unchanged. Identify the job by id or by its current URL.\n\n\
One target keeps the same output and takes no pre-write backup; CSV refreshes only when data changes. Repeat the target to apply the same flags to every job in one transaction and one CSV rewrite.\n\n\
--dry-run plans without writing, including on a one-target update. --continue-on-error and --no-backup apply only when two or more targets are given (or to `jt apply`). Unless --dry-run or --no-backup, a batch containing changes copies the full database once before writing (about 117 MB before `jt maintenance prune` history-retention shrinks it; only the newest CLI backup is kept). Unchanged rows preserve timestamps and history; fully unchanged batches skip backups and CSV exports. Successful unchanged rows still count as applied.\n\n\
This command does not delete jobs. Setting status to closed keeps the job. Permanent deletion is `jt delete <id> [<id>...] --yes`. Favorite is unchanged unless --favorite or --unfavorite is explicit.",
        after_help = "Examples:\n  \
jt update <job_id> --url \"https://boards.greenhouse.io/acme/jobs/456\" --json\n  \
jt update \"https://boards.greenhouse.io/acme/jobs/123\" --url \"https://boards.greenhouse.io/acme/jobs/456\" --dry-run --json\n  \
jt apply --file relocate.jsonl --dry-run --json"
    )]
    Update(UpdateArgs),

    #[command(
        name = "apply",
        about = "Apply per-job updates from a JSONL file (one transaction, one CSV refresh; never deletes)",
        long_about = "Apply per-job updates from a JSONL file (--file PATH, or --file - for stdin).\n\n\
Rows share one transaction and one CSV rewrite. Unless --dry-run or --no-backup, the command copies the full database once before writing when changes are needed (about 117 MB before `jt maintenance prune` history-retention shrinks it; only the newest CLI backup is kept). --dry-run plans without writing. --continue-on-error commits the rows that succeed. Fully unchanged batches skip backups and CSV exports; successful unchanged rows still count as applied.\n\n\
jt apply cannot delete jobs. A delete key is a row error. Permanent deletion is only `jt delete <id> [<id>...] --yes`. An omitted favorite key does not change is_favorite.\n\n\
To change a job's posting link, set newUrl (alias new_url). The url key still identifies the existing job and does not rewrite it. canonicalUrl is rejected; the stored canonical URL is recomputed from newUrl."
    )]
    Apply(ApplyArgs),

    #[command(
        name = "delete",
        about = "Permanently delete one or more jobs",
        long_about = "Permanently delete jobs from the database and refresh the CSV mirror so a later sync drops them. This does not change `update --status closed`, which keeps the job.\n\nPass --yes to delete without a prompt. In a terminal, omitting --yes asks for confirmation. `--json` and other non-interactive runs must pass --yes. If any id is missing or ambiguous, nothing is deleted."
    )]
    Delete(DeleteArgs),

    #[command(name = "note", about = "Quickly append a note and event to a job")]
    Note(NoteArgs),

    #[command(
        name = "description",
        alias = "desc",
        about = "View or edit the job description"
    )]
    Description(DescriptionArgs),

    #[command(
        name = "stats",
        alias = "summary",
        about = "Show pipeline metrics & summary"
    )]
    Stats(StatsArgs),

    #[command(name = "watches", about = "Manage and triage ATS board watches")]
    Watches(WatchesArgs),

    #[command(
        name = "sync",
        about = "Run a full sync cycle (postings check, watches, careers, CSV)"
    )]
    Sync(SyncArgs),

    #[command(name = "scores", about = "Import company score files")]
    Scores(ScoresArgs),

    #[command(
        name = "maintenance",
        about = "Database housekeeping (history retention)"
    )]
    Maintenance(MaintenanceArgs),
}

#[derive(Debug, Args)]
pub struct MaintenanceArgs {
    #[command(subcommand)]
    pub command: MaintenanceCommands,
}

#[derive(Debug, Subcommand)]
pub enum MaintenanceCommands {
    #[command(
        name = "prune",
        about = "Delete old run, snapshot and check-evidence history, then shrink the database",
        long_about = "Delete history older than --keep-days from run history (runs + run_postings), careers_page_snapshots and posting_check_evidence, then checkpoint the WAL and VACUUM.\n\n\
Only those history tables are touched. Jobs, job events (status history), companies, watches, notes and settings are never deleted. The newest row per entity is always kept: the newest terminal run, the newest careers snapshot per company, and per job the newest evidence row plus the newest conclusive (active/closed) one. Runs that are still active are never deleted. --keep-runs additionally caps how many terminal runs are kept (default 10, the same cap the app already applies after each run).\n\n\
One transaction. Unless --dry-run or --no-backup, one pre-write snapshot is taken into <data-dir>/backups/ (older snapshots there are removed so only the newest remains). --dry-run reports what would be deleted and writes nothing. --no-vacuum skips the VACUUM (and its WAL truncate).\n\n\
History prune runs automatically at most once every 24 hours with the default policy (30 days, 10 runs). VACUUM is evaluated independently on LaunchAgent and CLI runs even when that prune is skipped: 7-day cooldown, at least 16 MiB of free pages, and the timestamp is stored only after success so a failed VACUUM can be retried. Desktop runs never VACUUM automatically. A manual prune without --no-vacuum still VACUUMs every time.",
        after_help = "Examples:\n  \
jt maintenance prune --dry-run --json\n  \
jt maintenance prune --keep-days 14 --keep-runs 24\n  \
jt maintenance prune --no-backup --no-vacuum --json"
    )]
    Prune(PruneArgs),
}

#[derive(Debug, Args)]
pub struct PruneArgs {
    #[arg(
        long,
        default_value_t = 30,
        value_parser = clap::value_parser!(u32).range(1..=36500),
        help = "Delete history older than this many days (the newest row per entity is always kept)"
    )]
    pub keep_days: u32,

    #[arg(
        long,
        default_value_t = 10,
        value_parser = clap::value_parser!(u32).range(1..=100000),
        help = "Keep at most this many terminal runs (newest first)"
    )]
    pub keep_runs: u32,

    #[arg(long, help = "Report what would be deleted; write nothing")]
    pub dry_run: bool,

    #[arg(long, help = "Skip the WAL truncate and VACUUM after pruning")]
    pub no_vacuum: bool,

    #[arg(
        long,
        help = "Skip the pre-write snapshot into <data-dir>/backups/ (about 117 MB until a prune shrinks the database)"
    )]
    pub no_backup: bool,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    #[arg(
        long,
        value_delimiter = ',',
        num_args = 1..,
        help = "Filter by one or more statuses; repeat --status or comma-separate (e.g. wishlist, applied, interviewing, offer, rejected, withdrawn, closed, archived)"
    )]
    pub status: Vec<String>,

    #[arg(short = 'c', long, help = "Filter by company name or ID")]
    pub company: Option<String>,

    #[arg(
        short = 's',
        long,
        help = "Search text across role, company, location, careers URL, and job notes/history"
    )]
    pub search: Option<String>,

    #[arg(short = 'l', long, help = "Filter by location")]
    pub location: Option<String>,

    #[arg(long, help = "Date field: appliedAt | postingDate | lastCheckedAt")]
    pub date_field: Option<String>,

    #[arg(long, help = "Start date YYYY-MM-DD (inclusive)")]
    pub date_from: Option<String>,

    #[arg(long, help = "End date YYYY-MM-DD (inclusive)")]
    pub date_to: Option<String>,

    #[arg(long, help = "Remote mode: any | remoteOnly | onsiteOnly")]
    pub remote: Option<String>,

    #[arg(short = 'f', long, help = "Show only favorite jobs")]
    pub favorites: bool,

    #[arg(long, help = "Include or show archived jobs")]
    pub archived: bool,

    #[arg(short = 'n', long, help = "Maximum number of jobs to return")]
    pub limit: Option<usize>,

    #[arg(
        long,
        value_name = "N",
        value_parser = parse_company_stability,
        help = "Only jobs with company stability >= N (integer 1-5, 5 = most stable; applies to every job at its company); unscored companies are excluded"
    )]
    pub min_company_stability: Option<i64>,

    #[arg(
        long,
        value_name = "N",
        value_parser = parse_employment_stability,
        help = "Only jobs with employment stability >= N (integer 1-5, 5 = most secure; applies to every job at its company); unscored companies are excluded"
    )]
    pub min_employment_stability: Option<i64>,

    #[arg(
        long,
        value_name = "ISO",
        help = "Only jobs with updatedAt >= ISO date or datetime (YYYY-MM-DD or full ISO-8601)"
    )]
    pub updated_since: Option<String>,

    #[arg(
        long,
        value_name = "ISO",
        help = "Only jobs with createdAt (postingDate) >= ISO date or datetime (YYYY-MM-DD or full ISO-8601). Ignores later sync touches"
    )]
    pub created_since: Option<String>,

    #[command(flatten)]
    pub projection: ProjectionArgs,
}

#[derive(Debug, Args)]
pub struct GetArgs {
    #[arg(help = "Job ID (full or prefix) or Job URL")]
    pub target: String,

    #[command(flatten)]
    pub projection: ProjectionArgs,
}

#[derive(Debug, Args)]
pub struct ExistsArgs {
    #[arg(help = "Posting URL to check. Repeat to check several in one call")]
    pub urls: Vec<String>,

    #[arg(
        long,
        help = "Read additional newline-separated posting URLs from stdin (blank lines are ignored)"
    )]
    pub stdin: bool,
}

#[derive(Debug, Args)]
#[command(
    long_about = "Add one posting by URL, or several jobs from a JSONL file.\n\n\
Single_Add accepts --appeal and --application-ease (each 1-5), --salary-min, and --salary-max. \
It still fetches the posting page even when title and company were both supplied. \
Single_Add errors on duplicates with: A job with this URL is already tracked.\n\n\
Batch_Add reads --file / -F (a path, or - for stdin) and cannot be combined with a URL or a single-add flag. \
Rows share one transaction. Unless --dry-run or --no-backup, one rotated pre-write backup is taken through pre_write_backup before any insert, and one CSV rewrite runs after a commit that inserted rows. \
A rolled-back batch keeps that backup and reports added 0. \
--dry-run plans without writing (no backup, no CSV refresh). --continue-on-error commits the rows that succeed. \
--skip-scrape skips the page fetch for every batch row.\n\n\
Batch_Add skips duplicates as exists (ok, not a failure), including a duplicate found while inserting. \
A later same-file canonical URL is duplicate_in_file (also ok, not a failure). \
Neither outcome rolls the batch back.\n\n\
Scrape skipping: a Batch_Add row with both title and company skips the page fetch; description and location then come only from the row. \
--skip-scrape skips the page fetch for every batch row and fills a missing title from the URL and a missing company with Unknown company. \
Single_Add still fetches even when title and company were both supplied. A failed fetch is not an error.\n\n\
Adds are never auto-favorited. Do not pass -f / --favorite, and do not write \"favorite\": true, unless the human explicitly asked to favorite."
)]
pub struct AddArgs {
    #[arg(
        required_unless_present = "file",
        conflicts_with = "file",
        help = "Posting URL to track (e.g. Greenhouse, Lever, Ashby, or company careers URL)"
    )]
    pub url: Option<String>,

    #[arg(
        short = 't',
        long,
        conflicts_with = "file",
        help = "Job title (auto-detected if omitted)"
    )]
    pub title: Option<String>,

    #[arg(
        short = 'c',
        long,
        conflicts_with = "file",
        help = "Company name (auto-detected if omitted)"
    )]
    pub company: Option<String>,

    #[arg(
        long,
        default_value = "wishlist",
        conflicts_with = "file",
        help = "Initial status (wishlist, applied, interviewing, offer, etc.)"
    )]
    pub status: String,

    #[arg(
        long,
        conflicts_with = "file",
        help = "Date applied (e.g. 'today' or '2026-08-23'). Sets status to 'applied' if status was wishlist"
    )]
    pub applied_at: Option<String>,

    #[arg(long, conflicts_with = "file", help = "Initial notes or referral info")]
    pub notes: Option<String>,

    #[arg(long, conflicts_with = "file", help = "Initial job description")]
    pub description: Option<String>,

    #[arg(
        short = 'l',
        long,
        conflicts_with = "file",
        help = "Location (e.g. Remote, San Francisco, CA)"
    )]
    pub location: Option<String>,

    #[arg(short = 'f', long, conflicts_with = "file", help = "Mark as favorite")]
    pub favorite: bool,

    #[arg(
        long,
        conflicts_with = "file",
        value_parser = clap::value_parser!(i64).range(1..=5),
        help = "Overall appeal from 1 (least appealing) to 5 (most appealing)"
    )]
    pub appeal: Option<i64>,

    #[arg(
        long,
        conflicts_with = "file",
        value_parser = clap::value_parser!(i64).range(1..=5),
        help = "How easy the application is, from 1 (hardest) to 5 (easiest)"
    )]
    pub application_ease: Option<i64>,

    #[arg(
        long,
        value_name = "USD",
        conflicts_with = "file",
        allow_negative_numbers = true,
        value_parser = parse_salary_bound,
        help = "Minimum annual salary in USD. Same parser and error as jt update --salary-min"
    )]
    pub salary_min: Option<i64>,

    #[arg(
        long,
        value_name = "USD",
        conflicts_with = "file",
        allow_negative_numbers = true,
        value_parser = parse_salary_bound,
        help = "Maximum annual salary in USD. Same parser and error as jt update --salary-max"
    )]
    pub salary_max: Option<i64>,

    #[arg(
        short = 'F',
        long = "file",
        value_name = "PATH",
        help = "Batch_Add JSONL file of jobs to add (-F), or - for stdin. One transaction; cannot be combined with a URL or single-add flags"
    )]
    pub file: Option<PathBuf>,

    #[arg(
        long = "dry-run",
        requires = "file",
        conflicts_with_all = SINGLE_ADD_ARG_IDS,
        help = "Batch only: plan without writing (no backup and no CSV refresh)"
    )]
    pub dry_run: bool,

    #[arg(
        long = "continue-on-error",
        requires = "file",
        conflicts_with_all = SINGLE_ADD_ARG_IDS,
        help = "Batch only: commit the rows that succeed. Without this, a failure rolls the batch back, keeps any backup, and reports added 0"
    )]
    pub continue_on_error: bool,

    #[arg(
        long = "no-backup",
        requires = "file",
        conflicts_with_all = SINGLE_ADD_ARG_IDS,
        help = "Batch only: skip the one rotated pre-write backup taken through pre_write_backup"
    )]
    pub no_backup: bool,

    #[arg(
        long = "skip-scrape",
        requires = "file",
        conflicts_with_all = SINGLE_ADD_ARG_IDS,
        help = "Batch only: skip the page fetch for every row (URL-guess title, Unknown company). A row with both title and company already skips the fetch; Single_Add still fetches"
    )]
    pub skip_scrape: bool,
}

/// Single-add argument ids. Batch-only flags conflict with these so a URL
/// (or any other single-add flag) cannot waive `requires = "file"`.
const SINGLE_ADD_ARG_IDS: [&str; 13] = [
    "url",
    "title",
    "company",
    "status",
    "applied_at",
    "notes",
    "description",
    "location",
    "favorite",
    "appeal",
    "application_ease",
    "salary_min",
    "salary_max",
];

#[derive(Debug, Args)]
pub struct UpdateArgs {
    #[arg(
        required = true,
        num_args = 1..,
        value_name = "ID",
        help = "Job ID (full or unique prefix) or job URL. Repeat to apply the same flags to several jobs"
    )]
    pub targets: Vec<String>,

    #[arg(
        long,
        help = "Update pipeline status (wishlist, applied, interviewing, offer, rejected, withdrawn, closed). Setting closed keeps the job"
    )]
    pub status: Option<String>,

    #[arg(
        long,
        help = "Update applied date (e.g. 'today', '2026-08-23', or ISO timestamp)"
    )]
    pub applied_at: Option<String>,

    #[arg(long, help = "Replace full notes")]
    pub notes: Option<String>,

    #[arg(long, help = "Append a dated note without replacing existing notes")]
    pub append_note: Option<String>,

    #[arg(
        long,
        conflicts_with = "clear_description",
        help = "Replace job description"
    )]
    pub description: Option<String>,

    #[arg(long, conflicts_with = "description", help = "Clear job description")]
    pub clear_description: bool,

    #[arg(short = 't', long, help = "Update job title")]
    pub title: Option<String>,

    #[arg(short = 'c', long, help = "Update company name")]
    pub company: Option<String>,

    #[arg(short = 'l', long, help = "Update location")]
    pub location: Option<String>,

    #[arg(
        long = "url",
        value_name = "URL",
        help = "Replace the job's posting URL. Recomputes canonicalUrl with the same normalization as job create. Identify the job by id or current URL"
    )]
    pub url: Option<String>,

    #[arg(
        short = 'f',
        long,
        conflicts_with = "unfavorite",
        help = "Mark as favorite"
    )]
    pub favorite: bool,

    #[arg(long, conflicts_with = "favorite", help = "Unmark favorite")]
    pub unfavorite: bool,

    #[arg(long, conflicts_with = "unarchive", help = "Archive this job")]
    pub archive: bool,

    #[arg(long, conflicts_with = "archive", help = "Unarchive this job")]
    pub unarchive: bool,

    #[arg(
        long,
        conflicts_with = "clear_appeal",
        value_parser = clap::value_parser!(i64).range(1..=5),
        help = "Overall appeal from 1 (least appealing) to 5 (most appealing)"
    )]
    pub appeal: Option<i64>,

    #[arg(
        long,
        conflicts_with = "appeal",
        help = "Clear the appeal score (leave the job unscored)"
    )]
    pub clear_appeal: bool,

    #[arg(
        long,
        conflicts_with = "clear_application_ease",
        value_parser = clap::value_parser!(i64).range(1..=5),
        help = "How easy the application is, from 1 (hardest) to 5 (easiest)"
    )]
    pub application_ease: Option<i64>,

    #[arg(
        long,
        conflicts_with = "application_ease",
        help = "Clear the application ease score (leave the job unscored)"
    )]
    pub clear_application_ease: bool,

    #[arg(
        long,
        value_name = "N",
        conflicts_with = "clear_company_stability",
        value_parser = parse_company_stability,
        help = "Company stability from 1 (least stable) to 5 (most stable), applied to every job at the job's company"
    )]
    pub company_stability: Option<i64>,

    #[arg(
        long,
        conflicts_with_all = ["company_stability", "company_stability_rationale", "clear_company_stability_rationale"],
        help = "Clear the company stability score and its metadata for every job at the job's company"
    )]
    pub clear_company_stability: bool,

    #[arg(
        long,
        value_name = "N",
        conflicts_with = "clear_employment_stability",
        value_parser = parse_employment_stability,
        help = "Employment stability from 1 (least secure) to 5 (most secure), applied to every job at the job's company"
    )]
    pub employment_stability: Option<i64>,

    #[arg(
        long,
        conflicts_with_all = ["employment_stability", "employment_stability_rationale", "clear_employment_stability_rationale"],
        help = "Clear the employment stability score and its metadata for every job at the job's company"
    )]
    pub clear_employment_stability: bool,

    #[arg(
        long,
        conflicts_with_all = ["clear_company_stability_rationale", "clear_company_stability"],
        help = "Set the company stability rationale (trimmed; applies to every job at the job's company)"
    )]
    pub company_stability_rationale: Option<String>,

    #[arg(
        long,
        conflicts_with_all = ["company_stability_rationale", "clear_company_stability"],
        help = "Clear the company stability rationale while keeping the score for every job at the job's company"
    )]
    pub clear_company_stability_rationale: bool,

    #[arg(
        long,
        conflicts_with_all = ["clear_employment_stability_rationale", "clear_employment_stability"],
        help = "Set the employment stability rationale (trimmed; applies to every job at the job's company)"
    )]
    pub employment_stability_rationale: Option<String>,

    #[arg(
        long,
        conflicts_with_all = ["employment_stability_rationale", "clear_employment_stability"],
        help = "Clear the employment stability rationale while keeping the score for every job at the job's company"
    )]
    pub clear_employment_stability_rationale: bool,

    #[arg(
        long,
        value_name = "INT",
        conflicts_with = "clear_salary_min",
        value_parser = parse_salary_bound,
        help = "Annual USD salary minimum (non-negative integer). Stored on this job"
    )]
    pub salary_min: Option<i64>,

    #[arg(
        long,
        conflicts_with = "salary_min",
        help = "Clear the annual salary minimum"
    )]
    pub clear_salary_min: bool,

    #[arg(
        long,
        value_name = "INT",
        conflicts_with = "clear_salary_max",
        value_parser = parse_salary_bound,
        help = "Annual USD salary maximum (non-negative integer). Stored on this job"
    )]
    pub salary_max: Option<i64>,

    #[arg(
        long,
        conflicts_with = "salary_max",
        help = "Clear the annual salary maximum"
    )]
    pub clear_salary_max: bool,

    #[arg(
        long = "dry-run",
        help = "Plan the batch without writing (two or more targets)"
    )]
    pub dry_run: bool,

    #[arg(
        long = "continue-on-error",
        help = "Commit successful rows even if a later row fails (batch only)"
    )]
    pub continue_on_error: bool,

    #[arg(
        long = "no-backup",
        help = "Skip the one pre-write copy of the full database (about 117 MB; batch only)"
    )]
    pub no_backup: bool,
}

#[derive(Debug, Args)]
pub struct ApplyArgs {
    #[arg(
        short = 'F',
        long = "file",
        value_name = "PATH",
        help = "JSONL file of updates, or - for stdin"
    )]
    pub file: PathBuf,

    #[arg(long = "dry-run", help = "Validate and plan without writing")]
    pub dry_run: bool,

    #[arg(
        long = "continue-on-error",
        help = "Keep applying later rows after a failed row"
    )]
    pub continue_on_error: bool,

    #[arg(
        long = "no-backup",
        help = "Skip the one pre-write copy of the full database (about 117 MB)"
    )]
    pub no_backup: bool,
}

#[derive(Debug, Args)]
#[command(after_help = "Examples:\n  \
        jt delete <job_id> --yes\n  \
        jt delete <id-prefix> <job_url> --yes --json\n  \
        jt delete <job_id> --dry-run")]
pub struct DeleteArgs {
    #[arg(
        required = true,
        num_args = 1..,
        value_name = "ID",
        help = "Job ID (full or unique prefix) or job URL. Repeat to delete several jobs"
    )]
    pub targets: Vec<String>,

    #[arg(
        short = 'y',
        long = "yes",
        help = "Delete without a confirmation prompt. Required with --json and when stdin is not a terminal"
    )]
    pub yes: bool,

    #[arg(
        long = "dry-run",
        help = "Show the jobs that would be deleted without removing them"
    )]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct NoteArgs {
    #[arg(help = "Job ID (full or prefix) or Job URL")]
    pub target: String,

    #[arg(help = "Note text to append")]
    pub note: String,
}

#[derive(Debug, Args)]
pub struct DescriptionArgs {
    #[arg(help = "Job ID (full or prefix) or Job URL")]
    pub target: String,

    #[arg(
        help = "New description text (if omitted and no flags provided, opens interactive $EDITOR)"
    )]
    pub description: Option<String>,

    #[arg(short = 'F', long = "file", help = "Read description text from a file")]
    pub file: Option<PathBuf>,

    #[arg(long = "stdin", help = "Read description text from standard input")]
    pub stdin: bool,

    #[arg(
        short = 's',
        long = "show",
        help = "Print the current description without editing"
    )]
    pub show: bool,

    #[arg(
        long = "clear",
        conflicts_with = "show",
        help = "Clear the job description"
    )]
    pub clear: bool,
}

#[derive(Debug, Args)]
pub struct StatsArgs {}

#[derive(Debug, Args)]
pub struct WatchesArgs {
    #[command(subcommand)]
    pub command: Option<WatchCommands>,
}

#[derive(Debug, Subcommand)]
pub enum WatchCommands {
    #[command(name = "list", alias = "ls", about = "List discovered watch postings")]
    List(WatchListArgs),

    #[command(
        name = "save",
        about = "Save a discovered watch posting to your tracked wishlist"
    )]
    Save(WatchTargetArgs),

    #[command(name = "dismiss", about = "Dismiss a discovered watch posting")]
    Dismiss(WatchTargetArgs),

    #[command(
        name = "reset",
        about = "Reset a dismissed watch posting back to open review"
    )]
    Reset(WatchTargetArgs),

    #[command(name = "sync", about = "Trigger an on-demand sync of all ATS watches")]
    Sync,

    #[command(
        name = "prune",
        about = "Preview or delete old untriaged and dismissed watch discoveries",
        long_about = WATCH_PRUNE_LONG_ABOUT,
        after_help = "Examples:\n  \
jt watches prune --dry-run --json\n  \
jt watches prune --include-legacy --dry-run --json\n  \
jt watches prune --older-than-days 0 --dry-run --json\n  \
jt watches prune --yes --vacuum --json\n  \
jt watches prune --refresh-csv-only --json\n  \
jt watches prune --vacuum-only --yes --json"
    )]
    Prune(WatchPruneArgs),
}

const WATCH_PRUNE_LONG_ABOUT: &str = "\
Prune new or dismissed Greenhouse, Lever, and Ashby discoveries still on the wishlist. Favorites, applied dates, notes, appeal, application ease, salary, descriptions, attachments, and recorded job events protect a discovery. Only discovery, posting state changes, and dismissal events are allowed.\n\n\
Legacy rows are protected by default because they may have historical edits that cannot be detected. --include-legacy waives only the edit-tracking check. Confirmation shows counts by disposition, not one line per job. If the CSV has pending edits, sync them before pruning.\n\n\
Tombstones prevent rediscovery by canonical URL or ATS posting ID. An explicit add clears matching tombstones.\n\n\
Apply the 10-run cap first, then prune with --vacuum to reclaim both sets of free pages. Use --vacuum-only or --refresh-csv-only to retry a recovery step. Later CLI backups rotate away the prune snapshot. Copy it elsewhere to keep it.";

pub const DEFAULT_WATCH_PRUNE_DAYS: u32 = 30;
pub const WATCH_PRUNE_MAX_DAYS: u32 = 36500;

/// Comma-separated nonempty subset of `new` and `dismissed`, in first-seen order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchPruneDispositions(pub Vec<String>);

impl WatchPruneDispositions {
    pub fn values(&self) -> &[String] {
        &self.0
    }
}

pub fn default_watch_prune_dispositions() -> Vec<String> {
    vec!["new".to_string(), "dismissed".to_string()]
}

/// Reject `saved`, empty lists, and unknown tokens. Duplicates collapse.
pub fn parse_watch_prune_dispositions(raw: &str) -> Result<WatchPruneDispositions, String> {
    if raw.trim().is_empty() {
        return Err(
            "disposition must be a nonempty comma-separated subset of new,dismissed".into(),
        );
    }
    let mut out = Vec::new();
    for token in raw.split(',') {
        let token = token.trim();
        if token.is_empty() {
            return Err(
                "disposition must be a nonempty comma-separated subset of new,dismissed".into(),
            );
        }
        match token {
            "new" | "dismissed" => {
                if !out.iter().any(|existing: &String| existing == token) {
                    out.push(token.to_string());
                }
            }
            "saved" => {
                return Err(
                    "disposition cannot include saved; jt watches prune only accepts new and dismissed"
                        .into(),
                );
            }
            other => {
                return Err(format!(
                    "unknown disposition {other}; expected a comma-separated subset of new,dismissed"
                ));
            }
        }
    }
    if out.is_empty() {
        return Err(
            "disposition must be a nonempty comma-separated subset of new,dismissed".into(),
        );
    }
    Ok(WatchPruneDispositions(out))
}

/// `jt watches prune` filters and recovery modes.
///
/// Age and disposition are `Option` so an omitted flag is the default and is
/// not an explicit filter. Recovery modes conflict only with flags the user
/// actually passed.
#[derive(Debug, Args)]
pub struct WatchPruneArgs {
    #[arg(
        long,
        value_name = "N",
        allow_negative_numbers = true,
        value_parser = clap::value_parser!(u32).range(0..=36500),
        help = "Discoveries whose created_at is strictly older than this many days (0..=36500, default 30). 0 means any age and applies no created_at cutoff"
    )]
    pub older_than_days: Option<u32>,

    #[arg(
        long,
        value_name = "LIST",
        value_parser = parse_watch_prune_dispositions,
        help = "Comma-separated nonempty subset of new,dismissed (default: new,dismissed). saved is rejected"
    )]
    pub disposition: Option<WatchPruneDispositions>,

    #[arg(
        long,
        help = "Also consider legacy discoveries that are not edit-tracked. A legacy row may have historical edits that cannot be detected. Every other protection still applies"
    )]
    pub include_legacy: bool,

    #[arg(
        long,
        help = "Show what would be deleted and write nothing. Does not require --yes. Takes precedence over --vacuum"
    )]
    pub dry_run: bool,

    #[arg(
        short = 'y',
        long,
        help = "Delete without prompting. Required with --json, --quiet, or non-terminal stdin when rows would be deleted, and required for --vacuum-only"
    )]
    pub yes: bool,

    #[arg(
        long,
        help = "Skip the pre-write backup on a confirmed prune. Has no effect on a dry run"
    )]
    pub no_backup: bool,

    #[arg(long, help = "VACUUM after committing deletions. Ignored by --dry-run")]
    pub vacuum: bool,

    #[arg(
        long,
        conflicts_with_all = ["vacuum_only", "older_than_days", "disposition", "include_legacy", "dry_run", "no_backup", "vacuum"],
        help = "Replace the jobs CSV with database values, discarding pending CSV edits. Deletes no jobs and takes no backup"
    )]
    pub refresh_csv_only: bool,

    #[arg(
        long,
        requires = "yes",
        conflicts_with_all = ["refresh_csv_only", "older_than_days", "disposition", "include_legacy", "dry_run", "no_backup", "vacuum"],
        help = "VACUUM without deleting jobs or taking a backup. Requires --yes"
    )]
    pub vacuum_only: bool,
}

impl WatchPruneArgs {
    pub fn resolved_older_than_days(&self) -> u32 {
        self.older_than_days.unwrap_or(DEFAULT_WATCH_PRUNE_DAYS)
    }

    pub fn resolved_dispositions(&self) -> Vec<String> {
        self.disposition
            .as_ref()
            .map(|parsed| parsed.values().to_vec())
            .unwrap_or_else(default_watch_prune_dispositions)
    }

    pub fn is_recovery(&self) -> bool {
        self.refresh_csv_only || self.vacuum_only
    }
}

#[derive(Debug, Args)]
pub struct WatchListArgs {
    #[arg(
        short = 's',
        long,
        help = "Search text across role, company, location, careers URL, and job notes/history"
    )]
    pub search: Option<String>,

    #[arg(long, help = "Show only new/pending review watch positions")]
    pub new_only: bool,

    #[arg(long, help = "Show only dismissed watch positions")]
    pub dismissed: bool,

    #[arg(long, help = "Show all watch positions")]
    pub all: bool,

    #[arg(long, help = "Filter by provider (greenhouse, lever, ashby)")]
    pub provider: Option<String>,

    #[arg(short = 'c', long, help = "Filter by company name or ID")]
    pub company: Option<String>,

    #[arg(short = 'n', long, help = "Limit count")]
    pub limit: Option<usize>,

    #[arg(
        long,
        value_name = "ISO",
        help = "Only watch positions with updatedAt >= ISO date or datetime (YYYY-MM-DD or full ISO-8601)"
    )]
    pub updated_since: Option<String>,

    #[arg(
        long,
        value_name = "ISO",
        help = "Only watch positions discovered at or after this ISO date or datetime (createdAt / postingDate). Does not match later sync touches"
    )]
    pub created_since: Option<String>,

    #[arg(
        long,
        conflicts_with_all = ["compact", "fields"],
        help = "Emit the full nested job object (legacy jt watches list --json shape)"
    )]
    pub full: bool,

    #[command(flatten)]
    pub projection: ProjectionArgs,
}

#[derive(Debug, Args)]
pub struct WatchTargetArgs {
    #[arg(help = "Job ID (from watch discoveries)")]
    pub target: String,
}

#[derive(Debug, Args)]
pub struct SyncArgs {}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parse_employment_stability_table_matches_cli_grammar() {
        for (raw, expected) in [("1", 1), ("2", 2), ("3", 3), ("4", 4), ("5", 5)] {
            assert_eq!(
                parse_employment_stability(raw),
                Ok(expected),
                "input {raw:?}"
            );
        }
        assert_eq!(parse_employment_stability("03"), Ok(3));
        for raw in ["0", "6", "-1", "+3", "3.5", " 3", "3 ", "x", ""] {
            assert_eq!(
                parse_employment_stability(raw),
                Err(EMPLOYMENT_STABILITY_RANGE_MESSAGE.to_string()),
                "input {raw:?}"
            );
        }
    }

    // Feature: company-employment-stability, Property 7: Strict CLI and IPC parsers accept only their specified values
    // Validates: Requirements 5.6, 6.7, 6.8, 6.9, 7.15
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn prop_strict_cli_score_parsers_accept_only_digit_scores(raw in prop::string::string_regex("[\\x00-\\x7f]{0,12}").unwrap()) {
            let expected = raw.parse::<i64>().ok().filter(|value| (1..=5).contains(value));
            let company = parse_company_stability(&raw);
            let employment = parse_employment_stability(&raw);
            match expected {
                Some(value) if raw.bytes().all(|byte| byte.is_ascii_digit()) => {
                    prop_assert_eq!(company, Ok(value));
                    prop_assert_eq!(employment, Ok(value));
                }
                _ => {
                    prop_assert!(company.is_err(), "accepted invalid company input {raw:?}");
                    prop_assert!(employment.is_err(), "accepted invalid employment input {raw:?}");
                }
            }
        }
    }
}

#[derive(Debug, Args)]
pub struct ScoresArgs {
    #[command(subcommand)]
    pub command: ScoresCommands,
}

#[derive(Debug, Subcommand)]
pub enum ScoresCommands {
    #[command(
        name = "import",
        about = "Import company scores from a JSON research file"
    )]
    Import(ScoreImportArgs),
}

#[derive(Debug, Args)]
pub struct ScoreImportArgs {
    #[arg(help = "JSON score file to read")]
    pub path: PathBuf,

    #[arg(
        short = 'y',
        long,
        help = "Apply valid entries; without this flag only print the plan"
    )]
    pub yes: bool,
}
