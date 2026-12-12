//! Independent model-based serializer retained for CLI contract tests.
use super::{canonical_field_name, COMPACT_FIELDS};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::error::{AppError, AppResult};
use crate::models::{JobDetail, JobListItem};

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
    let status = super::last_check_status(flat.get("lastCheckResult").and_then(Value::as_str));
    flat.insert(
        "lastCheckStatus".into(),
        status.map(Value::String).unwrap_or(Value::Null),
    );
    Ok(flat)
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
