# Design — One-pass and batch `jt add`

## Overview

Make adding keepers during a hunt one call: single-URL `jt add` can set appeal, application ease, and salary at create time, and `jt add --file <jsonl|->` (short `-F`) adds many jobs with one transaction, one rotated pre-write backup, one CSV refresh, duplicate skipping, optional scrape skipping, dry-run, and a per-row JSON summary. Keep today's single-URL `jt add` output unchanged when the new flags are omitted. Never auto-favorite. Do not change `jt update`, `jt apply`, list filters, or `cli/project.rs`. Salary flags, `--created-since`, `postingDate`, and `lastCheckStatus` have already landed; this design only consumes them.

Line numbers below were re-checked against the tree that already has salary on `jt update` / `jt apply`. Re-check them again if those files move.

## Architecture

Batch add reads and parses the file before SQLite opens, resolves metadata before taking a write lock, then inserts inside one `BEGIN IMMEDIATE`. Single add stays on `handle_add` and only gains an outer savepoint when a score or salary flag is set.

```mermaid
flowchart TD
  parse[Read and parse JSONL] --> empty{Any JSON object?}
  empty -->|no| noop[Exit 0, no database]
  empty -->|yes| early{Failed row and not continue-on-error?}
  early -->|yes| skip[not_applied summary, no transaction]
  early -->|no| meta[Resolve metadata, no write lock]
  meta --> dry{Dry run?}
  dry -->|yes| planned[planned summary, no writes]
  dry -->|no| txn[BEGIN IMMEDIATE and re-check duplicates]
  txn --> backup[pre_write_backup if any row will insert]
  backup --> rows[Per-row savepoint: create, update_job, favorite]
  rows --> mode{continue-on-error?}
  mode -->|no, and a row failed| rollback[ROLLBACK, keep backup, added 0]
  mode -->|yes, or all rows ok| commit[COMMIT and one CSV refresh]
```

## Components and Interfaces

- `AddArgs` in `src-tauri/src/cli/args.rs` gains the score, salary, and batch flags. `cli/mod.rs` reads the file before `open_cli_connection_for_command` when `--file` is set, matching `jt apply`.
- `handle_add` in `handlers.rs` keeps Single_Add. When appeal, ease, or salary is set, it opens `SAVEPOINT add_with_scores`, calls `create_job_from_url_with_careers`, then `update_job`, and rolls the outer savepoint back on either error.
- New `src-tauri/src/cli/add_batch.rs` parses JSONL, plans duplicates and metadata, and runs the batch transaction. It may call `pub(crate)` parsers from `apply.rs`. It must not change `jt apply` results.
- `pre_write_backup` becomes `pub(crate)` with the same signature. Batch add calls it, not `backup_db_once` on the writer. Inside a write transaction it already opens a separate read-only connection.
- Inserts go through `create_job_from_url_with_careers`, score and salary writes through `update_job`, and an explicit favorite through `set_job_favorite`. No new SQLite tables and no Tauri IPC changes.

## Data Models

`AddRow` is the parsed JSONL object: required `url`, optional title, company, status, applied date, notes, description, location, appeal, application ease, salary bounds, and favorite. Salary and scores are `Option<i64>` after validation. JSON `null` never becomes a clear.

`AddBatchSummary` is the `--json` object: `dryRun`, `backupPath`, `added` (committed inserts only), `skipped` (`exists` plus `duplicate_in_file`), `failed` (count of `ok: false`, including `not_applied`), and `results`.

`AddRowResult` is one element of `results`: `ok`, `line` (Source_Line), `url`, `outcome` (`added`, `planned`, `exists`, `duplicate_in_file`, `failed`, `not_applied`), `id`, `status`, `title`, `companyName`, `watchDisposition` when an existing watch row has one, and `error` when `ok` is false.

No schema change. New jobs still get `source = 'manual'`, `is_favorite = 0` unless favorite was explicit, and null appeal, ease, and salary until `update_job` sets them.

## Current state (baseline, with code)

### `AddArgs`: one required URL, no score or salary flags

```rust
// src-tauri/src/cli/args.rs:129-130
    #[command(name = "add", about = "Add a job posting by URL (with auto-scraping)")]
    Add(AddArgs),

// src-tauri/src/cli/args.rs:340-375
#[derive(Debug, Args)]
pub struct AddArgs {
    #[arg(help = "Posting URL to track (e.g. Greenhouse, Lever, Ashby, or company careers URL)")]
    pub url: String,

    #[arg(short = 't', long, help = "Job title (auto-detected if omitted)")]
    pub title: Option<String>,

    #[arg(short = 'c', long, help = "Company name (auto-detected if omitted)")]
    pub company: Option<String>,

    #[arg(long, default_value = "wishlist",
        help = "Initial status (wishlist, applied, interviewing, offer, etc.)")]
    pub status: String,

    #[arg(long,
        help = "Date applied (e.g. 'today' or '2026-08-23'). Sets status to 'applied' if status was wishlist")]
    pub applied_at: Option<String>,

    #[arg(long, help = "Initial notes or referral info")]
    pub notes: Option<String>,
    #[arg(long, help = "Initial job description")]
    pub description: Option<String>,
    #[arg(short = 'l', long, help = "Location (e.g. Remote, San Francisco, CA)")]
    pub location: Option<String>,
    #[arg(short = 'f', long, help = "Mark as favorite")]
    pub favorite: bool,
}
```

For comparison, `UpdateArgs` parses scores like this:

```rust
// src-tauri/src/cli/args.rs:441-447
    #[arg(
        long,
        conflicts_with = "clear_appeal",
        value_parser = clap::value_parser!(i64).range(1..=5),
        help = "Overall appeal from 1 (least appealing) to 5 (most appealing)"
    )]
    pub appeal: Option<i64>,
```

### `handle_add`: always fetches metadata, creates, favorites, syncs CSV once

```rust
// src-tauri/src/cli/handlers.rs:618-700 (abbreviated)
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

    let (mut job, company) = create_job_from_url_with_careers(
        conn, url, &resolved_title, resolved_company.as_deref(), Some(status),
        applied_date.as_deref(), args.notes.as_deref(), resolved_description.as_deref(),
        resolved_location.as_deref(), None,
    )?;

    if args.favorite {
        let _ = set_job_favorite(conn, &job.id, true);
        job.is_favorite = true;
    }

    sync_csv_after_mutation(conn, paths);

    if json {
        let out = json!({ "job": job, "company": company });
        print_raw_json(&out);
    } else if !quiet { /* ✓ Added job: ... */ }
    Ok(())
}

// src-tauri/src/cli/handlers.rs:702-717
async fn resolve_add_metadata_with<F, Fut>(url: &str, title: Option<&str>, fetch: F) -> ...
where ...
{
    let metadata = fetch().await.ok();   // network fetch runs even when title AND company were given
    let title = title
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| crate::jobs::service::title_from_metadata(url, metadata.as_ref()));
    (metadata, title)
}
```

Dispatch reads the file-independent path and opens SQLite first:

```rust
// src-tauri/src/cli/mod.rs:229-232
        Commands::Add(args) => {
            let mut conn = open_cli_connection_for_command(&paths, json, quiet)?;
            handlers::handle_add(&mut conn, &paths, args, json, quiet).await?;
        }
```

The existing test literal `add_args` (`cli/mod.rs:871`) constructs every `AddArgs` field, so new fields must be added there.

### Create path: duplicate check, `source = 'manual'`, `created` event, own savepoint

```rust
// src-tauri/src/jobs/service.rs:212-213 (inside create_job_from_url_with_careers)
    conn.execute_batch("SAVEPOINT job_create")
        .map_err(map_sqlite)?;

// src-tauri/src/jobs/service.rs:251-262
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
```

The INSERT (`service.rs:281-303`) sets `source = 'manual'`, `is_new_from_watch = 0`, `watch_disposition = NULL`, `is_favorite = 0`, and does not set `appeal`, `application_ease`, `salary_min`, or `salary_max`. `jobs.canonical_url` is UNIQUE (`jobs_canonical_url_uidx`), and watch discoveries live in the same `jobs` table, so adding a URL that a watch already discovered hits this duplicate error.

### Score and salary validation already exist in `update_job`

```rust
// src-tauri/src/jobs/service.rs:1896-1905
    let salary_min = updates.salary_min.unwrap_or(existing.salary_min);
    let salary_max = updates.salary_max.unwrap_or(existing.salary_max);
    if salary_min.is_some_and(|value| value < 0)
        || salary_max.is_some_and(|value| value < 0)
        || matches!((salary_min, salary_max), (Some(minimum), Some(maximum)) if minimum > maximum)
    {
        return Err(AppError::from(
            "Salary must use non-negative USD amounts with minimum no greater than maximum",
        ));
    }
```

`UpdateJobInput.salary_min` / `salary_max` (`service.rs:1626-1630`) are `Option<Option<i64>>` and already writable through `update_job`, even though no CLI flag sets them on `master` yet. Schema checks: `appeal` and `application_ease` are `CHECK (... BETWEEN 1 AND 5)`-style, `salary_min` / `salary_max` are `CHECK (... >= 0)`.

### `jt apply` JSONL conventions to mirror

```rust
// src-tauri/src/cli/apply.rs:348-366 (excerpt of lookup_key)
        "appliedAt" | "applied_at" => Key::AppliedAt,
        ...
        "company" | "companyName" | "company_name" => Key::CompanyName,
        "appeal" => Key::Appeal,
        ...
        "applicationEase" | "application_ease" => Key::ApplicationEase,

// src-tauri/src/cli/apply.rs:518-528
fn parse_score(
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
```

On this tree, `jt apply` accepts `salaryMin` / `salary_min` and `salaryMax` / `salary_max` through private `parse_salary_amount` (`apply.rs`). JSON `null` clears a bound. A JSON integer or a digit-only string is accepted. Floats, negatives, signs, and an inverted min/max produce `SALARY_BOUNDS_MESSAGE`. `parse_score` accepts the same integer or digit-string grammar and uses `null` to clear. Batch add copies that numeric grammar but rejects `null` instead of clearing, because a new job has nothing to clear. `parse_salary_bound` in `args.rs` is the clap parser `jt update --salary-min` already uses; Single_Add must use it too.

### Batch machinery to reuse from `jt apply`

```rust
// src-tauri/src/cli/handlers.rs:724-728
pub fn handle_apply(paths: &DataPaths, args: ApplyArgs, json: bool, quiet: bool) -> AppResult<()> {
    let text = read_apply_text(&args.file)?;          // file/stdin read before SQLite opens
    let conn = super::open_cli_connection_for_command(paths, json, quiet)?;
    apply_text(&conn, paths, &text, &args, json, quiet)
}

// src-tauri/src/cli/handlers.rs:922-946 — pre_write_backup(conn, paths, no_backup)
//   skips when no_backup; uses a separate read-only reader if a write txn is open;
//   calls backup_db_once.

// src-tauri/src/cli/handlers.rs:779-782
pub(crate) fn backup_db_once(conn: &Connection, paths: &DataPaths) -> AppResult<PathBuf> {
    // online-backup snapshot into <data_dir>/backups/job-tracker-<UTC stamp>.db,
    // then removes older CLI backups so only the newest remains.
```

```rust
// src-tauri/src/cli/handlers.rs:972-994 — envelope to mirror
struct BatchSummary {
    dry_run: bool,
    backup_path: Option<String>,
    applied: usize,
    failed: usize,
    results: Vec<BatchRowResult>,
}
struct BatchRowResult {
    ok: bool,
    target: String,
    id: Option<String>,
    status: Option<String>,
    title: Option<String>,
    company_name: Option<String>,
    error: Option<String>,
}
```

`emit_batch` (`handlers.rs`) counts `failed` from `!row.ok` and returns `AppError::coded(BATCH_UPDATE_FAILED_CODE, "summary", ...)` when `failed > 0`, which tells `main` not to print a second error object. `pre_write_backup` is private and, when the caller is already inside a write transaction, opens a separate read-only connection before `backup_db_once`. Batch add calls that function; it does not call `backup_db_once` on the writer. A rolled-back `jt apply` batch still keeps the pre-write snapshot. Batch add does the same. `mark_rolled_back` rewrites previously ok rows to `ok: false` with `rolled back because a later row failed: ...`. Batch add uses that sentence for `not_applied` rows after a transaction rollback.

## Proposed design

### 1. `AddArgs` additions

```rust
// src-tauri/src/cli/args.rs — AddArgs
    #[arg(
        required_unless_present = "file",
        help = "Posting URL to track (e.g. Greenhouse, Lever, Ashby, or company careers URL)"
    )]
    pub url: Option<String>,

    #[arg(long, value_parser = clap::value_parser!(i64).range(1..=5),
        help = "Overall appeal from 1 (least appealing) to 5 (most appealing)")]
    pub appeal: Option<i64>,

    #[arg(long, value_parser = clap::value_parser!(i64).range(1..=5),
        help = "How easy the application is, from 1 (hardest) to 5 (easiest)")]
    pub application_ease: Option<i64>,

    #[arg(long, value_name = "USD", value_parser = parse_salary_bound,
        help = "Minimum annual salary in USD. Same parser and error as jt update --salary-min")]
    pub salary_min: Option<i64>,

    #[arg(long, value_name = "USD", value_parser = parse_salary_bound,
        help = "Maximum annual salary in USD. Same parser and error as jt update --salary-max")]
    pub salary_max: Option<i64>,

    #[arg(short = 'F', long = "file", value_name = "PATH",
        help = "Batch mode: JSONL file of jobs to add, or - for stdin")]
    pub file: Option<PathBuf>,

    #[arg(long = "dry-run", requires = "file", help = "Batch only: plan without writing")]
    pub dry_run: bool,
    #[arg(long = "continue-on-error", requires = "file",
        help = "Batch only: keep adding later rows after a failed row")]
    pub continue_on_error: bool,
    #[arg(long = "no-backup", requires = "file",
        help = "Batch only: skip the one pre-write copy of the full database")]
    pub no_backup: bool,
    #[arg(long = "skip-scrape", requires = "file",
        help = "Batch only: never fetch posting pages; use row values and URL-guess fallbacks")]
    pub skip_scrape: bool,
```

Also add `conflicts_with = "file"` to `url`, `title`, `company`, `status`, `applied_at`, `notes`, `description`, `location`, `favorite`, and the four new flags. Note `status` has `default_value = "wishlist"`; use `conflicts_with` on the single-add flags only if clap treats a defaulted value as present — verify with a parse test, and otherwise reject mixed usage in `handle_add` before any work.

### 2. Single_Add with scores

```rust
// src-tauri/src/cli/handlers.rs — inside handle_add, after resolving metadata/status
if let Some(file) = args.file.clone() {
    return super::add_batch::handle_add_batch(paths, file, &args, json, quiet).await;
}
let url = args.url.as_deref().map(str::trim).unwrap_or("");
// ... existing flow unchanged until the create ...

let extras = AddExtras {
    appeal: args.appeal,
    application_ease: args.application_ease,
    salary_min: args.salary_min,
    salary_max: args.salary_max,
};
// Individual flags already went through parse_salary_bound. This only checks min <= max.
if let Err(error) = extras.validate() {
    return Err(error);
}

let scored = !extras.is_empty();
if scored {
    conn.execute_batch("SAVEPOINT add_with_scores")?;
}
// Do not use `?` here. A create error must release the outer savepoint first.
// create_job and update_job already open nested SAVEPOINT job_create / job_update.
let created = create_job_from_url_with_careers(conn, url, /* existing args */);
let (mut job, company) = match created {
    Ok(pair) => pair,
    Err(error) => {
        if scored {
            let _ = conn.execute_batch("ROLLBACK TO add_with_scores; RELEASE add_with_scores");
        }
        return Err(error);
    }
};
if scored {
    match update_job(conn, &job.id, extras.to_update_input()) {
        Ok(detail) => {
            job = detail.job;
            conn.execute_batch("RELEASE add_with_scores")?;
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK TO add_with_scores; RELEASE add_with_scores");
            return Err(error);
        }
    }
}
if args.favorite {
    // Today's behavior: ignore the error and still report the job as favorite.
    let _ = set_job_favorite(conn, &job.id, true);
    job.is_favorite = true;
}
// existing CSV sync and output unchanged
```

When no new flag is given, `scored` is false and the code path does not open `add_with_scores` and does not call `update_job`. Favorite handling stays the swallow-and-report-favorite behavior above.

### 3. New module `src-tauri/src/cli/add_batch.rs`

```rust
//! `jt add --file`: batch add from JSONL. Parsing and planning live here so
//! `apply.rs` (owned by the separate salary PR) does not need edits.

#[derive(Debug, Clone, Default)]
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

pub fn parse_add_line(line: &str) -> AppResult<Option<AddRow>> { /* object only; unknown key => Err */ }

#[derive(Debug)]
struct PlannedAdd {
    line: usize,
    row: AddRow,
    canonical_url: Option<String>,
    resolved_title: String,
    resolved_company: Option<String>,
    resolved_description: Option<String>,
    resolved_location: Option<String>,
    status: String,
    applied_at: Option<String>,
    parse_error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AddBatchSummary {
    dry_run: bool,
    backup_path: Option<String>,
    added: usize,
    skipped: usize,
    failed: usize,
    results: Vec<AddRowResult>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AddRowResult {
    ok: bool,
    line: usize,
    url: String,
    outcome: &'static str, // added | planned | exists | duplicate_in_file | failed | not_applied
    id: Option<String>,
    status: Option<String>,
    title: Option<String>,
    company_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    watch_disposition: Option<String>,
    error: Option<String>,
}
```

Row key aliases (same style as `apply.rs::lookup_key`): `company` | `companyName` | `company_name`; `appliedAt` | `applied_at`; `applicationEase` | `application_ease`; `salaryMin` | `salary_min`; `salaryMax` | `salary_max`. Scores and salary accept a JSON integer or a digit-only string, using the same grammar as `parse_score` and `parse_salary_amount`. JSON `null` is a row error for those fields, not a clear. Floats, negatives, signs, and an inverted min/max are row errors with `SALARY_BOUNDS_MESSAGE` for salary. Duplicate aliases of one field (`salaryMin` plus `salary_min`) are a row error, same as `jt apply`. Whitespace-only lines are skipped. `line` is the Source_Line, so a blank line still advances the number.

### 4. Batch flow

```text
1. Read Add_File (or stdin) BEFORE opening SQLite            (like handle_apply)
2. Parse every line. Blank and whitespace-only lines are skipped.
   Parse errors are recorded per Source_Line and do not stop the parser.
3. If the file has no JSON objects: emit added/skipped/failed 0, exit 0.
   Do not open SQLite, do not back up, do not refresh the CSV.
4. If --continue-on-error is omitted and any row is already failed:
   emit the bad rows as failed and every other valid row as not_applied
   (ok false, error "not applied because another row failed: ...").
   Do not open SQLite, do not back up, do not refresh the CSV. Exit nonzero.
5. Open SQLite.
6. Pre-check duplicates read-only by canonical_url; mark exists / duplicate_in_file.
   A URL that fails canonical normalization is failed.
   If that produced a new failure and --continue-on-error is omitted, use step 4.
7. Resolve metadata only for rows that will be inserted. Skip the network fetch when
   the row has non-blank title AND company, or when --skip-scrape is set
   (then guess_title_from_url / Unknown company). A failed fetch is not a row error:
   Single_Add's .ok() fallback still applies. No write transaction is open here.
8. If --dry-run: emit planned / exists / duplicate_in_file / failed. Write nothing.
9. BEGIN IMMEDIATE
10. Re-check duplicates. A create that still returns "already tracked" becomes exists,
    not failed.
11. If no row will be inserted: ROLLBACK. No backup, no CSV refresh.
12. Otherwise, unless --no-backup: pre_write_backup (separate read-only connection).
    A backup failure aborts before any insert and leaves the previous snapshot.
13. For each insertable row, in file order:
      SAVEPOINT add_row
        create_job_from_url_with_careers(...)   // nested SAVEPOINT job_create
        if scores/salary: update_job(...)       // nested SAVEPOINT job_update
        if favorite == Some(true): set_job_favorite(...)?
           // propagate the error; do not swallow it the way Single_Add does
      RELEASE add_row
      on error: ROLLBACK TO add_row; RELEASE add_row
    All-or-nothing: first failure rolls back the outer transaction, sets added to 0,
    marks rows that had been inserted as not_applied (ok false,
    error "rolled back because a later row failed: ..."), keeps the backup, and
    does not refresh the CSV.
    --continue-on-error: keep going. Later rows still run.
14. COMMIT only if the outer transaction is still open.
15. If at least one insert committed: sync_csv_after_mutation once.
16. Emit summary. failed is the count of results with ok false, including not_applied.
    added is committed inserts only. skipped is exists + duplicate_in_file.
    Exit nonzero when failed > 0, using BATCH_UPDATE_FAILED_CODE.
```

Duplicate lookup (same as the create path):

```rust
fn existing_job_for_url(conn: &Connection, canonical: &str) -> AppResult<Option<(String, String, Option<String>)>> {
    conn.query_row(
        "SELECT id, status, watch_disposition FROM jobs WHERE canonical_url = ?1",
        params![canonical],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()
    .map_err(map_sqlite)
}
```

Race safety: if the in-transaction create still returns `A job with this URL is already tracked`, convert that row to `exists` instead of `failed`.

### 5. Example summary

```json
{
  "dryRun": false,
  "backupPath": "/Users/.../backups/job-tracker-2026-12-11T18-00-00Z.db",
  "added": 2,
  "skipped": 1,
  "failed": 0,
  "results": [
    {"ok": true, "line": 1, "url": "https://jobs.ashbyhq.com/acme/1", "outcome": "added", "id": "…", "status": "wishlist", "title": "Data Engineer", "companyName": "Acme", "error": null},
    {"ok": true, "line": 2, "url": "https://boards.greenhouse.io/beta/jobs/2?utm_source=x", "outcome": "exists", "id": "…", "status": "wishlist", "title": "…", "companyName": "Beta", "watchDisposition": "new", "error": null},
    {"ok": true, "line": 3, "url": "https://jobs.lever.co/gamma/3", "outcome": "added", "id": "…", "status": "applied", "title": "…", "companyName": "Gamma", "error": null}
  ]
}
```

## Error handling

- A bad Single_Add score is a clap range error before any write. A bad Single_Add salary flag is `parse_salary_bound`'s `SALARY_BOUNDS_MESSAGE` before any write. An inverted pair is the same message, checked before `SAVEPOINT add_with_scores`. A create or `update_job` failure rolls that savepoint back and returns the error. No job row remains, and the CSV is not refreshed.
- Single_Add still swallows a `set_job_favorite` error and still reports the job as added and favorite.
- Batch parse, type, alias, status, score, salary, `null`, and canonical-URL errors are per-row `failed` results. They do not stop the parser.
- Without `--continue-on-error`, any `failed` row known before `BEGIN IMMEDIATE` skips the transaction, the backup, and the CSV refresh. Other valid rows are `not_applied` with `not applied because another row failed: ...`.
- A failure after `BEGIN IMMEDIATE`, without `--continue-on-error`, rolls the outer transaction back. `added` is 0. Rows that had been inserted become `not_applied` with `rolled back because a later row failed: ...`. The Pre_Write_Backup stays. The CSV is not refreshed.
- With `--continue-on-error`, a row error rolls back only `SAVEPOINT add_row`. Later rows still run. One CSV refresh follows a commit that inserted anything.
- `exists` and `duplicate_in_file` are `ok: true` and do not roll the batch back. A create that races with another writer and returns `A job with this URL is already tracked` is reported as `exists`, not `failed`.
- `pre_write_backup` failure aborts before any insert. A failed snapshot does not delete the previous backup.
- `failed > 0` returns `AppError::coded(BATCH_UPDATE_FAILED_CODE, "summary", ...)` after the summary is printed, so `main` does not print a second JSON error.
- A metadata fetch error is not a row error. The existing `.ok()` fallback applies.

## Testing Strategy

Put parser and flow tests in `add_batch.rs` (and parse tests next to the existing add parse test in `cli/mod.rs`, around line 489). Use temp data dirs like `cli/maintenance.rs` tests.

```rust
#[test]
fn parses_add_with_scores_and_salary() {
    // jt add URL --appeal 4 --application-ease 3 --salary-min 150000 --salary-max 190000
    // --appeal 6 is a clap range error.
    // --salary-min -1 and --salary-min 1.5 use SALARY_BOUNDS_MESSAGE, not clap's range text.
    // --salary-min 190000 --salary-max 150000 is rejected before any insert.
}

#[test]
fn single_add_without_new_flags_keeps_output_and_takes_no_backup() {
    // JSON is { job, company }; backups/ not created. update_job is not called.
}

#[test]
fn single_add_with_scores_sets_them_and_duplicate_still_errors() {}

#[test]
fn single_add_score_failure_leaves_no_job() {
    // inverted salary, or an update_job failure, rolls back SAVEPOINT add_with_scores.
}

#[test]
fn batch_add_inserts_rows_with_one_backup_and_one_csv_refresh() {
    // three rows; exactly one new file in <data_dir>/backups; csv_sync_count() == 1
}

#[test]
fn batch_add_reports_existing_watch_posting_as_exists_without_modifying_it() {}

#[test]
fn batch_add_duplicate_within_file_is_skipped() {}

#[test]
fn batch_add_parse_error_does_not_open_a_transaction() {
    // two good lines and one bad line, no --continue-on-error:
    // no backup, no CSV refresh, added == 0,
    // the bad line is failed, the good lines are not_applied
    // with "not applied because another row failed".
}

#[test]
fn batch_add_all_or_nothing_rolls_back_on_bad_row_and_keeps_the_backup() {
    // a row that fails during the transaction: database and CSV unchanged,
    // added == 0, inserted rows are not_applied with
    // "rolled back because a later row failed", and the pre-write backup remains.
}

#[test]
fn batch_add_continue_on_error_commits_good_rows() {}

#[test]
fn batch_add_empty_file_is_a_noop() {}

#[test]
fn batch_add_dry_run_writes_nothing_and_creates_no_backup() {}

#[test]
fn batch_add_skips_fetch_when_title_and_company_given() {
    // inject a fetch closure that panics if called (same pattern as resolve_add_metadata_with tests)
}

#[test]
fn batch_add_never_favorites_unless_row_says_favorite_true() {}

#[test]
fn batch_add_favorite_error_fails_the_row() {
    // the row applicator propagates set_job_favorite's Err (missing id is enough).
    // Single_Add still uses `let _ = set_job_favorite` and reports the job added.
}

#[test]
fn batch_add_rejects_unknown_and_delete_keys_null_salary_and_digit_strings() {
    // "180000" is accepted. null is a row error, not a clear.
    // whitespace-only lines are skipped and do not renumber later Source_Lines.
}
```

No Vitest work. Rust CLI tests plus the documentation contract. Most of the behavior is command orchestration around SQLite, clap, and optional HTTP, so those cases are example tests: each one pins a row, a backup file, a CSV refresh count, or an error string. The summary counter is a pure function and is the one property test below.

## Correctness Properties

### Property 1: Batch summary counts are the outcome tally

*For any list of batch row results, `added` equals the number of results whose `outcome` is `added`, `skipped` equals the number whose `outcome` is `exists` or `duplicate_in_file`, and `failed` equals the number whose `ok` is false (including `not_applied` and `failed`).*

**Validates: Requirements 9.1**

The test lives next to the summary builder in `add_batch.rs`, uses `proptest` (already a dev-dependency), and runs at least 100 generated result lists. `planned` rows count toward neither `added` nor `skipped`. No other property is defined: parse errors, backups, and favorite handling are side effects and stay example tests.

## Documentation

`AGENTS.md` command table additions:

```bash
jt add "<url>" --appeal 4 --application-ease 3 --salary-min 150000 --salary-max 190000 --json
jt add --file keepers.jsonl --dry-run --json
jt add --file keepers.jsonl --json
jt add --file - --continue-on-error --json
```

State explicitly: Single_Add unchanged when new flags are omitted and still errors on duplicates; Batch_Add skips duplicates as `exists`; one transaction, one rotated backup through `pre_write_backup`, one CSV rewrite after a commit; a full rollback keeps that backup and reports `added` 0; rows with both title and company skip the page fetch; Single_Add still fetches; do not set `favorite` unless the human asked. `-F` is the same flag as `--file`.

## Risks and compatibility

- `AddArgs.url` becomes `Option<String>`; update `handle_add` and the `AddArgs { ... }` literal in `cli/mod.rs` (the `add_args` construction near the round-trip test, currently around line 873).
- `status` has `default_value = "wishlist"`. `conflicts_with = "file"` may treat that default as present. Verify with a parse test, and reject mixed usage in `handle_add` if clap does not.
- Making `pre_write_backup` `pub(crate)` must not change its signature. Publishing `parse_score` / `parse_salary_amount` must not change `jt apply` results. Batch add must not treat salary `null` as a clear.
- Nested savepoints are required. `create_job_from_url_with_careers` and `update_job` already use `SAVEPOINT`, not `BEGIN`, so they can run under `SAVEPOINT add_row` / `add_with_scores`. Returning with `?` before `ROLLBACK TO` leaks the outer savepoint.
- Single_Add swallows `set_job_favorite` errors and still sets `job.is_favorite` in memory. Batch add must not copy that swallow.
- Untracked spec folders make the checkout dirty; the post-commit hook skips the app rebuild when `git status --porcelain --untracked-files=all` is non-empty. Commit or remove these spec folders before relying on auto-rebuild.
- Metadata fetches in dry-run still hit the network unless rows carry title and company or `--skip-scrape` is passed.
- A network metadata failure is not a row error. The existing `.ok()` fallback applies, including under `--skip-scrape`'s URL-guess path.
