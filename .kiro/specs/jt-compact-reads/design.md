# Design — Compact CLI reads (`jt list` / `jt get` / `jt watches list`)

## Goal

Add opt-in field projection and an `--updated-since` filter to the `jt` CLI so agents can de-dupe and rank from a ~25 KB list instead of a ~252 KB full dump, fix the broken-pipe panic when piping tables to `head`, and make `watches list --json` compact by default. Leave today's unflagged `jt list` and `jt get` payloads unchanged. Do not implement `jt exists` (separate PR).

## Current state (baseline, with code)

### Clap surface — no `--fields`, `--compact`, or `--updated-since`

`ListArgs` already has `--limit`, multi-`--status`, search, date range (`appliedAt` | `postingDate` | `lastCheckedAt`), and stability minimums. It does not project columns.

```rust
// src-tauri/src/cli/args.rs:131-189
#[derive(Debug, Args)]
pub struct ListArgs {
    #[arg(long, value_delimiter = ',', num_args = 1.., help = "...")]
    pub status: Vec<String>,
    // ... company, search, location, date_field, date_from, date_to,
    //     remote, favorites, archived ...
    #[arg(short = 'n', long, help = "Maximum number of jobs to return")]
    pub limit: Option<usize>,
    pub min_company_stability: Option<i64>,
    pub min_employment_stability: Option<i64>,
}

// src-tauri/src/cli/args.rs:191-195
#[derive(Debug, Args)]
pub struct GetArgs {
    #[arg(help = "Job ID (full or prefix) or Job URL")]
    pub target: String,
}

// src-tauri/src/cli/args.rs:485-511
#[derive(Debug, Args)]
pub struct WatchListArgs {
    pub search: Option<String>,
    pub new_only: bool,
    pub dismissed: bool,
    pub all: bool,
    pub provider: Option<String>,
    pub company: Option<String>,
    pub limit: Option<usize>,
}
```

### JSON models — camelCase wire names, nested list items

```rust
// src-tauri/src/models.rs:35-74 (abbreviated)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub company_id: String,
    pub title: String,
    pub url: String,
    pub canonical_url: String,          // wire: canonicalUrl
    pub status: String,
    pub last_check_result: Option<String>, // wire: lastCheckResult
    pub notes: Option<String>,
    pub description: Option<String>,
    pub updated_at: String,             // wire: updatedAt
    pub appeal: Option<i64>,
    pub application_ease: Option<i64>,  // wire: applicationEase
    pub company_stability: Option<i64>, // wire: companyStability
    pub employment_stability: Option<i64>, // wire: employmentStability
    // ... location, favorite, posting_state, etc.
}

// src-tauri/src/models.rs:135-140
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobListItem {
    pub job: Job,
    pub company_name: String,           // wire: companyName
}
```

`jt list --json` therefore emits `[{ "job": { ...full Job including notes/description... }, "companyName": "Acme" }, ...]`.

The GUI already has a slimmer type, but it is **not** sufficient for this CLI:

```rust
// src-tauri/src/models.rs:142-175
/// Compact projection used by the paged Jobs screen. Keep long detail fields
/// such as description, notes, and check results on the detail query only.
pub struct JobSummary { /* id, title, status, ..., updated_at, appeal,
    application_ease, company_stability, employment_stability, location
    — but NO url and NO canonicalUrl */ }
pub struct JobListSummary {
    pub job: JobSummary,
    pub company_name: String,
}
```

Reuse the idea (drop notes / description / lastCheckResult), not the type. Agents need `canonicalUrl` in the compact list so they can de-dupe without `jt get`. The raw `url` is deliberately NOT in the preset (it is usually identical to `canonicalUrl` and costs ~25% of the compact payload); it stays selectable with `--fields url`.

### Handlers serialize the full item and pretty-print it

```rust
// src-tauri/src/cli/handlers.rs:296-306
let mut jobs = list_jobs(conn, filters)?;
if let Some(limit) = args.limit {
    jobs.truncate(limit);
}
if json {
    print_json(&jobs);
} else {
    format_jobs_table(&jobs);
}

// src-tauri/src/cli/handlers.rs:309-319
pub fn handle_get(conn: &Connection, args: GetArgs, json: bool) -> AppResult<()> {
    let job_id = resolve_target_job_id(conn, &args.target)?;
    let detail = get_job_detail(conn, &job_id)?
        .ok_or_else(|| AppError::from(format!("Job with ID {job_id} not found")))?;
    if json { print_json(&detail); } else { format_job_detail(&detail); }
    Ok(())
}

// src-tauri/src/cli/handlers.rs:1021-1029
fn handle_watch_list(conn: &Connection, args: WatchListArgs, json: bool) -> AppResult<()> {
    let positions = load_watch_positions(conn, args)?;
    if json { print_json(&positions); } else { format_watch_positions(&positions); }
    Ok(())
}
```

`print_json` uses `serde_json::to_string_pretty` and `println!`, which panics on a closed pipe:

```rust
// src-tauri/src/cli/output.rs:10-14
pub fn print_json<T: serde::Serialize>(data: &T) {
    if let Ok(json) = serde_json::to_string_pretty(data) {
        println!("{json}");
    }
}

// src-tauri/src/cli/output.rs:115-116 (same pattern at 297-298 for watches)
println!("{table}");
println!("Showing {} job(s).", jobs.len());
```

`JobFilters.date_field` cannot express `updatedAt`:

```rust
// src-tauri/src/jobs/service.rs:745-751
pub fn date_column(field: Option<&str>) -> Option<&'static str> {
    match field {
        Some("appliedAt") => Some("j.applied_at"),
        Some("postingDate") => Some("j.created_at"),
        Some("lastCheckedAt") => Some("j.last_checked_at"),
        _ => None,
    }
}
```

### `jt get <url>` already resolves by canonical URL

Do not reimplement this for `jt exists` in this spec. Reuse as-is for `jt get --compact` / `--fields`.

```rust
// src-tauri/src/cli/handlers.rs:32-62
/// Resolve a user-supplied target (UUID, prefix, or URL) to a job ID.
pub fn resolve_target_job_id(conn: &Connection, target: &str) -> AppResult<String> {
    // 1. Exact ID match
    // 2. Canonical URL exact match via normalize_canonical_url +
    //    SELECT id FROM jobs WHERE canonical_url = ?1
    // 3. Unique ID prefix (LIKE 'prefix%'); error if ambiguous
    // 4. URL substring match on j.url; error if ambiguous
    // else: "No job found matching '{trimmed}'"
}
```

### Watch list default is "non-dismissed", not `--new-only`

```rust
// src-tauri/src/cli/handlers.rs:988-995
if args.dismissed {
    sql.push_str(" AND j.watch_disposition = 'dismissed'");
} else if args.new_only {
    sql.push_str(" AND (j.is_new_from_watch = 1 OR j.watch_disposition = 'new')");
} else if !args.all {
    // Default: only show active discoveries that are new or in review
    sql.push_str(" AND (j.watch_disposition IS NULL OR j.watch_disposition != 'dismissed')");
}
```

Keep this filter semantics. Change only the default **JSON shape**.

### Default `jt` (no subcommand) constructs `ListArgs` by hand

Any new `ListArgs` fields must be added here and in `empty_list_args()` (`handlers.rs` tests around line 1119):

```rust
// src-tauri/src/cli/mod.rs:97-116
None => {
    Commands::List(args::ListArgs {
        status: Vec::new(),
        // ... every field spelled out, no Default impl ...
        min_company_stability: None,
        min_employment_stability: None,
    })
}
```

## Design overview

1. Add `--fields`, `--compact`, and `--updated-since` to `ListArgs`, `GetArgs`, and `WatchListArgs`. Add `--full` to `WatchListArgs` only, so the new compact default can be opted out of.
2. After the existing `list_jobs` / `load_watch_positions` / `get_job_detail` call (filters still run in SQL / Rust as today), project JSON in the CLI layer with:
   - a typed `CliJobCompact` struct for the preset (guarantees the required keys, including both stability scores and `canonicalUrl`);
   - a `project_fields` helper over `serde_json::Value` for arbitrary `--fields`.
3. Add `updated_since: Option<String>` to `JobFilters` and a `j.updated_at >= ?` predicate in `job_filter_sql`. Parse and validate the flag in the CLI the way invalid `--status` / `--date-field` are already rejected (nonzero exit, no rows).
4. Replace `println!` in CLI output helpers with a write that treats `ErrorKind::BrokenPipe` as exit 0.
5. Update `AGENTS.md` and `README.md`. Prefer `--compact` for agents; keep unflagged `jt list --json` as the full pretty-printed payload.

Projection happens **after** fetch, not by changing `list_jobs` SQL in this spec, so IPC and the GUI stay untouched. `--limit` and existing filters continue to apply first.

## Compact field set and JSON shape

Flat Projected_Object (not nested under `job`):

```json
{
  "id": "…",
  "companyName": "Acme",
  "title": "Staff Engineer",
  "status": "wishlist",
  "canonicalUrl": "https://boards.greenhouse.io/acme/jobs/123",
  "appeal": 4,
  "applicationEase": 3,
  "companyStability": 4,
  "employmentStability": 5,
  "updatedAt": "2026-11-27T20:00:00-08:00"
}
```

Watch compact objects also include `"watchDisposition"` and `"source"`. Unscored scores are `null`, never omitted.

`--fields` uses the same flat keys. Accepted aliases: `company` → `companyName`; snake_case of every Compact_Preset key; `job.id` / `job.canonicalUrl` / etc.

## Proposed Rust

### Clap flags

```rust
// Add to ListArgs, GetArgs, and WatchListArgs (GetArgs has no updated_since need
// for a single row, but accepting it and ignoring it is unnecessary — omit on get).

/// Shared by list / get / watches list. Keep the names identical so --help matches.
#[derive(Debug, Args)]
pub struct ProjectionArgs {
    #[arg(
        long,
        value_delimiter = ',',
        num_args = 1..,
        value_name = "FIELDS",
        help = "JSON keys to include (camelCase). Applies to --json only. \
                Example: id,companyName,title,status,canonicalUrl"
    )]
    pub fields: Vec<String>,

    #[arg(
        long,
        help = "JSON compact preset: id, companyName, title, status, \
                canonicalUrl, appeal, applicationEase, companyStability, \
                employmentStability, updatedAt (plus watchDisposition, source on watches list). \
                Omits notes, description, and lastCheckResult"
    )]
    pub compact: bool,
}

// On ListArgs and WatchListArgs only:
#[arg(
    long,
    value_name = "ISO",
    help = "Only jobs with updatedAt >= ISO date or datetime (YYYY-MM-DD or full ISO-8601)"
)]
pub updated_since: Option<String>,

// On WatchListArgs only:
#[arg(
    long,
    conflicts_with_all = ["compact", "fields"],
    help = "Emit the full nested job object (legacy jt watches list --json shape)"
)]
pub full: bool,
```

`run_cli`'s default `Commands::List(...)` and `empty_list_args()` must initialize `fields: Vec::new()`, `compact: false`, `updated_since: None`.

### Slim struct + field-projection helper

```rust
// Suggested location: src-tauri/src/cli/output.rs (or a new src-tauri/src/cli/project.rs)

use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::error::{AppError, AppResult};
use crate::models::JobListItem;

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

pub const COMPACT_WATCH_FIELDS: &[&str] = &["watchDisposition", "source"];

/// Typed compact row so the preset cannot silently drop a required score or URL.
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
            watch_disposition: include_watch_keys.then(|| job.watch_disposition.clone()).flatten(),
            source: include_watch_keys.then(|| job.source.clone()),
        }
    }
}

fn canonical_field_name(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix("job.").unwrap_or(trimmed);
    match trimmed {
        "id" => Some("id"),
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
        "watchDisposition" | "watch_disposition" => Some("watchDisposition"),
        "source" => Some("source"),
        "notes" => Some("notes"),
        "description" => Some("description"),
        "lastCheckResult" | "last_check_result" => Some("lastCheckResult"),
        "events" => Some("events"),
        "attached" => Some("attached"),
        "location" => Some("location"),
        "appliedAt" | "applied_at" => Some("appliedAt"),
        "isFavorite" | "is_favorite" => Some("isFavorite"),
        "postingState" | "posting_state" => Some("postingState"),
        "companyId" | "company_id" => Some("companyId"),
        // Extend with remaining Job / JobDetail camelCase keys as needed so
        // --fields can opt into any existing JSON key. Unknown names error.
        _ => None,
    }
}

/// Flatten a JobListItem Value into a single object: companyName plus all job keys.
pub fn flatten_list_item(item: &JobListItem) -> AppResult<Map<String, Value>> {
    let mut value = serde_json::to_value(item).map_err(|e| AppError::from(e.to_string()))?;
    let mut flat = Map::new();
    if let Value::Object(mut root) = value {
        if let Some(Value::Object(job)) = root.remove("job") {
            flat.extend(job);
        }
        if let Some(name) = root.remove("companyName") {
            flat.insert("companyName".into(), name);
        }
    }
    Ok(flat)
}

pub fn project_fields(flat: &Map<String, Value>, fields: &[String]) -> AppResult<Value> {
    if fields.is_empty() {
        return Err(AppError::from("--fields requires at least one field name"));
    }
    let mut out = Map::new();
    let mut seen = std::collections::HashSet::new();
    for raw in fields {
        let Some(name) = canonical_field_name(raw) else {
            return Err(AppError::from(format!(
                "Unknown field '{raw}'. Valid examples: {} (aliases: company, snake_case, job.id)",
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

pub fn print_projected_list(items: &[JobListItem], fields: &[String], compact: bool, watches: bool) -> AppResult<()> {
    if compact && fields.is_empty() {
        let rows: Vec<CliJobCompact> = items
            .iter()
            .map(|item| CliJobCompact::from_list_item(item, watches))
            .collect();
        print_json_handling_pipe(&rows)?;
        return Ok(());
    }
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        let flat = flatten_list_item(item)?;
        rows.push(project_fields(&flat, fields)?);
    }
    print_json_handling_pipe(&rows)?;
    Ok(())
}
```

Wire this at the end of `handle_list` / `handle_watch_list` instead of always calling `print_json(&jobs)`. For `handle_get`, flatten `detail.job` + `company.name` as `companyName`, and only include `events` / `attached` when those field names are requested.

Default `watches list --json` should call the compact path unless `--full` is set. `jt list --json` should **not** default to compact.

### `--updated-since` filter

```rust
// JobFilters (src-tauri/src/jobs/service.rs:410): add
pub updated_since: Option<String>, // already-normalized lower bound

// In job_filter_sql, AND:
//   j.updated_at >= ?
// with the bound string.

// CLI validation in handle_list (same style as date_field rejection at handlers.rs:244-251):
fn parse_updated_since(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    // Accept YYYY-MM-DD (use as start bound, same idea as date_from_boundary)
    // or a full ISO-8601 datetime. Reject empty / garbage with a named error.
    // Do not invent a new --date-field=updatedAt on the existing date range API.
    todo!("parse and validate")
}
```

Watch listing builds its own SQL in `load_watch_positions`; add the same `j.updated_at >= ?` predicate there when the flag is set, rather than routing watches through `list_jobs`.

### Broken pipe

```rust
// src-tauri/src/cli/output.rs
use std::io::{self, ErrorKind, Write};

pub fn write_stdout_line(s: &str) -> io::Result<()> {
    let mut out = io::stdout();
    match writeln!(out, "{s}") {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => std::process::exit(0),
        Err(err) => Err(err),
    }
}

pub fn print_json<T: serde::Serialize>(data: &T) {
    if let Ok(json) = serde_json::to_string_pretty(data) {
        let _ = write_stdout_line(&json);
    }
}

pub fn print_json_handling_pipe<T: serde::Serialize>(data: &T) -> crate::error::AppResult<()> {
    let json = serde_json::to_string_pretty(data)
        .map_err(|e| crate::error::AppError::from(e.to_string()))?;
    write_stdout_line(&json).map_err(Into::into)
}
```

Replace `println!("{table}")` and the "Showing N job(s)." lines the same way. Pretty-print can stay for `--compact` (11 keys × 139 rows should stay under ~25 KB even pretty-printed). If a measurement after implementation exceeds 25 KB, switch `--json --compact` / `--fields` to minified `to_string` only — do not change unflagged `jt list --json` formatting.

## Testing (match existing CLI test style)

Follow `src-tauri/src/cli/mod.rs` (`Cli::try_parse_from`, `parse_command` / `list_args` helpers) and `handlers.rs` in-memory `migrate` fixtures.

```rust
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
            assert!(args.compact);
            assert_eq!(args.updated_since.as_deref(), Some("2026-11-01"));
            assert!(args.fields.is_empty());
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
                args.fields,
                vec!["id".to_string(), "canonicalUrl".to_string(), "appeal".to_string()]
            );
        }
        _ => panic!("Expected List command"),
    }
}

#[test]
fn project_fields_keeps_required_compact_keys_and_drops_notes() {
    // Build a JobListItem with long notes + description + last_check_result,
    // run flatten + compact, and assert the JSON has exactly COMPACT_FIELDS,
    // includes canonicalUrl / applicationEase / both stability scores,
    // and does not contain "notes", "description", or "lastCheckResult".
}

#[test]
fn project_fields_rejects_unknown_name() {
    // project_fields(..., &["notARealField".into()]) is Err and mentions the name.
}

#[test]
fn handle_list_updated_since_filters_and_rejects_garbage() {
    // In-memory migrate fixture (see handle_list_rejects_invalid_status_and_emits_no_rows
    // in handlers.rs:1148). Insert two jobs with different updated_at values.
    // --updated-since in the middle returns only the newer one.
    // --updated-since "nope" returns Err and no rows.
}

#[test]
fn watches_list_json_defaults_to_compact_and_full_restores_nested_job() {
    // parse --full; compact default path does not nest under "job".
}

#[test]
fn write_stdout_line_treats_broken_pipe_as_success() {
    // Unit-test the ErrorKind::BrokenPipe branch (a Cursor/pipe integration
    // check: `jt list | true` / closing writer must not panic). Use a helper
    // that accepts a generic Write so the test can inject a BrokenPipe error
    // without spawning a process, then keep one `#[ignore]` or CLI smoke if
    // useful: `jt list | head -n 1` exits 0.
}
```

No Vitest changes are required; this is Rust CLI only. If a desktop snapshot mentions CLI help text, leave it alone.

## Documentation

Update the "Commands agents actually use" table in `AGENTS.md` (lines 47–63 today) and the README "CLI / Terminal Usage" section (~line 154). Recommended agent read path:

```bash
jt list --json --compact
jt list --json --fields id,canonicalUrl,status,updatedAt --updated-since 2026-11-01
jt watches list --new-only --json          # compact by default after this change
jt watches list --json --full              # legacy nested payload
jt get <id_or_url> --json --compact
```

State clearly that unflagged `jt list --json` is unchanged, and that `jt exists <url>` shipped separately (PR #11).

## Risks and compatibility

- **Watches JSON default change** is the only deliberate breaking change. Mitigate with `--full` and an `AGENTS.md` callout.
- **`ListArgs` literal sites** (`run_cli`, `empty_list_args`) will fail to compile until updated — do that in the first task.
- **Pretty-print whitespace** is part of the 252 KB baseline; projection, not minification, is the main win.
- **Do not race `jt exists`**: no new subcommand, no changes to `resolve_target_job_id`.


## Key ordering for `--fields`

`src-tauri/Cargo.toml` currently declares `serde_json = "1"` without `preserve_order`, so `serde_json::Map` is a `BTreeMap` and projected objects serialize alphabetically. To emit keys in the order the user passed to `--fields` (and the documented compact order), enable the feature:

```toml
serde_json = { version = "1", features = ["preserve_order"] }
```

This switches `Map` to `IndexMap`; existing pretty output for unflagged commands keeps struct field order (derive-based `Serialize` is unaffected), but any code that builds `Map`/`json!` objects will now keep insertion order instead of sorting — check snapshot-style tests that assumed alphabetical keys.
