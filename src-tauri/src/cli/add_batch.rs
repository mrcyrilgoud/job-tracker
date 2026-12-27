//! `jt add --file`: JSONL parsing and pre-write planning.
//! `jt add --file`: JSONL parsing, pre-write planning, and the batch insert.
//!
//! Parsing is per-row and does not stop on a bad line. Planning resolves
//! canonical URLs, existing jobs (including watch rows), and in-file
//! duplicates, then metadata for rows that would be inserted. Planning
//! finishes before `BEGIN IMMEDIATE`. A committing batch takes at most one
//! pre-write backup and refreshes the CSV once.

use std::collections::HashMap;
use std::future::Future;

use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{Map, Value};

use super::apply::{parse_salary_amount, parse_score, FieldUpdate};
use super::output::print_json;
use crate::db::paths::DataPaths;
use crate::error::{map_sqlite, AppError, AppResult};
use crate::jobs::metadata::JobMetadata;
use crate::jobs::service::{
    create_job_from_url_with_careers, set_job_favorite, title_from_metadata, update_job,
    UpdateJobInput, SALARY_BOUNDS_MESSAGE,
};
use crate::models::{
    checked_appeal, checked_application_ease, is_job_status, APPEAL_RANGE_MESSAGE,
    APPLICATION_EASE_RANGE_MESSAGE,
};
use crate::util::{guess_title_from_url, normalize_canonical_url};

/// One JSON object from an add file.
///
/// A successful parse has already applied Single_Add defaults: `status` is the
/// effective status (`wishlist` when omitted, promoted to `applied` when a
/// non-empty applied date is set on wishlist), and `applied_at` is the
/// resolved calendar value (`today` / `now` become the local day). `favorite`
/// stays `None` when the key is omitted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AddRow {
    pub url: String,
    pub title: Option<String>,
    pub company: Option<String>,
    pub status: Option<String>,
    pub applied_at: Option<String>,
    pub notes: Option<String>,
    pub description: Option<String>,
    pub location: Option<String>,
    pub appeal: Option<i64>,
    pub application_ease: Option<i64>,
    pub salary_min: Option<i64>,
    pub salary_max: Option<i64>,
    pub favorite: Option<bool>,
}

/// One non-blank JSONL line. `line` is the 1-based Source_Line; blank lines
/// still advance it and are omitted from the vec.
#[derive(Debug)]
pub struct AddJsonlLine {
    pub line: usize,
    pub result: AppResult<AddRow>,
}

/// Parse one JSONL line.
///
/// Blank and whitespace-only lines are skipped (`Ok(None)`). A non-object, a
/// JSON syntax error, an unknown key, a `delete` key, duplicate aliases, a
/// wrong type, JSON `null` on a score, salary, or favorite, an invalid status,
/// or a salary value `jt apply` would reject is `Err`.
pub fn parse_add_line(line: &str) -> AppResult<Option<AddRow>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|err| AppError::from(format!("Invalid JSON: {err}")))?;
    let Some(object) = value.as_object() else {
        return Err(AppError::from("Each JSONL row must be a JSON object"));
    };
    parse_add_object(object).map(Some)
}

/// Parse a whole JSONL document. Blank lines are omitted. A bad line does not
/// discard later lines; each entry carries its 1-based Source_Line.
pub fn parse_add_jsonl(text: &str) -> Vec<AddJsonlLine> {
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| match parse_add_line(line) {
            Ok(None) => None,
            Ok(Some(row)) => Some(AddJsonlLine {
                line: index + 1,
                result: Ok(row),
            }),
            Err(err) => Some(AddJsonlLine {
                line: index + 1,
                result: Err(err),
            }),
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Url,
    Title,
    Company,
    Status,
    AppliedAt,
    Notes,
    Description,
    Location,
    Appeal,
    ApplicationEase,
    SalaryMin,
    SalaryMax,
    Favorite,
}

fn lookup_key(raw: &str) -> Option<Key> {
    Some(match raw {
        "url" => Key::Url,
        "title" => Key::Title,
        "company" | "companyName" | "company_name" => Key::Company,
        "status" => Key::Status,
        "appliedAt" | "applied_at" => Key::AppliedAt,
        "notes" => Key::Notes,
        "description" => Key::Description,
        "location" => Key::Location,
        "appeal" => Key::Appeal,
        "applicationEase" | "application_ease" => Key::ApplicationEase,
        "salaryMin" | "salary_min" => Key::SalaryMin,
        "salaryMax" | "salary_max" => Key::SalaryMax,
        "favorite" => Key::Favorite,
        _ => return None,
    })
}

fn is_delete_key(raw: &str) -> bool {
    let folded = raw.replace(['-', '_'], "").to_ascii_lowercase();
    matches!(folded.as_str(), "delete" | "harddelete")
}

#[derive(Default)]
struct Draft {
    url: Option<String>,
    title: Option<String>,
    company: Option<String>,
    status: Option<String>,
    applied_at: Option<String>,
    notes: Option<String>,
    description: Option<String>,
    location: Option<String>,
    appeal: Option<i64>,
    application_ease: Option<i64>,
    salary_min: Option<i64>,
    salary_max: Option<i64>,
    favorite: Option<bool>,
}

fn parse_add_object(object: &Map<String, Value>) -> AppResult<AddRow> {
    let mut draft = Draft::default();
    let mut seen: Vec<(Key, String)> = Vec::new();
    for (raw_key, value) in object {
        if is_delete_key(raw_key) {
            return Err(AppError::from(format!(
                "jt add cannot delete jobs (rejected field '{raw_key}'). Permanent deletion is only `jt delete <id> --yes`"
            )));
        }
        let Some(key) = lookup_key(raw_key) else {
            return Err(AppError::from(format!("Unknown field '{raw_key}'")));
        };
        if let Some((_, first)) = seen.iter().find(|(seen_key, _)| *seen_key == key) {
            return Err(AppError::from(format!(
                "Conflicting fields '{first}' and '{raw_key}'"
            )));
        }
        seen.push((key, raw_key.clone()));
        assign_field(&mut draft, key, raw_key, value)?;
    }

    let Some(url) = draft.url else {
        return Err(AppError::from("url is required"));
    };
    let (status, applied_at) = resolve_status_and_applied_at(draft.status, draft.applied_at)?;
    if let (Some(minimum), Some(maximum)) = (draft.salary_min, draft.salary_max) {
        if minimum > maximum {
            return Err(AppError::from(SALARY_BOUNDS_MESSAGE));
        }
    }

    Ok(AddRow {
        url,
        title: draft.title,
        company: draft.company,
        status: Some(status),
        applied_at,
        notes: draft.notes,
        description: draft.description,
        location: draft.location,
        appeal: draft.appeal,
        application_ease: draft.application_ease,
        salary_min: draft.salary_min,
        salary_max: draft.salary_max,
        favorite: draft.favorite,
    })
}

fn assign_field(draft: &mut Draft, key: Key, raw_key: &str, value: &Value) -> AppResult<()> {
    match key {
        Key::Url => draft.url = Some(parse_required_string(raw_key, value)?),
        Key::Title => draft.title = Some(parse_plain_string(raw_key, value)?),
        Key::Company => draft.company = Some(parse_plain_string(raw_key, value)?),
        Key::Status => draft.status = Some(parse_plain_string(raw_key, value)?),
        Key::AppliedAt => draft.applied_at = Some(parse_plain_string(raw_key, value)?),
        Key::Notes => draft.notes = Some(parse_plain_string(raw_key, value)?),
        Key::Description => draft.description = Some(parse_plain_string(raw_key, value)?),
        Key::Location => draft.location = Some(parse_plain_string(raw_key, value)?),
        Key::Appeal => {
            draft.appeal = Some(parse_add_score(
                raw_key,
                value,
                APPEAL_RANGE_MESSAGE,
                checked_appeal,
            )?);
        }
        Key::ApplicationEase => {
            draft.application_ease = Some(parse_add_score(
                raw_key,
                value,
                APPLICATION_EASE_RANGE_MESSAGE,
                checked_application_ease,
            )?);
        }
        Key::SalaryMin => draft.salary_min = Some(parse_add_salary(raw_key, value)?),
        Key::SalaryMax => draft.salary_max = Some(parse_add_salary(raw_key, value)?),
        Key::Favorite => draft.favorite = Some(parse_favorite(value)?),
    }
    Ok(())
}

fn parse_required_string(key: &str, value: &Value) -> AppResult<String> {
    let text = parse_plain_string(key, value)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        Err(AppError::from(format!("{key} cannot be empty")))
    } else {
        Ok(trimmed.to_string())
    }
}

fn parse_plain_string(key: &str, value: &Value) -> AppResult<String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Null => Err(AppError::from(format!("{key} cannot be null"))),
        _ => Err(AppError::from(format!("{key} must be a string"))),
    }
}

/// JSON `null` is a row error. `jt apply` uses null to clear; add has nothing
/// to clear, so a null score never becomes an omitted value.
fn parse_add_score(
    key: &str,
    value: &Value,
    message: &'static str,
    check: fn(i64) -> Result<i64, &'static str>,
) -> AppResult<i64> {
    if value.is_null() {
        return Err(AppError::from(format!("{key} cannot be null")));
    }
    match parse_score(value, message, check)? {
        FieldUpdate::Set(score) => Ok(score),
        FieldUpdate::Clear | FieldUpdate::Omitted => {
            Err(AppError::from(format!("{key} cannot be null")))
        }
    }
}

/// Same numeric grammar as `parse_salary_amount`, except JSON `null` is a row
/// error instead of a clear.
fn parse_add_salary(key: &str, value: &Value) -> AppResult<i64> {
    if value.is_null() {
        return Err(AppError::from(format!("{key} cannot be null")));
    }
    match parse_salary_amount(key, value)? {
        FieldUpdate::Set(amount) => Ok(amount),
        FieldUpdate::Clear | FieldUpdate::Omitted => {
            Err(AppError::from(format!("{key} cannot be null")))
        }
    }
}

fn parse_favorite(value: &Value) -> AppResult<bool> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        _ => Err(AppError::from("favorite must be a boolean")),
    }
}

/// Omitted status is `wishlist`. Any non-empty applied date, including
/// `today` / `now`, promotes wishlist to `applied`, matching Single_Add.
fn resolve_status_and_applied_at(
    status: Option<String>,
    applied_at_raw: Option<String>,
) -> AppResult<(String, Option<String>)> {
    let applied_at = match applied_at_raw.as_deref() {
        Some("today") | Some("now") => Some(chrono::Local::now().format("%Y-%m-%d").to_string()),
        Some(value) if !value.trim().is_empty() => Some(value.trim().to_string()),
        _ => None,
    };
    let status = status.unwrap_or_else(|| "wishlist".to_string());
    let status = if applied_at.is_some() && status == "wishlist" {
        "applied".to_string()
    } else {
        status
    };
    if !is_job_status(&status) {
        return Err(AppError::from(format!(
            "Invalid status '{status}'. Valid statuses: wishlist, applied, interviewing, offer, rejected, withdrawn, closed"
        )));
    }
    Ok((status, applied_at))
}

/// One classified add-file row. Nothing here has been written.
///
/// `Planned` means the row is eligible to insert. A later dry-run reports that
/// as `planned`; a later commit reports it as `added`. This step never inserts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedAdd {
    pub line: usize,
    pub url: String,
    pub outcome: AddPlanOutcome,
    pub ok: bool,
    pub canonical_url: Option<String>,
    pub id: Option<String>,
    pub status: Option<String>,
    pub watch_disposition: Option<String>,
    pub title: Option<String>,
    pub company_name: Option<String>,
    pub description: Option<String>,
    pub location: Option<String>,
    /// Earlier Source_Line when `outcome` is `duplicate_in_file`.
    pub duplicate_of_line: Option<usize>,
    pub error: Option<String>,
    pub row: Option<AddRow>,
}

/// Pre-write outcome. `failed` is the only one with `ok` false.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddPlanOutcome {
    Planned,
    Exists,
    DuplicateInFile,
    Failed,
}

impl AddPlanOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Exists => "exists",
            Self::DuplicateInFile => "duplicate_in_file",
            Self::Failed => "failed",
        }
    }
}

/// Classification plus metadata for rows that would be inserted.
///
/// `abort_before_write` is set when any row is already `failed` and
/// `--continue-on-error` is off. Callers must not open a write transaction
/// in that case. Metadata is not resolved either, because those rows will
/// not be inserted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddBatchPlan {
    pub rows: Vec<PlannedAdd>,
    pub abort_before_write: bool,
}

/// True when planning needs an existing database to look up canonical URLs.
///
/// An empty file, or a file that already has a parse error without
/// `--continue-on-error`, does not. A missing database is not created: there
/// is no Existing_Job to find. Parse errors stay per-row either way.
pub(crate) fn batch_add_needs_database(text: &str, continue_on_error: bool) -> bool {
    let parsed = parse_add_jsonl(text);
    if parsed.is_empty() {
        return false;
    }
    continue_on_error || parsed.iter().all(|line| line.result.is_ok())
}

/// Classify `text` and resolve metadata for rows that would be inserted.
///
/// The connection is used only for the read-only duplicate lookup, and only
/// before any fetch. Pass `None` when the database does not exist or when
/// parse errors already block the batch. `fetch` is the network metadata
/// call; a `Err` from it is not a row error (same `.ok()` fallback as
/// Single_Add). It is not called for `exists`, `duplicate_in_file`, `failed`,
/// rows that already have a non-blank title and company, `--skip-scrape`,
/// or a plan that aborts before any write.
pub(crate) fn plan_add_batch<F, Fut>(
    conn: Option<&Connection>,
    text: &str,
    skip_scrape: bool,
    continue_on_error: bool,
    fetch: F,
) -> impl Future<Output = AppResult<AddBatchPlan>>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = AppResult<JobMetadata>>,
{
    let classified = classify_add_batch(conn, text, continue_on_error);
    async move {
        let mut plan = classified?;
        resolve_planned_metadata(&mut plan, skip_scrape, fetch).await?;
        Ok(plan)
    }
}

fn classify_add_batch(
    conn: Option<&Connection>,
    text: &str,
    continue_on_error: bool,
) -> AppResult<AddBatchPlan> {
    let parsed = parse_add_jsonl(text);
    let parse_failed = parsed.iter().any(|line| line.result.is_err());
    // Parse errors without --continue-on-error skip the database entirely.
    // Canonical failures are detected without a query, then still looked up
    // for the other rows when a connection is available. The lookup itself
    // is query-only: this function never begins a transaction.
    let lookup = conn.is_some() && (continue_on_error || !parse_failed);
    let _query_only = if lookup {
        Some(lock_query_only(conn.expect("lookup implies a connection"))?)
    } else {
        None
    };

    let mut rows = Vec::with_capacity(parsed.len());
    let mut seen: HashMap<String, usize> = HashMap::new();
    for line in parsed {
        match line.result {
            Err(error) => rows.push(PlannedAdd::failed(
                line.line,
                failed_line_url(text, line.line),
                error.to_string(),
                None,
            )),
            Ok(row) => rows.push(classify_parsed_row(
                conn, lookup, &mut seen, line.line, row,
            )?),
        }
    }

    let abort_before_write =
        !continue_on_error && rows.iter().any(|row| row.outcome == AddPlanOutcome::Failed);
    Ok(AddBatchPlan {
        rows,
        abort_before_write,
    })
}

fn classify_parsed_row(
    conn: Option<&Connection>,
    lookup: bool,
    seen: &mut HashMap<String, usize>,
    line: usize,
    row: AddRow,
) -> AppResult<PlannedAdd> {
    let url = row.url.clone();
    let canonical = match normalize_canonical_url(&row.url) {
        Ok(canonical) => canonical,
        Err(error) => {
            return Ok(PlannedAdd::failed(line, url, error, Some(row)));
        }
    };
    if let Some(&earlier) = seen.get(&canonical) {
        return Ok(PlannedAdd::duplicate(line, url, canonical, earlier, row));
    }
    seen.insert(canonical.clone(), line);

    let existing = if lookup {
        existing_job_for_url(conn.expect("lookup implies a connection"), &canonical)?
    } else {
        None
    };
    Ok(match existing {
        Some(existing) => PlannedAdd {
            line,
            url,
            outcome: AddPlanOutcome::Exists,
            ok: true,
            canonical_url: Some(canonical),
            id: Some(existing.id),
            status: Some(existing.status),
            watch_disposition: existing.watch_disposition,
            title: Some(existing.title),
            company_name: existing.company_name,
            description: None,
            location: None,
            duplicate_of_line: None,
            error: None,
            row: Some(row),
        },
        None => PlannedAdd {
            line,
            url,
            outcome: AddPlanOutcome::Planned,
            ok: true,
            canonical_url: Some(canonical),
            id: None,
            status: row.status.clone(),
            watch_disposition: None,
            title: None,
            company_name: None,
            description: None,
            location: None,
            duplicate_of_line: None,
            error: None,
            row: Some(row),
        },
    })
}

struct TrackedJob {
    id: String,
    status: String,
    watch_disposition: Option<String>,
    title: String,
    company_name: Option<String>,
}

/// Same lookup `create_job_from_url_with_careers_inner` uses, plus the status,
/// title, company, and watch disposition a batch result reports. Watch rows
/// are included. A missing company name stays null; the job still matches.
fn existing_job_for_url(conn: &Connection, canonical: &str) -> AppResult<Option<TrackedJob>> {
    conn.query_row(
        "SELECT id, status, watch_disposition, title,
                (SELECT name FROM companies WHERE companies.id = jobs.company_id)
         FROM jobs WHERE canonical_url = ?1",
        rusqlite::params![canonical],
        |row| {
            Ok(TrackedJob {
                id: row.get(0)?,
                status: row.get(1)?,
                watch_disposition: row.get(2)?,
                title: row.get(3)?,
                company_name: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(map_sqlite)
}

async fn resolve_planned_metadata<F, Fut>(
    plan: &mut AddBatchPlan,
    skip_scrape: bool,
    mut fetch: F,
) -> AppResult<()>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = AppResult<JobMetadata>>,
{
    if plan.abort_before_write {
        return Ok(());
    }
    for planned in &mut plan.rows {
        if planned.outcome != AddPlanOutcome::Planned {
            continue;
        }
        let Some(row) = planned.row.clone() else {
            continue;
        };
        let resolved = resolve_row_metadata(&row, skip_scrape, &mut fetch).await;
        planned.title = Some(resolved.title);
        planned.company_name = resolved.company;
        planned.description = resolved.description;
        planned.location = resolved.location;
    }
    Ok(())
}

struct ResolvedMetadata {
    title: String,
    company: Option<String>,
    description: Option<String>,
    location: Option<String>,
}

/// Metadata for one insertable row.
///
/// Skips the network when the row has a non-blank title and company, or when
/// `--skip-scrape` is set (`guess_title_from_url` / `Unknown company`).
/// Description and location then come only from the row. A fetch error uses
/// the same `.ok()` fallback as `resolve_add_metadata_with`.
async fn resolve_row_metadata<F, Fut>(
    row: &AddRow,
    skip_scrape: bool,
    fetch: &mut F,
) -> ResolvedMetadata
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = AppResult<JobMetadata>>,
{
    let title = non_blank(&row.title);
    let company = non_blank(&row.company);
    let description = non_blank(&row.description);
    let location = non_blank(&row.location);
    if skip_scrape || (title.is_some() && company.is_some()) {
        let resolved_title = if skip_scrape {
            title.unwrap_or_else(|| guess_title_from_url(&row.url))
        } else {
            title.expect("title is non-blank when the fetch is skipped")
        };
        let resolved_company = if skip_scrape {
            company.or_else(|| Some("Unknown company".to_string()))
        } else {
            company
        };
        return ResolvedMetadata {
            title: resolved_title,
            company: resolved_company,
            description,
            location,
        };
    }

    let fetched = fetch(row.url.clone()).await.ok();
    let resolved_title = title.unwrap_or_else(|| title_from_metadata(&row.url, fetched.as_ref()));
    let resolved_company =
        company.or_else(|| fetched.as_ref().and_then(|meta| meta.company_name.clone()));
    let resolved_description =
        description.or_else(|| fetched.as_ref().and_then(|meta| meta.description.clone()));
    ResolvedMetadata {
        title: resolved_title,
        company: resolved_company,
        description: resolved_description,
        location,
    }
}

fn non_blank(value: &Option<String>) -> Option<String> {
    value
        .as_ref()
        .filter(|text| !text.trim().is_empty())
        .cloned()
}

/// Prefer a string `url` on a failed line so the plan still names the posting.
/// Invalid JSON keeps the trimmed source line.
fn failed_line_url(text: &str, line: usize) -> String {
    let raw = text.lines().nth(line.wrapping_sub(1)).unwrap_or("").trim();
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| {
            value
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| raw.to_string())
}

struct QueryOnlyGuard<'a> {
    conn: &'a Connection,
    previous: i64,
}

impl Drop for QueryOnlyGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.pragma_update(None, "query_only", self.previous);
    }
}

fn lock_query_only(conn: &Connection) -> AppResult<QueryOnlyGuard<'_>> {
    let previous = conn.pragma_query_value(None, "query_only", |row| row.get(0))?;
    conn.pragma_update(None, "query_only", true)?;
    Ok(QueryOnlyGuard { conn, previous })
}

impl PlannedAdd {
    fn failed(line: usize, url: String, error: String, row: Option<AddRow>) -> Self {
        Self {
            line,
            url,
            outcome: AddPlanOutcome::Failed,
            ok: false,
            canonical_url: None,
            id: None,
            status: None,
            watch_disposition: None,
            title: None,
            company_name: None,
            description: None,
            location: None,
            duplicate_of_line: None,
            error: Some(error),
            row,
        }
    }

    fn duplicate(line: usize, url: String, canonical: String, earlier: usize, row: AddRow) -> Self {
        Self {
            line,
            url,
            outcome: AddPlanOutcome::DuplicateInFile,
            ok: true,
            canonical_url: Some(canonical),
            id: None,
            status: None,
            watch_disposition: None,
            title: None,
            company_name: None,
            description: None,
            location: None,
            duplicate_of_line: Some(earlier),
            error: None,
            row: Some(row),
        }
    }
}

const ALREADY_TRACKED: &str = "A job with this URL is already tracked";
const NOT_APPLIED_OTHER_ROW: &str = "not applied because another row failed: ";
const ROLLED_BACK_LATER_ROW: &str = "rolled back because a later row failed: ";

/// Flags for one `jt add --file` invocation. Single-URL `handle_add` does not
/// use these.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AddBatchOptions {
    pub skip_scrape: bool,
    pub dry_run: bool,
    pub continue_on_error: bool,
    pub no_backup: bool,
    pub json: bool,
    pub quiet: bool,
}

/// Machine-readable batch summary. `added` counts committed inserts only.
/// `skipped` counts `exists` and `duplicate_in_file`. `failed` counts every
/// result with `ok` false, including `not_applied`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AddBatchSummary {
    pub dry_run: bool,
    pub backup_path: Option<String>,
    pub added: usize,
    pub skipped: usize,
    pub failed: usize,
    pub results: Vec<AddRowResult>,
}

/// One element of [`AddBatchSummary::results`].
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AddRowResult {
    pub ok: bool,
    pub line: usize,
    pub url: String,
    pub outcome: String,
    pub id: Option<String>,
    pub status: Option<String>,
    pub title: Option<String>,
    pub company_name: Option<String>,
    /// Present only when an existing watch row has a disposition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch_disposition: Option<String>,
    pub error: Option<String>,
}

#[cfg(test)]
thread_local! {
    static LAST_ADD_SUMMARY: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    static LAST_ADD_HUMAN: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn take_add_batch_summary() -> Option<serde_json::Value> {
    LAST_ADD_SUMMARY.with(|slot| {
        slot.borrow_mut()
            .take()
            .and_then(|text| serde_json::from_str(&text).ok())
    })
}

fn remember_add_summary(summary: &AddBatchSummary) {
    #[cfg(test)]
    LAST_ADD_SUMMARY.with(|slot| {
        *slot.borrow_mut() = serde_json::to_string(summary).ok();
    });
    #[cfg(not(test))]
    {
        let _ = summary;
    }
}

#[cfg(test)]
fn take_add_human() -> Option<String> {
    LAST_ADD_HUMAN.with(|slot| slot.borrow_mut().take())
}

fn remember_add_human(text: Option<String>) {
    #[cfg(test)]
    LAST_ADD_HUMAN.with(|slot| {
        *slot.borrow_mut() = text;
    });
    #[cfg(not(test))]
    {
        let _ = text;
    }
}

/// One human line per row, then `added N, skipped N, failed N`.
///
/// `planned` stays on its own line and is not folded into the totals. A row
/// with an error, including `duplicate of line N` on an ok duplicate, appends
/// that error after an em dash.
fn format_add_summary_lines(summary: &AddBatchSummary) -> Vec<String> {
    let mut lines = Vec::with_capacity(summary.results.len() + 1);
    for row in &summary.results {
        if let Some(error) = row.error.as_deref() {
            lines.push(format!(
                "{} {} {} — {}",
                row.line, row.outcome, row.url, error
            ));
        } else {
            lines.push(format!("{} {} {}", row.line, row.outcome, row.url));
        }
    }
    lines.push(format!(
        "added {}, skipped {}, failed {}",
        summary.added, summary.skipped, summary.failed
    ));
    lines
}

/// Plan `text`, then insert rows that are still new.
///
/// The add file must already have been read. This opens SQLite only when
/// planning needs an existing database or a row will be inserted. A missing
/// database is not created for a parse failure, a dry run, or a batch that
/// has nothing to insert. When `--continue-on-error` is omitted, any row that
/// is already failed returns before `BEGIN IMMEDIATE`.
pub(crate) async fn execute_add_batch<F, Fut>(
    paths: &DataPaths,
    text: &str,
    options: AddBatchOptions,
    fetch: F,
) -> AppResult<()>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = AppResult<JobMetadata>>,
{
    let plan_conn = if batch_add_needs_database(text, options.continue_on_error) {
        super::open_existing_add_plan_connection(paths)?
    } else {
        None
    };
    let plan = plan_add_batch(
        plan_conn.as_ref(),
        text,
        options.skip_scrape,
        options.continue_on_error,
        fetch,
    )
    .await?;
    drop(plan_conn);

    if plan.rows.is_empty() {
        return emit_add_summary(
            summarize(options.dry_run, None, Vec::new()),
            None,
            options.json,
            options.quiet,
        );
    }
    if plan.abort_before_write {
        let origin = originating_error(&plan.rows);
        let results = plan
            .rows
            .iter()
            .map(|row| {
                if row.outcome == AddPlanOutcome::Failed {
                    row_result(row, "failed", false, row.error.clone())
                } else {
                    row_result(
                        row,
                        "not_applied",
                        false,
                        Some(format!("{NOT_APPLIED_OTHER_ROW}{origin}")),
                    )
                }
            })
            .collect();
        return emit_add_summary(
            summarize(options.dry_run, None, results),
            Some(origin),
            options.json,
            options.quiet,
        );
    }
    if options.dry_run || !plan.rows.iter().any(is_planned) {
        let primary = first_result_error_from_plan(&plan.rows);
        let results = plan
            .rows
            .iter()
            .map(|row| row_result(row, row.outcome.as_str(), row.ok, reported_error(row)))
            .collect();
        return emit_add_summary(
            summarize(options.dry_run, None, results),
            primary,
            options.json,
            options.quiet,
        );
    }

    let conn = super::open_cli_connection_for_command(paths, options.json, options.quiet)?;
    write_planned_rows(&conn, paths, plan, options)
}

fn write_planned_rows(
    conn: &Connection,
    paths: &DataPaths,
    mut plan: AddBatchPlan,
    options: AddBatchOptions,
) -> AppResult<()> {
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    recheck_duplicates(&transaction, &mut plan.rows)?;
    if !plan.rows.iter().any(is_planned) {
        drop(transaction);
        let primary = first_result_error_from_plan(&plan.rows);
        let results = plan
            .rows
            .iter()
            .map(|row| row_result(row, row.outcome.as_str(), row.ok, reported_error(row)))
            .collect();
        return emit_add_summary(
            summarize(false, None, results),
            primary,
            options.json,
            options.quiet,
        );
    }

    let backup_path =
        match super::handlers::pre_write_backup(&transaction, paths, options.no_backup) {
            Ok(path) => path,
            Err(error) => {
                drop(transaction);
                return Err(error);
            }
        };
    let outcome = apply_add_rows(&transaction, &plan.rows, options.continue_on_error);
    if outcome.rolled_back {
        drop(transaction);
        return emit_add_summary(
            summarize(false, backup_path, outcome.results),
            outcome.primary_error,
            options.json,
            options.quiet,
        );
    }
    if let Err(error) = transaction.commit() {
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        return Err(map_sqlite(error));
    }
    let inserted = outcome
        .results
        .iter()
        .filter(|row| row.outcome == "added")
        .count();
    if inserted > 0 {
        super::handlers::sync_csv_after_mutation(conn, paths)?;
    }
    emit_add_summary(
        summarize(false, backup_path, outcome.results),
        outcome.primary_error,
        options.json,
        options.quiet,
    )
}

fn is_planned(row: &PlannedAdd) -> bool {
    row.outcome == AddPlanOutcome::Planned
}

fn recheck_duplicates(conn: &Connection, rows: &mut [PlannedAdd]) -> AppResult<()> {
    for row in rows.iter_mut().filter(|row| is_planned(row)) {
        let Some(canonical) = row.canonical_url.as_deref() else {
            continue;
        };
        if let Some(existing) = load_existing(conn, canonical)? {
            row.outcome = AddPlanOutcome::Exists;
            row.ok = true;
            row.id = Some(existing.id);
            row.status = Some(existing.status);
            row.watch_disposition = existing.watch_disposition;
            row.title = Some(existing.title);
            row.company_name = Some(existing.company_name);
            row.error = None;
        }
    }
    Ok(())
}

struct ExistingJob {
    id: String,
    status: String,
    watch_disposition: Option<String>,
    title: String,
    company_name: String,
}

fn load_existing(conn: &Connection, canonical: &str) -> AppResult<Option<ExistingJob>> {
    conn.query_row(
        "SELECT j.id, j.status, j.watch_disposition, j.title, c.name
         FROM jobs j
         JOIN companies c ON c.id = j.company_id
         WHERE j.canonical_url = ?1",
        rusqlite::params![canonical],
        |row| {
            Ok(ExistingJob {
                id: row.get(0)?,
                status: row.get(1)?,
                watch_disposition: row.get(2)?,
                title: row.get(3)?,
                company_name: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(map_sqlite)
}

struct AppliedRow {
    outcome: &'static str,
    id: Option<String>,
    status: Option<String>,
    title: Option<String>,
    company_name: Option<String>,
    watch_disposition: Option<String>,
}

struct ApplyOutcome {
    results: Vec<AddRowResult>,
    rolled_back: bool,
    primary_error: Option<String>,
}

fn apply_add_rows(conn: &Connection, rows: &[PlannedAdd], continue_on_error: bool) -> ApplyOutcome {
    let mut results = Vec::with_capacity(rows.len());
    let mut primary_error = None;
    for (index, row) in rows.iter().enumerate() {
        match row.outcome {
            AddPlanOutcome::Failed => {
                note_primary(&mut primary_error, row.error.as_deref().unwrap_or("failed"));
                results.push(row_result(row, "failed", false, row.error.clone()));
                if !continue_on_error {
                    return rollback_remaining(
                        conn,
                        rows,
                        index,
                        results,
                        row.error
                            .clone()
                            .unwrap_or_else(|| "batch row failed".to_string()),
                    );
                }
            }
            AddPlanOutcome::Exists => {
                results.push(row_result(row, row.outcome.as_str(), true, None));
            }
            // A later same-file URL is a skip only when an earlier row actually
            // holds the job (inserted in this transaction, or already in the
            // database). If that earlier row failed or was rolled back, insert
            // this copy instead of reporting a successful skip.
            AddPlanOutcome::DuplicateInFile => {
                if let Some(line) = tracked_source_line(&results, rows, row) {
                    results.push(row_result(
                        row,
                        "duplicate_in_file",
                        true,
                        Some(format!("duplicate of line {line}")),
                    ));
                } else {
                    let prepared = prepare_duplicate_insert(rows, row);
                    if let Some(outcome) = record_insert(
                        conn,
                        rows,
                        index,
                        &prepared,
                        continue_on_error,
                        &mut results,
                        &mut primary_error,
                    ) {
                        return outcome;
                    }
                }
            }
            AddPlanOutcome::Planned => {
                if let Some(outcome) = record_insert(
                    conn,
                    rows,
                    index,
                    row,
                    continue_on_error,
                    &mut results,
                    &mut primary_error,
                ) {
                    return outcome;
                }
            }
        }
    }
    ApplyOutcome {
        results,
        rolled_back: false,
        primary_error,
    }
}

fn rollback_remaining(
    conn: &Connection,
    rows: &[PlannedAdd],
    failed_index: usize,
    mut results: Vec<AddRowResult>,
    message: String,
) -> ApplyOutcome {
    if !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    mark_added_rolled_back(&mut results, &message);
    for rest in &rows[failed_index + 1..] {
        results.push(unattempted(rest, &message, &results, rows));
    }
    demote_orphaned_duplicates(&mut results, rows, &message);
    ApplyOutcome {
        results,
        rolled_back: true,
        primary_error: Some(message),
    }
}

/// `None` when the row was recorded and the batch should keep going.
/// `Some` when the outer transaction was rolled back.
fn record_insert(
    conn: &Connection,
    rows: &[PlannedAdd],
    index: usize,
    planned: &PlannedAdd,
    continue_on_error: bool,
    results: &mut Vec<AddRowResult>,
    primary_error: &mut Option<String>,
) -> Option<ApplyOutcome> {
    match insert_planned_row(conn, planned) {
        Ok(applied) => {
            results.push(result_from_applied(planned, applied));
            None
        }
        Err(error) => {
            let message = error.to_string();
            note_primary(primary_error, &message);
            let outer_lost = conn.is_autocommit();
            if !continue_on_error || outer_lost {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                mark_added_rolled_back(results, &message);
                results.push(row_result(planned, "failed", false, Some(message.clone())));
                for rest in &rows[index + 1..] {
                    results.push(unattempted(rest, &message, results, rows));
                }
                demote_orphaned_duplicates(results, rows, &message);
                Some(ApplyOutcome {
                    results: std::mem::take(results),
                    rolled_back: true,
                    primary_error: Some(message),
                })
            } else {
                results.push(row_result(planned, "failed", false, Some(message)));
                None
            }
        }
    }
}

fn unattempted(
    row: &PlannedAdd,
    message: &str,
    results: &[AddRowResult],
    rows: &[PlannedAdd],
) -> AddRowResult {
    match row.outcome {
        AddPlanOutcome::Planned => row_result(
            row,
            "not_applied",
            false,
            Some(format!("{NOT_APPLIED_OTHER_ROW}{message}")),
        ),
        AddPlanOutcome::Failed => row_result(row, "failed", false, row.error.clone()),
        AddPlanOutcome::Exists => row_result(row, row.outcome.as_str(), true, None),
        AddPlanOutcome::DuplicateInFile => {
            if let Some(line) = tracked_source_line(results, rows, row) {
                row_result(
                    row,
                    "duplicate_in_file",
                    true,
                    Some(format!("duplicate of line {line}")),
                )
            } else {
                row_result(
                    row,
                    "not_applied",
                    false,
                    Some(format!("{NOT_APPLIED_OTHER_ROW}{message}")),
                )
            }
        }
    }
}

fn result_tracks(results: &[AddRowResult], line: usize) -> bool {
    results.iter().any(|result| {
        result.line == line
            && result.ok
            && (result.outcome == "added" || result.outcome == "exists")
    })
}

/// Source_Line of an earlier row that still holds this canonical URL.
///
/// `added` counts only while that insert is still in the transaction.
/// `exists` counts because the job was already committed. A `duplicate_in_file`
/// row does not itself hold the job.
fn tracked_source_line(
    results: &[AddRowResult],
    rows: &[PlannedAdd],
    row: &PlannedAdd,
) -> Option<usize> {
    let canonical = row.canonical_url.as_deref()?;
    if let Some(earlier) = row.duplicate_of_line {
        if result_tracks(results, earlier) {
            return Some(earlier);
        }
    }
    rows.iter().find_map(|planned| {
        if planned.line < row.line
            && planned.canonical_url.as_deref() == Some(canonical)
            && result_tracks(results, planned.line)
        {
            Some(planned.line)
        } else {
            None
        }
    })
}

fn demote_orphaned_duplicates(results: &mut [AddRowResult], rows: &[PlannedAdd], message: &str) {
    let error = format!("{NOT_APPLIED_OTHER_ROW}{message}");
    let updates: Vec<(usize, Option<usize>)> = results
        .iter()
        .enumerate()
        .filter(|(_, result)| result.outcome == "duplicate_in_file")
        .map(|(index, result)| {
            let tracked = rows
                .iter()
                .find(|row| row.line == result.line)
                .and_then(|planned| tracked_source_line(results, rows, planned));
            (index, tracked)
        })
        .collect();
    for (index, tracked) in updates {
        let result = &mut results[index];
        match tracked {
            Some(line) => {
                result.ok = true;
                result.error = Some(format!("duplicate of line {line}"));
            }
            None => {
                result.ok = false;
                result.outcome = "not_applied".to_string();
                result.error = Some(error.clone());
            }
        }
    }
}

/// Copy title, company, description, and location onto a duplicate that now
/// has to be inserted because the earlier row did not persist. The row's own
/// fields win. Otherwise use the earlier row's resolved metadata so a bare
/// duplicate URL still gets the page data already fetched for its sibling.
fn prepare_duplicate_insert(rows: &[PlannedAdd], duplicate: &PlannedAdd) -> PlannedAdd {
    let mut copy = duplicate.clone();
    if let Some(parsed) = copy.row.clone() {
        fill_blank(&mut copy.title, &parsed.title);
        fill_blank(&mut copy.company_name, &parsed.company);
        fill_blank(&mut copy.description, &parsed.description);
        fill_blank(&mut copy.location, &parsed.location);
    }
    if let Some(earlier_line) = copy.duplicate_of_line {
        if let Some(earlier) = rows.iter().find(|row| row.line == earlier_line) {
            fill_blank(&mut copy.title, &earlier.title);
            fill_blank(&mut copy.company_name, &earlier.company_name);
            fill_blank(&mut copy.description, &earlier.description);
            fill_blank(&mut copy.location, &earlier.location);
            if let Some(parsed) = &earlier.row {
                fill_blank(&mut copy.title, &parsed.title);
                fill_blank(&mut copy.company_name, &parsed.company);
                fill_blank(&mut copy.description, &parsed.description);
                fill_blank(&mut copy.location, &parsed.location);
            }
        }
    }
    copy
}

fn fill_blank(target: &mut Option<String>, source: &Option<String>) {
    if non_blank(target).is_none() {
        *target = non_blank(source);
    }
}

fn mark_added_rolled_back(results: &mut [AddRowResult], message: &str) {
    let error = format!("{ROLLED_BACK_LATER_ROW}{message}");
    for row in results.iter_mut().filter(|row| row.outcome == "added") {
        row.ok = false;
        row.outcome = "not_applied".to_string();
        row.error = Some(error.clone());
    }
}

fn note_primary(primary: &mut Option<String>, error: &str) {
    if primary.is_none() {
        *primary = Some(error.to_string());
    }
}

fn insert_planned_row(conn: &Connection, planned: &PlannedAdd) -> AppResult<AppliedRow> {
    conn.execute_batch("SAVEPOINT add_row")
        .map_err(map_sqlite)?;
    match insert_planned_row_inner(conn, planned) {
        Ok(applied) => {
            conn.execute_batch("RELEASE add_row").map_err(map_sqlite)?;
            Ok(applied)
        }
        Err(error) => {
            if let Err(rollback_error) = conn.execute_batch("ROLLBACK TO add_row; RELEASE add_row")
            {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(map_sqlite(rollback_error));
            }
            Err(error)
        }
    }
}

fn insert_planned_row_inner(conn: &Connection, planned: &PlannedAdd) -> AppResult<AppliedRow> {
    let row = planned
        .row
        .as_ref()
        .ok_or_else(|| AppError::from("batch row is missing its parsed fields"))?;
    let title = non_blank(&planned.title)
        .or_else(|| non_blank(&row.title))
        .unwrap_or_else(|| guess_title_from_url(&row.url));
    let company = non_blank(&planned.company_name).or_else(|| non_blank(&row.company));
    let description = non_blank(&planned.description).or_else(|| non_blank(&row.description));
    let location = non_blank(&planned.location).or_else(|| non_blank(&row.location));
    let created = create_job_from_url_with_careers(
        conn,
        &row.url,
        &title,
        company.as_deref(),
        row.status.as_deref(),
        row.applied_at.as_deref(),
        row.notes.as_deref(),
        description.as_deref(),
        location.as_deref(),
        None,
    );
    let (mut job, mut company_name) = match created {
        Ok((job, company)) => (job, company.name),
        Err(error) if error.to_string() == ALREADY_TRACKED => {
            return existing_as_applied(conn, planned);
        }
        Err(error) => return Err(error),
    };
    let scored = row.appeal.is_some()
        || row.application_ease.is_some()
        || row.salary_min.is_some()
        || row.salary_max.is_some();
    if scored {
        let detail = update_job(
            conn,
            &job.id,
            UpdateJobInput {
                appeal: row.appeal.map(Some),
                application_ease: row.application_ease.map(Some),
                salary_min: row.salary_min.map(Some),
                salary_max: row.salary_max.map(Some),
                ..UpdateJobInput::default()
            },
        )?;
        job = detail.job;
        company_name = detail.company.name;
    }
    // Unlike Single_Add, a favorite error must fail the row. Omitted and
    // `false` do not favorite the job.
    if row.favorite == Some(true) {
        set_job_favorite(conn, &job.id, true)?;
    }
    Ok(AppliedRow {
        outcome: "added",
        id: Some(job.id),
        status: Some(job.status),
        title: Some(job.title),
        company_name: Some(company_name),
        watch_disposition: job.watch_disposition,
    })
}

fn existing_as_applied(conn: &Connection, planned: &PlannedAdd) -> AppResult<AppliedRow> {
    let existing = planned
        .canonical_url
        .as_deref()
        .map(|canonical| load_existing(conn, canonical))
        .transpose()?
        .flatten();
    Ok(match existing {
        Some(existing) => AppliedRow {
            outcome: "exists",
            id: Some(existing.id),
            status: Some(existing.status),
            title: Some(existing.title),
            company_name: Some(existing.company_name),
            watch_disposition: existing.watch_disposition,
        },
        None => AppliedRow {
            outcome: "exists",
            id: None,
            status: None,
            title: planned.title.clone(),
            company_name: planned.company_name.clone(),
            watch_disposition: None,
        },
    })
}

/// `duplicate_in_file` reports the earlier Source_Line even though `ok` is true.
fn reported_error(row: &PlannedAdd) -> Option<String> {
    if row.outcome == AddPlanOutcome::DuplicateInFile {
        row.duplicate_of_line
            .map(|line| format!("duplicate of line {line}"))
    } else {
        row.error.clone()
    }
}

fn row_result(row: &PlannedAdd, outcome: &str, ok: bool, error: Option<String>) -> AddRowResult {
    AddRowResult {
        ok,
        line: row.line,
        url: row.url.clone(),
        outcome: outcome.to_string(),
        id: row.id.clone(),
        status: row.status.clone(),
        title: row.title.clone(),
        company_name: row.company_name.clone(),
        watch_disposition: row.watch_disposition.clone(),
        error,
    }
}

fn result_from_applied(row: &PlannedAdd, applied: AppliedRow) -> AddRowResult {
    AddRowResult {
        ok: true,
        line: row.line,
        url: row.url.clone(),
        outcome: applied.outcome.to_string(),
        id: applied.id,
        status: applied.status,
        title: applied.title,
        company_name: applied.company_name,
        watch_disposition: applied.watch_disposition,
        error: None,
    }
}

fn originating_error(rows: &[PlannedAdd]) -> String {
    rows.iter()
        .find(|row| row.outcome == AddPlanOutcome::Failed)
        .and_then(|row| row.error.clone())
        .unwrap_or_else(|| "batch row failed".to_string())
}

fn first_result_error_from_plan(rows: &[PlannedAdd]) -> Option<String> {
    rows.iter()
        .find(|row| !row.ok)
        .and_then(|row| row.error.clone())
}

fn summarize(
    dry_run: bool,
    backup_path: Option<String>,
    results: Vec<AddRowResult>,
) -> AddBatchSummary {
    let added = results.iter().filter(|row| row.outcome == "added").count();
    let skipped = results
        .iter()
        .filter(|row| row.outcome == "exists" || row.outcome == "duplicate_in_file")
        .count();
    let failed = results.iter().filter(|row| !row.ok).count();
    AddBatchSummary {
        dry_run,
        backup_path,
        added,
        skipped,
        failed,
        results,
    }
}

fn emit_add_summary(
    summary: AddBatchSummary,
    primary_error: Option<String>,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    remember_add_summary(&summary);
    if json {
        // `--quiet --json` is this object alone. Human lines would be a second
        // payload, so they are skipped whenever `--json` is set.
        print_json(&summary);
        remember_add_human(None);
    } else if !quiet {
        let lines = format_add_summary_lines(&summary);
        let text = lines.join("\n");
        remember_add_human(Some(text));
        for line in lines {
            println!("{line}");
        }
    } else {
        remember_add_human(None);
    }
    if summary.failed == 0 {
        Ok(())
    } else {
        Err(AppError::coded(
            super::BATCH_UPDATE_FAILED_CODE,
            "summary",
            primary_error.unwrap_or_else(|| format!("{} batch row(s) failed", summary.failed)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn row(line: &str) -> AddRow {
        parse_add_line(line)
            .unwrap_or_else(|err| panic!("parse failed: {err}"))
            .expect("line should be a row")
    }

    #[test]
    fn aliases_map_onto_one_row_and_promote_wishlist_when_a_date_is_set() {
        let parsed = row(
            r#"{"url":" https://jobs.example/1 ","title":"Eng","company_name":"Acme","applied_at":"2026-08-23","notes":"ref","description":"d","location":"NYC","appeal":"03","application_ease":4,"salary_min":"120000","salary_max":180000}"#,
        );
        assert_eq!(parsed.url, "https://jobs.example/1");
        assert_eq!(parsed.title.as_deref(), Some("Eng"));
        assert_eq!(parsed.company.as_deref(), Some("Acme"));
        assert_eq!(parsed.status.as_deref(), Some("applied"));
        assert_eq!(parsed.applied_at.as_deref(), Some("2026-08-23"));
        assert_eq!(parsed.notes.as_deref(), Some("ref"));
        assert_eq!(parsed.description.as_deref(), Some("d"));
        assert_eq!(parsed.location.as_deref(), Some("NYC"));
        assert_eq!(parsed.appeal, Some(3));
        assert_eq!(parsed.application_ease, Some(4));
        assert_eq!(parsed.salary_min, Some(120_000));
        assert_eq!(parsed.salary_max, Some(180_000));
        assert_eq!(parsed.favorite, None);

        let camel = row(
            r#"{"url":"https://jobs.example/2","companyName":"Beta","appliedAt":"2026-01-02","applicationEase":"5","salaryMin":1,"salaryMax":"2"}"#,
        );
        assert_eq!(camel.company.as_deref(), Some("Beta"));
        assert_eq!(camel.status.as_deref(), Some("applied"));
        assert_eq!(camel.applied_at.as_deref(), Some("2026-01-02"));
        assert_eq!(camel.application_ease, Some(5));
        assert_eq!(camel.salary_min, Some(1));
        assert_eq!(camel.salary_max, Some(2));

        for (left, right, left_value, right_value) in [
            ("company", "company_name", r#""Acme""#, r#""Beta""#),
            ("companyName", "company", r#""Acme""#, r#""Beta""#),
            (
                "appliedAt",
                "applied_at",
                r#""2026-01-01""#,
                r#""2026-01-02""#,
            ),
            ("applicationEase", "application_ease", "1", "2"),
            ("salaryMin", "salary_min", "1", "2"),
            ("salaryMax", "salary_max", "1", "2"),
        ] {
            let line = format!(
                r#"{{"url":"https://jobs.example/3","{left}":{left_value},"{right}":{right_value}}}"#
            );
            let err = parse_add_line(&line).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains(left) && text.contains(right),
                "{line} produced {text}"
            );
        }
    }

    #[test]
    fn omitted_status_defaults_to_wishlist_and_today_or_now_promotes_it() {
        let plain = row(r#"{"url":"https://example.com/j"}"#);
        assert_eq!(plain.status.as_deref(), Some("wishlist"));
        assert_eq!(plain.applied_at, None);
        assert_eq!(plain.appeal, None);
        assert_eq!(plain.application_ease, None);
        assert_eq!(plain.salary_min, None);
        assert_eq!(plain.salary_max, None);
        assert_eq!(plain.favorite, None);

        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let promoted = row(r#"{"url":"https://example.com/j","appliedAt":"today"}"#);
        assert_eq!(promoted.status.as_deref(), Some("applied"));
        assert_eq!(promoted.applied_at.as_deref(), Some(today.as_str()));

        let now = row(r#"{"url":"https://example.com/j","applied_at":"now","status":"wishlist"}"#);
        assert_eq!(now.status.as_deref(), Some("applied"));
        assert_eq!(now.applied_at.as_deref(), Some(today.as_str()));

        let kept =
            row(r#"{"url":"https://example.com/j","status":"interviewing","appliedAt":"today"}"#);
        assert_eq!(kept.status.as_deref(), Some("interviewing"));
        assert_eq!(kept.applied_at.as_deref(), Some(today.as_str()));

        let blank_date = row(r#"{"url":"https://example.com/j","appliedAt":"  "}"#);
        assert_eq!(blank_date.status.as_deref(), Some("wishlist"));
        assert_eq!(blank_date.applied_at, None);

        let invalid =
            parse_add_line(r#"{"url":"https://example.com/j","status":"hired"}"#).unwrap_err();
        assert!(
            invalid.to_string().contains("Invalid status 'hired'"),
            "{invalid}"
        );
    }

    #[test]
    fn unknown_and_delete_keys_are_row_errors() {
        for line in [
            r#"{"url":"https://example.com/j","delete":true}"#,
            r#"{"url":"https://example.com/j","hardDelete":true}"#,
            r#"{"url":"https://example.com/j","hard_delete":false}"#,
        ] {
            let err = parse_add_line(line).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("cannot delete"),
                "line {line} produced {text}"
            );
        }

        let unknown = parse_add_line(r#"{"url":"https://example.com/j","bonus":1}"#).unwrap_err();
        assert!(
            unknown.to_string().contains("Unknown field 'bonus'"),
            "{unknown}"
        );

        let clear =
            parse_add_line(r#"{"url":"https://example.com/j","clearAppeal":true}"#).unwrap_err();
        assert!(
            clear.to_string().contains("Unknown field 'clearAppeal'"),
            "{clear}"
        );
    }

    #[test]
    fn digit_string_salary_is_accepted_and_apply_rejections_stay_errors() {
        let parsed =
            row(r#"{"url":"https://example.com/j","salaryMin":"000150000","salary_max":"180000"}"#);
        assert_eq!(parsed.salary_min, Some(150_000));
        assert_eq!(parsed.salary_max, Some(180_000));
        assert_eq!(parsed.favorite, None);

        let equal = row(r#"{"url":"https://example.com/j","salaryMin":100,"salaryMax":100}"#);
        assert_eq!(equal.salary_min, Some(100));
        assert_eq!(equal.salary_max, Some(100));

        let only_min = row(r#"{"url":"https://example.com/j","salary_min":"0"}"#);
        assert_eq!(only_min.salary_min, Some(0));
        assert_eq!(only_min.salary_max, None);

        for line in [
            r#"{"url":"https://example.com/j","salaryMin":200,"salaryMax":100}"#,
            r#"{"url":"https://example.com/j","salary_min":-1}"#,
            r#"{"url":"https://example.com/j","salaryMax":1.5}"#,
            r#"{"url":"https://example.com/j","salaryMin":"+5"}"#,
            r#"{"url":"https://example.com/j","salary_max":" 12"}"#,
            r#"{"url":"https://example.com/j","salaryMin":""}"#,
        ] {
            let err = parse_add_line(line).unwrap_err();
            assert_eq!(err.to_string(), SALARY_BOUNDS_MESSAGE, "{line}");
        }

        let score = row(r#"{"url":"https://example.com/j","appeal":"03","application_ease":"5"}"#);
        assert_eq!(score.appeal, Some(3));
        assert_eq!(score.application_ease, Some(5));

        let appeal = parse_add_line(r#"{"url":"https://example.com/j","appeal":6}"#).unwrap_err();
        assert_eq!(appeal.to_string(), APPEAL_RANGE_MESSAGE);
        let ease =
            parse_add_line(r#"{"url":"https://example.com/j","applicationEase":"0"}"#).unwrap_err();
        assert_eq!(ease.to_string(), APPLICATION_EASE_RANGE_MESSAGE);
        let typed = parse_add_line(r#"{"url":"https://example.com/j","appeal":true}"#).unwrap_err();
        assert_eq!(typed.to_string(), APPEAL_RANGE_MESSAGE);
    }

    #[test]
    fn null_salary_appeal_ease_and_favorite_are_rejected() {
        for line in [
            r#"{"url":"https://example.com/j","salaryMin":null}"#,
            r#"{"url":"https://example.com/j","salary_max":null}"#,
            r#"{"url":"https://example.com/j","appeal":null}"#,
            r#"{"url":"https://example.com/j","application_ease":null}"#,
        ] {
            let err = parse_add_line(line).unwrap_err();
            assert!(
                err.to_string().contains("cannot be null"),
                "{line} produced {err}"
            );
            assert_ne!(err.to_string(), SALARY_BOUNDS_MESSAGE);
        }

        let favorite =
            parse_add_line(r#"{"url":"https://example.com/j","favorite":null}"#).unwrap_err();
        assert_eq!(favorite.to_string(), "favorite must be a boolean");

        let missing = parse_add_line(r#"{}"#).unwrap_err();
        assert!(missing.to_string().contains("url is required"), "{missing}");
        let empty = parse_add_line(r#"{"url":"   "}"#).unwrap_err();
        assert!(empty.to_string().contains("url cannot be empty"), "{empty}");
    }

    #[test]
    fn whitespace_only_lines_are_skipped_and_source_lines_still_count() {
        assert!(parse_add_line("").unwrap().is_none());
        assert!(parse_add_line("   \t  ").unwrap().is_none());

        let text = "\n  \t \n{\"url\":\"https://example.com/a\"}\n[]\n{\"url\":\"https://example.com/b\",\"favorite\":true}\n";
        let parsed = parse_add_jsonl(text);
        assert_eq!(parsed.len(), 3);

        assert_eq!(parsed[0].line, 3);
        let first = parsed[0].result.as_ref().expect("first row");
        assert_eq!(first.url, "https://example.com/a");
        assert_eq!(first.status.as_deref(), Some("wishlist"));
        assert_eq!(first.favorite, None);

        assert_eq!(parsed[1].line, 4);
        let bad = parsed[1]
            .result
            .as_ref()
            .expect_err("array is not an object");
        assert!(bad.to_string().contains("JSON object"), "{bad}");

        assert_eq!(parsed[2].line, 5);
        let second = parsed[2].result.as_ref().expect("second row");
        assert_eq!(second.favorite, Some(true));

        let only_blank = parse_add_jsonl("\n\n   \n");
        assert!(only_blank.is_empty());

        let syntax = parse_add_jsonl("not json\n{\"url\":\"https://example.com/c\"}");
        assert_eq!(syntax[0].line, 1);
        assert!(syntax[0]
            .result
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("Invalid JSON"));
        assert_eq!(syntax[1].line, 2);
        assert!(syntax[1].result.is_ok());
    }

    #[test]
    fn favorite_omitted_is_not_favorite_and_true_is_explicit() {
        let omitted = row(r#"{"url":"https://example.com/j","status":"applied","appeal":5}"#);
        assert_eq!(omitted.status.as_deref(), Some("applied"));
        assert_eq!(omitted.appeal, Some(5));
        assert_eq!(omitted.favorite, None);

        let favorite = row(r#"{"url":"https://example.com/j","favorite":true}"#);
        assert_eq!(favorite.favorite, Some(true));
        assert_eq!(favorite.status.as_deref(), Some("wishlist"));

        let favorite_false = row(r#"{"url":"https://example.com/j","favorite":false}"#);
        assert_eq!(favorite_false.favorite, Some(false));

        let wrong =
            parse_add_line(r#"{"url":"https://example.com/j","favorite":"true"}"#).unwrap_err();
        assert_eq!(wrong.to_string(), "favorite must be a boolean");
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    use clap::Parser;
    use rusqlite::{params, OptionalExtension};

    use crate::db::paths::DataPaths;
    use crate::jobs::service::create_job_from_url_with_careers;

    fn temp_db() -> (tempfile::TempDir, DataPaths, Connection) {
        let temp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let conn = Connection::open(&paths.db_path).unwrap();
        crate::db::configure_app_connection(&conn).unwrap();
        (temp, paths, conn)
    }

    fn forbid_fetch(url: String) -> std::future::Ready<AppResult<JobMetadata>> {
        panic!("metadata fetch must not run for {url}")
    }

    #[derive(Debug, PartialEq, Eq)]
    struct StoredJob {
        title: String,
        url: String,
        canonical_url: String,
        status: String,
        source: String,
        notes: Option<String>,
        description: Option<String>,
        location: Option<String>,
        is_new_from_watch: i64,
        watch_disposition: Option<String>,
        is_favorite: i64,
        created_at: String,
        updated_at: String,
    }

    fn stored_job(conn: &Connection, id: &str) -> StoredJob {
        conn.query_row(
            "SELECT title, url, canonical_url, status, source, notes, description, location,
                    is_new_from_watch, watch_disposition, is_favorite, created_at, updated_at
             FROM jobs WHERE id = ?1",
            [id],
            |row| {
                Ok(StoredJob {
                    title: row.get(0)?,
                    url: row.get(1)?,
                    canonical_url: row.get(2)?,
                    status: row.get(3)?,
                    source: row.get(4)?,
                    notes: row.get(5)?,
                    description: row.get(6)?,
                    location: row.get(7)?,
                    is_new_from_watch: row.get(8)?,
                    watch_disposition: row.get(9)?,
                    is_favorite: row.get(10)?,
                    created_at: row.get(11)?,
                    updated_at: row.get(12)?,
                })
            },
        )
        .unwrap()
    }

    fn insert_watch(conn: &Connection) -> String {
        let company_id = "co-watch";
        let job_id = "job-watch";
        let url = "https://jobs.example/roles/data-engineer";
        let canonical = normalize_canonical_url(url).unwrap();
        let timestamp = "2026-01-01T00:00:00.000Z";
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES (?1, 'Watch Co', ?2, ?2)",
            params![company_id, timestamp],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (
                id, company_id, title, url, canonical_url, status, posting_state, source,
                notes, description, location, is_new_from_watch, watch_disposition,
                is_favorite, created_at, updated_at
            ) VALUES (
                ?1, ?2, 'Data Engineer', ?3, ?4, 'interviewing', 'active', 'greenhouse',
                'keep this note', 'watch description', 'Remote', 1, 'new',
                0, ?5, '2026-01-02T00:00:00.000Z'
            )",
            params![job_id, company_id, url, canonical, timestamp],
        )
        .unwrap();
        job_id.to_string()
    }

    fn counts(conn: &Connection) -> (i64, i64, i64) {
        let jobs = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        let companies = conn
            .query_row("SELECT COUNT(*) FROM companies", [], |row| row.get(0))
            .unwrap();
        let events = conn
            .query_row("SELECT COUNT(*) FROM job_events", [], |row| row.get(0))
            .unwrap();
        (jobs, companies, events)
    }

    fn total_changes(conn: &Connection) -> i64 {
        conn.query_row("SELECT total_changes()", [], |row| row.get(0))
            .unwrap()
    }

    #[tokio::test]
    async fn existing_watch_posting_is_exists_and_unmodified() {
        let (_temp, paths, conn) = temp_db();
        let job_id = insert_watch(&conn);
        let before = stored_job(&conn, &job_id);
        let before_counts = counts(&conn);
        let changes = total_changes(&conn);
        assert!(conn.is_autocommit());

        let text = "\
{\"url\":\"https://jobs.example/roles/data-engineer?utm_source=newsletter\",\"title\":\"Different\",\"company\":\"Other\"}
{\"url\":\"https://jobs.example/roles/data-engineer\",\"title\":\"Again\",\"company\":\"Other\"}
";
        let plan = plan_add_batch(Some(&conn), text, false, false, forbid_fetch)
            .await
            .unwrap();

        assert!(!plan.abort_before_write);
        assert_eq!(plan.rows.len(), 2);
        let exists = &plan.rows[0];
        assert_eq!(exists.outcome, AddPlanOutcome::Exists);
        assert_eq!(exists.outcome.as_str(), "exists");
        assert!(exists.ok);
        assert_eq!(exists.line, 1);
        assert_eq!(exists.id.as_deref(), Some(job_id.as_str()));
        assert_eq!(exists.status.as_deref(), Some("interviewing"));
        assert_eq!(exists.watch_disposition.as_deref(), Some("new"));
        assert!(exists.error.is_none());
        assert_eq!(exists.title.as_deref(), Some("Data Engineer"));
        assert_eq!(exists.company_name.as_deref(), Some("Watch Co"));
        assert_eq!(
            exists.canonical_url.as_deref(),
            Some(before.canonical_url.as_str())
        );

        let duplicate = &plan.rows[1];
        assert_eq!(duplicate.outcome, AddPlanOutcome::DuplicateInFile);
        assert!(duplicate.ok);
        assert_eq!(duplicate.duplicate_of_line, Some(1));
        assert!(duplicate.id.is_none());
        assert!(duplicate.error.is_none());

        assert!(conn.is_autocommit());
        assert_eq!(total_changes(&conn), changes);
        assert_eq!(counts(&conn), before_counts);
        assert_eq!(stored_job(&conn, &job_id), before);
        assert!(!paths.data_dir.join("backups").exists());
        assert!(!paths.jobs_csv_path.exists());
    }

    #[tokio::test]
    async fn in_file_duplicate_references_the_earlier_source_line() {
        let (_temp, paths, conn) = temp_db();
        let changes = total_changes(&conn);
        let text = "\
{\"url\":\"https://jobs.example/roles/data-engineer?utm_source=nl\",\"title\":\"First\",\"company\":\"Acme\",\"description\":\"from row\",\"location\":\"NYC\"}

{\"url\":\"https://jobs.example/roles/data-engineer/\",\"title\":\"Second\",\"company\":\"Beta\"}
";
        let plan = plan_add_batch(Some(&conn), text, false, false, forbid_fetch)
            .await
            .unwrap();

        assert!(!plan.abort_before_write);
        assert_eq!(plan.rows.len(), 2);
        let first = &plan.rows[0];
        assert_eq!(first.line, 1);
        assert_eq!(first.outcome, AddPlanOutcome::Planned);
        assert!(first.ok);
        assert_eq!(first.title.as_deref(), Some("First"));
        assert_eq!(first.company_name.as_deref(), Some("Acme"));
        assert_eq!(first.description.as_deref(), Some("from row"));
        assert_eq!(first.location.as_deref(), Some("NYC"));
        assert_eq!(first.status.as_deref(), Some("wishlist"));
        assert!(first.row.as_ref().unwrap().favorite.is_none());

        let second = &plan.rows[1];
        assert_eq!(second.line, 3);
        assert_eq!(second.outcome, AddPlanOutcome::DuplicateInFile);
        assert_eq!(second.outcome.as_str(), "duplicate_in_file");
        assert!(second.ok);
        assert_eq!(second.duplicate_of_line, Some(1));
        assert!(second.error.is_none());
        assert!(second.title.is_none());
        assert_eq!(first.canonical_url, second.canonical_url);

        assert!(conn.is_autocommit());
        assert_eq!(total_changes(&conn), changes);
        assert_eq!(counts(&conn), (0, 0, 0));
        assert!(!paths.data_dir.join("backups").exists());
        assert!(!paths.jobs_csv_path.exists());
    }

    #[tokio::test]
    async fn fetch_is_skipped_when_title_and_company_are_both_set() {
        let (_temp, _paths, conn) = temp_db();
        let text = "\
{\"url\":\"https://example.com/jobs/engineer\",\"title\":\"Data Engineer\",\"company\":\"Acme\",\"description\":\"from the row\",\"location\":\"Remote\"}
{\"url\":\"https://example.com/jobs/blank-company\",\"title\":\"Still fetched\",\"company\":\"   \"}
";
        let calls = AtomicUsize::new(0);
        let plan = plan_add_batch(Some(&conn), text, false, false, {
            let calls = &calls;
            move |url: String| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(url, "https://example.com/jobs/blank-company");
                    Ok(JobMetadata {
                        title: Some("Page title".into()),
                        company_name: Some("Page Co".into()),
                        description: Some("Page description".into()),
                        ..Default::default()
                    })
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!plan.abort_before_write);
        let kept = &plan.rows[0];
        assert_eq!(kept.outcome, AddPlanOutcome::Planned);
        assert_eq!(kept.title.as_deref(), Some("Data Engineer"));
        assert_eq!(kept.company_name.as_deref(), Some("Acme"));
        assert_eq!(kept.description.as_deref(), Some("from the row"));
        assert_eq!(kept.location.as_deref(), Some("Remote"));

        let fetched = &plan.rows[1];
        assert_eq!(fetched.outcome, AddPlanOutcome::Planned);
        assert_eq!(fetched.title.as_deref(), Some("Still fetched"));
        assert_eq!(fetched.company_name.as_deref(), Some("Page Co"));
        assert_eq!(fetched.description.as_deref(), Some("Page description"));
        assert!(fetched.location.is_none());
        assert_eq!(counts(&conn), (0, 0, 0));
    }

    #[tokio::test]
    async fn skip_scrape_uses_url_guess_and_unknown_company_without_a_fetch() {
        let (_temp, _paths, conn) = temp_db();
        let text = "\
{\"url\":\"https://example.com/jobs/platform-engineer\",\"description\":\"Only row\",\"location\":\"Austin\"}
{\"url\":\"https://example.com/jobs/staff-engineer\",\"title\":\"Staff Engineer\",\"company\":\"   \",\"location\":\"  \"}
";
        let plan = plan_add_batch(Some(&conn), text, true, false, forbid_fetch)
            .await
            .unwrap();

        assert!(!plan.abort_before_write);
        let guessed = &plan.rows[0];
        assert_eq!(guessed.outcome, AddPlanOutcome::Planned);
        assert_eq!(
            guessed.title.as_deref(),
            Some(guess_title_from_url("https://example.com/jobs/platform-engineer").as_str())
        );
        assert_eq!(guessed.title.as_deref(), Some("Platform Engineer"));
        assert_eq!(guessed.company_name.as_deref(), Some("Unknown company"));
        assert_eq!(guessed.description.as_deref(), Some("Only row"));
        assert_eq!(guessed.location.as_deref(), Some("Austin"));

        let named = &plan.rows[1];
        assert_eq!(named.title.as_deref(), Some("Staff Engineer"));
        assert_eq!(named.company_name.as_deref(), Some("Unknown company"));
        assert!(named.description.is_none());
        assert!(named.location.is_none());
        assert_eq!(counts(&conn), (0, 0, 0));
    }

    #[tokio::test]
    async fn canonical_normalization_failure_is_failed_and_blocks_metadata() {
        let (_temp, _paths, conn) = temp_db();
        let text = "\
{\"url\":\"not a url\",\"title\":\"Nope\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/ok-role\",\"title\":\"Ok Role\",\"company\":\"Acme\",\"description\":\"keep\"}
";
        let expected = normalize_canonical_url("not a url").unwrap_err();
        let blocked = plan_add_batch(Some(&conn), text, false, false, forbid_fetch)
            .await
            .unwrap();
        assert!(blocked.abort_before_write);
        assert_eq!(blocked.rows[0].outcome, AddPlanOutcome::Failed);
        assert_eq!(blocked.rows[0].outcome.as_str(), "failed");
        assert!(!blocked.rows[0].ok);
        assert_eq!(blocked.rows[0].url, "not a url");
        assert!(blocked.rows[0].canonical_url.is_none());
        assert_eq!(blocked.rows[0].error.as_deref(), Some(expected.as_str()));
        assert_eq!(blocked.rows[1].outcome, AddPlanOutcome::Planned);
        assert!(blocked.rows[1].ok);
        assert!(
            blocked.rows[1].title.is_none(),
            "aborted plan must not resolve metadata"
        );
        assert_eq!(counts(&conn), (0, 0, 0));

        let continued = plan_add_batch(Some(&conn), text, false, true, forbid_fetch)
            .await
            .unwrap();
        assert!(!continued.abort_before_write);
        assert_eq!(continued.rows[0].outcome, AddPlanOutcome::Failed);
        assert!(!continued.rows[0].ok);
        let ready = &continued.rows[1];
        assert_eq!(ready.outcome, AddPlanOutcome::Planned);
        assert_eq!(ready.title.as_deref(), Some("Ok Role"));
        assert_eq!(ready.company_name.as_deref(), Some("Acme"));
        assert_eq!(ready.description.as_deref(), Some("keep"));
        assert!(ready.location.is_none());
    }

    #[tokio::test]
    async fn failed_fetch_is_not_a_row_error_and_falls_back_like_single_add() {
        let (_temp, _paths, conn) = temp_db();
        let text = "\
{\"url\":\"https://example.com/jobs/missing-meta\"}
{\"url\":\"https://example.com/jobs/has-meta\",\"description\":\"row desc\"}
{\"url\":\"https://example.com/jobs/manual-title\",\"title\":\"Manual title\"}
";
        let calls = AtomicUsize::new(0);
        let plan = plan_add_batch(Some(&conn), text, false, false, {
            let calls = &calls;
            move |url: String| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if url.ends_with("missing-meta") {
                        Err(AppError::from("network down"))
                    } else if url.ends_with("has-meta") {
                        Ok(JobMetadata {
                            title: Some("From page".into()),
                            company_name: Some("From Co".into()),
                            description: Some("scraped description".into()),
                            ..Default::default()
                        })
                    } else {
                        Ok(JobMetadata {
                            title: Some("Ignored page title".into()),
                            company_name: Some("Fetched Co".into()),
                            description: Some("scraped".into()),
                            ..Default::default()
                        })
                    }
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(!plan.abort_before_write);
        let missing = &plan.rows[0];
        assert_eq!(missing.outcome, AddPlanOutcome::Planned);
        assert!(missing.ok);
        assert!(missing.error.is_none());
        assert_eq!(
            missing.title.as_deref(),
            Some(guess_title_from_url("https://example.com/jobs/missing-meta").as_str())
        );
        assert!(missing.company_name.is_none());
        assert!(missing.description.is_none());

        let from_page = &plan.rows[1];
        assert_eq!(from_page.title.as_deref(), Some("From page"));
        assert_eq!(from_page.company_name.as_deref(), Some("From Co"));
        assert_eq!(from_page.description.as_deref(), Some("row desc"));

        let manual = &plan.rows[2];
        assert_eq!(manual.title.as_deref(), Some("Manual title"));
        assert_eq!(manual.company_name.as_deref(), Some("Fetched Co"));
        assert_eq!(manual.description.as_deref(), Some("scraped"));
        assert_eq!(counts(&conn), (0, 0, 0));
    }

    #[tokio::test]
    async fn parse_errors_stay_per_row_and_do_not_need_sqlite_without_continue() {
        let text = "\
{\"url\":\"https://example.com/a\",\"title\":\"A\",\"company\":\"Acme\",\"appeal\":4}

{\"nope\":1}
{\"url\":\"https://example.com/b\",\"title\":\"B\",\"company\":\"Beta\"}
";
        assert!(!batch_add_needs_database(text, false));
        assert!(batch_add_needs_database(text, true));
        assert!(!batch_add_needs_database("\n  \n", false));
        assert!(batch_add_needs_database(
            "{\"url\":\"https://example.com/a\"}\n",
            false
        ));

        let blocked = plan_add_batch(None, text, false, false, forbid_fetch)
            .await
            .unwrap();
        assert!(blocked.abort_before_write);
        assert_eq!(blocked.rows.len(), 3);
        assert_eq!(blocked.rows[0].line, 1);
        assert_eq!(blocked.rows[0].outcome, AddPlanOutcome::Planned);
        assert!(blocked.rows[0].title.is_none());
        assert_eq!(blocked.rows[1].line, 3);
        assert_eq!(blocked.rows[1].outcome, AddPlanOutcome::Failed);
        assert!(!blocked.rows[1].ok);
        assert!(blocked.rows[1]
            .error
            .as_ref()
            .unwrap()
            .contains("Unknown field"));
        assert_eq!(blocked.rows[2].line, 4);
        assert_eq!(blocked.rows[2].outcome, AddPlanOutcome::Planned);

        let (_temp, _paths, conn) = temp_db();
        let changes = total_changes(&conn);
        let continued = plan_add_batch(Some(&conn), text, false, true, forbid_fetch)
            .await
            .unwrap();
        assert!(!continued.abort_before_write);
        assert_eq!(continued.rows[0].outcome, AddPlanOutcome::Planned);
        assert_eq!(continued.rows[0].title.as_deref(), Some("A"));
        assert_eq!(continued.rows[0].row.as_ref().unwrap().appeal, Some(4));
        assert_eq!(continued.rows[1].outcome, AddPlanOutcome::Failed);
        assert_eq!(continued.rows[2].title.as_deref(), Some("B"));
        assert_eq!(continued.rows[2].company_name.as_deref(), Some("Beta"));
        assert!(conn.is_autocommit());
        assert_eq!(total_changes(&conn), changes);
        assert_eq!(counts(&conn), (0, 0, 0));
    }

    #[tokio::test]
    async fn cli_file_plans_an_existing_watch_without_writing() {
        let (temp, paths, conn) = temp_db();
        let job_id = insert_watch(&conn);
        let before = stored_job(&conn, &job_id);
        drop(conn);

        let file = temp.path().join("keepers.jsonl");
        std::fs::write(
            &file,
            "{\"url\":\"https://jobs.example/roles/data-engineer?utm_source=newsletter\",\"title\":\"Different\",\"company\":\"Other\"}\n",
        )
        .unwrap();
        let cli = crate::cli::args::Cli::try_parse_from([
            "job-tracker",
            "--data-dir",
            paths.data_dir.to_str().unwrap(),
            "add",
            "--file",
            file.to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let code = crate::cli::run_cli(cli)
            .await
            .expect("planning must not error");
        assert_eq!(code, 0);

        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(stored_job(&conn, &job_id), before);
        assert_eq!(counts(&conn), (1, 1, 0));
        assert!(!paths.data_dir.join("backups").exists());
        assert!(!paths.jobs_csv_path.exists());
    }

    fn write_options(continue_on_error: bool, no_backup: bool) -> AddBatchOptions {
        AddBatchOptions {
            skip_scrape: false,
            dry_run: false,
            continue_on_error,
            no_backup,
            json: true,
            quiet: true,
        }
    }

    fn reset_batch_counters() {
        crate::cli::handlers::reset_csv_sync_count();
        crate::cli::handlers::reset_backup_count();
    }

    async fn run_batch(
        paths: &crate::db::paths::DataPaths,
        text: &str,
        options: AddBatchOptions,
    ) -> AppResult<()> {
        execute_add_batch(paths, text, options, forbid_fetch).await
    }

    fn summary_after(result: AppResult<()>) -> (AppResult<()>, serde_json::Value) {
        let summary = take_add_batch_summary().expect("add batch summary");
        (result, summary)
    }

    fn backup_db_count(paths: &crate::db::paths::DataPaths) -> usize {
        let dir = paths.data_dir.join("backups");
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|entry| {
                crate::cli::handlers::is_cli_backup_file_name(&entry.file_name().to_string_lossy())
            })
            .count()
    }

    fn favorite_by_title(conn: &Connection, title: &str) -> Option<i64> {
        conn.query_row(
            "SELECT is_favorite FROM jobs WHERE title = ?1",
            [title],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
    }

    #[tokio::test]
    async fn three_row_add_takes_one_backup_and_refreshes_csv_once() {
        let (_temp, paths, conn) = temp_db();
        drop(conn);
        reset_batch_counters();
        let text = "\
{\"url\":\"https://example.com/jobs/batch-a\",\"title\":\"Alpha role\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/batch-b\",\"title\":\"Beta role\",\"company\":\"Acme\",\"appeal\":4,\"applicationEase\":2,\"salaryMin\":100000,\"salaryMax\":150000}
{\"url\":\"https://example.com/jobs/batch-c\",\"title\":\"Gamma role\",\"company\":\"Beta\"}
";
        let (result, summary) =
            summary_after(run_batch(&paths, text, write_options(false, false)).await);
        result.expect("three-row add");
        assert_eq!(summary["added"], 3);
        assert_eq!(summary["skipped"], 0);
        assert_eq!(summary["failed"], 0);
        assert_eq!(summary["dryRun"], false);
        assert!(summary["backupPath"].is_string());
        assert!(summary["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["outcome"] == "added" && row["ok"] == true));

        assert_eq!(crate::cli::handlers::backup_count(), 1);
        assert_eq!(crate::cli::handlers::csv_sync_count(), 1);
        assert_eq!(backup_db_count(&paths), 1);
        let backup = std::fs::read_dir(paths.data_dir.join("backups"))
            .unwrap()
            .flatten()
            .find(|entry| {
                crate::cli::handlers::is_cli_backup_file_name(&entry.file_name().to_string_lossy())
            })
            .unwrap()
            .path();
        let snapshot = Connection::open(backup).unwrap();
        assert_eq!(
            counts(&snapshot).0,
            0,
            "backup must be the pre-insert database"
        );

        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(counts(&conn).0, 3);
        for title in ["Alpha role", "Beta role", "Gamma role"] {
            assert_eq!(favorite_by_title(&conn, title), Some(0), "{title}");
        }
        let scores: (Option<i64>, Option<i64>, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT appeal, application_ease, salary_min, salary_max FROM jobs WHERE title = 'Beta role'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(scores, (Some(4), Some(2), Some(100_000), Some(150_000)));
        let csv = std::fs::read_to_string(&paths.jobs_csv_path).unwrap();
        assert!(
            csv.contains("Alpha role") && csv.contains("Beta role") && csv.contains("Gamma role")
        );
    }

    #[tokio::test]
    async fn all_exists_batch_takes_no_backup_and_does_not_refresh_csv() {
        let (_temp, paths, conn) = temp_db();
        create_job_from_url_with_careers(
            &conn,
            "https://example.com/jobs/have-1",
            "Have One",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        create_job_from_url_with_careers(
            &conn,
            "https://example.com/jobs/have-2",
            "Have Two",
            Some("Beta"),
            Some("interviewing"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let before = counts(&conn);
        let updated: String = conn
            .query_row(
                "SELECT GROUP_CONCAT(updated_at) FROM (SELECT updated_at FROM jobs ORDER BY title)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        crate::jobs::csv::export_jobs_csv(&conn, &paths.jobs_csv_path, None).unwrap();
        let csv_before = std::fs::read(&paths.jobs_csv_path).unwrap();
        drop(conn);
        reset_batch_counters();

        let text = "\
{\"url\":\"https://example.com/jobs/have-1?utm_source=newsletter\",\"title\":\"Different\",\"company\":\"Other\"}
{\"url\":\"https://example.com/jobs/have-2\",\"title\":\"Again\",\"company\":\"Other\"}
{\"url\":\"https://example.com/jobs/have-1\",\"title\":\"Dup\",\"company\":\"Other\"}
";
        let (result, summary) =
            summary_after(run_batch(&paths, text, write_options(false, false)).await);
        result.expect("exists batch is not a failure");
        assert_eq!(summary["added"], 0);
        assert_eq!(summary["skipped"], 3);
        assert_eq!(summary["failed"], 0);
        assert!(summary["backupPath"].is_null());
        let outcomes: Vec<&str> = summary["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["outcome"].as_str().unwrap())
            .collect();
        assert_eq!(outcomes, ["exists", "exists", "duplicate_in_file"]);
        assert_eq!(summary["results"][2]["error"], "duplicate of line 1");
        assert_eq!(summary["results"][2]["ok"], true);
        assert_eq!(crate::cli::handlers::backup_count(), 0);
        assert_eq!(crate::cli::handlers::csv_sync_count(), 0);
        assert_eq!(backup_db_count(&paths), 0);
        assert!(!paths.data_dir.join("backups").exists());
        assert_eq!(std::fs::read(&paths.jobs_csv_path).unwrap(), csv_before);

        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(counts(&conn), before);
        let updated_after: String = conn
            .query_row(
                "SELECT GROUP_CONCAT(updated_at) FROM (SELECT updated_at FROM jobs ORDER BY title)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(updated_after, updated);
    }

    #[tokio::test]
    async fn parse_error_takes_no_backup_and_does_not_open_a_transaction() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::db::paths::DataPaths::from_data_dir(temp.path().join("fresh"));
        reset_batch_counters();
        let text = "\
{\"url\":\"https://example.com/jobs/new-a\",\"title\":\"Alpha\",\"company\":\"Acme\"}
[
{\"url\":\"https://example.com/jobs/new-b\",\"title\":\"Beta\",\"company\":\"Beta\"}
";
        let error = run_batch(&paths, text, write_options(false, false))
            .await
            .expect_err("parse error fails the batch");
        let parts = error.code_parts();
        assert_eq!(parts.code, crate::cli::BATCH_UPDATE_FAILED_CODE);
        assert_eq!(parts.category, "summary");
        assert!(crate::cli::suppresses_followup_json_error(&parts.code));
        let summary = take_add_batch_summary().unwrap();
        assert_eq!(summary["added"], 0);
        assert_eq!(summary["failed"], 3);
        assert_eq!(summary["results"][1]["outcome"], "failed");
        assert_eq!(summary["results"][1]["line"], 2);
        let origin = summary["results"][1]["error"].as_str().unwrap();
        assert!(origin.contains("Invalid JSON"), "{origin}");
        for index in [0, 2] {
            let row = &summary["results"][index];
            assert_eq!(row["outcome"], "not_applied");
            assert_eq!(row["ok"], false);
            assert!(row["line"].is_number());
            assert!(row["url"].as_str().is_some_and(|url| !url.is_empty()));
            assert!(row.get("status").is_some());
            assert!(row.get("title").is_some());
            assert!(row.get("companyName").is_some());
            assert!(row.get("watchDisposition").is_none());
            let message = row["error"].as_str().unwrap();
            assert!(
                message.starts_with("not applied because another row failed: "),
                "{message}"
            );
            assert!(message.ends_with(origin), "{message}");
        }
        assert!(!paths.db_path.exists());
        assert!(!paths.data_dir.join("backups").exists());
        assert_eq!(crate::cli::handlers::backup_count(), 0);
        assert_eq!(crate::cli::handlers::csv_sync_count(), 0);
    }

    #[tokio::test]
    async fn in_transaction_failure_rolls_back_keeps_backup_and_reports_added_zero() {
        let (_temp, paths, conn) = temp_db();
        let (seed, _) = create_job_from_url_with_careers(
            &conn,
            "https://example.com/jobs/seed-stable",
            "Seed role",
            Some("Seed Co"),
            Some("wishlist"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let seed_updated = seed.updated_at.clone();
        crate::jobs::csv::export_jobs_csv(&conn, &paths.jobs_csv_path, None).unwrap();
        let csv_before = std::fs::read(&paths.jobs_csv_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_marked_insert BEFORE INSERT ON jobs
             WHEN NEW.url LIKE '%/roll-fail%'
             BEGIN
               SELECT RAISE(ABORT, 'marked insert rejected');
             END;",
        )
        .unwrap();
        drop(conn);
        reset_batch_counters();

        let text = "\
{\"url\":\"https://example.com/jobs/roll-ok\",\"title\":\"Keep role\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/roll-fail\",\"title\":\"Bad role\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/roll-later\",\"title\":\"Later role\",\"company\":\"Acme\"}
";
        let error = run_batch(&paths, text, write_options(false, false))
            .await
            .expect_err("all-or-nothing failure");
        assert_eq!(
            error.code_parts().code,
            crate::cli::BATCH_UPDATE_FAILED_CODE
        );
        assert_eq!(error.code_parts().category, "summary");
        let summary = take_add_batch_summary().unwrap();
        assert_eq!(summary["added"], 0);
        assert_eq!(summary["failed"], 3);
        assert!(summary["backupPath"].is_string());
        let kept = summary["results"][0]["error"].as_str().unwrap();
        assert!(
            kept.starts_with("rolled back because a later row failed: "),
            "{kept}"
        );
        assert!(kept.contains("marked insert rejected"), "{kept}");
        assert_eq!(summary["results"][0]["outcome"], "not_applied");
        assert_eq!(summary["results"][0]["ok"], false);
        assert!(summary["results"][0]["url"].as_str().is_some());
        assert_eq!(summary["results"][0]["line"], 1);
        let failed = summary["results"][1]["error"].as_str().unwrap();
        assert_eq!(summary["results"][1]["outcome"], "failed");
        assert_eq!(summary["results"][1]["ok"], false);
        assert!(failed.contains("marked insert rejected"), "{failed}");
        let later = summary["results"][2]["error"].as_str().unwrap();
        assert_eq!(summary["results"][2]["outcome"], "not_applied");
        assert_eq!(summary["results"][2]["ok"], false);
        assert!(
            later.starts_with("not applied because another row failed: "),
            "{later}"
        );
        assert_eq!(crate::cli::handlers::backup_count(), 1);
        assert_eq!(crate::cli::handlers::csv_sync_count(), 0);
        assert_eq!(std::fs::read(&paths.jobs_csv_path).unwrap(), csv_before);
        assert_eq!(backup_db_count(&paths), 1);

        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(counts(&conn).0, 1);
        assert_eq!(favorite_by_title(&conn, "Seed role"), Some(0));
        assert!(favorite_by_title(&conn, "Keep role").is_none());
        assert!(favorite_by_title(&conn, "Bad role").is_none());
        assert!(favorite_by_title(&conn, "Later role").is_none());
        let updated: String = conn
            .query_row(
                "SELECT updated_at FROM jobs WHERE id = ?1",
                [seed.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(updated, seed_updated);

        let backup = std::fs::read_dir(paths.data_dir.join("backups"))
            .unwrap()
            .flatten()
            .find(|entry| {
                crate::cli::handlers::is_cli_backup_file_name(&entry.file_name().to_string_lossy())
            })
            .unwrap()
            .path();
        let snapshot = Connection::open(backup).unwrap();
        assert_eq!(counts(&snapshot).0, 1);
    }

    #[tokio::test]
    async fn continue_on_error_commits_the_good_rows() {
        let (_temp, paths, conn) = temp_db();
        conn.execute_batch(
            "CREATE TRIGGER reject_marked_insert BEFORE INSERT ON jobs
             WHEN NEW.url LIKE '%/roll-fail%'
             BEGIN
               SELECT RAISE(ABORT, 'marked insert rejected');
             END;",
        )
        .unwrap();
        drop(conn);
        reset_batch_counters();
        let text = "\
{\"url\":\"https://example.com/jobs/roll-ok\",\"title\":\"Keep role\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/roll-fail\",\"title\":\"Bad role\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/roll-later\",\"title\":\"Later role\",\"company\":\"Acme\"}
";
        let error = run_batch(&paths, text, write_options(true, false))
            .await
            .expect_err("the bad row still fails the command");
        assert_eq!(error.code_parts().category, "summary");
        let summary = take_add_batch_summary().unwrap();
        assert_eq!(summary["added"], 2);
        assert_eq!(summary["failed"], 1);
        assert_eq!(summary["skipped"], 0);
        assert_eq!(summary["results"][0]["outcome"], "added");
        assert_eq!(summary["results"][1]["outcome"], "failed");
        assert_eq!(summary["results"][2]["outcome"], "added");
        assert_eq!(crate::cli::handlers::backup_count(), 1);
        assert_eq!(crate::cli::handlers::csv_sync_count(), 1);
        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(favorite_by_title(&conn, "Keep role"), Some(0));
        assert!(favorite_by_title(&conn, "Bad role").is_none());
        assert_eq!(favorite_by_title(&conn, "Later role"), Some(0));
        let csv = std::fs::read_to_string(&paths.jobs_csv_path).unwrap();
        assert!(csv.contains("Keep role") && csv.contains("Later role"));
        assert!(!csv.contains("Bad role"));
    }

    #[tokio::test]
    async fn no_backup_creates_none() {
        let (_temp, paths, conn) = temp_db();
        drop(conn);
        reset_batch_counters();
        let text = "\
{\"url\":\"https://example.com/jobs/plain-a\",\"title\":\"Plain A\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/plain-b\",\"title\":\"Plain B\",\"company\":\"Acme\"}
";
        let (result, summary) =
            summary_after(run_batch(&paths, text, write_options(false, true)).await);
        result.expect("no-backup add");
        assert_eq!(summary["added"], 2);
        assert!(summary["backupPath"].is_null());
        assert_eq!(crate::cli::handlers::backup_count(), 0);
        assert_eq!(crate::cli::handlers::csv_sync_count(), 1);
        assert!(!paths.data_dir.join("backups").exists());
        assert_eq!(counts(&Connection::open(&paths.db_path).unwrap()).0, 2);
    }

    #[tokio::test]
    async fn duplicate_of_a_failed_insert_is_added_when_continuing() {
        let (_temp, paths, conn) = temp_db();
        conn.execute_batch(
            "CREATE TRIGGER reject_marked_insert BEFORE INSERT ON jobs
             WHEN NEW.url LIKE '%roll-fail%'
             BEGIN
               SELECT RAISE(ABORT, 'marked insert rejected');
             END;",
        )
        .unwrap();
        drop(conn);
        reset_batch_counters();
        // The raw URL carries the trigger marker. Its canonical form does not,
        // so the later row is the same posting but can be inserted.
        let text = "{\"url\":\"https://example.com/jobs/keep?utm_source=roll-fail\",\"title\":\"From page\",\"company\":\"Acme\",\"description\":\"Scraped\",\"location\":\"Remote\"}
{\"url\":\"https://example.com/jobs/keep\",\"appeal\":4}
";
        let error = run_batch(&paths, text, write_options(true, true))
            .await
            .expect_err("the first copy still fails");
        assert_eq!(error.code_parts().category, "summary");
        let summary = take_add_batch_summary().unwrap();
        assert_eq!(summary["added"], 1);
        assert_eq!(summary["skipped"], 0);
        assert_eq!(summary["failed"], 1);
        assert_eq!(summary["results"][0]["outcome"], "failed");
        assert!(summary["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("marked insert rejected"));
        assert_eq!(summary["results"][1]["outcome"], "added");
        assert_eq!(summary["results"][1]["ok"], true);
        assert_eq!(summary["results"][1]["title"], "From page");
        assert_eq!(summary["results"][1]["companyName"], "Acme");
        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(counts(&conn).0, 1);
        let stored: (String, String, Option<String>, Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT title, c.name, description, location, appeal
                 FROM jobs j JOIN companies c ON c.id = j.company_id",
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
        assert_eq!(
            stored,
            (
                "From page".to_string(),
                "Acme".to_string(),
                Some("Scraped".to_string()),
                Some("Remote".to_string()),
                Some(4)
            )
        );
    }

    #[tokio::test]
    async fn rolled_back_duplicate_is_not_reported_as_skipped() {
        let (_temp, paths, conn) = temp_db();
        conn.execute_batch(
            "CREATE TRIGGER reject_marked_insert BEFORE INSERT ON jobs
             WHEN NEW.url LIKE '%/roll-fail%'
             BEGIN
               SELECT RAISE(ABORT, 'marked insert rejected');
             END;",
        )
        .unwrap();
        drop(conn);
        reset_batch_counters();
        let text = "{\"url\":\"https://example.com/jobs/keep\",\"title\":\"Keep role\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/keep?utm_source=newsletter\",\"title\":\"Dup\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/roll-fail\",\"title\":\"Bad role\",\"company\":\"Acme\"}
";
        let error = run_batch(&paths, text, write_options(false, true))
            .await
            .expect_err("all-or-nothing failure");
        let summary = take_add_batch_summary().unwrap();
        assert_eq!(summary["added"], 0);
        assert_eq!(summary["skipped"], 0);
        assert_eq!(summary["failed"], 3);
        assert_eq!(summary["results"][0]["outcome"], "not_applied");
        assert_eq!(summary["results"][0]["ok"], false);
        assert!(summary["results"][0]["error"]
            .as_str()
            .unwrap()
            .starts_with("rolled back because a later row failed: "));
        assert_eq!(summary["results"][1]["outcome"], "not_applied");
        assert_eq!(summary["results"][1]["ok"], false);
        assert!(
            summary["results"][1]["error"]
                .as_str()
                .unwrap()
                .starts_with("not applied because another row failed: "),
            "{}",
            summary["results"][1]["error"]
        );
        assert_eq!(summary["results"][2]["outcome"], "failed");
        assert_eq!(counts(&Connection::open(&paths.db_path).unwrap()).0, 0);
        let _ = error;
    }

    #[tokio::test]
    async fn duplicate_of_an_existing_job_stays_skipped_when_a_later_row_rolls_back() {
        let (_temp, paths, conn) = temp_db();
        create_job_from_url_with_careers(
            &conn,
            "https://example.com/jobs/have",
            "Have role",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_marked_insert BEFORE INSERT ON jobs
             WHEN NEW.url LIKE '%/roll-fail%'
             BEGIN
               SELECT RAISE(ABORT, 'marked insert rejected');
             END;",
        )
        .unwrap();
        drop(conn);
        reset_batch_counters();
        let text = "{\"url\":\"https://example.com/jobs/have?utm_source=x\",\"title\":\"Ignored\",\"company\":\"Other\"}
{\"url\":\"https://example.com/jobs/have\",\"title\":\"Again\",\"company\":\"Other\"}
{\"url\":\"https://example.com/jobs/roll-fail\",\"title\":\"Bad role\",\"company\":\"Acme\"}
";
        let _error = run_batch(&paths, text, write_options(false, true))
            .await
            .expect_err("later insert fails the batch");
        let summary = take_add_batch_summary().unwrap();
        assert_eq!(summary["added"], 0);
        assert_eq!(summary["skipped"], 2);
        assert_eq!(summary["failed"], 1);
        assert_eq!(summary["results"][0]["outcome"], "exists");
        assert_eq!(summary["results"][0]["ok"], true);
        assert_eq!(summary["results"][1]["outcome"], "duplicate_in_file");
        assert_eq!(summary["results"][1]["ok"], true);
        assert_eq!(summary["results"][1]["error"], "duplicate of line 1");
        assert_eq!(summary["results"][2]["outcome"], "failed");
        assert_eq!(counts(&Connection::open(&paths.db_path).unwrap()).0, 1);
    }

    #[tokio::test]
    async fn favorite_error_rolls_back_that_row_and_omitted_favorite_stays_unset() {
        let (_temp, paths, conn) = temp_db();
        conn.execute_batch(
            "CREATE TRIGGER reject_favorite BEFORE UPDATE OF is_favorite ON jobs
             BEGIN
               SELECT RAISE(ABORT, 'favorite rejected');
             END;",
        )
        .unwrap();
        drop(conn);
        reset_batch_counters();
        let text = "\
{\"url\":\"https://example.com/jobs/fav-keep\",\"title\":\"Kept role\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/fav-bad\",\"title\":\"Favored role\",\"company\":\"Acme\",\"favorite\":true}
";
        let error = run_batch(&paths, text, write_options(true, false))
            .await
            .expect_err("favorite error fails the row");
        assert_eq!(
            error.code_parts().code,
            crate::cli::BATCH_UPDATE_FAILED_CODE
        );
        let summary = take_add_batch_summary().unwrap();
        assert_eq!(summary["added"], 1);
        assert_eq!(summary["failed"], 1);
        assert_eq!(summary["results"][0]["outcome"], "added");
        assert_eq!(summary["results"][1]["outcome"], "failed");
        let message = summary["results"][1]["error"].as_str().unwrap();
        assert!(message.contains("favorite rejected"), "{message}");
        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(favorite_by_title(&conn, "Kept role"), Some(0));
        assert!(
            favorite_by_title(&conn, "Favored role").is_none(),
            "favorite failure must not keep the insert"
        );
        conn.execute_batch("DROP TRIGGER reject_favorite").unwrap();
        drop(conn);

        reset_batch_counters();
        let omitted = "\
{\"url\":\"https://example.com/jobs/omit\",\"title\":\"Omitted role\",\"company\":\"Acme\",\"appeal\":5,\"applicationEase\":3}
{\"url\":\"https://example.com/jobs/fav-false\",\"title\":\"False role\",\"company\":\"Acme\",\"favorite\":false}
";
        let (result, summary) =
            summary_after(run_batch(&paths, omitted, write_options(false, false)).await);
        result.expect("omitted favorite is not an error");
        assert_eq!(summary["added"], 2);
        assert_eq!(summary["failed"], 0);
        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(favorite_by_title(&conn, "Omitted role"), Some(0));
        assert_eq!(favorite_by_title(&conn, "False role"), Some(0));
        let appeal: Option<i64> = conn
            .query_row(
                "SELECT appeal FROM jobs WHERE title = 'Omitted role'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(appeal, Some(5));
    }

    #[tokio::test]
    async fn late_already_tracked_error_is_exists_not_failed() {
        let (_temp, _paths, conn) = temp_db();
        create_job_from_url_with_careers(
            &conn,
            "https://example.com/jobs/late",
            "Already",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let text = "{\"url\":\"https://example.com/jobs/late?utm_source=x\",\"title\":\"Other\",\"company\":\"Other\"}\n";
        let plan = plan_add_batch(None, text, false, false, forbid_fetch)
            .await
            .unwrap();
        assert_eq!(plan.rows[0].outcome, AddPlanOutcome::Planned);
        let applied = super::insert_planned_row(&conn, &plan.rows[0]).unwrap();
        assert_eq!(applied.outcome, "exists");
        assert!(applied.id.is_some());
        assert_eq!(applied.watch_disposition, None);
        assert_eq!(counts(&conn).0, 1);
    }

    #[test]
    fn human_output_is_one_line_per_row_plus_totals_and_quiet_json_is_only_the_summary() {
        let results = vec![
            AddRowResult {
                ok: true,
                line: 1,
                url: "https://example.com/a".into(),
                outcome: "planned".into(),
                id: None,
                status: Some("wishlist".into()),
                title: Some("A".into()),
                company_name: Some("Acme".into()),
                watch_disposition: None,
                error: None,
            },
            AddRowResult {
                ok: true,
                line: 2,
                url: "https://example.com/b".into(),
                outcome: "exists".into(),
                id: Some("job-b".into()),
                status: Some("wishlist".into()),
                title: Some("B".into()),
                company_name: Some("Beta".into()),
                watch_disposition: Some("new".into()),
                error: None,
            },
            AddRowResult {
                ok: false,
                line: 4,
                url: "https://example.com/c".into(),
                outcome: "not_applied".into(),
                id: None,
                status: None,
                title: None,
                company_name: None,
                watch_disposition: None,
                error: Some("not applied because another row failed: Unknown field 'nope'".into()),
            },
        ];
        let summary = summarize(true, None, results);
        assert_eq!(summary.added, 0);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.failed, 1);
        assert!(summary.dry_run);
        assert!(summary.backup_path.is_none());
        let lines = format_add_summary_lines(&summary);
        assert_eq!(
            lines,
            vec![
                "1 planned https://example.com/a".to_string(),
                "2 exists https://example.com/b".to_string(),
                "4 not_applied https://example.com/c — not applied because another row failed: Unknown field 'nope'"
                    .to_string(),
                "added 0, skipped 1, failed 1".to_string(),
            ]
        );
        let value = serde_json::to_value(&summary).unwrap();
        assert!(value["results"][0].get("watchDisposition").is_none());
        assert_eq!(value["results"][1]["watchDisposition"], "new");
        assert!(value["results"][2].get("watchDisposition").is_none());
        assert!(value["results"][0]["error"].is_null());
        assert!(value["results"][0]["id"].is_null());

        let error = emit_add_summary(
            summary.clone(),
            Some("Unknown field 'nope'".into()),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(
            error.code_parts().code,
            crate::cli::BATCH_UPDATE_FAILED_CODE
        );
        assert_eq!(error.code_parts().category, "summary");
        assert_eq!(take_add_human().as_deref(), Some(lines.join("\n").as_str()));

        let error =
            emit_add_summary(summary, Some("Unknown field 'nope'".into()), true, true).unwrap_err();
        assert_eq!(error.code_parts().category, "summary");
        assert!(crate::cli::suppresses_followup_json_error(
            &error.code_parts().code
        ));
        assert!(
            take_add_human().is_none(),
            "--quiet --json prints only the summary object"
        );
        assert_eq!(take_add_batch_summary().unwrap()["failed"], 1);

        emit_add_summary(summarize(false, None, Vec::new()), None, false, true)
            .expect("quiet success");
        assert!(take_add_human().is_none());
        emit_add_summary(summarize(false, None, Vec::new()), None, false, false)
            .expect("empty human summary");
        assert_eq!(
            take_add_human().as_deref(),
            Some("added 0, skipped 0, failed 0")
        );
    }

    #[tokio::test]
    async fn empty_or_whitespace_file_exits_zero_without_opening_sqlite() {
        for text in ["", "\n", "   \n\t \n", "\r\n \r\n"] {
            let temp = tempfile::tempdir().unwrap();
            let paths = DataPaths::from_data_dir(temp.path().join("fresh"));
            reset_batch_counters();
            for dry_run in [false, true] {
                let mut options = write_options(false, false);
                options.dry_run = dry_run;
                let (result, summary) = summary_after(run_batch(&paths, text, options).await);
                result.expect("empty file exits 0");
                assert_eq!(summary["dryRun"], dry_run);
                assert_eq!(summary["added"], 0);
                assert_eq!(summary["skipped"], 0);
                assert_eq!(summary["failed"], 0);
                assert!(summary["backupPath"].is_null());
                assert_eq!(summary["results"].as_array().unwrap().len(), 0);
                assert!(
                    take_add_human().is_none(),
                    "quiet json must not add a human totals line"
                );
            }
            assert!(!paths.db_path.exists(), "sqlite opened for {text:?}");
            assert!(!paths.jobs_csv_path.exists());
            assert!(!paths.data_dir.join("backups").exists());
            assert_eq!(crate::cli::handlers::backup_count(), 0);
            assert_eq!(crate::cli::handlers::csv_sync_count(), 0);
        }
    }

    #[tokio::test]
    async fn dry_run_reports_planned_and_writes_nothing() {
        let (_temp, paths, conn) = temp_db();
        let watch_id = insert_watch(&conn);
        let (tracked, _) = create_job_from_url_with_careers(
            &conn,
            "https://example.com/jobs/already",
            "Tracked role",
            Some("Tracked Co"),
            Some("applied"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let watch_before = stored_job(&conn, &watch_id);
        let tracked_before = stored_job(&conn, &tracked.id);
        crate::jobs::csv::export_jobs_csv(&conn, &paths.jobs_csv_path, None).unwrap();
        let csv_before = std::fs::read(&paths.jobs_csv_path).unwrap();
        let before_counts = counts(&conn);
        drop(conn);
        reset_batch_counters();

        let text = "\
{\"url\":\"https://example.com/jobs/brand-new\",\"title\":\"New role\",\"company\":\"Acme\",\"status\":\"interviewing\"}
{\"url\":\"https://jobs.example/roles/data-engineer?utm_source=x\",\"title\":\"Ignored\",\"company\":\"Nope\"}
{\"url\":\"https://example.com/jobs/already?utm_source=y\",\"title\":\"Ignored\",\"company\":\"Nope\"}
{\"url\":\"https://example.com/jobs/brand-new\",\"title\":\"Dup\",\"company\":\"Acme\"}
";
        let mut options = write_options(false, false);
        options.dry_run = true;
        let (result, summary) = summary_after(run_batch(&paths, text, options).await);
        result.expect("dry-run is not a failure");
        assert_eq!(summary["dryRun"], true);
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["added"], 0);
        assert_eq!(summary["skipped"], 3);
        assert_eq!(summary["failed"], 0);

        let results = summary["results"].as_array().unwrap();
        assert_eq!(results[0]["outcome"], "planned");
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[0]["line"], 1);
        assert_eq!(results[0]["url"], "https://example.com/jobs/brand-new");
        assert!(results[0]["id"].is_null());
        assert_eq!(results[0]["status"], "interviewing");
        assert_eq!(results[0]["title"], "New role");
        assert_eq!(results[0]["companyName"], "Acme");
        assert!(results[0]["error"].is_null());
        assert!(results[0].get("watchDisposition").is_none());

        assert_eq!(results[1]["outcome"], "exists");
        assert_eq!(results[1]["ok"], true);
        assert_eq!(results[1]["id"], watch_id);
        assert_eq!(results[1]["status"], "interviewing");
        assert_eq!(results[1]["title"], "Data Engineer");
        assert_eq!(results[1]["companyName"], "Watch Co");
        assert_eq!(results[1]["watchDisposition"], "new");
        assert!(results[1]["error"].is_null());

        assert_eq!(results[2]["outcome"], "exists");
        assert_eq!(results[2]["ok"], true);
        assert_eq!(results[2]["id"], tracked.id);
        assert_eq!(results[2]["status"], "applied");
        assert_eq!(results[2]["title"], "Tracked role");
        assert_eq!(results[2]["companyName"], "Tracked Co");
        assert!(
            results[2].get("watchDisposition").is_none(),
            "omit watchDisposition when the job has none"
        );

        assert_eq!(results[3]["outcome"], "duplicate_in_file");
        assert_eq!(results[3]["ok"], true);
        assert_eq!(results[3]["line"], 4);
        assert_eq!(results[3]["error"], "duplicate of line 1");
        assert!(results[3].get("watchDisposition").is_none());

        assert_eq!(crate::cli::handlers::backup_count(), 0);
        assert_eq!(crate::cli::handlers::csv_sync_count(), 0);
        assert_eq!(backup_db_count(&paths), 0);
        assert_eq!(std::fs::read(&paths.jobs_csv_path).unwrap(), csv_before);
        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(counts(&conn), before_counts);
        assert_eq!(stored_job(&conn, &watch_id), watch_before);
        assert_eq!(stored_job(&conn, &tracked.id), tracked_before);
        assert!(favorite_by_title(&conn, "New role").is_none());
    }

    #[tokio::test]
    async fn dry_run_on_a_missing_database_plans_without_creating_sqlite() {
        let temp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp.path().join("fresh"));
        reset_batch_counters();
        let text =
            "{\"url\":\"https://example.com/jobs/solo\",\"title\":\"Solo\",\"company\":\"Acme\"}\n";
        let mut options = write_options(false, false);
        options.dry_run = true;
        let (result, summary) = summary_after(run_batch(&paths, text, options).await);
        result.expect("dry-run of a new posting");
        assert_eq!(summary["dryRun"], true);
        assert!(summary["backupPath"].is_null());
        assert_eq!(summary["added"], 0);
        assert_eq!(summary["skipped"], 0);
        assert_eq!(summary["failed"], 0);
        assert_eq!(summary["results"][0]["outcome"], "planned");
        assert_eq!(summary["results"][0]["title"], "Solo");
        assert_eq!(summary["results"][0]["companyName"], "Acme");
        assert_eq!(summary["results"][0]["status"], "wishlist");
        assert!(!paths.db_path.exists());
        assert!(!paths.jobs_csv_path.exists());
        assert!(!paths.data_dir.join("backups").exists());
        assert_eq!(crate::cli::handlers::backup_count(), 0);
        assert_eq!(crate::cli::handlers::csv_sync_count(), 0);
    }

    #[tokio::test]
    async fn dry_run_resolves_metadata_under_planning_rules_and_writes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let paths = DataPaths::from_data_dir(temp.path().join("fresh"));
        reset_batch_counters();
        let calls = AtomicUsize::new(0);
        let text = "{\"url\":\"https://example.com/jobs/needs-page\"}\n";
        let mut options = write_options(false, false);
        options.dry_run = true;
        let executed = execute_add_batch(&paths, text, options, {
            let calls = &calls;
            move |url: String| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(url, "https://example.com/jobs/needs-page");
                    Ok(JobMetadata {
                        title: Some("From page".into()),
                        company_name: Some("From Co".into()),
                        ..Default::default()
                    })
                }
            }
        })
        .await;
        let (result, summary) = summary_after(executed);
        result.expect("dry-run fetch");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(summary["results"][0]["outcome"], "planned");
        assert_eq!(summary["added"], 0);
        assert_eq!(summary["results"][0]["title"], "From page");
        assert_eq!(summary["results"][0]["companyName"], "From Co");
        assert!(!paths.db_path.exists());
        assert_eq!(crate::cli::handlers::backup_count(), 0);
        assert_eq!(crate::cli::handlers::csv_sync_count(), 0);

        let calls = AtomicUsize::new(0);
        let text = "\
{\"url\":\"https://example.com/jobs/guess-me\"}
{\"url\":\"https://example.com/jobs/have-both\",\"title\":\"Kept\",\"company\":\"Acme\"}
";
        options.skip_scrape = true;
        let executed = execute_add_batch(&paths, text, options, {
            let calls = &calls;
            move |_url: String| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move { Err(AppError::from("must not fetch")) }
            }
        })
        .await;
        let (result, summary) = summary_after(executed);
        result.expect("skip-scrape dry-run");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(summary["results"][0]["outcome"], "planned");
        assert_eq!(summary["results"][1]["outcome"], "planned");
        assert_eq!(summary["added"], 0);
        assert_eq!(summary["skipped"], 0);
        assert_eq!(
            summary["results"][0]["title"],
            guess_title_from_url("https://example.com/jobs/guess-me")
        );
        assert_eq!(summary["results"][0]["companyName"], "Unknown company");
        assert_eq!(summary["results"][1]["title"], "Kept");
        assert_eq!(summary["results"][1]["companyName"], "Acme");
        assert!(!paths.db_path.exists());
        assert_eq!(crate::cli::handlers::csv_sync_count(), 0);
    }

    fn upsert_tombstone(
        conn: &Connection,
        canonical_url: &str,
        source: Option<&str>,
        source_external_id: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO watch_prune_tombstones (
                canonical_url, source, source_external_id, company_id, disposition, pruned_at
             ) VALUES (?1, ?2, ?3, NULL, 'new', '2026-12-01T00:00:00.000Z')",
            params![canonical_url, source, source_external_id],
        )
        .unwrap();
    }

    fn tombstone_urls(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT canonical_url FROM watch_prune_tombstones ORDER BY canonical_url")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<String>, _>>()
            .unwrap()
    }

    #[tokio::test]
    async fn batch_add_clears_a_tombstone_for_a_moved_provider_url() {
        let (_temp, paths, conn) = temp_db();
        let old_url = "https://boards.greenhouse.io/acme/jobs/5202369008";
        let new_url = "https://job-boards.greenhouse.io/acme/jobs/5202369008";
        let old_canonical = normalize_canonical_url(old_url).unwrap();
        let unrelated = normalize_canonical_url("https://jobs.lever.co/other/abc-999").unwrap();
        upsert_tombstone(
            &conn,
            &old_canonical,
            Some("greenhouse"),
            Some("5202369008"),
        );
        upsert_tombstone(&conn, &unrelated, Some("lever"), Some("abc-999"));
        drop(conn);

        let text =
            format!("{{\"url\":{new_url:?},\"title\":\"Moved role\",\"company\":\"Acme\"}}\n");
        run_batch(&paths, &text, write_options(false, false))
            .await
            .expect("batch add");
        let summary = take_add_batch_summary().unwrap();
        assert_eq!(summary["added"], 1);
        assert_eq!(summary["results"][0]["outcome"], "added");

        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(tombstone_urls(&conn), vec![unrelated]);
        let stored: String = conn
            .query_row("SELECT canonical_url FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stored, normalize_canonical_url(new_url).unwrap());
    }

    #[tokio::test]
    async fn failed_batch_rolls_back_the_tombstone_delete() {
        let (_temp, paths, conn) = temp_db();
        let url = "https://example.com/jobs/roll-ok";
        let canonical = normalize_canonical_url(url).unwrap();
        upsert_tombstone(&conn, &canonical, None, None);
        conn.execute_batch(
            "CREATE TRIGGER reject_marked_insert BEFORE INSERT ON jobs
             WHEN NEW.url LIKE '%/roll-fail%'
             BEGIN
               SELECT RAISE(ABORT, 'marked insert rejected');
             END;",
        )
        .unwrap();
        drop(conn);

        let text = "\
{\"url\":\"https://example.com/jobs/roll-ok\",\"title\":\"Keep role\",\"company\":\"Acme\"}
{\"url\":\"https://example.com/jobs/roll-fail\",\"title\":\"Bad role\",\"company\":\"Acme\"}
";
        let error = run_batch(&paths, text, write_options(false, false))
            .await
            .expect_err("all-or-nothing failure");
        assert_eq!(
            error.code_parts().code,
            crate::cli::BATCH_UPDATE_FAILED_CODE
        );
        let summary = take_add_batch_summary().unwrap();
        let failed = summary["results"][1]["error"].as_str().unwrap();
        assert!(failed.contains("marked insert rejected"), "{failed}");

        let conn = Connection::open(&paths.db_path).unwrap();
        assert_eq!(tombstone_urls(&conn), vec![canonical]);
        let jobs: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(jobs, 0);
    }

    fn add_row_result(ok: bool, line: usize, outcome: &'static str) -> AddRowResult {
        AddRowResult {
            ok,
            line,
            url: format!("https://example.com/{line}"),
            outcome: outcome.to_string(),
            id: None,
            status: None,
            title: None,
            company_name: None,
            watch_disposition: None,
            error: if ok { None } else { Some("row failed".into()) },
        }
    }

    // Feature: jt-batch-add, Property 1: Batch summary counts are the outcome tally
    // **Validates: Requirements 9.1**
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn prop_batch_summary_counts_are_the_outcome_tally(
            rows in prop::collection::vec(
                (any::<bool>(), 1usize..40, prop_oneof![
                    Just("added"),
                    Just("planned"),
                    Just("exists"),
                    Just("duplicate_in_file"),
                    Just("failed"),
                    Just("not_applied"),
                ]),
                0..30,
            )
        ) {
            let results: Vec<AddRowResult> = rows
                .into_iter()
                .map(|(ok, line, outcome)| add_row_result(ok, line, outcome))
                .collect();
            let summary = summarize(false, None, results.clone());
            let added = results.iter().filter(|row| row.outcome == "added").count();
            let skipped = results
                .iter()
                .filter(|row| row.outcome == "exists" || row.outcome == "duplicate_in_file")
                .count();
            let failed = results.iter().filter(|row| !row.ok).count();
            let planned = results.iter().filter(|row| row.outcome == "planned").count();
            prop_assert_eq!(summary.added, added);
            prop_assert_eq!(summary.skipped, skipped);
            prop_assert_eq!(summary.failed, failed);
            prop_assert_eq!(
                summary.added + summary.skipped + planned
                    + results
                        .iter()
                        .filter(|row| row.outcome == "failed" || row.outcome == "not_applied")
                        .count(),
                results.len()
            );
            prop_assert!(summary.backup_path.is_none());
        }
    }
}
