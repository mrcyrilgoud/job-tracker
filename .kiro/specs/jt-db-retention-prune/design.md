# Design — Lower default `--keep-runs` to 10 and add `jt watches prune`

## Goal

Shrink the ~120 MiB live database by keeping 10 terminal runs instead of 50, and make sure the automatic VACUUM then returns the freed pages to disk. Add `jt watches prune` that deletes only old, eligible, untriaged (`new`) and `dismissed` watch discoveries, and records tombstones so the hourly watch sync does not bring them back.

Line numbers below are from local `master` at `d50d953` (2026-12-14). Live-database figures come from a copy taken 2026-12-11 ~9:52 AM PT; the live file was only read, never opened for writing.

## Current state (baseline, with code)

### Two retention paths share one constant

```rust
// src-tauri/src/runs/store.rs:38-39
/// Terminal runs kept by [`prune_history`] (design "Retention").
pub const DEFAULT_KEEP_RUNS: usize = 50;

// src-tauri/src/maintenance.rs:32-34
pub const DEFAULT_KEEP_DAYS: u32 = 30;
/// Same cap the per-run retention already uses.
pub const DEFAULT_KEEP_RUNS: usize = crate::runs::store::DEFAULT_KEEP_RUNS;
```

Per-run prune after every finished run:

```rust
// src-tauri/src/runs/coordinator.rs:1907-1916
        if let Ok(conn) = open_runner_conn(coordinator.paths()) {
            if let Err(err) = store::prune_history(
                &conn,
                store::DEFAULT_KEEP_RUNS,
                store::DEFAULT_KEEP_EVIDENCE_PER_JOB,
                &prune_at,
            ) {
                log::warn!("[runs] prune_history failed: {err}");
            }
            run_auto_maintenance_best_effort(&conn, &finished_run_id, &prune_at);
        }
```

```rust
// src-tauri/src/runs/store.rs:1613-1627 (Per_Run_Prune run selection)
        let pruned: Vec<String> = {
            let mut stmt = c
                .prepare(&format!(
                    "SELECT id FROM runs WHERE status IN {TERMINAL_RUN_STATUSES}
                     ORDER BY COALESCE(finished_at, started_at) DESC, started_at DESC, rowid DESC
                     LIMIT -1 OFFSET ?1"
                ))
                .map_err(map_sqlite)?;
            ...
                .query_map(params![to_i64(keep_runs as u64)], |r| r.get(0))
```

Daily maintenance run selection:

```rust
// src-tauri/src/maintenance.rs:158-173 (excerpt)
                "SELECT id FROM (
                   SELECT id,
                          COALESCE(finished_at, started_at) AS ts,
                          ROW_NUMBER() OVER (
                            ORDER BY COALESCE(finished_at, started_at) DESC,
                                     started_at DESC, rowid DESC) AS rn
                   FROM runs WHERE status IN {TERMINAL_RUN_STATUSES}
                 )
                 WHERE rn > ?1 OR (rn > 1 AND julianday(ts) < julianday(?2))"
            ...
            .query_map(params![keep_runs, cutoff], |r| r.get(0))
```

CLI default:

```rust
// src-tauri/src/cli/args.rs:237-243
    #[arg(
        long,
        default_value_t = 50,
        value_parser = clap::value_parser!(u32).range(1..=100000),
        help = "Keep at most this many terminal runs (newest first)"
    )]
    pub keep_runs: u32,
```

Because `maintenance::DEFAULT_KEEP_RUNS` aliases `store::DEFAULT_KEEP_RUNS`, changing `store.rs:39` to 10 changes the daily pass too. The clap default at `args.rs:239` is a separate literal and must change as well. `args.rs:229` is `--keep-days`, not `--keep-runs`. If only the daily pass were lowered, the hourly Per_Run_Prune would let runs climb back toward 50 between daily passes.

Places that mention 50: `cli/args.rs:216` (help text), `cli/maintenance.rs:234` (`assert_eq!((a.keep_days, a.keep_runs), (30, 50));`), `AGENTS.md:97`, `README.md:240`.

### Automatic VACUUM gates

```rust
// src-tauri/src/maintenance.rs:40-45
/// The automatic pass runs at most once per this many hours.
pub const AUTO_PRUNE_INTERVAL_HOURS: i64 = 24;
/// The automatic pass VACUUMs at most once per this many days...
pub const AUTO_VACUUM_INTERVAL_DAYS: i64 = 7;
/// ...and only when at least this much space is reclaimable (free pages).
pub const AUTO_VACUUM_MIN_FREE_BYTES: u64 = 16 * 1024 * 1024;
```

```rust
// src-tauri/src/maintenance.rs:311-335 (excerpt)
    let policy = PrunePolicy::new(DEFAULT_KEEP_DAYS, DEFAULT_KEEP_RUNS, now);
    let counts = prune_history(conn, &policy, false)?;
    stamp_prune(conn, now)?;
    ...
    let free = footprint(conn)?.freelist_bytes;
    let vacuum_due = allow_vacuum
        && free >= AUTO_VACUUM_MIN_FREE_BYTES
        && older_than(
            get_setting(conn, LAST_VACUUM_KEY)?,
            now,
            Duration::days(AUTO_VACUUM_INTERVAL_DAYS),
        );
    if vacuum_due {
        vacuum(conn)?;
        ...
        outcome.vacuumed = true;
    } else {
        // Best effort and non-blocking; a busy reader just defers it.
        let _ = checkpoint(conn, "PASSIVE");
    }
```

```rust
// src-tauri/src/runs/coordinator.rs:2049-2054
    let allow_vacuum = conn
        .query_row("SELECT trigger FROM runs WHERE id = ?1", [run_id], |row| {
            row.get::<_, String>(0)
        })
        .map(|trigger| trigger == Trigger::Cli.as_str() || trigger == Trigger::Launchd.as_str())
        .unwrap_or(false);
```

Live `app_settings`: `maintenance_last_prune_at = 2026-12-11T10:12:08.827Z` (02:12 AM PT), `maintenance_last_vacuum_at = 2026-11-28T20:52:31.521Z` (12:52 PM PT). `PRAGMA auto_vacuum` = 0, `journal_mode` = wal, freelist 766 pages × 4 KiB ≈ 3.1 MiB.

Space by object (dbstat, live copy): `run_postings` 37.5 MiB + its PK/indexes 24.9 MiB; `posting_check_evidence` 21.9 MiB + indexes 9.3 MiB; `careers_page_snapshots` 13.7 MiB; `jobs` 1.2 MiB.

Simulation on copies (same SQL as `prune_in_transaction`, 30-day cutoff):

| keep_runs | runs left | run_postings left | free after prune | size after VACUUM |
|---|---|---|---|---|
| 50 | 50 | 103,687 | ~3.3 MiB | 115,679,232 B (~110 MiB) |
| 10 | 10 | 20,930 | ~55.6 MiB | 67,010,560 B (~64 MiB) |

So with keep 10 the free space (~55.6 MiB) clears the 16 MiB gate, and the 7-day gate is already satisfied. The 55.9 MiB reduction meets the ~50–60 MiB reclaim target. The final database was 63.9 MiB. Evidence (kept 30 days, ~31 MiB with indexes) is the next largest piece.

### Watch discoveries live in `jobs`

```sql
-- jobs columns relevant to watches (live schema)
source TEXT NOT NULL DEFAULT 'manual',
source_external_id TEXT,
status TEXT NOT NULL DEFAULT 'wishlist',
is_new_from_watch INTEGER NOT NULL DEFAULT 0,
watch_disposition TEXT,          -- 'new' | 'dismissed' | 'saved' | NULL (manual)
watch_filtered INTEGER,
notes TEXT, is_favorite BOOLEAN NOT NULL DEFAULT 0, applied_at TEXT,
appeal INTEGER, application_ease INTEGER,
created_at TEXT NOT NULL, updated_at TEXT NOT NULL
CREATE UNIQUE INDEX jobs_canonical_url_uidx ON jobs(canonical_url);
CREATE UNIQUE INDEX jobs_source_external_uidx ON jobs(source, source_external_id)
      WHERE source_external_id IS NOT NULL;
```

Every job is checked hourly:

```rust
// src-tauri/src/runs/coordinator.rs:13-15
//! 4. Build the posting set inside a `BEGIN IMMEDIATE` transaction: every job
//!    (archived included) ordered by company name, title, id, or, for a
//!    retry, the validated, de-duplicated selection in first-seen order.

// src-tauri/src/runs/coordinator.rs:2111-2112
        RunRequest::JobsCycle { .. } | RunRequest::PostingCheck { .. } => load_all_jobs(conn)?,

// src-tauri/src/runs/coordinator.rs:2160-2164
fn load_all_jobs(conn: &Connection) -> Result<Vec<JobRow>, RunRejection> {
    let mut stmt = conn
        .prepare(&format!(
            "{JOB_ROW_SELECT} ORDER BY c.name COLLATE NOCASE, j.title COLLATE NOCASE, j.id"
        ))
```

Last hourly run: 2,097 postings, of which 1,903 `new`/wishlist, 22 `new`/archived, 50 `dismissed`/wishlist, 11 `dismissed`/archived.

### Watch sync re-inserts roles that are no longer stored

```rust
// src-tauri/src/ats/sync.rs:89-93 — existing rows for this watch
            "SELECT source_external_id, id, posting_state, missing_from_sync_count
             FROM jobs
             WHERE company_id = ?1 AND source = ?2 AND source_external_id IS NOT NULL",

// src-tauri/src/ats/sync.rs:216-219 — fallback match
                "SELECT id, company_id FROM jobs WHERE canonical_url = ?1",

// src-tauri/src/ats/sync.rs:267-276 — otherwise insert as a new discovery
        let job_id = create_id();
        conn.execute(
            r#"INSERT INTO jobs (
                id, company_id, title, url, canonical_url, source_external_id, status, applied_at,
                posting_state, last_checked_at, last_check_result, source, notes, description, location,
                is_new_from_watch, watch_disposition, missing_from_sync_count, watch_filtered,
                company_stability, created_at, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,'wishlist',NULL,'active',NULL,NULL,?7,NULL,NULL,?8,1,'new',0,?9,?10,?11,?11)"#,
```

If neither lookup finds the role, it is inserted with `watch_disposition = 'new'`. A dismissed row prevents that only because it stays in `jobs`:

```rust
// src-tauri/src/jobs/service.rs:2174-2176
/// Dismiss a pending watch discovery so sync will not recreate it.
pub fn dismiss_watch_job(conn: &Connection, job_id: &str) -> AppResult<Job> {
```

So a hard delete without a tombstone would bring still-open pruned roles back as `new` on the next sync.

### Deletion mechanics and confirmation to reuse

```rust
// src-tauri/src/jobs/service.rs:2061-2084 (excerpt)
pub fn delete_job(conn: &Connection, job_id: &str) -> AppResult<()> {
    let existing = get_job_by_id(conn, job_id)?.ok_or_else(|| AppError::from("Job not found"))?;
    conn.execute("DELETE FROM job_events WHERE job_id = ?1", params![job_id])...;
    conn.execute("DELETE FROM job_documents WHERE job_id = ?1", params![job_id])...;
    // Posting-check evidence belongs to the job and goes with it. `run_postings`
    // rows are intentionally kept as frozen run history (no FK to `jobs`).
    conn.execute("DELETE FROM posting_check_evidence WHERE job_id = ?1", params![job_id])...;
    conn.execute("DELETE FROM jobs WHERE id = ?1", params![job_id])...;
    delete_untracked_empty_company(conn, &existing.company_id)?;
    Ok(())
}
```

`job_events.job_id` and `job_documents.job_id` have no cascade, so child rows must go first.

```rust
// src-tauri/src/cli/args.rs:772-777
    #[arg(
        short = 'y',
        long = "yes",
        help = "Delete without a confirmation prompt. Required with --json and when stdin is not a terminal"
    )]
    pub yes: bool,

// src-tauri/src/cli/handlers.rs:2152-2153
    let interactive = stdin_is_terminal && !json;
    confirm_permanent_delete(args.yes, deleted_count, &preview, interactive)?;
```

```rust
// src-tauri/src/cli/args.rs:836-857 — WatchCommands today: List, Save, Dismiss, Reset, Sync
pub enum WatchCommands {
    #[command(name = "list", alias = "ls", about = "List discovered watch postings")]
    List(WatchListArgs),
    ...
    #[command(name = "sync", about = "Trigger an on-demand sync of all ATS watches")]
    Sync,
}
```

`handle_watches` (`cli/handlers.rs:2566`) matches on these; the `None` branch builds a default `WatchListArgs`.

### Migrations

`migrate` (`db/migrate.rs:225`) uses `CREATE TABLE IF NOT EXISTS` and idempotent backfills, then sets `user_version = SCHEMA_VERSION` (1). Normal writable opens skip `migrate` when `user_version` matches `SCHEMA_VERSION`. The additive changes below require a version bump.

## Proposed design

### Part A — keep-runs 10

1. `runs/store.rs:39`: `pub const DEFAULT_KEEP_RUNS: usize = 10;` (also updates the daily pass through the alias).
2. `cli/args.rs:239`: `default_value_t = 10`; update help text at `args.rs:216` ("default 10, the same cap the app already applies after each run"). Do not change `args.rs:229`, which is the `--keep-days` default of 30.
3. `cli/maintenance.rs:234`: expect `(30, 10)`.
4. Run the existing maintenance/store tests; adjust any that assume 50 retained runs.
5. Take a consistent SQLite snapshot of the live database for measurement. Use one copy for the dry-run and manual prune measurements and an independent copy for the automatic path. Record main database and WAL sizes separately before and after. The acceptance metric is main database bytes reclaimed. The 2026-12-11 simulation used 125,640,704 bytes before and 67,010,560 after, a reduction of 58,630,144 bytes (55.9 MiB).

Evaluate the 24-hour history prune and automatic VACUUM separately in `run_auto_maintenance`. If history prune is due, run the existing 30-day / 10-run policy and stamp `maintenance_last_prune_at` after commit. Then, whether pruning was due or skipped, an eligible LaunchAgent/CLI trigger checks the free-page threshold and the timestamp of the last successful history-maintenance VACUUM. Run VACUUM when the cooldown is at least 7 days and free pages are at least 16 MiB. Stamp `maintenance_last_vacuum_at` only after VACUUM succeeds. Keep the existing best-effort passive checkpoint when a due prune ran and VACUUM was skipped. A Desktop pass can prune and stamp, and an eligible run that immediately follows can VACUUM using the pages that pass freed. `AutoOutcome.pruned` can be `None` when `vacuumed` is true.

Verify through the automatic entry point and trigger mapping on a fresh copy, using controlled timestamps and sufficient free pages. Exercise desktop-first then LaunchAgent/CLI within 24 hours, the threshold and cooldown (including boundaries), failure followed by retry, and the successful timestamp. Verify the automatic and manual policies retain the same protected state. A prior manual prune on the automatic test copy would consume free pages and advance both timestamps.

### Part B — `jt watches prune`

Add `WatchCommands::Prune(WatchPruneArgs)`. Preserve list and bare `watches` dispatch. The default discovery cutoff is 30 days, with allowed values 0–36,500. Zero means any age. The default dispositions are `new,dismissed`. Accept a nonempty comma-separated subset and reject other values. Support `--include-legacy`, `--dry-run`, `-y/--yes`, `--no-backup`, `--vacuum`, and global `--json` and `--quiet`. Add mutually exclusive `--refresh-csv-only` and `--vacuum-only` modes. Both conflict with explicit prune filters (age, disposition, legacy opt-in), `--dry-run`, `--no-backup`, and `--vacuum`. Require `--yes` for standalone VACUUM. Help describes recorded edits, salary and description, legacy opt-in, count-only confirmation, reclaim, and recovery.

#### Edit tracking and migration

Advance `SCHEMA_VERSION` to 2. Add the tombstone table and an additive `jobs.watch_prune_edit_tracked INTEGER NOT NULL DEFAULT 0` column under the existing migration lock and column-existence checks. Stamp version 2 after the additions succeed. Insert new ATS discoveries with the column set to 1 in `apply_watch_sync_inner`. Leave existing rows at 0, including after a later watch sync. Version-1 and fresh databases must be tested through the production opener. Restart the desktop and replace any active old runner before the first destructive watch prune so every writer honors tombstones and edit tracking. The existing newer-version check rejects a fresh open by a version-1 binary after migration.

In `update_job_inner`, record a `watch_discovery_edited` event atomically with an effective user change to editable fields on a `new` or `dismissed` discovery. Compare effective persisted values and exclude cache repairs and company-wide score-only changes. Include title, URL, location, and other job-level changes, including when a field is cleared. Existing event-based protections still apply. Automatic availability and watch updates continue to bypass this edit recorder. A no-op must not create a protection event.

Legacy discoveries could have historical edits without a stored signal. Protect them by default and tell the user why when they appear in protected counts. `--include-legacy` explicitly accepts that limitation and waives only the edit-tracking predicate. The December 11 figures (385 new and 46 dismissed at 30 days) describe the legacy opt-in with the original field and event rules. Use age 0 to consider the full backlog, still subject to every protection.

#### Candidate selection

Candidate query (single source of truth; protected = matches disposition/age but fails a safety rule):

```sql
-- :dispositions bound from --disposition; :cutoff = now - older_than_days
WITH base AS (
  SELECT j.id, j.watch_disposition, j.status, j.is_favorite, j.applied_at,
         j.notes, j.appeal, j.application_ease, j.salary_min, j.salary_max,
         j.description, j.watch_prune_edit_tracked AS edit_tracked
  FROM jobs j
  WHERE j.source IN ('greenhouse', 'lever', 'ashby')
    AND j.watch_disposition IN (/* :dispositions, subset of 'new','dismissed' */)
    AND (:older_than_days = 0 OR julianday(j.created_at) < julianday(:cutoff))
),
safe AS (
  SELECT b.id FROM base b
  WHERE b.watch_disposition <> 'saved'
    AND (:include_legacy OR b.edit_tracked = 1)
    AND b.status = 'wishlist'
    AND b.is_favorite = 0
    AND b.applied_at IS NULL
    AND (b.notes IS NULL OR trim(b.notes) = '')
    AND b.appeal IS NULL
    AND b.application_ease IS NULL
    AND b.salary_min IS NULL
    AND b.salary_max IS NULL
    AND (b.description IS NULL OR trim(b.description) = '')
    AND NOT EXISTS (
      SELECT 1 FROM job_events e
      WHERE e.job_id = b.id
        AND e.type NOT IN ('discovered_from_watch', 'posting_state_changed', 'dismissed_from_watch')
    )
    AND NOT EXISTS (SELECT 1 FROM job_documents d WHERE d.job_id = b.id)
)
SELECT ...;
```

Use the same predicate for version-1 preview, substituting a literal 0 for the `edit_tracked` projection. Choose the projection from the schema version and keep the rest of the query shared. Use one snapshot for candidate IDs, protected row details, and per-disposition counts. The existing event allowlist already excludes the new edit event and `reset_watch_dismissal`. Keep `posting_state_changed` allowed so automated activity alone does not prevent pruning. Keep the field predicates for historical rows and for independent protection.

Calling `delete_job` also runs `delete_untracked_empty_company`. That delete does not drop a company that still has a `company_watches` row, a careers snapshot, a careers review, or a company or employment stability score. Watched companies stay. Do not special-case this; use `delete_job` so child rows (`job_events`, `job_documents`, `posting_check_evidence`) are removed the same way as `jt delete`. `run_postings` rows stay as frozen history.

#### Tombstones

```sql
CREATE TABLE IF NOT EXISTS watch_prune_tombstones (
  canonical_url TEXT PRIMARY KEY NOT NULL,
  source TEXT,
  source_external_id TEXT,
  company_id TEXT,
  disposition TEXT NOT NULL,
  pruned_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS watch_prune_tombstones_source_ext_idx
  ON watch_prune_tombstones(source, source_external_id);
```

Insert with `ON CONFLICT(canonical_url) DO UPDATE` of `source`, `source_external_id`, `company_id`, `disposition`, and `pruned_at`. A primary-key failure would roll back the whole prune. `canonical_url` is `jobs.canonical_url` (already normalized). The `(source, source_external_id)` lookup matches the existing global unique index `jobs_source_external_uidx`; `company_id` is stored for audit and is not part of the match.

Sync guard, only after the external-id lookup and the canonical-URL lookup have both failed, and before the insert at `ats/sync.rs` (the `let job_id = create_id();` insert). Do not `continue` earlier: an existing row must still be updated, including a job the user added back.

```rust
let canonical_url = normalize_canonical_url(&remote.url).map_err(AppError::from)?;
// ... existing by-external-id and by-canonical-url updates run first ...
let tombstoned: bool = conn.query_row(
    "SELECT EXISTS(
       SELECT 1 FROM watch_prune_tombstones
       WHERE canonical_url = ?1
          OR (source = ?2 AND source_external_id = ?3 AND ?3 IS NOT NULL))",
    params![canonical_url, watch.provider, remote.external_id],
    |r| r.get(0),
)?;
if tombstoned {
    continue; // do not re-insert; remote.external_id stays in remote_ids
}
```

`?3 IS NOT NULL` is there so a null external id cannot take the second branch. `source_external_id = NULL` is never true in SQL; the parameter check makes that obvious. The remote id stays in `remote_ids`, so the missing-from-sync pass does not treat some other local job as absent because this role was skipped.

Inside `create_job_from_url_with_careers_inner`, after normalization and the duplicate check, clear tombstones by canonical URL and by the same provider/posting-ID pair that watch sync uses when that identity is available. Reuse the offline `jobs::board_discovery::discover_from_url` parser and its recognized hosts and paths. Compare the parsed posting ID to the stored external ID for that provider. Parser misses and errors leave existing create validation unchanged and fall back to canonical URL. Do not guess IDs for unrecognized/custom URLs. The existing `job_create` savepoint and outer batch transaction roll the clear back on create or batch failure.

For example, if Greenhouse moves a role to a different supported host or board slug while keeping its posting ID, sync still suppresses it and a successful explicit add of the new URL clears the old tombstone. For a custom URL with no recognized identity, an explicit add clears only a matching canonical URL. Single and batch CLI add and desktop create already share this service. Keep the sync match after existing-job lookups and retain the skipped remote ID in the board's seen set. Update the ingest comment to describe the exception.

#### Connection, confirmation, and backup

1. Parse args and capture one cutoff. For an ordinary prune or dry-run, open the existing database through a dedicated read-only entry point before any normal Watches dispatch opens a writer. Use a schema-aware probe that allows versions 1 and 2 and rejects unsupported versions. Error on a missing database. The read path creates no database or directories, runs no migration or conflict reporting, and takes no backup.
2. Read the preview and freeze the IDs and dispositions of the eligible rows. Dry-run returns that summary immediately, even if `--vacuum` was passed. A real prune with no preview candidates returns without opening a writer.
3. If there are candidates, require `--yes` for JSON, quiet, and non-terminal stdin. Otherwise prompt interactively. Show candidate and protected counts by disposition in the prompt and in non-interactive refusal. Show the legacy limitation when applicable. Refusal leaves the database untouched.
4. After confirmation, open the normal schema-configured writer without unrelated backfill reporting. Lock the configured CSV before starting `BEGIN IMMEDIATE`, following the runner’s lock order. Re-evaluate the same cutoff, filters, and protection predicates. Intersect eligible rows with the confirmed `(id, disposition)` set. A new candidate or a changed disposition requires a fresh preview. Compute `protected` from the revalidation snapshot and count confirmed rows dropped as `skippedAfterConfirmation`. This also applies to `--yes`.
5. If rows remain, refuse the prune if the configured CSV has pending edits. Otherwise call `pre_write_backup` while holding the writer reservation and before any delete or tombstone write. The helper uses a separate read-only connection for the snapshot and rotates the prior backup only after success. A failed backup stops the batch. If nothing remains, skip backup, deletes, CSV refresh, and VACUUM.
6. Upsert tombstones and call `delete_job` for the revalidated set in the same transaction. Roll back all deletes and tombstones on error. Commit before any CSV refresh or VACUUM.

#### Post-commit work and recovery

- Export the Jobs CSV from SQLite once if any row was deleted. Report export errors. Check for pending edits again before export. If an edit is detected, preserve the mirror and direct the user to `jt sync` against the same data directory. Background CSV merge checks tombstones under its SQLite writer reservation before creating missing jobs. The explicit `jt watches prune --refresh-csv-only` recovery replaces the mirror from SQLite, including any pending edits.
- If `--vacuum` was requested and at least one row was deleted, call `maintenance::vacuum` after commit, even if the CSV export failed. This is an explicit watch-maintenance operation. It does not change history-prune timestamps. `jt watches prune --vacuum-only --yes` runs the same operation with no deletion or backup. In both modes, measure the final footprint after the attempted work. With WAL, database and WAL sizes can move independently of file compaction.
- Emit the committed deletion counts and backup path even on later failure. Report failures after a prune commit or during a recovery operation in `postCommitErrors` using `csvRefresh`, `vacuum`, or `footprint` as the step. Return nonzero without appending a second JSON error envelope. Human errors identify whether any deletion committed and give the corresponding recovery command. Report `vacuumed: true` only after the requested VACUUM operation completes successfully. Output from recovery modes uses the same summary with zero deletion and protection counts, a null cutoff, empty dispositions, null backup path, and the applicable mode.
- An ordinary retry with no candidates skips post-commit work. The two recovery modes run independently of the candidate query.

Summary shape:

```json
{
  "dryRun": true,
  "mode": "prune",
  "includeLegacy": true,
  "olderThanDays": 30,
  "cutoff": "2026-11-11T18:00:00.000Z",
  "dispositions": ["new", "dismissed"],
  "deleted": {"new": 385, "dismissed": 46},
  "totalDeleted": 431,
  "protected": {
    "new": 1,
    "dismissed": 0,
    "rows": [
      {"id": "…", "title": "…", "companyName": "…", "disposition": "new"}
    ]
  },
  "backupPath": null,
  "vacuumed": false,
  "skippedAfterConfirmation": 0,
  "warnings": ["Legacy discoveries may have historical edits that cannot be detected."],
  "postCommitErrors": [],
  "before": {"dbBytes": 125640704, "walBytes": 0, "freelistBytes": 3137536},
  "after": null
}
```

This example shows legacy opt-in with illustrative counts. Show the legacy warning in JSON and normal human output when opt-in is active. `deleted` is the projected count only in dry-run. In a real run it counts committed deletions. `protected.rows` lists every base match that fails a safety predicate, including legacy rows excluded by default and archived matches. A real run reports the final footprint when available. `after` is null on preview and when final measurement fails. Recovery modes report `refreshCsvOnly` or `vacuumOnly` as `mode`, zero deletion and protection counts, and `includeLegacy: false`. Use the default age value for the unused `olderThanDays` field in recovery modes.

To reclaim both history and watch pages in a single VACUUM, let a run apply the 10-run cap or run `jt maintenance prune --no-vacuum` first. Then run `jt watches prune --yes --vacuum` with the same filters as the preview. If there are zero deletions, use `--vacuum-only --yes` to reclaim existing pages. A later backup-producing `jt maintenance prune` rotates out the watch-prune recovery snapshot. Copy that snapshot elsewhere before running another backup-producing command if it is needed for recovery.

## Testing

- Cover the shared 10-run cap and explicit CLI overrides. Verify the actual automatic path and trigger routing separately from manual VACUUM.
- Open a real version-1 fixture through the application/CLI connection configuration and verify upgrade and reopen. Preview version 1 without changing its schema, a pending conflict marker, or the filesystem path for a missing database.
- Exercise each eligibility predicate, legacy opt-in, and recorded user edits through the shared update service. Include no-op and automatic updates, a cleared value, and the age boundary.
- Change eligibility between preview and writer reservation. A protected row that becomes eligible must never expand the delete set. A confirmed row that becomes protected or changes disposition must be skipped. Check the retained backup reflects the locked pre-write state, and test backup failure, no work, `--no-backup`, and transaction rollback.
- Verify tombstone match by URL or provider ID, existing-job lookup precedence, URL changes with a stable ID, and explicit add by both identities. Exercise single and batch create, custom URL fallback, unrelated IDs, and create or batch failure rollback.
- Inject CSV, VACUUM, and final footprint errors after deletion. Verify one JSON object with committed counts, backup path, and failed step, plus a nonzero exit. Recover each operation on its own with zero new candidates. Verify CSV repair exports from SQLite without importing an edited/stale mirror.
- Keep bare `watches` and `watches list` behavior and documentation contract tests passing.

## Documentation examples

```bash
jt maintenance prune --dry-run --json
jt watches prune --dry-run --json
jt watches prune --include-legacy --dry-run --json
jt watches prune --older-than-days 0 --dry-run --json
jt watches prune --yes --vacuum --json
jt watches prune --refresh-csv-only --json
jt watches prune --vacuum-only --yes --json
```
