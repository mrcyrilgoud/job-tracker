//! Field projection for compact CLI reads.
//!
//! `jt list --json --compact` / `--fields` and the watches-list compact default
//! emit a flat Projected_Object (one object per row, not nested under `job`).
//! Unflagged `jt list --json` / `jt get --json` keep their full nested payload;
//! this module is only reached when `--compact` or `--fields` is set (and for
//! the watches-list default, which is compact unless `--full` is passed).

use serde::Serialize;
use serde_json::{Map, Value};

use crate::error::{AppError, AppResult};
use crate::models::{JobDetail, JobListItem};

/// Keys emitted by `--compact` for `list` / `get`, in display order.
pub const COMPACT_FIELDS: &[&str] = &[
    "id",
    "companyName",
    "title",
    "status",
    "canonicalUrl",
    "appeal",
    "applicationEase",
    "companyStability",
    "employmentStability",
    "updatedAt",
];

/// Extra keys appended to the compact preset for `watches list`.
pub const COMPACT_WATCH_FIELDS: &[&str] = &["watchDisposition", "source"];

/// Typed compact row so the preset cannot silently drop a required score or
/// the canonical URL. Serializes with the Job model's camelCase wire names. `watchDisposition`
/// and `source` are only present on the watches-list compact path.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CliJobCompact {
    pub id: String,
    pub company_name: String,
    pub title: String,
    pub status: String,
    pub canonical_url: String,
    pub appeal: Option<i64>,
    pub application_ease: Option<i64>,
    pub company_stability: Option<i64>,
    pub employment_stability: Option<i64>,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch_disposition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl CliJobCompact {
    pub fn from_list_item(item: &JobListItem, include_watch_keys: bool) -> Self {
        let job = &item.job;
        Self {
            id: job.id.clone(),
            company_name: item.company_name.clone(),
            title: job.title.clone(),
            status: job.status.clone(),
            canonical_url: job.canonical_url.clone(),
            appeal: job.appeal,
            application_ease: job.application_ease,
            company_stability: job.company_stability,
            employment_stability: job.employment_stability,
            updated_at: job.updated_at.clone(),
            // `watch_disposition` may itself be null; keep it present (as null)
            // on the watch path so a triage pass always sees the key.
            watch_disposition: if include_watch_keys {
                Some(job.watch_disposition.clone().unwrap_or_default())
            } else {
                None
            },
            source: include_watch_keys.then(|| job.source.clone()),
        }
    }

    pub fn from_detail(detail: &JobDetail, include_watch_keys: bool) -> Self {
        let item = JobListItem {
            job: detail.job.clone(),
            company_name: detail.company.name.clone(),
        };
        Self::from_list_item(&item, include_watch_keys)
    }
}

/// Map a raw `--fields` name (camelCase, snake_case, `company`, or a `job.`
/// prefix) to its canonical camelCase wire key. Returns `None` for names that
/// are not recognized Job / `companyName` / watch / detail keys.
pub fn canonical_field_name(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix("job.").unwrap_or(trimmed);
    match trimmed {
        "id" => Some("id"),
        "companyId" | "company_id" => Some("companyId"),
        "company" | "companyName" | "company_name" => Some("companyName"),
        "title" => Some("title"),
        "status" => Some("status"),
        "canonicalUrl" | "canonical_url" => Some("canonicalUrl"),
        "url" => Some("url"),
        "appeal" => Some("appeal"),
        "applicationEase" | "application_ease" => Some("applicationEase"),
        "companyStability" | "company_stability" => Some("companyStability"),
        "employmentStability" | "employment_stability" => Some("employmentStability"),
        "updatedAt" | "updated_at" => Some("updatedAt"),
        "createdAt" | "created_at" => Some("createdAt"),
        "appliedAt" | "applied_at" => Some("appliedAt"),
        "location" => Some("location"),
        "postingState" | "posting_state" => Some("postingState"),
        "lastCheckedAt" | "last_checked_at" => Some("lastCheckedAt"),
        "lastCheckResult" | "last_check_result" => Some("lastCheckResult"),
        // Concise outcome of `last_check_result` (`active` / `inactive` /
        // `unknown`, or the text before the first colon). Not a stored column.
        "lastCheckStatus" | "last_check_status" => Some("lastCheckStatus"),
        // Discovery time. The jobs table stores this as `created_at`;
        // `--date-field postingDate` filters that same column.
        "postingDate" | "posting_date" => Some("postingDate"),
        "isFavorite" | "is_favorite" => Some("isFavorite"),
        "isNewFromWatch" | "is_new_from_watch" => Some("isNewFromWatch"),
        "watchDisposition" | "watch_disposition" => Some("watchDisposition"),
        "source" => Some("source"),
        "sourceExternalId" | "source_external_id" => Some("sourceExternalId"),
        "missingFromSyncCount" | "missing_from_sync_count" => Some("missingFromSyncCount"),
        "salaryMin" | "salary_min" => Some("salaryMin"),
        "salaryMax" | "salary_max" => Some("salaryMax"),
        "notes" => Some("notes"),
        "description" => Some("description"),
        // Detail-only keys, available on `jt get --fields`.
        "events" => Some("events"),
        "attached" => Some("attached"),
        _ => None,
    }
}

/// Flatten a `JobListItem` into a single object: all `job` keys at the top
/// level plus `companyName`.
pub fn flatten_list_item(item: &JobListItem) -> AppResult<Map<String, Value>> {
    let value = serde_json::to_value(item).map_err(|e| AppError::from(e.to_string()))?;
    let mut flat = Map::new();
    if let Value::Object(mut root) = value {
        if let Some(Value::Object(job)) = root.remove("job") {
            flat.extend(job);
        }
        if let Some(name) = root.remove("companyName") {
            flat.insert("companyName".into(), name);
        }
    }
    let posting_date = flat.get("createdAt").cloned().unwrap_or(Value::Null);
    flat.insert("postingDate".into(), posting_date);
    let status = last_check_status(flat.get("lastCheckResult").and_then(Value::as_str));
    flat.insert(
        "lastCheckStatus".into(),
        status.map(Value::String).unwrap_or(Value::Null),
    );
    Ok(flat)
}

/// Concise check outcome from `jobs.last_check_result`.
///
/// Stored values are plain strings of the form `{state}: {detail}`
/// (`active`, `inactive`, or `unknown`), not a JSON blob. A JSON object with
/// a string `status` field is accepted if one is ever stored. The full
/// `lastCheckResult` text is unchanged.
pub fn last_check_status(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(status) = json_status_field(raw) {
        return Some(status);
    }
    let head = raw.split_once(':').map(|(head, _)| head).unwrap_or(raw);
    let head = head.trim();
    if head.is_empty() {
        None
    } else {
        Some(head.to_ascii_lowercase())
    }
}

fn json_status_field(raw: &str) -> Option<String> {
    if !raw.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(raw).ok()?;
    let status = value.get("status")?.as_str()?.trim();
    if status.is_empty() {
        None
    } else {
        Some(status.to_ascii_lowercase())
    }
}

/// Flatten a `JobDetail` into a single object: all `job` keys, `companyName`,
/// plus the detail-only `events` and `attached` arrays (available to `--fields`).
pub fn flatten_detail(detail: &JobDetail) -> AppResult<Map<String, Value>> {
    let item = JobListItem {
        job: detail.job.clone(),
        company_name: detail.company.name.clone(),
    };
    let mut flat = flatten_list_item(&item)?;
    flat.insert(
        "events".into(),
        serde_json::to_value(&detail.events).map_err(|e| AppError::from(e.to_string()))?,
    );
    flat.insert(
        "attached".into(),
        serde_json::to_value(&detail.attached).map_err(|e| AppError::from(e.to_string()))?,
    );
    Ok(flat)
}

/// Project a flattened object to only the requested fields, in the order they
/// were requested (deduplicated). Unknown names error by name; an empty list
/// errors. Missing keys serialize as `null`.
pub fn project_fields(flat: &Map<String, Value>, fields: &[String]) -> AppResult<Value> {
    if fields.is_empty() {
        return Err(AppError::from("--fields requires at least one field name"));
    }
    let mut out = Map::new();
    let mut seen = std::collections::HashSet::new();
    for raw in fields {
        let Some(name) = canonical_field_name(raw) else {
            return Err(AppError::from(format!(
                "Unknown field '{}'. Valid names include: {} (aliases: company, snake_case, job.<name>)",
                raw.trim(),
                COMPACT_FIELDS.join(", ")
            )));
        };
        if !seen.insert(name) {
            continue;
        }
        let val = flat.get(name).cloned().unwrap_or(Value::Null);
        out.insert(name.to_string(), val);
    }
    Ok(Value::Object(out))
}

/// Build the projected JSON array for a list of `JobListItem`s. When `compact`
/// is set and `fields` is empty, the typed `CliJobCompact` preset is used;
/// otherwise each row is projected to the requested `fields` (which win over
/// `--compact` per Requirement 1.8). `watches` adds `watchDisposition`/`source`
/// to the compact preset.
pub fn project_list(
    items: &[JobListItem],
    fields: &[String],
    compact: bool,
    watches: bool,
) -> AppResult<Value> {
    if compact && fields.is_empty() {
        let rows: Vec<CliJobCompact> = items
            .iter()
            .map(|item| CliJobCompact::from_list_item(item, watches))
            .collect();
        return serde_json::to_value(&rows).map_err(|e| AppError::from(e.to_string()));
    }
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        let flat = flatten_list_item(item)?;
        rows.push(project_fields(&flat, fields)?);
    }
    Ok(Value::Array(rows))
}

/// Build the projected JSON object for a single `JobDetail`. `--fields` wins
/// over `--compact`; compact uses the typed preset.
pub fn project_detail(detail: &JobDetail, fields: &[String], compact: bool) -> AppResult<Value> {
    if compact && fields.is_empty() {
        let row = CliJobCompact::from_detail(detail, false);
        return serde_json::to_value(&row).map_err(|e| AppError::from(e.to_string()));
    }
    let flat = flatten_detail(detail)?;
    project_fields(&flat, fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Company, CompanyScores, Job};

    fn sample_job() -> Job {
        Job {
            id: "job-1".to_string(),
            company_id: "co-1".to_string(),
            title: "Staff Engineer".to_string(),
            url: "https://boards.greenhouse.io/acme/jobs/123".to_string(),
            canonical_url: "https://boards.greenhouse.io/acme/jobs/123".to_string(),
            source_external_id: Some("123".to_string()),
            status: "wishlist".to_string(),
            applied_at: None,
            posting_state: "active".to_string(),
            last_checked_at: None,
            last_check_result: Some("still-open".to_string()),
            source: "greenhouse".to_string(),
            notes: Some("a very long note that should be dropped by compact".to_string()),
            description: Some("a long job description".to_string()),
            location: Some("Remote".to_string()),
            is_new_from_watch: true,
            watch_disposition: Some("new".to_string()),
            missing_from_sync_count: 0,
            is_favorite: false,
            created_at: "2026-11-01T00:00:00-08:00".to_string(),
            updated_at: "2026-11-27T20:00:00-08:00".to_string(),
            appeal: Some(4),
            application_ease: None,
            company_stability: Some(3),
            employment_stability: None,
            salary_min: None,
            salary_max: None,
        }
    }

    fn sample_item() -> JobListItem {
        JobListItem {
            job: sample_job(),
            company_name: "Acme".to_string(),
        }
    }

    #[test]
    fn compact_keeps_required_keys_and_drops_long_fields() {
        let compact = CliJobCompact::from_list_item(&sample_item(), false);
        let value = serde_json::to_value(&compact).unwrap();
        let obj = value.as_object().unwrap();

        for key in COMPACT_FIELDS {
            assert!(obj.contains_key(*key), "compact missing {key}");
        }
        // Required scores present even when null.
        assert!(obj.get("applicationEase").unwrap().is_null());
        assert!(obj.get("employmentStability").unwrap().is_null());
        assert_eq!(obj.get("companyStability").unwrap(), 3);
        assert_eq!(
            obj.get("canonicalUrl").unwrap(),
            "https://boards.greenhouse.io/acme/jobs/123"
        );
        // Raw `url` is not in the preset (still selectable via --fields).
        assert!(!obj.contains_key("url"));
        // Long fields dropped.
        assert!(!obj.contains_key("notes"));
        assert!(!obj.contains_key("description"));
        assert!(!obj.contains_key("lastCheckResult"));
        // Watch keys absent on the non-watch path.
        assert!(!obj.contains_key("watchDisposition"));
        assert!(!obj.contains_key("source"));
    }

    #[test]
    fn compact_watch_path_adds_disposition_and_source() {
        let compact = CliJobCompact::from_list_item(&sample_item(), true);
        let value = serde_json::to_value(&compact).unwrap();
        let obj = value.as_object().unwrap();
        assert_eq!(obj.get("watchDisposition").unwrap(), "new");
        assert_eq!(obj.get("source").unwrap(), "greenhouse");
    }

    #[test]
    fn project_fields_resolves_aliases_and_order() {
        let flat = flatten_list_item(&sample_item()).unwrap();
        let fields = vec![
            "title".to_string(),
            "company".to_string(),       // alias -> companyName
            "canonical_url".to_string(), // snake_case
            "job.id".to_string(),        // nested prefix
        ];
        let projected = project_fields(&flat, &fields).unwrap();
        let obj = projected.as_object().unwrap();
        // Insertion order is preserved (serde_json preserve_order, Task 8).
        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["title", "companyName", "canonicalUrl", "id"]);
        assert_eq!(obj.get("companyName").unwrap(), "Acme");
        assert_eq!(obj.get("id").unwrap(), "job-1");
    }
    #[test]
    fn fields_preserve_requested_key_order_in_serialized_json() {
        // --fields title,id emits "title" before "id" (serde_json preserve_order).
        let flat = flatten_list_item(&sample_item()).unwrap();
        let projected = project_fields(&flat, &["title".to_string(), "id".to_string()]).unwrap();
        let serialized = serde_json::to_string(&projected).unwrap();
        let title_pos = serialized.find("\"title\"").unwrap();
        let id_pos = serialized.find("\"id\"").unwrap();
        assert!(
            title_pos < id_pos,
            "expected title before id, got: {serialized}"
        );

        // Reverse order is preserved too.
        let reversed = project_fields(&flat, &["id".to_string(), "title".to_string()]).unwrap();
        let serialized = serde_json::to_string(&reversed).unwrap();
        assert!(serialized.find("\"id\"").unwrap() < serialized.find("\"title\"").unwrap());
    }

    #[test]
    fn posting_date_and_last_check_status_project_from_stored_columns() {
        let mut job = sample_job();
        job.created_at = "2026-11-02T15:04:05Z".to_string();
        job.last_check_result = Some("inactive: posting returned HTTP 404".to_string());
        let item = JobListItem {
            job,
            company_name: "Acme".to_string(),
        };
        let flat = flatten_list_item(&item).unwrap();
        let projected = project_fields(
            &flat,
            &[
                "posting_date".to_string(),
                "job.postingDate".to_string(),
                "last_check_status".to_string(),
                "lastCheckResult".to_string(),
                "postingState".to_string(),
            ],
        )
        .unwrap();
        let obj = projected.as_object().unwrap();
        assert_eq!(obj.get("postingDate").unwrap(), "2026-11-02T15:04:05Z");
        assert_eq!(obj.get("lastCheckStatus").unwrap(), "inactive");
        assert_eq!(
            obj.get("lastCheckResult").unwrap(),
            "inactive: posting returned HTTP 404"
        );
        assert_eq!(obj.get("postingState").unwrap(), "active");
        // Aliases collapse to one key.
        assert_eq!(obj.len(), 4);

        assert_eq!(
            last_check_status(Some("active: listed on Greenhouse board")),
            Some("active".to_string())
        );
        assert_eq!(
            last_check_status(Some("Unknown: timed out")),
            Some("unknown".to_string())
        );
        assert_eq!(
            last_check_status(Some(
                r#"{"status":"Closed","httpStatus":404,"reason":"gone","classification":"inactive"}"#
            )),
            Some("closed".to_string())
        );
        assert_eq!(
            last_check_status(Some("still-open")),
            Some("still-open".to_string())
        );
        assert_eq!(last_check_status(None), None);
        assert_eq!(last_check_status(Some("   ")), None);

        let compact = CliJobCompact::from_list_item(&item, false);
        let compact_obj = serde_json::to_value(&compact).unwrap();
        assert!(!compact_obj.as_object().unwrap().contains_key("postingDate"));
        assert!(!compact_obj
            .as_object()
            .unwrap()
            .contains_key("lastCheckStatus"));
    }

    #[test]
    fn project_fields_rejects_unknown_name() {
        let flat = flatten_list_item(&sample_item()).unwrap();
        let err = project_fields(&flat, &["notARealField".to_string()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("notARealField"), "{err}");
        assert!(err.contains("Valid names"), "{err}");
    }

    #[test]
    fn project_fields_rejects_empty_list() {
        let flat = flatten_list_item(&sample_item()).unwrap();
        assert!(project_fields(&flat, &[]).is_err());
    }

    #[test]
    fn project_fields_dedupes_repeated_names() {
        let flat = flatten_list_item(&sample_item()).unwrap();
        let projected = project_fields(
            &flat,
            &["id".to_string(), "id".to_string(), "title".to_string()],
        )
        .unwrap();
        let obj = projected.as_object().unwrap();
        assert_eq!(obj.len(), 2);
    }

    #[test]
    fn flatten_detail_exposes_events_and_attached() {
        let detail = JobDetail {
            job: sample_job(),
            company: Company {
                id: "co-1".to_string(),
                name: "Acme".to_string(),
                careers_url: None,
                created_at: "2026-11-01T00:00:00-08:00".to_string(),
                updated_at: "2026-11-27T20:00:00-08:00".to_string(),
                scores: CompanyScores::default(),
            },
            events: Vec::new(),
            attached: Vec::new(),
        };
        let flat = flatten_detail(&detail).unwrap();
        assert!(flat.contains_key("events"));
        assert!(flat.contains_key("attached"));
        let projected = project_fields(&flat, &["id".to_string(), "events".to_string()]).unwrap();
        assert!(projected.as_object().unwrap().contains_key("events"));
    }
}
