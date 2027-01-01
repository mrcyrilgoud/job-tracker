//! JSONL row parser for `jt apply`.
//!
//! This module only parses and maps rows. It does not open SQLite, write jobs,
//! refresh the CSV mirror, or take a backup. The batch loop in `handlers`
//! does the rest:
//!
//! 1. Split the file on lines and call [`parse_apply_line`] (blank lines are
//!    `Ok(None)`), or call [`parse_apply_jsonl`] for the whole document.
//! 2. Call [`apply_row_target`] and resolve every string from
//!    [`ApplyRowTarget::keys_to_resolve`]. When that returns two strings, resolve
//!    both and reject the row if they are different jobs. `id` and `url` that
//!    differ as text are not a parse error.
//! 3. Load the job when the row is not an archive short-circuit, then call
//!    [`input_from_apply_row`] with that job's current notes.
//! 4. Match [`MappedUpdate`] the same way as one-target `jt update`:
//!    `archive_job`, `unarchive_job`, or `update_job`.

use serde_json::{Map, Value};

use crate::error::{AppError, AppResult};
use crate::jobs::service::{UpdateJobInput, SALARY_BOUNDS_MESSAGE};
use crate::models::{
    checked_appeal, checked_application_ease, checked_company_stability,
    checked_employment_stability, is_job_status, APPEAL_RANGE_MESSAGE,
    APPLICATION_EASE_RANGE_MESSAGE, COMPANY_STABILITY_RANGE_MESSAGE,
    EMPLOYMENT_STABILITY_RANGE_MESSAGE,
};

/// What one job's `jt update` flags or one `jt apply` row mean.
///
/// Archive and unarchive short-circuit before any field is applied, matching
/// today's one-target path: other flags are ignored. `Fields` never copies the
/// job's current favorite flag.
pub enum MappedUpdate {
    Archive,
    Unarchive,
    Fields(UpdateJobInput),
}

/// A parsed JSONL object. Omitted keys stay absent so the mapper leaves the
/// stored column unchanged. Construct this with [`parse_apply_line`]; the
/// fields are public so tests can inspect aliases.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApplyRow {
    pub id: Option<String>,
    pub url: Option<String>,
    pub target: Option<String>,
    pub status: Option<String>,
    pub applied_at: FieldUpdate<String>,
    pub notes: FieldUpdate<String>,
    pub append_note: Option<String>,
    pub description: FieldUpdate<String>,
    pub clear_description: Option<bool>,
    pub title: Option<String>,
    pub company_name: Option<String>,
    pub location: FieldUpdate<String>,
    pub appeal: FieldUpdate<i64>,
    pub clear_appeal: Option<bool>,
    pub application_ease: FieldUpdate<i64>,
    pub clear_application_ease: Option<bool>,
    pub company_stability: FieldUpdate<i64>,
    pub clear_company_stability: Option<bool>,
    pub company_stability_rationale: FieldUpdate<String>,
    pub clear_company_stability_rationale: Option<bool>,
    pub employment_stability: FieldUpdate<i64>,
    pub clear_employment_stability: Option<bool>,
    pub employment_stability_rationale: FieldUpdate<String>,
    pub clear_employment_stability_rationale: Option<bool>,
    pub archive: Option<bool>,
    pub unarchive: Option<bool>,
    pub favorite: Option<bool>,
    pub unfavorite: Option<bool>,
    pub salary_min: FieldUpdate<i64>,
    pub salary_max: FieldUpdate<i64>,
    pub new_url: Option<String>,
}

/// `Omitted` leaves the column unchanged. `Clear` is JSON `null` and becomes
/// `Some(None)` on fields whose update input can clear. `Set` replaces.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FieldUpdate<T> {
    #[default]
    Omitted,
    Clear,
    Set(T),
}

impl<T> FieldUpdate<T> {
    fn is_present(&self) -> bool {
        !matches!(self, Self::Omitted)
    }
}

/// Identity keys from one row, after trimming. Task 4 resolves
/// [`ApplyRowTarget::keys_to_resolve`] and rejects the row when two keys land
/// on different jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyRowTarget {
    pub id: Option<String>,
    pub url: Option<String>,
    pub target: Option<String>,
}

impl ApplyRowTarget {
    /// Distinct identity strings to pass to `resolve_target_job_id`, in
    /// `id`, `url`, `target` order. A single-key row yields one string. `id`
    /// and `url` together yield both when the strings differ, so the write
    /// path can accept them only when they resolve to the same job.
    pub fn keys_to_resolve(&self) -> Vec<&str> {
        let mut keys = Vec::new();
        for key in [
            self.id.as_deref(),
            self.url.as_deref(),
            self.target.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }
}

/// One non-blank JSONL line. `line_number` is 1-based in the source text.
#[derive(Debug)]
pub struct ApplyJsonlLine {
    pub line_number: usize,
    pub result: AppResult<ApplyRow>,
}

/// `today` / `now` become the local calendar day. A blank value means leave
/// the stored date unchanged (`None`), matching `jt update --applied-at`.
pub(crate) fn applied_at_from_cli_token(raw: &str) -> Option<Option<String>> {
    match raw {
        "today" | "now" => Some(Some(chrono::Local::now().format("%Y-%m-%d").to_string())),
        value if !value.trim().is_empty() => Some(Some(value.trim().to_string())),
        _ => None,
    }
}

/// Same concatenation as `jt update --append-note`: a newline before the new
/// text when stored notes have non-whitespace content, otherwise the new text
/// alone.
pub(crate) fn append_note_text(existing_notes: Option<&str>, append: &str) -> String {
    let existing_notes = existing_notes.unwrap_or("");
    if existing_notes.trim().is_empty() {
        append.to_string()
    } else {
        format!("{existing_notes}\n{append}")
    }
}

/// Parse one JSONL line.
///
/// Blank and whitespace-only lines are skipped (`Ok(None)`). A non-object, a
/// JSON syntax error, an unknown key, a `delete` / `hardDelete` key, a
/// conflicting clear/set pair, or an out-of-range score is `Err`.
pub fn parse_apply_line(line: &str) -> AppResult<Option<ApplyRow>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|err| AppError::from(format!("Invalid JSON: {err}")))?;
    let Some(object) = value.as_object() else {
        return Err(AppError::from("Each JSONL row must be a JSON object"));
    };
    parse_apply_object(object).map(Some)
}

/// Parse a whole JSONL document. Blank lines are omitted. A bad line does not
/// discard later lines; each entry carries its 1-based line number.
pub fn parse_apply_jsonl(text: &str) -> Vec<ApplyJsonlLine> {
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| match parse_apply_line(line) {
            Ok(None) => None,
            Ok(Some(row)) => Some(ApplyJsonlLine {
                line_number: index + 1,
                result: Ok(row),
            }),
            Err(err) => Some(ApplyJsonlLine {
                line_number: index + 1,
                result: Err(err),
            }),
        })
        .collect()
}

/// Require exactly one identity family: a single `id`, `url`, or `target`, or
/// `id` together with `url` (optionally echoed by `target`). `target` combined
/// with a different `id` or `url` string is a row error. Differing `id` and
/// `url` strings are kept for the write path.
pub fn apply_row_target(row: &ApplyRow) -> AppResult<ApplyRowTarget> {
    let id = row.id.clone();
    let url = row.url.clone();
    let target = row.target.clone();
    match (id.as_deref(), url.as_deref(), target.as_deref()) {
        (None, None, None) => Err(AppError::from("Row must include id, url, or target")),
        (Some(id_value), None, Some(target_value)) if id_value != target_value => {
            Err(AppError::from("id and target disagree"))
        }
        (None, Some(url_value), Some(target_value)) if url_value != target_value => {
            Err(AppError::from("url and target disagree"))
        }
        (Some(id_value), Some(url_value), Some(target_value))
            if target_value != id_value && target_value != url_value =>
        {
            Err(AppError::from("target disagrees with id and url"))
        }
        _ => Ok(ApplyRowTarget { id, url, target }),
    }
}

/// Map a parsed row onto the same [`MappedUpdate`] as `jt update`.
///
/// `existing_notes` is the stored note text (`None` if the job has none). It
/// is used only for `appendNote`. Pass `job.notes.as_deref()` after the job
/// is loaded. Archive and unarchive still validate the other keys, then
/// short-circuit so those keys are not applied.
///
/// `favorite` / `unfavorite` become `is_favorite` only when that key is
/// present. An omitted favorite stays `None` and does not read the stored
/// flag. The row's `url` is an identity key, not `UpdateJobInput.url`.
/// `newUrl` / `new_url` is the replacement posting link.
pub fn input_from_apply_row(
    row: &ApplyRow,
    existing_notes: Option<&str>,
) -> AppResult<MappedUpdate> {
    validate_apply_row(row)?;
    apply_row_target(row)?;

    if row.archive == Some(true) {
        return Ok(MappedUpdate::Archive);
    }
    if row.unarchive == Some(true) {
        return Ok(MappedUpdate::Unarchive);
    }

    let applied_at = match &row.applied_at {
        FieldUpdate::Omitted => None,
        FieldUpdate::Clear => Some(None),
        FieldUpdate::Set(raw) => applied_at_from_cli_token(raw),
    };
    let notes = if row.notes.is_present() {
        text_update(&row.notes, None)
    } else if let Some(append) = &row.append_note {
        Some(Some(append_note_text(existing_notes, append)))
    } else {
        None
    };
    let is_favorite = match (row.favorite, row.unfavorite) {
        (Some(value), None) => Some(value),
        (None, Some(true)) => Some(false),
        (None, Some(false) | None) => None,
        (Some(_), Some(_)) => {
            return Err(AppError::from(
                "Conflicting fields 'favorite' and 'unfavorite'",
            ))
        }
    };

    Ok(MappedUpdate::Fields(UpdateJobInput {
        title: row.title.clone(),
        company_name: row.company_name.clone(),
        status: row.status.clone(),
        applied_at,
        notes,
        description: text_update(&row.description, row.clear_description),
        location: text_update(&row.location, None),
        url: row.new_url.clone(),
        is_new_from_watch: None,
        is_favorite,
        appeal: score_update(&row.appeal, row.clear_appeal),
        application_ease: score_update(&row.application_ease, row.clear_application_ease),
        company_stability: score_update(&row.company_stability, row.clear_company_stability),
        employment_stability: score_update(
            &row.employment_stability,
            row.clear_employment_stability,
        ),
        company_stability_rationale: text_update(
            &row.company_stability_rationale,
            row.clear_company_stability_rationale,
        ),
        employment_stability_rationale: text_update(
            &row.employment_stability_rationale,
            row.clear_employment_stability_rationale,
        ),
        salary_min: salary_update(&row.salary_min),
        salary_max: salary_update(&row.salary_max),
        ..UpdateJobInput::default()
    }))
}

fn text_update(value: &FieldUpdate<String>, clear: Option<bool>) -> Option<Option<String>> {
    if clear == Some(true) {
        return Some(None);
    }
    match value {
        FieldUpdate::Omitted => None,
        FieldUpdate::Clear => Some(None),
        FieldUpdate::Set(text) => Some(Some(text.clone())),
    }
}

fn salary_update(value: &FieldUpdate<i64>) -> Option<Option<i64>> {
    match value {
        FieldUpdate::Omitted => None,
        FieldUpdate::Clear => Some(None),
        FieldUpdate::Set(amount) => Some(Some(*amount)),
    }
}

fn score_update(value: &FieldUpdate<i64>, clear: Option<bool>) -> Option<Option<i64>> {
    if clear == Some(true) {
        return Some(None);
    }
    match value {
        FieldUpdate::Omitted => None,
        FieldUpdate::Clear => Some(None),
        FieldUpdate::Set(score) => Some(Some(*score)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Id,
    Url,
    Target,
    Status,
    AppliedAt,
    Notes,
    AppendNote,
    Description,
    ClearDescription,
    Title,
    CompanyName,
    Location,
    Appeal,
    ClearAppeal,
    ApplicationEase,
    ClearApplicationEase,
    CompanyStability,
    ClearCompanyStability,
    CompanyStabilityRationale,
    ClearCompanyStabilityRationale,
    EmploymentStability,
    ClearEmploymentStability,
    EmploymentStabilityRationale,
    ClearEmploymentStabilityRationale,
    Archive,
    Unarchive,
    Favorite,
    Unfavorite,
    SalaryMin,
    SalaryMax,
    NewUrl,
}

fn lookup_key(raw: &str) -> Option<Key> {
    Some(match raw {
        "id" => Key::Id,
        "url" => Key::Url,
        "target" => Key::Target,
        "status" => Key::Status,
        "appliedAt" | "applied_at" => Key::AppliedAt,
        "notes" => Key::Notes,
        "appendNote" | "notesAppend" | "notes_append" | "append_note" => Key::AppendNote,
        "description" => Key::Description,
        "clearDescription" | "clear_description" => Key::ClearDescription,
        "title" => Key::Title,
        "company" | "companyName" | "company_name" => Key::CompanyName,
        "location" => Key::Location,
        "appeal" => Key::Appeal,
        "clearAppeal" | "clear_appeal" => Key::ClearAppeal,
        "applicationEase" | "application_ease" => Key::ApplicationEase,
        "clearApplicationEase" | "clear_application_ease" => Key::ClearApplicationEase,
        "companyStability" | "company_stability" => Key::CompanyStability,
        "clearCompanyStability" | "clear_company_stability" => Key::ClearCompanyStability,
        "companyStabilityRationale" | "company_stability_rationale" => {
            Key::CompanyStabilityRationale
        }
        "clearCompanyStabilityRationale" | "clear_company_stability_rationale" => {
            Key::ClearCompanyStabilityRationale
        }
        "employmentStability" | "employment_stability" => Key::EmploymentStability,
        "clearEmploymentStability" | "clear_employment_stability" => Key::ClearEmploymentStability,
        "employmentStabilityRationale" | "employment_stability_rationale" => {
            Key::EmploymentStabilityRationale
        }
        "clearEmploymentStabilityRationale" | "clear_employment_stability_rationale" => {
            Key::ClearEmploymentStabilityRationale
        }
        "archive" => Key::Archive,
        "unarchive" => Key::Unarchive,
        "favorite" => Key::Favorite,
        "unfavorite" => Key::Unfavorite,
        "salaryMin" | "salary_min" => Key::SalaryMin,
        "salaryMax" | "salary_max" => Key::SalaryMax,
        "newUrl" | "new_url" => Key::NewUrl,
        _ => return None,
    })
}

fn is_delete_key(raw: &str) -> bool {
    let folded = raw.replace(['-', '_'], "").to_ascii_lowercase();
    matches!(folded.as_str(), "delete" | "harddelete")
}

fn is_canonical_url_key(raw: &str) -> bool {
    let folded = raw.replace(['-', '_'], "").to_ascii_lowercase();
    folded == "canonicalurl"
}

fn parse_apply_object(object: &Map<String, Value>) -> AppResult<ApplyRow> {
    let mut row = ApplyRow::default();
    let mut seen: Vec<(Key, String)> = Vec::new();
    for (raw_key, value) in object {
        if is_delete_key(raw_key) {
            return Err(AppError::from(format!(
                "jt apply cannot delete jobs (rejected field '{raw_key}'). Permanent deletion is only `jt delete <id> --yes`"
            )));
        }
        let Some(key) = lookup_key(raw_key) else {
            if is_canonical_url_key(raw_key) {
                return Err(AppError::from(
                    "canonicalUrl is computed from the posting URL. To change a job's link, set newUrl. url identifies the existing job",
                ));
            }
            return Err(AppError::from(format!("Unknown field '{raw_key}'")));
        };
        if let Some((_, first)) = seen.iter().find(|(seen_key, _)| *seen_key == key) {
            return Err(AppError::from(format!(
                "Conflicting fields '{first}' and '{raw_key}'"
            )));
        }
        seen.push((key, raw_key.clone()));
        assign_field(&mut row, key, raw_key, value)?;
    }
    validate_apply_row(&row)?;
    Ok(row)
}

fn assign_field(row: &mut ApplyRow, key: Key, raw_key: &str, value: &Value) -> AppResult<()> {
    match key {
        Key::Id => row.id = Some(parse_identity(raw_key, value)?),
        Key::Url => row.url = Some(parse_identity(raw_key, value)?),
        Key::Target => row.target = Some(parse_identity(raw_key, value)?),
        Key::Status => row.status = Some(parse_plain_string(raw_key, value)?),
        Key::AppliedAt => row.applied_at = parse_nullable_string(raw_key, value)?,
        Key::Notes => row.notes = parse_nullable_string(raw_key, value)?,
        Key::AppendNote => row.append_note = Some(parse_plain_string(raw_key, value)?),
        Key::Description => row.description = parse_nullable_string(raw_key, value)?,
        Key::ClearDescription => row.clear_description = Some(parse_bool(raw_key, value)?),
        Key::Title => row.title = Some(parse_plain_string(raw_key, value)?),
        Key::CompanyName => row.company_name = Some(parse_plain_string(raw_key, value)?),
        Key::Location => row.location = parse_nullable_string(raw_key, value)?,
        Key::Appeal => row.appeal = parse_score(value, APPEAL_RANGE_MESSAGE, checked_appeal)?,
        Key::ClearAppeal => row.clear_appeal = Some(parse_bool(raw_key, value)?),
        Key::ApplicationEase => {
            row.application_ease = parse_score(
                value,
                APPLICATION_EASE_RANGE_MESSAGE,
                checked_application_ease,
            )?;
        }
        Key::ClearApplicationEase => row.clear_application_ease = Some(parse_bool(raw_key, value)?),
        Key::CompanyStability => {
            row.company_stability = parse_score(
                value,
                COMPANY_STABILITY_RANGE_MESSAGE,
                checked_company_stability,
            )?;
        }
        Key::ClearCompanyStability => {
            row.clear_company_stability = Some(parse_bool(raw_key, value)?)
        }
        Key::CompanyStabilityRationale => {
            row.company_stability_rationale = parse_nullable_string(raw_key, value)?;
        }
        Key::ClearCompanyStabilityRationale => {
            row.clear_company_stability_rationale = Some(parse_bool(raw_key, value)?);
        }
        Key::EmploymentStability => {
            row.employment_stability = parse_score(
                value,
                EMPLOYMENT_STABILITY_RANGE_MESSAGE,
                checked_employment_stability,
            )?;
        }
        Key::ClearEmploymentStability => {
            row.clear_employment_stability = Some(parse_bool(raw_key, value)?)
        }
        Key::EmploymentStabilityRationale => {
            row.employment_stability_rationale = parse_nullable_string(raw_key, value)?;
        }
        Key::ClearEmploymentStabilityRationale => {
            row.clear_employment_stability_rationale = Some(parse_bool(raw_key, value)?);
        }
        Key::Archive => row.archive = Some(parse_bool(raw_key, value)?),
        Key::Unarchive => row.unarchive = Some(parse_bool(raw_key, value)?),
        Key::Favorite => row.favorite = Some(parse_bool(raw_key, value)?),
        Key::Unfavorite => row.unfavorite = Some(parse_bool(raw_key, value)?),
        Key::SalaryMin => row.salary_min = parse_salary_amount(raw_key, value)?,
        Key::SalaryMax => row.salary_max = parse_salary_amount(raw_key, value)?,
        Key::NewUrl => row.new_url = Some(parse_identity(raw_key, value)?),
    }
    Ok(())
}

fn parse_identity(key: &str, value: &Value) -> AppResult<String> {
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
        Value::Null => Err(AppError::from(format!(
            "{key} cannot be null; omit it to leave the stored value unchanged"
        ))),
        _ => Err(AppError::from(format!("{key} must be a string"))),
    }
}

fn parse_nullable_string(key: &str, value: &Value) -> AppResult<FieldUpdate<String>> {
    match value {
        Value::Null => Ok(FieldUpdate::Clear),
        Value::String(text) => Ok(FieldUpdate::Set(text.clone())),
        _ => Err(AppError::from(format!("{key} must be a string or null"))),
    }
}

fn parse_bool(key: &str, value: &Value) -> AppResult<bool> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        _ => Err(AppError::from(format!("{key} must be a boolean"))),
    }
}

pub(crate) fn parse_salary_amount(key: &str, value: &Value) -> AppResult<FieldUpdate<i64>> {
    match value {
        Value::Null => Ok(FieldUpdate::Clear),
        Value::Number(number) => {
            let amount = number
                .as_i64()
                .filter(|amount| *amount >= 0)
                .ok_or_else(|| AppError::from(SALARY_BOUNDS_MESSAGE))?;
            Ok(FieldUpdate::Set(amount))
        }
        Value::String(raw) => {
            if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(AppError::from(SALARY_BOUNDS_MESSAGE));
            }
            let amount = raw
                .parse::<i64>()
                .map_err(|_| AppError::from(SALARY_BOUNDS_MESSAGE))?;
            Ok(FieldUpdate::Set(amount))
        }
        _ => Err(AppError::from(format!(
            "{key} must be a non-negative integer or null"
        ))),
    }
}

pub(crate) fn parse_score(
    value: &Value,
    message: &'static str,
    check: fn(i64) -> Result<i64, &'static str>,
) -> AppResult<FieldUpdate<i64>> {
    match value {
        Value::Null => Ok(FieldUpdate::Clear),
        Value::Number(number) => {
            let score = number.as_i64().ok_or_else(|| AppError::from(message))?;
            check(score).map_err(AppError::from)?;
            Ok(FieldUpdate::Set(score))
        }
        Value::String(raw) => {
            if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(AppError::from(message));
            }
            let score = raw.parse::<i64>().map_err(|_| AppError::from(message))?;
            check(score).map_err(AppError::from)?;
            Ok(FieldUpdate::Set(score))
        }
        _ => Err(AppError::from(message)),
    }
}

fn validate_apply_row(row: &ApplyRow) -> AppResult<()> {
    let conflicts = [
        (
            row.appeal.is_present(),
            row.clear_appeal.is_some(),
            "appeal",
            "clearAppeal",
        ),
        (
            row.application_ease.is_present(),
            row.clear_application_ease.is_some(),
            "applicationEase",
            "clearApplicationEase",
        ),
        (
            row.company_stability.is_present(),
            row.clear_company_stability.is_some(),
            "companyStability",
            "clearCompanyStability",
        ),
        (
            row.company_stability_rationale.is_present(),
            row.clear_company_stability_rationale.is_some(),
            "companyStabilityRationale",
            "clearCompanyStabilityRationale",
        ),
        (
            row.company_stability_rationale.is_present(),
            row.clear_company_stability.is_some(),
            "companyStabilityRationale",
            "clearCompanyStability",
        ),
        (
            row.clear_company_stability_rationale.is_some(),
            row.clear_company_stability.is_some(),
            "clearCompanyStabilityRationale",
            "clearCompanyStability",
        ),
        (
            row.employment_stability.is_present(),
            row.clear_employment_stability.is_some(),
            "employmentStability",
            "clearEmploymentStability",
        ),
        (
            row.employment_stability_rationale.is_present(),
            row.clear_employment_stability_rationale.is_some(),
            "employmentStabilityRationale",
            "clearEmploymentStabilityRationale",
        ),
        (
            row.employment_stability_rationale.is_present(),
            row.clear_employment_stability.is_some(),
            "employmentStabilityRationale",
            "clearEmploymentStability",
        ),
        (
            row.clear_employment_stability_rationale.is_some(),
            row.clear_employment_stability.is_some(),
            "clearEmploymentStabilityRationale",
            "clearEmploymentStability",
        ),
        (
            row.description.is_present(),
            row.clear_description.is_some(),
            "description",
            "clearDescription",
        ),
        (
            row.notes.is_present(),
            row.append_note.is_some(),
            "notes",
            "appendNote",
        ),
        (
            row.archive.is_some(),
            row.unarchive.is_some(),
            "archive",
            "unarchive",
        ),
        (
            row.favorite.is_some(),
            row.unfavorite.is_some(),
            "favorite",
            "unfavorite",
        ),
        (
            matches!(row.company_stability, FieldUpdate::Clear),
            matches!(row.company_stability_rationale, FieldUpdate::Set(_)),
            "companyStability",
            "companyStabilityRationale",
        ),
        (
            matches!(row.employment_stability, FieldUpdate::Clear),
            matches!(row.employment_stability_rationale, FieldUpdate::Set(_)),
            "employmentStability",
            "employmentStabilityRationale",
        ),
    ];
    for (left, right, left_name, right_name) in conflicts {
        reject_both(left, right, left_name, right_name)?;
    }

    if let Some(status) = &row.status {
        if !is_job_status(status) {
            return Err(AppError::from(format!(
                "Invalid status '{status}'. Valid statuses: wishlist, applied, interviewing, offer, rejected, withdrawn, closed"
            )));
        }
    }
    check_score(&row.appeal, checked_appeal)?;
    check_score(&row.application_ease, checked_application_ease)?;
    check_score(&row.company_stability, checked_company_stability)?;
    check_score(&row.employment_stability, checked_employment_stability)?;
    if let (FieldUpdate::Set(minimum), FieldUpdate::Set(maximum)) =
        (&row.salary_min, &row.salary_max)
    {
        if minimum > maximum {
            return Err(AppError::from(SALARY_BOUNDS_MESSAGE));
        }
    }
    Ok(())
}

fn check_score(
    value: &FieldUpdate<i64>,
    check: fn(i64) -> Result<i64, &'static str>,
) -> AppResult<()> {
    if let FieldUpdate::Set(score) = value {
        check(*score).map_err(AppError::from)?;
    }
    Ok(())
}

fn reject_both(left: bool, right: bool, left_name: &str, right_name: &str) -> AppResult<()> {
    if left && right {
        Err(AppError::from(format!(
            "Conflicting fields '{left_name}' and '{right_name}'"
        )))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields_of(mapped: MappedUpdate) -> UpdateJobInput {
        match mapped {
            MappedUpdate::Fields(input) => input,
            MappedUpdate::Archive | MappedUpdate::Unarchive => {
                panic!("expected field update, got an archive short-circuit")
            }
        }
    }

    fn map_line(line: &str, existing_notes: Option<&str>) -> MappedUpdate {
        let row = parse_apply_line(line)
            .unwrap_or_else(|err| panic!("parse failed: {err}"))
            .expect("line should be a row");
        input_from_apply_row(&row, existing_notes).unwrap_or_else(|err| panic!("map failed: {err}"))
    }

    #[test]
    fn append_note_matches_update_append_note_and_notes_replace() {
        let appended = fields_of(map_line(
            r#"{"id":"job-1","appendNote":"Screen Friday","status":"interviewing"}"#,
            Some("Existing note"),
        ));
        assert_eq!(appended.status.as_deref(), Some("interviewing"));
        assert_eq!(
            appended.notes,
            Some(Some("Existing note\nScreen Friday".to_string()))
        );
        assert_eq!(appended.is_favorite, None);

        let onto_blank = fields_of(map_line(
            r#"{"id":"job-1","appendNote":"Only note"}"#,
            Some("  "),
        ));
        assert_eq!(onto_blank.notes, Some(Some("Only note".to_string())));

        let missing = fields_of(map_line(r#"{"id":"job-1","appendNote":"Only note"}"#, None));
        assert_eq!(missing.notes, Some(Some("Only note".to_string())));

        let replaced = fields_of(map_line(
            r#"{"id":"job-1","notes":"Replaced"}"#,
            Some("Existing note"),
        ));
        assert_eq!(replaced.notes, Some(Some("Replaced".to_string())));

        let cleared = fields_of(map_line(
            r#"{"id":"job-1","notes":null}"#,
            Some("Existing note"),
        ));
        assert_eq!(cleared.notes, Some(None));
        assert_eq!(cleared.is_favorite, None);

        let both =
            parse_apply_line(r#"{"id":"job-1","notes":"Replaced","appendNote":"Screen Friday"}"#)
                .unwrap_err();
        assert!(both.to_string().contains("appendNote"), "{both}");
    }

    #[test]
    fn aliases_accept_append_note_company_and_snake_case() {
        let expected = Some(Some("Existing note\nScreen Friday".to_string()));
        for key in ["appendNote", "notesAppend", "notes_append", "append_note"] {
            let line = format!(r#"{{"id":"job-1","{key}":"Screen Friday"}}"#);
            let mapped = fields_of(map_line(&line, Some("Existing note")));
            assert_eq!(mapped.notes, expected, "{key}");
            assert_eq!(mapped.is_favorite, None, "{key}");
        }

        for key in ["company", "companyName", "company_name"] {
            let line = format!(r#"{{"target":"job-1","{key}":"Acme"}}"#);
            let mapped = fields_of(map_line(&line, None));
            assert_eq!(mapped.company_name.as_deref(), Some("Acme"), "{key}");
            assert_eq!(mapped.url, None, "{key}");
        }

        let row = parse_apply_line(
            r#"{"url":" https://example.com/jobs/1 ","applied_at":"today","application_ease":"03","clear_appeal":true,"company_stability_rationale":"cash","employment_stability":4,"clear_description":true}"#,
        )
        .unwrap()
        .unwrap();
        let target = apply_row_target(&row).unwrap();
        assert_eq!(target.keys_to_resolve(), vec!["https://example.com/jobs/1"]);
        let mapped = fields_of(input_from_apply_row(&row, None).unwrap());
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert_eq!(mapped.applied_at, Some(Some(today)));
        assert_eq!(mapped.application_ease, Some(Some(3)));
        assert_eq!(mapped.appeal, Some(None));
        assert_eq!(
            mapped.company_stability_rationale,
            Some(Some("cash".to_string()))
        );
        assert_eq!(mapped.employment_stability, Some(Some(4)));
        assert_eq!(mapped.description, Some(None));
        assert_eq!(mapped.url, None);
        assert_eq!(mapped.salary_min, None);
        assert_eq!(mapped.is_favorite, None);

        let duplicate = parse_apply_line(
            r#"{"id":"job-1","appendNote":"Screen Friday","append_note":"other"}"#,
        )
        .unwrap_err();
        assert!(
            duplicate.to_string().contains("appendNote")
                && duplicate.to_string().contains("append_note"),
            "{duplicate}"
        );
    }

    #[test]
    fn delete_and_unknown_keys_are_row_errors() {
        for line in [
            r#"{"id":"job-1","delete":true}"#,
            r#"{"id":"job-1","hardDelete":true}"#,
            r#"{"id":"job-1","hard_delete":false}"#,
            r#"{"url":"https://example.com/j","delete":{"id":"job-1"}}"#,
        ] {
            let err = parse_apply_line(line).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("cannot delete"),
                "line {line} produced {text}"
            );
            assert!(
                !text.to_lowercase().contains("deleted job"),
                "line {line} produced {text}"
            );
        }

        let typo = parse_apply_line(r#"{"id":"job-1","statis":"applied"}"#).unwrap_err();
        assert!(
            typo.to_string().contains("Unknown field 'statis'"),
            "{typo}"
        );

        let bonus = parse_apply_line(r#"{"id":"job-1","bonus":100}"#).unwrap_err();
        assert!(
            bonus.to_string().contains("Unknown field 'bonus'"),
            "{bonus}"
        );

        let canonical =
            parse_apply_line(r#"{"id":"job-1","canonical_url":"https://example.com/jobs/2"}"#)
                .unwrap_err();
        assert!(canonical.to_string().contains("newUrl"), "{canonical}");
    }

    #[test]
    fn new_url_maps_to_update_input_and_url_stays_identity() {
        let mapped = fields_of(map_line(
            r#"{"url":"https://example.com/jobs/1","newUrl":"https://example.com/jobs/2"}"#,
            None,
        ));
        assert_eq!(mapped.url.as_deref(), Some("https://example.com/jobs/2"));

        let snake = fields_of(map_line(
            r#"{"id":"job-1","new_url":" https://example.com/jobs/3 "}"#,
            None,
        ));
        assert_eq!(snake.url.as_deref(), Some("https://example.com/jobs/3"));

        let identity_only = fields_of(map_line(
            r#"{"url":"https://example.com/jobs/1","status":"applied"}"#,
            None,
        ));
        assert_eq!(identity_only.url, None);
    }

    #[test]
    fn salary_bounds_map_aliases_null_and_reject_inverted_ranges() {
        for (min_key, max_key) in [("salaryMin", "salaryMax"), ("salary_min", "salary_max")] {
            let line = format!(r#"{{"id":"job-1","{min_key}":120000,"{max_key}":"180000"}}"#);
            let mapped = fields_of(map_line(&line, None));
            assert_eq!(mapped.salary_min, Some(Some(120000)), "{min_key}");
            assert_eq!(mapped.salary_max, Some(Some(180000)), "{max_key}");
            assert_eq!(mapped.is_favorite, None, "{min_key}");
        }

        let cleared = fields_of(map_line(
            r#"{"id":"job-1","salaryMin":null,"salary_max":null}"#,
            None,
        ));
        assert_eq!(cleared.salary_min, Some(None));
        assert_eq!(cleared.salary_max, Some(None));
        assert_eq!(cleared.is_favorite, None);

        let omitted = fields_of(map_line(r#"{"id":"job-1","status":"applied"}"#, None));
        assert_eq!(omitted.salary_min, None);
        assert_eq!(omitted.salary_max, None);

        let inverted =
            parse_apply_line(r#"{"id":"job-1","salaryMin":200,"salaryMax":100}"#).unwrap_err();
        assert_eq!(inverted.to_string(), SALARY_BOUNDS_MESSAGE);
        let negative = parse_apply_line(r#"{"id":"job-1","salary_min":-1}"#).unwrap_err();
        assert_eq!(negative.to_string(), SALARY_BOUNDS_MESSAGE);
        let decimal = parse_apply_line(r#"{"id":"job-1","salaryMax":1.5}"#).unwrap_err();
        assert_eq!(decimal.to_string(), SALARY_BOUNDS_MESSAGE);

        let duplicate =
            parse_apply_line(r#"{"id":"job-1","salaryMin":1,"salary_min":2}"#).unwrap_err();
        assert!(
            duplicate.to_string().contains("salaryMin")
                && duplicate.to_string().contains("salary_min"),
            "{duplicate}"
        );
    }

    #[test]
    fn favorite_is_explicit_only() {
        let omitted = fields_of(map_line(
            r#"{"id":"job-1","status":"applied","appeal":5}"#,
            Some("note"),
        ));
        assert_eq!(omitted.status.as_deref(), Some("applied"));
        assert_eq!(omitted.appeal, Some(Some(5)));
        assert_eq!(omitted.notes, None);
        assert_eq!(omitted.is_favorite, None);

        let favorite = fields_of(map_line(r#"{"id":"job-1","favorite":true}"#, None));
        assert_eq!(favorite.is_favorite, Some(true));

        let favorite_false = fields_of(map_line(r#"{"id":"job-1","favorite":false}"#, None));
        assert_eq!(favorite_false.is_favorite, Some(false));

        let unfavorite = fields_of(map_line(r#"{"id":"job-1","unfavorite":true}"#, None));
        assert_eq!(unfavorite.is_favorite, Some(false));

        let unfavorite_false = fields_of(map_line(
            r#"{"id":"job-1","unfavorite":false,"status":"closed"}"#,
            None,
        ));
        assert_eq!(unfavorite_false.is_favorite, None);
        assert_eq!(unfavorite_false.status.as_deref(), Some("closed"));

        let both =
            parse_apply_line(r#"{"id":"job-1","favorite":true,"unfavorite":true}"#).unwrap_err();
        assert!(both.to_string().contains("favorite"), "{both}");
    }

    #[test]
    fn conflicting_clears_and_out_of_range_scores_are_row_errors() {
        let appeal =
            parse_apply_line(r#"{"id":"job-1","appeal":4,"clearAppeal":true}"#).unwrap_err();
        assert!(
            appeal.to_string().contains("appeal") && appeal.to_string().contains("clearAppeal"),
            "{appeal}"
        );
        let archive =
            parse_apply_line(r#"{"id":"job-1","archive":true,"unarchive":false}"#).unwrap_err();
        assert!(archive.to_string().contains("unarchive"), "{archive}");

        let cases = [
            (r#"{"id":"job-1","appeal":9}"#, APPEAL_RANGE_MESSAGE),
            (r#"{"id":"job-1","appeal":1.5}"#, APPEAL_RANGE_MESSAGE),
            (
                r#"{"id":"job-1","applicationEase":6}"#,
                APPLICATION_EASE_RANGE_MESSAGE,
            ),
            (
                r#"{"id":"job-1","companyStability":"0"}"#,
                COMPANY_STABILITY_RANGE_MESSAGE,
            ),
            (
                r#"{"id":"job-1","employment_stability":9}"#,
                EMPLOYMENT_STABILITY_RANGE_MESSAGE,
            ),
        ];
        for (line, message) in cases {
            let err = parse_apply_line(line).unwrap_err();
            assert_eq!(err.to_string(), message, "{line}");
        }
    }

    #[test]
    fn identity_keys_blank_lines_and_archive_short_circuit() {
        assert!(parse_apply_line("").unwrap().is_none());
        assert!(parse_apply_line("   \t").unwrap().is_none());

        let document = "\n{\"id\":\"job-1\",\"appendNote\":\"n\"}\n\n[]\n";
        let parsed = parse_apply_jsonl(document);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].line_number, 2);
        assert!(parsed[0].result.is_ok());
        assert_eq!(parsed[1].line_number, 4);
        assert!(parsed[1]
            .result
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("JSON object"));

        let missing = parse_apply_line(r#"{"status":"applied"}"#)
            .unwrap()
            .unwrap();
        assert!(apply_row_target(&missing)
            .unwrap_err()
            .to_string()
            .contains("id, url, or target"));
        assert!(input_from_apply_row(&missing, None).is_err());

        let both =
            parse_apply_line(r#"{"id":"abc","url":"https://example.com/a","status":"closed"}"#)
                .unwrap()
                .unwrap();
        let target = apply_row_target(&both).unwrap();
        assert_eq!(
            target.keys_to_resolve(),
            vec!["abc", "https://example.com/a"]
        );
        let mapped = fields_of(input_from_apply_row(&both, None).unwrap());
        assert_eq!(mapped.status.as_deref(), Some("closed"));
        assert_eq!(mapped.url, None);
        assert_eq!(mapped.is_favorite, None);

        let disagree = parse_apply_line(r#"{"id":"abc","target":"xyz"}"#)
            .unwrap()
            .unwrap();
        assert!(apply_row_target(&disagree)
            .unwrap_err()
            .to_string()
            .contains("disagree"));

        let empty = parse_apply_line(r#"{"id":"  ","status":"applied"}"#).unwrap_err();
        assert!(empty.to_string().contains("cannot be empty"), "{empty}");

        assert!(matches!(
            map_line(r#"{"id":"job-1","archive":true,"status":"applied"}"#, None),
            MappedUpdate::Archive
        ));
        assert!(matches!(
            map_line(r#"{"target":"job-1","unarchive":true}"#, None),
            MappedUpdate::Unarchive
        ));

        let bad_with_archive =
            parse_apply_line(r#"{"id":"job-1","archive":true,"appeal":9}"#).unwrap_err();
        assert_eq!(bad_with_archive.to_string(), APPEAL_RANGE_MESSAGE);
    }
}
