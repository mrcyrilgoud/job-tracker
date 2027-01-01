use std::collections::{HashMap, HashSet};

use chrono::{Datelike, Local, Timelike};
use rusqlite::{params, Connection, OptionalExtension};

use crate::ats::usable_external_id;
use crate::company_scores::{
    company_scores_with_citations, write_company_scores, OptionalField, ScoreSource,
};
use crate::error::{map_sqlite, AppError, AppResult};
use crate::jobs::board_discovery::discover_from_url;
use crate::jobs::metadata::{resolve_job_metadata, JobMetadata};
use crate::models::{
    checked_appeal, checked_application_ease, checked_company_stability,
    checked_employment_stability, is_job_status, AttachedDocument, Company, Document, Job,
    JobDetail, JobDocument, JobEvent, JobListItem, JobListPage, JobListPageCursor, JobListSort,
    JobListSortDirection, JobListSortField, JobListSummary, JobPageCursor, JobSort, JobSummary,
    WeeklyActivity, WeeklyDay, COMPANY_STABILITY_RANGE_MESSAGE, EMPLOYMENT_STABILITY_RANGE_MESSAGE,
};
use crate::util::{create_id, guess_title_from_url, normalize_canonical_url, now_iso};

fn decode_company_citations(raw: Option<String>) -> rusqlite::Result<Option<Vec<String>>> {
    raw.map(|value| {
        serde_json::from_str(&value).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    })
    .transpose()
}

fn map_company(row: &rusqlite::Row<'_>) -> rusqlite::Result<Company> {
    Ok(Company {
        id: row.get(0)?,
        name: row.get(1)?,
        careers_url: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        scores: company_scores_with_citations(
            row.get(5)?,
            row.get(6)?,
            decode_company_citations(row.get(7)?)?,
            row.get(8)?,
            row.get(9)?,
            row.get(10)?,
            row.get(11)?,
            decode_company_citations(row.get(12)?)?,
            row.get(13)?,
            row.get(14)?,
        ),
    })
}

/// Column order read by [`map_job`]. Company-owned scores replace the legacy
/// cache in every joined read; the cache remains writable for compatibility.
pub const JOB_COLUMNS: &[&str] = &[
    "id",
    "company_id",
    "title",
    "url",
    "canonical_url",
    "source_external_id",
    "status",
    "applied_at",
    "posting_state",
    "last_checked_at",
    "last_check_result",
    "source",
    "notes",
    "description",
    "location",
    "is_new_from_watch",
    "watch_disposition",
    "missing_from_sync_count",
    "is_favorite",
    "created_at",
    "updated_at",
    "appeal",
    "salary_min",
    "salary_max",
    "application_ease",
    "company_stability",
    "employment_stability",
];

pub const JOB_COL_COUNT: usize = JOB_COLUMNS.len();

/// Compact Jobs-page projection. Keep this count synchronized with the
/// `JobSummary` mapper below so both company-owned score keys remain present.
const JOB_PAGE_PROJECTION: &str = "j.id, j.title, j.status, j.applied_at, j.posting_state,
    j.last_checked_at, j.source, j.is_new_from_watch, j.is_favorite,
    j.updated_at, j.appeal, j.location, c.name, j.created_at, j.application_ease,
    c.company_stability, c.employment_stability";
#[cfg(test)]
const JOB_PAGE_PROJECTION_COUNT: usize = 17;

/// Compact watch-role projection. Watch responses also carry both company
/// scores even though they omit the rest of the full Job shape.
const WATCH_ROLE_PROJECTION: &str = "j.id, j.company_id, j.title, j.url, j.status, j.posting_state,
    j.source, j.location, j.is_new_from_watch, j.watch_disposition,
    j.updated_at, j.salary_min, j.salary_max,
    c.company_stability, c.employment_stability, c.name";
#[cfg(test)]
const WATCH_ROLE_PROJECTION_COUNT: usize = 16;

pub fn job_cols(alias: Option<&str>) -> String {
    JOB_COLUMNS
        .iter()
        .map(|column| match *column {
            "company_stability" => match alias {
                Some(_) => "c.company_stability".to_string(),
                None => "company_stability".to_string(),
            },
            "employment_stability" => match alias {
                Some(_) => "c.employment_stability".to_string(),
                None => "NULL".to_string(),
            },
            _ => match alias {
                Some(prefix) => format!("{prefix}.{column}"),
                None => (*column).to_string(),
            },
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn map_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    Ok(Job {
        id: row.get(0)?,
        company_id: row.get(1)?,
        title: row.get(2)?,
        url: row.get(3)?,
        canonical_url: row.get(4)?,
        source_external_id: row.get(5)?,
        status: row.get(6)?,
        applied_at: row.get(7)?,
        posting_state: row.get(8)?,
        last_checked_at: row.get(9)?,
        last_check_result: row.get(10)?,
        source: row.get(11)?,
        notes: row.get(12)?,
        description: row.get(13)?,
        location: row.get(14)?,
        is_new_from_watch: row.get::<_, i64>(15)? != 0,
        watch_disposition: row.get(16)?,
        missing_from_sync_count: row.get(17)?,
        is_favorite: row.get::<_, i64>(18)? != 0,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
        appeal: row.get(21)?,
        salary_min: row.get(22)?,
        salary_max: row.get(23)?,
        application_ease: row.get(24)?,
        company_stability: row.get(25)?,
        employment_stability: row.get(26)?,
    })
}

/// Resolve a page title via network. Callers must not hold a DB mutex across this.
pub async fn resolve_title_from_url(url: &str, title: Option<&str>) -> String {
    if let Some(manual_title) = title.map(str::trim).filter(|t| !t.is_empty()) {
        return manual_title.to_string();
    }

    let metadata = resolve_job_metadata(url).await.ok();
    title_from_metadata(url, metadata.as_ref())
}

pub(crate) fn title_from_metadata(url: &str, metadata: Option<&JobMetadata>) -> String {
    metadata
        .and_then(|metadata| metadata.title.clone())
        .unwrap_or_else(|| guess_title_from_url(url))
}

pub fn create_job_from_url(
    conn: &Connection,
    url: &str,
    resolved_title: &str,
    company_name: Option<&str>,
    status: Option<&str>,
    applied_at: Option<&str>,
    notes: Option<&str>,
    location: Option<&str>,
) -> AppResult<(Job, Company)> {
    create_job_from_url_with_careers(
        conn,
        url,
        resolved_title,
        company_name,
        status,
        applied_at,
        notes,
        None,
        location,
        None,
    )
}

pub fn create_job_from_url_with_careers(
    conn: &Connection,
    url: &str,
    resolved_title: &str,
    company_name: Option<&str>,
    status: Option<&str>,
    applied_at: Option<&str>,
    notes: Option<&str>,
    description: Option<&str>,
    location: Option<&str>,
    careers_url: Option<&str>,
) -> AppResult<(Job, Company)> {
    conn.execute_batch("SAVEPOINT job_create")
        .map_err(map_sqlite)?;
    let result = create_job_from_url_with_careers_inner(
        conn,
        url,
        resolved_title,
        company_name,
        status,
        applied_at,
        notes,
        description,
        location,
        careers_url,
    );
    match result {
        Ok(value) => {
            conn.execute_batch("RELEASE job_create")
                .map_err(map_sqlite)?;
            Ok(value)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK TO job_create; RELEASE job_create");
            Err(error)
        }
    }
}

/// Provider and posting ID from the offline board parser, when the URL is a
/// recognized Greenhouse, Lever, or Ashby posting. Parser misses and errors
/// fall back to canonical-URL tombstone clearing; unrecognized URLs are not
/// assigned a guessed ID.
fn recognized_ats_posting_identity(raw_url: &str) -> Option<(String, String)> {
    let board = discover_from_url(raw_url).ok()?.board?;
    let posting_id = usable_external_id(board.posting_id.as_deref()?)?;
    Some((board.provider, posting_id.to_owned()))
}

/// Shared rejection text for a posting URL that does not parse.
pub const INVALID_JOB_URL_PREFIX: &str = "Invalid URL";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedJobUrlChange {
    pub url: String,
    pub canonical_url: String,
    pub source_external_id: Option<String>,
}

fn source_tracks_external_id(source: &str) -> bool {
    matches!(source, "greenhouse" | "lever" | "ashby")
}

fn next_source_external_id_for_url(job: &Job, new_url: &str) -> Option<String> {
    if !source_tracks_external_id(&job.source) {
        return job.source_external_id.clone();
    }
    match recognized_ats_posting_identity(new_url) {
        Some((provider, posting_id)) if provider == job.source => Some(posting_id),
        _ => None,
    }
}

/// Normalize a replacement posting URL and reject collisions before a write
/// or a dry-run plan. The stored URL is the trimmed input; the canonical URL
/// uses the same rules as job create and `jt exists`.
pub(crate) fn planned_job_url_change(
    conn: &Connection,
    job: &Job,
    raw_url: &str,
) -> AppResult<PlannedJobUrlChange> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(AppError::from("URL cannot be empty"));
    }
    let canonical_url = normalize_canonical_url(trimmed)
        .map_err(|err| AppError::from(format!("{INVALID_JOB_URL_PREFIX} '{trimmed}': {err}")))?;
    let duplicate: Option<String> = conn
        .query_row(
            "SELECT id FROM jobs WHERE canonical_url = ?1",
            params![canonical_url],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    if duplicate.as_deref().is_some_and(|id| id != job.id) {
        return Err(AppError::from("A job with this URL is already tracked"));
    }

    let source_external_id = next_source_external_id_for_url(job, trimmed);
    if let Some(external_id) = source_external_id.as_deref() {
        let other: Option<String> = conn
            .query_row(
                "SELECT id FROM jobs WHERE source = ?1 AND source_external_id = ?2",
                params![job.source, external_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        if other.as_deref().is_some_and(|id| id != job.id) {
            return Err(AppError::from(
                "A job with this posting ID is already tracked",
            ));
        }
    }

    Ok(PlannedJobUrlChange {
        url: trimmed.to_string(),
        canonical_url,
        source_external_id,
    })
}

pub(crate) fn watch_prune_blocks_posting(
    conn: &Connection,
    canonical_url: &str,
    provider: Option<&str>,
    external_id: Option<&str>,
) -> AppResult<bool> {
    conn.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM watch_prune_tombstones
           WHERE canonical_url = ?1 OR (source = ?2 AND source_external_id = ?3))",
        params![canonical_url, provider, external_id],
        |row| row.get(0),
    )
    .map_err(map_sqlite)
}

pub(crate) fn watch_prune_blocks_url(conn: &Connection, url: &str) -> AppResult<bool> {
    let canonical_url = normalize_canonical_url(url).map_err(AppError::from)?;
    let identity = recognized_ats_posting_identity(url);
    watch_prune_blocks_posting(
        conn,
        &canonical_url,
        identity.as_ref().map(|(provider, _)| provider.as_str()),
        identity.as_ref().map(|(_, id)| id.as_str()),
    )
}

fn clear_watch_prune_tombstones(
    conn: &Connection,
    canonical_url: &str,
    raw_url: &str,
) -> AppResult<()> {
    let identity = recognized_ats_posting_identity(raw_url);
    let (provider, external_id) = identity.unzip();
    conn.execute(
        "DELETE FROM watch_prune_tombstones
         WHERE canonical_url = ?1 OR (source = ?2 AND source_external_id = ?3)",
        params![canonical_url, provider, external_id],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

fn create_job_from_url_with_careers_inner(
    conn: &Connection,
    url: &str,
    resolved_title: &str,
    company_name: Option<&str>,
    status: Option<&str>,
    applied_at: Option<&str>,
    notes: Option<&str>,
    description: Option<&str>,
    location: Option<&str>,
    careers_url: Option<&str>,
) -> AppResult<(Job, Company)> {
    let canonical_url = normalize_canonical_url(url).map_err(AppError::from)?;
    let existing: Option<String> = conn
        .query_row(
            "SELECT id FROM jobs WHERE canonical_url = ?1",
            params![canonical_url],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    if existing.is_some() {
        return Err(AppError::from("A job with this URL is already tracked"));
    }

    // Explicit create is the only path that forgets a prune tombstone. A
    // recognized provider posting ID also clears a tombstone whose canonical
    // URL is stale but whose provider and posting ID still match.
    clear_watch_prune_tombstones(conn, &canonical_url, url)?;

    let company_name = company_name
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("Unknown company");
    let timestamp = now_iso();

    let company = find_or_create_company(conn, company_name, careers_url)?;
    let status = status.unwrap_or("wishlist");
    let job_id = create_id();
    let applied = if let Some(a) = applied_at {
        Some(a.to_string())
    } else if status == "applied" {
        Some(timestamp.clone())
    } else {
        None
    };

    conn.execute(
        r#"INSERT INTO jobs (
            id, company_id, title, url, canonical_url, source_external_id, status, applied_at,
            posting_state, last_checked_at, last_check_result, source, notes, description, location,
            is_new_from_watch, watch_disposition, missing_from_sync_count, is_favorite, created_at, updated_at,
            company_stability
        ) VALUES (?1,?2,?3,?4,?5,NULL,?6,?7,'unknown',NULL,NULL,'manual',?8,?9,?10,0,NULL,0,0,?11,?11,
                  (SELECT company_stability FROM companies WHERE id = ?2))"#,
        params![
            job_id,
            company.id,
            resolved_title,
            url,
            canonical_url,
            status,
            applied,
            notes,
            description,
            location,
            timestamp
        ],
    )
    .map_err(map_sqlite)?;

    conn.execute(
        "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES (?1,?2,'created',?3,?4)",
        params![
            create_id(),
            job_id,
            format!("Added from URL with status {status}"),
            timestamp
        ],
    )
    .map_err(map_sqlite)?;

    let job = get_job_by_id(conn, &job_id)?.ok_or_else(|| AppError::from("Job insert failed"))?;
    Ok((job, company))
}

pub fn find_or_create_company(
    conn: &Connection,
    name: &str,
    careers_url: Option<&str>,
) -> AppResult<Company> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::from("Company name cannot be empty"));
    }
    let timestamp = now_iso();
    if let Some(mut existing) = conn
        .query_row(
            "SELECT id, name, careers_url, created_at, updated_at,
                    company_stability, company_stability_rationale, company_stability_citations,
                    company_stability_scored_at, company_stability_scored_by,
                    employment_stability, employment_stability_rationale, employment_stability_citations,
                    employment_stability_scored_at, employment_stability_scored_by
             FROM companies WHERE name = ?1 COLLATE NOCASE",
            params![name],
            map_company,
        )
        .optional()
        .map_err(map_sqlite)?
    {
        if let Some(url) = careers_url {
            conn.execute(
                "UPDATE companies SET careers_url = ?1, updated_at = ?2 WHERE id = ?3",
                params![url, timestamp, existing.id],
            )
            .map_err(map_sqlite)?;
            existing.careers_url = Some(url.to_string());
            existing.updated_at = timestamp;
        }
        return Ok(existing);
    }

    let company = Company {
        id: create_id(),
        name: name.to_string(),
        careers_url: careers_url.map(|s| s.to_string()),
        created_at: timestamp.clone(),
        updated_at: timestamp,
        scores: Default::default(),
    };
    conn.execute(
        "INSERT INTO companies (id, name, careers_url, created_at, updated_at) VALUES (?1,?2,?3,?4,?5)",
        params![
            company.id,
            company.name,
            company.careers_url,
            company.created_at,
            company.updated_at
        ],
    )
    .map_err(map_sqlite)?;
    Ok(company)
}

/// Delete a company that became an untracked orphan after a posting was moved or deleted.
/// Companies with a board watch or careers-monitoring history are intentionally retained.
fn delete_untracked_empty_company(conn: &Connection, company_id: &str) -> AppResult<()> {
    conn.execute(
        r#"DELETE FROM companies
           WHERE id = ?1
             AND company_stability IS NULL
             AND employment_stability IS NULL
             AND NOT EXISTS (SELECT 1 FROM jobs WHERE company_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM company_watches WHERE company_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM careers_page_snapshots WHERE company_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM careers_page_reviews WHERE company_id = ?1)"#,
        params![company_id],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

pub fn get_job_by_id(conn: &Connection, job_id: &str) -> AppResult<Option<Job>> {
    conn.query_row(
        &format!(
            "SELECT {} FROM jobs j INNER JOIN companies c ON j.company_id = c.id WHERE j.id = ?1",
            job_cols(Some("j"))
        ),
        params![job_id],
        map_job,
    )
    .optional()
    .map_err(map_sqlite)
}

#[derive(Clone, Default)]
pub struct JobFilters {
    /// Existing single-select status (sidebar / applied tab). Drives applied-tab sort + cursor.
    pub status: Option<String>,
    /// Multi-select status set; when `Some`, already validated to de-duplicated `Job_Status` members.
    pub statuses: Option<Vec<String>>,
    pub company_id: Option<String>,
    pub posting_state: Option<String>,
    pub search: Option<String>,
    pub salary_min: Option<i64>,
    pub salary_max: Option<i64>,
    pub location: Option<String>,
    /// Remote mode: `"any"` | `"remoteOnly"` | `"onsiteOnly"` (`None`/`"any"` means no restriction).
    pub remote_mode: Option<String>,
    /// Date field to range-filter on: `"appliedAt"` | `"postingDate"` | `"lastCheckedAt"`.
    pub date_field: Option<String>,
    /// Precomputed start-of-range boundary string for parameterized `>=` comparison.
    pub date_from_boundary: Option<String>,
    /// Precomputed end-of-range boundary string for parameterized `<=` comparison.
    pub date_to_boundary: Option<String>,
    pub new_from_watch: Option<bool>,
    pub is_favorite: Option<bool>,
    pub is_archived: Option<bool>,
    /// Minimum_Stability_Filter: when `Some(n)`, keep only jobs whose
    /// `company_stability >= n`; unscored jobs are excluded. Callers validate 1–5.
    pub min_company_stability: Option<i64>,
    /// Minimum employment stability for the job's company. Unscored companies are excluded.
    /// Callers validate 1–5 before constructing filters.
    pub min_employment_stability: Option<i64>,
    /// Lower bound on `jobs.updated_at` (`j.updated_at >= ?`). Already normalized
    /// by the caller: a date-only value becomes a start-of-day boundary string.
    pub updated_since: Option<String>,
    /// Lower bound on `jobs.created_at` (`j.created_at >= ?`). Same bound shape
    /// as `updated_since`. Used by `--created-since` so agents can read jobs
    /// discovered since a cursor without matching later sync touches.
    pub created_since: Option<String>,
    /// Optional row cap applied as `LIMIT ?` — used to cap watch-preview fetches.
    pub limit: Option<usize>,
}

pub const JOB_PAGE_SIZE: usize = 100;

fn sort_spec_from_legacy_sort(sort: JobSort, applied_tab: bool) -> JobListSort {
    let (field, direction) = match sort {
        JobSort::NewestPosting => (
            JobListSortField::PostingDate,
            JobListSortDirection::Descending,
        ),
        JobSort::Oldest if applied_tab => {
            (JobListSortField::AppliedAt, JobListSortDirection::Ascending)
        }
        JobSort::Oldest => (
            JobListSortField::PostingDate,
            JobListSortDirection::Ascending,
        ),
        JobSort::AppealHighToLow => (JobListSortField::Appeal, JobListSortDirection::Descending),
        JobSort::AppealLowToHigh => (JobListSortField::Appeal, JobListSortDirection::Ascending),
        JobSort::CompanyAz => (
            JobListSortField::CompanyName,
            JobListSortDirection::Ascending,
        ),
    };
    JobListSort { field, direction }
}

fn jobs_page_order_by(sort_spec: JobListSort, applied_tab: bool) -> &'static str {
    match (sort_spec.field, sort_spec.direction) {
        (JobListSortField::AppliedAt, JobListSortDirection::Ascending) if applied_tab => {
            " ORDER BY (j.applied_at IS NULL) ASC, j.applied_at ASC, j.id ASC"
        }
        (JobListSortField::AppliedAt, JobListSortDirection::Descending) if applied_tab => {
            " ORDER BY (j.applied_at IS NULL) ASC, j.applied_at DESC, j.id ASC"
        }
        (JobListSortField::AppliedAt, _) => " ORDER BY j.created_at DESC, j.id ASC",
        (JobListSortField::PostingDate, JobListSortDirection::Ascending) => {
            " ORDER BY j.created_at ASC, j.id ASC"
        }
        (JobListSortField::PostingDate, JobListSortDirection::Descending) => {
            " ORDER BY j.created_at DESC, j.id ASC"
        }
        (JobListSortField::CompanyStability, JobListSortDirection::Ascending) => {
            " ORDER BY (c.company_stability IS NULL) ASC, c.company_stability ASC, j.id ASC"
        }
        (JobListSortField::CompanyStability, JobListSortDirection::Descending) => {
            " ORDER BY (c.company_stability IS NULL) ASC, c.company_stability DESC, j.id ASC"
        }
        (JobListSortField::EmploymentStability, JobListSortDirection::Ascending) => {
            " ORDER BY (c.employment_stability IS NULL) ASC, c.employment_stability ASC, j.id ASC"
        }
        (JobListSortField::EmploymentStability, JobListSortDirection::Descending) => {
            " ORDER BY (c.employment_stability IS NULL) ASC, c.employment_stability DESC, j.id ASC"
        }
        (JobListSortField::ApplicationEase, JobListSortDirection::Ascending) => {
            " ORDER BY (j.application_ease IS NULL) ASC, j.application_ease ASC, j.id ASC"
        }
        (JobListSortField::ApplicationEase, JobListSortDirection::Descending) => {
            " ORDER BY (j.application_ease IS NULL) ASC, j.application_ease DESC, j.id ASC"
        }
        (JobListSortField::Appeal, JobListSortDirection::Ascending) => {
            " ORDER BY (j.appeal IS NULL) ASC, j.appeal ASC, j.id ASC"
        }
        (JobListSortField::Appeal, JobListSortDirection::Descending) => {
            " ORDER BY (j.appeal IS NULL) ASC, j.appeal DESC, j.id ASC"
        }
        (JobListSortField::CompanyName, JobListSortDirection::Ascending) => {
            " ORDER BY c.name COLLATE NOCASE ASC, j.id ASC"
        }
        (JobListSortField::CompanyName, JobListSortDirection::Descending) => {
            " ORDER BY c.name COLLATE NOCASE DESC, j.id ASC"
        }
    }
}

/// Keyset predicate for a nullable 1–5 score column sorted null-last with an
/// `j.id ASC` tie-break. `column` must be a static, trusted column name.
fn append_nullable_score_cursor(
    where_sql: &mut String,
    values: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
    column: &'static str,
    direction: JobListSortDirection,
    cursor: &JobListPageCursor,
) -> AppResult<()> {
    if let Some(value) = &cursor.sort_value {
        let score = value
            .parse::<i64>()
            .map_err(|_| AppError::from("Invalid Jobs pagination cursor"))?;
        let comparison = match direction {
            JobListSortDirection::Ascending => ">",
            JobListSortDirection::Descending => "<",
        };
        where_sql.push_str(&format!(
            " AND ({column} IS NULL OR {column} {comparison} ? OR ({column} = ? AND j.id > ?))"
        ));
        values.push(Box::new(score));
        values.push(Box::new(score));
        values.push(Box::new(cursor.id.clone()));
    } else {
        where_sql.push_str(&format!(" AND {column} IS NULL AND j.id > ?"));
        values.push(Box::new(cursor.id.clone()));
    }
    Ok(())
}

fn append_sort_spec_cursor(
    where_sql: &mut String,
    values: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
    sort_spec: JobListSort,
    cursor: &JobListPageCursor,
) -> AppResult<()> {
    match sort_spec.field {
        JobListSortField::AppliedAt => {
            if let Some(value) = &cursor.sort_value {
                let comparison = match sort_spec.direction {
                    JobListSortDirection::Ascending => ">",
                    JobListSortDirection::Descending => "<",
                };
                where_sql.push_str(&format!(
                    " AND (j.applied_at IS NULL OR j.applied_at {comparison} ? OR (j.applied_at = ? AND j.id > ?))"
                ));
                values.push(Box::new(value.clone()));
                values.push(Box::new(value.clone()));
                values.push(Box::new(cursor.id.clone()));
            } else {
                where_sql.push_str(" AND j.applied_at IS NULL AND j.id > ?");
                values.push(Box::new(cursor.id.clone()));
            }
        }
        JobListSortField::PostingDate => {
            let value = cursor
                .sort_value
                .as_deref()
                .ok_or_else(|| AppError::from("Invalid Jobs pagination cursor"))?;
            let comparison = match sort_spec.direction {
                JobListSortDirection::Ascending => ">",
                JobListSortDirection::Descending => "<",
            };
            where_sql.push_str(&format!(
                " AND (j.created_at {comparison} ? OR (j.created_at = ? AND j.id > ?))"
            ));
            values.push(Box::new(value.to_string()));
            values.push(Box::new(value.to_string()));
            values.push(Box::new(cursor.id.clone()));
        }
        JobListSortField::ApplicationEase => {
            append_nullable_score_cursor(
                where_sql,
                values,
                "j.application_ease",
                sort_spec.direction,
                cursor,
            )?;
        }
        JobListSortField::Appeal => {
            append_nullable_score_cursor(
                where_sql,
                values,
                "j.appeal",
                sort_spec.direction,
                cursor,
            )?;
        }
        JobListSortField::CompanyStability => {
            append_nullable_score_cursor(
                where_sql,
                values,
                "c.company_stability",
                sort_spec.direction,
                cursor,
            )?;
        }
        JobListSortField::EmploymentStability => {
            append_nullable_score_cursor(
                where_sql,
                values,
                "c.employment_stability",
                sort_spec.direction,
                cursor,
            )?;
        }
        JobListSortField::CompanyName => {
            let value = cursor
                .sort_value
                .as_deref()
                .ok_or_else(|| AppError::from("Invalid Jobs pagination cursor"))?;
            let comparison = match sort_spec.direction {
                JobListSortDirection::Ascending => ">",
                JobListSortDirection::Descending => "<",
            };
            where_sql.push_str(&format!(
                " AND (c.name COLLATE NOCASE {comparison} ? COLLATE NOCASE OR (c.name COLLATE NOCASE = ? COLLATE NOCASE AND j.id > ?))"
            ));
            values.push(Box::new(value.to_string()));
            values.push(Box::new(value.to_string()));
            values.push(Box::new(cursor.id.clone()));
        }
    }
    Ok(())
}

fn append_jobs_page_cursor(
    where_sql: &mut String,
    values: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
    sort: JobSort,
    applied_tab: bool,
    sort_spec: JobListSort,
    cursor: &JobListPageCursor,
) -> AppResult<()> {
    if cursor.sort != sort || cursor.applied_tab != applied_tab || cursor.sort_spec != sort_spec {
        return Err(AppError::from(
            "Pagination cursor does not match the selected Jobs sort",
        ));
    }

    append_sort_spec_cursor(where_sql, values, sort_spec, cursor)
}

/// Compact projection used by watch views. Keep only fields rendered by the
/// watch inbox/company surfaces; long job detail fields stay on `get_job`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchJobSummary {
    pub id: String,
    pub company_id: String,
    pub title: String,
    pub url: String,
    pub status: String,
    pub posting_state: String,
    pub source: String,
    pub location: Option<String>,
    pub is_new_from_watch: bool,
    pub watch_disposition: Option<String>,
    pub updated_at: String,
    pub salary_min: Option<i64>,
    pub salary_max: Option<i64>,
    /// Company-owned operating stability, repeated on compact watch responses.
    pub company_stability: Option<i64>,
    /// Company-owned employment stability, repeated on compact watch responses.
    pub employment_stability: Option<i64>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchRoleSummary {
    pub job: WatchJobSummary,
    pub company_name: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchRolePage {
    pub jobs: Vec<WatchRoleSummary>,
    pub next_cursor: Option<JobPageCursor>,
}

#[derive(Clone, Default)]
pub struct WatchRoleFilters {
    pub company_id: Option<String>,
    pub new_only: Option<bool>,
    pub open_only: Option<bool>,
    pub posting_state: Option<String>,
    pub search: Option<String>,
    pub salary_min: Option<i64>,
    pub salary_max: Option<i64>,
}

#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
pub struct LocationSettings {
    pub country: String,
    pub cities: String,
}

/// Split requested status values into (valid_unique_members, invalid_values).
///
/// Valid members are deduplicated, preserving first-seen order. Any value that
/// is not a `Job_Status` member is collected into the invalid list (preserving
/// order, without deduplication). Callers decide policy on the split:
/// GUI/IPC apply the valid set when it is non-empty and drop invalids; the CLI
/// rejects the request if any invalid value is present.
pub fn partition_statuses(requested: &[String]) -> (Vec<String>, Vec<String>) {
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    let mut seen = HashSet::new();
    for raw in requested {
        if is_job_status(raw) {
            if seen.insert(raw.clone()) {
                valid.push(raw.clone());
            }
        } else {
            invalid.push(raw.clone());
        }
    }
    (valid, invalid)
}

/// Escape the SQLite `LIKE` metacharacters (`\`, `%`, `_`) in user text so the
/// value matches literally when wrapped as `%...%` with `ESCAPE '\'` appended.
/// The backslash is escaped first so escapes introduced for `%`/`_` are not
/// themselves re-escaped.
pub fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Map a wire-level date field name to its SQLite column. Returns `None` for
/// any value outside the supported set, so no user-supplied text ever reaches
/// the SQL string (only these static column fragments do).
pub fn date_column(field: Option<&str>) -> Option<&'static str> {
    match field {
        Some("appliedAt") => Some("j.applied_at"),
        Some("postingDate") => Some("j.created_at"),
        Some("lastCheckedAt") => Some("j.last_checked_at"),
        _ => None,
    }
}

/// Compute the inclusive start boundary string for a validated `YYYY-MM-DD`
/// date. The bare date sorts at or before any same-day ISO-8601 timestamp (and
/// equals a bare-date stored value), so `col >= start_boundary` includes the
/// whole start day. See the Data Models section of the design.
pub fn date_from_boundary(date: &str) -> String {
    date.to_string()
}

/// Compute the inclusive end boundary string for a validated `YYYY-MM-DD` date.
/// Suffixing the date with `~` (0x7E) — which sorts after `T`, digits, and `Z`
/// — makes every same-day timestamp compare `<= end_boundary`, so the whole end
/// day is included. See the Data Models section of the design.
pub fn date_to_boundary(date: &str) -> String {
    format!("{date}~")
}

/// Strict `YYYY-MM-DD` calendar-date check. Rejects any value that is not a
/// real calendar date in that exact form (chrono validates month/day ranges,
/// leap years, etc.). Used by both the IPC boundary and the CLI handler.
pub fn is_valid_calendar_date(value: &str) -> bool {
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

/// Pure date-range validator shared by the IPC boundary (Req 2.7, 2.8) and the
/// CLI handler (Req 6.7). Rejects the input when either supplied bound is not a
/// valid `YYYY-MM-DD` calendar date, or when the start date is strictly later
/// than the end date. An absent bound is treated as unconstrained. Returns
/// `Ok(())` when the range is acceptable.
pub fn validate_date_range(from: Option<&str>, to: Option<&str>) -> AppResult<()> {
    if let Some(from) = from {
        if !is_valid_calendar_date(from) {
            return Err(AppError::from(format!(
                "Invalid date '{from}': expected a calendar date in YYYY-MM-DD form"
            )));
        }
    }
    if let Some(to) = to {
        if !is_valid_calendar_date(to) {
            return Err(AppError::from(format!(
                "Invalid date '{to}': expected a calendar date in YYYY-MM-DD form"
            )));
        }
    }
    if let (Some(from), Some(to)) = (from, to) {
        if from > to {
            return Err(AppError::from(format!(
                "Invalid date range: start date '{from}' must not be later than end date '{to}'"
            )));
        }
    }
    Ok(())
}

/// Normalize an `--updated-since` value into a string-comparable lower bound for
/// `jobs.updated_at`. See [`parse_since_bound`].
pub fn parse_updated_since_bound(raw: &str) -> AppResult<String> {
    parse_since_bound("--updated-since", raw)
}

/// Normalize a `--created-since` value into a string-comparable lower bound for
/// `jobs.created_at`. Same grammar as [`parse_updated_since_bound`].
pub fn parse_created_since_bound(raw: &str) -> AppResult<String> {
    parse_since_bound("--created-since", raw)
}

/// Accept either a `YYYY-MM-DD` calendar date (mapped to the start-of-day
/// boundary, consistent with `date_from_boundary`) or an ISO-8601 datetime
/// (`2026-11-01T00:00:00Z` / `...-08:00`). Any other value is rejected by the
/// flag name so the CLI can exit nonzero and print no rows.
pub fn parse_since_bound(flag: &str, raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::from(format!(
            "Invalid {flag} '': expected a YYYY-MM-DD date or an ISO-8601 datetime"
        )));
    }
    // Date-only: use the bare date as a start-of-day boundary (it sorts at or
    // before any same-day ISO timestamp, and equals a bare-date stored value).
    if is_valid_calendar_date(trimmed) {
        return Ok(date_from_boundary(trimmed));
    }
    // Full ISO-8601 datetime with an offset or `Z`. Keep the caller's exact
    // string so it stays byte-comparable with stored timestamps.
    if chrono::DateTime::parse_from_rfc3339(trimmed).is_ok() {
        return Ok(trimmed.to_string());
    }
    Err(AppError::from(format!(
        "Invalid {flag} '{trimmed}': expected a YYYY-MM-DD date or an ISO-8601 datetime \
         (for example 2026-11-01 or 2026-11-01T00:00:00Z)"
    )))
}

/// Fixed set of remote-indicator terms, matched case-insensitively as
/// substrings of `location` for the `remoteOnly`/`onsiteOnly` modes.
const REMOTE_TERMS: [&str; 4] = ["remote", "anywhere", "work from home", "wfh"];

fn append_job_filters(
    sql: &mut String,
    values: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
    filters: &JobFilters,
) {
    if let Some(status) = &filters.status {
        sql.push_str(" AND j.status = ?");
        values.push(Box::new(status.clone()));
    }
    // Multi-select status (Req 1.2, 1.3, 1.4, 4.3): restrict to jobs whose
    // status is any one of the selected set. Applied only when `statuses` is
    // `Some` and non-empty; an empty/absent set imposes no restriction. Each
    // value is bound as a param — only the static `?` placeholders are
    // interpolated into the SQL text, never user values. When a single
    // `status` is also present, the two combine conjunctively.
    if let Some(statuses) = &filters.statuses {
        if !statuses.is_empty() {
            let placeholders = statuses.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            sql.push_str(&format!(" AND j.status IN ({placeholders})"));
            for status in statuses {
                values.push(Box::new(status.clone()));
            }
        }
    }
    // Date range (Req 2.3–2.6, 2.11, 2.12): restrict to jobs whose selected
    // date field falls within the inclusive calendar-day range. Applied only
    // when `date_field` maps to a supported column via `date_column` and at
    // least one bound is present. The column comes from a static map, never
    // user text; the boundary strings (precomputed from the validated
    // `YYYY-MM-DD` inputs) are bound as params. The `IS NOT NULL` guard
    // excludes jobs with no stored value for the selected field (Req 2.6).
    if let Some(column) = date_column(filters.date_field.as_deref()) {
        if filters.date_from_boundary.is_some() || filters.date_to_boundary.is_some() {
            sql.push_str(&format!(" AND {column} IS NOT NULL"));
            if let Some(start_boundary) = &filters.date_from_boundary {
                sql.push_str(&format!(" AND {column} >= ?"));
                values.push(Box::new(start_boundary.clone()));
            }
            if let Some(end_boundary) = &filters.date_to_boundary {
                sql.push_str(&format!(" AND {column} <= ?"));
                values.push(Box::new(end_boundary.clone()));
            }
        }
    }
    if let Some(company_id) = &filters.company_id {
        sql.push_str(" AND j.company_id = ?");
        values.push(Box::new(company_id.clone()));
    }
    if let Some(posting_state) = &filters.posting_state {
        sql.push_str(" AND j.posting_state = ?");
        values.push(Box::new(posting_state.clone()));
    }
    if filters.is_favorite == Some(true) {
        sql.push_str(" AND j.is_favorite = 1");
    }
    if filters.is_archived == Some(true) {
        sql.push_str(" AND j.status IN ('archived', 'rejected', 'withdrawn', 'closed')");
    } else if filters.is_archived == Some(false) {
        sql.push_str(" AND j.status NOT IN ('archived', 'rejected', 'withdrawn', 'closed')");
    }
    // Minimum_Stability_Filter (Req 7.2–7.4, 7.10, 8.1, 8.5): `n` is bound as a
    // param; the `IS NOT NULL` guard excludes unscored jobs. `None` adds nothing.
    if let Some(minimum) = filters.min_company_stability {
        sql.push_str(" AND c.company_stability IS NOT NULL AND c.company_stability >= ?");
        values.push(Box::new(minimum));
    }
    // Employment_Stability is company-owned, so filter against the joined
    // company score. The null guard keeps unscored companies out of minimums.
    if let Some(minimum) = filters.min_employment_stability {
        sql.push_str(" AND c.employment_stability IS NOT NULL AND c.employment_stability >= ?");
        values.push(Box::new(minimum));
    }
    // Updated_Since lower bound (Req 3.2): `j.updated_at >= ?`. The bound string
    // is precomputed/validated by the caller (date-only becomes a start-of-day
    // boundary) and bound as a param; only the static placeholder reaches SQL.
    if let Some(bound) = &filters.updated_since {
        sql.push_str(" AND j.updated_at >= ?");
        values.push(Box::new(bound.clone()));
    }
    // Created_Since lower bound: `j.created_at >= ?`, same parameterized shape
    // as updated_since. `created_at` is the discovery timestamp (`postingDate`).
    if let Some(bound) = &filters.created_since {
        sql.push_str(" AND j.created_at >= ?");
        values.push(Box::new(bound.clone()));
    }
    if filters.new_from_watch == Some(true) {
        sql.push_str(" AND j.is_new_from_watch = 1");
    } else {
        // Pending and dismissed watch discoveries stay out of the pipeline.
        sql.push_str(
            " AND j.is_new_from_watch = 0 \
             AND (j.watch_disposition IS NULL OR j.watch_disposition != 'dismissed')",
        );
    }
    if let Some(search) = &filters.search {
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

    if filters.salary_min.is_some() || filters.salary_max.is_some() {
        // Treat a single known bound as an open-ended posting range; omit jobs
        // with no salary data entirely from salary-filtered results.
        sql.push_str(" AND (j.salary_min IS NOT NULL OR j.salary_max IS NOT NULL)");
        if let Some(minimum) = filters.salary_min {
            sql.push_str(" AND COALESCE(j.salary_max, 9223372036854775807) >= ?");
            values.push(Box::new(minimum));
        }
        if let Some(maximum) = filters.salary_max {
            sql.push_str(" AND COALESCE(j.salary_min, 0) <= ?");
            values.push(Box::new(maximum));
        }
    }

    // Location filtering: the watch path evaluates the structured filter engine
    // in memory (below) rather than building hardcoded location/keyword SQL, so
    // only the coarse `is_new_from_watch = 1` predicate applies here. The
    // location-text and remote-mode fragments below apply only on the non-watch
    // (pipeline) path.
    let watch_path = filters.new_from_watch == Some(true);
    if !watch_path {
        // Location text (Req 3.3, 3.4): case-insensitive substring match against
        // `location`. Trim first and skip empty/whitespace-only text so blank
        // input imposes no restriction. User text is escaped via `escape_like`
        // and bound as a param with `ESCAPE '\'` so LIKE wildcards in the query
        // match literally; only the static placeholder reaches the SQL text.
        let location_text = filters
            .location
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let remote_mode = filters.remote_mode.as_deref();
        let has_remote_restriction = matches!(remote_mode, Some("remoteOnly") | Some("onsiteOnly"));

        // Exclude location-less jobs whenever a text or remote restriction is
        // active (Req 3.9), so `remoteOnly`/`onsiteOnly` never surface jobs with
        // no stored location (and `NOT LIKE` on NULL does not slip through).
        if location_text.is_some() || has_remote_restriction {
            sql.push_str(" AND j.location IS NOT NULL");
        }

        if let Some(text) = location_text {
            sql.push_str(" AND j.location LIKE ? ESCAPE '\\'");
            values.push(Box::new(format!("%{}%", escape_like(text))));
        }

        // Remote mode (Req 3.5, 3.6, 3.7): match the fixed indicator terms
        // case-insensitively (SQLite `LIKE` is ASCII case-insensitive by
        // default). `remoteOnly` requires at least one term; `onsiteOnly`
        // requires none; `any`/`None` impose no restriction. Each term is a
        // static literal interpolated only as a bound `%term%` param.
        match remote_mode {
            Some("remoteOnly") => {
                let ors = REMOTE_TERMS
                    .iter()
                    .map(|_| "j.location LIKE ?")
                    .collect::<Vec<_>>()
                    .join(" OR ");
                sql.push_str(&format!(" AND ({ors})"));
                for term in REMOTE_TERMS {
                    values.push(Box::new(format!("%{term}%")));
                }
            }
            Some("onsiteOnly") => {
                for term in REMOTE_TERMS {
                    sql.push_str(" AND j.location NOT LIKE ?");
                    values.push(Box::new(format!("%{term}%")));
                }
            }
            _ => {} // "any" or None: no restriction (Req 3.7)
        }
    }
}

pub(crate) fn job_filter_sql(
    filters: &JobFilters,
) -> (String, Vec<Box<dyn rusqlite::types::ToSql>>) {
    let mut sql = String::from(" WHERE 1=1");
    let mut values = Vec::new();
    append_job_filters(&mut sql, &mut values, filters);
    (sql, values)
}

pub fn list_jobs(conn: &Connection, filters: JobFilters) -> AppResult<Vec<JobListItem>> {
    let (where_sql, mut values) = job_filter_sql(&filters);
    let mut sql = format!(
        "SELECT {}, c.name
         FROM jobs j INNER JOIN companies c ON j.company_id = c.id{where_sql}",
        job_cols(Some("j"))
    );

    let watch_path = filters.new_from_watch == Some(true);
    sql.push_str(" ORDER BY j.updated_at DESC");

    // LIMIT ordering (Req 8.3): on the watch path the fine filter runs in Rust
    // *after* fetch, so the SQL LIMIT is applied post-filter (truncation below),
    // not pushed into the query. A generous fetch cap bounds the coarse load so
    // we never pull an unbounded number of candidate rows. On the non-watch path
    // the existing SQL LIMIT behavior is preserved.
    const WATCH_FETCH_CAP: i64 = 5000;
    if watch_path {
        sql.push_str(" LIMIT ?");
        values.push(Box::new(WATCH_FETCH_CAP));
    } else if let Some(lim) = filters.limit {
        sql.push_str(" LIMIT ?");
        values.push(Box::new(lim as i64));
    }

    let mut stmt = conn.prepare(&sql).map_err(map_sqlite)?;
    let params_ref: Vec<&dyn rusqlite::types::ToSql> = values.iter().map(|v| v.as_ref()).collect();
    let rows = stmt
        .query_map(params_ref.as_slice(), |row| {
            Ok(JobListItem {
                job: map_job(row)?,
                company_name: row.get(JOB_COL_COUNT)?,
            })
        })
        .map_err(map_sqlite)?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(map_sqlite)?);
    }

    // Query-time watch filtering (Req 8.1, 8.2, 8.3, 8.4): evaluate the resolved
    // structured criteria against each candidate in memory, keep only included
    // rows, then apply the caller's limit *after* filtering. This is purely a
    // read-only filter of the returned list — no job is deleted or mutated
    // (Req 18). Criteria are resolved once per (company_id, source) group via a
    // per-call cache and re-read on every call, so changing criteria re-filters
    // existing rows on the next listing without any re-sync (Req 8.4).
    if watch_path {
        use crate::filtering::engine::{matches, JobView};
        use crate::filtering::model::FilterCriteria;
        use crate::filtering::resolver::{load_alias_table, CriteriaCache};

        let aliases = load_alias_table(conn)?;
        let mut cache = CriteriaCache::new();

        out.retain(|item| {
            let criteria = cache
                .resolve(conn, &item.job.company_id, &item.job.source)
                .unwrap_or_else(|_| FilterCriteria::match_all());
            matches(
                &criteria,
                &aliases,
                JobView {
                    title: &item.job.title,
                    location: item.job.location.as_deref(),
                },
            )
            .included
        });

        if let Some(lim) = filters.limit {
            out.truncate(lim);
        }
    }

    Ok(out)
}

/// Return one compact, stable page for the Jobs screen.
pub fn list_jobs_page(
    conn: &Connection,
    filters: JobFilters,
    sort: JobSort,
    requested_sort_spec: Option<JobListSort>,
    cursor: Option<JobListPageCursor>,
) -> AppResult<JobListPage> {
    list_jobs_page_sized(
        conn,
        filters,
        sort,
        requested_sort_spec,
        cursor,
        JOB_PAGE_SIZE,
    )
}

/// Same as [`list_jobs_page`] with an explicit page size, so tests can page
/// small fixtures. `total_count` uses the filter WHERE clause only (no cursor
/// predicate, no LIMIT), so it is identical on every page of one query.
pub(crate) fn list_jobs_page_sized(
    conn: &Connection,
    filters: JobFilters,
    sort: JobSort,
    requested_sort_spec: Option<JobListSort>,
    cursor: Option<JobListPageCursor>,
    page_size: usize,
) -> AppResult<JobListPage> {
    let (mut where_sql, mut values) = job_filter_sql(&filters);
    let applied_tab = filters.status.as_deref() == Some("applied");
    let sort_spec =
        requested_sort_spec.unwrap_or_else(|| sort_spec_from_legacy_sort(sort, applied_tab));
    if sort_spec.field == JobListSortField::AppliedAt && !applied_tab {
        return Err(AppError::from(
            "Date applied sorting is only available in the Applied view",
        ));
    }
    let total_count = {
        let count_sql = format!(
            "SELECT COUNT(*) FROM jobs j INNER JOIN companies c ON j.company_id = c.id{where_sql}"
        );
        let count_params: Vec<&dyn rusqlite::types::ToSql> =
            values.iter().map(|v| v.as_ref()).collect();
        conn.query_row(&count_sql, count_params.as_slice(), |row| {
            row.get::<_, i64>(0)
        })
        .map_err(map_sqlite)?
    };
    if let Some(cursor) = &cursor {
        append_jobs_page_cursor(
            &mut where_sql,
            &mut values,
            sort,
            applied_tab,
            sort_spec,
            cursor,
        )?;
    }
    values.push(Box::new((page_size + 1) as i64));
    let sql = format!(
        "SELECT {JOB_PAGE_PROJECTION}
         FROM jobs j INNER JOIN companies c ON j.company_id = c.id{where_sql}
         {} LIMIT ?",
        jobs_page_order_by(sort_spec, applied_tab)
    );
    let params_ref: Vec<&dyn rusqlite::types::ToSql> = values.iter().map(|v| v.as_ref()).collect();
    let mut stmt = conn.prepare(&sql).map_err(map_sqlite)?;
    let rows = stmt
        .query_map(params_ref.as_slice(), |row| {
            let item = JobListSummary {
                job: JobSummary {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    status: row.get(2)?,
                    applied_at: row.get(3)?,
                    posting_state: row.get(4)?,
                    last_checked_at: row.get(5)?,
                    source: row.get(6)?,
                    is_new_from_watch: row.get::<_, i64>(7)? != 0,
                    is_favorite: row.get::<_, i64>(8)? != 0,
                    updated_at: row.get(9)?,
                    appeal: row.get(10)?,
                    application_ease: row.get(14)?,
                    company_stability: row.get(15)?,
                    employment_stability: row.get(16)?,
                    location: row.get(11)?,
                },
                company_name: row.get(12)?,
            };
            Ok((item, row.get::<_, String>(13)?))
        })
        .map_err(map_sqlite)?;
    let mut page_rows = rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)?;
    let has_more = page_rows.len() > page_size;
    if has_more {
        page_rows.truncate(page_size);
    }
    let next_cursor = if has_more {
        page_rows
            .last()
            .map(|(item, created_at)| JobListPageCursor {
                sort,
                sort_spec,
                sort_value: match sort_spec.field {
                    JobListSortField::AppliedAt => item.job.applied_at.clone(),
                    JobListSortField::PostingDate => Some(created_at.clone()),
                    JobListSortField::Appeal => item.job.appeal.map(|score| score.to_string()),
                    JobListSortField::ApplicationEase => {
                        item.job.application_ease.map(|score| score.to_string())
                    }
                    JobListSortField::CompanyStability => {
                        item.job.company_stability.map(|score| score.to_string())
                    }
                    JobListSortField::EmploymentStability => {
                        item.job.employment_stability.map(|score| score.to_string())
                    }
                    JobListSortField::CompanyName => Some(item.company_name.clone()),
                },
                applied_tab,
                id: item.job.id.clone(),
            })
    } else {
        None
    };
    let jobs = page_rows.into_iter().map(|(item, _)| item).collect();
    Ok(JobListPage {
        jobs,
        next_cursor,
        total_count,
    })
}

/// Fetch IDs using the same SQL predicates as the paged list, for archived
/// bulk-selection actions that intentionally span every matching page.
pub fn list_job_ids(conn: &Connection, filters: JobFilters) -> AppResult<Vec<String>> {
    let (where_sql, values) = job_filter_sql(&filters);
    let sql = format!(
        "SELECT j.id FROM jobs j INNER JOIN companies c ON j.company_id = c.id{where_sql}
         ORDER BY j.updated_at DESC, j.id DESC"
    );
    let params_ref: Vec<&dyn rusqlite::types::ToSql> = values.iter().map(|v| v.as_ref()).collect();
    let mut stmt = conn.prepare(&sql).map_err(map_sqlite)?;
    let rows = stmt
        .query_map(params_ref.as_slice(), |row| row.get(0))
        .map_err(map_sqlite)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
}

fn watch_role_filter_sql(
    filters: &WatchRoleFilters,
) -> (String, Vec<Box<dyn rusqlite::types::ToSql>>) {
    let mut sql = String::from(" WHERE 1=1");
    let mut values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(company_id) = &filters.company_id {
        sql.push_str(" AND j.company_id = ?");
        values.push(Box::new(company_id.clone()));
    }
    if filters.new_only == Some(true) {
        sql.push_str(" AND j.is_new_from_watch = 1");
    }
    if filters.open_only == Some(true) {
        sql.push_str(
            " AND j.posting_state = 'active' AND j.source IN ('greenhouse', 'lever', 'ashby')",
        );
    }
    if let Some(posting_state) = &filters.posting_state {
        sql.push_str(" AND j.posting_state = ?");
        values.push(Box::new(posting_state.clone()));
    }
    if let Some(search) = &filters.search {
        // Match the existing watch-view search contract: title, company, and
        // location. URL/notes/description matches belong to the broad Jobs/CLI
        // search, not these compact role lists.
        sql.push_str(" AND (j.title LIKE ? OR c.name LIKE ? OR j.location LIKE ?)");
        let pattern = format!("%{search}%");
        for _ in 0..3 {
            values.push(Box::new(pattern.clone()));
        }
    }
    if filters.salary_min.is_some() || filters.salary_max.is_some() {
        sql.push_str(" AND (j.salary_min IS NOT NULL OR j.salary_max IS NOT NULL)");
        if let Some(minimum) = filters.salary_min {
            sql.push_str(" AND COALESCE(j.salary_max, 9223372036854775807) >= ?");
            values.push(Box::new(minimum));
        }
        if let Some(maximum) = filters.salary_max {
            sql.push_str(" AND COALESCE(j.salary_min, 0) <= ?");
            values.push(Box::new(maximum));
        }
    }
    (sql, values)
}

/// Return a compact, cursor-paged watch-role view. Criteria filtering is
/// applied while scanning narrow rows, so pagination remains correct even when
/// a watch's structured criteria excludes most candidates.
pub fn list_watch_roles_page(
    conn: &Connection,
    filters: WatchRoleFilters,
    cursor: Option<JobPageCursor>,
) -> AppResult<WatchRolePage> {
    use crate::filtering::engine::{matches, JobView};
    use crate::filtering::model::FilterCriteria;
    use crate::filtering::resolver::{load_alias_table, CriteriaCache};

    let aliases = load_alias_table(conn)?;
    let mut criteria_cache = CriteriaCache::new();
    let mut scan_cursor = cursor;
    let mut matches_for_page = Vec::with_capacity(JOB_PAGE_SIZE + 1);

    loop {
        let (mut where_sql, mut values) = watch_role_filter_sql(&filters);
        if let Some(cursor) = &scan_cursor {
            where_sql.push_str(" AND (j.updated_at < ? OR (j.updated_at = ? AND j.id < ?))");
            values.push(Box::new(cursor.updated_at.clone()));
            values.push(Box::new(cursor.updated_at.clone()));
            values.push(Box::new(cursor.id.clone()));
        }
        values.push(Box::new((JOB_PAGE_SIZE + 1) as i64));
        let sql = format!(
            "SELECT {WATCH_ROLE_PROJECTION}
             FROM jobs j INNER JOIN companies c ON j.company_id = c.id{where_sql}
             ORDER BY j.updated_at DESC, j.id DESC LIMIT ?"
        );
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            values.iter().map(|value| value.as_ref()).collect();
        let mut stmt = conn.prepare(&sql).map_err(map_sqlite)?;
        let candidates = stmt
            .query_map(params_ref.as_slice(), |row| {
                Ok(WatchRoleSummary {
                    job: WatchJobSummary {
                        id: row.get(0)?,
                        company_id: row.get(1)?,
                        title: row.get(2)?,
                        url: row.get(3)?,
                        status: row.get(4)?,
                        posting_state: row.get(5)?,
                        source: row.get(6)?,
                        location: row.get(7)?,
                        is_new_from_watch: row.get::<_, i64>(8)? != 0,
                        watch_disposition: row.get(9)?,
                        updated_at: row.get(10)?,
                        salary_min: row.get(11)?,
                        salary_max: row.get(12)?,
                        company_stability: row.get(13)?,
                        employment_stability: row.get(14)?,
                    },
                    company_name: row.get(15)?,
                })
            })
            .map_err(map_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;

        let raw_count = candidates.len();
        let last_candidate_cursor = candidates.last().map(|candidate| JobPageCursor {
            updated_at: candidate.job.updated_at.clone(),
            id: candidate.job.id.clone(),
        });
        for candidate in candidates {
            let criteria = criteria_cache
                .resolve(conn, &candidate.job.company_id, &candidate.job.source)
                .unwrap_or_else(|_| FilterCriteria::match_all());
            if matches(
                &criteria,
                &aliases,
                JobView {
                    title: &candidate.job.title,
                    location: candidate.job.location.as_deref(),
                },
            )
            .included
            {
                matches_for_page.push(candidate);
                if matches_for_page.len() > JOB_PAGE_SIZE {
                    break;
                }
            }
        }

        if matches_for_page.len() > JOB_PAGE_SIZE || raw_count < JOB_PAGE_SIZE + 1 {
            break;
        }
        scan_cursor = last_candidate_cursor;
    }

    let has_more = matches_for_page.len() > JOB_PAGE_SIZE;
    if has_more {
        matches_for_page.truncate(JOB_PAGE_SIZE);
    }
    let next_cursor = has_more
        .then(|| {
            matches_for_page.last().map(|role| JobPageCursor {
                updated_at: role.job.updated_at.clone(),
                id: role.job.id.clone(),
            })
        })
        .flatten();

    Ok(WatchRolePage {
        jobs: matches_for_page,
        next_cursor,
    })
}

/// Keep watch positions included by the shared filter engine.
/// Criteria lookup failures retain the existing fail-open behavior.
#[cfg(test)]
pub(crate) fn retain_watch_positions_matching_criteria(
    conn: &Connection,
    positions: &mut Vec<JobListItem>,
) -> AppResult<()> {
    use crate::filtering::engine::{matches, JobView};
    use crate::filtering::model::FilterCriteria;
    use crate::filtering::resolver::{load_alias_table, CriteriaCache};

    let aliases = load_alias_table(conn)?;
    let mut cache = CriteriaCache::new();
    positions.retain(|item| {
        let criteria = cache
            .resolve(conn, &item.job.company_id, &item.job.source)
            .unwrap_or_else(|_| FilterCriteria::match_all());
        matches(
            &criteria,
            &aliases,
            JobView {
                title: &item.job.title,
                location: item.job.location.as_deref(),
            },
        )
        .included
    });
    Ok(())
}

pub fn get_job_detail(conn: &Connection, job_id: &str) -> AppResult<Option<JobDetail>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {}, c.id, c.name, c.careers_url, c.created_at, c.updated_at,
                    c.company_stability, c.company_stability_rationale, c.company_stability_citations,
                    c.company_stability_scored_at, c.company_stability_scored_by,
                    c.employment_stability, c.employment_stability_rationale, c.employment_stability_citations,
                    c.employment_stability_scored_at, c.employment_stability_scored_by
             FROM jobs j INNER JOIN companies c ON j.company_id = c.id WHERE j.id = ?1",
            job_cols(Some("j"))
        ))
        .map_err(map_sqlite)?;

    let detail = stmt
        .query_row(params![job_id], |row| {
            let company_at = JOB_COL_COUNT;
            Ok((
                map_job(row)?,
                Company {
                    id: row.get(company_at)?,
                    name: row.get(company_at + 1)?,
                    careers_url: row.get(company_at + 2)?,
                    created_at: row.get(company_at + 3)?,
                    updated_at: row.get(company_at + 4)?,
                    scores: company_scores_with_citations(
                        row.get(company_at + 5)?,
                        row.get(company_at + 6)?,
                        decode_company_citations(row.get(company_at + 7)?)?,
                        row.get(company_at + 8)?,
                        row.get(company_at + 9)?,
                        row.get(company_at + 10)?,
                        row.get(company_at + 11)?,
                        decode_company_citations(row.get(company_at + 12)?)?,
                        row.get(company_at + 13)?,
                        row.get(company_at + 14)?,
                    ),
                },
            ))
        })
        .optional()
        .map_err(map_sqlite)?;

    let Some((job, company)) = detail else {
        return Ok(None);
    };

    Ok(Some(JobDetail {
        job,
        company,
        events: get_job_events(conn, job_id)?,
        attached: get_job_attachments(conn, job_id)?,
    }))
}

pub(crate) fn get_job_events(conn: &Connection, job_id: &str) -> AppResult<Vec<JobEvent>> {
    let mut events_stmt = conn
        .prepare(
            "SELECT id, job_id, type, note, occurred_at FROM job_events WHERE job_id = ?1 ORDER BY occurred_at DESC",
        )
        .map_err(map_sqlite)?;
    let events = events_stmt
        .query_map(params![job_id], |row| {
            Ok(JobEvent {
                id: row.get(0)?,
                job_id: row.get(1)?,
                event_type: row.get(2)?,
                note: row.get(3)?,
                occurred_at: row.get(4)?,
            })
        })
        .map_err(map_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sqlite)?;

    Ok(events)
}

pub(crate) fn get_job_attachments(
    conn: &Connection,
    job_id: &str,
) -> AppResult<Vec<AttachedDocument>> {
    let mut att_stmt = conn
        .prepare(
            "SELECT jd.id, jd.job_id, jd.document_id, jd.kind, jd.used_at,
                    d.id, d.original_filename, d.stored_filename, d.mime_type, d.checksum, d.size_bytes, d.imported_at
             FROM job_documents jd INNER JOIN documents d ON jd.document_id = d.id
             WHERE jd.job_id = ?1 ORDER BY jd.used_at DESC",
        )
        .map_err(map_sqlite)?;
    let attached = att_stmt
        .query_map(params![job_id], |row| {
            Ok(AttachedDocument {
                attachment: JobDocument {
                    id: row.get(0)?,
                    job_id: row.get(1)?,
                    document_id: row.get(2)?,
                    kind: row.get(3)?,
                    used_at: row.get(4)?,
                },
                document: Document {
                    id: row.get(5)?,
                    original_filename: row.get(6)?,
                    stored_filename: row.get(7)?,
                    mime_type: row.get(8)?,
                    checksum: row.get(9)?,
                    size_bytes: row.get(10)?,
                    imported_at: row.get(11)?,
                },
            })
        })
        .map_err(map_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sqlite)?;

    Ok(attached)
}

/// `null` becomes `Some(None)` (an explicit clear). A missing field stays
/// `None` via `#[serde(default)]` and does not change the stored value.
fn deserialize_optional_update<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(serde::Deserialize::deserialize(deserializer)?))
}

/// Tri-state like [`deserialize_optional_update`], but any value that is not
/// null or an integer fails with the stability range message, so the IPC
/// error names the 1–5 range. The range itself is checked in `update_job`.
fn deserialize_company_stability_update<'de, D>(
    deserializer: D,
) -> Result<Option<Option<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Null => Ok(Some(None)),
        serde_json::Value::Number(number) => number
            .as_i64()
            .map(|score| Some(Some(score)))
            .ok_or_else(|| D::Error::custom(COMPANY_STABILITY_RANGE_MESSAGE)),
        _ => Err(D::Error::custom(COMPANY_STABILITY_RANGE_MESSAGE)),
    }
}

fn deserialize_employment_stability_update<'de, D>(
    deserializer: D,
) -> Result<Option<Option<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Null => Ok(Some(None)),
        serde_json::Value::Number(number) => number
            .as_i64()
            .map(|score| Some(Some(score)))
            .ok_or_else(|| D::Error::custom(EMPLOYMENT_STABILITY_RANGE_MESSAGE)),
        _ => Err(D::Error::custom(EMPLOYMENT_STABILITY_RANGE_MESSAGE)),
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateJobInput {
    pub title: Option<String>,
    pub company_name: Option<String>,
    pub status: Option<String>,
    pub applied_at: Option<Option<String>>,
    pub notes: Option<Option<String>>,
    pub description: Option<Option<String>>,
    pub location: Option<Option<String>>,
    pub url: Option<String>,
    pub is_new_from_watch: Option<bool>,
    pub is_favorite: Option<bool>,
    /// `None` leaves salary unchanged; `Some(None)` clears a bound.
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub salary_min: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub salary_max: Option<Option<i64>>,
    /// `None` leaves the score unchanged. `Some(None)` clears it.
    /// `Some(Some(n))` sets it when `n` is 1–5.
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub appeal: Option<Option<i64>>,
    /// `None` leaves application ease unchanged. `Some(None)` clears it.
    /// `Some(Some(n))` sets it when `n` is 1–5 (5 = easiest to apply).
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub application_ease: Option<Option<i64>>,
    /// None = keep; Some(None) = clear; Some(Some(n)) = set (range-checked in update_job).
    #[serde(default, deserialize_with = "deserialize_company_stability_update")]
    pub company_stability: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_employment_stability_update")]
    pub employment_stability: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub company_stability_rationale: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub company_stability_citations: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub employment_stability_rationale: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub employment_stability_citations: Option<Option<Vec<String>>>,
}

fn update_score_field<T: Clone>(field: &Option<Option<T>>) -> OptionalField<Option<T>> {
    match field {
        Some(value) => OptionalField::Present(value.clone()),
        None => OptionalField::Omitted,
    }
}

use serde::Deserialize;

/// Shared rejection for salary bounds that are negative or inverted.
pub const SALARY_BOUNDS_MESSAGE: &str =
    "Salary must use non-negative USD amounts with minimum no greater than maximum";

fn score_input(updates: &UpdateJobInput) -> crate::company_scores::ScoreWriteInput {
    crate::company_scores::ScoreWriteInput {
        company_stability: update_score_field(&updates.company_stability),
        employment_stability: update_score_field(&updates.employment_stability),
        company_stability_rationale: update_score_field(&updates.company_stability_rationale),
        company_stability_citations: update_score_field(&updates.company_stability_citations),
        employment_stability_rationale: update_score_field(&updates.employment_stability_rationale),
        employment_stability_citations: update_score_field(&updates.employment_stability_citations),
        source: ScoreSource::Manual,
        scored_at_override: None,
    }
}

/// Preview effective values without performing speculative writes. The caller
/// holds a write reservation when using this to decide whether to back up.
pub(crate) fn job_update_would_change(
    conn: &Connection,
    job_id: &str,
    updates: &UpdateJobInput,
) -> AppResult<bool> {
    let job = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    if let Some(Some(score)) = updates.appeal {
        checked_appeal(score).map_err(AppError::from)?;
    }
    if let Some(Some(score)) = updates.application_ease {
        checked_application_ease(score).map_err(AppError::from)?;
    }
    if let Some(Some(score)) = updates.company_stability {
        checked_company_stability(score).map_err(AppError::from)?;
    }
    if let Some(Some(score)) = updates.employment_stability {
        checked_employment_stability(score).map_err(AppError::from)?;
    }
    let min = updates.salary_min.unwrap_or(job.salary_min);
    let max = updates.salary_max.unwrap_or(job.salary_max);
    if min.is_some_and(|n| n < 0)
        || max.is_some_and(|n| n < 0)
        || matches!((min,max), (Some(a),Some(b)) if a > b)
    {
        return Err(AppError::from(SALARY_BOUNDS_MESSAGE));
    }
    if let Some(name) = &updates.company_name {
        if name.trim().is_empty() {
            return Err(AppError::from("Company name cannot be empty"));
        }
        let destination: Option<String> = conn
            .query_row(
                "SELECT id FROM companies WHERE name = ?1 COLLATE NOCASE",
                [name.trim()],
                |row| row.get(0),
            )
            .optional()?;
        if destination.as_deref() != Some(&job.company_id) {
            return Ok(true);
        }
    }
    if let Some(url) = &updates.url {
        let planned = planned_job_url_change(conn, &job, url)?;
        if planned.url != job.url
            || planned.canonical_url != job.canonical_url
            || planned.source_external_id != job.source_external_id
        {
            return Ok(true);
        }
    }
    let status = updates.status.as_deref().unwrap_or(&job.status);
    let implicit_applied =
        updates.applied_at.is_none() && status == "applied" && job.applied_at.is_none();
    let fields_changed = updates.title.as_ref().is_some_and(|v| v != &job.title)
        || status != job.status
        || implicit_applied
        || updates
            .applied_at
            .as_ref()
            .is_some_and(|v| v != &job.applied_at)
        || updates.notes.as_ref().is_some_and(|v| v != &job.notes)
        || updates
            .description
            .as_ref()
            .is_some_and(|v| v != &job.description)
        || updates
            .location
            .as_ref()
            .is_some_and(|v| v != &job.location)
        || updates
            .is_new_from_watch
            .is_some_and(|v| v != job.is_new_from_watch)
        || updates.is_favorite.is_some_and(|v| v != job.is_favorite)
        || min != job.salary_min
        || max != job.salary_max
        || updates.appeal.is_some_and(|v| v != job.appeal)
        || updates
            .application_ease
            .is_some_and(|v| v != job.application_ease);
    // Validate score metadata even when an ordinary job field also changes.
    let scores_changed =
        crate::company_scores::would_change(conn, &job.company_id, &score_input(updates))?;
    Ok(fields_changed || scores_changed)
}

pub fn update_job(
    conn: &Connection,
    job_id: &str,
    updates: UpdateJobInput,
) -> AppResult<JobDetail> {
    conn.execute_batch("SAVEPOINT job_update")
        .map_err(map_sqlite)?;
    let result = update_job_inner(conn, job_id, updates);
    match result {
        Ok(detail) => {
            conn.execute_batch("RELEASE job_update")
                .map_err(map_sqlite)?;
            Ok(detail)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK TO job_update; RELEASE job_update");
            Err(error)
        }
    }
}

/// Recorded in the same transaction as an effective user edit of job-level
/// fields on a `new` or `dismissed` watch discovery. Company-wide scores, the
/// legacy stability cache, and automated watch or posting-check writers do not
/// emit it.
const WATCH_DISCOVERY_EDITED: &str = "watch_discovery_edited";

fn pending_or_dismissed_discovery(disposition: Option<&str>) -> bool {
    matches!(disposition, Some("new") | Some("dismissed"))
}

fn update_job_inner(
    conn: &Connection,
    job_id: &str,
    updates: UpdateJobInput,
) -> AppResult<JobDetail> {
    if !job_update_would_change(conn, job_id, &updates)? {
        return get_job_detail(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"));
    }
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    // Validate score values before resolving a destination company. This keeps
    // invalid score requests side-effect free, including for new company names.
    if let Some(Some(score)) = updates.company_stability {
        checked_company_stability(score).map_err(AppError::from)?;
    }
    if let Some(Some(score)) = updates.employment_stability {
        checked_employment_stability(score).map_err(AppError::from)?;
    }
    let timestamp = now_iso();
    let mut company_id = existing.company_id.clone();
    let mut company_change: Option<(String, String)> = None;
    let mut next_url = existing.url.clone();
    let mut next_canonical = existing.canonical_url.clone();
    let mut next_source_external_id = existing.source_external_id.clone();

    if let Some(url) = &updates.url {
        let planned = planned_job_url_change(conn, &existing, url)?;
        next_url = planned.url;
        next_canonical = planned.canonical_url;
        next_source_external_id = planned.source_external_id;
    }

    if let Some(name) = &updates.company_name {
        let company = find_or_create_company(conn, name.trim(), None)?;
        if company.id != existing.company_id {
            let old_name: String = conn
                .query_row(
                    "SELECT name FROM companies WHERE id = ?1",
                    params![existing.company_id],
                    |row| row.get(0),
                )
                .map_err(map_sqlite)?;
            company_change = Some((old_name, company.name.clone()));
        }
        company_id = company.id;
    }

    let score_requested = updates.company_stability.is_some()
        || updates.employment_stability.is_some()
        || updates.company_stability_rationale.is_some()
        || updates.company_stability_citations.is_some()
        || updates.employment_stability_rationale.is_some()
        || updates.employment_stability_citations.is_some();
    if score_requested {
        write_company_scores(conn, &company_id, &score_input(&updates))?;
    }

    let next_status = updates
        .status
        .clone()
        .unwrap_or_else(|| existing.status.clone());
    let moved = company_id != existing.company_id;
    let destination_cache = if moved {
        Some(
            conn.query_row(
                "SELECT company_stability FROM companies WHERE id = ?1",
                params![company_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map_err(map_sqlite)?,
        )
    } else {
        None
    };

    let next_applied = if let Some(applied) = &updates.applied_at {
        applied.clone()
    } else if next_status == "applied" && existing.applied_at.is_none() {
        Some(timestamp.clone())
    } else {
        existing.applied_at.clone()
    };

    let title = updates.title.as_deref().unwrap_or(&existing.title);
    let notes = updates
        .notes
        .clone()
        .unwrap_or_else(|| existing.notes.clone());
    let description = updates
        .description
        .clone()
        .unwrap_or_else(|| existing.description.clone());
    let location = updates
        .location
        .clone()
        .unwrap_or_else(|| existing.location.clone());
    let is_new = updates
        .is_new_from_watch
        .unwrap_or(existing.is_new_from_watch);
    let is_fav = updates.is_favorite.unwrap_or(existing.is_favorite);
    let salary_min = updates.salary_min.unwrap_or(existing.salary_min);
    let salary_max = updates.salary_max.unwrap_or(existing.salary_max);
    if salary_min.is_some_and(|value| value < 0)
        || salary_max.is_some_and(|value| value < 0)
        || matches!((salary_min, salary_max), (Some(minimum), Some(maximum)) if minimum > maximum)
    {
        return Err(AppError::from(SALARY_BOUNDS_MESSAGE));
    }
    let appeal = match updates.appeal {
        Some(next) => {
            if let Some(score) = next {
                checked_appeal(score).map_err(AppError::from)?;
            }
            next
        }
        None => existing.appeal,
    };
    let application_ease = match updates.application_ease {
        Some(next) => {
            if let Some(score) = next {
                checked_application_ease(score).map_err(AppError::from)?;
            }
            next
        }
        None => existing.application_ease,
    };
    let cache_update = destination_cache;
    // Compare the values about to be stored, not the raw request. A clear
    // (`Some(None)`) differs from a stored value; a repeat of the stored value
    // does not. Company scores and `jobs.company_stability` cache repairs are
    // omitted: they are not editable job fields.
    let job_fields_changed = title != existing.title
        || company_id != existing.company_id
        || next_url != existing.url
        || next_canonical != existing.canonical_url
        || next_source_external_id != existing.source_external_id
        || next_status != existing.status
        || next_applied != existing.applied_at
        || notes != existing.notes
        || description != existing.description
        || location != existing.location
        || is_new != existing.is_new_from_watch
        || is_fav != existing.is_favorite
        || salary_min != existing.salary_min
        || salary_max != existing.salary_max
        || appeal != existing.appeal
        || application_ease != existing.application_ease;

    if let Some(cache_value) = cache_update {
        conn.execute(
            r#"UPDATE jobs SET title=?1, company_id=?2, url=?3, canonical_url=?4, status=?5,
               applied_at=?6, notes=?7, description=?8, location=?9, is_new_from_watch=?10,
               is_favorite=?11, appeal=?12, salary_min=?13, salary_max=?14,
               application_ease=?15, updated_at=?16, company_stability=?17,
               source_external_id=?18
               WHERE id=?19"#,
            params![
                title,
                company_id,
                next_url,
                next_canonical,
                next_status,
                next_applied,
                notes,
                description,
                location,
                if is_new { 1 } else { 0 },
                if is_fav { 1 } else { 0 },
                appeal,
                salary_min,
                salary_max,
                application_ease,
                timestamp,
                cache_value,
                next_source_external_id,
                job_id
            ],
        )
        .map_err(map_sqlite)?;
    } else {
        conn.execute(
            r#"UPDATE jobs SET title=?1, company_id=?2, url=?3, canonical_url=?4, status=?5,
               applied_at=?6, notes=?7, description=?8, location=?9, is_new_from_watch=?10,
               is_favorite=?11, appeal=?12, salary_min=?13, salary_max=?14,
               application_ease=?15, updated_at=?16, source_external_id=?17
               WHERE id=?18"#,
            params![
                title,
                company_id,
                next_url,
                next_canonical,
                next_status,
                next_applied,
                notes,
                description,
                location,
                if is_new { 1 } else { 0 },
                if is_fav { 1 } else { 0 },
                appeal,
                salary_min,
                salary_max,
                application_ease,
                timestamp,
                next_source_external_id,
                job_id
            ],
        )
        .map_err(map_sqlite)?;
    }

    if let Some(status) = &updates.status {
        if *status != existing.status {
            conn.execute(
                "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES (?1,?2,'status_changed',?3,?4)",
                params![
                    create_id(),
                    job_id,
                    format!("Status changed from {} to {status}", existing.status),
                    timestamp
                ],
            )
            .map_err(map_sqlite)?;
        }
    }

    if let Some(fav) = updates.is_favorite {
        if fav != existing.is_favorite {
            let event_type = if fav { "favorited" } else { "unfavorited" };
            let note = if fav {
                "Marked as favorite"
            } else {
                "Removed from favorites"
            };
            conn.execute(
                "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES (?1,?2,?3,?4,?5)",
                params![
                    create_id(),
                    job_id,
                    event_type,
                    note,
                    timestamp
                ],
            )
            .map_err(map_sqlite)?;
        }
    }

    if let Some((old_name, new_name)) = company_change {
        conn.execute(
            "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES (?1,?2,'company_changed',?3,?4)",
            params![
                create_id(),
                job_id,
                format!("Company changed from {old_name} to {new_name}"),
                timestamp
            ],
        )
        .map_err(map_sqlite)?;
        delete_untracked_empty_company(conn, &existing.company_id)?;
    }

    if job_fields_changed && pending_or_dismissed_discovery(existing.watch_disposition.as_deref()) {
        conn.execute(
            "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES (?1,?2,?3,?4,?5)",
            params![
                create_id(),
                job_id,
                WATCH_DISCOVERY_EDITED,
                "Edited watch discovery",
                timestamp
            ],
        )
        .map_err(map_sqlite)?;
    }

    get_job_detail(conn, job_id)?.ok_or_else(|| AppError::from("Job not found after update"))
}

/// Permanently delete a job and its associated events and attachments from SQLite.
pub fn delete_job(conn: &Connection, job_id: &str) -> AppResult<()> {
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;

    conn.execute("DELETE FROM job_events WHERE job_id = ?1", params![job_id])
        .map_err(map_sqlite)?;

    conn.execute(
        "DELETE FROM job_documents WHERE job_id = ?1",
        params![job_id],
    )
    .map_err(map_sqlite)?;

    // Posting-check evidence belongs to the job and goes with it. `run_postings`
    // rows are intentionally kept as frozen run history (no FK to `jobs`).
    conn.execute(
        "DELETE FROM posting_check_evidence WHERE job_id = ?1",
        params![job_id],
    )
    .map_err(map_sqlite)?;

    conn.execute("DELETE FROM jobs WHERE id = ?1", params![job_id])
        .map_err(map_sqlite)?;

    delete_untracked_empty_company(conn, &existing.company_id)?;

    Ok(())
}

/// Permanently remove a batch of jobs. The caller owns the surrounding
/// transaction so one invalid ID rolls back the whole batch.
pub fn delete_jobs(conn: &Connection, job_ids: &[String]) -> AppResult<usize> {
    let mut seen = HashSet::with_capacity(job_ids.len());
    let mut deleted = 0;
    for job_id in job_ids {
        if seen.insert(job_id.as_str()) {
            delete_job(conn, job_id)?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Move a job out of the active pipeline into the archived status.
pub fn archive_job(conn: &Connection, job_id: &str) -> AppResult<JobDetail> {
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    if existing.status == "archived" {
        return get_job_detail(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"));
    }
    update_job(
        conn,
        job_id,
        UpdateJobInput {
            status: Some("archived".to_string()),
            ..Default::default()
        },
    )
}

/// Restore an archived job back into the active pipeline.
pub fn unarchive_job(
    conn: &Connection,
    job_id: &str,
    target_status: Option<&str>,
) -> AppResult<JobDetail> {
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    let next_status = target_status
        .filter(|s| is_job_status(s) && *s != "archived")
        .unwrap_or_else(|| {
            if existing.applied_at.is_some() {
                "applied"
            } else {
                "wishlist"
            }
        });
    update_job(
        conn,
        job_id,
        UpdateJobInput {
            status: Some(next_status.to_string()),
            ..Default::default()
        },
    )
}

/// Restore a batch of archived jobs using the same applied-date fallback as
/// [`unarchive_job`]. The caller owns the surrounding transaction.
pub fn unarchive_jobs(conn: &Connection, job_ids: &[String]) -> AppResult<usize> {
    let mut seen = HashSet::with_capacity(job_ids.len());
    let mut restored = 0;
    for job_id in job_ids {
        if seen.insert(job_id.as_str()) {
            unarchive_job(conn, job_id, None)?;
            restored += 1;
        }
    }
    Ok(restored)
}

/// Move a pending watch discovery onto the wishlist pipeline.
pub fn approve_watch_job(conn: &Connection, job_id: &str) -> AppResult<Job> {
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    if !existing.is_new_from_watch {
        return Ok(existing);
    }
    let timestamp = now_iso();
    conn.execute(
        "UPDATE jobs SET is_new_from_watch = 0, watch_disposition = 'saved', updated_at = ?1 WHERE id = ?2",
        params![timestamp, job_id],
    )
    .map_err(map_sqlite)?;
    add_job_event(conn, job_id, "approved_from_watch", None)?;
    get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found after approve"))
}

/// Dismiss a pending watch discovery so sync will not recreate it.
///
/// The dismissed row stays in `jobs`, which is what stops the next board sync
/// from inserting it again. Watch prune deletes that row and records a
/// tombstone instead. Sync then skips a new insert when the canonical URL or
/// the provider posting ID matches, and only an explicit create clears it.
pub fn dismiss_watch_job(conn: &Connection, job_id: &str) -> AppResult<Job> {
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    if !existing.is_new_from_watch {
        return Ok(existing);
    }
    let timestamp = now_iso();
    conn.execute(
        "UPDATE jobs SET is_new_from_watch = 0, watch_disposition = 'dismissed', updated_at = ?1 WHERE id = ?2",
        params![timestamp, job_id],
    )
    .map_err(map_sqlite)?;
    add_job_event(conn, job_id, "dismissed_from_watch", None)?;
    get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found after dismiss"))
}

/// Save an open board role to the user's Jobs pipeline, including one that was
/// previously marked "Not for me".
pub fn save_open_watch_job(conn: &Connection, job_id: &str) -> AppResult<Job> {
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    if !matches!(existing.source.as_str(), "greenhouse" | "lever" | "ashby") {
        return Err(AppError::from("This job did not come from a watched board"));
    }
    if existing.posting_state != "active" {
        return Err(AppError::from("This position is no longer open"));
    }
    if existing.watch_disposition.as_deref() == Some("saved") && !existing.is_new_from_watch {
        return Ok(existing);
    }

    let timestamp = now_iso();
    conn.execute(
        "UPDATE jobs SET is_new_from_watch = 0, watch_disposition = 'saved', status = CASE WHEN status = 'closed' THEN 'wishlist' ELSE status END, updated_at = ?1 WHERE id = ?2",
        params![timestamp, job_id],
    )
    .map_err(map_sqlite)?;
    add_job_event(conn, job_id, "saved_from_open_board", None)?;
    get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found after save"))
}

/// Return a role closed by the legacy bulk-dismiss workflow to the New roles
/// inbox. Jobs already in the user's wishlist or application pipeline retain
/// their own state and are intentionally not resettable.
pub fn reset_dismissed_watch_job(conn: &Connection, job_id: &str) -> AppResult<Job> {
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    if existing.watch_disposition.as_deref() != Some("dismissed") {
        return Err(AppError::from("This role is not marked Not for me"));
    }
    if existing.status != "closed" {
        return Err(AppError::from(
            "Only closed watch roles can be reset; wishlist and applied jobs stay unchanged",
        ));
    }

    let timestamp = now_iso();
    conn.execute(
        "UPDATE jobs SET is_new_from_watch = 1, watch_disposition = 'new', status = 'wishlist', updated_at = ?1 WHERE id = ?2",
        params![timestamp, job_id],
    )
    .map_err(map_sqlite)?;
    add_job_event(conn, job_id, "reset_watch_dismissal", None)?;
    get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found after reset"))
}

pub fn add_job_event(
    conn: &Connection,
    job_id: &str,
    event_type: &str,
    note: Option<&str>,
) -> AppResult<JobEvent> {
    if get_job_by_id(conn, job_id)?.is_none() {
        return Err(AppError::from("Job not found"));
    }
    let event = JobEvent {
        id: create_id(),
        job_id: job_id.to_string(),
        event_type: event_type.to_string(),
        note: note.map(|s| s.to_string()),
        occurred_at: now_iso(),
    };
    conn.execute(
        "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES (?1,?2,?3,?4,?5)",
        params![
            event.id,
            event.job_id,
            event.event_type,
            event.note,
            event.occurred_at
        ],
    )
    .map_err(map_sqlite)?;
    Ok(event)
}

pub fn get_pipeline_counts(conn: &Connection) -> AppResult<HashMap<String, i64>> {
    let mut counts: HashMap<String, i64> = [
        ("all", 0),
        ("favorites", 0),
        ("wishlist", 0),
        ("applied", 0),
        ("interviewing", 0),
        ("offer", 0),
        ("rejected", 0),
        ("withdrawn", 0),
        ("closed", 0),
        ("archived", 0),
        ("archivedTotal", 0),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();

    let mut stmt = conn
        .prepare(
            "SELECT status, COUNT(*) FROM jobs j \
             WHERE j.is_new_from_watch = 0 \
               AND (j.watch_disposition IS NULL OR j.watch_disposition != 'dismissed') \
             GROUP BY status",
        )
        .map_err(map_sqlite)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(map_sqlite)?;

    let mut total = 0i64;
    for row in rows {
        let (status, count) = row.map_err(map_sqlite)?;
        total += count;
        counts.insert(status, count);
    }
    counts.insert("all".into(), total);

    let favorites_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM jobs j \
             WHERE j.is_favorite = 1 \
               AND j.is_new_from_watch = 0 \
               AND (j.watch_disposition IS NULL OR j.watch_disposition != 'dismissed')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    counts.insert("favorites".into(), favorites_count);

    let archived_total = counts.get("archived").copied().unwrap_or(0)
        + counts.get("rejected").copied().unwrap_or(0)
        + counts.get("withdrawn").copied().unwrap_or(0)
        + counts.get("closed").copied().unwrap_or(0);
    counts.insert("archivedTotal".into(), archived_total);

    Ok(counts)
}

pub fn toggle_job_favorite(conn: &Connection, job_id: &str) -> AppResult<JobListItem> {
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    let new_fav = !existing.is_favorite;
    set_job_favorite(conn, job_id, new_fav)
}

pub fn set_job_favorite(
    conn: &Connection,
    job_id: &str,
    is_favorite: bool,
) -> AppResult<JobListItem> {
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    if existing.is_favorite == is_favorite {
        let company_name: String = conn
            .query_row(
                "SELECT name FROM companies WHERE id = ?1",
                params![existing.company_id],
                |r| r.get(0),
            )
            .map_err(map_sqlite)?;
        return Ok(JobListItem {
            job: existing,
            company_name,
        });
    }

    let timestamp = now_iso();
    conn.execute(
        "UPDATE jobs SET is_favorite = ?1, updated_at = ?2 WHERE id = ?3",
        params![if is_favorite { 1 } else { 0 }, timestamp, job_id],
    )
    .map_err(map_sqlite)?;

    let event_type = if is_favorite {
        "favorited"
    } else {
        "unfavorited"
    };
    let note = if is_favorite {
        "Marked as favorite"
    } else {
        "Removed from favorites"
    };
    add_job_event(conn, job_id, event_type, Some(note))?;

    let company_name: String = conn
        .query_row(
            "SELECT name FROM companies WHERE id = ?1",
            params![existing.company_id],
            |r| r.get(0),
        )
        .map_err(map_sqlite)?;

    let updated_job = get_job_by_id(conn, job_id)?
        .ok_or_else(|| AppError::from("Job not found after favorite"))?;
    Ok(JobListItem {
        job: updated_job,
        company_name,
    })
}

pub fn get_weekly_activity(conn: &Connection) -> AppResult<WeeklyActivity> {
    let now = Local::now();
    let start = (now - chrono::Duration::days(6))
        .with_hour(0)
        .and_then(|d| d.with_minute(0))
        .and_then(|d| d.with_second(0))
        .and_then(|d| d.with_nanosecond(0))
        .unwrap_or(now);

    let weekday_initials = ["S", "M", "T", "W", "T", "F", "S"];
    let today_key = format!("{:04}-{:02}-{:02}", now.year(), now.month(), now.day());

    let mut days = Vec::new();
    let mut buckets: HashMap<String, i64> = HashMap::new();
    for i in 0..7 {
        let date = start + chrono::Duration::days(i);
        let key = format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day());
        buckets.insert(key.clone(), 0);
        days.push(WeeklyDay {
            key: key.clone(),
            label: weekday_initials[date.weekday().num_days_from_sunday() as usize].into(),
            count: 0,
            is_today: key == today_key,
        });
    }

    let start_iso = start.with_timezone(&chrono::Utc).to_rfc3339();
    let mut stmt = conn
        .prepare(
            "SELECT occurred_at FROM job_events \
             WHERE occurred_at >= ?1 \
               AND type NOT IN ('discovered_from_watch', 'dismissed_from_watch', 'approved_from_watch')",
        )
        .map_err(map_sqlite)?;
    let events = stmt
        .query_map(params![start_iso], |row| row.get::<_, String>(0))
        .map_err(map_sqlite)?;

    let mut total = 0i64;
    for event in events {
        let occurred = event.map_err(map_sqlite)?;
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&occurred) {
            let local = dt.with_timezone(&Local);
            let key = format!(
                "{:04}-{:02}-{:02}",
                local.year(),
                local.month(),
                local.day()
            );
            if let Some(count) = buckets.get_mut(&key) {
                *count += 1;
                total += 1;
            }
        }
    }

    for day in &mut days {
        day.count = *buckets.get(&day.key).unwrap_or(&0);
    }

    Ok(WeeklyActivity { total, days })
}

pub fn get_watch_role_keywords(conn: &Connection) -> AppResult<String> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'watch_role_keywords'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    Ok(value.unwrap_or_default())
}

pub fn set_watch_role_keywords(conn: &Connection, keywords: &str) -> AppResult<()> {
    let timestamp = now_iso();
    // Retain the legacy key so legacy readers and rollback still work (Req 15.1).
    conn.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES ('watch_role_keywords', ?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![keywords, timestamp],
    )
    .map_err(map_sqlite)?;

    // Write through to the structured global criteria so both surfaces stay
    // consistent (Req 15.2). Mirrors the legacy->structured mapping used by the
    // migration (`build_legacy_criteria`): keywords split on comma and newline,
    // trimmed and de-blanked, become `title.include` with Word match mode,
    // preserving the criteria's existing location/remote fields. If this
    // write-through fails, propagate the error so the legacy setter fails rather
    // than leaving the two surfaces inconsistent (Req 15.3).
    let mut criteria = crate::filtering::resolver::get_global_criteria(conn)?;
    criteria.title.include =
        crate::filtering::model::normalize_tokens(keywords.split([',', '\n']).collect::<Vec<_>>());
    criteria.title.match_mode = crate::filtering::model::MatchMode::Word;
    crate::filtering::resolver::set_global_criteria(conn, &criteria)?;

    Ok(())
}

pub fn get_location_settings(conn: &Connection) -> AppResult<LocationSettings> {
    let country: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'location_country'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    let cities: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'location_cities'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    Ok(LocationSettings {
        country: country.unwrap_or_default(),
        cities: cities.unwrap_or_default(),
    })
}

pub fn set_location_settings(conn: &Connection, settings: &LocationSettings) -> AppResult<()> {
    let timestamp = now_iso();
    conn.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES ('location_country', ?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![settings.country, timestamp],
    )
    .map_err(map_sqlite)?;
    conn.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES ('location_cities', ?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![settings.cities, timestamp],
    )
    .map_err(map_sqlite)?;

    // Write through to the structured global criteria so both surfaces stay
    // consistent (Req 15.2). Mirrors the legacy->structured mapping used by the
    // migration (`build_legacy_criteria`): a non-empty country becomes
    // `location.country` (else None), and cities split on comma, trimmed and
    // de-blanked, become `location.include`; title/remote fields are preserved.
    // Propagate any write-through failure so the legacy setter fails rather than
    // leaving the two surfaces inconsistent (Req 15.3).
    let mut criteria = crate::filtering::resolver::get_global_criteria(conn)?;
    let country_trimmed = settings.country.trim();
    criteria.location.country = if country_trimmed.is_empty() {
        None
    } else {
        Some(country_trimmed.to_string())
    };
    criteria.location.include =
        crate::filtering::model::normalize_tokens(settings.cities.split(',').collect::<Vec<_>>());
    crate::filtering::resolver::set_global_criteria(conn, &criteria)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrate::migrate;
    use crate::jobs::metadata::extract_job_metadata;

    #[test]
    fn partition_statuses_keeps_valid_unique_first_seen_and_collects_invalid() {
        let requested = vec![
            "applied".to_string(),
            "bogus".to_string(),
            "applied".to_string(), // duplicate valid -> dropped
            "interviewing".to_string(),
            "nope".to_string(),
        ];
        let (valid, invalid) = partition_statuses(&requested);
        assert_eq!(
            valid,
            vec!["applied".to_string(), "interviewing".to_string()]
        );
        assert_eq!(invalid, vec!["bogus".to_string(), "nope".to_string()]);
    }

    #[test]
    fn partition_statuses_all_invalid_yields_empty_valid() {
        let requested = vec!["x".to_string(), "y".to_string()];
        let (valid, invalid) = partition_statuses(&requested);
        assert!(valid.is_empty());
        assert_eq!(invalid, vec!["x".to_string(), "y".to_string()]);
    }

    #[test]
    fn partition_statuses_empty_input_yields_empty() {
        let (valid, invalid) = partition_statuses(&[]);
        assert!(valid.is_empty());
        assert!(invalid.is_empty());
    }

    #[test]
    fn escape_like_escapes_backslash_percent_and_underscore() {
        assert_eq!(escape_like("a_b%c\\d"), "a\\_b\\%c\\\\d");
        assert_eq!(escape_like("plain text"), "plain text");
        assert_eq!(escape_like("100%"), "100\\%");
    }

    #[test]
    fn date_column_maps_supported_fields_and_rejects_others() {
        assert_eq!(date_column(Some("appliedAt")), Some("j.applied_at"));
        assert_eq!(date_column(Some("postingDate")), Some("j.created_at"));
        assert_eq!(
            date_column(Some("lastCheckedAt")),
            Some("j.last_checked_at")
        );
        assert_eq!(date_column(Some("createdAt")), None);
        assert_eq!(date_column(Some("")), None);
        assert_eq!(date_column(None), None);
    }

    #[test]
    fn date_boundaries_bracket_same_day_iso_timestamps() {
        let start = date_from_boundary("2026-08-23");
        let end = date_to_boundary("2026-08-23");
        assert_eq!(start, "2026-08-23");
        assert_eq!(end, "2026-08-23~");

        // A bare-date stored value is within [start, end].
        let bare = "2026-08-23";
        assert!(bare >= start.as_str() && bare <= end.as_str());

        // Start-of-day and end-of-day ISO timestamps are within [start, end].
        let midnight = "2026-08-23T00:00:00";
        let end_of_day = "2026-08-23T23:59:59.999999999";
        assert!(midnight >= start.as_str() && midnight <= end.as_str());
        assert!(end_of_day >= start.as_str() && end_of_day <= end.as_str());

        // Timestamps on neighboring days fall outside the range.
        let prev_day = "2026-08-22T23:59:59";
        let next_day = "2026-08-24T00:00:00";
        assert!(prev_day < start.as_str());
        assert!(next_day > end.as_str());
    }

    fn test_connection() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        migrate(&connection).unwrap();
        connection
    }

    #[test]
    fn job_projections_keep_both_company_scores_and_stable_column_counts() {
        let conn = test_connection();
        let timestamp = "2026-01-01T00:00:00Z";
        conn.execute(
            "INSERT INTO companies (id, name, company_stability, employment_stability,
                                    created_at, updated_at)
             VALUES ('projection-company', 'Projection Co', 4, 2, ?1, ?1)",
            [timestamp],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (id, company_id, title, url, canonical_url, status,
                               posting_state, source, is_new_from_watch, watch_disposition,
                               company_stability, created_at, updated_at)
             VALUES ('projection-job', 'projection-company', 'Projection Role',
                     'https://example.test/projection', 'https://example.test/projection',
                     'wishlist', 'active', 'greenhouse', 1, 'new', 4, ?1, ?1)",
            [timestamp],
        )
        .unwrap();

        assert_eq!(JOB_COL_COUNT, 27);
        let mut job_columns_stmt = conn.prepare("PRAGMA table_info(jobs)").unwrap();
        let job_table_columns = job_columns_stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(!job_table_columns
            .iter()
            .any(|column| column == "employment_stability"));
        assert_eq!(job_cols(Some("j")).split(", ").count(), JOB_COL_COUNT);
        assert!(job_cols(Some("j")).contains("c.company_stability"));
        assert!(job_cols(Some("j")).contains("c.employment_stability"));
        assert_eq!(
            conn.prepare(&format!(
                "SELECT {JOB_PAGE_PROJECTION} FROM jobs j JOIN companies c ON c.id = j.company_id"
            ))
            .unwrap()
            .column_count(),
            JOB_PAGE_PROJECTION_COUNT
        );
        assert_eq!(
            conn.prepare(&format!("SELECT {WATCH_ROLE_PROJECTION} FROM jobs j JOIN companies c ON c.id = j.company_id"))
                .unwrap()
                .column_count(),
            WATCH_ROLE_PROJECTION_COUNT
        );

        let assert_scores = |value: serde_json::Value| {
            assert_eq!(value["companyStability"], 4);
            assert_eq!(value["employmentStability"], 2);
        };
        assert_scores(
            serde_json::to_value(get_job_by_id(&conn, "projection-job").unwrap().unwrap()).unwrap(),
        );
        assert_scores(
            serde_json::to_value(
                &list_jobs(
                    &conn,
                    JobFilters {
                        new_from_watch: Some(true),
                        ..JobFilters::default()
                    },
                )
                .unwrap()[0]
                    .job,
            )
            .unwrap(),
        );
        assert_scores(
            serde_json::to_value(
                &list_jobs_page(
                    &conn,
                    JobFilters {
                        new_from_watch: Some(true),
                        ..JobFilters::default()
                    },
                    JobSort::default(),
                    None,
                    None,
                )
                .unwrap()
                .jobs[0]
                    .job,
            )
            .unwrap(),
        );
        assert_scores(
            serde_json::to_value(
                &list_watch_roles_page(
                    &conn,
                    WatchRoleFilters {
                        new_only: Some(true),
                        ..WatchRoleFilters::default()
                    },
                    None,
                )
                .unwrap()
                .jobs[0]
                    .job,
            )
            .unwrap(),
        );
        let detail = get_job_detail(&conn, "projection-job").unwrap().unwrap();
        assert_scores(serde_json::to_value(detail.job).unwrap());
        assert_eq!(detail.company.scores.company_stability, Some(4));
        assert_eq!(detail.company.scores.employment_stability, Some(2));
    }

    #[test]
    fn jobs_page_uses_stable_created_at_id_cursor_and_compact_projection() {
        let conn = test_connection();
        let timestamp = "2026-01-01T00:00:00Z";
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES ('page-company', 'Page Co', ?1, ?1)",
            [timestamp],
        ).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for index in 0..205 {
            let id = format!("page-{index:03}");
            let url = format!("https://example.test/jobs/{index}");
            tx.execute(
                "INSERT INTO jobs (id, company_id, title, url, canonical_url, status, posting_state, source,
                                   notes, description, is_new_from_watch, missing_from_sync_count,
                                   created_at, updated_at)
                 VALUES (?1, 'page-company', ?2, ?3, ?3, 'wishlist', 'active', 'manual', 'private note',
                         'long description', 0, 0, ?4, ?4)",
                params![id, format!("Role {index}"), url, timestamp],
            ).unwrap();
        }
        tx.commit().unwrap();

        let first =
            list_jobs_page(&conn, JobFilters::default(), JobSort::default(), None, None).unwrap();
        assert_eq!(first.jobs.len(), JOB_PAGE_SIZE);
        let cursor = first
            .next_cursor
            .clone()
            .expect("there should be a second page");
        assert_eq!(first.jobs.first().unwrap().job.id, "page-000");
        assert_eq!(first.jobs.last().unwrap().job.id, "page-099");
        let second = list_jobs_page(
            &conn,
            JobFilters::default(),
            JobSort::default(),
            None,
            Some(cursor),
        )
        .unwrap();
        assert_eq!(second.jobs.len(), JOB_PAGE_SIZE);
        assert_eq!(second.jobs.first().unwrap().job.id, "page-100");
        assert_eq!(second.jobs.last().unwrap().job.id, "page-199");
        let third = list_jobs_page(
            &conn,
            JobFilters::default(),
            JobSort::default(),
            None,
            second.next_cursor,
        )
        .unwrap();
        assert_eq!(
            third
                .jobs
                .iter()
                .map(|item| item.job.id.as_str())
                .collect::<Vec<_>>(),
            ["page-200", "page-201", "page-202", "page-203", "page-204"]
        );
        assert!(third.next_cursor.is_none());
        // total_count ignores the cursor, so it is the same on every page.
        assert_eq!(
            [first.total_count, second.total_count, third.total_count],
            [205, 205, 205]
        );

        let json = serde_json::to_value(&first.jobs[0]).unwrap();
        assert!(json["job"].get("description").is_none());
        assert!(json["job"].get("notes").is_none());
    }

    #[test]
    fn jobs_page_supports_posting_application_appeal_and_company_sorts() {
        let conn = test_connection();
        for (id, name) in [
            ("company-zulu", "Zulu"),
            ("company-alpha", "alpha"),
            ("company-alpha-upper", "Alpha"),
            ("company-beta", "Beta"),
        ] {
            conn.execute(
                "INSERT INTO companies (id, name, created_at, updated_at) VALUES (?1, ?2, '2026-01-01', '2026-01-01')",
                params![id, name],
            )
            .unwrap();
        }
        for (id, company, status, applied_at, created_at, appeal) in [
            (
                "track-old",
                "company-zulu",
                "wishlist",
                None,
                "2025-01-01T00:00:00Z",
                Some(2_i64),
            ),
            (
                "track-new",
                "company-alpha",
                "wishlist",
                None,
                "2025-04-01T00:00:00Z",
                Some(5_i64),
            ),
            (
                "applied-old",
                "company-beta",
                "applied",
                Some("2025-01-10T00:00:00Z"),
                "2025-03-01T00:00:00Z",
                None,
            ),
            (
                "applied-new",
                "company-alpha-upper",
                "applied",
                Some("2025-02-02T00:00:00Z"),
                "2024-12-01T00:00:00Z",
                Some(1_i64),
            ),
            (
                "applied-no-date",
                "company-beta",
                "applied",
                None,
                "2025-05-01T00:00:00Z",
                Some(5_i64),
            ),
        ] {
            let url = format!("https://example.test/jobs/{id}");
            conn.execute(
                "INSERT INTO jobs (id, company_id, title, url, canonical_url, status, applied_at,
                                   posting_state, source, appeal, created_at, updated_at)
                 VALUES (?1, ?2, ?1, ?3, ?3, ?4, ?5, 'active', 'manual', ?6, ?7, ?7)",
                params![id, company, url, status, applied_at, appeal, created_at],
            )
            .unwrap();
        }

        let ids = |sort, sort_spec, filters: JobFilters| {
            list_jobs_page(&conn, filters, sort, sort_spec, None)
                .unwrap()
                .jobs
                .into_iter()
                .map(|item| item.job.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(JobSort::NewestPosting, None, JobFilters::default()),
            [
                "applied-no-date",
                "track-new",
                "applied-old",
                "track-old",
                "applied-new"
            ]
        );
        assert_eq!(
            ids(JobSort::Oldest, None, JobFilters::default()),
            [
                "applied-new",
                "track-old",
                "applied-old",
                "track-new",
                "applied-no-date"
            ]
        );
        assert_eq!(
            ids(
                JobSort::Oldest,
                None,
                JobFilters {
                    status: Some("applied".into()),
                    ..JobFilters::default()
                },
            ),
            ["applied-old", "applied-new", "applied-no-date"]
        );
        assert_eq!(
            ids(JobSort::AppealHighToLow, None, JobFilters::default()),
            [
                "applied-no-date",
                "track-new",
                "track-old",
                "applied-new",
                "applied-old"
            ]
        );
        assert_eq!(
            ids(JobSort::AppealLowToHigh, None, JobFilters::default()),
            [
                "applied-new",
                "track-old",
                "applied-no-date",
                "track-new",
                "applied-old"
            ]
        );
        assert_eq!(
            ids(JobSort::CompanyAz, None, JobFilters::default()),
            [
                "applied-new",
                "track-new",
                "applied-no-date",
                "applied-old",
                "track-old"
            ]
        );

        let applied_filters = JobFilters {
            status: Some("applied".into()),
            ..JobFilters::default()
        };
        let sort_spec = |field, direction| Some(JobListSort { field, direction });
        assert_eq!(
            ids(
                JobSort::NewestPosting,
                sort_spec(JobListSortField::AppliedAt, JobListSortDirection::Ascending),
                applied_filters.clone(),
            ),
            ["applied-old", "applied-new", "applied-no-date"]
        );
        assert_eq!(
            ids(
                JobSort::NewestPosting,
                sort_spec(
                    JobListSortField::AppliedAt,
                    JobListSortDirection::Descending
                ),
                applied_filters.clone(),
            ),
            ["applied-new", "applied-old", "applied-no-date"]
        );
        assert_eq!(
            ids(
                JobSort::NewestPosting,
                sort_spec(
                    JobListSortField::PostingDate,
                    JobListSortDirection::Ascending
                ),
                applied_filters.clone(),
            ),
            ["applied-new", "applied-old", "applied-no-date"]
        );
        assert_eq!(
            ids(
                JobSort::NewestPosting,
                sort_spec(
                    JobListSortField::PostingDate,
                    JobListSortDirection::Descending
                ),
                applied_filters.clone(),
            ),
            ["applied-no-date", "applied-old", "applied-new"]
        );
        assert_eq!(
            ids(
                JobSort::NewestPosting,
                sort_spec(JobListSortField::Appeal, JobListSortDirection::Ascending),
                applied_filters.clone(),
            ),
            ["applied-new", "applied-no-date", "applied-old"]
        );
        assert_eq!(
            ids(
                JobSort::NewestPosting,
                sort_spec(JobListSortField::Appeal, JobListSortDirection::Descending),
                applied_filters.clone(),
            ),
            ["applied-no-date", "applied-new", "applied-old"]
        );
        assert_eq!(
            ids(
                JobSort::NewestPosting,
                sort_spec(
                    JobListSortField::CompanyName,
                    JobListSortDirection::Ascending
                ),
                applied_filters.clone(),
            ),
            ["applied-new", "applied-no-date", "applied-old"]
        );
        assert_eq!(
            ids(
                JobSort::NewestPosting,
                sort_spec(
                    JobListSortField::CompanyName,
                    JobListSortDirection::Descending
                ),
                applied_filters,
            ),
            ["applied-no-date", "applied-old", "applied-new"]
        );
    }

    // Feature: company-employment-stability, Property 8/9: nullable score order,
    // matching keyset pages, totals, and conjunctive minimum filters.
    #[test]
    fn employment_sort_and_minimum_filters_page_with_matching_totals() {
        let conn = test_connection();
        for (id, name, company_stability, employment_stability) in [
            ("stable-a", "Stable A", Some(4_i64), Some(2_i64)),
            ("stable-b", "Stable B", Some(4_i64), Some(5_i64)),
            (
                "unscored-employment",
                "Unscored Employment",
                Some(5_i64),
                None,
            ),
            ("unscored-company", "Unscored Company", None, Some(3_i64)),
        ] {
            conn.execute(
                "INSERT INTO companies (id, name, company_stability, employment_stability,
                                        created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, '2026-01-01', '2026-01-01')",
                params![id, name, company_stability, employment_stability],
            )
            .unwrap();
        }

        for (id, company_id, cache, title) in [
            ("employment-01", "stable-a", Some(4_i64), "Stable Role"),
            ("employment-02", "stable-a", Some(4_i64), "Stable Role"),
            ("employment-03", "stable-b", Some(4_i64), "Stable Role"),
            ("employment-04", "stable-b", Some(4_i64), "Stable Role"),
            (
                "employment-05",
                "unscored-employment",
                Some(5_i64),
                "Stable Role",
            ),
            ("employment-06", "unscored-company", None, "Stable Role"),
        ] {
            let url = format!("https://example.test/jobs/{id}");
            conn.execute(
                "INSERT INTO jobs (id, company_id, title, url, canonical_url, status,
                                   posting_state, source, company_stability, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?4, 'wishlist', 'active', 'manual', ?5,
                         '2026-01-01', '2026-01-01')",
                params![id, company_id, title, url, cache],
            )
            .unwrap();
        }

        let filters = JobFilters {
            search: Some("Stable".into()),
            min_company_stability: Some(4),
            min_employment_stability: Some(2),
            ..JobFilters::default()
        };
        let sort = JobListSort {
            field: JobListSortField::EmploymentStability,
            direction: JobListSortDirection::Descending,
        };
        let ascending = list_jobs_page_sized(
            &conn,
            JobFilters::default(),
            JobSort::NewestPosting,
            Some(JobListSort {
                field: JobListSortField::EmploymentStability,
                direction: JobListSortDirection::Ascending,
            }),
            None,
            10,
        )
        .unwrap();
        assert_eq!(
            ascending
                .jobs
                .iter()
                .map(|item| item.job.id.as_str())
                .collect::<Vec<_>>(),
            [
                "employment-01",
                "employment-02",
                "employment-06",
                "employment-03",
                "employment-04",
                "employment-05",
            ]
        );

        let first = list_jobs_page_sized(
            &conn,
            filters.clone(),
            JobSort::NewestPosting,
            Some(sort),
            None,
            2,
        )
        .unwrap();
        assert_eq!(first.total_count, 4);
        assert_eq!(
            first
                .jobs
                .iter()
                .map(|item| item.job.id.as_str())
                .collect::<Vec<_>>(),
            ["employment-03", "employment-04"]
        );
        assert_eq!(first.jobs[0].job.employment_stability, Some(5));

        let second = list_jobs_page_sized(
            &conn,
            filters.clone(),
            JobSort::NewestPosting,
            Some(sort),
            first.next_cursor,
            2,
        )
        .unwrap();
        assert_eq!(second.total_count, 4);
        assert_eq!(
            second
                .jobs
                .iter()
                .map(|item| item.job.id.as_str())
                .collect::<Vec<_>>(),
            ["employment-01", "employment-02"]
        );
        assert!(second.next_cursor.is_none());

        let ids = list_job_ids(&conn, filters).unwrap();
        assert_eq!(ids.len(), 4);
        assert!(ids.iter().all(|id| {
            matches!(
                id.as_str(),
                "employment-01" | "employment-02" | "employment-03" | "employment-04"
            )
        }));
    }

    #[test]
    fn jobs_page_ease_sort_orders_scores_and_paginates_nulls_last() {
        let conn = test_connection();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at)
             VALUES ('ease-company', 'Ease Company', '2026-01-01', '2026-01-01')",
            [],
        )
        .unwrap();
        for (id, score) in [
            ("ease-a", Some(5_i64)),
            ("ease-b", Some(1_i64)),
            ("ease-c", Some(5_i64)),
            ("ease-d", None),
            ("ease-e", Some(3_i64)),
            ("ease-f", None),
        ] {
            let url = format!("https://example.test/{id}");
            conn.execute(
                "INSERT INTO jobs (id, company_id, title, url, canonical_url, status,
                                   posting_state, source, application_ease, created_at, updated_at)
                 VALUES (?1, 'ease-company', ?1, ?2, ?2, 'applied',
                         'active', 'manual', ?3, '2026-01-01', '2026-01-01')",
                params![id, url, score],
            )
            .unwrap();
        }
        for (direction, expected) in [
            (
                JobListSortDirection::Descending,
                ["ease-a", "ease-c", "ease-e", "ease-b", "ease-d", "ease-f"],
            ),
            (
                JobListSortDirection::Ascending,
                ["ease-b", "ease-e", "ease-a", "ease-c", "ease-d", "ease-f"],
            ),
        ] {
            for status in [None, Some("applied".to_string())] {
                let mut cursor = None;
                let mut ids = Vec::new();
                loop {
                    let page = list_jobs_page_sized(
                        &conn,
                        JobFilters {
                            status: status.clone(),
                            ..JobFilters::default()
                        },
                        JobSort::NewestPosting,
                        Some(JobListSort {
                            field: JobListSortField::ApplicationEase,
                            direction,
                        }),
                        cursor,
                        1,
                    )
                    .unwrap();
                    ids.extend(page.jobs.into_iter().map(|item| item.job.id));
                    cursor = page.next_cursor;
                    if cursor.is_none() {
                        break;
                    }
                    assert!(ids.len() < 7, "pagination must advance");
                }
                assert_eq!(ids, expected);
            }
        }
    }

    #[test]
    fn jobs_page_sort_cursors_cover_duplicate_and_null_keys() {
        let conn = test_connection();
        let companies = [
            ("company-a", "Alpha"),
            ("company-b", "Beta"),
            ("company-z", "Zulu"),
        ];
        for (id, name) in companies {
            conn.execute(
                "INSERT INTO companies (id, name, created_at, updated_at) VALUES (?1, ?2, '2026-01-01', '2026-01-01')",
                params![id, name],
            )
            .unwrap();
        }
        let tx = conn.unchecked_transaction().unwrap();
        for index in 0..205 {
            let id = format!("sort-page-{index:03}");
            let url = format!("https://example.test/sort-page/{index}");
            let company_id = companies[index % companies.len()].0;
            let status = if index % 2 == 0 {
                "applied"
            } else {
                "wishlist"
            };
            let created_at = format!("2025-{:02}-01T00:00:00Z", index % 12 + 1);
            let applied_at =
                (index % 7 != 0).then(|| format!("2024-{:02}-01T00:00:00Z", index % 12 + 1));
            let appeal = (index % 6 != 0).then_some((index % 5 + 1) as i64);
            tx.execute(
                "INSERT INTO jobs (id, company_id, title, url, canonical_url, status, applied_at,
                                   posting_state, source, appeal, created_at, updated_at)
                 VALUES (?1, ?2, ?1, ?3, ?3, ?4, ?5, 'active', 'manual', ?6, ?7, ?7)",
                params![id, company_id, url, status, applied_at, appeal, created_at],
            )
            .unwrap();
        }
        tx.commit().unwrap();

        let applied_filters = JobFilters {
            status: Some("applied".into()),
            ..JobFilters::default()
        };
        let mut cases = vec![
            (JobSort::NewestPosting, None, JobFilters::default()),
            (JobSort::Oldest, None, JobFilters::default()),
            (JobSort::Oldest, None, applied_filters.clone()),
            (JobSort::AppealHighToLow, None, JobFilters::default()),
            (JobSort::AppealLowToHigh, None, JobFilters::default()),
            (JobSort::CompanyAz, None, JobFilters::default()),
        ];
        for field in [
            JobListSortField::AppliedAt,
            JobListSortField::PostingDate,
            JobListSortField::Appeal,
            JobListSortField::ApplicationEase,
            JobListSortField::CompanyName,
            JobListSortField::CompanyStability,
            JobListSortField::EmploymentStability,
        ] {
            for direction in [
                JobListSortDirection::Ascending,
                JobListSortDirection::Descending,
            ] {
                cases.push((
                    JobSort::NewestPosting,
                    Some(JobListSort { field, direction }),
                    applied_filters.clone(),
                ));
                if field != JobListSortField::AppliedAt {
                    cases.push((
                        JobSort::NewestPosting,
                        Some(JobListSort { field, direction }),
                        JobFilters::default(),
                    ));
                }
            }
        }
        for (sort, sort_spec, filters) in cases {
            let mut cursor = None;
            let mut ids = Vec::new();
            loop {
                let page = list_jobs_page(&conn, filters.clone(), sort, sort_spec, cursor).unwrap();
                ids.extend(page.jobs.into_iter().map(|item| item.job.id));
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            let unique_ids = ids.iter().collect::<HashSet<_>>();
            let expected_count = if filters.status.as_deref() == Some("applied") {
                103
            } else {
                205
            };
            assert_eq!(ids.len(), expected_count, "missing rows for {sort:?}");
            assert_eq!(
                unique_ids.len(),
                expected_count,
                "duplicate rows for {sort:?}"
            );

            let (where_sql, values) = job_filter_sql(&filters);
            let is_applied = filters.status.as_deref() == Some("applied");
            let effective_sort_spec =
                sort_spec.unwrap_or_else(|| sort_spec_from_legacy_sort(sort, is_applied));
            let sql = format!(
                "SELECT j.id FROM jobs j INNER JOIN companies c ON j.company_id = c.id{where_sql}{}",
                jobs_page_order_by(effective_sort_spec, is_applied)
            );
            let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                values.iter().map(|value| value.as_ref()).collect();
            let mut statement = conn.prepare(&sql).unwrap();
            let expected = statement
                .query_map(params_ref.as_slice(), |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(
                ids, expected,
                "cursor order differed for {sort:?} {sort_spec:?}"
            );
        }
    }

    #[test]
    fn watch_role_pages_use_compact_rows_stable_cursors_and_live_search() {
        let conn = test_connection();
        let timestamp = "2026-01-01T00:00:00Z";
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES ('watch-page-company', 'Watch Co', ?1, ?1)",
            [timestamp],
        )
        .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for index in 0..205 {
            let id = format!("watch-page-{index:03}");
            let url = format!("https://example.test/watch/{index}");
            tx.execute(
                "INSERT INTO jobs (id, company_id, title, url, canonical_url, status, posting_state, source,
                                   location, is_new_from_watch, missing_from_sync_count, notes, description,
                                   created_at, updated_at)
                 VALUES (?1, 'watch-page-company', ?2, ?3, ?3, 'wishlist', 'active', 'greenhouse',
                         'Remote', 1, 0, 'private note', 'long description', ?4, ?4)",
                params![id, format!("Watch Role {index}"), url, timestamp],
            )
            .unwrap();
        }
        tx.commit().unwrap();

        let filters = WatchRoleFilters {
            new_only: Some(true),
            ..WatchRoleFilters::default()
        };
        let first = list_watch_roles_page(&conn, filters.clone(), None).unwrap();
        assert_eq!(first.jobs.len(), JOB_PAGE_SIZE);
        assert_eq!(first.jobs.first().unwrap().job.id, "watch-page-204");
        assert_eq!(first.jobs.last().unwrap().job.id, "watch-page-105");
        let second = list_watch_roles_page(&conn, filters.clone(), first.next_cursor).unwrap();
        assert_eq!(second.jobs.len(), JOB_PAGE_SIZE);
        assert_eq!(second.jobs.first().unwrap().job.id, "watch-page-104");
        let third = list_watch_roles_page(&conn, filters, second.next_cursor).unwrap();
        assert_eq!(third.jobs.len(), 5);
        assert!(third.next_cursor.is_none());

        let json = serde_json::to_value(&first.jobs[0]).unwrap();
        assert!(json["job"].get("url").is_some());
        assert!(json["job"].get("description").is_none());
        assert!(json["job"].get("notes").is_none());

        let searched = list_watch_roles_page(
            &conn,
            WatchRoleFilters {
                new_only: Some(true),
                search: Some("Role 204".into()),
                ..WatchRoleFilters::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(
            searched
                .jobs
                .iter()
                .map(|role| role.job.id.as_str())
                .collect::<Vec<_>>(),
            vec!["watch-page-204"]
        );
    }

    #[test]
    fn paged_and_id_queries_share_archived_search_filters() {
        let conn = test_connection();
        let timestamp = "2026-01-01T00:00:00Z";
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES ('filter-company', 'Filter Co', ?1, ?1)",
            [timestamp],
        ).unwrap();
        for (id, title, status) in [
            ("archived-one", "Needle archived", "archived"),
            ("rejected-one", "Needle rejected", "rejected"),
            ("active-one", "Needle active", "wishlist"),
            ("archived-other", "Different title", "archived"),
        ] {
            let url = format!("https://example.test/{id}");
            conn.execute(
                "INSERT INTO jobs (id, company_id, title, url, canonical_url, status, posting_state, source,
                                   is_new_from_watch, missing_from_sync_count, created_at, updated_at)
                 VALUES (?1, 'filter-company', ?2, ?3, ?3, ?4, 'active', 'manual', 0, 0, ?5, ?5)",
                params![id, title, url, status, timestamp],
            ).unwrap();
        }
        let filters = JobFilters {
            is_archived: Some(true),
            search: Some("Needle".into()),
            ..JobFilters::default()
        };
        let legacy = list_jobs(&conn, filters.clone()).unwrap();
        let page = list_jobs_page(&conn, filters.clone(), JobSort::default(), None, None).unwrap();
        let ids = list_job_ids(&conn, filters).unwrap();
        let mut expected = legacy
            .iter()
            .map(|item| item.job.id.clone())
            .collect::<Vec<_>>();
        let mut paged = page
            .jobs
            .iter()
            .map(|item| item.job.id.clone())
            .collect::<Vec<_>>();
        expected.sort();
        paged.sort();
        let mut selected = ids;
        selected.sort();
        assert_eq!(paged, expected);
        assert_eq!(selected, expected);
        assert_eq!(
            expected,
            vec!["archived-one".to_string(), "rejected-one".to_string()]
        );
    }

    fn insert_watch_pending_job(
        conn: &Connection,
        company_id: &str,
        title: &str,
        url: &str,
    ) -> String {
        let id = create_id();
        let timestamp = now_iso();
        let canonical = normalize_canonical_url(url).unwrap();
        conn.execute(
            r#"INSERT INTO jobs (
                id, company_id, title, url, canonical_url, source_external_id, status, applied_at,
                posting_state, last_checked_at, last_check_result, source, notes, location,
                is_new_from_watch, missing_from_sync_count, created_at, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,'wishlist',NULL,'unknown',NULL,NULL,'ats',NULL,NULL,1,0,?7,?7)"#,
            params![id, company_id, title, url, canonical, format!("ext-{id}"), timestamp],
        )
        .unwrap();
        id
    }

    #[test]
    fn title_fallback_consumes_shared_metadata() {
        let metadata =
            extract_job_metadata(r#"<meta property="og:title" content="Shared Resolver Title">"#);

        assert_eq!(
            title_from_metadata("https://example.com/jobs/123", Some(&metadata)),
            "Shared Resolver Title"
        );
    }

    #[tokio::test]
    async fn manual_title_is_preserved() {
        let title = resolve_title_from_url(
            "file:///this-would-fail-if-fetched",
            Some("  Manually Entered Title  "),
        )
        .await;

        assert_eq!(title, "Manually Entered Title");
    }

    #[test]
    fn list_jobs_excludes_pending_watch_discoveries_by_default() {
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Acme", None).unwrap();
        let (tracked, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/tracked",
            "Tracked Role",
            Some("Acme"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let pending_id = insert_watch_pending_job(
            &conn,
            &company.id,
            "Pending Role",
            "https://example.com/jobs/pending",
        );

        let pipeline = list_jobs(&conn, JobFilters::default()).unwrap();
        let ids: Vec<_> = pipeline.iter().map(|item| item.job.id.as_str()).collect();
        assert!(ids.contains(&tracked.id.as_str()));
        assert!(!ids.contains(&pending_id.as_str()));

        let inbox = list_jobs(
            &conn,
            JobFilters {
                new_from_watch: Some(true),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].job.id, pending_id);
    }

    #[test]
    fn list_jobs_searches_posting_url_and_filters_overlapping_salary_ranges() {
        let conn = test_connection();
        let (url_match, _) = create_job_from_url(
            &conn,
            "https://example.com/openings/unique-posting-code",
            "Senior Engineer",
            Some("Acme Research"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let (salary_job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/salary-role",
            "Salary Role",
            Some("Acme Research"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let (open_ended, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/open-ended",
            "Open Ended",
            Some("Acme Research"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE jobs SET salary_min=120000, salary_max=180000 WHERE id=?1",
            [&salary_job.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE jobs SET salary_min=200000, salary_max=NULL WHERE id=?1",
            [&open_ended.id],
        )
        .unwrap();

        let by_url = list_jobs(
            &conn,
            JobFilters {
                search: Some("UNIQUE-POSTING-CODE".into()),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert!(by_url.iter().any(|item| item.job.id == url_match.id));
        let overlap = list_jobs(
            &conn,
            JobFilters {
                salary_min: Some(175000),
                salary_max: Some(210000),
                ..JobFilters::default()
            },
        )
        .unwrap();
        let overlap_ids: Vec<_> = overlap.iter().map(|item| item.job.id.as_str()).collect();
        assert!(overlap_ids.contains(&salary_job.id.as_str()));
        assert!(overlap_ids.contains(&open_ended.id.as_str()));
        assert_eq!(overlap.len(), 2);
        let upper_bound = list_jobs(
            &conn,
            JobFilters {
                salary_max: Some(119999),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert!(upper_bound.is_empty());
        let lower_open = list_jobs(
            &conn,
            JobFilters {
                salary_max: Some(120000),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert_eq!(lower_open.len(), 1);
        assert_eq!(lower_open[0].job.id, salary_job.id);
    }

    #[test]
    fn update_job_persists_and_validates_salary_bounds() {
        let conn = test_connection();
        let (job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/salary-update",
            "Salary Update",
            Some("Acme"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let saved = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                salary_min: Some(Some(100000)),
                salary_max: Some(Some(150000)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(saved.job.salary_min, Some(100000));
        assert_eq!(saved.job.salary_max, Some(150000));
        let error = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                salary_min: Some(Some(160000)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("minimum no greater than maximum"));
    }

    #[test]
    fn pipeline_counts_exclude_pending_watch_discoveries() {
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Acme", None).unwrap();
        create_job_from_url(
            &conn,
            "https://example.com/jobs/tracked",
            "Tracked Role",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();
        insert_watch_pending_job(
            &conn,
            &company.id,
            "Pending Role",
            "https://example.com/jobs/pending",
        );

        let counts = get_pipeline_counts(&conn).unwrap();
        assert_eq!(counts.get("all"), Some(&1));
        assert_eq!(counts.get("wishlist"), Some(&1));
    }

    #[test]
    fn approve_watch_job_clears_flag_and_keeps_wishlist() {
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Acme", None).unwrap();
        let job_id = insert_watch_pending_job(
            &conn,
            &company.id,
            "Pending Role",
            "https://example.com/jobs/pending",
        );

        let approved = approve_watch_job(&conn, &job_id).unwrap();
        assert!(!approved.is_new_from_watch);
        assert_eq!(approved.status, "wishlist");

        let events: Vec<String> = conn
            .prepare("SELECT type FROM job_events WHERE job_id = ?1 ORDER BY occurred_at")
            .unwrap()
            .query_map(params![job_id], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert!(events.iter().any(|t| t == "approved_from_watch"));

        let counts = get_pipeline_counts(&conn).unwrap();
        assert_eq!(counts.get("wishlist"), Some(&1));
        let inbox = list_jobs(
            &conn,
            JobFilters {
                new_from_watch: Some(true),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert!(inbox.is_empty());
    }

    #[test]
    fn dismiss_watch_job_keeps_posting_open_but_hides_it_from_pipeline() {
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Acme", None).unwrap();
        let job_id = insert_watch_pending_job(
            &conn,
            &company.id,
            "Pending Role",
            "https://example.com/jobs/pending",
        );

        let dismissed = dismiss_watch_job(&conn, &job_id).unwrap();
        assert!(!dismissed.is_new_from_watch);
        assert_eq!(dismissed.status, "wishlist");
        assert_eq!(dismissed.watch_disposition.as_deref(), Some("dismissed"));

        let events: Vec<String> = conn
            .prepare("SELECT type FROM job_events WHERE job_id = ?1")
            .unwrap()
            .query_map(params![job_id], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert!(events.iter().any(|t| t == "dismissed_from_watch"));

        let counts = get_pipeline_counts(&conn).unwrap();
        assert_eq!(counts.get("all"), Some(&0));
        assert_eq!(counts.get("closed"), Some(&0));
        assert_eq!(counts.get("wishlist"), Some(&0));
        let pipeline = list_jobs(&conn, JobFilters::default()).unwrap();
        assert!(pipeline.is_empty());
        let inbox = list_jobs(
            &conn,
            JobFilters {
                new_from_watch: Some(true),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert!(inbox.is_empty());
    }

    #[test]
    fn open_watch_positions_include_dismissed_roles_and_can_save_them_again() {
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Acme", None).unwrap();
        let job_id = insert_watch_pending_job(
            &conn,
            &company.id,
            "Pending Role",
            "https://example.com/jobs/pending",
        );
        conn.execute(
            "UPDATE jobs SET source = 'greenhouse', posting_state = 'active' WHERE id = ?1",
            params![job_id],
        )
        .unwrap();

        dismiss_watch_job(&conn, &job_id).unwrap();
        let positions = list_watch_roles_page(
            &conn,
            WatchRoleFilters {
                company_id: Some(company.id),
                open_only: Some(true),
                ..WatchRoleFilters::default()
            },
            None,
        )
        .unwrap()
        .jobs;
        assert_eq!(positions.len(), 1);
        assert_eq!(
            positions[0].job.watch_disposition.as_deref(),
            Some("dismissed")
        );

        let saved = save_open_watch_job(&conn, &job_id).unwrap();
        assert_eq!(saved.watch_disposition.as_deref(), Some("saved"));
        assert_eq!(saved.status, "wishlist");
        assert_eq!(list_jobs(&conn, JobFilters::default()).unwrap().len(), 1);
        assert_eq!(
            get_pipeline_counts(&conn).unwrap().get("wishlist"),
            Some(&1)
        );
    }

    #[test]
    fn reset_dismissed_watch_job_only_allows_closed_legacy_roles() {
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Acme", None).unwrap();
        let job_id = insert_watch_pending_job(
            &conn,
            &company.id,
            "Pending Role",
            "https://example.com/jobs/pending",
        );
        conn.execute(
            "UPDATE jobs SET source = 'greenhouse', posting_state = 'active', status = 'closed' WHERE id = ?1",
            params![job_id],
        )
        .unwrap();
        dismiss_watch_job(&conn, &job_id).unwrap();

        let reset = reset_dismissed_watch_job(&conn, &job_id).unwrap();
        assert!(reset.is_new_from_watch);
        assert_eq!(reset.watch_disposition.as_deref(), Some("new"));
        assert_eq!(reset.status, "wishlist");

        conn.execute(
            "UPDATE jobs SET is_new_from_watch = 0, watch_disposition = 'dismissed', status = 'applied' WHERE id = ?1",
            params![job_id],
        )
        .unwrap();
        assert!(reset_dismissed_watch_job(&conn, &job_id).is_err());
    }

    #[test]
    fn watch_role_keywords_filter_new_roles_only() {
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Thinking Machine Labs", None).unwrap();

        let id1 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Software Engineer, Developer Productivity, AI Tools",
            "https://example.com/jobs/1",
        );
        let id2 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Research Engineer, Developer Experience, Tinker",
            "https://example.com/jobs/2",
        );
        let id3 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Software Engineer, Full stack",
            "https://example.com/jobs/3",
        );

        // A job that's manually added (is_new_from_watch = 0)
        let (tracked, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/tracked",
            "Product Designer",
            Some("Thinking Machine Labs"),
            None,
            None,
            None,
            None,
        )
        .unwrap();

        // Without keywords, all new_from_watch jobs are returned
        let inbox = list_jobs(
            &conn,
            JobFilters {
                new_from_watch: Some(true),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert_eq!(inbox.len(), 3);

        // Configure the structured global criteria so the query-time filter
        // engine keeps only "Software Engineer" titles. Since task 8.1, the
        // watch listing evaluates the resolved FilterCriteria in memory rather
        // than reading the legacy `watch_role_keywords` SQL (the legacy
        // write-through to structured criteria is wired in task 12.2).
        let mut criteria = crate::filtering::model::FilterCriteria::match_all();
        criteria.title.include = vec!["Software Engineer".to_string()];
        crate::filtering::resolver::set_global_criteria(&conn, &criteria).unwrap();

        // Now inbox should only have the two Software Engineer jobs
        let filtered_inbox = list_jobs(
            &conn,
            JobFilters {
                new_from_watch: Some(true),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert_eq!(filtered_inbox.len(), 2);
        let ids: Vec<_> = filtered_inbox
            .iter()
            .map(|item| item.job.id.as_str())
            .collect();
        assert!(ids.contains(&id1.as_str()));
        assert!(ids.contains(&id3.as_str()));
        assert!(!ids.contains(&id2.as_str()));

        // The regular pipeline should still include the tracked job,
        // even though it doesn't match the "Software Engineer" keyword,
        // because keywords only apply to new_from_watch.
        let pipeline = list_jobs(&conn, JobFilters::default()).unwrap();
        let pipeline_ids: Vec<_> = pipeline.iter().map(|item| item.job.id.as_str()).collect();
        assert!(pipeline_ids.contains(&tracked.id.as_str()));
    }

    #[test]
    fn set_watch_role_keywords_write_through_filters_new_roles() {
        // Proves the legacy setter's write-through to structured criteria works
        // end to end (Req 15.2): calling `set_watch_role_keywords` makes the
        // watch listing filter, because the query-time engine reads the
        // structured global criteria the setter wrote through to.
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Thinking Machine Labs", None).unwrap();

        let id1 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Software Engineer, Developer Productivity",
            "https://example.com/jobs/1",
        );
        let _id2 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Research Engineer, Developer Experience",
            "https://example.com/jobs/2",
        );
        let id3 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Software Engineer, Full stack",
            "https://example.com/jobs/3",
        );

        // Drive the legacy setter only — no direct structured write.
        set_watch_role_keywords(&conn, "Software Engineer").unwrap();

        // The legacy key is retained for rollback (Req 15.1).
        assert_eq!(
            get_watch_role_keywords(&conn).unwrap(),
            "Software Engineer".to_string()
        );

        // The structured global criteria were updated via write-through.
        let criteria = crate::filtering::resolver::get_global_criteria(&conn).unwrap();
        assert_eq!(
            criteria.title.include,
            vec!["Software Engineer".to_string()]
        );
        assert_eq!(
            criteria.title.match_mode,
            crate::filtering::model::MatchMode::Word
        );

        // The watch listing now filters to the two Software Engineer roles.
        let filtered = list_jobs(
            &conn,
            JobFilters {
                new_from_watch: Some(true),
                ..JobFilters::default()
            },
        )
        .unwrap();
        let ids: Vec<_> = filtered.iter().map(|item| item.job.id.as_str()).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&id1.as_str()));
        assert!(ids.contains(&id3.as_str()));
    }

    #[test]
    fn set_location_settings_writes_through_to_structured_criteria() {
        // Proves the location legacy setter writes through to the structured
        // global criteria's location fields (Req 15.2), while retaining the
        // legacy keys for rollback (Req 15.1).
        let conn = test_connection();

        set_location_settings(
            &conn,
            &LocationSettings {
                country: "United States".to_string(),
                cities: "San Francisco, New York".to_string(),
            },
        )
        .unwrap();

        // Legacy keys retained.
        let legacy = get_location_settings(&conn).unwrap();
        assert_eq!(legacy.country, "United States");
        assert_eq!(legacy.cities, "San Francisco, New York");

        // Structured global criteria updated via write-through.
        let criteria = crate::filtering::resolver::get_global_criteria(&conn).unwrap();
        assert_eq!(criteria.location.country, Some("United States".to_string()));
        assert_eq!(
            criteria.location.include,
            vec!["San Francisco".to_string(), "New York".to_string()]
        );

        // An empty country clears location.country on write-through.
        set_location_settings(
            &conn,
            &LocationSettings {
                country: "  ".to_string(),
                cities: "Remote".to_string(),
            },
        )
        .unwrap();
        let criteria = crate::filtering::resolver::get_global_criteria(&conn).unwrap();
        assert_eq!(criteria.location.country, None);
        assert_eq!(criteria.location.include, vec!["Remote".to_string()]);
    }

    #[test]
    fn favorite_toggle_and_pipeline_filtering() {
        let conn = test_connection();
        let (job1, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/role1",
            "Role 1",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();

        let (job2, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/role2",
            "Role 2",
            Some("Beta"),
            Some("applied"),
            None,
            None,
            None,
        )
        .unwrap();

        assert!(!job1.is_favorite);
        assert!(!job2.is_favorite);

        // Toggle job1 to favorite
        let toggled = toggle_job_favorite(&conn, &job1.id).unwrap();
        assert!(toggled.job.is_favorite);

        // Counts should show 1 favorite
        let counts = get_pipeline_counts(&conn).unwrap();
        assert_eq!(counts.get("favorites"), Some(&1));
        assert_eq!(counts.get("all"), Some(&2));

        // Filter list_jobs by favorites
        let fav_jobs = list_jobs(
            &conn,
            JobFilters {
                is_favorite: Some(true),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert_eq!(fav_jobs.len(), 1);
        assert_eq!(fav_jobs[0].job.id, job1.id);

        // Toggle job1 back to not favorite
        let toggled_back = toggle_job_favorite(&conn, &job1.id).unwrap();
        assert!(!toggled_back.job.is_favorite);
        let counts_after = get_pipeline_counts(&conn).unwrap();
        assert_eq!(counts_after.get("favorites"), Some(&0));

        // Update via update_job
        let updated = update_job(
            &conn,
            &job2.id,
            UpdateJobInput {
                is_favorite: Some(true),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert!(updated.job.is_favorite);
        assert!(updated.events.iter().any(|e| e.event_type == "favorited"));
    }

    #[test]
    fn delete_job_cascades_and_removes_records() {
        let conn = test_connection();
        let (job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/to-delete",
            "Role To Delete",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();

        // Add an event
        add_job_event(&conn, &job.id, "test_event", Some("Sample note")).unwrap();

        // Check records exist (1 for 'created' + 1 for 'test_event')
        let event_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM job_events WHERE job_id = ?1",
                params![job.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(event_count, 2);

        // Delete job
        delete_job(&conn, &job.id).unwrap();

        // Verify job and child records are gone
        assert!(get_job_by_id(&conn, &job.id).unwrap().is_none());
        let event_count_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM job_events WHERE job_id = ?1",
                params![job.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(event_count_after, 0);
        let company_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM companies WHERE id = ?1",
                params![job.company_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(company_count, 0);

        // Attempting to delete non-existent job errors
        assert!(delete_job(&conn, &job.id).is_err());
    }

    #[test]
    fn delete_job_removes_evidence_but_keeps_run_postings_history() {
        let conn = test_connection();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let (job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/evidence",
            "Role With Evidence",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();

        conn.execute(
            "INSERT INTO runs (id, run_type, status, trigger, owner_pid, owns_runner_lock,
                               started_at, stages_json, updated_at)
             VALUES ('run-1', 'posting_check', 'completed', 'desktop', 1, 0,
                     '2026-01-01T00:00:00Z', '[]', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO run_postings (run_id, job_id, ordinal, job_title, company_name,
                                       posting_url, state_at_start, status, posting_state)
             VALUES ('run-1', ?1, 0, 'Role With Evidence', 'Acme',
                     'https://example.com/jobs/evidence', 'unknown', 'completed', 'active')",
            params![job.id],
        )
        .unwrap();
        for (id, run_id) in [("ev-1", Some("run-1")), ("ev-2", None)] {
            conn.execute(
                "INSERT INTO posting_check_evidence (id, run_id, job_id, kind, attempted_at,
                     posting_state, reason_code, reason, evidence_version, evidence_json,
                     created_at)
                 VALUES (?1, ?2, ?3, 'authoritative', '2026-01-01T00:00:00Z', 'active',
                         'provider_listed_open', 'Open', 1, '{}', '2026-01-01T00:00:00Z')",
                params![id, run_id, job.id],
            )
            .unwrap();
        }

        delete_job(&conn, &job.id).unwrap();

        let count =
            |sql: &str| -> i64 { conn.query_row(sql, params![job.id], |r| r.get(0)).unwrap() };
        assert_eq!(
            count("SELECT COUNT(*) FROM posting_check_evidence WHERE job_id = ?1"),
            0
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM run_postings WHERE job_id = ?1"),
            1
        );
        assert!(get_job_by_id(&conn, &job.id).unwrap().is_none());
    }

    #[test]
    fn reassigning_jobs_reuses_destination_and_cleans_untracked_former_company() {
        let conn = test_connection();
        let (first, source) = create_job_from_url(
            &conn,
            "https://example.com/jobs/first",
            "First role",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();
        let (second, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/second",
            "Second role",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();

        let moved_first = update_job(
            &conn,
            &first.id,
            UpdateJobInput {
                company_name: Some("Target Co".into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(moved_first.company.name, "Target Co");
        assert!(moved_first
            .events
            .iter()
            .any(|event| event.event_type == "company_changed"));

        let moved_second = update_job(
            &conn,
            &second.id,
            UpdateJobInput {
                company_name: Some("  target co  ".into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(moved_second.company.id, moved_first.company.id);

        let source_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM companies WHERE id = ?1",
                params![source.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(source_exists, 0);
        let destination_jobs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM jobs WHERE company_id = ?1",
                params![moved_first.company.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(destination_jobs, 2);
    }

    #[test]
    fn reassigning_last_job_keeps_former_company_with_watch() {
        let conn = test_connection();
        let (job, source) = create_job_from_url(
            &conn,
            "https://example.com/jobs/watched",
            "Watched role",
            Some("Watched Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();
        crate::companies::insert_watch(&conn, &source.id, "greenhouse", "watched-acme").unwrap();

        update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                company_name: Some("Elsewhere".into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();

        let source_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM companies WHERE id = ?1",
                params![source.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(source_exists, 1);
    }

    #[test]
    fn reassigning_last_job_keeps_former_company_with_careers_history() {
        let conn = test_connection();
        let (job, source) = create_job_from_url(
            &conn,
            "https://example.com/jobs/monitored",
            "Monitored role",
            Some("Monitored Co"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO careers_page_snapshots (id, company_id, content_hash, normalized_text, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![create_id(), source.id, "hash", "careers copy", now_iso()],
        )
        .unwrap();

        update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                company_name: Some("Elsewhere".into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();

        let source_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM companies WHERE id = ?1",
                params![source.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(source_exists, 1);
    }

    #[test]
    fn archive_and_unarchive_job_workflow() {
        let conn = test_connection();
        let (job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/to-archive",
            "Role To Archive",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();

        // Archive job
        let archived = archive_job(&conn, &job.id).unwrap();
        assert_eq!(archived.job.status, "archived");

        // Check counts
        let counts = get_pipeline_counts(&conn).unwrap();
        assert_eq!(counts.get("archived"), Some(&1));
        assert_eq!(counts.get("archivedTotal"), Some(&1));

        // Filter list_jobs by is_archived = true
        let archived_list = list_jobs(
            &conn,
            JobFilters {
                is_archived: Some(true),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert_eq!(archived_list.len(), 1);
        assert_eq!(archived_list[0].job.id, job.id);

        // Filter list_jobs by is_archived = false
        let active_list = list_jobs(
            &conn,
            JobFilters {
                is_archived: Some(false),
                ..JobFilters::default()
            },
        )
        .unwrap();
        assert_eq!(active_list.len(), 0);

        // Unarchive job
        let restored = unarchive_job(&conn, &job.id, None).unwrap();
        assert_eq!(restored.job.status, "wishlist");

        let counts_after = get_pipeline_counts(&conn).unwrap();
        assert_eq!(counts_after.get("archived"), Some(&0));
        assert_eq!(counts_after.get("wishlist"), Some(&1));
    }

    #[test]
    fn delete_jobs_removes_each_unique_job() {
        let conn = test_connection();
        let (first, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/bulk-delete-first",
            "First role",
            Some("Acme"),
            Some("archived"),
            None,
            None,
            None,
        )
        .unwrap();
        let (second, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/bulk-delete-second-archived",
            "Second role",
            Some("Acme"),
            Some("archived"),
            None,
            None,
            None,
        )
        .unwrap();

        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        let deleted = delete_jobs(
            &conn,
            &[first.id.clone(), first.id.clone(), second.id.clone()],
        )
        .unwrap();
        conn.execute_batch("COMMIT").unwrap();

        assert_eq!(deleted, 2);
        assert!(get_job_by_id(&conn, &first.id).unwrap().is_none());
        assert!(get_job_by_id(&conn, &second.id).unwrap().is_none());
    }

    #[test]
    fn delete_jobs_rolls_back_as_a_batch_when_an_id_is_missing() {
        let conn = test_connection();
        let (job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/bulk-delete-rollback",
            "Role to keep",
            Some("Acme"),
            Some("archived"),
            None,
            None,
            None,
        )
        .unwrap();

        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        let result = delete_jobs(&conn, &[job.id.clone(), "missing-job".to_string()]);
        assert!(result.is_err());
        conn.execute_batch("ROLLBACK").unwrap();

        assert!(get_job_by_id(&conn, &job.id).unwrap().is_some());
    }

    #[test]
    fn unarchive_jobs_preserves_the_existing_applied_date_fallback() {
        let conn = test_connection();
        let (wishlist_job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/bulk-restore-wishlist",
            "Wishlist role",
            Some("Acme"),
            Some("archived"),
            None,
            None,
            None,
        )
        .unwrap();
        let (applied_job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/bulk-restore-applied",
            "Applied role",
            Some("Acme"),
            Some("archived"),
            Some("2026-01-15"),
            None,
            None,
        )
        .unwrap();

        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        let restored = unarchive_jobs(
            &conn,
            &[
                wishlist_job.id.clone(),
                applied_job.id.clone(),
                wishlist_job.id.clone(),
            ],
        )
        .unwrap();
        conn.execute_batch("COMMIT").unwrap();

        assert_eq!(restored, 2);
        assert_eq!(
            get_job_by_id(&conn, &wishlist_job.id)
                .unwrap()
                .unwrap()
                .status,
            "wishlist"
        );
        assert_eq!(
            get_job_by_id(&conn, &applied_job.id)
                .unwrap()
                .unwrap()
                .status,
            "applied"
        );
    }

    #[test]
    fn setting_status_to_closed_keeps_job_and_history() {
        let conn = test_connection();
        let (job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/closed",
            "Closed role",
            Some("Acme"),
            Some("applied"),
            None,
            None,
            None,
        )
        .unwrap();

        let result = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                status: Some("closed".into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();

        assert_eq!(result.job.status, "closed");
        let stored = get_job_by_id(&conn, &job.id)
            .unwrap()
            .expect("closed job kept");
        assert_eq!(stored.status, "closed");
        let detail = get_job_detail(&conn, &job.id).unwrap().unwrap();
        assert!(detail
            .events
            .iter()
            .any(|event| event.event_type == "status_changed"));
        assert!(detail.events.len() >= 2);
    }

    #[test]
    fn create_job_with_closed_status_is_allowed() {
        let conn = test_connection();
        let (job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/created-closed",
            "Closed at creation",
            Some("Acme"),
            Some("closed"),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(job.status, "closed");
        assert!(get_job_by_id(&conn, &job.id).unwrap().is_some());
    }

    #[test]
    fn appeal_is_optional_and_does_not_change_favorite_or_closed_status() {
        let conn = test_connection();
        let (job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/appeal",
            "Appealing role",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(job.appeal, None);
        assert!(!job.is_favorite);

        let favorited = set_job_favorite(&conn, &job.id, true).unwrap();
        assert!(favorited.job.is_favorite);

        let scored = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                appeal: Some(Some(5)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(scored.job.appeal, Some(5));
        assert!(scored.job.is_favorite);
        assert_eq!(
            scored
                .events
                .iter()
                .filter(|event| event.event_type == "favorited")
                .count(),
            1
        );

        let missing: UpdateJobInput = serde_json::from_str("{}").unwrap();
        assert!(missing.appeal.is_none());
        let clear_input: UpdateJobInput = serde_json::from_str(r#"{"appeal":null}"#).unwrap();
        assert_eq!(clear_input.appeal, Some(None));
        let set_input: UpdateJobInput = serde_json::from_str(r#"{"appeal":4}"#).unwrap();
        assert_eq!(set_input.appeal, Some(Some(4)));

        let cleared = update_job(&conn, &job.id, clear_input).unwrap();
        assert_eq!(cleared.job.appeal, None);
        assert!(cleared.job.is_favorite);

        assert!(update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                appeal: Some(Some(0)),
                ..UpdateJobInput::default()
            },
        )
        .is_err());
        assert!(update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                appeal: Some(Some(6)),
                ..UpdateJobInput::default()
            },
        )
        .is_err());
        assert_eq!(get_job_by_id(&conn, &job.id).unwrap().unwrap().appeal, None);

        let archived = archive_job(&conn, &job.id).unwrap();
        assert_eq!(archived.job.appeal, None);
        let restored = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                status: Some("wishlist".into()),
                appeal: Some(Some(3)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(restored.job.status, "wishlist");
        assert_eq!(restored.job.appeal, Some(3));

        let closed = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                status: Some("closed".into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(closed.job.status, "closed");
        assert_eq!(closed.job.appeal, Some(3));
        assert_eq!(
            get_job_by_id(&conn, &job.id).unwrap().unwrap().status,
            "closed"
        );
    }

    #[test]
    fn application_ease_is_optional_and_does_not_change_favorite_or_appeal() {
        let conn = test_connection();
        let (job, _) = create_job_from_url(
            &conn,
            "https://example.com/jobs/easy-apply",
            "Easy apply role",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(job.application_ease, None);
        assert_eq!(job.appeal, None);
        assert!(!job.is_favorite);

        let favorited = set_job_favorite(&conn, &job.id, true).unwrap();
        assert!(favorited.job.is_favorite);

        let scored = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                appeal: Some(Some(4)),
                application_ease: Some(Some(5)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(scored.job.application_ease, Some(5));
        assert_eq!(scored.job.appeal, Some(4));
        assert!(scored.job.is_favorite);
        let json = serde_json::to_value(&scored.job).unwrap();
        assert_eq!(json["applicationEase"], 5);
        assert!(json.get("application_ease").is_none());

        let missing: UpdateJobInput = serde_json::from_str("{}").unwrap();
        assert!(missing.application_ease.is_none());
        let clear_input: UpdateJobInput =
            serde_json::from_str(r#"{"applicationEase":null}"#).unwrap();
        assert_eq!(clear_input.application_ease, Some(None));
        let set_input: UpdateJobInput = serde_json::from_str(r#"{"applicationEase":2}"#).unwrap();
        assert_eq!(set_input.application_ease, Some(Some(2)));

        let unchanged = update_job(&conn, &job.id, missing).unwrap();
        assert_eq!(unchanged.job.application_ease, Some(5));
        assert_eq!(unchanged.job.appeal, Some(4));

        let cleared = update_job(&conn, &job.id, clear_input).unwrap();
        assert_eq!(cleared.job.application_ease, None);
        assert_eq!(cleared.job.appeal, Some(4));
        assert!(cleared.job.is_favorite);

        assert!(update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                application_ease: Some(Some(0)),
                ..UpdateJobInput::default()
            },
        )
        .is_err());
        assert!(update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                application_ease: Some(Some(6)),
                ..UpdateJobInput::default()
            },
        )
        .is_err());
        assert_eq!(
            get_job_by_id(&conn, &job.id)
                .unwrap()
                .unwrap()
                .application_ease,
            None
        );

        let restored = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                application_ease: Some(Some(3)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        let page = list_jobs_page(
            &conn,
            JobFilters {
                status: Some("wishlist".into()),
                ..JobFilters::default()
            },
            JobSort::NewestPosting,
            None,
            None,
        )
        .unwrap();
        let listed = page.jobs.iter().find(|item| item.job.id == job.id).unwrap();
        assert_eq!(listed.job.application_ease, Some(3));
        assert_eq!(restored.job.application_ease, Some(3));
        let listed_json = serde_json::to_value(listed).unwrap();
        assert_eq!(listed_json["job"]["applicationEase"], 3);
    }

    // ---- Company stability (spec company-stability-score, task 2.2) ----

    fn company_score_job(conn: &Connection, slug: &str) -> Job {
        create_job_from_url(
            conn,
            &format!("https://example.com/jobs/{slug}"),
            "Stability role",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap()
        .0
    }

    fn company_score_of(conn: &Connection, job_id: &str) -> Option<i64> {
        get_job_by_id(conn, job_id)
            .unwrap()
            .unwrap()
            .company_stability
    }

    /// Req 1.6, 2.1, 2.2, 2.3, 3.14: both company-owned scores round-trip through
    /// every read path, and every posting at the company exposes the same values.
    #[test]
    fn company_scores_round_trip_through_every_read_path_and_posting() {
        let conn = test_connection();
        let first = company_score_job(&conn, "stability-round-trip-first");
        let second = company_score_job(&conn, "stability-round-trip-second");

        for (company_score, employment_score) in [
            (None, None),
            (Some(1), Some(1)),
            (Some(2), Some(2)),
            (Some(3), Some(3)),
            (Some(4), Some(4)),
            (Some(5), Some(5)),
            (None, None),
        ] {
            let updated = update_job(
                &conn,
                &first.id,
                UpdateJobInput {
                    company_stability: Some(company_score),
                    employment_stability: Some(employment_score),
                    ..UpdateJobInput::default()
                },
            )
            .unwrap();
            let detail = get_job_detail(&conn, &first.id).unwrap().unwrap();
            let listed = list_jobs(&conn, JobFilters::default()).unwrap();
            let page = list_jobs_page(
                &conn,
                JobFilters::default(),
                JobSort::NewestPosting,
                None,
                None,
            )
            .unwrap();
            let expected_company = serde_json::json!(company_score);
            let expected_employment = serde_json::json!(employment_score);

            let read_jobs = vec![
                serde_json::to_value(&updated.job).unwrap(),
                serde_json::to_value(&detail.job).unwrap(),
            ]
            .into_iter()
            .chain(
                listed
                    .iter()
                    .map(|item| serde_json::to_value(&item.job).unwrap()),
            )
            .chain(
                page.jobs
                    .iter()
                    .map(|item| serde_json::to_value(&item.job).unwrap()),
            )
            .collect::<Vec<_>>();
            assert!(read_jobs.iter().any(|job| job["id"] == second.id));
            for job_json in read_jobs {
                let object = job_json.as_object().unwrap();
                assert!(object.contains_key("companyStability"));
                assert!(object.contains_key("employmentStability"));
                assert_eq!(object["companyStability"], expected_company);
                assert_eq!(object["employmentStability"], expected_employment);
            }

            let caches: Vec<Option<i64>> = conn
                .prepare("SELECT company_stability FROM jobs WHERE company_id = ?1 ORDER BY id")
                .unwrap()
                .query_map(params![first.company_id], |row| row.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(caches, vec![company_score, company_score]);
        }
    }

    /// Req 2.1, 2.3, 3.14, 3.16, 3.17: a score write is company-scoped, while
    /// posting scores, favorites, status, notes, and events remain per-job.
    #[test]
    fn company_score_writes_fan_out_without_changing_posting_state() {
        let conn = test_connection();
        let first = company_score_job(&conn, "stability-independent-first");
        let second = company_score_job(&conn, "stability-independent-second");
        set_job_favorite(&conn, &first.id, true).unwrap();
        update_job(
            &conn,
            &first.id,
            UpdateJobInput {
                appeal: Some(Some(2)),
                application_ease: Some(Some(5)),
                company_stability: Some(Some(4)),
                employment_stability: Some(Some(2)),
                notes: Some(Some("recruiter call".into())),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        let second_before = get_job_by_id(&conn, &second.id).unwrap().unwrap();
        let events_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM job_events WHERE job_id IN (?1, ?2)",
                params![first.id, second.id],
                |row| row.get(0),
            )
            .unwrap();

        let rescored = update_job(
            &conn,
            &first.id,
            UpdateJobInput {
                company_stability: Some(Some(1)),
                employment_stability: Some(Some(5)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap()
        .job;
        let second_after = get_job_by_id(&conn, &second.id).unwrap().unwrap();

        assert_eq!(
            (rescored.company_stability, rescored.employment_stability),
            (Some(1), Some(5))
        );
        assert_eq!(
            (
                second_after.company_stability,
                second_after.employment_stability
            ),
            (Some(1), Some(5))
        );
        assert_eq!(second_after.appeal, second_before.appeal);
        assert_eq!(
            second_after.application_ease,
            second_before.application_ease
        );
        assert_eq!(second_after.is_favorite, second_before.is_favorite);
        assert_eq!(second_after.status, second_before.status);
        assert_eq!(second_after.notes, second_before.notes);
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM job_events WHERE job_id IN (?1, ?2)",
                params![first.id, second.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            events_before
        );
        assert_eq!(rescored.appeal, Some(2));
        assert_eq!(rescored.application_ease, Some(5));
        assert!(rescored.is_favorite);
        assert_eq!(rescored.status, "wishlist");
        assert_eq!(rescored.notes.as_deref(), Some("recruiter call"));
    }

    /// Req 2.4, 2.5, 2.6: invalid payloads, alone or bundled with a valid change,
    /// fail with the range message and leave the job (incl. `updated_at`) intact.
    #[test]
    fn invalid_company_stability_rejects_whole_update_and_keeps_job() {
        let conn = test_connection();
        let job = company_score_job(&conn, "stability-invalid");
        update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                company_stability: Some(Some(3)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        set_updated_at(&conn, &job.id, "2020-01-01T00:00:00.000Z");
        let before = serde_json::to_value(get_job_by_id(&conn, &job.id).unwrap().unwrap()).unwrap();

        let bad_values = ["0", "6", "3.5", "3.0", r#""3""#, "true", "[]", "{}"];
        for bad in bad_values {
            for payload in [
                format!(r#"{{"companyStability":{bad}}}"#),
                format!(r#"{{"title":"Renamed","companyStability":{bad}}}"#),
            ] {
                let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
                let error = match serde_json::from_value::<UpdateJobInput>(value) {
                    Err(error) => error.to_string(),
                    Ok(input) => update_job(&conn, &job.id, input).unwrap_err().to_string(),
                };
                assert!(
                    error.contains(COMPANY_STABILITY_RANGE_MESSAGE),
                    "{payload}: {error}"
                );
                let after =
                    serde_json::to_value(get_job_by_id(&conn, &job.id).unwrap().unwrap()).unwrap();
                assert_eq!(after, before, "{payload}");
            }
        }
    }

    /// Req 2.10, 1.6, 3.7: unknown ids fail; new jobs from a URL or a watch save
    /// start unscored.
    #[test]
    fn company_stability_unknown_id_and_new_jobs_are_unscored() {
        let conn = test_connection();
        let error = update_job(
            &conn,
            "missing-job-id",
            UpdateJobInput {
                company_stability: Some(Some(3)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("Job not found"));

        let created = company_score_job(&conn, "stability-new");
        assert_eq!(created.company_stability, None);
        assert_eq!(company_score_of(&conn, &created.id), None);

        let company = find_or_create_company(&conn, "Watched Co", None).unwrap();
        let watch_id = insert_watch_pending_job(
            &conn,
            &company.id,
            "Watched Role",
            "https://example.com/jobs/watched-role",
        );
        conn.execute(
            "UPDATE jobs SET source = 'greenhouse', posting_state = 'active' WHERE id = ?1",
            params![watch_id],
        )
        .unwrap();
        let saved = save_open_watch_job(&conn, &watch_id).unwrap();
        assert_eq!(saved.company_stability, None);
        assert_eq!(company_score_of(&conn, &watch_id), None);
    }

    #[test]
    fn company_scores_are_read_from_company_and_cache_follows_lifecycle() {
        let conn = test_connection();
        let first = company_score_job(&conn, "company-owned-first");
        let second = company_score_job(&conn, "company-owned-second");
        update_job(
            &conn,
            &first.id,
            UpdateJobInput {
                company_stability: Some(Some(4)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();

        // The company is authoritative even if a legacy cache row is stale.
        conn.execute(
            "UPDATE jobs SET company_stability = 1 WHERE id = ?1",
            params![second.id],
        )
        .unwrap();
        assert_eq!(company_score_of(&conn, &second.id), Some(4));
        assert_eq!(
            conn.query_row(
                "SELECT company_stability FROM jobs WHERE id = ?1",
                params![second.id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .unwrap(),
            Some(1)
        );

        // Inserts and moves initialize only the moved/inserted row's cache.
        let inserted = company_score_job(&conn, "company-owned-inserted");
        assert_eq!(
            conn.query_row(
                "SELECT company_stability FROM jobs WHERE id = ?1",
                params![inserted.id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .unwrap(),
            Some(4)
        );
        let destination = company_score_job(&conn, "company-owned-destination");
        update_job(
            &conn,
            &destination.id,
            UpdateJobInput {
                company_name: Some("Destination Co".into()),
                company_stability: Some(Some(2)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        let events_before_move = conn
            .query_row(
                "SELECT COUNT(*) FROM job_events WHERE job_id = ?1",
                params![first.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        update_job(
            &conn,
            &first.id,
            UpdateJobInput {
                company_name: Some("Destination Co".into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(company_score_of(&conn, &first.id), Some(2));
        assert_eq!(company_score_of(&conn, &inserted.id), Some(4));
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM job_events WHERE job_id = ?1 AND type = 'company_changed'",
                params![first.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            1
        );
        assert_eq!(
            events_before_move + 1,
            conn.query_row(
                "SELECT COUNT(*) FROM job_events WHERE job_id = ?1",
                params![first.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        );
    }

    #[test]
    fn scored_empty_companies_are_retained_after_last_job_delete() {
        let conn = test_connection();
        let job = company_score_job(&conn, "scored-empty-company");
        let company_id = job.company_id.clone();
        update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                company_stability: Some(Some(5)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        delete_job(&conn, &job.id).unwrap();
        assert!(conn
            .query_row(
                "SELECT 1 FROM companies WHERE id = ?1",
                params![company_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .unwrap()
            .is_some());
    }

    // ---- Query-time filtering integration tests (task 8.3) ----
    //
    // These cover the query-time behavior of `list_jobs` on the watch path:
    // criteria changes re-filter without a re-sync (Req 8.4), the caller's
    // limit is applied *after* filtering (Req 8.3), and listing is purely
    // read-only — it never deletes or mutates stored rows (Req 18.1, 18.5).

    /// Set `updated_at` explicitly so tests can control ORDER BY / pre-filter
    /// ordering independently of insertion time.
    fn set_updated_at(conn: &Connection, job_id: &str, updated_at: &str) {
        conn.execute(
            "UPDATE jobs SET updated_at = ?1 WHERE id = ?2",
            params![updated_at, job_id],
        )
        .unwrap();
    }

    /// Build a title-include criteria in Word match mode (the default).
    fn title_include(terms: &[&str]) -> crate::filtering::model::FilterCriteria {
        let mut criteria = crate::filtering::model::FilterCriteria::match_all();
        criteria.title.include = terms.iter().map(|t| t.to_string()).collect();
        criteria
    }

    fn watch_inbox(conn: &Connection) -> Vec<JobListItem> {
        list_jobs(
            conn,
            JobFilters {
                new_from_watch: Some(true),
                ..JobFilters::default()
            },
        )
        .unwrap()
    }

    /// Req 8.4: changing criteria re-filters the *already-stored* watch rows on
    /// the very next listing, with no re-sync and no re-ingest. The stored rows
    /// are untouched between calls; only the returned Vec changes.
    #[test]
    fn criteria_change_refilters_without_resync() {
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Acme", None).unwrap();

        let se = insert_watch_pending_job(
            &conn,
            &company.id,
            "Software Engineer",
            "https://example.com/jobs/se",
        );
        let re = insert_watch_pending_job(
            &conn,
            &company.id,
            "Research Engineer",
            "https://example.com/jobs/re",
        );
        let pm = insert_watch_pending_job(
            &conn,
            &company.id,
            "Product Manager",
            "https://example.com/jobs/pm",
        );

        // No criteria (match-all) returns all three watch-pending rows.
        let all = watch_inbox(&conn);
        assert_eq!(all.len(), 3);

        // Tighten to "Software Engineer": only that subset survives on the next
        // listing — no re-sync was performed, the same stored rows are re-read.
        crate::filtering::resolver::set_global_criteria(
            &conn,
            &title_include(&["Software Engineer"]),
        )
        .unwrap();
        let filtered = watch_inbox(&conn);
        let ids: Vec<_> = filtered.iter().map(|i| i.job.id.as_str()).collect();
        assert_eq!(ids, vec![se.as_str()]);

        // Change criteria again to "Engineer" (Word match). The listing reflects
        // the new criteria on the next call — both engineer roles return, the PM
        // role does not — still without any re-sync.
        crate::filtering::resolver::set_global_criteria(&conn, &title_include(&["Engineer"]))
            .unwrap();
        let refiltered = watch_inbox(&conn);
        let mut ids: Vec<_> = refiltered.iter().map(|i| i.job.id.clone()).collect();
        ids.sort();
        let mut expected = vec![se.clone(), re.clone()];
        expected.sort();
        assert_eq!(ids, expected);
        assert!(!refiltered.iter().any(|i| i.job.id == pm));
    }

    /// Req 8.3: the caller's `limit` is applied *after* filtering. This is
    /// constructed adversarially: the non-matching jobs are made "newer"
    /// (later `updated_at`) so a naive pre-filter `LIMIT K` pushed into SQL
    /// would grab those newest rows first and then filter them all out,
    /// yielding fewer than K matches. Correct post-filter limiting still
    /// returns exactly K matching rows.
    #[test]
    fn limit_applies_after_filtering() {
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Acme", None).unwrap();

        // Three matching rows (older) ...
        let m1 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Software Engineer One",
            "https://example.com/jobs/m1",
        );
        let m2 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Software Engineer Two",
            "https://example.com/jobs/m2",
        );
        let m3 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Software Engineer Three",
            "https://example.com/jobs/m3",
        );
        // ... and three non-matching rows made strictly newer so a pre-filter
        // LIMIT would grab these first.
        let n1 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Product Manager One",
            "https://example.com/jobs/n1",
        );
        let n2 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Product Manager Two",
            "https://example.com/jobs/n2",
        );
        let n3 = insert_watch_pending_job(
            &conn,
            &company.id,
            "Product Manager Three",
            "https://example.com/jobs/n3",
        );

        // Matching rows are older; non-matching rows are newer (listing is
        // ORDER BY updated_at DESC, so newest come first).
        set_updated_at(&conn, &m1, "2024-01-01T00:00:00Z");
        set_updated_at(&conn, &m2, "2024-01-02T00:00:00Z");
        set_updated_at(&conn, &m3, "2024-01-03T00:00:00Z");
        set_updated_at(&conn, &n1, "2024-06-01T00:00:00Z");
        set_updated_at(&conn, &n2, "2024-06-02T00:00:00Z");
        set_updated_at(&conn, &n3, "2024-06-03T00:00:00Z");

        crate::filtering::resolver::set_global_criteria(
            &conn,
            &title_include(&["Software Engineer"]),
        )
        .unwrap();

        const K: usize = 3;
        let out = list_jobs(
            &conn,
            JobFilters {
                new_from_watch: Some(true),
                limit: Some(K),
                ..JobFilters::default()
            },
        )
        .unwrap();

        // Exactly K matching rows returned — not fewer. Every returned row is a
        // matching (Software Engineer) row, none of the newer PM rows leaked in.
        assert_eq!(out.len(), K);
        let matched: std::collections::HashSet<_> = out.iter().map(|i| i.job.id.clone()).collect();
        let expected: std::collections::HashSet<_> =
            [m1.clone(), m2.clone(), m3.clone()].into_iter().collect();
        assert_eq!(matched, expected);
    }

    /// Req 18.1, 18.5: listing with restrictive criteria that hides most watch
    /// rows is non-destructive. The stored row count is unchanged before and
    /// after listing — filtering only shaped the returned Vec, not the table.
    #[test]
    fn listing_with_restrictive_criteria_is_non_destructive() {
        let conn = test_connection();
        let company = find_or_create_company(&conn, "Acme", None).unwrap();

        insert_watch_pending_job(
            &conn,
            &company.id,
            "Software Engineer",
            "https://example.com/jobs/1",
        );
        insert_watch_pending_job(
            &conn,
            &company.id,
            "Research Engineer",
            "https://example.com/jobs/2",
        );
        insert_watch_pending_job(
            &conn,
            &company.id,
            "Product Manager",
            "https://example.com/jobs/3",
        );

        let count_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count_before, 3);

        // A restrictive title that matches nothing hides every watch row.
        crate::filtering::resolver::set_global_criteria(
            &conn,
            &title_include(&["Chief Executive Officer"]),
        )
        .unwrap();
        let out = watch_inbox(&conn);
        assert!(out.is_empty(), "restrictive criteria should hide all rows");

        // The stored jobs are untouched — nothing was deleted by listing.
        let count_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count_after, count_before);

        // Relaxing back to match-all shows all rows again, proving the data was
        // preserved rather than removed.
        crate::filtering::resolver::set_global_criteria(
            &conn,
            &crate::filtering::model::FilterCriteria::match_all(),
        )
        .unwrap();
        assert_eq!(watch_inbox(&conn).len(), 3);
    }

    // =====================================================================
    // Enhanced-filters property-based tests (proptest). Each property is
    // tagged with its design identifier. DB-backed properties build an
    // in-memory SQLite connection and run the real `list_jobs` so the
    // assertions exercise the actual `append_job_filters` SQL.
    // =====================================================================

    use proptest::prelude::*;

    /// All pipeline `Job_Status` members, used as the generation domain for
    /// DB-backed status properties.
    const PROP_STATUSES: [&str; 8] = [
        "wishlist",
        "applied",
        "interviewing",
        "offer",
        "rejected",
        "withdrawn",
        "closed",
        "archived",
    ];

    /// Build a fresh in-memory DB with a single company so property bodies can
    /// insert jobs and run `list_jobs` against real SQL.
    fn prop_conn() -> Connection {
        let conn = test_connection();
        conn.execute(
            "INSERT INTO companies (id, name, created_at, updated_at) \
             VALUES ('prop-co', 'Prop Co', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn
    }

    /// Insert a pipeline job with explicit status / location / date columns.
    /// `is_new_from_watch = 0` and a NULL `watch_disposition` keep the row in
    /// the default pipeline listing (so the enhanced filters are what decide
    /// inclusion). `applied_at`, `created_at` and `last_checked_at` are set
    /// individually so date-range properties can target each field.
    #[allow(clippy::too_many_arguments)]
    fn prop_insert_job(
        conn: &Connection,
        id: &str,
        status: &str,
        location: Option<&str>,
        applied_at: Option<&str>,
        created_at: &str,
        last_checked_at: Option<&str>,
    ) {
        let url = format!("https://example.test/prop/{id}");
        conn.execute(
            "INSERT INTO jobs (id, company_id, title, url, canonical_url, status, applied_at, \
                               posting_state, last_checked_at, source, location, \
                               is_new_from_watch, missing_from_sync_count, created_at, updated_at) \
             VALUES (?1, 'prop-co', ?1, ?2, ?2, ?3, ?4, 'active', ?5, 'manual', ?6, 0, 0, ?7, ?7)",
            params![
                id,
                url,
                status,
                applied_at,
                last_checked_at,
                location,
                created_at
            ],
        )
        .unwrap();
    }

    /// Collect the returned job ids as a sorted set for order-insensitive
    /// comparison.
    fn prop_result_ids(conn: &Connection, filters: JobFilters) -> Vec<String> {
        let mut ids = list_jobs(conn, filters)
            .unwrap()
            .into_iter()
            .map(|item| item.job.id)
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    /// Case-insensitive literal substring test mirroring SQLite `LIKE
    /// %needle%` with wildcards treated literally (the SQL escapes them).
    fn ci_contains(haystack: &str, needle: &str) -> bool {
        haystack.to_lowercase().contains(&needle.to_lowercase())
    }

    // --- Property 2: Mixed-validity status partition (pure) ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        // Feature: enhanced-filters, Property 2: Mixed-validity status partition
        // Validates: Requirements 1.8
        #[test]
        fn prop_mixed_validity_status_partition(
            // Mix valid members, duplicates, and arbitrary non-member tokens in
            // any order so the generator covers duplicate, non-member, and
            // mixed lists.
            tokens in prop::collection::vec(
                prop_oneof![
                    prop::sample::select(PROP_STATUSES.as_slice()).prop_map(|s| s.to_string()),
                    "[a-z]{1,6}",
                ],
                0..12,
            ),
        ) {
            let (valid, invalid) = partition_statuses(&tokens);

            // Every valid entry is a real Job_Status member.
            for v in &valid {
                prop_assert!(is_job_status(v), "valid entry {v} is not a member");
            }
            // Valid list has no duplicates.
            let mut seen = std::collections::HashSet::new();
            for v in &valid {
                prop_assert!(seen.insert(v.clone()), "valid list has duplicate {v}");
            }
            // Valid list equals the deduplicated members in first-seen order.
            let mut expected_valid = Vec::new();
            let mut expected_seen = std::collections::HashSet::new();
            let mut expected_invalid = Vec::new();
            for t in &tokens {
                if is_job_status(t) {
                    if expected_seen.insert(t.clone()) {
                        expected_valid.push(t.clone());
                    }
                } else {
                    expected_invalid.push(t.clone());
                }
            }
            prop_assert_eq!(&valid, &expected_valid, "valid partition/order mismatch");
            // Invalid list is exactly all non-members (order preserved).
            prop_assert_eq!(&invalid, &expected_invalid, "invalid partition mismatch");
            for iv in &invalid {
                prop_assert!(!is_job_status(iv), "invalid entry {iv} is actually a member");
            }
        }
    }

    // --- Property 1: Status-set membership filtering (DB-backed) ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        // Feature: enhanced-filters, Property 1: Status-set membership filtering
        // Validates: Requirements 1.2, 1.3, 1.4, 1.7
        #[test]
        fn prop_status_set_membership_filtering(
            // Each job gets a random status; `selected` is a random subset of
            // valid statuses (each flag picks that status into the set).
            job_statuses in prop::collection::vec(0usize..PROP_STATUSES.len(), 1..20),
            selected_flags in prop::collection::vec(any::<bool>(), PROP_STATUSES.len()),
        ) {
            let conn = prop_conn();
            for (index, status_idx) in job_statuses.iter().enumerate() {
                let id = format!("job-{index:03}");
                prop_insert_job(
                    &conn,
                    &id,
                    PROP_STATUSES[*status_idx],
                    None,
                    None,
                    "2026-01-01T00:00:00Z",
                    None,
                );
            }

            let selected: Vec<String> = PROP_STATUSES
                .iter()
                .zip(selected_flags.iter())
                .filter_map(|(s, keep)| keep.then(|| s.to_string()))
                .collect();

            // Expected: ids whose status is in the selected set.
            let selected_set: std::collections::HashSet<&str> =
                selected.iter().map(String::as_str).collect();
            let mut expected = job_statuses
                .iter()
                .enumerate()
                .filter(|(_, idx)| selected_set.contains(PROP_STATUSES[**idx]))
                .map(|(index, _)| format!("job-{index:03}"))
                .collect::<Vec<_>>();
            expected.sort();

            if selected.is_empty() {
                // Empty set => Some([]) imposes no status restriction: all jobs.
                let all = prop_result_ids(
                    &conn,
                    JobFilters {
                        statuses: Some(Vec::new()),
                        ..JobFilters::default()
                    },
                );
                let mut all_expected = job_statuses
                    .iter()
                    .enumerate()
                    .map(|(index, _)| format!("job-{index:03}"))
                    .collect::<Vec<_>>();
                all_expected.sort();
                prop_assert_eq!(all, all_expected.clone(), "empty Some set should not restrict");

                // None likewise imposes no restriction.
                let none = prop_result_ids(&conn, JobFilters::default());
                prop_assert_eq!(none, all_expected, "None statuses should not restrict");
            } else {
                let got = prop_result_ids(
                    &conn,
                    JobFilters {
                        statuses: Some(selected.clone()),
                        ..JobFilters::default()
                    },
                );
                prop_assert_eq!(got, expected, "status-set membership mismatch");
            }
        }
    }

    // --- Property 10: Order-independence (confluence) (DB-backed) ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        // Feature: enhanced-filters, Property 10: Order-independence (confluence)
        // Validates: Requirements 4.4
        #[test]
        fn prop_order_independence(
            job_statuses in prop::collection::vec(0usize..PROP_STATUSES.len(), 1..20),
            selected_flags in prop::collection::vec(any::<bool>(), PROP_STATUSES.len()),
            // A permutation seed used to reverse / rotate the selected set.
            rotate in 0usize..PROP_STATUSES.len(),
        ) {
            let conn = prop_conn();
            for (index, status_idx) in job_statuses.iter().enumerate() {
                let id = format!("job-{index:03}");
                prop_insert_job(
                    &conn,
                    &id,
                    PROP_STATUSES[*status_idx],
                    None,
                    None,
                    "2026-01-01T00:00:00Z",
                    None,
                );
            }

            let selected: Vec<String> = PROP_STATUSES
                .iter()
                .zip(selected_flags.iter())
                .filter_map(|(s, keep)| keep.then(|| s.to_string()))
                .collect();
            prop_assume!(!selected.is_empty());

            // Build a reordered-but-equal set: rotate then reverse.
            let mut reordered = selected.clone();
            if !reordered.is_empty() {
                let k = rotate % reordered.len();
                reordered.rotate_left(k);
                reordered.reverse();
            }

            let a = prop_result_ids(
                &conn,
                JobFilters {
                    statuses: Some(selected),
                    ..JobFilters::default()
                },
            );
            let b = prop_result_ids(
                &conn,
                JobFilters {
                    statuses: Some(reordered),
                    ..JobFilters::default()
                },
            );
            prop_assert_eq!(a, b, "reordering the status set changed the result");
        }
    }

    // --- Property 5: Date-range inclusivity with null exclusion (DB-backed) ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        // Feature: enhanced-filters, Property 5: Date-range inclusivity with null exclusion
        // Validates: Requirements 2.3, 2.4, 2.5, 2.6, 2.11, 2.12
        #[test]
        fn prop_date_range_inclusivity_with_null_exclusion(
            // Which field to range on.
            field_choice in 0usize..3,
            // A list of stored values: index into a fixed catalog of shapes
            // (bare date, full ISO, start-of-day, end-of-day, NULL) across a
            // few calendar days.
            value_choices in prop::collection::vec(0usize..DATE_VALUES.len(), 1..24),
            from_choice in prop::option::of(0usize..DATE_DAYS.len()),
            to_choice in prop::option::of(0usize..DATE_DAYS.len()),
        ) {
            // Ensure at least one active bound so the filter engages.
            prop_assume!(from_choice.is_some() || to_choice.is_some());

            let field = ["appliedAt", "postingDate", "lastCheckedAt"][field_choice];
            let conn = prop_conn();

            // Each stored value is a (literal, is_null) pair. We place the value
            // in the targeted field and keep the other two columns benign /
            // non-null so only the targeted field drives inclusion. `created_at`
            // cannot be null, so for the postingDate field a "NULL" shape is
            // represented by an out-of-range sentinel day instead.
            for (index, choice) in value_choices.iter().enumerate() {
                let id = format!("job-{index:03}");
                let (value, is_null) = DATE_VALUES[*choice];
                let base_created = "2000-01-01T00:00:00Z"; // far before any test day
                match field {
                    "appliedAt" => prop_insert_job(
                        &conn, &id, "wishlist", None,
                        if is_null { None } else { Some(value) },
                        base_created, Some("2000-01-01T00:00:00Z"),
                    ),
                    "lastCheckedAt" => prop_insert_job(
                        &conn, &id, "wishlist", None, Some("2000-01-01T00:00:00Z"),
                        base_created,
                        if is_null { None } else { Some(value) },
                    ),
                    // postingDate maps to created_at (NOT NULL); a null shape
                    // becomes a far-past day that no in-range query matches.
                    _ => {
                        let created = if is_null { "2000-01-01T00:00:00Z" } else { value };
                        prop_insert_job(
                            &conn, &id, "wishlist", None, Some("2000-01-01T00:00:00Z"),
                            created, Some("2000-01-01T00:00:00Z"),
                        );
                    }
                }
            }

            let from = from_choice.map(|c| DATE_DAYS[c]);
            let to = to_choice.map(|c| DATE_DAYS[c]);
            // Skip inverted ranges (handled by validation, not this predicate).
            if let (Some(f), Some(t)) = (from, to) {
                prop_assume!(f <= t);
            }

            let from_boundary = from.map(date_from_boundary);
            let to_boundary = to.map(date_to_boundary);

            let got = prop_result_ids(
                &conn,
                JobFilters {
                    date_field: Some(field.to_string()),
                    date_from_boundary: from_boundary.clone(),
                    date_to_boundary: to_boundary.clone(),
                    ..JobFilters::default()
                },
            );

            // Expected: field non-null and within [from_boundary, to_boundary].
            let mut expected = Vec::new();
            for (index, choice) in value_choices.iter().enumerate() {
                let (value, is_null) = DATE_VALUES[*choice];
                // Effective stored value for the targeted field.
                let stored: Option<&str> = match field {
                    "postingDate" => {
                        if is_null { Some("2000-01-01T00:00:00Z") } else { Some(value) }
                    }
                    _ => if is_null { None } else { Some(value) },
                };
                let Some(stored) = stored else { continue };
                let after_from = from_boundary
                    .as_deref()
                    .map(|b| stored >= b)
                    .unwrap_or(true);
                let before_to = to_boundary
                    .as_deref()
                    .map(|b| stored <= b)
                    .unwrap_or(true);
                if after_from && before_to {
                    expected.push(format!("job-{index:03}"));
                }
            }
            expected.sort();
            prop_assert_eq!(got, expected, "date-range membership mismatch for field {}", field);
        }
    }

    /// Calendar days used as range bounds for the date property.
    const DATE_DAYS: [&str; 4] = ["2026-08-22", "2026-08-23", "2026-08-24", "2026-08-25"];

    /// Catalog of stored date-value shapes: `(literal, is_null)`. Covers bare
    /// dates, full ISO timestamps, start-of-day, end-of-day, and NULL across
    /// the test days.
    const DATE_VALUES: [(&str, bool); 10] = [
        ("2026-08-23", false),                    // bare date
        ("2026-08-23T00:00:00", false),           // start of day
        ("2026-08-23T12:30:00", false),           // midday full ISO
        ("2026-08-23T23:59:59.999999999", false), // end of day
        ("2026-08-22T23:59:59", false),           // just before day 23
        ("2026-08-24T00:00:00", false),           // just after day 23
        ("2026-08-25T08:00:00Z", false),          // later day with Z suffix
        ("2026-08-22", false),                    // bare date, earlier day
        ("", true),                               // NULL field
        ("2026-08-24", false),                    // bare date, later day
    ];

    // --- Property 7: Location-text substring match (DB-backed) ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        // Feature: enhanced-filters, Property 7: Location-text substring match
        // Validates: Requirements 3.3, 3.4, 3.9
        #[test]
        fn prop_location_text_substring_match(
            locations in prop::collection::vec(
                prop::option::of(location_sample()),
                1..20,
            ),
            // Query text may include LIKE wildcards and mixed case; empty /
            // whitespace variants exercise the no-restriction branch.
            query in prop_oneof![
                Just(String::new()),
                Just("   ".to_string()),
                "[A-Za-z%_ ]{0,8}",
            ],
        ) {
            let conn = prop_conn();
            for (index, loc) in locations.iter().enumerate() {
                let id = format!("job-{index:03}");
                prop_insert_job(
                    &conn, &id, "wishlist", loc.as_deref(), None,
                    "2026-01-01T00:00:00Z", None,
                );
            }

            let got = prop_result_ids(
                &conn,
                JobFilters {
                    location: Some(query.clone()),
                    ..JobFilters::default()
                },
            );

            let trimmed = query.trim();
            let mut expected = Vec::new();
            for (index, loc) in locations.iter().enumerate() {
                let keep = if trimmed.is_empty() {
                    true // no restriction
                } else {
                    match loc {
                        Some(l) => ci_contains(l, trimmed),
                        None => false, // null location excluded when text active
                    }
                };
                if keep {
                    expected.push(format!("job-{index:03}"));
                }
            }
            expected.sort();
            prop_assert_eq!(got, expected, "location-text match mismatch for query {:?}", query);
        }
    }

    /// A small catalog of location strings including wildcards, mixed case, and
    /// remote indicator terms, plus plain onsite strings.
    fn location_sample() -> impl Strategy<Value = String> {
        prop::sample::select(vec![
            "Remote".to_string(),
            "REMOTE - US".to_string(),
            "Greater Remoteville".to_string(),
            "Anywhere, USA".to_string(),
            "WFH".to_string(),
            "Work From Home".to_string(),
            "New York, NY".to_string(),
            "San Francisco".to_string(),
            "100% remote".to_string(),
            "under_score city".to_string(),
            "Berlin".to_string(),
            "london".to_string(),
        ])
    }

    // --- Property 8: Remote-mode predicate (DB-backed) ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        // Feature: enhanced-filters, Property 8: Remote-mode predicate
        // Validates: Requirements 3.5, 3.6, 3.7, 3.9
        #[test]
        fn prop_remote_mode_predicate(
            locations in prop::collection::vec(
                prop::option::of(location_sample()),
                1..20,
            ),
            mode_choice in 0usize..3,
        ) {
            let conn = prop_conn();
            for (index, loc) in locations.iter().enumerate() {
                let id = format!("job-{index:03}");
                prop_insert_job(
                    &conn, &id, "wishlist", loc.as_deref(), None,
                    "2026-01-01T00:00:00Z", None,
                );
            }

            let mode = ["any", "remoteOnly", "onsiteOnly"][mode_choice];
            let got = prop_result_ids(
                &conn,
                JobFilters {
                    remote_mode: Some(mode.to_string()),
                    ..JobFilters::default()
                },
            );

            let terms = ["remote", "anywhere", "work from home", "wfh"];
            let mut expected = Vec::new();
            for (index, loc) in locations.iter().enumerate() {
                let keep = match mode {
                    "any" => true,
                    "remoteOnly" => loc
                        .as_deref()
                        .map(|l| terms.iter().any(|t| ci_contains(l, t)))
                        .unwrap_or(false),
                    "onsiteOnly" => loc
                        .as_deref()
                        .map(|l| terms.iter().all(|t| !ci_contains(l, t)))
                        .unwrap_or(false),
                    _ => unreachable!(),
                };
                if keep {
                    expected.push(format!("job-{index:03}"));
                }
            }
            expected.sort();
            prop_assert_eq!(got, expected, "remote-mode predicate mismatch for mode {}", mode);
        }
    }

    // --- Property 9: Conjunctive composition (DB-backed) ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        // Feature: enhanced-filters, Property 9: Conjunctive composition
        // Validates: Requirements 3.8, 4.1, 4.2, 4.3
        #[test]
        fn prop_conjunctive_composition(
            job_statuses in prop::collection::vec(0usize..PROP_STATUSES.len(), 1..20),
            locations in prop::collection::vec(prop::option::of(location_sample()), 1..20),
            applied_choices in prop::collection::vec(0usize..DATE_VALUES.len(), 1..20),
            // Which filters are active.
            use_status in any::<bool>(),
            use_location in any::<bool>(),
            use_remote in any::<bool>(),
            use_date in any::<bool>(),
            // Filter inputs.
            selected_flags in prop::collection::vec(any::<bool>(), PROP_STATUSES.len()),
            loc_query in "[A-Za-z ]{0,6}",
            mode_choice in 0usize..3,
            from_choice in prop::option::of(0usize..DATE_DAYS.len()),
            to_choice in prop::option::of(0usize..DATE_DAYS.len()),
        ) {
            // Align the three per-job vectors to the shortest length.
            let n = job_statuses
                .len()
                .min(locations.len())
                .min(applied_choices.len());
            prop_assume!(n > 0);

            let conn = prop_conn();
            for index in 0..n {
                let id = format!("job-{index:03}");
                let (value, is_null) = DATE_VALUES[applied_choices[index]];
                prop_insert_job(
                    &conn,
                    &id,
                    PROP_STATUSES[job_statuses[index]],
                    locations[index].as_deref(),
                    if is_null { None } else { Some(value) },
                    "2000-01-01T00:00:00Z",
                    None,
                );
            }

            // Build each single-filter JobFilters (only the chosen dimension).
            let selected: Vec<String> = PROP_STATUSES
                .iter()
                .zip(selected_flags.iter())
                .filter_map(|(s, keep)| keep.then(|| s.to_string()))
                .collect();

            let status_filter = JobFilters {
                statuses: Some(selected.clone()),
                ..JobFilters::default()
            };
            let location_filter = JobFilters {
                location: Some(loc_query.clone()),
                ..JobFilters::default()
            };
            let mode = ["any", "remoteOnly", "onsiteOnly"][mode_choice];
            let remote_filter = JobFilters {
                remote_mode: Some(mode.to_string()),
                ..JobFilters::default()
            };
            let from = from_choice.map(|c| DATE_DAYS[c]);
            let to = to_choice.map(|c| DATE_DAYS[c]);
            if let (Some(f), Some(t)) = (from, to) {
                prop_assume!(f <= t);
            }
            let date_active = use_date && (from.is_some() || to.is_some());
            let date_filter = JobFilters {
                date_field: Some("appliedAt".to_string()),
                date_from_boundary: from.map(date_from_boundary),
                date_to_boundary: to.map(date_to_boundary),
                ..JobFilters::default()
            };

            // Combined filter with the active dimensions set together.
            let mut combined = JobFilters::default();
            if use_status {
                combined.statuses = Some(selected.clone());
            }
            if use_location {
                combined.location = Some(loc_query.clone());
            }
            if use_remote {
                combined.remote_mode = Some(mode.to_string());
            }
            if date_active {
                combined.date_field = Some("appliedAt".to_string());
                combined.date_from_boundary = from.map(date_from_boundary);
                combined.date_to_boundary = to.map(date_to_boundary);
            }

            let combined_ids = prop_result_ids(&conn, combined);

            // Expected: intersection of each active single-filter result set.
            // Start from the universe (no restriction) and intersect.
            let mut expected: std::collections::BTreeSet<String> =
                prop_result_ids(&conn, JobFilters::default())
                    .into_iter()
                    .collect();
            let mut intersect_with = |f: JobFilters| {
                let set: std::collections::BTreeSet<String> =
                    prop_result_ids(&conn, f).into_iter().collect();
                expected = expected.intersection(&set).cloned().collect();
            };
            if use_status {
                intersect_with(status_filter);
            }
            if use_location {
                intersect_with(location_filter);
            }
            if use_remote {
                intersect_with(remote_filter);
            }
            if date_active {
                intersect_with(date_filter);
            }

            let expected_vec: Vec<String> = expected.into_iter().collect();
            prop_assert_eq!(combined_ids, expected_vec, "conjunction != intersection of parts");
        }
    }

    // --- Property 12: CLI / IPC parity (DB-backed) ---

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        // Feature: enhanced-filters, Property 12: CLI / IPC parity
        // Validates: Requirements 6.1, 6.2, 6.3, 6.5
        #[test]
        fn prop_cli_ipc_parity(
            job_statuses in prop::collection::vec(0usize..PROP_STATUSES.len(), 1..20),
            locations in prop::collection::vec(prop::option::of(location_sample()), 1..20),
            selected_flags in prop::collection::vec(any::<bool>(), PROP_STATUSES.len()),
            loc_query in "[A-Za-z ]{0,6}",
            mode_choice in 0usize..3,
            field_choice in 0usize..3,
            from_choice in prop::option::of(0usize..DATE_DAYS.len()),
            to_choice in prop::option::of(0usize..DATE_DAYS.len()),
        ) {
            let n = job_statuses.len().min(locations.len());
            prop_assume!(n > 0);

            let conn = prop_conn();
            for index in 0..n {
                let id = format!("job-{index:03}");
                prop_insert_job(
                    &conn,
                    &id,
                    PROP_STATUSES[job_statuses[index]],
                    locations[index].as_deref(),
                    Some("2026-08-23T12:00:00"),
                    "2026-08-23T12:00:00Z",
                    Some("2026-08-23T12:00:00"),
                );
            }

            let selected: Vec<String> = PROP_STATUSES
                .iter()
                .zip(selected_flags.iter())
                .filter_map(|(s, keep)| keep.then(|| s.to_string()))
                .collect();
            let mode = ["any", "remoteOnly", "onsiteOnly"][mode_choice];
            let field = ["appliedAt", "postingDate", "lastCheckedAt"][field_choice];
            let from = from_choice.map(|c| DATE_DAYS[c]);
            let to = to_choice.map(|c| DATE_DAYS[c]);
            if let (Some(f), Some(t)) = (from, to) {
                prop_assume!(f <= t);
            }

            // Shared field values both construction paths agree on.
            let statuses_opt = (!selected.is_empty()).then(|| selected.clone());
            let date_field_opt = (from.is_some() || to.is_some()).then(|| field.to_string());
            let from_boundary = date_field_opt
                .as_ref()
                .and_then(|_| from.map(date_from_boundary));
            let to_boundary = date_field_opt
                .as_ref()
                .and_then(|_| to.map(date_to_boundary));

            // "IPC path": build JobFilters as the From<ListJobsArgs> impl does —
            // partition the (already-valid) status set, compute boundaries.
            let ipc_statuses = statuses_opt.as_ref().map(|requested| {
                let (valid, _invalid) = partition_statuses(requested);
                valid
            });
            let ipc_filters = JobFilters {
                statuses: ipc_statuses,
                location: Some(loc_query.clone()),
                remote_mode: Some(mode.to_string()),
                date_field: date_field_opt.clone(),
                date_from_boundary: from_boundary.clone(),
                date_to_boundary: to_boundary.clone(),
                ..JobFilters::default()
            };

            // "CLI path": the handler maps the same validated flags onto the
            // same JobFilters fields (single/multi --status both map to
            // `statuses`; boundaries computed the same way).
            let cli_filters = JobFilters {
                statuses: statuses_opt.clone(),
                location: Some(loc_query.clone()),
                remote_mode: Some(mode.to_string()),
                date_field: date_field_opt.clone(),
                date_from_boundary: from_boundary,
                date_to_boundary: to_boundary,
                ..JobFilters::default()
            };

            let ipc_ids = prop_result_ids(&conn, ipc_filters);
            let cli_ids = prop_result_ids(&conn, cli_filters);
            prop_assert_eq!(ipc_ids, cli_ids, "CLI and IPC paths returned different rows");
        }
    }

    // --- company-stability-score Properties 10 + 11: sort order and keyset paging ---

    /// Scramble an index into an id prefix so `j.id` order differs from
    /// insertion order; the `-{index}` suffix keeps ids unique.
    fn stability_prop_id(seed: u64, index: usize) -> String {
        let mut x = seed ^ (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 31;
        format!("j{x:016x}-{index:03}")
    }

    /// Insert all jobs with direct SQL in one transaction (fast for 500 rows).
    /// Each generated row gets its own company so the generated score values
    /// model company-owned stability rather than conflicting per-job caches.
    fn stability_prop_insert(conn: &Connection, jobs: &[(String, Option<i64>)]) {
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut company_stmt = tx
                .prepare(
                    "INSERT INTO companies (id, name, created_at, updated_at, company_stability)
                     VALUES (?1, ?2, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', ?3)",
                )
                .unwrap();
            let mut job_stmt = tx
                .prepare(
                    "INSERT INTO jobs (id, company_id, title, url, canonical_url, status, \
                                       posting_state, source, is_new_from_watch, \
                                       missing_from_sync_count, company_stability, \
                                       created_at, updated_at) \
                     VALUES (?1, ?2, ?1, ?3, ?3, 'wishlist', 'active', 'manual', 0, 0, ?4, \
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                )
                .unwrap();
            for (index, (id, stability)) in jobs.iter().enumerate() {
                let company_id = format!("prop-co-{index}");
                let url = format!("https://example.test/stability/{id}");
                company_stmt
                    .execute(params![company_id, format!("Prop Co {index}"), stability])
                    .unwrap();
                job_stmt
                    .execute(params![id, company_id, url, stability])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    /// Job counts skewed small, with occasional large values up to 500.
    fn stability_job_count() -> impl Strategy<Value = usize> {
        prop_oneof![8 => 0usize..=40, 1 => 0usize..=500]
    }

    /// Stability values with many collisions: null or 1–5.
    fn stability_value() -> impl Strategy<Value = Option<i64>> {
        prop_oneof![1 => Just(None), 3 => (1i64..=5).prop_map(Some)]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        // Feature: company-stability-score, Property 10: Stability sort matches the reference order
        // Feature: company-stability-score, Property 11: Keyset paging is lossless and counts are stable
        // Validates: Requirements 6.3, 6.4, 6.5, 6.6, 6.10, 6.11, 6.12, 7.13
        #[test]
        fn prop_stability_sort_and_lossless_keyset_paging(
            count in stability_job_count(),
            values in prop::collection::vec(stability_value(), 500),
            id_seed in any::<u64>(),
            descending in any::<bool>(),
            page_size in prop_oneof![1usize..=10, 1usize..=100],
            minimum in prop::option::of(1i64..=5),
        ) {
            let conn = prop_conn();
            let jobs: Vec<(String, Option<i64>)> = (0..count)
                .map(|index| (stability_prop_id(id_seed, index), values[index]))
                .collect();
            stability_prop_insert(&conn, &jobs);

            // Reference: filter by the minimum (unscored excluded when set),
            // then sort on (isUnscored, desc ? -cs : cs, id) ascending.
            let mut expected: Vec<(String, Option<i64>)> = jobs
                .iter()
                .filter(|(_, cs)| minimum.map_or(true, |n| cs.is_some_and(|v| v >= n)))
                .cloned()
                .collect();
            expected.sort_by(|(a_id, a_cs), (b_id, b_cs)| {
                let key = |cs: &Option<i64>| {
                    let score = cs.unwrap_or(0);
                    (cs.is_none(), if descending { -score } else { score })
                };
                key(a_cs).cmp(&key(b_cs)).then_with(|| a_id.cmp(b_id))
            });

            let sort_spec = JobListSort {
                field: JobListSortField::CompanyStability,
                direction: if descending {
                    JobListSortDirection::Descending
                } else {
                    JobListSortDirection::Ascending
                },
            };
            let filters = JobFilters {
                min_company_stability: minimum,
                ..JobFilters::default()
            };

            let mut got: Vec<(String, Option<i64>)> = Vec::new();
            let mut cursor = None;
            let mut pages = 0usize;
            loop {
                let page = list_jobs_page_sized(
                    &conn,
                    filters.clone(),
                    JobSort::NewestPosting,
                    Some(sort_spec),
                    cursor,
                    page_size,
                )
                .unwrap();
                pages += 1;
                prop_assert_eq!(
                    page.total_count,
                    expected.len() as i64,
                    "total_count on page {} differs from the unpaged filtered length",
                    pages
                );
                prop_assert!(page.jobs.len() <= page_size, "page exceeded page size");
                got.extend(
                    page.jobs
                        .into_iter()
                        .map(|item| (item.job.id, item.job.company_stability)),
                );
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
                prop_assert!(pages <= expected.len() + 1, "paging did not terminate");
            }

            let mut seen = std::collections::HashSet::new();
            for (id, _) in &got {
                prop_assert!(seen.insert(id.clone()), "job {} repeated across pages", id);
            }
            prop_assert_eq!(got, expected, "paged order differs from the reference order");
        }
    }

    // --- company-stability-score Property 12: minimum filter is a pure restriction ---

    /// One generated job for Property 12: status, title word, appeal,
    /// favorite flag, and Company_Stability.
    #[derive(Clone, Debug)]
    struct MinFilterJob {
        status: &'static str,
        title_word: &'static str,
        appeal: Option<i64>,
        is_favorite: bool,
        stability: Option<i64>,
    }

    const MIN_FILTER_STATUSES: [&str; 6] = [
        "wishlist",
        "applied",
        "interviewing",
        "rejected",
        "archived",
        "closed",
    ];
    const MIN_FILTER_TITLE_WORDS: [&str; 3] = ["Engineer", "Designer", "Manager"];

    fn min_filter_job() -> impl Strategy<Value = MinFilterJob> {
        (
            prop::sample::select(&MIN_FILTER_STATUSES[..]),
            prop::sample::select(&MIN_FILTER_TITLE_WORDS[..]),
            stability_value(),
            any::<bool>(),
            stability_value(),
        )
            .prop_map(|(status, title_word, appeal, is_favorite, stability)| {
                MinFilterJob {
                    status,
                    title_word,
                    appeal,
                    is_favorite,
                    stability,
                }
            })
    }

    /// Sibling of `stability_prop_insert` with a richer column mix. Each row gets
    /// a distinct `created_at`/`updated_at` (scrambled relative to id order) so
    /// `list_jobs` (ORDER BY updated_at DESC) and the posting-date sort are total.
    fn min_filter_insert(conn: &Connection, jobs: &[(String, MinFilterJob)]) {
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut company_stmt = tx
                .prepare(
                    "INSERT INTO companies (id, name, created_at, updated_at, company_stability)
                     VALUES (?1, ?2, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', ?3)",
                )
                .unwrap();
            let mut stmt = tx
                .prepare(
                    "INSERT INTO jobs (id, company_id, title, url, canonical_url, status, \
                                       posting_state, source, is_new_from_watch, \
                                       missing_from_sync_count, is_favorite, appeal, \
                                       company_stability, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?4, ?5, 'active', 'manual', 0, 0, ?6, ?7, \
                             ?8, ?9, ?9)",
                )
                .unwrap();
            let count = jobs.len().max(1);
            for (index, (id, job)) in jobs.iter().enumerate() {
                let company_id = format!("min-filter-co-{index}");
                let url = format!("https://example.test/min-filter/{id}");
                let title = format!("{} {index}", job.title_word);
                // Scrambled minute breaks the link to insertion order; the
                // seconds field (index < 60) keeps every timestamp unique.
                let minute = (index * 37) % count % 60;
                let stamp = format!("2026-01-01T00:{minute:02}:{:02}Z", index % 60);
                company_stmt
                    .execute(params![
                        company_id,
                        format!("Min Filter Co {index}"),
                        job.stability
                    ])
                    .unwrap();
                stmt.execute(params![
                    id,
                    company_id,
                    title,
                    url,
                    job.status,
                    job.is_favorite as i64,
                    job.appeal,
                    job.stability,
                    stamp
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    /// Collect every page of `list_jobs_page_sized` as `(id, company_stability)`.
    fn min_filter_all_pages(
        conn: &Connection,
        filters: &JobFilters,
        sort_spec: JobListSort,
        page_size: usize,
    ) -> Vec<(String, Option<i64>)> {
        let mut got = Vec::new();
        let mut cursor = None;
        for _ in 0..=200 {
            let page = list_jobs_page_sized(
                conn,
                filters.clone(),
                JobSort::NewestPosting,
                Some(sort_spec),
                cursor,
                page_size,
            )
            .unwrap();
            got.extend(
                page.jobs
                    .into_iter()
                    .map(|item| (item.job.id, item.job.company_stability)),
            );
            cursor = page.next_cursor;
            if cursor.is_none() {
                return got;
            }
        }
        panic!("paging did not terminate");
    }

    fn min_filter_list(conn: &Connection, filters: &JobFilters) -> Vec<(String, Option<i64>)> {
        list_jobs(conn, filters.clone())
            .unwrap()
            .into_iter()
            .map(|item| (item.job.id, item.job.company_stability))
            .collect()
    }

    fn min_filter_restrict(rows: &[(String, Option<i64>)], n: i64) -> Vec<(String, Option<i64>)> {
        rows.iter()
            .filter(|(_, cs)| cs.is_some_and(|v| v >= n))
            .cloned()
            .collect()
    }

    fn is_subset(small: &[(String, Option<i64>)], large: &[(String, Option<i64>)]) -> bool {
        let large: std::collections::HashSet<&String> = large.iter().map(|(id, _)| id).collect();
        small.iter().all(|(id, _)| large.contains(id))
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        // Feature: company-stability-score, Property 12: Minimum filter is a pure restriction
        // Validates: Requirements 6.14, 7.2, 7.3, 7.4, 7.10, 7.11, 7.12, 8.1, 8.5
        #[test]
        fn prop_min_stability_filter_is_pure_restriction(
            jobs in prop::collection::vec(min_filter_job(), 0..=60),
            id_seed in any::<u64>(),
            status in prop::option::of(prop::sample::select(&MIN_FILTER_STATUSES[..])),
            statuses in prop::option::of(
                prop::sample::subsequence(MIN_FILTER_STATUSES.to_vec(), 0..=4)
            ),
            search in prop::option::of(prop::sample::select(&MIN_FILTER_TITLE_WORDS[..])),
            favorites_only in any::<bool>(),
            archived in prop::option::of(any::<bool>()),
            field in prop::sample::select(vec![
                JobListSortField::PostingDate,
                JobListSortField::CompanyStability,
                JobListSortField::Appeal,
                JobListSortField::CompanyName,
            ]),
            descending in any::<bool>(),
            page_size in 1usize..=7,
            n in 1i64..=5,
        ) {
            let conn = prop_conn();
            let rows: Vec<(String, MinFilterJob)> = jobs
                .into_iter()
                .enumerate()
                .map(|(index, job)| (stability_prop_id(id_seed, index), job))
                .collect();
            min_filter_insert(&conn, &rows);

            let base = JobFilters {
                status: status.map(str::to_string),
                statuses: statuses.map(|set| set.into_iter().map(str::to_string).collect()),
                search: search.map(str::to_string),
                is_favorite: favorites_only.then_some(true),
                is_archived: archived,
                ..JobFilters::default()
            };
            let with_min = |m: i64| JobFilters {
                min_company_stability: Some(m),
                ..base.clone()
            };
            let sort_spec = JobListSort {
                field,
                direction: if descending {
                    JobListSortDirection::Descending
                } else {
                    JobListSortDirection::Ascending
                },
            };

            // list_jobs_page (all pages).
            let unfiltered_pages = min_filter_all_pages(&conn, &base, sort_spec, page_size);
            let filtered_pages = min_filter_all_pages(&conn, &with_min(n), sort_spec, page_size);
            prop_assert_eq!(
                &filtered_pages,
                &min_filter_restrict(&unfiltered_pages, n),
                "list_jobs_page with min {} is not the restricted unfiltered result", n
            );

            // list_jobs (the `jt list` path).
            let unfiltered_list = min_filter_list(&conn, &base);
            let filtered_list = min_filter_list(&conn, &with_min(n));
            prop_assert_eq!(
                &filtered_list,
                &min_filter_restrict(&unfiltered_list, n),
                "list_jobs with min {} is not the restricted unfiltered result", n
            );

            // Monotone in the threshold: result(n) ⊆ result(m) for every m ≤ n.
            for m in 1..=n {
                let pages_m = min_filter_all_pages(&conn, &with_min(m), sort_spec, page_size);
                prop_assert!(
                    is_subset(&filtered_pages, &pages_m),
                    "list_jobs_page result for {} is not a subset of the result for {}", n, m
                );
                let list_m = min_filter_list(&conn, &with_min(m));
                prop_assert!(
                    is_subset(&filtered_list, &list_m),
                    "list_jobs result for {} is not a subset of the result for {}", n, m
                );
            }
        }
    }
}

#[cfg(test)]
mod task_24_tests {
    use super::*;
    use crate::company_scores::{
        read_company_scores, write_company_scores, OptionalField, ScoreSource, ScoreWriteInput,
    };
    use crate::db::migrate::migrate;
    use proptest::prelude::*;
    use rusqlite::{params, Connection};
    use std::collections::HashSet;

    fn connection() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn
    }

    fn create_role(conn: &Connection, slug: &str, company: &str) -> Job {
        create_job_from_url(
            conn,
            &format!("https://example.com/task-24/{slug}"),
            "Task 2.4 role",
            Some(company),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap()
        .0
    }

    fn score_company(
        conn: &Connection,
        company_id: &str,
        company: Option<i64>,
        employment: Option<i64>,
    ) {
        write_company_scores(
            conn,
            company_id,
            &ScoreWriteInput {
                company_stability: OptionalField::present(company),
                employment_stability: OptionalField::present(employment),
                source: ScoreSource::Manual,
                ..Default::default()
            },
        )
        .unwrap();
    }

    fn cache_rows(conn: &Connection) -> Vec<(String, String, Option<i64>, Option<i64>)> {
        let mut stmt = conn
            .prepare(
                "SELECT j.id, j.company_id, j.company_stability, c.company_stability
             FROM jobs j JOIN companies c ON c.id = j.company_id ORDER BY j.id",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    }

    fn assert_cache_invariant(conn: &Connection) {
        for (job_id, company_id, cache, company_score) in cache_rows(conn) {
            assert_eq!(
                cache, company_score,
                "cache mismatch for job {job_id} at {company_id}"
            );
        }
    }

    fn unrelated_job_snapshot(
        conn: &Connection,
    ) -> Vec<(
        String,
        String,
        String,
        Option<String>,
        Option<i64>,
        Option<i64>,
        i64,
    )> {
        let mut stmt = conn
            .prepare(
                "SELECT id, company_id, updated_at, notes, appeal, application_ease, is_favorite
             FROM jobs ORDER BY id",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    }

    // Feature: company-employment-stability, Property 4: Company stability cache fan-out is exact
    // Validates: Requirements 2.1, 2.2, 2.3, 2.4, 2.5, 2.6, 2.8, 2.9, 3.16, 3.17
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn prop_cache_fan_out_survives_generated_lifecycle_operations(operations in prop::collection::vec(0u8..5, 1..=20)) {
            let conn = connection();
            let first = create_role(&conn, "fanout-first", "Acme");
            let second = create_role(&conn, "fanout-second", "Acme");
            let other = create_role(&conn, "fanout-other", "Beta");
            score_company(&conn, &first.company_id, Some(3), Some(2));
            score_company(&conn, &other.company_id, Some(5), Some(4));
            assert_cache_invariant(&conn);

            for (step, operation) in operations.into_iter().enumerate() {
                match operation {
                    0 => {
                        let before = unrelated_job_snapshot(&conn);
                        score_company(&conn, &first.company_id, Some((step as i64 % 5) + 1), None);
                        assert_eq!(unrelated_job_snapshot(&conn), before);
                    }
                    1 => {
                        let before = unrelated_job_snapshot(&conn);
                        score_company(&conn, &other.company_id, None, Some((step as i64 % 5) + 1));
                        assert_eq!(unrelated_job_snapshot(&conn), before);
                    }
                    2 => {
                        let _ = create_role(&conn, &format!("fanout-new-{step}"), "Acme");
                    }
                    3 => {
                        if get_job_by_id(&conn, &first.id).unwrap().is_some() {
                            update_job(&conn, &first.id, UpdateJobInput {
                                company_name: Some("Beta".into()),
                                ..Default::default()
                            }).unwrap();
                        }
                    }
                    4 => {
                        if get_job_by_id(&conn, &second.id).unwrap().is_some() {
                            update_job(&conn, &second.id, UpdateJobInput {
                                notes: Some(Some(format!("step {step}"))),
                                ..Default::default()
                            }).unwrap();
                        }
                    }
                    _ => unreachable!(),
                }
                assert_cache_invariant(&conn);
            }
        }
    }

    // Feature: company-employment-stability, Property 5: Score and job transactions are atomic
    // Validates: Requirements 2.7, 5.4, 5.5, 5.6, 5.7, 5.9, 5.10, 5.11, 5.12, 5.13, 6.21, 6.22
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn prop_combined_move_and_score_failures_leave_the_database_unchanged(mode in 0u8..4) {
            let conn = connection();
            let job = create_role(&conn, "atomic-job", "Acme");
            update_job(&conn, &job.id, UpdateJobInput {
                company_stability: Some(Some(3)),
                employment_stability: Some(Some(3)),
                ..Default::default()
            }).unwrap();
            if mode == 2 {
                let destination = find_or_create_company(&conn, "Existing destination", None).unwrap();
                score_company(&conn, &destination.id, Some(2), Some(2));
            }
            let before_job = serde_json::to_value(get_job_by_id(&conn, &job.id).unwrap()).unwrap();
            let before_companies: Vec<(String, Option<i64>, Option<i64>)> = conn.prepare(
                "SELECT id, company_stability, employment_stability FROM companies ORDER BY id"
            ).unwrap().query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap().collect::<Result<Vec<_>, _>>().unwrap();

            let result = match mode {
                0 => update_job(&conn, &job.id, UpdateJobInput {
                    company_name: Some("Created only if broken".into()),
                    company_stability: Some(Some(6)),
                    ..Default::default()
                }),
                1 => update_job(&conn, &job.id, UpdateJobInput {
                    company_name: Some("Created then rolled back".into()),
                    company_stability: Some(Some(5)),
                    salary_min: Some(Some(-1)),
                    ..Default::default()
                }),
                2 => {
                    let destination: (String, String) = conn.query_row(
                        "SELECT id, name FROM companies WHERE name = 'Existing destination'", [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    ).unwrap();
                    update_job(&conn, &job.id, UpdateJobInput {
                        company_name: Some(destination.1),
                        company_stability: Some(Some(5)),
                        salary_min: Some(Some(-1)),
                        ..Default::default()
                    })
                }
                3 => update_job(&conn, "missing-job", UpdateJobInput {
                    company_name: Some("Missing job destination".into()),
                    company_stability: Some(Some(5)),
                    ..Default::default()
                }),
                _ => unreachable!(),
            };
            prop_assert!(result.is_err());
            prop_assert_eq!(serde_json::to_value(get_job_by_id(&conn, &job.id).unwrap()).unwrap(), before_job);
            let after_companies: Vec<(String, Option<i64>, Option<i64>)> = conn.prepare(
                "SELECT id, company_stability, employment_stability FROM companies ORDER BY id"
            ).unwrap().query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
            prop_assert_eq!(after_companies, before_companies);
            assert_cache_invariant(&conn);
        }
    }

    // Feature: company-employment-stability, Property 8: Nullable score ordering and paging match the reference
    // Validates: Requirements 6.10, 6.11, 6.12, 7.8, 7.9, 7.12, 7.13
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn prop_nullable_score_sort_pages_match_reference(
            company_scores in prop::collection::vec(prop::option::of(1i64..=5), 1..=12),
            employment_scores in prop::collection::vec(prop::option::of(1i64..=5), 1..=12),
            field_choice in 0usize..2,
            descending in any::<bool>(),
            page_size in 1usize..=5,
        ) {
            let n = company_scores.len().min(employment_scores.len());
            let conn = connection();
            let mut rows = Vec::new();
            for index in 0..n {
                let company = find_or_create_company(&conn, &format!("Sort Company {index}"), None).unwrap();
                let job = create_role(&conn, &format!("sort-{index}"), &company.name);
                conn.execute(
                    "UPDATE companies SET company_stability = ?1, employment_stability = ?2 WHERE id = ?3",
                    params![company_scores[index], employment_scores[index], company.id],
                ).unwrap();
                rows.push((job.id, if field_choice == 0 { company_scores[index] } else { employment_scores[index] }));
            }
            rows.sort_by(|(left_id, left_score), (right_id, right_score)| {
                match (left_score, right_score) {
                    (Some(left), Some(right)) => left.cmp(right).then_with(|| left_id.cmp(right_id)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => left_id.cmp(right_id),
                }
            });
            if descending {
                rows.sort_by(|(left_id, left_score), (right_id, right_score)| {
                    match (left_score, right_score) {
                        (Some(left), Some(right)) => right.cmp(left).then_with(|| left_id.cmp(right_id)),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => left_id.cmp(right_id),
                    }
                });
            }
            let sort_spec = JobListSort {
                field: if field_choice == 0 { JobListSortField::CompanyStability } else { JobListSortField::EmploymentStability },
                direction: if descending { JobListSortDirection::Descending } else { JobListSortDirection::Ascending },
            };
            let mut cursor = None;
            let mut actual = Vec::new();
            loop {
                let page = list_jobs_page_sized(&conn, JobFilters::default(), JobSort::NewestPosting, Some(sort_spec), cursor, page_size).unwrap();
                prop_assert_eq!(page.total_count, n as i64);
                actual.extend(page.jobs.into_iter().map(|item| item.job.id));
                cursor = page.next_cursor;
                if cursor.is_none() { break; }
            }
            let expected_ids = rows.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
            prop_assert_eq!(&actual, &expected_ids);
            prop_assert_eq!(actual.iter().collect::<HashSet<_>>().len(), n);
        }
    }

    // Feature: company-employment-stability, Property 9: Minimum filters are pure conjunctive restrictions
    // Validates: Requirements 6.10, 6.11, 6.12, 7.10, 7.11, 7.12, 7.13, 7.14, 7.15, 7.16, 7.17
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn prop_minimum_company_and_employment_filters_are_conjunctive(
            scores in prop::collection::vec((prop::option::of(1i64..=5), prop::option::of(1i64..=5)), 1..=12),
            company_min in 1i64..=5,
            employment_min in 1i64..=5,
            status_filter in any::<bool>(),
        ) {
            let conn = connection();
            for (index, (company_score, employment_score)) in scores.iter().enumerate() {
                let company = find_or_create_company(&conn, &format!("Filter Company {index}"), None).unwrap();
                let job = create_role(&conn, &format!("filter-{index}"), &company.name);
                conn.execute(
                    "UPDATE companies SET company_stability = ?1, employment_stability = ?2 WHERE id = ?3",
                    params![company_score, employment_score, company.id],
                ).unwrap();
                if status_filter && index % 2 == 0 {
                    conn.execute("UPDATE jobs SET status = 'applied' WHERE id = ?1", params![job.id]).unwrap();
                }
            }
            let mut base = JobFilters::default();
            if status_filter { base.status = Some("wishlist".into()); }
            let mut restricted = base.clone();
            restricted.min_company_stability = Some(company_min);
            restricted.min_employment_stability = Some(employment_min);
            let base_ids = list_jobs(&conn, base.clone()).unwrap().into_iter().map(|item| item.job.id).collect::<Vec<_>>();
            let restricted_ids = list_jobs(&conn, restricted.clone()).unwrap().into_iter().map(|item| item.job.id).collect::<Vec<_>>();
            let expected = base_ids.iter().filter(|id| {
                let (company_score, employment_score): (Option<i64>, Option<i64>) = conn.query_row(
                    "SELECT c.company_stability, c.employment_stability FROM jobs j JOIN companies c ON c.id=j.company_id WHERE j.id=?1",
                    params![id], |row| Ok((row.get(0)?, row.get(1)?))
                ).unwrap();
                company_score.is_some_and(|value| value >= company_min) && employment_score.is_some_and(|value| value >= employment_min)
            }).cloned().collect::<Vec<_>>();
            prop_assert_eq!(&restricted_ids, &expected);
            let base_page = list_jobs_page(&conn, base, JobSort::NewestPosting, None, None).unwrap();
            let expected_page = base_page.jobs.iter().map(|item| item.job.id.clone())
                .filter(|id| expected.contains(id)).collect::<Vec<_>>();
            let page = list_jobs_page(&conn, restricted, JobSort::NewestPosting, None, None).unwrap();
            prop_assert_eq!(page.total_count, expected_page.len() as i64);
            prop_assert_eq!(page.jobs.into_iter().map(|item| item.job.id).collect::<Vec<_>>(), expected_page);
        }
    }

    #[test]
    fn move_to_new_destination_sets_cache_and_later_failure_rolls_back_destination_creation() {
        let conn = connection();
        let job = create_role(&conn, "move-valid", "Source");
        let moved = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                company_name: Some("New destination".into()),
                company_stability: Some(Some(4)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(moved.job.company_stability, Some(4));
        assert_eq!(moved.company.scores.company_stability, Some(4));
        assert_cache_invariant(&conn);

        let failed = update_job(
            &conn,
            &moved.job.id,
            UpdateJobInput {
                company_name: Some("Rolled back destination".into()),
                company_stability: Some(Some(5)),
                salary_min: Some(Some(-1)),
                ..Default::default()
            },
        );
        assert!(failed.is_err());
        let destination_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM companies WHERE name = 'Rolled back destination'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(destination_count, 0);
        assert_eq!(
            get_job_by_id(&conn, &job.id).unwrap().unwrap().company_id,
            moved.job.company_id
        );
        assert_eq!(
            read_company_scores(&conn, &moved.job.company_id)
                .unwrap()
                .company_stability,
            Some(4)
        );
    }

    #[test]
    fn missing_ids_and_invalid_scores_have_no_company_side_effects() {
        let conn = connection();
        let job = create_role(&conn, "missing-id", "Source");
        let before_company_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM companies", [], |row| row.get(0))
            .unwrap();
        assert!(update_job(
            &conn,
            "missing",
            UpdateJobInput {
                company_name: Some("Must not exist".into()),
                company_stability: Some(Some(4)),
                ..Default::default()
            }
        )
        .is_err());
        assert!(update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                company_name: Some("Invalid score destination".into()),
                company_stability: Some(Some(0)),
                ..Default::default()
            }
        )
        .is_err());
        let after_company_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM companies", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after_company_count, before_company_count);
    }

    #[test]
    fn score_fanout_records_no_job_event_and_preserves_unrelated_fields() {
        let conn = connection();
        let first = create_role(&conn, "event-first", "Event Co");
        let second = create_role(&conn, "event-second", "Event Co");
        conn.execute("UPDATE jobs SET appeal=2, application_ease=4, is_favorite=1, notes='keep', updated_at='2026-01-01T00:00:00.000Z' WHERE id=?1", params![first.id]).unwrap();
        let before = unrelated_job_snapshot(&conn);
        let events_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM job_events", [], |row| row.get(0))
            .unwrap();
        let company_id = first.company_id.clone();
        score_company(&conn, &company_id, Some(5), None);
        assert_eq!(unrelated_job_snapshot(&conn), before);
        let events_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM job_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(events_after, events_before);
        assert_eq!(
            get_job_by_id(&conn, &first.id)
                .unwrap()
                .unwrap()
                .company_stability,
            Some(5)
        );
        assert_eq!(
            get_job_by_id(&conn, &second.id)
                .unwrap()
                .unwrap()
                .company_stability,
            Some(5)
        );
    }

    #[test]
    fn ipc_score_payloads_accept_null_and_valid_integers_but_reject_invalid_ranges() {
        let conn = connection();
        let job = create_role(&conn, "ipc-parser", "IPC Co");
        for payload in [
            serde_json::json!({"companyStability": null, "employmentStability": null}),
            serde_json::json!({"companyStability": 1, "employmentStability": 5}),
        ] {
            let input: UpdateJobInput = serde_json::from_value(payload).unwrap();
            update_job(&conn, &job.id, input).unwrap();
        }
        for payload in [
            serde_json::json!({"companyStability": 0}),
            serde_json::json!({"employmentStability": 6}),
            serde_json::json!({"companyStability": 2.5}),
            serde_json::json!({"employmentStability": "3"}),
        ] {
            match serde_json::from_value::<UpdateJobInput>(payload.clone()) {
                Ok(input) => assert!(
                    update_job(&conn, &job.id, input).is_err(),
                    "accepted {payload}"
                ),
                Err(error) => assert!(error.to_string().contains("stability"), "{error}"),
            }
        }
    }

    fn discovery_edit_count(conn: &Connection, job_id: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM job_events WHERE job_id = ?1 AND type = 'watch_discovery_edited'",
            params![job_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn edit_tracked(conn: &Connection, job_id: &str) -> i64 {
        conn.query_row(
            "SELECT watch_prune_edit_tracked FROM jobs WHERE id = ?1",
            params![job_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn event_count(conn: &Connection, job_id: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM job_events WHERE job_id = ?1",
            params![job_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// Manual creates stay legacy (`watch_prune_edit_tracked = 0`). Disposition
    /// is what makes `update_job` treat the row as a discovery.
    fn mark_discovery(conn: &Connection, job_id: &str, disposition: &str) {
        let is_new = i64::from(disposition == "new");
        conn.execute(
            "UPDATE jobs SET source = 'greenhouse', watch_disposition = ?1, is_new_from_watch = ?2, posting_state = 'active' WHERE id = ?3",
            params![disposition, is_new, job_id],
        )
        .unwrap();
    }

    #[test]
    fn discovery_user_edits_record_watch_discovery_edited_for_each_job_field() {
        let conn = connection();
        let job = create_role(&conn, "edit-fields", "Edit Co");
        mark_discovery(&conn, &job.id, "new");
        assert_eq!(edit_tracked(&conn, &job.id), 0);

        let titled = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                title: Some("Renamed role".into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(titled.job.title, "Renamed role");
        assert_eq!(titled.job.url, job.url);
        assert_eq!(titled.job.location, job.location);
        assert!(!titled.job.is_favorite);
        assert_eq!(discovery_edit_count(&conn, &job.id), 1);
        assert!(titled
            .events
            .iter()
            .any(|event| event.event_type == WATCH_DISCOVERY_EDITED));
        assert_eq!(edit_tracked(&conn, &job.id), 0);

        let next_url = "https://example.com/task-24/edit-fields-moved";
        let relocated = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                url: Some(next_url.into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(relocated.job.url, next_url);
        assert_eq!(relocated.job.title, "Renamed role");
        assert_eq!(discovery_edit_count(&conn, &job.id), 2);

        let located = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                location: Some(Some("Austin, TX".into())),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(located.job.location.as_deref(), Some("Austin, TX"));
        assert_eq!(located.job.url, next_url);
        assert_eq!(discovery_edit_count(&conn, &job.id), 3);

        let cleared = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                location: Some(None),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(cleared.job.location, None);
        assert_eq!(discovery_edit_count(&conn, &job.id), 4);

        let scored = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                appeal: Some(Some(4)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(scored.job.appeal, Some(4));
        assert!(!scored.job.is_favorite);
        assert_eq!(discovery_edit_count(&conn, &job.id), 5);
        let unscored = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                appeal: Some(None),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(unscored.job.appeal, None);
        assert_eq!(discovery_edit_count(&conn, &job.id), 6);
        assert_eq!(edit_tracked(&conn, &job.id), 0);
    }

    #[test]
    fn dismissed_discovery_edit_records_the_event_and_rolls_back_with_the_update() {
        let conn = connection();
        let job = create_role(&conn, "edit-dismissed", "Edit Co");
        mark_discovery(&conn, &job.id, "dismissed");
        let original_title = job.title.clone();

        conn.execute_batch("BEGIN").unwrap();
        update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                title: Some("Dismissed rename".into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(discovery_edit_count(&conn, &job.id), 1);
        conn.execute_batch("ROLLBACK").unwrap();

        let restored = get_job_by_id(&conn, &job.id).unwrap().unwrap();
        assert_eq!(restored.title, original_title);
        assert_eq!(discovery_edit_count(&conn, &job.id), 0);
        assert_eq!(edit_tracked(&conn, &job.id), 0);
    }

    #[test]
    fn discovery_noop_preserves_timestamps_and_writes_no_edit_event() {
        let conn = connection();
        let job = create_role(&conn, "edit-noop", "Edit Co");
        mark_discovery(&conn, &job.id, "new");
        let before = get_job_by_id(&conn, &job.id).unwrap().unwrap();
        let events_before = event_count(&conn, &job.id);

        let after = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                title: Some(before.title.clone()),
                url: Some(before.url.clone()),
                location: Some(before.location.clone()),
                appeal: Some(before.appeal),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();

        assert_eq!(after.job.updated_at, before.updated_at);
        assert_eq!(after.job.created_at, before.created_at);
        assert_eq!(event_count(&conn, &job.id), events_before);
        assert_eq!(discovery_edit_count(&conn, &job.id), 0);
        assert!(!after.job.is_favorite);
    }

    #[test]
    fn company_scores_and_cache_repair_do_not_record_a_discovery_edit() {
        let conn = connection();
        let job = create_role(&conn, "edit-scores", "Score Co");
        mark_discovery(&conn, &job.id, "new");
        let events_before = event_count(&conn, &job.id);

        update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                company_stability: Some(Some(4)),
                company_stability_rationale: Some(Some("steady revenue".into())),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                employment_stability: Some(Some(3)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(discovery_edit_count(&conn, &job.id), 0);
        assert_eq!(edit_tracked(&conn, &job.id), 0);

        conn.execute(
            "UPDATE jobs SET company_stability = 1 WHERE id = ?1",
            params![job.id],
        )
        .unwrap();
        let repaired = update_job(
            &conn,
            &job.id,
            UpdateJobInput {
                company_stability: Some(Some(4)),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(repaired.job.company_stability, Some(4));
        assert_eq!(repaired.job.title, job.title);
        assert!(!repaired.job.is_favorite);
        assert_eq!(discovery_edit_count(&conn, &job.id), 0);
        let cached: i64 = conn
            .query_row(
                "SELECT company_stability FROM jobs WHERE id = ?1",
                params![job.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cached, 4);
        assert!(event_count(&conn, &job.id) >= events_before);
    }

    #[test]
    fn saved_and_manual_job_edits_do_not_record_a_discovery_edit() {
        let conn = connection();
        let saved = create_role(&conn, "edit-saved", "Saved Co");
        mark_discovery(&conn, &saved.id, "saved");
        update_job(
            &conn,
            &saved.id,
            UpdateJobInput {
                title: Some("Saved rename".into()),
                location: Some(Some("Remote".into())),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(discovery_edit_count(&conn, &saved.id), 0);

        let manual = create_role(&conn, "edit-manual", "Manual Co");
        assert!(get_job_by_id(&conn, &manual.id)
            .unwrap()
            .unwrap()
            .watch_disposition
            .is_none());
        update_job(
            &conn,
            &manual.id,
            UpdateJobInput {
                title: Some("Manual rename".into()),
                url: Some("https://example.com/task-24/edit-manual-moved".into()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();
        assert_eq!(discovery_edit_count(&conn, &manual.id), 0);
        assert_eq!(edit_tracked(&conn, &manual.id), 0);
    }

    #[test]
    fn automatic_watch_actions_and_posting_checks_do_not_record_a_discovery_edit() {
        use crate::jobs::posting_check::classify::classify;
        use crate::jobs::posting_check::evidence::CheckEvidence;
        use crate::jobs::posting_check::persist::apply_classified_check;

        let conn = connection();
        let job = create_role(&conn, "edit-auto", "Auto Co");
        mark_discovery(&conn, &job.id, "new");

        dismiss_watch_job(&conn, &job.id).unwrap();
        conn.execute(
            "UPDATE jobs SET status = 'closed' WHERE id = ?1",
            params![job.id],
        )
        .unwrap();
        reset_dismissed_watch_job(&conn, &job.id).unwrap();
        save_open_watch_job(&conn, &job.id).unwrap();
        assert_eq!(discovery_edit_count(&conn, &job.id), 0);

        let approved = create_role(&conn, "edit-approve", "Auto Co");
        mark_discovery(&conn, &approved.id, "new");
        approve_watch_job(&conn, &approved.id).unwrap();
        assert_eq!(discovery_edit_count(&conn, &approved.id), 0);

        let check_job = create_role(&conn, "edit-check", "Auto Co");
        mark_discovery(&conn, &check_job.id, "new");
        let mut evidence = CheckEvidence::new(&check_job.url, "2026-06-01T00:00:00.000Z");
        evidence.http_status = Some(404);
        let classification = classify(&evidence);
        apply_classified_check(&conn, None, &check_job.id, &evidence, &classification).unwrap();
        let state_changes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM job_events WHERE job_id = ?1 AND type = 'posting_state_changed'",
                params![check_job.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_changes, 1);
        assert_eq!(discovery_edit_count(&conn, &check_job.id), 0);
        assert_eq!(edit_tracked(&conn, &check_job.id), 0);
    }
}

#[cfg(test)]
mod watch_prune_tombstone_tests {
    use super::*;
    use crate::db::migrate::migrate;
    use rusqlite::{params, Connection};

    fn connection() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn
    }

    fn upsert_tombstone(
        conn: &Connection,
        canonical_url: &str,
        source: Option<&str>,
        source_external_id: Option<&str>,
        disposition: &str,
    ) {
        conn.execute(
            "INSERT INTO watch_prune_tombstones (
                canonical_url, source, source_external_id, company_id, disposition, pruned_at
             ) VALUES (?1, ?2, ?3, 'co', ?4, '2026-12-01T00:00:00.000Z')
             ON CONFLICT(canonical_url) DO UPDATE SET
                source = excluded.source,
                source_external_id = excluded.source_external_id,
                disposition = excluded.disposition,
                pruned_at = excluded.pruned_at",
            params![canonical_url, source, source_external_id, disposition],
        )
        .unwrap();
    }

    fn tombstone_urls(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT canonical_url FROM watch_prune_tombstones ORDER BY canonical_url")
            .unwrap();
        let rows = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<String>, _>>()
            .unwrap();
        rows
    }

    fn add(conn: &Connection, url: &str) -> AppResult<(Job, Company)> {
        create_job_from_url_with_careers(
            conn,
            url,
            "Added role",
            Some("Acme"),
            Some("wishlist"),
            None,
            None,
            None,
            None,
            None,
        )
    }

    #[test]
    fn explicit_create_clears_the_matching_canonical_tombstone_only() {
        let conn = connection();
        let url = "https://boards.greenhouse.io/acme/jobs/5202369008";
        let canonical = normalize_canonical_url(url).unwrap();
        let unrelated = normalize_canonical_url("https://jobs.lever.co/other/abc-999").unwrap();
        upsert_tombstone(
            &conn,
            &canonical,
            Some("greenhouse"),
            Some("5202369008"),
            "new",
        );
        upsert_tombstone(
            &conn,
            &unrelated,
            Some("lever"),
            Some("abc-999"),
            "dismissed",
        );

        let (job, _) = add(&conn, url).unwrap();
        assert_eq!(job.canonical_url, canonical);
        assert_eq!(tombstone_urls(&conn), vec![unrelated]);
    }

    #[test]
    fn explicit_create_clears_a_stale_url_when_the_provider_posting_id_matches() {
        let conn = connection();
        let old_url = "https://boards.greenhouse.io/acme/jobs/5202369008";
        let new_url = "https://job-boards.greenhouse.io/acme/jobs/5202369008";
        let old_canonical = normalize_canonical_url(old_url).unwrap();
        let new_canonical = normalize_canonical_url(new_url).unwrap();
        assert_ne!(old_canonical, new_canonical);
        let unrelated = normalize_canonical_url("https://jobs.ashbyhq.com/other/keep-me").unwrap();
        upsert_tombstone(
            &conn,
            &old_canonical,
            Some("greenhouse"),
            Some("5202369008"),
            "new",
        );
        upsert_tombstone(
            &conn,
            &unrelated,
            Some("ashby"),
            Some("keep-me"),
            "dismissed",
        );

        let (job, _) = add(&conn, new_url).unwrap();
        assert_eq!(job.canonical_url, new_canonical);
        assert_eq!(tombstone_urls(&conn), vec![unrelated]);
    }

    #[test]
    fn custom_url_clears_only_a_matching_canonical_tombstone() {
        let conn = connection();
        let url = "https://example.com/careers/role";
        let canonical = normalize_canonical_url(url).unwrap();
        let unrelated =
            normalize_canonical_url("https://boards.greenhouse.io/other/jobs/999").unwrap();
        upsert_tombstone(&conn, &canonical, None, None, "new");
        upsert_tombstone(
            &conn,
            &unrelated,
            Some("greenhouse"),
            Some("999"),
            "dismissed",
        );

        add(&conn, url).unwrap();
        assert_eq!(tombstone_urls(&conn), vec![unrelated]);
    }

    #[test]
    fn unrecognized_provider_url_does_not_guess_a_posting_id() {
        let conn = connection();
        let url = "https://boards.greenhouse.io/acme";
        let canonical = normalize_canonical_url(url).unwrap();
        let guessed =
            normalize_canonical_url("https://boards.greenhouse.io/elsewhere/jobs/acme").unwrap();
        assert!(discover_from_url(url).is_err());
        upsert_tombstone(&conn, &canonical, Some("greenhouse"), Some("acme"), "new");
        upsert_tombstone(
            &conn,
            &guessed,
            Some("greenhouse"),
            Some("acme"),
            "dismissed",
        );

        let (job, _) = add(&conn, url).unwrap();
        assert_eq!(job.canonical_url, canonical);
        assert_eq!(tombstone_urls(&conn), vec![guessed]);
    }

    #[test]
    fn duplicate_create_leaves_the_tombstone_in_place() {
        let conn = connection();
        let url = "https://example.com/jobs/already";
        add(&conn, url).unwrap();
        let canonical: String = conn
            .query_row("SELECT canonical_url FROM jobs", [], |row| row.get(0))
            .unwrap();
        upsert_tombstone(&conn, &canonical, None, None, "new");

        let error = add(&conn, url).unwrap_err();
        assert_eq!(error.to_string(), "A job with this URL is already tracked");
        assert_eq!(tombstone_urls(&conn), vec![canonical]);
    }

    #[test]
    fn failed_create_rolls_back_the_tombstone_delete() {
        let conn = connection();
        let url = "https://boards.greenhouse.io/acme/jobs/99";
        let canonical = normalize_canonical_url(url).unwrap();
        let unrelated = normalize_canonical_url("https://jobs.lever.co/other/stay").unwrap();
        upsert_tombstone(&conn, &canonical, Some("greenhouse"), Some("99"), "new");
        upsert_tombstone(&conn, &unrelated, Some("lever"), Some("stay"), "dismissed");
        conn.execute_batch(&format!(
            "CREATE TRIGGER reject_forced_create BEFORE INSERT ON jobs
             WHEN NEW.canonical_url = '{canonical}'
             BEGIN
               SELECT RAISE(ABORT, 'forced create failure');
             END;"
        ))
        .unwrap();

        let error = add(&conn, url).unwrap_err();
        assert!(
            error.to_string().contains("forced create failure"),
            "{error}"
        );
        let mut left = tombstone_urls(&conn);
        left.sort();
        let mut expected = vec![canonical, unrelated];
        expected.sort();
        assert_eq!(left, expected);
        let jobs: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(jobs, 0);
    }
}
