//! Preview and atomically prune eligible watch discoveries, then refresh the CSV.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{params, params_from_iter, types::Value, Connection, OpenFlags};
use serde::Serialize;
#[cfg(test)]
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use crate::cli::args::{WatchPruneArgs, DEFAULT_WATCH_PRUNE_DAYS, WATCH_PRUNE_MAX_DAYS};
use crate::cli::output::{print_json, write_stdout_line};
use crate::db::paths::DataPaths;
use crate::error::{AppError, AppResult};
use crate::jobs::csv::{csv_has_external_changes, export_jobs_csv};
use crate::jobs::csv_config::{active_csv_path, csv_lock_path};
use crate::jobs::csv_export::with_csv_file_lock;
use crate::maintenance::{self, DbFootprint};

pub const LEGACY_EDIT_WARNING: &str =
    "Legacy discoveries may have historical edits that cannot be detected.";

const CSV_REFRESH_STEP: &str = "csvRefresh";
const VACUUM_STEP: &str = "vacuum";
const FOOTPRINT_STEP: &str = "footprint";

const CSV_RECOVERY_ARGS: &str = "watches prune --refresh-csv-only";
const VACUUM_RECOVERY_ARGS: &str = "watches prune --vacuum-only --yes";
const CSV_DIRTY_CODE: &str = "watch_prune_csv_dirty";

const SUPPORTED_SCHEMA_VERSIONS: [i64; 3] = [1, 2, 3];

/// Filters shared by the read-only preview and by later revalidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchPruneFilter {
    pub dispositions: Vec<String>,
    pub older_than_days: u32,
    /// `None` when `older_than_days` is 0 (any age). Otherwise the captured cutoff.
    pub cutoff: Option<String>,
    pub include_legacy: bool,
}

impl WatchPruneFilter {
    pub fn from_args(args: &WatchPruneArgs, now: DateTime<Utc>) -> Self {
        let older_than_days = args.resolved_older_than_days();
        Self {
            dispositions: args.resolved_dispositions(),
            older_than_days,
            cutoff: cutoff_for_age(now, older_than_days),
            include_legacy: args.include_legacy,
        }
    }
}

/// ISO-8601 cutoff, or `None` when age 0 disables the `created_at` predicate.
pub fn cutoff_for_age(now: DateTime<Utc>, older_than_days: u32) -> Option<String> {
    if older_than_days == 0 {
        None
    } else {
        Some(
            (now - Duration::days(i64::from(older_than_days)))
                .to_rfc3339_opts(SecondsFormat::Millis, true),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchPruneCandidate {
    pub id: String,
    pub disposition: String,
}

/// Rows that match source, disposition, and age but fail a safety rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtectedRow {
    pub id: String,
    pub title: String,
    pub company_name: String,
    pub disposition: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchPruneSelection {
    pub candidates: Vec<WatchPruneCandidate>,
    pub protected_rows: Vec<ProtectedRow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WatchPruneMode {
    Prune,
    RefreshCsvOnly,
    VacuumOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DispositionCounts {
    pub new: usize,
    pub dismissed: usize,
}

impl DispositionCounts {
    fn from_dispositions<'a>(dispositions: impl Iterator<Item = &'a str>) -> Self {
        let mut counts = Self {
            new: 0,
            dismissed: 0,
        };
        for disposition in dispositions {
            match disposition {
                "new" => counts.new += 1,
                "dismissed" => counts.dismissed += 1,
                _ => {}
            }
        }
        counts
    }

    fn total(&self) -> usize {
        self.new + self.dismissed
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtectedReport {
    pub new: usize,
    pub dismissed: usize,
    pub rows: Vec<ProtectedRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PostCommitError {
    pub step: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchPruneSummary {
    pub dry_run: bool,
    pub mode: WatchPruneMode,
    pub include_legacy: bool,
    pub older_than_days: u32,
    pub cutoff: Option<String>,
    pub dispositions: Vec<String>,
    pub deleted: DispositionCounts,
    pub total_deleted: usize,
    pub protected: ProtectedReport,
    pub backup_path: Option<String>,
    pub vacuumed: bool,
    pub skipped_after_confirmation: usize,
    pub warnings: Vec<String>,
    pub post_commit_errors: Vec<PostCommitError>,
    pub before: DbFootprint,
    pub after: Option<DbFootprint>,
}

/// Preview plus the frozen candidate ids. The JSON summary does not list ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchPrunePlan {
    pub summary: WatchPruneSummary,
    pub candidates: Vec<WatchPruneCandidate>,
}

/// Open an existing database without creating it, migrating, or reporting
/// backfill conflicts. Versions 1 and 2 are readable. Anything else errors.
pub fn open_watch_prune_preview(paths: &DataPaths) -> AppResult<Connection> {
    if !paths.db_path.is_file() {
        return Err(AppError::from(format!(
            "database not found at {} (jt watches prune does not create a database)",
            paths.db_path.display()
        )));
    }
    let conn = Connection::open_with_flags(&paths.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|err| {
            AppError::from(format!(
                "failed to open {} read-only: {err}",
                paths.db_path.display()
            ))
        })?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "query_only", true)?;
    let version = schema_version(&conn)?;
    if !SUPPORTED_SCHEMA_VERSIONS.contains(&version) {
        return Err(AppError::from(format!(
            "Database schema version {version} is not supported by jt watches prune (this build previews versions 1, 2, and 3). Use a compatible build or upgrade the database separately."
        )));
    }
    Ok(conn)
}

fn schema_version(conn: &Connection) -> AppResult<i64> {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|err| AppError::from(format!("failed to read schema version: {err}")))
}

/// One snapshot of candidates and protected rows.
///
/// Version 1 has no `watch_prune_edit_tracked` column, so the edit-tracking
/// projection is the literal `0` and every discovery is legacy. Version 2
/// reads the real column. The rest of the predicate is shared so revalidation
/// cannot drift from the preview.
pub fn select_watch_prune_rows(
    conn: &Connection,
    filter: &WatchPruneFilter,
) -> AppResult<WatchPruneSelection> {
    if filter.older_than_days > WATCH_PRUNE_MAX_DAYS {
        return Err(AppError::from(format!(
            "older-than-days must be in 0..={WATCH_PRUNE_MAX_DAYS}"
        )));
    }
    validate_dispositions(&filter.dispositions)?;
    if filter.older_than_days > 0 && filter.cutoff.is_none() {
        return Err(AppError::from(
            "watch prune cutoff is missing for a nonzero age",
        ));
    }

    let version = schema_version(conn)?;
    let edit_tracked_sql = match version {
        1 => "0",
        2 | 3 => "j.watch_prune_edit_tracked",
        other => {
            return Err(AppError::from(format!(
                "Database schema version {other} is not supported by jt watches prune (this build previews versions 1, 2, and 3). Use a compatible build or upgrade the database separately."
            )));
        }
    };

    let placeholders = std::iter::repeat("?")
        .take(filter.dispositions.len())
        .collect::<Vec<_>>()
        .join(", ");
    // Whitespace-only notes and descriptions are eligible. `trim` here removes
    // spaces and ASCII tab/newline characters from both ends, matching the
    // safety rule that only a non-empty value protects the row.
    let sql = format!(
        "
        WITH base AS (
          SELECT
            j.id AS id,
            j.title AS title,
            c.name AS company_name,
            j.watch_disposition AS disposition,
            j.status AS status,
            j.is_favorite AS is_favorite,
            j.applied_at AS applied_at,
            j.notes AS notes,
            j.appeal AS appeal,
            j.application_ease AS application_ease,
            j.salary_min AS salary_min,
            j.salary_max AS salary_max,
            j.description AS description,
            {edit_tracked_sql} AS edit_tracked
          FROM jobs j
          JOIN companies c ON c.id = j.company_id
          WHERE j.source IN ('greenhouse', 'lever', 'ashby')
            AND j.watch_disposition IN ({placeholders})
            AND (? = 0 OR julianday(j.created_at) < julianday(?))
        )
        SELECT
          id,
          title,
          company_name,
          disposition,
          CASE WHEN (
            disposition <> 'saved'
            AND (? = 1 OR edit_tracked = 1)
            AND status = 'wishlist'
            AND is_favorite = 0
            AND applied_at IS NULL
            AND (notes IS NULL OR trim(notes, char(9) || char(10) || char(13) || ' ') = '')
            AND appeal IS NULL
            AND application_ease IS NULL
            AND salary_min IS NULL
            AND salary_max IS NULL
            AND (description IS NULL OR trim(description, char(9) || char(10) || char(13) || ' ') = '')
            AND NOT EXISTS (
              SELECT 1 FROM job_events e
              WHERE e.job_id = base.id
                AND e.type NOT IN (
                  'discovered_from_watch',
                  'posting_state_changed',
                  'dismissed_from_watch'
                )
            )
            AND NOT EXISTS (
              SELECT 1 FROM job_documents d WHERE d.job_id = base.id
            )
          ) THEN 1 ELSE 0 END AS eligible
        FROM base
        ORDER BY disposition COLLATE NOCASE, id COLLATE NOCASE
        "
    );

    let cutoff_param = filter.cutoff.clone().unwrap_or_default();
    let mut values = Vec::with_capacity(filter.dispositions.len() + 3);
    for disposition in &filter.dispositions {
        values.push(Value::Text(disposition.clone()));
    }
    values.push(Value::Integer(i64::from(filter.older_than_days)));
    values.push(Value::Text(cutoff_param));
    values.push(Value::Integer(if filter.include_legacy { 1 } else { 0 }));

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut candidates = Vec::new();
    let mut protected_rows = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let title: String = row.get(1)?;
        let company_name: String = row.get(2)?;
        let disposition: String = row.get(3)?;
        let eligible: i64 = row.get(4)?;
        if eligible == 1 {
            candidates.push(WatchPruneCandidate { id, disposition });
        } else {
            protected_rows.push(ProtectedRow {
                id,
                title,
                company_name,
                disposition,
            });
        }
    }
    Ok(WatchPruneSelection {
        candidates,
        protected_rows,
    })
}

fn validate_dispositions(dispositions: &[String]) -> AppResult<()> {
    if dispositions.is_empty() {
        return Err(AppError::from(
            "disposition must be a nonempty comma-separated subset of new,dismissed",
        ));
    }
    for token in dispositions {
        match token.as_str() {
            "new" | "dismissed" => {}
            "saved" => {
                return Err(AppError::from(
                    "disposition cannot include saved; jt watches prune only accepts new and dismissed",
                ));
            }
            other => {
                return Err(AppError::from(format!(
                    "unknown disposition {other}; expected a comma-separated subset of new,dismissed"
                )));
            }
        }
    }
    Ok(())
}

pub fn build_watch_prune_plan(
    conn: &Connection,
    filter: &WatchPruneFilter,
    dry_run: bool,
) -> AppResult<WatchPrunePlan> {
    let selection = select_watch_prune_rows(conn, filter)?;
    let deleted = DispositionCounts::from_dispositions(
        selection
            .candidates
            .iter()
            .map(|row| row.disposition.as_str()),
    );
    let protected_counts = DispositionCounts::from_dispositions(
        selection
            .protected_rows
            .iter()
            .map(|row| row.disposition.as_str()),
    );
    let warnings = if filter.include_legacy {
        vec![LEGACY_EDIT_WARNING.to_string()]
    } else {
        Vec::new()
    };
    let summary = WatchPruneSummary {
        dry_run,
        mode: WatchPruneMode::Prune,
        include_legacy: filter.include_legacy,
        older_than_days: filter.older_than_days,
        cutoff: filter.cutoff.clone(),
        dispositions: filter.dispositions.clone(),
        total_deleted: deleted.total(),
        deleted,
        protected: ProtectedReport {
            new: protected_counts.new,
            dismissed: protected_counts.dismissed,
            rows: selection.protected_rows,
        },
        backup_path: None,
        vacuumed: false,
        skipped_after_confirmation: 0,
        warnings,
        post_commit_errors: Vec::new(),
        before: maintenance::footprint(conn)?,
        after: None,
    };
    Ok(WatchPrunePlan {
        summary,
        candidates: selection.candidates,
    })
}

/// Count-only text for the prompt and for a non-interactive refusal.
pub fn watch_prune_count_message(summary: &WatchPruneSummary) -> String {
    let mut message = format!(
        "Would delete {} new and {} dismissed watch discoveries. Protected: {} new, {} dismissed.",
        summary.deleted.new,
        summary.deleted.dismissed,
        summary.protected.new,
        summary.protected.dismissed
    );
    for warning in &summary.warnings {
        message.push('\n');
        message.push_str(warning);
    }
    message
}

pub fn format_watch_prune_human(summary: &WatchPruneSummary) -> String {
    if summary.mode != WatchPruneMode::Prune {
        return format_recovery_human(summary);
    }
    let age = if summary.older_than_days == 0 {
        "of any age".to_string()
    } else {
        format!(
            "older than {} days (before {})",
            summary.older_than_days,
            summary.cutoff.as_deref().unwrap_or("unknown")
        )
    };
    let prefix = if summary.dry_run { "[dry run] " } else { "" };
    let written = if summary.dry_run || summary.total_deleted == 0 {
        "; nothing was written"
    } else {
        ""
    };
    let verb = if summary.dry_run {
        "Would delete"
    } else {
        "Deleted"
    };
    let mut lines = vec![
        format!("{prefix}Watch discoveries {age}{written}"),
        format!("  {verb} new: {}", summary.deleted.new),
        format!("  {verb} dismissed: {}", summary.deleted.dismissed),
        format!("  Total: {}", summary.total_deleted),
        format!("  Protected new: {}", summary.protected.new),
        format!("  Protected dismissed: {}", summary.protected.dismissed),
    ];
    lines.extend(summary.warnings.iter().cloned());
    if !summary.dry_run {
        lines.push(format!(
            "  Skipped after confirmation: {}",
            summary.skipped_after_confirmation
        ));
        if let Some(path) = &summary.backup_path {
            lines.push(format!("  Backup: {path}"));
        }
        lines.push(format!("  VACUUM: {}", vacuum_outcome(summary)));
        if let Some(after) = summary.after {
            lines.push(format!(
                "  Database after: {} bytes (+ {} WAL, {} free)",
                after.db_bytes, after.wal_bytes, after.freelist_bytes
            ));
        }
    }
    lines.push(format!(
        "  Database before: {} bytes (+ {} WAL, {} free)",
        summary.before.db_bytes, summary.before.wal_bytes, summary.before.freelist_bytes
    ));
    lines.join("\n")
}

fn vacuum_outcome(summary: &WatchPruneSummary) -> &'static str {
    if summary.vacuumed {
        "completed"
    } else if summary
        .post_commit_errors
        .iter()
        .any(|error| error.step == VACUUM_STEP)
    {
        "failed"
    } else {
        "not run"
    }
}

fn format_recovery_human(summary: &WatchPruneSummary) -> String {
    let lead = match summary.mode {
        WatchPruneMode::RefreshCsvOnly
            if summary
                .post_commit_errors
                .iter()
                .any(|error| error.step == CSV_REFRESH_STEP) =>
        {
            "Jobs CSV refresh failed. Nothing was deleted and no backup was taken."
        }
        WatchPruneMode::RefreshCsvOnly => {
            "Refreshed the jobs CSV from the database. Nothing was deleted and no backup was taken."
        }
        WatchPruneMode::VacuumOnly if summary.vacuumed => {
            "VACUUM completed. Nothing was deleted and no backup was taken."
        }
        WatchPruneMode::VacuumOnly => {
            "VACUUM did not complete. Nothing was deleted and no backup was taken."
        }
        WatchPruneMode::Prune => "Watch prune recovery.",
    };
    lead.to_string()
}

#[cfg(test)]
thread_local! {
    static LAST_WATCH_PRUNE_STDOUT: RefCell<Option<String>> = const { RefCell::new(None) };
}

#[cfg(test)]
fn take_watch_prune_stdout() -> Option<String> {
    LAST_WATCH_PRUNE_STDOUT.with(|slot| slot.borrow_mut().take())
}

fn emit_summary(summary: &WatchPruneSummary, json: bool, quiet: bool) {
    #[cfg(test)]
    LAST_WATCH_PRUNE_STDOUT.with(|slot| {
        *slot.borrow_mut() = if json {
            serde_json::to_string_pretty(summary).ok()
        } else if quiet {
            None
        } else {
            Some(format_watch_prune_human(summary))
        };
    });
    if json {
        print_json(summary);
    } else if !quiet {
        let _ = write_stdout_line(&format_watch_prune_human(summary));
    }
}

fn report_watch_prune(summary: &WatchPruneSummary, json: bool, quiet: bool) -> AppResult<()> {
    emit_summary(summary, json, quiet);
    if summary.post_commit_errors.is_empty() {
        Ok(())
    } else {
        Err(post_commit_failure(summary))
    }
}

fn read_stdin_line() -> AppResult<String> {
    use std::io::BufRead;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(answer)
}

fn confirms_prune_answer(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn confirm_watch_prune(
    yes: bool,
    interactive: bool,
    message: &str,
    read_line: &mut impl FnMut() -> AppResult<String>,
) -> AppResult<()> {
    if yes {
        return Ok(());
    }
    if interactive {
        eprintln!("{message}");
        eprint!("Permanently delete these watch discoveries? [y/N] ");
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let answer = read_line()?;
        if confirms_prune_answer(&answer) {
            return Ok(());
        }
        return Err(AppError::from("Watch prune cancelled"));
    }
    Err(AppError::from(format!(
        "Refusing to delete watch discoveries without --yes.\n{message}\nAdd --yes to the original command, keeping its data directory and filters."
    )))
}

fn validate_watch_prune_args(args: &WatchPruneArgs) -> AppResult<()> {
    if let Some(days) = args.older_than_days {
        if days > WATCH_PRUNE_MAX_DAYS {
            return Err(AppError::from(format!(
                "older-than-days must be in 0..={WATCH_PRUNE_MAX_DAYS}"
            )));
        }
    }
    if let Some(parsed) = &args.disposition {
        validate_dispositions(parsed.values())?;
    }
    if args.refresh_csv_only && args.vacuum_only {
        return Err(AppError::from(
            "--refresh-csv-only and --vacuum-only are mutually exclusive",
        ));
    }
    if !args.is_recovery() {
        return Ok(());
    }
    if args.vacuum_only && !args.yes {
        return Err(AppError::from("--vacuum-only requires --yes"));
    }
    let explicit_filter =
        args.older_than_days.is_some() || args.disposition.is_some() || args.include_legacy;
    if explicit_filter || args.dry_run || args.no_backup || args.vacuum {
        return Err(AppError::from(
            "recovery modes conflict with explicit prune filters, --dry-run, --no-backup, and --vacuum",
        ));
    }
    Ok(())
}

pub fn handle_watch_prune(
    paths: &DataPaths,
    args: &WatchPruneArgs,
    json: bool,
    quiet: bool,
    stdin_is_terminal: bool,
) -> AppResult<()> {
    handle_watch_prune_with(paths, args, json, quiet, stdin_is_terminal, read_stdin_line)
}

pub fn handle_watch_prune_with(
    paths: &DataPaths,
    args: &WatchPruneArgs,
    json: bool,
    quiet: bool,
    stdin_is_terminal: bool,
    mut read_line: impl FnMut() -> AppResult<String>,
) -> AppResult<()> {
    validate_watch_prune_args(args)?;
    if args.is_recovery() {
        let summary = execute_watch_prune_recovery(paths, args)?;
        return report_watch_prune(&summary, json, quiet);
    }

    let filter = WatchPruneFilter::from_args(args, Utc::now());
    let mut plan = {
        let conn = open_watch_prune_preview(paths)?;
        build_watch_prune_plan(&conn, &filter, args.dry_run)?
    };

    // Dry-run wins over --vacuum and does not need --yes. A real prune with
    // nothing to delete never opens a writer.
    if !args.dry_run && plan.candidates.is_empty() {
        plan.summary.after = Some(plan.summary.before);
    }
    if args.dry_run || plan.candidates.is_empty() {
        return report_watch_prune(&plan.summary, json, quiet);
    }

    let interactive = stdin_is_terminal && !json && !quiet;
    confirm_watch_prune(
        args.yes,
        interactive,
        &watch_prune_count_message(&plan.summary),
        &mut read_line,
    )?;
    let summary = execute_confirmed_watch_prune(paths, args, &plan)?;
    report_watch_prune(&summary, json, quiet)
}

impl WatchPrunePlan {
    /// Cutoff, dispositions, and legacy opt-in captured with the preview.
    /// Revalidation must not build a new cutoff from the clock.
    fn frozen_filter(&self) -> WatchPruneFilter {
        WatchPruneFilter {
            dispositions: self.summary.dispositions.clone(),
            older_than_days: self.summary.older_than_days,
            cutoff: self.summary.cutoff.clone(),
            include_legacy: self.summary.include_legacy,
        }
    }
}

/// Normal schema-configured writer. A version-1 database may upgrade here.
/// Backfill conflicts are not reported; preview and refusal never call this.
fn open_watch_prune_writer(paths: &DataPaths) -> AppResult<Connection> {
    paths.ensure_dirs()?;
    let conn = Connection::open(&paths.db_path).map_err(|err| {
        AppError::from(format!(
            "failed to open {} for watch prune: {err}",
            paths.db_path.display()
        ))
    })?;
    crate::db::configure_app_connection(&conn)?;
    Ok(conn)
}

fn rollback_watch_prune(conn: &Connection) {
    let _ = conn.execute_batch("ROLLBACK");
}

/// Rows still eligible under the frozen `(id, disposition)` pair.
/// A disposition change is a skip even when the new value is still in the filter.
fn confirmed_rows<'a>(
    frozen: &'a [WatchPruneCandidate],
    current: &WatchPruneSelection,
) -> (Vec<&'a WatchPruneCandidate>, usize) {
    let eligible: HashMap<&str, &str> = current
        .candidates
        .iter()
        .map(|row| (row.id.as_str(), row.disposition.as_str()))
        .collect();
    let mut kept = Vec::new();
    let mut skipped = 0usize;
    for row in frozen {
        match eligible.get(row.id.as_str()) {
            Some(disposition) if *disposition == row.disposition.as_str() => kept.push(row),
            _ => skipped += 1,
        }
    }
    (kept, skipped)
}

struct TombstoneSource {
    canonical_url: String,
    source: Option<String>,
    source_external_id: Option<String>,
    company_id: String,
    disposition: String,
}

fn load_tombstone_source(
    conn: &Connection,
    candidate: &WatchPruneCandidate,
) -> AppResult<TombstoneSource> {
    let loaded = conn.query_row(
        "SELECT canonical_url, source, source_external_id, company_id, watch_disposition
         FROM jobs WHERE id = ?1",
        params![candidate.id],
        |row| {
            Ok(TombstoneSource {
                canonical_url: row.get(0)?,
                source: row.get(1)?,
                source_external_id: row.get(2)?,
                company_id: row.get(3)?,
                disposition: row.get(4)?,
            })
        },
    );
    let loaded = match loaded {
        Ok(row) => row,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return Err(AppError::from(format!(
                "watch prune candidate {} disappeared during the locked delete",
                candidate.id
            )));
        }
        Err(err) => return Err(err.into()),
    };
    if loaded.disposition != candidate.disposition {
        return Err(AppError::from(format!(
            "watch prune candidate {} changed disposition during the locked delete",
            candidate.id
        )));
    }
    Ok(loaded)
}

fn upsert_tombstone(conn: &Connection, row: &TombstoneSource, pruned_at: &str) -> AppResult<()> {
    conn.execute(
        "INSERT INTO watch_prune_tombstones (
            canonical_url, source, source_external_id, company_id, disposition, pruned_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(canonical_url) DO UPDATE SET
            source = excluded.source,
            source_external_id = excluded.source_external_id,
            company_id = excluded.company_id,
            disposition = excluded.disposition,
            pruned_at = excluded.pruned_at",
        params![
            row.canonical_url,
            row.source,
            row.source_external_id,
            row.company_id,
            row.disposition,
            pruned_at,
        ],
    )?;
    Ok(())
}

fn summary_after_revalidation(
    plan: &WatchPrunePlan,
    current: &WatchPruneSelection,
    deleted_rows: &[&WatchPruneCandidate],
    skipped: usize,
    backup_path: Option<String>,
    before: DbFootprint,
) -> WatchPruneSummary {
    let deleted = DispositionCounts::from_dispositions(
        deleted_rows.iter().map(|row| row.disposition.as_str()),
    );
    let protected_counts = DispositionCounts::from_dispositions(
        current
            .protected_rows
            .iter()
            .map(|row| row.disposition.as_str()),
    );
    WatchPruneSummary {
        dry_run: false,
        mode: WatchPruneMode::Prune,
        include_legacy: plan.summary.include_legacy,
        older_than_days: plan.summary.older_than_days,
        cutoff: plan.summary.cutoff.clone(),
        dispositions: plan.summary.dispositions.clone(),
        total_deleted: deleted.total(),
        deleted,
        protected: ProtectedReport {
            new: protected_counts.new,
            dismissed: protected_counts.dismissed,
            rows: current.protected_rows.clone(),
        },
        backup_path,
        vacuumed: false,
        skipped_after_confirmation: skipped,
        warnings: plan.summary.warnings.clone(),
        post_commit_errors: Vec::new(),
        before,
        after: None,
    }
}

/// After a committing delete: export the jobs CSV, then VACUUM if requested,
/// then measure the footprint. A failure in one step does not skip the later
/// steps. An ordinary prune that deleted nothing never calls this.
fn finish_watch_prune_post_commit(
    summary: &mut WatchPruneSummary,
    paths: &DataPaths,
    args: &WatchPruneArgs,
    conn: &Connection,
    csv_path: &Path,
) {
    if let Err(error) = refresh_jobs_csv(conn, csv_path, WatchPruneMode::Prune, paths) {
        push_post_commit(summary, paths, CSV_REFRESH_STEP, &error);
    }
    if args.vacuum {
        match vacuum_watch_database(conn) {
            Ok(()) => summary.vacuumed = true,
            Err(error) => {
                summary.vacuumed = false;
                push_post_commit(summary, paths, VACUUM_STEP, &error);
            }
        }
    }
    match measure_final_footprint(conn) {
        Ok(footprint) => summary.after = Some(footprint),
        Err(error) => {
            summary.after = None;
            push_post_commit(summary, paths, FOOTPRINT_STEP, &error);
        }
    }
}

fn recovery_command(paths: &DataPaths, args: &str) -> String {
    let dir = std::path::absolute(&paths.data_dir).unwrap_or_else(|_| paths.data_dir.clone());
    match dir.to_str() {
        Some(dir) => format!("jt --data-dir '{}' {args}", dir.replace('\'', "'\"'\"'")),
        None => format!("run jt {args} with the same --data-dir"),
    }
}

fn push_post_commit(
    summary: &mut WatchPruneSummary,
    paths: &DataPaths,
    step: &str,
    error: &AppError,
) {
    let parts = error.code_parts();
    let message = match step {
        CSV_REFRESH_STEP if parts.code == CSV_DIRTY_CODE => parts.message,
        CSV_REFRESH_STEP => format!(
            "{error}. Repair the jobs CSV from SQLite with: {}",
            recovery_command(paths, CSV_RECOVERY_ARGS)
        ),
        VACUUM_STEP => format!(
            "{error} Retry with: {}",
            recovery_command(paths, VACUUM_RECOVERY_ARGS)
        ),
        _ => format!("Final database footprint could not be measured: {error}"),
    };
    summary.post_commit_errors.push(PostCommitError {
        step: step.to_string(),
        message,
    });
}

fn post_commit_failure(summary: &WatchPruneSummary) -> AppError {
    let mut message = if summary.total_deleted > 0 {
        format!("{} deletion(s) already committed.", summary.total_deleted)
    } else {
        "Watch prune recovery failed. No deletions were committed.".to_string()
    };
    if let Some(path) = &summary.backup_path {
        message.push_str(&format!(" Backup: {path}."));
    }
    for error in &summary.post_commit_errors {
        message.push_str(&format!("\n{}: {}", error.step, error.message));
    }
    AppError::coded(
        super::WATCH_PRUNE_POST_COMMIT_FAILED_CODE,
        "summary",
        message,
    )
}

fn ensure_csv_has_no_pending_edits(csv_path: &Path, paths: &DataPaths) -> AppResult<()> {
    if csv_has_external_changes(csv_path)? {
        return Err(AppError::coded(
            CSV_DIRTY_CODE,
            "csv",
            format!(
                "The jobs CSV has pending edits and was preserved. Apply them with: {}",
                recovery_command(paths, "sync")
            ),
        ));
    }
    Ok(())
}

fn refresh_jobs_csv(
    conn: &Connection,
    csv_path: &Path,
    mode: WatchPruneMode,
    paths: &DataPaths,
) -> AppResult<()> {
    #[cfg(test)]
    if let Some(message) = tests::injected_post_commit_failure(CSV_REFRESH_STEP) {
        return Err(AppError::from(message));
    }
    if mode == WatchPruneMode::Prune {
        ensure_csv_has_no_pending_edits(csv_path, paths)?;
    }
    export_jobs_csv(conn, csv_path, None)?;
    Ok(())
}

/// Explicit watch-maintenance VACUUM. Does not stamp history-prune timestamps.
fn vacuum_watch_database(conn: &Connection) -> AppResult<()> {
    #[cfg(test)]
    if let Some(message) = tests::injected_post_commit_failure(VACUUM_STEP) {
        return Err(AppError::from(message));
    }
    maintenance::vacuum(conn)
}

fn measure_final_footprint(conn: &Connection) -> AppResult<DbFootprint> {
    #[cfg(test)]
    if let Some(message) = tests::injected_post_commit_failure(FOOTPRINT_STEP) {
        return Err(AppError::from(message));
    }
    maintenance::footprint(conn)
}

fn prune_reserved(
    conn: &Connection,
    paths: &DataPaths,
    args: &WatchPruneArgs,
    plan: &WatchPrunePlan,
    csv_path: &Path,
) -> AppResult<WatchPruneSummary> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let filter = plan.frozen_filter();
    let current = select_watch_prune_rows(conn, &filter)?;
    let (kept, skipped) = confirmed_rows(&plan.candidates, &current);
    let before = maintenance::footprint(conn)?;
    if kept.is_empty() {
        conn.execute_batch("ROLLBACK")?;
        let mut summary = summary_after_revalidation(plan, &current, &kept, skipped, None, before);
        summary.after = Some(before);
        return Ok(summary);
    }

    if active_csv_path(conn, &paths.jobs_csv_path)? != csv_path {
        return Err(AppError::from(
            "The configured Jobs CSV changed. Rerun the prune preview.",
        ));
    }
    ensure_csv_has_no_pending_edits(csv_path, paths)
        .map_err(|error| AppError::from(error.code_parts().message))?;

    // Snapshot the locked pre-delete state with the helper's separate reader
    // before any tombstone or job write. A failure leaves this transaction open
    // so the caller can roll it back.
    let backup_path = crate::cli::handlers::pre_write_backup(conn, paths, args.no_backup)?;
    let pruned_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    for candidate in &kept {
        let source = load_tombstone_source(conn, candidate)?;
        upsert_tombstone(conn, &source, &pruned_at)?;
        crate::jobs::service::delete_job(conn, &candidate.id)?;
    }
    conn.execute_batch("COMMIT")?;

    let mut summary =
        summary_after_revalidation(plan, &current, &kept, skipped, backup_path, before);
    finish_watch_prune_post_commit(&mut summary, paths, args, conn, csv_path);
    Ok(summary)
}

/// Confirmed deletion. `plan.candidates` is the frozen set from preview, including
/// when the human passed `--yes`. Rows that fail revalidation are not deleted,
/// and rows that became eligible only after preview are not added.
pub fn execute_confirmed_watch_prune(
    paths: &DataPaths,
    args: &WatchPruneArgs,
    plan: &WatchPrunePlan,
) -> AppResult<WatchPruneSummary> {
    let conn = open_watch_prune_writer(paths)?;
    let csv_path = active_csv_path(&conn, &paths.jobs_csv_path)?;
    // The runner also takes the CSV lock before writing SQLite.
    with_csv_file_lock(&csv_lock_path(&csv_path), || {
        let result = prune_reserved(&conn, paths, args, plan, &csv_path);
        if result.is_err() {
            rollback_watch_prune(&conn);
        }
        result
    })
}

/// Export the jobs CSV, or VACUUM, without selecting candidates, deleting jobs,
/// importing the mirror, or taking a backup.
pub fn execute_watch_prune_recovery(
    paths: &DataPaths,
    args: &WatchPruneArgs,
) -> AppResult<WatchPruneSummary> {
    let conn = open_existing_watch_database(paths)?;
    let before = maintenance::footprint(&conn)?;
    let mode = if args.refresh_csv_only {
        WatchPruneMode::RefreshCsvOnly
    } else {
        WatchPruneMode::VacuumOnly
    };
    let mut summary = recovery_summary(mode, before);
    if args.refresh_csv_only {
        let result = active_csv_path(&conn, &paths.jobs_csv_path).and_then(|csv_path| {
            with_csv_file_lock(&csv_lock_path(&csv_path), || {
                refresh_jobs_csv(&conn, &csv_path, mode, paths)
            })
        });
        if let Err(error) = result {
            push_post_commit(&mut summary, paths, CSV_REFRESH_STEP, &error);
        }
    }
    if args.vacuum_only {
        match vacuum_watch_database(&conn) {
            Ok(()) => summary.vacuumed = true,
            Err(error) => push_post_commit(&mut summary, paths, VACUUM_STEP, &error),
        }
    }
    match measure_final_footprint(&conn) {
        Ok(footprint) => summary.after = Some(footprint),
        Err(error) => {
            summary.after = None;
            push_post_commit(&mut summary, paths, FOOTPRINT_STEP, &error);
        }
    }
    Ok(summary)
}

fn open_existing_watch_database(paths: &DataPaths) -> AppResult<Connection> {
    if !paths.db_path.is_file() {
        return Err(AppError::from(format!(
            "database not found at {} (jt watches prune does not create a database)",
            paths.db_path.display()
        )));
    }
    let conn = Connection::open(&paths.db_path).map_err(|err| {
        AppError::from(format!(
            "failed to open {} for watch prune: {err}",
            paths.db_path.display()
        ))
    })?;
    crate::db::configure_app_connection(&conn)?;
    Ok(conn)
}

fn recovery_summary(mode: WatchPruneMode, before: DbFootprint) -> WatchPruneSummary {
    WatchPruneSummary {
        dry_run: false,
        mode,
        include_legacy: false,
        older_than_days: DEFAULT_WATCH_PRUNE_DAYS,
        cutoff: None,
        dispositions: Vec::new(),
        deleted: DispositionCounts {
            new: 0,
            dismissed: 0,
        },
        total_deleted: 0,
        protected: ProtectedReport {
            new: 0,
            dismissed: 0,
            rows: Vec::new(),
        },
        backup_path: None,
        vacuumed: false,
        skipped_after_confirmation: 0,
        warnings: Vec::new(),
        post_commit_errors: Vec::new(),
        before,
        after: None,
    }
}

#[cfg(test)]
mod tests;
