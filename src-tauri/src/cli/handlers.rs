use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::json;
use std::io::{Read, Seek, SeekFrom, Write};

use crate::cli::args::{
    AddArgs, DeleteArgs, DescriptionArgs, ExistsArgs, GetArgs, ListArgs, NoteArgs, UpdateArgs,
    WatchCommands, WatchListArgs,
};
use crate::cli::importer::{apply_import, format_summary, plan_import, ValidatedScoreFile};
use crate::cli::output::{
    format_job_detail, format_jobs_table, format_stats, format_watch_positions, print_json,
    print_raw_json, print_raw_json_minified,
};
use crate::db::paths::DataPaths;
use crate::error::{map_sqlite, AppError, AppResult};
use crate::jobs::csv::export_jobs_csv;
use crate::jobs::csv_config::active_csv_path;
use crate::jobs::metadata::resolve_job_metadata;
use crate::jobs::service::{
    add_job_event, archive_job, create_job_from_url_with_careers, date_column, date_from_boundary,
    date_to_boundary, delete_jobs, dismiss_watch_job, get_job_by_id, get_job_detail,
    get_pipeline_counts, get_weekly_activity, job_cols, list_jobs, map_job,
    parse_updated_since_bound, partition_statuses, reset_dismissed_watch_job,
    resolve_title_from_url, retain_watch_positions_matching_criteria, save_open_watch_job,
    set_job_favorite, unarchive_job, update_job, validate_date_range, JobFilters, UpdateJobInput,
    JOB_COL_COUNT,
};
use crate::models::{is_job_status, JobListItem};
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

fn sync_csv_after_mutation(conn: &Connection, paths: &DataPaths) {
    if let Ok(csv_path) = active_csv_path(conn, &paths.jobs_csv_path) {
        if let Err(e) = export_jobs_csv(conn, &csv_path, None) {
            log::warn!("CSV export after CLI mutation failed: {e}");
        }
    }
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
            "score_import_failed",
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
        date_from: args.date_from,
        date_to: args.date_to,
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
        limit: args.limit,
    };

    let mut jobs = list_jobs(conn, filters)?;
    if let Some(limit) = args.limit {
        jobs.truncate(limit);
    }

    if json {
        // Projection applies to --json only. With neither --compact nor
        // --fields, keep today's full nested JobListItem payload (Req 2.7).
        if args.projection.compact || !args.projection.fields.is_empty() {
            let projected = crate::cli::project::project_list(
                &jobs,
                &args.projection.fields,
                args.projection.compact,
                false,
            )?;
            print_raw_json_minified(&projected);
        } else {
            print_json(&jobs);
        }
    } else {
        // Table output is unchanged; --fields / --compact are ignored here
        // (documented in --help as applying to --json only).
        format_jobs_table(&jobs);
    }
    Ok(())
}

pub fn handle_get(conn: &Connection, args: GetArgs, json: bool) -> AppResult<()> {
    let job_id = resolve_target_job_id(conn, &args.target)?;
    let detail = get_job_detail(conn, &job_id)?
        .ok_or_else(|| AppError::from(format!("Job with ID {job_id} not found")))?;

    if json {
        // Projection applies to --json only. With neither flag, keep today's
        // full nested JobDetail payload (events / attached included).
        if args.projection.compact || !args.projection.fields.is_empty() {
            let projected = crate::cli::project::project_detail(
                &detail,
                &args.projection.fields,
                args.projection.compact,
            )?;
            print_raw_json_minified(&projected);
        } else {
            print_json(&detail);
        }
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
    let url = args.url.trim();
    if url.is_empty() {
        return Err(AppError::from("URL cannot be empty"));
    }

    // Resolve metadata via scraper
    let (resolved_title, resolved_company, resolved_description, resolved_location) = {
        let meta = resolve_job_metadata(url).await.ok();
        let title = if let Some(t) = args.title.filter(|s| !s.trim().is_empty()) {
            t
        } else {
            resolve_title_from_url(url, None).await
        };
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

    let (mut job, company) = create_job_from_url_with_careers(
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
    )?;

    if args.favorite {
        let _ = set_job_favorite(conn, &job.id, true);
        job.is_favorite = true;
    }

    sync_csv_after_mutation(conn, paths);

    if json {
        let out = json!({
            "job": job,
            "company": company
        });
        print_raw_json(&out);
    } else if !quiet {
        println!("✓ Added job: {} — {}", job.title, company.name);
        println!("  ID:     {}", job.id);
        println!("  Status: {}", job.status);
        println!("  URL:    {}", job.url);
    }
    Ok(())
}

pub fn handle_update(
    conn: &Connection,
    paths: &DataPaths,
    args: UpdateArgs,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    let job_id = resolve_target_job_id(conn, &args.target)?;

    if args.archive {
        let detail = archive_job(conn, &job_id)?;
        sync_csv_after_mutation(conn, paths);
        if json {
            print_json(&detail);
        } else if !quiet {
            println!("✓ Archived job: {}", detail.job.title);
        }
        return Ok(());
    }

    if args.unarchive {
        let detail = unarchive_job(conn, &job_id, None)?;
        sync_csv_after_mutation(conn, paths);
        if json {
            print_json(&detail);
        } else if !quiet {
            println!("✓ Unarchived job: {}", detail.job.title);
        }
        return Ok(());
    }

    let applied_date = match args.applied_at.as_deref() {
        Some("today") | Some("now") => {
            Some(Some(chrono::Local::now().format("%Y-%m-%d").to_string()))
        }
        Some(d) if !d.trim().is_empty() => Some(Some(d.trim().to_string())),
        _ => None,
    };

    if let Some(st) = &args.status {
        if !is_job_status(st) {
            return Err(AppError::from(format!(
                "Invalid status '{st}'. Valid statuses: wishlist, applied, interviewing, offer, rejected, withdrawn, closed"
            )));
        }
    }

    let existing = get_job_by_id(conn, &job_id)?.ok_or_else(|| AppError::from("Job not found"))?;

    let notes = if let Some(n) = args.notes {
        Some(Some(n))
    } else if let Some(app) = args.append_note {
        let existing_notes = existing.notes.unwrap_or_default();
        let combined = if existing_notes.trim().is_empty() {
            app
        } else {
            format!("{}\n{}", existing_notes, app)
        };
        Some(Some(combined))
    } else {
        None
    };

    let description = if args.clear_description {
        Some(None)
    } else {
        args.description.map(Some)
    };

    let location = args.location.map(Some);

    let input = UpdateJobInput {
        title: args.title,
        company_name: args.company,
        status: args.status,
        applied_at: applied_date,
        notes,
        description,
        location,
        url: None,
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
            args.company_stability_rationale.map(Some)
        },
        employment_stability_rationale: if args.clear_employment_stability_rationale {
            Some(None)
        } else {
            args.employment_stability_rationale.map(Some)
        },
        salary_min: None,
        salary_max: None,
        ..UpdateJobInput::default()
    };

    let updated = update_job(conn, &job_id, input)?;
    sync_csv_after_mutation(conn, paths);

    if json {
        print_json(&updated);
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

    sync_csv_after_mutation(conn, paths);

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

    sync_csv_after_mutation(conn, paths);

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
        sync_csv_after_mutation(conn, paths);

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

    sync_csv_after_mutation(conn, paths);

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
    let mut sql = format!(
        "SELECT {}, c.name
         FROM jobs j INNER JOIN companies c ON j.company_id = c.id
         WHERE j.posting_state = 'active'
           AND j.source IN ('greenhouse', 'lever', 'ashby')",
        job_cols(Some("j"))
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

    sql.push_str(" ORDER BY j.updated_at DESC");

    let mut stmt = conn.prepare(&sql).map_err(map_sqlite)?;
    let params_ref: Vec<&dyn rusqlite::types::ToSql> = values.iter().map(|v| v.as_ref()).collect();
    let rows = stmt.query_map(params_ref.as_slice(), |row| {
        Ok(JobListItem {
            job: map_job(row)?,
            company_name: row.get(JOB_COL_COUNT)?,
        })
    })?;

    let mut positions = rows.collect::<Result<Vec<_>, _>>()?;

    // Apply the same criteria filter as the desktop watch listing, then apply
    // the caller's limit so truncation happens post-filter (Req 8.3).
    retain_watch_positions_matching_criteria(conn, &mut positions)?;

    if let Some(limit) = args.limit {
        positions.truncate(limit);
    }

    Ok(positions)
}

fn handle_watch_list(conn: &Connection, args: WatchListArgs, json: bool) -> AppResult<()> {
    let full = args.full;
    let fields = args.projection.fields.clone();
    let compact_flag = args.projection.compact;
    let positions = load_watch_positions(conn, args)?;

    if json {
        if full {
            // --full restores today's nested JobListItem payload (Req 4.2).
            print_json(&positions);
        } else if !fields.is_empty() {
            // Explicit --fields projection wins (Req 1.8, 4.2).
            let projected = crate::cli::project::project_list(&positions, &fields, false, true)?;
            print_raw_json_minified(&projected);
        } else {
            // Default JSON for watches is compact, with watchDisposition/source
            // appended to the preset (Req 4.1). --compact is also accepted and
            // produces the same payload.
            let _ = compact_flag;
            let projected = crate::cli::project::project_list(&positions, &[], true, true)?;
            print_raw_json_minified(&projected);
        }
    } else {
        format_watch_positions(&positions);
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
            sync_csv_after_mutation(conn, paths);
            if json {
                print_json(&saved);
            } else if !quiet {
                println!("✓ Saved watch position to tracked jobs: {}", saved.title);
            }
        }
        Some(WatchCommands::Dismiss(args)) => {
            let job_id = resolve_target_job_id(conn, &args.target)?;
            let dismissed = dismiss_watch_job(conn, &job_id)?;
            sync_csv_after_mutation(conn, paths);
            if json {
                print_json(&dismissed);
            } else if !quiet {
                println!("✓ Dismissed watch position: {}", dismissed.title);
            }
        }
        Some(WatchCommands::Reset(args)) => {
            let job_id = resolve_target_job_id(conn, &args.target)?;
            let reset = reset_dismissed_watch_job(conn, &job_id)?;
            sync_csv_after_mutation(conn, paths);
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
}
