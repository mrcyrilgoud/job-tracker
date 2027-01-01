use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::json;
#[cfg(test)]
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub use crate::cli::apply::MappedUpdate;
use crate::cli::apply::{
    append_note_text, applied_at_from_cli_token, apply_row_target, input_from_apply_row,
    parse_apply_jsonl, ApplyRow,
};
use crate::cli::args::{
    AddArgs, ApplyArgs, DeleteArgs, DescriptionArgs, ExistsArgs, GetArgs, ListArgs, NoteArgs,
    UpdateArgs, WatchCommands, WatchListArgs,
};
use crate::cli::importer::{apply_import, format_summary, plan_import, ValidatedScoreFile};
use crate::cli::output::{
    format_job_detail, format_jobs_table, format_stats, format_watch_positions, print_json,
    print_raw_json, print_raw_json_minified,
};
use crate::db::paths::DataPaths;
use crate::error::{map_sqlite, AppError, AppResult};
use crate::jobs::csv_config::active_csv_path;
use crate::jobs::csv_export::refresh_csv_mirror;
use crate::jobs::metadata::resolve_job_metadata;
use crate::jobs::service::{
    add_job_event, archive_job, create_job_from_url_with_careers, date_column, date_from_boundary,
    date_to_boundary, delete_jobs, dismiss_watch_job, get_job_by_id, get_job_detail,
    get_pipeline_counts, get_weekly_activity, job_cols, list_jobs, map_job,
    parse_created_since_bound, parse_updated_since_bound, partition_statuses,
    reset_dismissed_watch_job, save_open_watch_job, set_job_favorite, unarchive_job, update_job,
    validate_date_range, JobFilters, UpdateJobInput, JOB_COL_COUNT, SALARY_BOUNDS_MESSAGE,
};
use crate::models::{is_job_status, Job, JobDetail, JobListItem};
use crate::runner::run_jobs_cycle_trigger;
use crate::runs::model::Trigger;
use crate::util::normalize_canonical_url;

/// Resolve a user-supplied target (UUID, prefix, or URL) to a job ID.
pub fn resolve_target_job_id(conn: &Connection, target: &str) -> AppResult<String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(AppError::from("Job target identifier cannot be empty"));
    }

    // 1. Exact ID match
    if let Some(id) = conn
        .query_row("SELECT id FROM jobs WHERE id = ?1", params![trimmed], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .map_err(map_sqlite)?
    {
        return Ok(id);
    }

    // 2. Canonical URL exact match. `jt exists` uses this same lookup.
    if let Ok(canonical) = normalize_canonical_url(trimmed) {
        if let Some(hit) = job_hit_by_canonical_url(conn, &canonical)? {
            return Ok(hit.id);
        }
    }

    // 3. ID prefix match
    let matches: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM jobs WHERE id LIKE ?1 LIMIT 5")?;
        let pattern = format!("{trimmed}%");
        let rows = stmt.query_map(params![pattern], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    if matches.len() == 1 {
        return Ok(matches[0].clone());
    } else if matches.len() > 1 {
        return Err(AppError::from(format!(
            "Ambiguous job prefix '{trimmed}' matches multiple jobs: {}",
            matches.join(", ")
        )));
    }

    // 4. URL substring match
    let url_matches: Vec<(String, String, String)> = {
        let mut stmt = conn.prepare("SELECT j.id, c.name, j.title FROM jobs j JOIN companies c ON j.company_id = c.id WHERE j.url LIKE ?1 LIMIT 5")?;
        let pattern = format!("%{trimmed}%");
        let rows = stmt.query_map(params![pattern], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    if url_matches.len() == 1 {
        return Ok(url_matches[0].0.clone());
    } else if url_matches.len() > 1 {
        let list: Vec<String> = url_matches
            .iter()
            .map(|(id, comp, title)| format!("{} ({} - {})", &id[..8.min(id.len())], comp, title))
            .collect();
        return Err(AppError::from(format!(
            "Ambiguous search '{trimmed}' matches multiple jobs:\n  {}",
            list.join("\n  ")
        )));
    }

    Err(AppError::from(format!("No job found matching '{trimmed}'")))
}

struct JobUrlHit {
    id: String,
    status: String,
    canonical_url: String,
}

fn map_job_url_hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobUrlHit> {
    Ok(JobUrlHit {
        id: row.get(0)?,
        status: row.get(1)?,
        canonical_url: row.get(2)?,
    })
}

/// Exact `canonical_url` lookup shared with `jt get`. Includes every status
/// (archived and closed jobs stay in this table).
fn job_hit_by_canonical_url(conn: &Connection, canonical: &str) -> AppResult<Option<JobUrlHit>> {
    conn.query_row(
        "SELECT id, status, canonical_url FROM jobs WHERE canonical_url = ?1",
        params![canonical],
        map_job_url_hit,
    )
    .optional()
    .map_err(map_sqlite)
}

fn job_hits_by_exact_url(conn: &Connection, url: &str) -> AppResult<Vec<JobUrlHit>> {
    let mut stmt = conn.prepare("SELECT id, status, canonical_url FROM jobs WHERE url = ?1")?;
    let rows = stmt
        .query_map(params![url], map_job_url_hit)
        .map_err(map_sqlite)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
}

/// One `jt exists` row. `id` and `status` are omitted from JSON when the URL is not tracked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExistsResult {
    pub url: String,
    pub canonical_url: Option<String>,
    pub exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

fn exists_found(url: &str, hit: JobUrlHit) -> ExistsResult {
    ExistsResult {
        url: url.to_string(),
        canonical_url: Some(hit.canonical_url),
        exists: true,
        id: Some(hit.id),
        status: Some(hit.status),
    }
}

const EXISTS_EXAMPLES: &str = "\
  jt exists \"https://example.com/jobs/1\" --json
  jt exists --stdin --json";

/// Positionals first, then newline-separated stdin text when `stdin` is set.
/// Blank stdin lines are skipped. An empty positional URL is an error.
pub(crate) fn collect_exists_urls(
    positionals: &[String],
    stdin: Option<&str>,
) -> AppResult<Vec<String>> {
    let mut urls = Vec::new();
    for raw in positionals {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AppError::from(format!(
                "URL cannot be empty.\n{EXISTS_EXAMPLES}"
            )));
        }
        urls.push(trimmed.to_string());
    }
    if let Some(text) = stdin {
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                urls.push(trimmed.to_string());
            }
        }
    }
    if urls.is_empty() {
        return Err(AppError::from(format!(
            "No URL specified.\n{EXISTS_EXAMPLES}"
        )));
    }
    Ok(urls)
}

/// Resolve one posting URL the way jobs are stored: canonical URL first, then
/// an exact match on the raw `url` column. `jt get`'s later substring search
/// is not used here; a prefix of a tracked URL is not the same posting.
pub(crate) fn lookup_url_exists(conn: &Connection, raw_url: &str) -> AppResult<ExistsResult> {
    let url = raw_url.trim();
    if url.is_empty() {
        return Err(AppError::from(format!(
            "URL cannot be empty.\n{EXISTS_EXAMPLES}"
        )));
    }
    let normalized = normalize_canonical_url(url).ok();
    if let Some(canonical) = &normalized {
        if let Some(hit) = job_hit_by_canonical_url(conn, canonical)? {
            return Ok(exists_found(url, hit));
        }
    }

    let mut raw_keys = vec![url.to_string()];
    if let Some(canonical) = &normalized {
        if canonical != url {
            raw_keys.push(canonical.clone());
        }
    }
    let mut hits: Vec<JobUrlHit> = Vec::new();
    for key in &raw_keys {
        for hit in job_hits_by_exact_url(conn, key)? {
            if hits.iter().any(|existing| existing.id == hit.id) {
                continue;
            }
            hits.push(hit);
        }
    }
    match hits.len() {
        0 => Ok(ExistsResult {
            url: url.to_string(),
            canonical_url: normalized,
            exists: false,
            id: None,
            status: None,
        }),
        1 => Ok(exists_found(url, hits.remove(0))),
        _ => {
            let ids = hits
                .iter()
                .map(|hit| hit.id.clone())
                .collect::<Vec<_>>()
                .join(", ");
            Err(AppError::from(format!(
                "ambiguous URL '{url}' matches {} jobs: {ids}",
                hits.len()
            )))
        }
    }
}

pub(crate) fn format_exists_line(result: &ExistsResult) -> String {
    let mut line = if result.exists {
        format!(
            "{} found {} {}",
            result.url,
            result.id.as_deref().unwrap_or("-"),
            result.status.as_deref().unwrap_or("-"),
        )
    } else {
        format!("{} not-found", result.url)
    };
    if let Some(canonical) = result.canonical_url.as_deref() {
        if canonical != result.url {
            line.push_str(" canonical=");
            line.push_str(canonical);
        }
    }
    line
}

pub(crate) fn exists_status_code(results: &[ExistsResult]) -> i32 {
    if results.iter().all(|result| result.exists) {
        0
    } else {
        1
    }
}

pub(crate) fn exists_json_value(results: &[ExistsResult]) -> AppResult<serde_json::Value> {
    let payload = if results.len() == 1 {
        serde_json::to_value(&results[0])
    } else {
        serde_json::to_value(results)
    };
    payload.map_err(|err| AppError::from(format!("Failed to serialize exists result: {err}")))
}

fn print_exists_results(results: &[ExistsResult], json: bool) -> AppResult<()> {
    if json {
        let payload = exists_json_value(results)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|err| {
                AppError::from(format!("Failed to serialize exists result: {err}"))
            })?
        );
    } else {
        for result in results {
            println!("{}", format_exists_line(result));
        }
    }
    Ok(())
}

/// Read-only URL de-dupe. Returns 0 when every URL is tracked and 1 when any is not.
pub fn handle_exists(conn: &Connection, args: ExistsArgs, json: bool) -> AppResult<i32> {
    let stdin = if args.stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|err| AppError::from(format!("Failed to read URLs from stdin: {err}")))?;
        Some(buf)
    } else {
        None
    };
    let urls = collect_exists_urls(&args.urls, stdin.as_deref())?;
    let mut results = Vec::with_capacity(urls.len());
    for url in &urls {
        results.push(lookup_url_exists(conn, url)?);
    }
    print_exists_results(&results, json)?;
    Ok(exists_status_code(&results))
}

#[cfg(test)]
thread_local! {
    static CSV_SYNC_COUNT: Cell<usize> = const { Cell::new(0) };
    static BACKUP_COUNT: Cell<usize> = const { Cell::new(0) };
    static LAST_BATCH_SUMMARY: RefCell<Option<String>> = const { RefCell::new(None) };
    static LAST_SINGLE_UPDATE_JSON: RefCell<Option<String>> = const { RefCell::new(None) };
    static LAST_ADD_JSON: RefCell<Option<String>> = const { RefCell::new(None) };
    static LAST_ADD_HUMAN: RefCell<Option<String>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn reset_csv_sync_count() {
    CSV_SYNC_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn csv_sync_count() -> usize {
    CSV_SYNC_COUNT.with(|count| count.get())
}

#[cfg(test)]
pub(crate) fn reset_backup_count() {
    BACKUP_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn backup_count() -> usize {
    BACKUP_COUNT.with(|count| count.get())
}

#[cfg(test)]
pub(crate) fn take_batch_summary() -> Option<serde_json::Value> {
    LAST_BATCH_SUMMARY.with(|slot| {
        slot.borrow_mut()
            .take()
            .and_then(|text| serde_json::from_str(&text).ok())
    })
}

#[cfg(test)]
pub(crate) fn take_single_update_json() -> Option<serde_json::Value> {
    LAST_SINGLE_UPDATE_JSON.with(|slot| {
        slot.borrow_mut()
            .take()
            .and_then(|text| serde_json::from_str(&text).ok())
    })
}

#[cfg(test)]
pub(crate) fn take_add_json() -> Option<serde_json::Value> {
    LAST_ADD_JSON.with(|slot| {
        slot.borrow_mut()
            .take()
            .and_then(|text| serde_json::from_str(&text).ok())
    })
}

#[cfg(test)]
pub(crate) fn take_add_human() -> Option<String> {
    LAST_ADD_HUMAN.with(|slot| slot.borrow_mut().take())
}

/// One-target `--json` still prints a `JobDetail`. Tests read the same value
/// `print_json` serializes; stdout itself is not available to libtest.
fn emit_single_update_json(detail: &JobDetail) {
    #[cfg(test)]
    LAST_SINGLE_UPDATE_JSON.with(|slot| {
        *slot.borrow_mut() = serde_json::to_string(detail).ok();
    });
    print_json(detail);
}

pub(crate) fn sync_csv_after_mutation(conn: &Connection, paths: &DataPaths) -> AppResult<()> {
    #[cfg(test)]
    CSV_SYNC_COUNT.with(|count| count.set(count.get() + 1));
    let csv_path = active_csv_path(conn, &paths.jobs_csv_path)?;
    refresh_csv_mirror(conn, &csv_path)
}

/// Plan or apply a validated JSON score file. File parsing happens in
/// `run_cli` before SQLite is opened; this function handles the database-aware
/// matching/application phase and renders the stable eight-key envelope.
pub fn handle_score_import(
    conn: &Connection,
    paths: &DataPaths,
    file: ValidatedScoreFile,
    yes: bool,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    let plan = plan_import(conn, &file, !yes)?;
    let result = if yes {
        apply_import(conn, paths, plan)?
    } else {
        plan.summary
    };
    let output = format_summary(&result, json, quiet)?;
    println!("{output}");
    if result.failed.is_empty() {
        Ok(())
    } else {
        Err(AppError::coded(
            super::SCORE_IMPORT_FAILED_CODE,
            "summary",
            format!(
                "score import completed with {} failed write(s)",
                result.failed.len()
            ),
        ))
    }
}

/// Report each unresolved migration backfill conflict once. The report is
/// written to stderr before its durable reported marker is updated, so a
/// failed output operation leaves the conflict available for a later run.
pub fn report_unreported_backfill_conflicts(conn: &Connection) -> AppResult<()> {
    let mut stderr = std::io::stderr();
    report_unreported_backfill_conflicts_to(conn, &mut stderr)
}

fn report_unreported_backfill_conflicts_to<W: Write>(
    conn: &Connection,
    output: &mut W,
) -> AppResult<()> {
    let conflicts: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT company_id, company_name, values_json
             FROM company_stability_backfill_conflicts
             WHERE reported = 0
             ORDER BY company_name COLLATE NOCASE, company_id",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    if conflicts.is_empty() {
        return Ok(());
    }

    let mut report = String::new();
    for (company_id, company_name, values_json) in &conflicts {
        let values = serde_json::from_str::<Vec<i64>>(values_json)
            .map(|items| {
                items
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|_| values_json.clone());
        report.push_str(&format!(
            "Backfill_Conflict: {company_name} ({company_id}) has conflicting company stability values: {values}\n"
        ));
    }

    // Do not mark conflicts reported until both output operations succeed.
    output.write_all(report.as_bytes())?;
    output.flush()?;

    let tx = conn.unchecked_transaction()?;
    for (company_id, _, _) in &conflicts {
        tx.execute(
            "UPDATE company_stability_backfill_conflicts
             SET reported = 1, reported_at = ?1
             WHERE company_id = ?2 AND reported = 0",
            rusqlite::params![crate::util::now_iso(), company_id],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn handle_list(
    conn: &Connection,
    _paths: &DataPaths,
    args: ListArgs,
    json: bool,
) -> AppResult<()> {
    // Strict CLI validation (Req 1.10, 3.13, 6.6, 6.7): any invalid input is
    // rejected by name with a nonzero exit (an `Err(AppError)` return prints no
    // rows), unlike the IPC boundary which silently drops some invalid values.

    // 1. Statuses: reject the first non-member value outright, then map valid
    //    members to `statuses` (the CLI has no sidebar/applied-tab notion, so it
    //    never uses the single `status` field).
    let (valid_statuses, invalid_statuses) = partition_statuses(&args.status);
    if let Some(bad) = invalid_statuses.first() {
        return Err(AppError::from(format!(
            "Invalid status '{bad}'. Valid statuses: wishlist, applied, interviewing, offer, rejected, withdrawn, closed, archived"
        )));
    }
    let statuses = if valid_statuses.is_empty() {
        None
    } else {
        Some(valid_statuses)
    };

    // 2. Remote mode: only `any`/`remoteOnly`/`onsiteOnly` are accepted; `any`
    //    (like `None`) imposes no restriction downstream.
    let remote_mode = match args.remote.as_deref() {
        None | Some("any") | Some("remoteOnly") | Some("onsiteOnly") => args.remote.clone(),
        Some(other) => {
            return Err(AppError::from(format!(
                "Invalid remote mode '{other}'. Valid values: any, remoteOnly, onsiteOnly"
            )));
        }
    };

    // 3. Date field + range. A supplied field must be a supported member; dates
    //    must be valid `YYYY-MM-DD` and non-inverted. Boundaries are computed
    //    only when the field is valid and at least one bound is present.
    if let Some(field) = args.date_field.as_deref() {
        if date_column(Some(field)).is_none() {
            return Err(AppError::from(format!(
                "Invalid date field '{field}'. Valid values: appliedAt, postingDate, lastCheckedAt"
            )));
        }
    }
    validate_date_range(args.date_from.as_deref(), args.date_to.as_deref())?;

    // Updated_Since (Req 3.1, 3.3): accept a date or ISO-8601 datetime. Invalid
    // values are rejected by name before any rows are produced, like --status.
    let updated_since_bound = match args.updated_since.as_deref() {
        Some(raw) => Some(parse_updated_since_bound(raw)?),
        None => None,
    };
    let created_since_bound = match args.created_since.as_deref() {
        Some(raw) => Some(parse_created_since_bound(raw)?),
        None => None,
    };

    let field_in_domain = date_column(args.date_field.as_deref()).is_some();
    let (date_from_bound, date_to_bound) = if field_in_domain {
        (
            args.date_from.as_deref().map(date_from_boundary),
            args.date_to.as_deref().map(date_to_boundary),
        )
    } else {
        (None, None)
    };

    // A non-empty `statuses` selection (e.g. closed, rejected) must not be
    // hidden by the default active-pipeline `is_archived = Some(false)`.
    let explicit_status = statuses.is_some();

    let filters = JobFilters {
        status: None,
        statuses,
        company_id: args.company,
        posting_state: None,
        search: args.search,
        salary_min: None,
        salary_max: None,
        location: args.location,
        remote_mode,
        date_field: args.date_field,
        date_from_boundary: date_from_bound,
        date_to_boundary: date_to_bound,
        new_from_watch: None,
        is_favorite: if args.favorites { Some(true) } else { None },
        is_archived: if args.archived {
            Some(true)
        } else if explicit_status {
            None
        } else {
            Some(false)
        },
        min_company_stability: args.min_company_stability,
        min_employment_stability: args.min_employment_stability,
        updated_since: updated_since_bound,
        created_since: created_since_bound,
        limit: args.limit,
    };

    if json && (args.projection.compact || !args.projection.fields.is_empty()) {
        let projection = super::read::ReadProjection::new(&args.projection.fields, false)?;
        print_raw_json_minified(&projection.list(conn, &filters)?);
        return Ok(());
    }
    let mut jobs = list_jobs(conn, filters)?;
    if let Some(limit) = args.limit {
        jobs.truncate(limit);
    }

    if json {
        print_json(&jobs);
    } else {
        // Table output is unchanged; --fields / --compact are ignored here
        // (documented in --help as applying to --json only).
        format_jobs_table(&jobs);
    }
    Ok(())
}

pub fn handle_get(conn: &Connection, args: GetArgs, json: bool) -> AppResult<()> {
    let projection = if json && (args.projection.compact || !args.projection.fields.is_empty()) {
        Some(super::read::ReadProjection::new(
            &args.projection.fields,
            false,
        )?)
    } else {
        None
    };
    let job_id = resolve_target_job_id(conn, &args.target)?;
    if let Some(projection) = projection {
        print_raw_json_minified(&projection.detail(conn, &job_id)?);
        return Ok(());
    }
    let detail = get_job_detail(conn, &job_id)?
        .ok_or_else(|| AppError::from(format!("Job with ID {job_id} not found")))?;

    if json {
        print_json(&detail);
    } else {
        format_job_detail(&detail);
    }
    Ok(())
}

pub async fn handle_add(
    conn: &mut Connection,
    paths: &DataPaths,
    args: AddArgs,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    #[cfg(test)]
    {
        LAST_ADD_JSON.with(|slot| *slot.borrow_mut() = None);
        LAST_ADD_HUMAN.with(|slot| *slot.borrow_mut() = None);
    }
    // `--file` is planned by `run_cli` before SQLite opens. Refuse here so a
    // direct caller cannot fall through into a single-URL insert.
    if args.file.is_some() {
        return Err(AppError::from(
            "jt add --file must be planned before the single-URL path",
        ));
    }
    let url = args.url.as_deref().map(str::trim).unwrap_or("");
    if url.is_empty() {
        return Err(AppError::from("URL cannot be empty"));
    }

    // Single_Add always attempts the metadata fetch, even when title and
    // company were both supplied. Batch add skips that fetch; this path must not.
    let (resolved_title, resolved_company, resolved_description, resolved_location) = {
        let (meta, title) =
            resolve_add_metadata_with(url, args.title.as_deref(), || resolve_job_metadata(url))
                .await;
        let company = if let Some(c) = args.company.filter(|s| !s.trim().is_empty()) {
            Some(c)
        } else {
            meta.as_ref().and_then(|m| m.company_name.clone())
        };
        let description = if let Some(d) = args.description.filter(|s| !s.trim().is_empty()) {
            Some(d)
        } else {
            meta.as_ref().and_then(|m| m.description.clone())
        };
        let location = args.location.filter(|s| !s.trim().is_empty());
        (title, company, description, location)
    };

    let applied_date = match args.applied_at.as_deref() {
        Some("today") | Some("now") => Some(chrono::Local::now().format("%Y-%m-%d").to_string()),
        Some(d) if !d.trim().is_empty() => Some(d.trim().to_string()),
        _ => None,
    };

    let status = if applied_date.is_some() && args.status == "wishlist" {
        "applied"
    } else {
        args.status.as_str()
    };

    if !is_job_status(status) {
        return Err(AppError::from(format!(
            "Invalid status '{status}'. Valid statuses: wishlist, applied, interviewing, offer, rejected, withdrawn, closed"
        )));
    }

    // Each salary flag already went through parse_salary_bound. This only
    // rejects an inverted pair, before any insert.
    if args
        .salary_min
        .zip(args.salary_max)
        .is_some_and(|(minimum, maximum)| minimum > maximum)
    {
        return Err(AppError::from(SALARY_BOUNDS_MESSAGE));
    }

    let scored = args.appeal.is_some()
        || args.application_ease.is_some()
        || args.salary_min.is_some()
        || args.salary_max.is_some();
    if scored {
        conn.execute_batch("SAVEPOINT add_with_scores")
            .map_err(map_sqlite)?;
    }
    // Do not use `?` here. A create error must release the outer savepoint first.
    // create_job and update_job already open nested SAVEPOINT job_create / job_update.
    let created = create_job_from_url_with_careers(
        conn,
        url,
        &resolved_title,
        resolved_company.as_deref(),
        Some(status),
        applied_date.as_deref(),
        args.notes.as_deref(),
        resolved_description.as_deref(),
        resolved_location.as_deref(),
        None,
    );
    let (mut job, company) = match created {
        Ok(pair) => pair,
        Err(error) => {
            if scored {
                rollback_add_with_scores(conn);
            }
            return Err(error);
        }
    };
    if scored {
        match update_job(
            conn,
            &job.id,
            UpdateJobInput {
                appeal: args.appeal.map(Some),
                application_ease: args.application_ease.map(Some),
                salary_min: args.salary_min.map(Some),
                salary_max: args.salary_max.map(Some),
                ..UpdateJobInput::default()
            },
        ) {
            Ok(detail) => {
                job = detail.job;
                conn.execute_batch("RELEASE add_with_scores")
                    .map_err(map_sqlite)?;
            }
            Err(error) => {
                rollback_add_with_scores(conn);
                return Err(error);
            }
        }
    }

    if args.favorite {
        let _ = set_job_favorite(conn, &job.id, true);
        job.is_favorite = true;
    }

    sync_csv_after_mutation(conn, paths)?;

    if json {
        let out = json!({
            "job": job,
            "company": company
        });
        #[cfg(test)]
        LAST_ADD_JSON.with(|slot| {
            *slot.borrow_mut() = serde_json::to_string(&out).ok();
        });
        print_raw_json(&out);
    } else if !quiet {
        println!("✓ Added job: {} — {}", job.title, company.name);
        println!("  ID:     {}", job.id);
        println!("  Status: {}", job.status);
        println!("  URL:    {}", job.url);
        #[cfg(test)]
        LAST_ADD_HUMAN.with(|slot| {
            *slot.borrow_mut() = Some(format!(
                "✓ Added job: {} — {}\n  ID:     {}\n  Status: {}\n  URL:    {}",
                job.title, company.name, job.id, job.status, job.url
            ));
        });
    }
    Ok(())
}

fn rollback_add_with_scores(conn: &Connection) {
    let _ = conn.execute_batch("ROLLBACK TO add_with_scores; RELEASE add_with_scores");
}

async fn resolve_add_metadata_with<F, Fut>(
    url: &str,
    title: Option<&str>,
    fetch: F,
) -> (Option<crate::jobs::metadata::JobMetadata>, String)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = AppResult<crate::jobs::metadata::JobMetadata>>,
{
    let metadata = fetch().await.ok();
    let title = title
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| crate::jobs::service::title_from_metadata(url, metadata.as_ref()));
    (metadata, title)
}

/// Apply a JSONL file. The file (or stdin when `--file -`) is read before
/// SQLite is opened, so a missing file does not create or migrate a database.
///
/// `jt apply` is always a batch, including a one-line file. It never calls
/// `delete_jobs`.
pub fn handle_apply(paths: &DataPaths, args: ApplyArgs, json: bool, quiet: bool) -> AppResult<()> {
    let text = read_apply_text(&args.file)?;
    let conn = super::open_cli_connection_for_command(paths, json, quiet)?;
    apply_text(&conn, paths, &text, &args, json, quiet)
}

/// Run already-loaded JSONL against an open connection. `handle_apply` reads
/// the file, opens SQLite, then calls this.
pub(crate) fn apply_text(
    conn: &Connection,
    paths: &DataPaths,
    text: &str,
    args: &ApplyArgs,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    let _transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let prepared = prepare_apply_rows(conn, text)?;
    run_batch(
        conn,
        paths,
        BatchFlags::from_apply(args),
        prepared,
        json,
        quiet,
    )
}

fn read_apply_text(file: &Path) -> AppResult<String> {
    if file.as_os_str() == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|err| AppError::from(format!("Failed to read JSONL from stdin: {err}")))?;
        return Ok(buf);
    }
    std::fs::read_to_string(file).map_err(|err| {
        AppError::from(format!(
            "Failed to read JSONL file {}: {err}",
            file.display()
        ))
    })
}

/// Consistent snapshot of the open database into `<data_dir>/backups/` as
/// `job-tracker-<UTC-timestamp>.db`. Colons in the timestamp are dashes so
/// the name is safe on every filesystem. After a successful snapshot, older
/// files with that exact naming are removed so only the newest remains.
///
/// Uses SQLite's online backup API. A raw copy of `db` + `-wal` + `-shm`
/// while this connection (or the GUI) has the file open can miss WAL frames
/// or restore a stale `-shm` index. The snapshot is one file and does not
/// need sidecars. Backups are staged and published under a shared file lock.
/// A failed copy leaves the previous snapshot intact.
pub(crate) fn backup_db_once(conn: &Connection, paths: &DataPaths) -> AppResult<PathBuf> {
    let dir = paths.data_dir.join("backups");
    std::fs::create_dir_all(&dir).map_err(|err| {
        AppError::from(format!(
            "Failed to create backup directory {}: {err}",
            dir.display()
        ))
    })?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.data_dir.join(".cli-backup.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let stamp = chrono::Utc::now().format("%Y-%m-%dT%H-%M-%SZ").to_string();
    let dest = unique_backup_path(&dir, &stamp)?;
    let staging = tempfile::Builder::new()
        .prefix(".cli-backup-")
        .tempdir_in(&dir)?;
    let snapshot = staging.path().join("snapshot.db");
    copy_consistent_snapshot(conn, &snapshot)?;
    std::fs::rename(&snapshot, &dest)?;
    remove_older_cli_backups(&dir, &dest);
    Ok(dest)
}

/// True only for names `backup_db_once` produces:
/// `job-tracker-YYYY-MM-DDTHH-MM-SSZ.db` or `job-tracker-<same stamp>-<n>.db`.
pub(crate) fn is_cli_backup_file_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix("job-tracker-")
        .and_then(|r| r.strip_suffix(".db"))
    else {
        return false;
    };
    let bytes = rest.as_bytes();
    // "YYYY-MM-DDTHH-MM-SSZ" is 20 bytes.
    if bytes.len() < 20 {
        return false;
    }
    let (stamp, tail) = bytes.split_at(20);
    let shape = b"dddd-dd-ddTdd-dd-ddZ";
    let stamp_ok = stamp.iter().zip(shape.iter()).all(|(c, s)| match s {
        b'd' => c.is_ascii_digit(),
        other => c == other,
    });
    if !stamp_ok {
        return false;
    }
    match tail {
        [] => true,
        [b'-', digits @ ..] => !digits.is_empty() && digits.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

/// Delete older pre-write snapshots (and any `-wal` / `-shm` / `-journal`
/// sidecars next to them) from `dir`, keeping `keep`. Touches only regular
/// files whose names match [`is_cli_backup_file_name`]; subdirectories (such as
/// old `backup-*` folders elsewhere) and every other file are left alone.
/// Best effort: a file that cannot be removed is skipped.
fn remove_older_cli_backups(dir: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep {
            continue;
        }
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        let name = entry.file_name();
        if !is_file || !is_cli_backup_file_name(&name.to_string_lossy()) {
            continue;
        }
        remove_partial_backup(&path);
    }
}

fn unique_backup_path(dir: &Path, stamp: &str) -> AppResult<PathBuf> {
    let first = dir.join(format!("job-tracker-{stamp}.db"));
    if !first.exists() {
        return Ok(first);
    }
    for n in 2..10_000 {
        let candidate = dir.join(format!("job-tracker-{stamp}-{n}.db"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(AppError::from(
        "Failed to choose a unique pre-write backup path",
    ))
}

/// Page through the source so a busy reader (the GUI) can proceed. Gives up
/// after 30s rather than blocking the batch forever.
fn copy_consistent_snapshot(conn: &Connection, dest: &Path) -> AppResult<()> {
    let mut dst = Connection::open(dest).map_err(|err| {
        AppError::from(format!("Failed to create backup {}: {err}", dest.display()))
    })?;
    let backup = rusqlite::backup::Backup::new(conn, &mut dst).map_err(|err| {
        AppError::from(format!(
            "Failed to start backup to {}: {err}",
            dest.display()
        ))
    })?;
    let started = std::time::Instant::now();
    let limit = std::time::Duration::from_secs(30);
    loop {
        if started.elapsed() > limit {
            return Err(AppError::from(format!(
                "Failed to backup {}: database stayed busy",
                dest.display()
            )));
        }
        match backup
            .step(100)
            .map_err(|err| AppError::from(format!("Failed to backup {}: {err}", dest.display())))?
        {
            rusqlite::backup::StepResult::Done => return Ok(()),
            rusqlite::backup::StepResult::More => {}
            rusqlite::backup::StepResult::Busy | rusqlite::backup::StepResult::Locked => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            _ => {
                return Err(AppError::from(format!(
                    "Failed to backup {}: unexpected backup step",
                    dest.display()
                )))
            }
        }
    }
}

fn remove_partial_backup(dest: &Path) {
    let _ = std::fs::remove_file(dest);
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = dest.as_os_str().to_os_string();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
}

/// One pre-write snapshot for a batch that is about to write.
///
/// `--no-backup` skips it. The caller holds a write reservation but has not
/// modified rows. Unchanged batches, dry-runs, and single-target updates skip
/// the backup. A backup failure aborts before any write.
pub(crate) fn pre_write_backup(
    conn: &Connection,
    paths: &DataPaths,
    no_backup: bool,
) -> AppResult<Option<String>> {
    if no_backup {
        return Ok(None);
    }
    #[cfg(test)]
    BACKUP_COUNT.with(|count| count.set(count.get() + 1));
    // The caller reserves the writer before resolving targets. A separate
    // reader sees the committed pre-write state without trying to back up a
    // source handle that already owns a write transaction.
    let reader = if !conn.is_autocommit() {
        Some(Connection::open_with_flags(
            &paths.db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?)
    } else {
        None
    };
    Ok(Some(
        backup_db_once(reader.as_ref().unwrap_or(conn), paths)?
            .display()
            .to_string(),
    ))
}

struct BatchFlags {
    dry_run: bool,
    continue_on_error: bool,
    no_backup: bool,
}

impl BatchFlags {
    fn from_update(args: &UpdateArgs) -> Self {
        Self {
            dry_run: args.dry_run,
            continue_on_error: args.continue_on_error,
            no_backup: args.no_backup,
        }
    }

    fn from_apply(args: &ApplyArgs) -> Self {
        Self {
            dry_run: args.dry_run,
            continue_on_error: args.continue_on_error,
            no_backup: args.no_backup,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchSummary {
    dry_run: bool,
    /// Set only when this batch copied the database before changing rows.
    /// Null on `--dry-run`, `--no-backup`, and a batch rejected before writes.
    backup_path: Option<String>,
    applied: usize,
    failed: usize,
    results: Vec<BatchRowResult>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchRowResult {
    ok: bool,
    target: String,
    id: Option<String>,
    status: Option<String>,
    title: Option<String>,
    company_name: Option<String>,
    error: Option<String>,
}

enum Prepared {
    Ready(PreparedWrite),
    Failed { target: String, error: String },
}

struct PreparedWrite {
    target: String,
    job_id: String,
    action: MappedUpdate,
    title: String,
    company_name: String,
    planned_status: String,
}

enum BatchWrite {
    /// Outer transaction is still open and should be committed.
    ReadyToCommit {
        results: Vec<BatchRowResult>,
        applied: usize,
        changed: bool,
        primary_error: Option<String>,
    },
    /// Outer transaction was rolled back. Do not commit or refresh the CSV.
    Aborted {
        results: Vec<BatchRowResult>,
        primary_error: Option<String>,
    },
}

/// Multi-target `jt update`. Same flags for every target, one transaction,
/// one CSV refresh. Never calls `delete_jobs`.
pub(crate) fn handle_batch_update(
    conn: &Connection,
    paths: &DataPaths,
    args: UpdateArgs,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    let _transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let prepared = prepare_update_rows(conn, &args)?;
    run_batch(
        conn,
        paths,
        BatchFlags::from_update(&args),
        prepared,
        json,
        quiet,
    )
}

fn prepare_update_rows(conn: &Connection, args: &UpdateArgs) -> AppResult<Vec<Prepared>> {
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut prepared = Vec::with_capacity(args.targets.len());
    for target in &args.targets {
        match resolve_target_job_id(conn, target) {
            Err(err) => prepared.push(Prepared::Failed {
                target: target.clone(),
                error: err.to_string(),
            }),
            Ok(job_id) => {
                if let Some(first) = seen.insert(job_id.clone(), target.clone()) {
                    return Err(duplicate_job_error(&job_id, &first, target));
                }
                prepared.push(match prepare_update_write(conn, target, &job_id, args) {
                    Ok(write) => Prepared::Ready(write),
                    Err(err) => Prepared::Failed {
                        target: target.clone(),
                        error: err.to_string(),
                    },
                });
            }
        }
    }
    reject_duplicate_planned_urls(conn, &mut prepared)?;
    Ok(prepared)
}

fn prepare_apply_rows(conn: &Connection, text: &str) -> AppResult<Vec<Prepared>> {
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut prepared = Vec::new();
    for line in parse_apply_jsonl(text) {
        let row = match line.result {
            Ok(row) => row,
            Err(err) => {
                prepared.push(Prepared::Failed {
                    target: format!("line {}", line.line_number),
                    error: err.to_string(),
                });
                continue;
            }
        };
        let target = apply_target_label(&row, line.line_number);
        match resolve_apply_identity(conn, &row) {
            Err(err) => prepared.push(Prepared::Failed {
                target,
                error: err.to_string(),
            }),
            Ok(job_id) => {
                if let Some(first) = seen.insert(job_id.clone(), target.clone()) {
                    return Err(duplicate_job_error(&job_id, &first, &target));
                }
                prepared.push(match prepare_apply_write(conn, &target, &job_id, &row) {
                    Ok(write) => Prepared::Ready(write),
                    Err(err) => Prepared::Failed {
                        target,
                        error: err.to_string(),
                    },
                });
            }
        }
    }
    reject_duplicate_planned_urls(conn, &mut prepared)?;
    Ok(prepared)
}

/// Two rows in one batch can each pass the current-database collision check
/// and still claim the same new canonical URL. Dry-run never writes, so this
/// has to fail during planning.
fn reject_duplicate_planned_urls(conn: &Connection, prepared: &mut [Prepared]) -> AppResult<()> {
    let mut claimed: HashMap<String, String> = HashMap::new();
    for row in prepared.iter_mut() {
        let Prepared::Ready(write) = row else {
            continue;
        };
        let MappedUpdate::Fields(input) = &write.action else {
            continue;
        };
        let Some(url) = input.url.as_deref() else {
            continue;
        };
        let job =
            get_job_by_id(conn, &write.job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
        let planned = crate::jobs::service::planned_job_url_change(conn, &job, url)?;
        if let Some(first) = claimed.get(&planned.canonical_url) {
            *row = Prepared::Failed {
                target: write.target.clone(),
                error: format!("A job with this URL is already tracked (also planned by {first})"),
            };
        } else {
            claimed.insert(planned.canonical_url, write.target.clone());
        }
    }
    Ok(())
}

fn duplicate_job_error(job_id: &str, first: &str, second: &str) -> AppError {
    AppError::from(format!(
        "duplicate job '{job_id}' is targeted more than once ({first} and {second})"
    ))
}

fn apply_target_label(row: &ApplyRow, line_number: usize) -> String {
    row.id
        .clone()
        .or_else(|| row.url.clone())
        .or_else(|| row.target.clone())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| format!("line {line_number}"))
}

/// Resolve every identity key. `id` and `url` that land on the same job are
/// one target. Two different jobs are a row error, not a parse error.
fn resolve_apply_identity(conn: &Connection, row: &ApplyRow) -> AppResult<String> {
    let identity = apply_row_target(row)?;
    let keys = identity.keys_to_resolve();
    if keys.is_empty() {
        return Err(AppError::from("Row must include id, url, or target"));
    }
    let mut job_id: Option<String> = None;
    for key in keys {
        let resolved = resolve_target_job_id(conn, key)?;
        if let Some(existing) = &job_id {
            if existing != &resolved {
                return Err(AppError::from(format!(
                    "id and url resolve to different jobs ({existing} and {resolved})"
                )));
            }
        } else {
            job_id = Some(resolved);
        }
    }
    job_id.ok_or_else(|| AppError::from("Row must include id, url, or target"))
}

fn prepare_update_write(
    conn: &Connection,
    target: &str,
    job_id: &str,
    args: &UpdateArgs,
) -> AppResult<PreparedWrite> {
    let job = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    let company = company_name(conn, &job.company_id)?;
    let action = update_input_from_args(args, Some(&job))?;
    validate_mapped_url_change(conn, &job, &action)?;
    Ok(prepared_write(target, job_id, &job, company, action))
}

fn prepare_apply_write(
    conn: &Connection,
    target: &str,
    job_id: &str,
    row: &ApplyRow,
) -> AppResult<PreparedWrite> {
    let job = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    let company = company_name(conn, &job.company_id)?;
    // `row.url` is an identity key. `input_from_apply_row` copies `newUrl`
    // into `UpdateJobInput.url`.
    let action = input_from_apply_row(row, job.notes.as_deref())?;
    validate_mapped_url_change(conn, &job, &action)?;
    Ok(prepared_write(target, job_id, &job, company, action))
}

fn validate_mapped_url_change(
    conn: &Connection,
    job: &Job,
    action: &MappedUpdate,
) -> AppResult<()> {
    if let MappedUpdate::Fields(input) = action {
        if let Some(url) = &input.url {
            crate::jobs::service::planned_job_url_change(conn, job, url)?;
        }
    }
    Ok(())
}

fn prepared_write(
    target: &str,
    job_id: &str,
    job: &Job,
    company: String,
    action: MappedUpdate,
) -> PreparedWrite {
    let planned_status = planned_status(job, &action);
    let title = planned_title(job, &action);
    let company_name = planned_company(&action, company);
    PreparedWrite {
        target: target.to_string(),
        job_id: job_id.to_string(),
        action,
        title,
        company_name,
        planned_status,
    }
}

fn company_name(conn: &Connection, company_id: &str) -> AppResult<String> {
    conn.query_row(
        "SELECT name FROM companies WHERE id = ?1",
        params![company_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(map_sqlite)?
    .ok_or_else(|| AppError::from("Company not found"))
}

fn planned_status(existing: &Job, action: &MappedUpdate) -> String {
    match action {
        MappedUpdate::Archive => "archived".to_string(),
        MappedUpdate::Unarchive => {
            if existing.applied_at.is_some() {
                "applied".to_string()
            } else {
                "wishlist".to_string()
            }
        }
        MappedUpdate::Fields(input) => input
            .status
            .clone()
            .unwrap_or_else(|| existing.status.clone()),
    }
}

fn planned_title(existing: &Job, action: &MappedUpdate) -> String {
    match action {
        MappedUpdate::Fields(input) => input
            .title
            .clone()
            .unwrap_or_else(|| existing.title.clone()),
        _ => existing.title.clone(),
    }
}

fn planned_company(action: &MappedUpdate, current: String) -> String {
    match action {
        MappedUpdate::Fields(input) => input.company_name.clone().unwrap_or(current),
        _ => current,
    }
}

/// `archive_job` / `unarchive_job` / `update_job` only. `delete_jobs` is not
/// reachable from this match. `status=closed` and archive keep the job.
fn apply_mapped(conn: &Connection, job_id: &str, action: MappedUpdate) -> AppResult<JobDetail> {
    match action {
        MappedUpdate::Archive => archive_job(conn, job_id),
        MappedUpdate::Unarchive => unarchive_job(conn, job_id, None),
        MappedUpdate::Fields(input) => update_job(conn, job_id, input),
    }
}

fn mapped_would_change(conn: &Connection, job_id: &str, action: &MappedUpdate) -> AppResult<bool> {
    match action {
        MappedUpdate::Fields(input) => {
            crate::jobs::service::job_update_would_change(conn, job_id, input)
        }
        MappedUpdate::Archive => {
            let job =
                get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
            Ok(job.status != "archived")
        }
        MappedUpdate::Unarchive => {
            let job =
                get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
            crate::jobs::service::job_update_would_change(
                conn,
                job_id,
                &UpdateJobInput {
                    status: Some(
                        if job.applied_at.is_some() {
                            "applied"
                        } else {
                            "wishlist"
                        }
                        .into(),
                    ),
                    ..Default::default()
                },
            )
        }
    }
}

fn apply_in_savepoint(
    conn: &Connection,
    job_id: &str,
    action: MappedUpdate,
) -> AppResult<JobDetail> {
    conn.execute_batch("SAVEPOINT batch_row")
        .map_err(map_sqlite)?;
    match apply_mapped(conn, job_id, action) {
        Ok(detail) => match conn.execute_batch("RELEASE batch_row") {
            Ok(()) => Ok(detail),
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK TO batch_row; RELEASE batch_row");
                Err(map_sqlite(err))
            }
        },
        Err(err) => {
            if let Err(rollback_err) =
                conn.execute_batch("ROLLBACK TO batch_row; RELEASE batch_row")
            {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(map_sqlite(rollback_err));
            }
            Err(err)
        }
    }
}

fn run_batch(
    conn: &Connection,
    paths: &DataPaths,
    flags: BatchFlags,
    prepared: Vec<Prepared>,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    #[cfg(test)]
    LAST_BATCH_SUMMARY.with(|slot| *slot.borrow_mut() = None);
    let any_ready = prepared.iter().any(|row| matches!(row, Prepared::Ready(_)));
    let any_failed = prepared
        .iter()
        .any(|row| matches!(row, Prepared::Failed { .. }));
    // A write reservation protects target resolution; these paths release it
    // without modifying a row, taking a backup, or refreshing the CSV.
    if flags.dry_run || !any_ready || (!flags.continue_on_error && any_failed) {
        return finish_without_writes(flags.dry_run, prepared, json, quiet);
    }

    // If every row is independently unchanged, no earlier row can change
    // what a later row observes. Mixed batches are evaluated in order below.
    let all_unchanged = prepared.iter().all(|row| match row {
        Prepared::Ready(write) => matches!(
            mapped_would_change(conn, &write.job_id, &write.action),
            Ok(false)
        ),
        Prepared::Failed { .. } => true,
    });
    let backup_path = if all_unchanged {
        None
    } else {
        pre_write_backup(conn, paths, flags.no_backup)?
    };
    let outcome = if flags.continue_on_error {
        apply_continuing(conn, prepared)
    } else {
        apply_all_or_nothing(conn, prepared)
    };
    match outcome {
        BatchWrite::Aborted {
            results,
            primary_error,
        } => {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK");
            }
            emit_batch(
                BatchSummary {
                    dry_run: false,
                    backup_path,
                    applied: 0,
                    failed: 0,
                    results,
                },
                primary_error,
                json,
                quiet,
            )
        }
        BatchWrite::ReadyToCommit {
            results,
            applied,
            changed,
            primary_error,
        } => {
            if let Err(err) = conn.execute_batch("COMMIT") {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(map_sqlite(err));
            }
            // One CSV refresh after commit, and only when a row was written.
            // Not inside the row loop, not after a full rollback, not on dry-run.
            if changed {
                sync_csv_after_mutation(conn, paths)?;
            }
            emit_batch(
                BatchSummary {
                    dry_run: false,
                    backup_path,
                    applied,
                    failed: 0,
                    results,
                },
                primary_error,
                json,
                quiet,
            )
        }
    }
}

fn finish_without_writes(
    dry_run: bool,
    prepared: Vec<Prepared>,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    let mut primary_error = None;
    let results = prepared
        .into_iter()
        .map(|row| match row {
            Prepared::Failed { target, error } => {
                note_primary(&mut primary_error, &error);
                row_failed(target, None, error)
            }
            Prepared::Ready(write) if dry_run => row_planned(write),
            Prepared::Ready(write) => row_not_applied(
                write,
                "not applied; the batch was rejected before writing".to_string(),
            ),
        })
        .collect();
    emit_batch(
        BatchSummary {
            dry_run,
            backup_path: None,
            applied: 0,
            failed: 0,
            results,
        },
        primary_error,
        json,
        quiet,
    )
}

fn apply_all_or_nothing(conn: &Connection, prepared: Vec<Prepared>) -> BatchWrite {
    let mut results = Vec::new();
    let mut applied = 0usize;
    let mut changed = false;
    let mut iter = prepared.into_iter();
    while let Some(row) = iter.next() {
        let write = match row {
            Prepared::Ready(write) => write,
            Prepared::Failed { target, error } => {
                // The caller rejects a failed row before BEGIN. If one still
                // arrives, roll back and keep its error in the summary.
                let _ = conn.execute_batch("ROLLBACK");
                return abort_batch(
                    iter,
                    results,
                    Some(row_failed(target, None, error.clone())),
                    error,
                );
            }
        };
        let target = write.target.clone();
        let id = write.job_id.clone();
        let before = conn.total_changes();
        match apply_mapped(conn, &id, write.action) {
            Ok(detail) => {
                changed |= conn.total_changes() > before;
                applied += 1;
                results.push(row_ok(target, &detail));
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK");
                let message = err.to_string();
                return abort_batch(
                    iter,
                    results,
                    Some(row_failed(target, Some(id), message.clone())),
                    message,
                );
            }
        }
    }
    BatchWrite::ReadyToCommit {
        results,
        applied,
        changed,
        primary_error: None,
    }
}

fn apply_continuing(conn: &Connection, prepared: Vec<Prepared>) -> BatchWrite {
    let mut results = Vec::new();
    let mut applied = 0usize;
    let mut changed = false;
    let mut primary_error = None;
    let mut iter = prepared.into_iter();
    while let Some(row) = iter.next() {
        match row {
            Prepared::Failed { target, error } => {
                note_primary(&mut primary_error, &error);
                results.push(row_failed(target, None, error));
            }
            Prepared::Ready(write) => {
                let target = write.target.clone();
                let id = Some(write.job_id.clone());
                let before = conn.total_changes();
                match apply_in_savepoint(conn, &write.job_id, write.action) {
                    Ok(detail) => {
                        changed |= conn.total_changes() > before;
                        applied += 1;
                        results.push(row_ok(target, &detail));
                    }
                    Err(err) => {
                        let message = err.to_string();
                        note_primary(&mut primary_error, &message);
                        results.push(row_failed(target, id, message.clone()));
                        // Savepoint rollback failed and the outer transaction
                        // is gone. Earlier `ok` rows were undone too.
                        if conn.is_autocommit() {
                            return abort_batch(iter, results, None, message);
                        }
                    }
                }
            }
        }
    }
    BatchWrite::ReadyToCommit {
        results,
        applied,
        changed,
        primary_error,
    }
}

/// Roll back is already done. Earlier successes are no longer applied, and
/// rows not yet attempted are reported as not applied.
fn abort_batch(
    rest: impl Iterator<Item = Prepared>,
    mut results: Vec<BatchRowResult>,
    failed: Option<BatchRowResult>,
    message: String,
) -> BatchWrite {
    mark_rolled_back(&mut results, &message);
    if let Some(row) = failed {
        results.push(row);
    }
    for row in rest {
        results.push(match row {
            Prepared::Ready(write) => {
                row_not_applied(write, "not applied; the batch was rolled back".to_string())
            }
            Prepared::Failed { target, error } => row_failed(target, None, error),
        });
    }
    BatchWrite::Aborted {
        results,
        primary_error: Some(message),
    }
}

fn mark_rolled_back(results: &mut [BatchRowResult], message: &str) {
    let error = format!("rolled back because a later row failed: {message}");
    for row in results.iter_mut().filter(|row| row.ok) {
        row.ok = false;
        row.status = None;
        row.title = None;
        row.company_name = None;
        row.error = Some(error.clone());
    }
}

fn note_primary(primary: &mut Option<String>, error: &str) {
    if primary.is_none() {
        *primary = Some(error.to_string());
    }
}

fn row_ok(target: String, detail: &JobDetail) -> BatchRowResult {
    BatchRowResult {
        ok: true,
        target,
        id: Some(detail.job.id.clone()),
        status: Some(detail.job.status.clone()),
        title: Some(detail.job.title.clone()),
        company_name: Some(detail.company.name.clone()),
        error: None,
    }
}

fn row_planned(write: PreparedWrite) -> BatchRowResult {
    BatchRowResult {
        ok: true,
        target: write.target,
        id: Some(write.job_id),
        status: Some(write.planned_status),
        title: Some(write.title),
        company_name: Some(write.company_name),
        error: None,
    }
}

fn row_failed(target: String, id: Option<String>, error: String) -> BatchRowResult {
    BatchRowResult {
        ok: false,
        target,
        id,
        status: None,
        title: None,
        company_name: None,
        error: Some(error),
    }
}

fn row_not_applied(write: PreparedWrite, error: String) -> BatchRowResult {
    BatchRowResult {
        ok: false,
        target: write.target,
        id: Some(write.job_id),
        status: None,
        title: Some(write.title),
        company_name: Some(write.company_name),
        error: Some(error),
    }
}

fn emit_batch(
    mut summary: BatchSummary,
    primary_error: Option<String>,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    summary.failed = summary.results.iter().filter(|row| !row.ok).count();
    remember_batch_summary(&summary);
    if json {
        print_json(&summary);
    } else if !quiet {
        for row in &summary.results {
            if row.ok {
                println!(
                    "✓ {}{}",
                    row.target,
                    row.status
                        .as_deref()
                        .map(|status| format!(" → {status}"))
                        .unwrap_or_default()
                );
            } else {
                println!(
                    "✗ {} — {}",
                    row.target,
                    row.error.as_deref().unwrap_or("failed")
                );
            }
        }
        if summary.dry_run {
            println!(
                "dry-run: {} ok, {} failed",
                summary.results.len().saturating_sub(summary.failed),
                summary.failed
            );
        } else {
            println!("applied {}, failed {}", summary.applied, summary.failed);
        }
    }
    if summary.failed == 0 {
        Ok(())
    } else {
        // The summary is already the JSON payload. This code tells `main` not
        // to print a second error object. Display stays `code:category`; the
        // row message is `code_parts().message`.
        Err(AppError::coded(
            super::BATCH_UPDATE_FAILED_CODE,
            "summary",
            primary_error.unwrap_or_else(|| format!("{} batch row(s) failed", summary.failed)),
        ))
    }
}

fn remember_batch_summary(summary: &BatchSummary) {
    #[cfg(test)]
    LAST_BATCH_SUMMARY.with(|slot| {
        *slot.borrow_mut() = serde_json::to_string(summary).ok();
    });
    #[cfg(not(test))]
    {
        let _ = summary;
    }
}

fn prefers_archive_short_circuit(args: &UpdateArgs) -> bool {
    args.archive || args.unarchive
}

/// Map `jt update` flags for one job.
///
/// Shared by Single_Update and the later batch path so the two cannot drift.
/// Batch code should call this once per resolved job, then `archive_job`,
/// `unarchive_job`, or `update_job`. This function does not write, print,
/// refresh the CSV, or take a backup.
///
/// - `--archive` wins over `--unarchive` and over every other flag. `existing`
///   may be `None` for either short-circuit; notes are not read.
/// - `applied_at` of exactly `today` or `now` becomes the local `YYYY-MM-DD`.
///   A blank value leaves the stored date unchanged (`None`).
/// - `--notes` replaces. Otherwise `--append-note` concatenates onto
///   `existing.notes` with a newline, or becomes the whole note when the
///   stored notes are empty or missing.
/// - `is_favorite` is `Some(true)` or `Some(false)` only when `--favorite` or
///   `--unfavorite` is set. Status, scores, notes, and the stored favorite
///   flag never imply a favorite.
/// - A clear flag is `Some(None)`. An omitted flag stays `None` (unchanged).
///   Clear wins if a set flag is also present.
pub fn update_input_from_args(
    args: &UpdateArgs,
    existing: Option<&Job>,
) -> AppResult<MappedUpdate> {
    if args.archive {
        return Ok(MappedUpdate::Archive);
    }
    if args.unarchive {
        return Ok(MappedUpdate::Unarchive);
    }

    let applied_at = match args.applied_at.as_deref() {
        Some(raw) => applied_at_from_cli_token(raw),
        None => None,
    };

    if let Some(st) = &args.status {
        if !is_job_status(st) {
            return Err(AppError::from(format!(
                "Invalid status '{st}'. Valid statuses: wishlist, applied, interviewing, offer, rejected, withdrawn, closed"
            )));
        }
    }

    let existing = existing.ok_or_else(|| AppError::from("Job not found"))?;

    let notes = if let Some(n) = &args.notes {
        Some(Some(n.clone()))
    } else if let Some(app) = &args.append_note {
        Some(Some(append_note_text(existing.notes.as_deref(), app)))
    } else {
        None
    };

    let description = if args.clear_description {
        Some(None)
    } else {
        args.description.clone().map(Some)
    };

    let location = args.location.clone().map(Some);

    Ok(MappedUpdate::Fields(UpdateJobInput {
        title: args.title.clone(),
        company_name: args.company.clone(),
        status: args.status.clone(),
        applied_at,
        notes,
        description,
        location,
        url: args.url.clone(),
        is_new_from_watch: None,
        is_favorite: if args.favorite {
            Some(true)
        } else if args.unfavorite {
            Some(false)
        } else {
            None
        },
        appeal: if args.clear_appeal {
            Some(None)
        } else {
            args.appeal.map(Some)
        },
        application_ease: if args.clear_application_ease {
            Some(None)
        } else {
            args.application_ease.map(Some)
        },
        company_stability: if args.clear_company_stability {
            Some(None)
        } else {
            args.company_stability.map(Some)
        },
        employment_stability: if args.clear_employment_stability {
            Some(None)
        } else {
            args.employment_stability.map(Some)
        },
        company_stability_rationale: if args.clear_company_stability_rationale {
            Some(None)
        } else {
            args.company_stability_rationale.clone().map(Some)
        },
        employment_stability_rationale: if args.clear_employment_stability_rationale {
            Some(None)
        } else {
            args.employment_stability_rationale.clone().map(Some)
        },
        salary_min: if args.clear_salary_min {
            Some(None)
        } else {
            args.salary_min.map(Some)
        },
        salary_max: if args.clear_salary_max {
            Some(None)
        } else {
            args.salary_max.map(Some)
        },
        ..UpdateJobInput::default()
    }))
}

pub fn handle_update(
    conn: &Connection,
    paths: &DataPaths,
    args: UpdateArgs,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    if args.targets.len() > 1 {
        return handle_batch_update(conn, paths, args, json, quiet);
    }
    if args.continue_on_error || args.no_backup {
        return Err(AppError::from(
            "--continue-on-error and --no-backup apply only to a batch update (two or more targets) or to `jt apply`. A one-target update does not take a backup.",
        ));
    }
    if args.dry_run {
        return handle_batch_update(conn, paths, args, json, quiet);
    }
    #[cfg(test)]
    LAST_SINGLE_UPDATE_JSON.with(|slot| *slot.borrow_mut() = None);
    let target = args.targets.first().ok_or_else(|| {
        AppError::from("At least one job id is required.\n  jt update <id> [<id>...]")
    })?;
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let job_id = resolve_target_job_id(conn, target)?;

    // Archive / unarchive do not need the notes row. `archive_job` and
    // `unarchive_job` load the job themselves, same as before this extraction.
    let existing = if prefers_archive_short_circuit(&args) {
        None
    } else {
        Some(get_job_by_id(conn, &job_id)?.ok_or_else(|| AppError::from("Job not found"))?)
    };
    if let Some(job) = existing.as_ref() {
        if let Some(url) = args.url.as_deref() {
            crate::jobs::service::planned_job_url_change(conn, job, url)?;
        }
    }

    let changes_before = conn.total_changes();
    match update_input_from_args(&args, existing.as_ref())? {
        MappedUpdate::Archive => {
            let detail = archive_job(conn, &job_id)?;
            transaction.commit()?;
            if conn.total_changes() > changes_before {
                sync_csv_after_mutation(conn, paths)?;
            }
            if json {
                emit_single_update_json(&detail);
            } else if !quiet {
                println!("✓ Archived job: {}", detail.job.title);
            }
            return Ok(());
        }
        MappedUpdate::Unarchive => {
            let detail = unarchive_job(conn, &job_id, None)?;
            transaction.commit()?;
            if conn.total_changes() > changes_before {
                sync_csv_after_mutation(conn, paths)?;
            }
            if json {
                emit_single_update_json(&detail);
            } else if !quiet {
                println!("✓ Unarchived job: {}", detail.job.title);
            }
            return Ok(());
        }
        MappedUpdate::Fields(input) => {
            let updated = update_job(conn, &job_id, input)?;
            transaction.commit()?;
            if conn.total_changes() > changes_before {
                sync_csv_after_mutation(conn, paths)?;
            }
            if json {
                emit_single_update_json(&updated);
            } else if !quiet {
                println!("✓ Updated job: {}", updated.job.title);
                println!("  Status:   {}", updated.job.status);
                println!(
                    "  Favorite: {}",
                    if updated.job.is_favorite {
                        "Yes ★"
                    } else {
                        "No"
                    }
                );
                println!(
                    "  Appeal:   {}",
                    match updated.job.appeal {
                        Some(score) => format!("{score} (1-5, 5 = most appealing)"),
                        None => "— (1-5, 5 = most appealing)".to_string(),
                    }
                );
                println!(
                    "  Ease:     {}",
                    match updated.job.application_ease {
                        Some(score) => format!("{score} (1-5, 5 = easiest to apply)"),
                        None => "— (1-5, 5 = easiest to apply)".to_string(),
                    }
                );
                println!(
                    "  Company stability: {}",
                    match updated.job.company_stability {
                        Some(score) => format!("{score} (1-5, 5 = most stable)"),
                        None => "— (1-5, 5 = most stable)".to_string(),
                    }
                );
                println!(
                    "  Employment stability: {}",
                    match updated.job.employment_stability {
                        Some(score) => format!("{score} (1-5, 5 = most secure)"),
                        None => "— (1-5, 5 = most secure)".to_string(),
                    }
                );
            }
        }
    }
    Ok(())
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DeletedJob {
    id: String,
    title: String,
    company_name: String,
    status: String,
    url: String,
}

fn snapshot_job(conn: &Connection, job_id: &str) -> AppResult<DeletedJob> {
    let job = get_job_by_id(conn, job_id)?
        .ok_or_else(|| AppError::from(format!("No job found matching '{job_id}'")))?;
    let company_name: String = conn
        .query_row(
            "SELECT name FROM companies WHERE id = ?1",
            params![job.company_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite)?
        .unwrap_or_else(|| "Unknown".to_string());
    Ok(DeletedJob {
        id: job.id,
        title: job.title,
        company_name,
        status: job.status,
        url: job.url,
    })
}

fn render_deleted_jobs(jobs: &[DeletedJob]) -> String {
    jobs.iter()
        .map(|job| {
            format!(
                "  {}\n    {} — {} ({})\n    {}",
                job.id, job.title, job.company_name, job.status, job.url
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn confirms_delete_answer(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn confirm_permanent_delete(
    yes: bool,
    count: usize,
    preview: &str,
    interactive: bool,
) -> AppResult<()> {
    if yes {
        return Ok(());
    }
    if interactive {
        eprintln!("{preview}");
        eprint!("Permanently delete {count} job(s)? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if confirms_delete_answer(&answer) {
            return Ok(());
        }
        return Err(AppError::from("Delete cancelled"));
    }
    Err(AppError::from(format!(
        "Refusing to permanently delete {count} job(s) without --yes.\n{preview}\n  jt delete <id> [<id>...] --yes"
    )))
}

pub fn handle_delete(
    conn: &Connection,
    paths: &DataPaths,
    args: DeleteArgs,
    json: bool,
    quiet: bool,
    stdin_is_terminal: bool,
) -> AppResult<()> {
    if args.targets.is_empty() {
        return Err(AppError::from(
            "At least one job id is required.\n  jt delete <id> [<id>...] --yes",
        ));
    }

    let mut ids = Vec::new();
    for target in &args.targets {
        let id = resolve_target_job_id(conn, target)?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }

    let jobs: Vec<DeletedJob> = ids
        .iter()
        .map(|id| snapshot_job(conn, id))
        .collect::<AppResult<_>>()?;
    let preview = render_deleted_jobs(&jobs);
    let deleted_count = jobs.len();

    if args.dry_run {
        if json {
            print_raw_json(&json!({
                "dryRun": true,
                "deletedCount": deleted_count,
                "deleted": jobs,
            }));
        } else if !quiet {
            println!("Would permanently delete {deleted_count} job(s):");
            println!("{preview}");
        }
        return Ok(());
    }

    // `--json` is the agent path. Never block it on a terminal prompt.
    let interactive = stdin_is_terminal && !json;
    confirm_permanent_delete(args.yes, deleted_count, &preview, interactive)?;

    conn.execute_batch("BEGIN IMMEDIATE").map_err(map_sqlite)?;
    if let Err(err) = delete_jobs(conn, &ids) {
        let _ = conn.execute_batch("ROLLBACK");
        return Err(err);
    }
    if let Err(err) = conn.execute_batch("COMMIT") {
        let _ = conn.execute_batch("ROLLBACK");
        return Err(map_sqlite(err));
    }

    sync_csv_after_mutation(conn, paths)?;

    if json {
        print_raw_json(&json!({
            "dryRun": false,
            "deletedCount": deleted_count,
            "deleted": jobs,
        }));
    } else if !quiet {
        println!("✓ Permanently deleted {deleted_count} job(s):");
        println!("{preview}");
    }
    Ok(())
}

pub fn handle_note(
    conn: &Connection,
    paths: &DataPaths,
    args: NoteArgs,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    let job_id = resolve_target_job_id(conn, &args.target)?;
    let note_text = args.note.trim();
    if note_text.is_empty() {
        return Err(AppError::from("Note cannot be empty"));
    }

    let event = add_job_event(conn, &job_id, "note_added", Some(note_text))?;

    // Also append to job.notes
    let existing = get_job_by_id(conn, &job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    let existing_notes = existing.notes.unwrap_or_default();
    let combined = if existing_notes.trim().is_empty() {
        note_text.to_string()
    } else {
        format!("{}\n{}", existing_notes, note_text)
    };

    let _ = update_job(
        conn,
        &job_id,
        UpdateJobInput {
            title: None,
            company_name: None,
            status: None,
            applied_at: None,
            notes: Some(Some(combined)),
            description: None,
            location: None,
            url: None,
            is_new_from_watch: None,
            is_favorite: None,
            appeal: None,
            application_ease: None,
            company_stability: None,
            salary_min: None,
            salary_max: None,
            ..UpdateJobInput::default()
        },
    )?;

    sync_csv_after_mutation(conn, paths)?;

    if json {
        print_json(&event);
    } else if !quiet {
        println!(
            "✓ Added note to job {}: \"{}\"",
            &job_id[..8.min(job_id.len())],
            note_text
        );
    }
    Ok(())
}

fn open_interactive_editor(initial_text: &str) -> AppResult<String> {
    let editor = std::env::var("EDITOR")
        .or_else(|_| std::env::var("VISUAL"))
        .unwrap_or_else(|_| {
            if cfg!(windows) {
                "notepad".to_string()
            } else {
                "nano".to_string()
            }
        });

    let mut temp_file = tempfile::Builder::new()
        .prefix("job-tracker-desc-")
        .suffix(".txt")
        .tempfile()
        .map_err(|e| AppError::from(format!("Failed to create temporary file: {e}")))?;

    if !initial_text.is_empty() {
        temp_file.write_all(initial_text.as_bytes()).map_err(|e| {
            AppError::from(format!("Failed to write initial text to temp file: {e}"))
        })?;
        temp_file
            .flush()
            .map_err(|e| AppError::from(format!("Failed to flush temp file: {e}")))?;
    }

    let status = std::process::Command::new(&editor)
        .arg(temp_file.path())
        .status()
        .map_err(|e| AppError::from(format!("Failed to launch editor '{editor}': {e}")))?;

    if !status.success() {
        return Err(AppError::from(format!(
            "Editor '{editor}' exited with non-zero status"
        )));
    }

    temp_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| AppError::from(format!("Failed to seek temp file: {e}")))?;
    let mut updated = String::new();
    temp_file
        .read_to_string(&mut updated)
        .map_err(|e| AppError::from(format!("Failed to read edited temp file: {e}")))?;

    Ok(updated)
}

pub fn handle_description(
    conn: &Connection,
    paths: &DataPaths,
    args: DescriptionArgs,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    let job_id = resolve_target_job_id(conn, &args.target)?;
    let existing = get_job_by_id(conn, &job_id)?.ok_or_else(|| AppError::from("Job not found"))?;

    // 1. Show mode
    if args.show {
        if json {
            let out = json!({
                "id": job_id,
                "title": existing.title,
                "description": existing.description
            });
            print_raw_json(&out);
        } else if let Some(desc) = &existing.description {
            if !desc.trim().is_empty() {
                println!("{desc}");
            } else if !quiet {
                println!("(Description is empty)");
            }
        } else if !quiet {
            println!(
                "No description set for job {} ({})",
                existing.title,
                &job_id[..8.min(job_id.len())]
            );
        }
        return Ok(());
    }

    // 2. Clear mode
    if args.clear {
        let updated = update_job(
            conn,
            &job_id,
            UpdateJobInput {
                description: Some(None),
                ..Default::default()
            },
        )?;
        sync_csv_after_mutation(conn, paths)?;

        if json {
            print_json(&updated);
        } else if !quiet {
            println!("✓ Cleared description for job: {}", updated.job.title);
        }
        return Ok(());
    }

    // 3. Determine new description text from arguments, file, stdin, or interactive editor
    let new_description = if let Some(text) = args.description {
        text
    } else if let Some(file_path) = args.file {
        std::fs::read_to_string(&file_path).map_err(|e| {
            AppError::from(format!("Failed to read file {}: {e}", file_path.display()))
        })?
    } else if args.stdin {
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .map_err(|e| AppError::from(format!("Failed to read from stdin: {e}")))?;
        buffer
    } else {
        // Open interactive editor
        let initial_text = existing.description.as_deref().unwrap_or("");
        let edited = open_interactive_editor(initial_text)?;
        if edited == initial_text {
            if !quiet && !json {
                println!("No changes made to description.");
            }
            return Ok(());
        }
        edited
    };

    let desc_to_save = if new_description.trim().is_empty() {
        None
    } else {
        Some(new_description)
    };

    let updated = update_job(
        conn,
        &job_id,
        UpdateJobInput {
            description: Some(desc_to_save),
            ..Default::default()
        },
    )?;

    sync_csv_after_mutation(conn, paths)?;

    if json {
        print_json(&updated);
    } else if !quiet {
        println!("✓ Updated description for job: {}", updated.job.title);
    }
    Ok(())
}

pub fn handle_stats(conn: &Connection, json: bool) -> AppResult<()> {
    let counts = get_pipeline_counts(conn)?;
    let weekly = get_weekly_activity(conn)?;

    if json {
        let out = json!({
            "counts": counts,
            "weeklyActivity": weekly
        });
        print_raw_json(&out);
    } else {
        format_stats(&counts, &weekly);
    }
    Ok(())
}

fn load_watch_positions(conn: &Connection, args: WatchListArgs) -> AppResult<Vec<JobListItem>> {
    scan_watch_rows(
        conn,
        &args,
        &format!("{}, c.name", job_cols(Some("j"))),
        |row| {
            Ok(JobListItem {
                job: map_job(row)?,
                company_name: row.get(JOB_COL_COUNT)?,
            })
        },
    )
}

#[cfg(test)]
thread_local! { static WATCH_CANDIDATES: Cell<usize> = const { Cell::new(0) }; }

fn scan_watch_rows<T>(
    conn: &Connection,
    args: &WatchListArgs,
    columns: &str,
    map: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> AppResult<Vec<T>> {
    let mut sql = format!(
        "SELECT {columns}, j.id, j.company_id, j.source, j.title, j.location, j.updated_at
         FROM jobs j INNER JOIN companies c ON j.company_id = c.id
         WHERE j.posting_state = 'active'
           AND j.source IN ('greenhouse', 'lever', 'ashby')"
    );
    let mut values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if let Some(company_filter) = &args.company {
        sql.push_str(" AND (j.company_id = ? OR c.name LIKE ?)");
        values.push(Box::new(company_filter.clone()));
        values.push(Box::new(format!("%{company_filter}%")));
    }

    if let Some(prov) = &args.provider {
        sql.push_str(" AND j.source = ?");
        values.push(Box::new(prov.to_lowercase()));
    }

    if let Some(search) = &args.search {
        sql.push_str(
            " AND (j.title LIKE ? OR c.name LIKE ? OR j.url LIKE ? OR j.notes LIKE ? OR \
             j.description LIKE ? OR j.location LIKE ? OR c.careers_url LIKE ? OR \
             EXISTS (SELECT 1 FROM job_events e WHERE e.job_id = j.id AND e.note LIKE ?))",
        );
        let pattern = format!("%{search}%");
        for _ in 0..8 {
            values.push(Box::new(pattern.clone()));
        }
    }

    if args.dismissed {
        sql.push_str(" AND j.watch_disposition = 'dismissed'");
    } else if args.new_only {
        sql.push_str(" AND (j.is_new_from_watch = 1 OR j.watch_disposition = 'new')");
    } else if !args.all {
        // Default: only show active discoveries that are new or in review
        sql.push_str(" AND (j.watch_disposition IS NULL OR j.watch_disposition != 'dismissed')");
    }

    // Updated_Since (Req 4.5): same `j.updated_at >= ?` lower bound as `jt list`,
    // validated/normalized the same way. Invalid values exit nonzero with no rows.
    if let Some(raw) = args.updated_since.as_deref() {
        let bound = parse_updated_since_bound(raw)?;
        sql.push_str(" AND j.updated_at >= ?");
        values.push(Box::new(bound));
    }
    if let Some(raw) = args.created_since.as_deref() {
        let bound = parse_created_since_bound(raw)?;
        sql.push_str(" AND j.created_at >= ?");
        values.push(Box::new(bound));
    }

    if args.limit == Some(0) {
        return Ok(Vec::new());
    }
    let _snapshot = if conn.is_autocommit() {
        Some(conn.unchecked_transaction()?)
    } else {
        None
    };
    let aliases = crate::filtering::resolver::load_alias_table(conn)?;
    let mut cache = crate::filtering::resolver::CriteriaCache::new();
    let mut cursor: Option<(String, String)> = None;
    let mut positions = Vec::new();
    loop {
        let mut page_sql = sql.clone();
        let mut bound: Vec<&dyn rusqlite::ToSql> = values.iter().map(|v| v.as_ref()).collect();
        if let Some((updated, id)) = &cursor {
            page_sql.push_str(" AND (j.updated_at, j.id) < (?, ?)");
            bound.extend([updated as &dyn rusqlite::ToSql, id]);
        }
        page_sql.push_str(" ORDER BY j.updated_at DESC, j.id DESC LIMIT 100");
        let mut stmt = conn.prepare(&page_sql)?;
        let mut rows = stmt.query(bound.as_slice())?;
        let mut count = 0;
        let mut last = None;
        while let Some(row) = rows.next()? {
            count += 1;
            #[cfg(test)]
            WATCH_CANDIDATES.with(|n| n.set(n.get() + 1));
            let offset = row.as_ref().column_count() - 6;
            let id: String = row.get(offset)?;
            let company: String = row.get(offset + 1)?;
            let source: String = row.get(offset + 2)?;
            let title: String = row.get(offset + 3)?;
            let location: Option<String> = row.get(offset + 4)?;
            let updated: String = row.get(offset + 5)?;
            last = Some((updated, id));
            let criteria = cache
                .resolve(conn, &company, &source)
                .unwrap_or_else(|_| crate::filtering::model::FilterCriteria::match_all());
            if crate::filtering::engine::matches(
                &criteria,
                &aliases,
                crate::filtering::engine::JobView {
                    title: &title,
                    location: location.as_deref(),
                },
            )
            .included
            {
                positions.push(map(row)?);
                if args.limit.is_some_and(|limit| positions.len() >= limit) {
                    return Ok(positions);
                }
            }
        }
        if count < 100 {
            break;
        }
        cursor = last;
    }
    Ok(positions)
}

fn handle_watch_list(conn: &Connection, args: WatchListArgs, json: bool) -> AppResult<()> {
    if json && !args.full {
        let projection = super::read::ReadProjection::new(&args.projection.fields, true)?;
        let positions = scan_watch_rows(conn, &args, &projection.sql(), |row| projection.map(row))?;
        print_raw_json_minified(&serde_json::Value::Array(positions));
    } else {
        let positions = load_watch_positions(conn, args)?;
        if json {
            print_json(&positions);
        } else {
            format_watch_positions(&positions);
        }
    }
    Ok(())
}

pub async fn handle_watches(
    conn: &mut Connection,
    paths: &DataPaths,
    cmd: Option<WatchCommands>,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    match cmd {
        None => {
            let default_args = WatchListArgs {
                new_only: false,
                dismissed: false,
                all: false,
                provider: None,
                company: None,
                search: None,
                limit: None,
                updated_since: None,
                created_since: None,
                full: false,
                projection: crate::cli::args::ProjectionArgs {
                    fields: Vec::new(),
                    compact: false,
                },
            };
            handle_watch_list(conn, default_args, json)?;
        }
        Some(WatchCommands::List(args)) => {
            handle_watch_list(conn, args, json)?;
        }
        Some(WatchCommands::Save(args)) => {
            let job_id = resolve_target_job_id(conn, &args.target)?;
            let saved = save_open_watch_job(conn, &job_id)?;
            sync_csv_after_mutation(conn, paths)?;
            if json {
                print_json(&saved);
            } else if !quiet {
                println!("✓ Saved watch position to tracked jobs: {}", saved.title);
            }
        }
        Some(WatchCommands::Dismiss(args)) => {
            let job_id = resolve_target_job_id(conn, &args.target)?;
            let dismissed = dismiss_watch_job(conn, &job_id)?;
            sync_csv_after_mutation(conn, paths)?;
            if json {
                print_json(&dismissed);
            } else if !quiet {
                println!("✓ Dismissed watch position: {}", dismissed.title);
            }
        }
        Some(WatchCommands::Reset(args)) => {
            let job_id = resolve_target_job_id(conn, &args.target)?;
            let reset = reset_dismissed_watch_job(conn, &job_id)?;
            sync_csv_after_mutation(conn, paths)?;
            if json {
                print_json(&reset);
            } else if !quiet {
                println!("✓ Reset watch position back to review: {}", reset.title);
            }
        }
        Some(WatchCommands::Sync) => {
            if !quiet && !json {
                println!("Starting ATS & background jobs sync...");
            }
            let summary = run_jobs_cycle_trigger(paths, None, Trigger::Cli).await?;
            if json {
                print_raw_json(&summary);
            } else if !quiet {
                println!("✓ Sync cycle completed successfully.");
            }
        }
        Some(WatchCommands::Prune(_)) => {
            return Err(AppError::from(
                "jt watches prune must open its read-only preview before any writer",
            ));
        }
    }
    Ok(())
}

pub async fn handle_sync(paths: &DataPaths, json: bool, quiet: bool) -> AppResult<()> {
    if !quiet && !json {
        println!("Starting full jobs cycle...");
    }
    let summary = run_jobs_cycle_trigger(paths, None, Trigger::Cli).await?;
    if json {
        print_raw_json(&summary);
    } else if !quiet {
        println!("✓ Jobs sync cycle completed successfully.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrate::migrate;
    use crate::util::{create_id, now_iso};

    fn empty_list_args() -> ListArgs {
        ListArgs {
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
            projection: crate::cli::args::ProjectionArgs {
                fields: Vec::new(),
                compact: false,
            },
        }
    }

    /// In-memory DB + a throwaway DataPaths. The strict-validation branches in
    /// `handle_list` return `Err` before any path/row work, so a non-existent
    /// data dir is fine for the error-contract tests.
    fn list_test_fixtures() -> (Connection, DataPaths) {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let paths = DataPaths::from_data_dir(std::path::PathBuf::from("/nonexistent/jt-test"));
        (conn, paths)
    }

    #[test]
    fn csv_refresh_failure_is_returned_to_the_cli_caller() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp.path().to_path_buf());
        std::fs::create_dir_all(&paths.jobs_csv_path).unwrap();

        let error = sync_csv_after_mutation(&conn, &paths).unwrap_err();

        assert!(error.to_string().contains("CSV"));
    }

    fn bare_update_args() -> UpdateArgs {
        UpdateArgs {
            targets: vec!["job".to_string()],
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
            dry_run: false,
            continue_on_error: false,
            no_backup: false,
        }
    }

    fn job_with_notes(notes: Option<&str>, is_favorite: bool) -> Job {
        Job {
            id: "job".to_string(),
            company_id: "co".to_string(),
            title: "Role".to_string(),
            url: "https://example.com/jobs/1".to_string(),
            canonical_url: "https://example.com/jobs/1".to_string(),
            source_external_id: None,
            status: "wishlist".to_string(),
            applied_at: None,
            posting_state: "active".to_string(),
            last_checked_at: None,
            last_check_result: None,
            source: "manual".to_string(),
            notes: notes.map(str::to_string),
            description: Some("keep".to_string()),
            location: None,
            is_new_from_watch: false,
            watch_disposition: None,
            missing_from_sync_count: 0,
            is_favorite,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            appeal: Some(1),
            application_ease: Some(2),
            company_stability: Some(3),
            employment_stability: Some(4),
            salary_min: Some(100),
            salary_max: Some(200),
        }
    }

    fn fields_of(mapped: MappedUpdate) -> UpdateJobInput {
        match mapped {
            MappedUpdate::Fields(input) => input,
            MappedUpdate::Archive | MappedUpdate::Unarchive => {
                panic!("expected field update, got an archive short-circuit")
            }
        }
    }

    #[test]
    fn update_input_from_args_maps_flags_and_does_not_infer_favorite() {
        let existing = job_with_notes(Some("Existing note"), true);

        let mut append = bare_update_args();
        append.status = Some("applied".to_string());
        append.applied_at = Some("today".to_string());
        append.append_note = Some("Passed screen".to_string());
        append.appeal = Some(4);
        append.location = Some("Remote".to_string());
        append.url = Some("https://example.com/jobs/moved".to_string());
        let input = fields_of(update_input_from_args(&append, Some(&existing)).unwrap());
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert_eq!(input.status.as_deref(), Some("applied"));
        assert_eq!(input.applied_at, Some(Some(today)));
        assert_eq!(
            input.notes,
            Some(Some("Existing note\nPassed screen".to_string()))
        );
        assert_eq!(input.appeal, Some(Some(4)));
        assert_eq!(input.location, Some(Some("Remote".to_string())));
        assert_eq!(input.is_favorite, None);
        assert_eq!(input.application_ease, None);
        assert_eq!(input.company_stability, None);
        assert_eq!(input.salary_min, None);
        assert_eq!(input.description, None);
        assert_eq!(input.url.as_deref(), Some("https://example.com/jobs/moved"));

        let mut now_date = bare_update_args();
        now_date.applied_at = Some("now".to_string());
        let now_input = fields_of(update_input_from_args(&now_date, Some(&existing)).unwrap());
        assert_eq!(
            now_input.applied_at.unwrap().unwrap(),
            chrono::Local::now().format("%Y-%m-%d").to_string()
        );

        let mut dated = bare_update_args();
        dated.applied_at = Some(" 2026-08-23 ".to_string());
        let dated_input = fields_of(update_input_from_args(&dated, Some(&existing)).unwrap());
        assert_eq!(dated_input.applied_at, Some(Some("2026-08-23".to_string())));

        let mut blank_date = bare_update_args();
        blank_date.applied_at = Some("   ".to_string());
        let blank_input = fields_of(update_input_from_args(&blank_date, Some(&existing)).unwrap());
        assert_eq!(blank_input.applied_at, None);

        let mut replaced = bare_update_args();
        replaced.notes = Some("Replaced".to_string());
        replaced.append_note = Some("ignored".to_string());
        let replaced_input = fields_of(update_input_from_args(&replaced, Some(&existing)).unwrap());
        assert_eq!(replaced_input.notes, Some(Some("Replaced".to_string())));

        let empty_notes = job_with_notes(Some("  "), false);
        let mut onto_blank = bare_update_args();
        onto_blank.append_note = Some("Only note".to_string());
        let blank_notes =
            fields_of(update_input_from_args(&onto_blank, Some(&empty_notes)).unwrap());
        assert_eq!(blank_notes.notes, Some(Some("Only note".to_string())));

        let mut favorite = bare_update_args();
        favorite.favorite = true;
        let fav = fields_of(update_input_from_args(&favorite, Some(&existing)).unwrap());
        assert_eq!(fav.is_favorite, Some(true));

        let mut unfavorite = bare_update_args();
        unfavorite.unfavorite = true;
        let unfav = fields_of(update_input_from_args(&unfavorite, Some(&existing)).unwrap());
        assert_eq!(unfav.is_favorite, Some(false));

        let mut cleared = bare_update_args();
        cleared.clear_appeal = true;
        cleared.clear_application_ease = true;
        cleared.clear_company_stability = true;
        cleared.clear_employment_stability = true;
        cleared.clear_description = true;
        cleared.clear_company_stability_rationale = true;
        cleared.clear_employment_stability_rationale = true;
        cleared.appeal = Some(5);
        let cleared_input = fields_of(update_input_from_args(&cleared, Some(&existing)).unwrap());
        assert_eq!(cleared_input.appeal, Some(None));
        assert_eq!(cleared_input.application_ease, Some(None));
        assert_eq!(cleared_input.company_stability, Some(None));
        assert_eq!(cleared_input.employment_stability, Some(None));
        assert_eq!(cleared_input.description, Some(None));
        assert_eq!(cleared_input.company_stability_rationale, Some(None));
        assert_eq!(cleared_input.employment_stability_rationale, Some(None));
        assert_eq!(cleared_input.is_favorite, None);

        let mut set_rationale = bare_update_args();
        set_rationale.company_stability = Some(5);
        set_rationale.employment_stability = Some(2);
        set_rationale.company_stability_rationale = Some("cash".to_string());
        set_rationale.employment_stability_rationale = Some("tenure".to_string());
        set_rationale.application_ease = Some(1);
        let scored = fields_of(update_input_from_args(&set_rationale, Some(&existing)).unwrap());
        assert_eq!(scored.company_stability, Some(Some(5)));
        assert_eq!(scored.employment_stability, Some(Some(2)));
        assert_eq!(
            scored.company_stability_rationale,
            Some(Some("cash".to_string()))
        );
        assert_eq!(
            scored.employment_stability_rationale,
            Some(Some("tenure".to_string()))
        );
        assert_eq!(scored.application_ease, Some(Some(1)));
        assert_eq!(scored.company_stability_citations, None);
        assert_eq!(scored.employment_stability_citations, None);

        let mut bad = bare_update_args();
        bad.status = Some("nope".to_string());
        let err = match update_input_from_args(&bad, Some(&existing)) {
            Err(err) => err,
            Ok(_) => panic!("invalid status should be rejected"),
        };
        assert!(err.to_string().contains("Invalid status 'nope'"));

        let mut archived = bare_update_args();
        archived.archive = true;
        archived.unarchive = true;
        archived.status = Some("nope".to_string());
        assert!(matches!(
            update_input_from_args(&archived, None).unwrap(),
            MappedUpdate::Archive
        ));

        let mut unarchived = bare_update_args();
        unarchived.unarchive = true;
        assert!(matches!(
            update_input_from_args(&unarchived, None).unwrap(),
            MappedUpdate::Unarchive
        ));

        let missing = match update_input_from_args(&bare_update_args(), None) {
            Err(err) => err,
            Ok(_) => panic!("field mapping without a job should fail"),
        };
        assert!(missing.to_string().contains("Job not found"));
    }

    #[test]
    fn handle_list_rejects_invalid_status_and_emits_no_rows() {
        // Req 1.10 / 6.6: an unknown status value is rejected by name; the Err
        // return path emits no rows.
        let (conn, paths) = list_test_fixtures();
        let error = handle_list(
            &conn,
            &paths,
            ListArgs {
                status: vec!["bogus".to_string()],
                ..empty_list_args()
            },
            true,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("bogus"),
            "expected error to name the invalid status, got: {error}"
        );
    }

    #[test]
    fn handle_list_rejects_invalid_remote_mode() {
        // Req 3.13 / 6.6: an out-of-domain --remote value is rejected by name.
        let (conn, paths) = list_test_fixtures();
        let error = handle_list(
            &conn,
            &paths,
            ListArgs {
                remote: Some("bogus".to_string()),
                ..empty_list_args()
            },
            true,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("bogus"),
            "expected error to name the invalid remote mode, got: {error}"
        );
    }

    #[test]
    fn handle_list_rejects_invalid_date_field() {
        // Req 6.7: an unsupported --date-field value is rejected by name.
        let (conn, paths) = list_test_fixtures();
        let error = handle_list(
            &conn,
            &paths,
            ListArgs {
                date_field: Some("bogus".to_string()),
                ..empty_list_args()
            },
            true,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("bogus"),
            "expected error to name the invalid date field, got: {error}"
        );
    }

    #[test]
    fn handle_list_rejects_malformed_and_inverted_dates() {
        // Req 6.7: a non-calendar date and an inverted range are both rejected.
        let (conn, paths) = list_test_fixtures();

        let malformed = handle_list(
            &conn,
            &paths,
            ListArgs {
                date_field: Some("appliedAt".to_string()),
                date_from: Some("not-a-date".to_string()),
                ..empty_list_args()
            },
            true,
        )
        .unwrap_err();
        assert!(
            malformed.to_string().contains("not-a-date"),
            "expected error to name the malformed date, got: {malformed}"
        );

        let inverted = handle_list(
            &conn,
            &paths,
            ListArgs {
                date_field: Some("appliedAt".to_string()),
                date_from: Some("2026-05-10".to_string()),
                date_to: Some("2026-05-01".to_string()),
                ..empty_list_args()
            },
            true,
        )
        .unwrap_err();
        assert!(
            inverted.to_string().contains("2026-05-10")
                && inverted.to_string().contains("2026-05-01"),
            "expected error to name the inverted range, got: {inverted}"
        );
    }

    #[test]
    fn handle_list_accepts_valid_multi_status() {
        // Sanity: a fully valid multi-status selection is accepted (Ok) against
        // an empty in-memory DB.
        let (conn, paths) = list_test_fixtures();
        let result = handle_list(
            &conn,
            &paths,
            ListArgs {
                status: vec!["applied".to_string(), "interviewing".to_string()],
                ..empty_list_args()
            },
            true,
        );
        assert!(result.is_ok(), "expected Ok, got: {result:?}");
    }

    #[test]
    fn delete_confirmation_accepts_yes_and_refuses_noninteractive() {
        assert!(confirms_delete_answer("y"));
        assert!(confirms_delete_answer(" YES "));
        assert!(!confirms_delete_answer("n"));
        assert!(!confirms_delete_answer(""));

        assert!(confirm_permanent_delete(true, 1, "preview", false).is_ok());
        let refused =
            confirm_permanent_delete(false, 2, "  job-1\n    Role — Acme (wishlist)", false)
                .unwrap_err();
        let message = refused.to_string();
        assert!(message.contains("without --yes"));
        assert!(message.contains("jt delete <id> [<id>...] --yes"));
        assert!(message.contains("job-1"));
    }

    #[test]
    fn watch_list_uses_current_job_column_layout() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let company_id = create_id();
        let job_id = create_id();
        let timestamp = now_iso();

        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES (?1, 'Acme', ?2, ?2)",
            params![company_id, timestamp],
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO jobs (
                id, company_id, title, url, canonical_url, source_external_id, status,
                posting_state, source, description, location, is_new_from_watch,
                watch_disposition, missing_from_sync_count, is_favorite, created_at, updated_at
            ) VALUES (
                ?1, ?2, 'Platform Engineer', 'https://example.com/jobs/1',
                'https://example.com/jobs/1', 'remote-1', 'wishlist', 'active',
                'greenhouse', 'Build distributed systems', 'Remote', 1, 'new', 0, 0, ?3, ?3
            )"#,
            params![job_id, company_id, timestamp],
        )
        .unwrap();

        let positions = load_watch_positions(
            &conn,
            WatchListArgs {
                new_only: false,
                dismissed: false,
                all: true,
                provider: None,
                company: None,
                search: None,
                limit: None,
                updated_since: None,
                created_since: None,
                full: false,
                projection: crate::cli::args::ProjectionArgs {
                    fields: Vec::new(),
                    compact: false,
                },
            },
        )
        .unwrap();

        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].company_name, "Acme");
        assert_eq!(
            positions[0].job.description.as_deref(),
            Some("Build distributed systems")
        );
        assert_eq!(positions[0].job.location.as_deref(), Some("Remote"));
    }

    #[test]
    fn watch_compact_default_adds_disposition_and_source_and_full_nests() {
        use crate::cli::project::project_list;
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let company_id = create_id();
        let job_id = create_id();
        let timestamp = now_iso();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES (?1, 'Acme', ?2, ?2)",
            params![company_id, timestamp],
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO jobs (
                id, company_id, title, url, canonical_url, status, posting_state, source,
                description, location, is_new_from_watch, watch_disposition,
                missing_from_sync_count, is_favorite, created_at, updated_at
            ) VALUES (
                ?1, ?2, 'Platform Engineer', 'https://example.com/jobs/1',
                'https://example.com/jobs/1', 'wishlist', 'active', 'greenhouse',
                'Build distributed systems', 'Remote', 1, 'new', 0, 0, ?3, ?3
            )"#,
            params![job_id, company_id, timestamp],
        )
        .unwrap();

        let positions = load_watch_positions(
            &conn,
            WatchListArgs {
                new_only: false,
                dismissed: false,
                all: true,
                provider: None,
                company: None,
                search: None,
                limit: None,
                updated_since: None,
                created_since: None,
                full: false,
                projection: crate::cli::args::ProjectionArgs {
                    fields: Vec::new(),
                    compact: false,
                },
            },
        )
        .unwrap();

        // Default watches JSON is compact with watchDisposition/source and no
        // nested "job" / long fields.
        let compact = project_list(&positions, &[], true, true).unwrap();
        let row = &compact.as_array().unwrap()[0];
        let obj = row.as_object().unwrap();
        assert!(!obj.contains_key("job"));
        assert_eq!(obj.get("watchDisposition").unwrap(), "new");
        assert_eq!(obj.get("source").unwrap(), "greenhouse");
        assert!(!obj.contains_key("description"));
        assert!(!obj.contains_key("notes"));

        // --full keeps today's nested JobListItem shape.
        let full = serde_json::to_value(&positions).unwrap();
        assert!(full.as_array().unwrap()[0]
            .as_object()
            .unwrap()
            .contains_key("job"));
    }

    #[test]
    fn list_compact_and_fields_projection_shapes() {
        use crate::cli::project::{project_detail, project_list};
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let (job, _company) = crate::jobs::service::create_job_from_url(
            &conn,
            "https://example.com/jobs/staff",
            "Staff Engineer",
            Some("Acme"),
            Some("wishlist"),
            None,
            Some("A long job description"),
            None,
        )
        .unwrap();

        let items =
            crate::jobs::service::list_jobs(&conn, crate::jobs::service::JobFilters::default())
                .unwrap();

        // Compact: exactly the 11 preset keys, no nesting, no long fields.
        let compact = project_list(&items, &[], true, false).unwrap();
        let obj = compact.as_array().unwrap()[0].as_object().unwrap().clone();
        for key in crate::cli::project::COMPACT_FIELDS {
            assert!(obj.contains_key(*key), "compact missing {key}");
        }
        assert_eq!(obj.len(), crate::cli::project::COMPACT_FIELDS.len());
        assert!(!obj.contains_key("job"));
        assert!(!obj.contains_key("description"));

        // --fields wins over --compact and only emits the requested keys.
        let projected = project_list(
            &items,
            &["id".to_string(), "title".to_string()],
            true,
            false,
        )
        .unwrap();
        let obj = projected.as_array().unwrap()[0].as_object().unwrap();
        assert_eq!(obj.len(), 2);
        assert!(obj.contains_key("id"));
        assert!(obj.contains_key("title"));

        // get compact emits one object (not an array), without events/attached.
        let detail = crate::jobs::service::get_job_detail(&conn, &job.id)
            .unwrap()
            .unwrap();
        let got = project_detail(&detail, &[], true).unwrap();
        assert!(got.is_object());
        let obj = got.as_object().unwrap();
        assert!(!obj.contains_key("events"));
        assert!(!obj.contains_key("attached"));

        // get --fields can opt into events.
        let with_events =
            project_detail(&detail, &["id".to_string(), "events".to_string()], false).unwrap();
        assert!(with_events.as_object().unwrap().contains_key("events"));
    }

    #[test]
    fn list_fields_unknown_name_errors() {
        use crate::cli::project::project_list;
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        crate::jobs::service::create_job_from_url(
            &conn,
            "https://example.com/jobs/x",
            "X",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();
        let items =
            crate::jobs::service::list_jobs(&conn, crate::jobs::service::JobFilters::default())
                .unwrap();
        let err = project_list(&items, &["bogusField".to_string()], false, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("bogusField"), "{err}");
    }

    #[test]
    fn parse_updated_since_bound_accepts_date_and_iso_rejects_garbage() {
        use crate::jobs::service::parse_updated_since_bound;
        // Date-only becomes a start-of-day boundary (the bare date).
        assert_eq!(
            parse_updated_since_bound("2026-11-01").unwrap(),
            "2026-11-01"
        );
        // ISO-8601 datetimes pass through unchanged.
        assert_eq!(
            parse_updated_since_bound("2026-11-01T08:00:00Z").unwrap(),
            "2026-11-01T08:00:00Z"
        );
        assert!(parse_updated_since_bound("2026-11-01T00:00:00-08:00").is_ok());
        // Garbage, empty, and malformed dates are rejected by name.
        for bad in ["nope", "", "2026-13-40", "2026/11/01", "last week"] {
            let err = parse_updated_since_bound(bad).unwrap_err().to_string();
            assert!(err.contains("Invalid --updated-since"), "{bad}: {err}");
        }
    }

    #[test]
    fn handle_list_updated_since_filters_and_rejects_garbage() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let company_id = create_id();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES (?1, 'Acme', ?2, ?2)",
            params![company_id, now_iso()],
        )
        .unwrap();
        // Two jobs with distinct updated_at values.
        let older = create_id();
        let newer = create_id();
        conn.execute(
            r#"INSERT INTO jobs (id, company_id, title, url, canonical_url, status,
                posting_state, source, is_new_from_watch, missing_from_sync_count,
                is_favorite, created_at, updated_at)
               VALUES (?1, ?2, 'Older', 'https://example.com/jobs/old',
               'https://example.com/jobs/old', 'wishlist', 'active', 'manual', 0, 0, 0,
               '2026-10-01T00:00:00-08:00', '2026-10-01T00:00:00-08:00')"#,
            params![older, company_id],
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO jobs (id, company_id, title, url, canonical_url, status,
                posting_state, source, is_new_from_watch, missing_from_sync_count,
                is_favorite, created_at, updated_at)
               VALUES (?1, ?2, 'Newer', 'https://example.com/jobs/new',
               'https://example.com/jobs/new', 'wishlist', 'active', 'manual', 0, 0, 0,
               '2026-11-20T00:00:00-08:00', '2026-11-20T00:00:00-08:00')"#,
            params![newer, company_id],
        )
        .unwrap();

        let bound = crate::jobs::service::parse_updated_since_bound("2026-11-01").unwrap();
        let filtered = crate::jobs::service::list_jobs(
            &conn,
            crate::jobs::service::JobFilters {
                updated_since: Some(bound),
                is_archived: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        let ids: Vec<String> = filtered.into_iter().map(|i| i.job.id).collect();
        assert_eq!(
            ids,
            vec![newer.clone()],
            "only the newer job passes the bound"
        );

        // Combines with --status and --limit through handle_list; garbage input
        // is rejected before any rows are produced.
        let (etc_conn, paths) = (
            &conn,
            DataPaths::from_data_dir(std::path::PathBuf::from("/nonexistent/jt-updated")),
        );
        let garbage = handle_list(
            etc_conn,
            &paths,
            ListArgs {
                updated_since: Some("not-a-date".to_string()),
                ..empty_list_args()
            },
            true,
        );
        assert!(garbage
            .unwrap_err()
            .to_string()
            .contains("Invalid --updated-since"));

        // Valid value combined with --status/--limit succeeds (prints to stdout).
        handle_list(
            &conn,
            &paths,
            ListArgs {
                updated_since: Some("2026-11-01".to_string()),
                status: vec!["wishlist".to_string()],
                limit: Some(1),
                ..empty_list_args()
            },
            true,
        )
        .unwrap();
    }

    #[test]
    fn unflagged_list_and_get_keep_full_payload_shape() {
        // Req 8.2 / 8.3: without --compact / --fields the full nested payloads
        // are unchanged, including notes on list and events on get.
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let (job, _company) = crate::jobs::service::create_job_from_url(
            &conn,
            "https://example.com/jobs/compat",
            "Compat Role",
            Some("Acme"),
            Some("wishlist"),
            None,
            Some("A referral note that must survive"),
            None,
        )
        .unwrap();

        let items =
            crate::jobs::service::list_jobs(&conn, crate::jobs::service::JobFilters::default())
                .unwrap();
        // Unflagged list JSON is the Full_Payload: [{ job: {...}, companyName }].
        let list_json = serde_json::to_value(&items).unwrap();
        let first = &list_json.as_array().unwrap()[0];
        assert!(first.get("job").is_some(), "list row should nest under job");
        assert!(first.get("companyName").is_some());
        assert_eq!(
            first["job"]["notes"], "A referral note that must survive",
            "notes must be present in the full list payload"
        );
        assert!(first["job"].get("description").is_some());
        assert!(first["job"].get("lastCheckResult").is_some());

        // Unflagged get JSON keeps events / attached.
        let detail = crate::jobs::service::get_job_detail(&conn, &job.id)
            .unwrap()
            .unwrap();
        let detail_json = serde_json::to_value(&detail).unwrap();
        assert!(detail_json.get("events").is_some());
        assert!(detail_json.get("attached").is_some());
        assert!(detail_json.get("company").is_some());
        assert!(detail_json["job"].get("notes").is_some());
    }

    #[test]
    fn watch_list_updated_since_filters_and_rejects_garbage() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let company_id = create_id();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES (?1, 'Acme', ?2, ?2)",
            params![company_id, now_iso()],
        )
        .unwrap();
        for (title, slug, updated) in [
            ("Older", "w-old", "2026-10-01T00:00:00-08:00"),
            ("Newer", "w-new", "2026-11-20T00:00:00-08:00"),
        ] {
            conn.execute(
                r#"INSERT INTO jobs (id, company_id, title, url, canonical_url, status,
                    posting_state, source, is_new_from_watch, watch_disposition,
                    missing_from_sync_count, is_favorite, created_at, updated_at)
                   VALUES (?1, ?2, ?3, ?4, ?4, 'wishlist', 'active', 'greenhouse', 1, 'new', 0, 0, ?5, ?5)"#,
                params![create_id(), company_id, title, format!("https://example.com/jobs/{slug}"), updated],
            )
            .unwrap();
        }

        let base = || WatchListArgs {
            new_only: false,
            dismissed: false,
            all: true,
            provider: None,
            company: None,
            search: None,
            limit: None,
            updated_since: None,
            created_since: None,
            full: false,
            projection: crate::cli::args::ProjectionArgs {
                fields: Vec::new(),
                compact: false,
            },
        };

        let filtered = load_watch_positions(
            &conn,
            WatchListArgs {
                updated_since: Some("2026-11-01".to_string()),
                ..base()
            },
        )
        .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].job.title, "Newer");

        let garbage = load_watch_positions(
            &conn,
            WatchListArgs {
                updated_since: Some("whenever".to_string()),
                ..base()
            },
        );
        assert!(garbage
            .unwrap_err()
            .to_string()
            .contains("Invalid --updated-since"));
    }

    fn watch_args() -> WatchListArgs {
        WatchListArgs {
            new_only: false,
            dismissed: false,
            all: true,
            provider: None,
            company: None,
            search: None,
            limit: None,
            updated_since: None,
            created_since: None,
            full: false,
            projection: crate::cli::args::ProjectionArgs {
                fields: Vec::new(),
                compact: false,
            },
        }
    }

    #[test]
    fn created_since_filters_list_and_watches_and_rejects_garbage() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let company_id = create_id();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES (?1, 'Acme', ?2, ?2)",
            params![company_id, now_iso()],
        )
        .unwrap();
        // Same updated_at (a later sync touch) and different created_at, so
        // --updated-since would keep every row while --created-since keeps the
        // ones discovered on or after the bound. Pipeline rows stay out of the
        // watch list; watch rows stay out of the default pipeline list.
        let rows = [
            (
                "pipe-old",
                "2026-10-01T00:00:00Z",
                "2026-12-01T00:00:00Z",
                "manual",
                0,
                None,
            ),
            (
                "pipe-bound",
                "2026-11-01T08:00:00Z",
                "2026-12-01T00:00:00Z",
                "manual",
                0,
                None,
            ),
            (
                "pipe-new",
                "2026-11-20T00:00:00Z",
                "2026-12-01T00:00:00Z",
                "manual",
                0,
                None,
            ),
            (
                "watch-old",
                "2026-10-01T00:00:00Z",
                "2026-12-01T00:00:00Z",
                "greenhouse",
                1,
                Some("new"),
            ),
            (
                "watch-bound",
                "2026-11-01T08:00:00Z",
                "2026-12-01T00:00:00Z",
                "greenhouse",
                1,
                Some("new"),
            ),
            (
                "watch-new",
                "2026-11-20T00:00:00Z",
                "2026-12-01T00:00:00Z",
                "greenhouse",
                1,
                Some("new"),
            ),
        ];
        for (slug, created, updated, source, is_new, disposition) in rows {
            conn.execute(
                r#"INSERT INTO jobs (id, company_id, title, url, canonical_url, status,
                    posting_state, source, is_new_from_watch, watch_disposition,
                    missing_from_sync_count, is_favorite, created_at, updated_at)
                   VALUES (?1, ?2, ?3, ?4, ?4, 'wishlist', 'active', ?5, ?6, ?7, 0, 0, ?8, ?9)"#,
                params![
                    create_id(),
                    company_id,
                    slug,
                    format!("https://example.com/jobs/{slug}"),
                    source,
                    is_new,
                    disposition,
                    created,
                    updated
                ],
            )
            .unwrap();
        }

        let date_bound = crate::jobs::service::parse_created_since_bound("2026-11-01").unwrap();
        assert_eq!(date_bound, "2026-11-01");
        let (sql, _values) = crate::jobs::service::job_filter_sql(&JobFilters {
            created_since: Some(date_bound.clone()),
            is_archived: Some(false),
            ..JobFilters::default()
        });
        assert!(
            sql.contains("j.created_at >= ?"),
            "created_since must use an index-friendly predicate, got {sql}"
        );
        let filtered = list_jobs(
            &conn,
            JobFilters {
                created_since: Some(date_bound),
                is_archived: Some(false),
                ..JobFilters::default()
            },
        )
        .unwrap();
        let mut titles: Vec<&str> = filtered
            .iter()
            .map(|item| item.job.title.as_str())
            .collect();
        titles.sort_unstable();
        assert_eq!(titles, vec!["pipe-bound", "pipe-new"]);

        let exact = list_jobs(
            &conn,
            JobFilters {
                created_since: Some(
                    crate::jobs::service::parse_created_since_bound("2026-11-01T08:00:00Z")
                        .unwrap(),
                ),
                is_archived: Some(false),
                ..JobFilters::default()
            },
        )
        .unwrap();
        let mut exact_titles: Vec<&str> =
            exact.iter().map(|item| item.job.title.as_str()).collect();
        exact_titles.sort_unstable();
        assert_eq!(exact_titles, vec!["pipe-bound", "pipe-new"]);
        assert!(
            crate::jobs::service::parse_created_since_bound("2026-11-01T00:00:00-08:00").is_ok()
        );

        let before_bound = list_jobs(
            &conn,
            JobFilters {
                created_since: Some(
                    crate::jobs::service::parse_created_since_bound("2026-11-01T08:00:01Z")
                        .unwrap(),
                ),
                is_archived: Some(false),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert_eq!(
            before_bound
                .iter()
                .map(|item| item.job.title.as_str())
                .collect::<Vec<_>>(),
            vec!["pipe-new"]
        );

        let paths = DataPaths::from_data_dir(std::path::PathBuf::from("/nonexistent/jt-created"));
        let garbage = handle_list(
            &conn,
            &paths,
            ListArgs {
                created_since: Some("not-a-date".to_string()),
                ..empty_list_args()
            },
            true,
        );
        assert!(garbage
            .unwrap_err()
            .to_string()
            .contains("Invalid --created-since"));

        let watched = load_watch_positions(
            &conn,
            WatchListArgs {
                new_only: true,
                created_since: Some("2026-11-01".to_string()),
                all: false,
                ..watch_args()
            },
        )
        .unwrap();
        let mut watched_titles: Vec<&str> =
            watched.iter().map(|item| item.job.title.as_str()).collect();
        watched_titles.sort_unstable();
        assert_eq!(watched_titles, vec!["watch-bound", "watch-new"]);

        let touched = load_watch_positions(
            &conn,
            WatchListArgs {
                updated_since: Some("2026-12-01".to_string()),
                ..watch_args()
            },
        )
        .unwrap();
        assert_eq!(
            touched.len(),
            3,
            "a shared sync touch keeps every watch row under --updated-since"
        );

        let watch_garbage = load_watch_positions(
            &conn,
            WatchListArgs {
                created_since: Some("whenever".to_string()),
                ..watch_args()
            },
        );
        assert!(watch_garbage
            .unwrap_err()
            .to_string()
            .contains("Invalid --created-since"));
    }

    #[test]
    fn fields_expose_posting_date_and_last_check_status_without_changing_compact() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let company_id = create_id();
        let job_id = create_id();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES (?1, 'Acme', ?2, ?2)",
            params![company_id, now_iso()],
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO jobs (id, company_id, title, url, canonical_url, status,
                posting_state, last_checked_at, last_check_result, source,
                is_new_from_watch, missing_from_sync_count, is_favorite, created_at, updated_at)
               VALUES (?1, ?2, 'Role', 'https://example.com/jobs/role',
               'https://example.com/jobs/role', 'wishlist', 'active',
               '2026-11-03T00:00:00Z', 'inactive: posting returned HTTP 404', 'manual',
               0, 0, 0, '2026-11-02T15:04:05Z', '2026-11-03T00:00:00Z')"#,
            params![job_id, company_id],
        )
        .unwrap();

        let projection = crate::cli::read::ReadProjection::new(
            &[
                "postingDate".to_string(),
                "lastCheckStatus".to_string(),
                "lastCheckResult".to_string(),
                "postingState".to_string(),
                "lastCheckedAt".to_string(),
            ],
            false,
        )
        .unwrap();
        let listed = projection
            .list(
                &conn,
                &JobFilters {
                    is_archived: Some(false),
                    ..JobFilters::default()
                },
            )
            .unwrap();
        let row = &listed.as_array().unwrap()[0];
        assert_eq!(row["postingDate"], "2026-11-02T15:04:05Z");
        assert_eq!(row["lastCheckStatus"], "inactive");
        assert_eq!(
            row["lastCheckResult"],
            "inactive: posting returned HTTP 404"
        );
        assert_eq!(row["postingState"], "active");
        assert_eq!(row["lastCheckedAt"], "2026-11-03T00:00:00Z");

        let detail = projection.detail(&conn, &job_id).unwrap();
        assert_eq!(detail["postingDate"], row["postingDate"]);
        assert_eq!(detail["lastCheckStatus"], "inactive");

        let alias = crate::cli::read::ReadProjection::new(
            &["posting_date".to_string(), "last_check_status".to_string()],
            false,
        )
        .unwrap();
        let aliased = alias.detail(&conn, &job_id).unwrap();
        assert_eq!(aliased["postingDate"], "2026-11-02T15:04:05Z");
        assert_eq!(aliased["lastCheckStatus"], "inactive");

        let compact = crate::cli::read::ReadProjection::new(&[], false).unwrap();
        let compact_row = &compact
            .list(
                &conn,
                &JobFilters {
                    is_archived: Some(false),
                    ..JobFilters::default()
                },
            )
            .unwrap()
            .as_array()
            .unwrap()[0]
            .clone();
        assert!(compact_row.get("postingDate").is_none());
        assert!(compact_row.get("lastCheckStatus").is_none());
        assert!(compact_row.get("lastCheckResult").is_none());
        assert!(compact_row.get("notes").is_none());
    }

    #[test]
    fn list_and_watch_search_cover_location_careers_url_and_job_history() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let company_id = create_id();
        let job_id = create_id();
        let timestamp = now_iso();

        conn.execute(
            "INSERT INTO companies (id, name, careers_url, created_at, updated_at) VALUES (?1, 'Acme', 'https://careers.acme.example/jobs', ?2, ?2)",
            params![company_id, timestamp],
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO jobs (
                id, company_id, title, url, canonical_url, status, posting_state, source,
                description, location, is_new_from_watch, watch_disposition,
                missing_from_sync_count, is_favorite, created_at, updated_at
            ) VALUES (
                ?1, ?2, 'Platform Engineer', 'https://example.com/jobs/1',
                'https://example.com/jobs/1', 'wishlist', 'active', 'greenhouse',
                'Build distributed systems', 'Remote - North America', 1, 'new', 0, 0, ?3, ?3
            )"#,
            params![job_id, company_id, timestamp],
        )
        .unwrap();
        for event_id in [create_id(), create_id()] {
            conn.execute(
                "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES (?1, ?2, 'note_added', 'Recruiter mentioned special historical milestone', ?3)",
                params![event_id, job_id, timestamp],
            )
            .unwrap();
        }

        for search_term in ["North America", "careers.acme", "historical milestone"] {
            let tracked = crate::jobs::service::list_jobs(
                &conn,
                crate::jobs::service::JobFilters {
                    search: Some(search_term.to_string()),
                    new_from_watch: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(tracked.len(), 1, "tracked search term: {search_term}");
            assert_eq!(tracked[0].job.id, job_id);

            let watched = load_watch_positions(
                &conn,
                WatchListArgs {
                    new_only: true,
                    dismissed: false,
                    all: false,
                    provider: Some("greenhouse".to_string()),
                    company: Some("Acme".to_string()),
                    search: Some(search_term.to_string()),
                    limit: Some(1),
                    updated_since: None,
                    created_since: None,
                    full: false,
                    projection: crate::cli::args::ProjectionArgs {
                        fields: Vec::new(),
                        compact: false,
                    },
                },
            )
            .unwrap();
            assert_eq!(watched.len(), 1, "watch search term: {search_term}");
            assert_eq!(watched[0].job.id, job_id);
        }

        let empty = load_watch_positions(
            &conn,
            WatchListArgs {
                new_only: true,
                dismissed: false,
                all: false,
                provider: None,
                company: None,
                search: Some("no matching posting".to_string()),
                limit: None,
                updated_since: None,
                created_since: None,
                full: false,
                projection: crate::cli::args::ProjectionArgs {
                    fields: Vec::new(),
                    compact: false,
                },
            },
        )
        .unwrap();
        assert!(empty.is_empty());
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "test pipe",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn backfill_conflict_marker_waits_for_successful_stderr_write() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO company_stability_backfill_conflicts
             (company_id, company_name, values_json, reported, created_at)
             VALUES ('conflict-id', 'Acme', '[1,5]', 0, ?1)",
            [crate::util::now_iso()],
        )
        .unwrap();

        let error = report_unreported_backfill_conflicts_to(&conn, &mut FailingWriter).unwrap_err();
        assert!(error.to_string().contains("test pipe"));
        let reported: i64 = conn
            .query_row(
                "SELECT reported FROM company_stability_backfill_conflicts WHERE company_id = 'conflict-id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reported, 0);
    }

    #[tokio::test]
    async fn add_resolves_metadata_once_and_preserves_manual_and_fallback_titles() {
        for manual in [None, Some("Manual title"), Some(" ")] {
            let calls = Cell::new(0);
            let (metadata, title) =
                resolve_add_metadata_with("https://example.test/jobs/engineer", manual, || async {
                    calls.set(calls.get() + 1);
                    Ok(crate::jobs::metadata::JobMetadata {
                        title: Some("Extracted title".into()),
                        company_name: Some("Acme".into()),
                        description: Some("Description".into()),
                        ..Default::default()
                    })
                })
                .await;
            assert_eq!(calls.get(), 1);
            assert_eq!(
                title,
                manual
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Extracted title")
            );
            let metadata = metadata.unwrap();
            assert_eq!(metadata.company_name.as_deref(), Some("Acme"));
            assert_eq!(metadata.description.as_deref(), Some("Description"));
        }
        let (metadata, title) = resolve_add_metadata_with(
            "https://example.test/jobs/platform-engineer",
            None,
            || async { Err(AppError::from("injected fetch failure")) },
        )
        .await;
        assert!(metadata.is_none());
        assert_eq!(
            title,
            crate::util::guess_title_from_url("https://example.test/jobs/platform-engineer")
        );
    }

    fn bare_add_args(url: &str) -> AddArgs {
        AddArgs {
            url: Some(url.to_string()),
            title: Some("Staff Engineer".to_string()),
            company: Some("Acme Corp".to_string()),
            status: "wishlist".to_string(),
            applied_at: None,
            notes: None,
            description: Some("Build the pipeline".to_string()),
            location: Some("Remote".to_string()),
            favorite: false,
            appeal: None,
            application_ease: None,
            salary_min: None,
            salary_max: None,
            file: None,
            dry_run: false,
            continue_on_error: false,
            no_backup: false,
            skip_scrape: false,
        }
    }

    fn add_fixture() -> (tempfile::TempDir, DataPaths, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(dir.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        migrate(&conn).unwrap();
        reset_csv_sync_count();
        (dir, paths, conn)
    }

    fn job_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .unwrap()
    }

    fn company_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM companies", [], |row| row.get(0))
            .unwrap()
    }

    fn csv_cell(paths: &DataPaths, header: &str) -> String {
        let csv = std::fs::read_to_string(&paths.jobs_csv_path).unwrap();
        let parsed = crate::jobs::csv::parse_csv(&csv);
        let index = parsed[0]
            .iter()
            .position(|name| name == header)
            .unwrap_or_else(|| panic!("missing CSV column {header}"));
        parsed[1][index].clone()
    }

    #[tokio::test]
    async fn single_add_without_new_flags_keeps_output_and_takes_no_backup() {
        let (_dir, paths, mut conn) = add_fixture();

        let mut missing = bare_add_args("https://example.com/jobs/missing");
        missing.url = None;
        assert_eq!(
            handle_add(&mut conn, &paths, missing, true, true)
                .await
                .unwrap_err()
                .to_string(),
            "URL cannot be empty"
        );
        let mut blank = bare_add_args("https://example.com/jobs/blank");
        blank.url = Some("   ".to_string());
        assert_eq!(
            handle_add(&mut conn, &paths, blank, true, true)
                .await
                .unwrap_err()
                .to_string(),
            "URL cannot be empty"
        );
        let mut batched = bare_add_args("https://example.com/jobs/batched");
        batched.file = Some(std::path::PathBuf::from("keepers.jsonl"));
        assert_eq!(
            handle_add(&mut conn, &paths, batched, true, true)
                .await
                .unwrap_err()
                .to_string(),
            "jt add --file must be planned before the single-URL path"
        );
        assert_eq!(job_count(&conn), 0);
        assert_eq!(csv_sync_count(), 0);

        let url = "https://example.com/jobs/plain-json";
        handle_add(&mut conn, &paths, bare_add_args(url), true, true)
            .await
            .unwrap();
        let output = take_add_json().expect("json add output");
        let keys: Vec<_> = output.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["job".to_string(), "company".to_string()]);
        assert_eq!(output["job"]["title"], "Staff Engineer");
        assert_eq!(output["job"]["status"], "wishlist");
        assert_eq!(output["job"]["url"], url);
        assert!(output["job"]["appeal"].is_null());
        assert!(output["job"]["applicationEase"].is_null());
        assert!(output["job"]["salaryMin"].is_null());
        assert!(output["job"]["salaryMax"].is_null());
        assert_eq!(output["job"]["isFavorite"], false);
        assert_eq!(output["company"]["name"], "Acme Corp");
        assert!(take_add_human().is_none());

        let stored = get_job_by_id(&conn, output["job"]["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(stored.appeal, None);
        assert_eq!(stored.application_ease, None);
        assert_eq!(stored.salary_min, None);
        assert_eq!(stored.salary_max, None);
        assert!(!stored.is_favorite);
        assert_eq!(stored.created_at, stored.updated_at);
        assert_eq!(csv_cell(&paths, "appeal"), "");
        assert_eq!(csv_cell(&paths, "application_ease"), "");

        let human_url = "https://example.com/jobs/plain-human";
        handle_add(&mut conn, &paths, bare_add_args(human_url), false, false)
            .await
            .unwrap();
        let human_id = resolve_target_job_id(&conn, human_url).unwrap();
        let expected = format!(
            "✓ Added job: Staff Engineer — Acme Corp\n  ID:     {human_id}\n  Status: wishlist\n  URL:    {human_url}"
        );
        assert_eq!(take_add_human().as_deref(), Some(expected.as_str()));
        assert!(take_add_json().is_none());
        assert_eq!(csv_sync_count(), 2);
        assert!(!paths.data_dir.join("backups").exists());
        assert!(conn.is_autocommit());
        assert_eq!(job_count(&conn), 2);
    }

    #[tokio::test]
    async fn single_add_with_scores_stores_appeal_ease_and_salary() {
        let (_dir, paths, mut conn) = add_fixture();
        let url = "https://example.com/jobs/scored";
        let mut args = bare_add_args(url);
        args.appeal = Some(4);
        args.application_ease = Some(3);
        args.salary_min = Some(150_000);
        args.salary_max = Some(190_000);

        handle_add(&mut conn, &paths, args, true, true)
            .await
            .unwrap();

        let output = take_add_json().expect("scored json");
        assert_eq!(
            output
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            ["job".to_string(), "company".to_string()]
        );
        assert_eq!(output["job"]["appeal"], 4);
        assert_eq!(output["job"]["applicationEase"], 3);
        assert_eq!(output["job"]["salaryMin"], 150_000);
        assert_eq!(output["job"]["salaryMax"], 190_000);
        assert_eq!(output["job"]["isFavorite"], false);
        assert_eq!(output["company"]["name"], "Acme Corp");

        let stored = get_job_by_id(&conn, output["job"]["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(stored.appeal, Some(4));
        assert_eq!(stored.application_ease, Some(3));
        assert_eq!(stored.salary_min, Some(150_000));
        assert_eq!(stored.salary_max, Some(190_000));
        assert!(!stored.is_favorite);
        let favorited: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM job_events WHERE job_id = ?1 AND type = 'favorited'",
                [&stored.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(favorited, 0);
        assert_eq!(csv_cell(&paths, "appeal"), "4");
        assert_eq!(csv_cell(&paths, "application_ease"), "3");
        assert_eq!(csv_sync_count(), 1);
        assert!(!paths.data_dir.join("backups").exists());
        assert!(conn.is_autocommit());
    }

    #[tokio::test]
    async fn single_add_inverted_salary_leaves_no_job() {
        let (_dir, paths, mut conn) = add_fixture();
        let mut args = bare_add_args("https://example.com/jobs/inverted-salary");
        args.salary_min = Some(190_000);
        args.salary_max = Some(150_000);
        args.appeal = Some(5);

        let error = handle_add(&mut conn, &paths, args, true, true)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), SALARY_BOUNDS_MESSAGE);
        assert_eq!(job_count(&conn), 0);
        assert_eq!(company_count(&conn), 0);
        assert_eq!(csv_sync_count(), 0);
        assert!(take_add_json().is_none());
        assert!(!paths.data_dir.join("backups").exists());
        assert!(conn.is_autocommit());
        assert!(!paths.jobs_csv_path.exists());
    }

    #[tokio::test]
    async fn single_add_score_update_failure_rolls_back_the_job() {
        let (_dir, paths, mut conn) = add_fixture();
        let mut args = bare_add_args("https://example.com/jobs/bad-appeal");
        // Bypass clap's 1..=5 parser. update_job rejects this and the outer
        // savepoint must remove the job create already performed.
        args.appeal = Some(9);

        let error = handle_add(&mut conn, &paths, args, true, true)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), crate::models::APPEAL_RANGE_MESSAGE);
        assert_eq!(job_count(&conn), 0);
        assert_eq!(company_count(&conn), 0);
        assert_eq!(csv_sync_count(), 0);
        assert!(take_add_json().is_none());
        assert!(!paths.data_dir.join("backups").exists());
        assert!(conn.is_autocommit());
    }

    #[tokio::test]
    async fn single_add_duplicate_url_still_errors() {
        let (_dir, paths, mut conn) = add_fixture();
        let url = "https://example.com/jobs/duplicate";
        handle_add(&mut conn, &paths, bare_add_args(url), true, true)
            .await
            .unwrap();
        let original = get_job_by_id(&conn, &resolve_target_job_id(&conn, url).unwrap())
            .unwrap()
            .unwrap();
        reset_csv_sync_count();

        let duplicate = handle_add(&mut conn, &paths, bare_add_args(url), true, true)
            .await
            .unwrap_err();
        assert_eq!(
            duplicate.to_string(),
            "A job with this URL is already tracked"
        );

        let mut scored = bare_add_args(url);
        scored.appeal = Some(2);
        scored.salary_min = Some(10);
        let scored_duplicate = handle_add(&mut conn, &paths, scored, true, true)
            .await
            .unwrap_err();
        assert_eq!(
            scored_duplicate.to_string(),
            "A job with this URL is already tracked"
        );

        assert_eq!(job_count(&conn), 1);
        let stored = get_job_by_id(&conn, &original.id).unwrap().unwrap();
        assert_eq!(stored.appeal, None);
        assert_eq!(stored.salary_min, None);
        assert_eq!(stored.updated_at, original.updated_at);
        assert_eq!(csv_sync_count(), 0);
        assert!(take_add_json().is_none());
        assert!(!paths.data_dir.join("backups").exists());
        assert!(conn.is_autocommit());
    }

    fn scan_args(limit: Option<usize>) -> WatchListArgs {
        WatchListArgs {
            new_only: false,
            dismissed: false,
            all: true,
            provider: None,
            company: None,
            search: None,
            limit,
            updated_since: None,
            created_since: None,
            full: false,
            projection: crate::cli::args::ProjectionArgs {
                fields: vec![],
                compact: false,
            },
        }
    }

    #[test]
    fn watch_scan_matches_exhaustive_filtering_and_stops_after_enough_matches() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute("INSERT INTO companies(id,name,created_at,updated_at) VALUES ('scan','Scan','2020','2020')", []).unwrap();
        for i in 0..250 {
            let id = format!("scan-{i:03}");
            let url = format!("https://example.test/{i}");
            conn.execute("INSERT INTO jobs(id,company_id,title,url,canonical_url,status,posting_state,source,location,is_new_from_watch,created_at,updated_at)
                VALUES(?1,'scan',?2,?3,?3,'wishlist','active','greenhouse','Remote',1,'2020','2020')",
                params![id, if i % 100 == 1 { "Keep engineer" } else { "Other engineer" }, url]).unwrap();
        }
        WATCH_CANDIDATES.with(|n| n.set(0));
        assert_eq!(
            load_watch_positions(&conn, scan_args(Some(1)))
                .unwrap()
                .len(),
            1
        );
        WATCH_CANDIDATES.with(|n| assert!(n.get() <= 100));
        let mut criteria = crate::filtering::model::FilterCriteria::match_all();
        criteria.title.include = vec!["Keep".into()];
        crate::filtering::resolver::set_global_criteria(&conn, &criteria).unwrap();
        // Independent exhaustive oracle, including criteria excluded candidates.
        let mut stmt = conn.prepare(&format!("SELECT {}, c.name FROM jobs j JOIN companies c ON j.company_id=c.id ORDER BY j.updated_at DESC,j.id DESC", job_cols(Some("j")))).unwrap();
        let mut expected = stmt
            .query_map([], |row| {
                Ok(JobListItem {
                    job: map_job(row)?,
                    company_name: row.get(JOB_COL_COUNT)?,
                })
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        crate::jobs::service::retain_watch_positions_matching_criteria(&conn, &mut expected)
            .unwrap();
        assert_eq!(expected.len(), 3);
        for limit in [Some(0), Some(1), Some(2), Some(100), None] {
            WATCH_CANDIDATES.with(|n| n.set(0));
            let actual = load_watch_positions(&conn, scan_args(limit)).unwrap();
            let expected_ids: Vec<_> = expected
                .iter()
                .take(limit.unwrap_or(usize::MAX))
                .map(|j| &j.job.id)
                .collect();
            assert_eq!(
                actual.iter().map(|j| &j.job.id).collect::<Vec<_>>(),
                expected_ids
            );
            if limit == Some(0) {
                WATCH_CANDIDATES.with(|n| assert_eq!(n.get(), 0));
            }
            let projection = super::super::read::ReadProjection::new(&[], true).unwrap();
            let projected = scan_watch_rows(&conn, &scan_args(limit), &projection.sql(), |row| {
                projection.map(row)
            })
            .unwrap();
            assert_eq!(
                serde_json::Value::Array(projected),
                crate::cli::project::project_list(&actual, &[], true, true).unwrap()
            );
        }
        let mut none = scan_args(None);
        none.updated_since = Some("2099-01-01".into());
        assert!(load_watch_positions(&conn, none).unwrap().is_empty());
        let mut invalid = scan_args(Some(0));
        invalid.updated_since = Some("bad-date".into());
        assert!(load_watch_positions(&conn, invalid).is_err());
    }
}
