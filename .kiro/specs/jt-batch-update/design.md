# Design — Batch `jt update` and `jt apply`

## Goal

Let agents change many jobs in one command: multi-target `jt update` and a JSONL `jt apply --file`, each in a single transaction, with one pre-write DB backup, one CSV mirror refresh, a dry-run and a per-row JSON summary. Never delete in batch mode. Never auto-favorite. Leave today's one-target `jt update` output and side effects unchanged.

## Current state (baseline, with code)

### `jt update` takes exactly one target

```rust
// src-tauri/src/cli/args.rs:87-91, 234-237
#[command(
    name = "update",
    about = "Update a job's status, notes, description, applied date, appeal, application ease, company stability, or favorite"
)]
Update(UpdateArgs),

#[derive(Debug, Args)]
pub struct UpdateArgs {
    #[arg(help = "Job ID (full or prefix) or Job URL")]
    pub target: String,
    // then optional --status, --applied-at, --notes, --append-note,
    // --description / --clear-description, --title, --company, --location,
    // --favorite / --unfavorite, --archive / --unarchive,
    // --appeal / --clear-appeal, --application-ease / --clear-application-ease,
    // --company-stability / --clear-company-stability / rationale flags,
    // --employment-stability / --clear-employment-stability / rationale flags
}
```

There is no `Commands::Apply` today. There is no `--dry-run` on update (delete has one).

### `handle_update` maps flags → `UpdateJobInput`, then syncs CSV

```rust
// src-tauri/src/cli/handlers.rs:409-533 (abbreviated)
pub fn handle_update(
    conn: &Connection,
    paths: &DataPaths,
    args: UpdateArgs,
    json: bool,
    quiet: bool,
) -> AppResult<()> {
    let job_id = resolve_target_job_id(conn, &args.target)?;

    if args.archive { /* archive_job; sync_csv_after_mutation; print; return */ }
    if args.unarchive { /* unarchive_job; sync_csv_after_mutation; print; return */ }

    // applied_at "today"/"now" → Some(Some(local YYYY-MM-DD))
    // --notes replaces; --append-note concatenates onto existing.notes
    // favorite only if args.favorite / args.unfavorite; otherwise None
    let input = UpdateJobInput { /* ... */, ..UpdateJobInput::default() };
    let updated = update_job(conn, &job_id, input)?;
    sync_csv_after_mutation(conn, paths);
    if json { print_json(&updated); } else if !quiet { /* human summary */ }
    Ok(())
}

// src-tauri/src/cli/handlers.rs:106-112
fn sync_csv_after_mutation(conn: &Connection, paths: &DataPaths) {
    if let Ok(csv_path) = active_csv_path(conn, &paths.jobs_csv_path) {
        if let Err(e) = export_jobs_csv(conn, &csv_path, None) {
            log::warn!("CSV export after CLI mutation failed: {e}");
        }
    }
}
```

Calling this in a loop would refresh the CSV (and, if an agent also copies the DB, the ~117 MB file) once per row. Batch mode must not do that.

### `update_job` already has a savepoint and writes `status_changed`

```rust
// src-tauri/src/jobs/service.rs:1590-1629 (abbreviated)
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
    // appeal, application_ease, company_stability, employment_stability,
    // rationale / citations: None = keep, Some(None) = clear, Some(Some(v)) = set
}

// src-tauri/src/jobs/service.rs:1640-1650, 1881-1893
pub fn update_job(...) -> AppResult<JobDetail> {
    conn.execute_batch("SAVEPOINT job_update")?;
    // ...
    if let Some(status) = &updates.status {
        if *status != existing.status {
            conn.execute(
                "INSERT INTO job_events (id, job_id, type, note, occurred_at)
                 VALUES (?1,?2,'status_changed',?3,?4)",
                params![create_id(), job_id,
                    format!("Status changed from {} to {status}", existing.status),
                    timestamp],
            )?;
        }
    }
}
```

Batch rows should call this function so Status_History stays identical to Single_Update. An outer `BEGIN IMMEDIATE` is compatible with the inner `SAVEPOINT job_update`.

### `jt delete` is the pattern for multi-id + dry-run + one transaction

Reuse this shape for update targets and for the batch transaction. Do **not** call `delete_jobs` from apply/update.

```rust
// src-tauri/src/cli/args.rs:384-410
pub struct DeleteArgs {
    #[arg(required = true, num_args = 1.., value_name = "ID",
        help = "Job ID (full or unique prefix) or job URL. Repeat to delete several jobs")]
    pub targets: Vec<String>,
    pub yes: bool,
    pub dry_run: bool,
}

// src-tauri/src/cli/handlers.rs:666-709 (abbreviated)
for target in &args.targets {
    let id = resolve_target_job_id(conn, target)?;
    // dedupe, then either dry-run print or:
}
conn.execute_batch("BEGIN IMMEDIATE")?;
if let Err(err) = delete_jobs(conn, &ids) {
    let _ = conn.execute_batch("ROLLBACK");
    return Err(err);
}
conn.execute_batch("COMMIT")?;
sync_csv_after_mutation(conn, paths);
```

### The CLI does not take pre-write DB backups today

`DataPaths` (`src-tauri/src/db/paths.rs`) has `data_dir`, `db_path` (`job-tracker.db`), `jobs_csv_path`, documents, worker log, and runner lock. There is no `backups/` helper. The ~117 MB copies described in the investigation are **agent-side** copies of the full Application Support database, taken before each write. This feature should offer one in-CLI backup on Batch_Update only (not on Single_Update), skippable with `--no-backup`.

### Favorite flags are explicit; agents must not set them by default

`handle_update` already passes `is_favorite: None` unless `--favorite` / `--unfavorite` is set. Batch mapping must keep that. `AGENTS.md` already says: do not pass `-f` / `--favorite` unless the human asked.

### Dispatch and test helpers

```rust
// src-tauri/src/cli/mod.rs:144-146
Commands::Update(args) => {
    let conn = open_cli_connection_for_command(&paths, json, quiet)?;
    handlers::handle_update(&conn, &paths, args, json, quiet)?;
}

// src-tauri/src/cli/mod.rs:1110-1122
fn update_args(argv: &[&str]) -> UpdateArgs {
    let mut full = vec!["update"];
    full.extend_from_slice(argv);
    match parse_command(&full) {
        Commands::Update(args) => args,
        _ => panic!("Expected Update command"),
    }
}
```

`parses_update_args` (mod.rs:251) asserts `args.target == "job_123"` as a `String`. Changing `target` to `Vec<String>` is a breaking change for those tests — update them so one positional still works, and add a multi-target parse test. A one-element `targets` vector must still take the Single_Update output path.

## Design overview

```
jt update <id> [flags]                  → existing handle_update (no backup)
jt update <id1> <id2> … [same flags]    → Batch_Update, shared flag map
jt apply --file jobs.jsonl [--dry-run] [--continue-on-error] [--no-backup]
jt apply --file -                       → JSONL on stdin
```

Shared pipeline for Batch_Update:

1. Parse rows (either N copies of the same `UpdateArgs` flags, or N JSONL objects).
2. Resolve and de-duplicate ids (`resolve_target_job_id`). Fail the batch on duplicates.
3. Unless `--dry-run` or `--no-backup`, copy `job-tracker.db` (+ wal/shm) once into `data_dir/backups/`.
4. Unless `--dry-run`, `BEGIN IMMEDIATE`.
5. For each row: build `UpdateJobInput` (favorite omitted unless explicit), then `archive_job` / `unarchive_job` / `update_job`. Default: first error triggers `ROLLBACK`. `--continue-on-error`: per-row `SAVEPOINT`, keep going.
6. `COMMIT` if applicable. If any write succeeded, `sync_csv_after_mutation` **once**.
7. Print the summary envelope (JSON when `--json`).

Extract today's flag-to-input mapping from `handle_update` into something like `update_input_from_args(&UpdateArgs, &existing_job) -> AppResult<UpdateJobInput>` so Single_Update and Batch_Update cannot drift. Single_Update still prints a full `JobDetail` (or the current human block), not the batch envelope.

Reject any delete affordance at clap and JSONL-parse time.

## Proposed Rust

### Clap

```rust
// UpdateArgs: change the target field to match DeleteArgs, and add batch-only flags
// that are ignored (or rejected) when targets.len() == 1? Prefer: allowed on
// single-target but Requirement 1 says one-target behavior stays unchanged, so
// --dry-run / --continue-on-error / --no-backup on a one-target update may
// either be rejected or, if accepted, must not change output/CSV/backup
// behavior. Simplest and safest: those three flags are valid only when
// targets.len() >= 2, otherwise clap or handle_update returns an error
// telling the user they apply to batch mode / jt apply. Do not silently
// take a 117 MB backup on a typo'd extra flag for a single update.

#[derive(Debug, Args)]
pub struct UpdateArgs {
    #[arg(
        required = true,
        num_args = 1..,
        value_name = "ID",
        help = "Job ID (full or unique prefix) or job URL. Repeat to apply the same flags to several jobs"
    )]
    pub targets: Vec<String>,
    // ... existing flags unchanged ...
    #[arg(long = "dry-run", help = "Plan the batch without writing (two or more targets)")]
    pub dry_run: bool,
    #[arg(long = "continue-on-error", help = "Commit successful rows even if a later row fails (batch only)")]
    pub continue_on_error: bool,
    #[arg(long = "no-backup", help = "Skip the one pre-write DB copy (batch only)")]
    pub no_backup: bool,
}

// New command:
#[command(
    name = "apply",
    about = "Apply per-job updates from a JSONL file (one transaction, one CSV refresh; never deletes)"
)]
Apply(ApplyArgs),

#[derive(Debug, Args)]
pub struct ApplyArgs {
    #[arg(short = 'F', long = "file", value_name = "PATH",
        help = "JSONL file of updates, or - for stdin")]
    pub file: PathBuf,
    #[arg(long = "dry-run", help = "Validate and plan without writing")]
    pub dry_run: bool,
    #[arg(long = "continue-on-error",
        help = "Keep applying later rows after a failed row")]
    pub continue_on_error: bool,
    #[arg(long = "no-backup", help = "Skip the one pre-write DB copy")]
    pub no_backup: bool,
}
```

Add `Commands::Apply` to `run_cli`. Score-import still runs before dispatch; apply is a normal command that opens SQLite.

### JSONL row → input

```rust
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApplyRow {
    id: Option<String>,
    url: Option<String>,
    target: Option<String>,
    status: Option<String>,
    applied_at: Option<String>,
    notes: Option<String>,
    #[serde(alias = "notesAppend", alias = "notes_append", alias = "append_note")]
    append_note: Option<String>,
    description: Option<String>,
    clear_description: Option<bool>,
    title: Option<String>,
    #[serde(alias = "company")]
    company_name: Option<String>,
    location: Option<String>,
    appeal: Option<i64>,
    clear_appeal: Option<bool>,
    application_ease: Option<i64>,
    clear_application_ease: Option<bool>,
    company_stability: Option<i64>,
    clear_company_stability: Option<bool>,
    company_stability_rationale: Option<String>,
    clear_company_stability_rationale: Option<bool>,
    employment_stability: Option<i64>,
    clear_employment_stability: Option<bool>,
    employment_stability_rationale: Option<String>,
    clear_employment_stability_rationale: Option<bool>,
    archive: Option<bool>,
    unarchive: Option<bool>,
    favorite: Option<bool>,
    unfavorite: Option<bool>,
    // Do not deserialize `delete`. Use deny_unknown_fields or a manual
    // unknown-key check so "delete" is a row error, not a silent ignore.
}

fn apply_row_target(row: &ApplyRow) -> AppResult<String> { /* id | url | target */ }

fn input_from_apply_row(row: &ApplyRow, existing_notes: Option<String>) -> AppResult<UpdateJobInput> {
    // Same append-note concatenation as handle_update (handlers.rs:458-470).
    // is_favorite: Some(true)/Some(false) only if favorite/unfavorite is
    // explicitly Some(true); otherwise None. Never default to true.
    // Reject conflicting clear/set pairs with the same messages as clap.
    // Range-check scores with checked_* helpers from models.rs.
    todo!()
}
```

Use `#[serde(deny_unknown_fields)]` **or** a first-pass `serde_json::Map` that errors on `delete` / `hardDelete` / unknown names. Prefer an explicit denylist for delete keys plus an allowlist of supported keys so a typo (`statis`) is a row error.

### Batch loop, one backup, one CSV write, no deletes

```rust
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchSummary {
    dry_run: bool,
    backup_path: Option<String>,
    applied: usize,
    failed: usize,
    results: Vec<RowResult>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RowResult {
    ok: bool,
    target: String,
    id: Option<String>,
    status: Option<String>,
    title: Option<String>,
    company_name: Option<String>,
    error: Option<String>,
}

fn backup_db_once(paths: &DataPaths) -> AppResult<PathBuf> {
    let dir = paths.data_dir.join("backups");
    std::fs::create_dir_all(&dir)?;
    let stamp = /* ISO-like, filesystem-safe */;
    let dest = dir.join(format!("job-tracker-{stamp}.db"));
    std::fs::copy(&paths.db_path, &dest)?;
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", paths.db_path.display()));
        if side.exists() {
            std::fs::copy(&side, dir.join(format!("job-tracker-{stamp}.db{suffix}")))?;
        }
    }
    Ok(dest)
}

pub fn handle_batch_update(/* rows, flags, paths, conn, json, quiet */) -> AppResult<()> {
    // 1. Resolve all targets; reject duplicate ids before any write.
    // 2. If !dry_run && !no_backup { backup_db_once(paths)? }
    // 3. If dry_run: validate + build results, print summary, return (exit
    //    nonzero if any row invalid).
    // 4. conn.execute_batch("BEGIN IMMEDIATE")?;
    // 5. for row in rows {
    //        let work = || apply_one(conn, row); // update_job / archive_job
    //        if continue_on_error {
    //            conn.execute_batch("SAVEPOINT batch_row")?;
    //            match work() {
    //                Ok(r) => { conn.execute_batch("RELEASE batch_row")?; ok }
    //                Err(e) => { conn.execute_batch("ROLLBACK TO batch_row")?; fail }
    //            }
    //        } else if let Err(e) = work() {
    //            let _ = conn.execute_batch("ROLLBACK");
    //            // include this error in results; return Err so exit is nonzero
    //        }
    //    }
    // 6. conn.execute_batch("COMMIT")?;
    // 7. if applied > 0 { sync_csv_after_mutation(conn, paths); }  // once
    // 8. print summary; Err if failed > 0
    //
    // Never call delete_jobs.
}

pub fn handle_update(...) -> AppResult<()> {
    if args.targets.len() <= 1 {
        // Existing path. Reject batch-only flags if set.
        // Keep printing JobDetail / human text, and sync CSV once (today).
        return handle_single_update(conn, paths, args, json, quiet);
    }
    // Build N identical row plans from args (minus targets), then handle_batch_update.
    handle_batch_update(/* ... */)
}
```

`apply_one` must not set `is_favorite` unless the plan has an explicit favorite/unfavorite. Archive rows follow today's short-circuit (`archive_job` / `unarchive_job`) inside the same outer transaction.

CSV: do not call `sync_csv_after_mutation` inside the per-row loop. `update_job` itself does not export CSV; only the CLI wrapper does.

### Summary JSON example

```json
{
  "dryRun": false,
  "backupPath": "/Users/…/Application Support/com.jobtracker.local/backups/job-tracker-2026-11-28T04-00-00Z.db",
  "applied": 2,
  "failed": 0,
  "results": [
    {"ok": true, "target": "abc123", "id": "abc123…", "status": "applied", "title": "Staff Engineer", "companyName": "Acme", "error": null},
    {"ok": true, "target": "https://boards.greenhouse.io/acme/jobs/9", "id": "def…", "status": "wishlist", "title": "EM", "companyName": "Acme", "error": null}
  ]
}
```

## Testing (match existing CLI test style)

Follow `parses_update_args`, `update_args()`, and in-memory `migrate` fixtures in `cli/mod.rs` / `handlers.rs`. Assert CSV contents with the existing `csv_cell` helper where useful.

```rust
#[test]
fn parses_update_multiple_targets_and_batch_flags() {
    let cli = Cli::try_parse_from([
        "job-tracker", "update", "job_abc", "job_def",
        "--status", "applied", "--dry-run", "--json",
    ]).unwrap();
    match cli.command {
        Some(Commands::Update(args)) => {
            assert_eq!(args.targets, vec!["job_abc".to_string(), "job_def".to_string()]);
            assert_eq!(args.status.as_deref(), Some("applied"));
            assert!(args.dry_run);
            assert!(!args.favorite);
        }
        _ => panic!("Expected Update command"),
    }
}

#[test]
fn parses_apply_file_and_stdin() {
    let cli = Cli::try_parse_from([
        "job-tracker", "apply", "--file", "triage.jsonl", "--continue-on-error",
    ]).unwrap();
    match cli.command {
        Some(Commands::Apply(args)) => {
            assert_eq!(args.file, PathBuf::from("triage.jsonl"));
            assert!(args.continue_on_error);
        }
        _ => panic!("Expected Apply command"),
    }
    let stdin = Cli::try_parse_from(["job-tracker", "apply", "--file", "-"]).unwrap();
    match stdin.command {
        Some(Commands::Apply(args)) => assert_eq!(args.file, PathBuf::from("-")),
        _ => panic!("Expected Apply command"),
    }
}

#[test]
fn single_target_update_output_and_csv_unchanged() {
    // Existing handle_update tests (appeal / ease / closed status / CSV cell)
    // must still pass with targets: vec![one_id]. One-target must not create
    // a backups/ file.
}

#[test]
fn batch_update_one_transaction_one_csv_refresh_no_favorite() {
    // Insert two unfavorited jobs + one favorited job.
    // jt update id1 id2 id3 --status applied --json (not --favorite).
    // All three status=applied, is_favorite unchanged (true stays true, false stays false).
    // Each status change has one status_changed event.
    // jobs.csv status column updated; export called once (spy, or mtime/count
    // via a test hook if one is added — at minimum, CSV reflects all three
    // after the command, and a mid-batch failure in the all-or-nothing test
    // leaves CSV untouched).
}

#[test]
fn batch_all_or_nothing_rolls_back_and_skips_csv() {
    // Three ids, middle one invalid status or missing id.
    // After error: no status changes, no new backup-required writes, CSV
    // contents unchanged, exit is Err.
}

#[test]
fn batch_continue_on_error_commits_successes_and_syncs_csv_once() {
    // Middle row invalid; first and third applied; failed=1; exit nonzero;
    // CSV shows first and third.
}

#[test]
fn apply_jsonl_append_note_and_rejects_delete_key() {
    // Line {"id":"…","appendNote":"Screen Friday","status":"interviewing"}
    // appends notes the same way --append-note does and writes status_changed.
    // Line {"id":"…","delete":true} is a row error and does not delete the job.
    // Unknown key "statis" is a row error.
}

#[test]
fn apply_dry_run_writes_nothing_and_takes_no_backup() {
    // results[].ok true, applied=0, no backups/ dir created, DB and CSV unchanged.
}

#[test]
fn batch_backup_once_not_per_row() {
    // Two valid rows, no --no-backup: exactly one new file under data_dir/backups.
    // --no-backup: zero new files.
}
```

No Vitest work; Rust CLI only.

## Documentation

`AGENTS.md` command table additions:

```bash
jt update <id1> <id2> --status applied --json
jt apply --file triage.jsonl --json
jt apply --file triage.jsonl --dry-run --json
jt apply --file - --continue-on-error --json
```

State explicitly:

- One-target `jt update` is unchanged (same output, no batch backup).
- A batch uses one transaction, one optional pre-write copy of the ~117 MB DB, and one CSV rewrite.
- `jt apply` cannot delete; use `jt delete <id> [<id>...] --yes`.
- Do not set `favorite` in JSONL or pass `-f` unless the human asked.

## Risks and compatibility

- Renaming `UpdateArgs.target: String` to `targets: Vec<String>` requires updating every `UpdateArgs { target: ... }` / `args.target` site and `parses_update_args`. Route `targets.len() == 1` through the existing printer so agent parsers that expect a `JobDetail` from one-id `jt update --json` keep working. The batch envelope is only for two-plus targets and for `jt apply`.
- Nested savepoints: `BEGIN` + `update_job`'s `SAVEPOINT job_update` + optional `SAVEPOINT batch_row` is valid SQLite; add a test that a failed row under `--continue-on-error` does not leave a dangling savepoint.
- Backup size (~117 MB) can fill a disk; `--no-backup` and the docs callout are mandatory. Do not backup on Single_Update.
- Never auto-favorite and never delete are easy to regress if JSON defaults are wrong (`Option<bool>` vs `#[serde(default)]` on `favorite`). Use `Option<bool>` with omitted-key = `None`.

