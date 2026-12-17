# Requirements Document

## Introduction

The live Job Tracker database is about 120 MiB (125,640,704 bytes on 2026-12-11) for about 2,098 rows in `jobs`. Most of the space is run history: `run_postings` and its three indexes total about 62 MiB across 50 retained runs (about 2,074 postings per hourly run). `posting_check_evidence` and its indexes add about 31 MiB. `jt maintenance prune` exists (commit `a047592`) and the daily automatic pass last ran at 2026-12-11 02:12 AM PT, but the automatic VACUUM has not run since 2026-11-28 12:52 PM PT (`maintenance_last_vacuum_at`). With `--keep-runs 50` the file holds only about 3.3 MiB of free pages (766 pages), below the 16 MiB automatic-VACUUM threshold, so deleted pages are reused but never returned to disk.

The hourly posting check also re-checks every row in `jobs` ("every job (archived included)"), including about 1,926 untriaged watch discoveries (`watch_disposition = 'new'`) and 61 dismissed ones (`'dismissed'`). The last hourly run checked 2,097 postings.

This spec has two parts:

- **Part A:** lower the default run-history cap from 50 to 10, in both the per-run count prune and the daily time-based prune, and verify that the automatic VACUUM then reclaims space. A simulation on a copy of the live database on 2026-12-11 gave: keep 10 → about 55.6 MiB free pages after pruning, 67,010,560 bytes (about 64 MiB) after VACUUM; keep 50 → about 3.3 MiB free, 115,679,232 bytes after VACUUM.
- **Part B:** add `jt watches prune` to delete old, eligible, untriaged (`new`) and `dismissed` watch discoveries, with a tombstone so the next watch sync does not re-insert them.

All existing retention safety guarantees stay in place. This work does not change Tauri IPC.

## Glossary

- **Per_Run_Prune**: `runs::store::prune_history(conn, keep_runs, keep_evidence_per_job, now)`, called after every finished run by the coordinator with `store::DEFAULT_KEEP_RUNS`.
- **Maintenance_Prune**: `jt maintenance prune` and the automatic once-per-24h pass `maintenance::run_auto_maintenance`, which uses `maintenance::DEFAULT_KEEP_RUNS` (an alias of `store::DEFAULT_KEEP_RUNS`).
- **Auto_Vacuum**: VACUUM inside `run_auto_maintenance`, allowed only for LaunchAgent/CLI-triggered runs, at most once per 7 days, and only when free pages are at least 16 MiB.
- **Watch_Discovery**: A row in `jobs` with `source IN ('greenhouse', 'lever', 'ashby')` and `watch_disposition` of `new`, `dismissed`, or `saved`. Manually added jobs have `watch_disposition = NULL`.
- **Eligible watch discovery**: A Watch_Discovery matching the selected disposition and age, with `status = 'wishlist'`, no notes, not favorite, no applied date, no appeal or application-ease score, no salary bounds, no description, no attachments, no events outside the allowlist, and edit tracking from discovery unless the caller explicitly includes legacy rows.
- **Tombstone**: A record that a watch posting was pruned, consulted by `apply_watch_sync` so the posting is not inserted again as `new`. Keyed by the stored `canonical_url`. Sync matches it by canonical URL or provider and posting ID. Manual create uses the same identities when the URL exposes a recognized provider posting ID.
- **Pre_Write_Backup**: One consistent snapshot via `pre_write_backup` into `<data_dir>/backups/`, which keeps only the newest CLI backup.

## Baseline facts (live DB copy, 2026-12-11 ~9:52 AM PT)

| `source` | `status` | `watch_disposition` | rows |
|---|---|---|---|
| greenhouse / ashby | wishlist | new | 1,904 |
| ashby | archived | new | 22 |
| ashby / greenhouse | wishlist | dismissed | 50 |
| ashby | archived | dismissed | 11 |
| ashby / greenhouse | wishlist / applied | saved | 25 |
| manual | wishlist / applied / rejected | NULL | 86 |

- `created_at` is the discovery time. No `new`/`dismissed` row had `updated_at` older than 30 days, so age must be measured on `created_at`, not `updated_at`.
- Under the original field and event rules, `new` + `wishlist` rows: 1,903 total; 385 discovered more than 30 days ago; 324 more than 60 days ago. One `new` wishlist row is protected (it has notes and a restore-from-archived status change).
- Under the original field and event rules, `dismissed` + `wishlist` rows: 50 total; 46 older than 30 days. The 11 archived dismissed rows have `status_changed` events.
- `job_events.job_id` and `job_documents.job_id` reference `jobs(id)` with no `ON DELETE CASCADE`; `delete_job` removes events, documents, and evidence first.
- `dismiss_watch_job` is documented as "Dismiss a pending watch discovery so sync will not recreate it." A dismissed row stays in `jobs`, which is what stops re-insertion. Deleting it without a tombstone would let the next sync insert it again as `new`.

## Out of scope

- Changing `--keep-days` (stays 30) or evidence/snapshot retention rules.
- Deleting archived jobs, saved watch jobs, manual jobs, or a discovery with recorded user activity.
- Changing the posting-check selection to skip watch discoveries (an alternative to deletion that is not requested here).
- Backup folder cleanup outside `<data_dir>/backups/` rotation.
- `--created-since` and `postingDate` / `lastCheckStatus` fields (separate Cursor PR).
- A command to list or forget tombstones. An explicit add through `create_job_from_url_with_careers` is the override described in Requirement 6.

## Requirements

### Requirement 1: Lower the default run cap to 10 everywhere it applies

**User Story:** As the owner of the live database, I want the default run-history cap to be 10 runs instead of 50, so that the database and every backup shrink.

#### Acceptance Criteria

1. THE default value of `--keep-runs` on `jt maintenance prune` SHALL be 10.
2. THE automatic daily maintenance pass SHALL use a default `keep_runs` of 10.
3. THE Per_Run_Prune SHALL keep at most 10 terminal runs. IF only Maintenance_Prune were lowered, the next finished run's Per_Run_Prune would still allow 50 runs to accumulate between daily passes; therefore the shared constant SHALL change, or both call sites SHALL use 10.
4. Explicit `--keep-runs N` SHALL keep working as today.
5. Tests that assert the default of 50 SHALL be updated to 10.

### Requirement 2: Automatic VACUUM reclaim

**User Story:** As the owner, I want lowering the cap to actually shrink the file, not just free pages inside it.

#### Acceptance Criteria

1. The automatic history prune SHALL remain subject to its 24-hour gate. Automatic VACUUM SHALL be evaluated independently on LaunchAgent/CLI runs, including when that gate skips pruning. Keep the 7-day cooldown since the last successful VACUUM recorded by history maintenance and the 16 MiB free-page threshold. Desktop runs SHALL never VACUUM automatically.
2. WHEN an eligible LaunchAgent/CLI run has at least 16 MiB free and the cooldown has elapsed, it SHALL VACUUM and stamp `maintenance_last_vacuum_at` after success. A desktop run that just stamped `maintenance_last_prune_at` SHALL NOT postpone this VACUUM. A failed VACUUM SHALL leave the last successful VACUUM timestamp unchanged so a later eligible run can retry.
3. Record the footprint for a dry run and a manual prune on a consistent copy of the live database. Verify automatic reclaim separately on a fresh copy with controlled timestamps and no preceding manual VACUUM. Include a desktop pass followed by a LaunchAgent/CLI pass within 24 hours. The target is roughly 50–60 MiB **reclaimed** from the main database file. Report the final database size and WAL size separately. The December 11 simulation reclaimed 55.9 MiB and left a 63.9 MiB database.
4. `jt maintenance prune` without `--no-vacuum` SHALL keep VACUUMing unconditionally.

### Requirement 3: Retention safety guarantees unchanged

**User Story:** As a user, I want retention changes to never remove my jobs or current state.

#### Acceptance Criteria

1. Maintenance SHALL NOT delete from `jobs`, `job_events`, `companies`, `company_watches`, `careers_page_reviews`, or `app_settings` (except writing its own maintenance timestamps).
2. Maintenance SHALL keep the newest terminal run, the newest careers snapshot per company, and per job the newest evidence row plus the newest conclusive (active/closed) evidence row.
3. Maintenance SHALL never delete runs that are still active.
4. Existing retention tests SHALL keep passing with the new default.

### Requirement 4: `jt watches prune` command surface

**User Story:** As the owner, I want a command that removes stale watch discoveries that meet the safety rules, so that the hourly check stops re-checking them.

#### Acceptance Criteria

1. THE CLI SHALL add `jt watches prune` with `--older-than-days <N>` (default 30, range 0..=36500; 0 means any age), `--disposition <LIST>` (comma-separated `new`, `dismissed`; default `new,dismissed`), `--include-legacy`, `--dry-run`, `--yes`, `--no-backup`, `--vacuum`, the recovery modes `--refresh-csv-only` and `--vacuum-only`, and the global `--json` / `--quiet`.
2. `--disposition` SHALL reject `saved` and any other value.
3. `--older-than-days` SHALL be measured against `jobs.created_at` (discovery time).
4. `jt watches` with no subcommand and `jt watches list` SHALL behave as today.

### Requirement 5: Protect tracked jobs and recorded user edits

**User Story:** As a user, I want prune to never remove a saved, manual, archived, or non-wishlist job, and protect wishlist discoveries with evidence of user edits.

#### Acceptance Criteria

1. A candidate SHALL satisfy all of: `source IN ('greenhouse','lever','ashby')`; `watch_disposition IN` the selected dispositions; `watch_disposition != 'saved'`; `status = 'wishlist'`; `is_favorite = 0`; `applied_at IS NULL`; `notes IS NULL OR trim(notes) = ''`; `appeal IS NULL`; `application_ease IS NULL`; `salary_min IS NULL`; `salary_max IS NULL`; `description IS NULL OR trim(description) = ''`.
2. A candidate SHALL have no `job_events` row whose `type` is outside (`discovered_from_watch`, `posting_state_changed`, `dismissed_from_watch`), and SHALL have no `job_documents` rows. `posting_state_changed` stays allowed: the hourly check writes it, and treating it as user activity would make the prune delete nothing. `reset_watch_dismissal` is not in that list, so a reset row is kept.
3. Rows with `watch_disposition = 'saved'`, `watch_disposition IS NULL` (manual), or `status != 'wishlist'` (including `archived`, `applied`, `rejected`, `closed`) SHALL never be deleted. Stored salary and description remain protection signals, including for rows written before this release.
4. Protected rows that match disposition and age but fail a safety rule SHALL be counted and reported as `protected`, not deleted. The report SHALL include each protected row's `id`, `title`, `companyName`, and `disposition`.
5. Starting with schema version 2, new watch discoveries SHALL be marked as edit-tracked at insertion. The shared job-update service SHALL record a durable `watch_discovery_edited` event in the same transaction as any effective user edit to a pending or dismissed discovery's editable job fields, including title, URL, location, or a cleared job-level value. Effective no-ops and automatic watch/check updates SHALL leave no such event.
6. Existing discoveries SHALL remain legacy because some historical edits left no event. Protect legacy rows by default. `--include-legacy` SHALL waive only the edit-tracking requirement, leaving every other protection in force. Help SHALL explain that a legacy row may have historical edits that cannot be detected. When legacy opt-in is active, include that warning in previews, the confirmation or refusal, and the final summary. The JSON summary SHALL include `includeLegacy` so automation can distinguish the two modes.
7. Tests SHALL cover every field, event, and attachment protection, title-only, URL-only, and location-only user edits, a value added and later cleared, no-ops, automatic updates, and legacy rows with and without opt-in.

### Requirement 6: Tombstones prevent rediscovery

**User Story:** As a user, I want pruned watch postings to stay gone, so that the next hourly watch sync does not re-insert them as new and undo the cleanup.

#### Acceptance Criteria

1. WHEN `jt watches prune` deletes a row, THE CLI SHALL record a Tombstone with its stored `canonical_url`, `source`, `source_external_id`, `company_id`, disposition at prune time, and prune timestamp, in the same transaction as the delete. `canonical_url` is the value already stored on the job, which `normalize_canonical_url` produced.
2. THE tombstone insert SHALL be idempotent on `canonical_url` (`ON CONFLICT(canonical_url) DO UPDATE` of the other columns). A second prune of the same URL SHALL update the Tombstone and SHALL NOT fail the batch.
3. WHEN `apply_watch_sync` would insert a remote role, and only after both the `(source, source_external_id)` lookup and the `canonical_url` lookup have failed, THE sync SHALL skip the insert if a Tombstone matches that role's canonical URL (normalized with `normalize_canonical_url`) or its (`source`, `source_external_id`) when `source_external_id` is not null. An existing job SHALL still be updated. The skipped remote id SHALL remain in the set of ids seen on the board, so it does not mark some other local job missing.
4. WHEN a job is created through `create_job_from_url_with_careers`, THE create SHALL delete tombstones for the canonical URL and, when offline URL parsing yields a recognized ATS provider and posting ID, for that same provider and posting ID. For URLs without a recognized ID, clearing is by canonical URL. Do this inside `create_job_from_url_with_careers_inner`, under the existing `job_create` savepoint, so a failed insert rolls the delete back. Single `jt add`, `jt add --file`, and the desktop create command all use that function. Do not clear the tombstone only in a CLI handler, and do not add a Tauri command.
5. A Tombstone SHALL remain until that create path clears it. A pruned posting SHALL NOT reappear because it closed and later reopened or the watch filter was widened. Background CSV merge SHALL skip missing jobs that match a tombstone by the same URL or recognized provider identity before attempting a create.
6. THE tombstone table SHALL be created idempotently by `migrate` (`CREATE TABLE IF NOT EXISTS`), along with the edit-tracking column, and the schema version SHALL advance from 1 to 2. Test a genuine version-1 database opened through the normal connection path, then reopen it to verify idempotence. Keep the existing newer-schema rejection. Restart the desktop and replace any active runner using the old binary before the first real watch prune so older sync code cannot bypass tombstones.
7. A test SHALL prune a discovery, run `apply_watch_sync` with that role still on the board, and assert it is not re-created. A test SHALL create a job for a tombstoned canonical URL through `create_job_from_url_with_careers` and assert the Tombstone is gone, including through `jt add --file`. Also test a provider URL change with a stable ID, exact-URL fallback on a custom URL, an unrelated provider/ID, and preservation of tombstones on failed create or batch rollback.

### Requirement 7: Confirmation, transaction, backup, CSV

**User Story:** As a user, I want prune to be previewable, confirmed, atomic, and backed up.

#### Acceptance Criteria

1. Preview, dry-run, and confirmation refusal SHALL use a dedicated read-only connection. They SHALL create no database or directories, perform no migration, mark no backfill conflict reported, and take no backup. A version-1 database SHALL preview with all discoveries treated as legacy. A missing database SHALL produce a clear error and leave the path absent. Unsupported versions SHALL fail with guidance to use a compatible build or upgrade the database separately. `--dry-run` needs no `--yes` and takes precedence over `--vacuum`.
2. A real delete SHALL require `--yes` when `--json` is set, `--quiet` is set, or stdin is not a terminal, matching `jt delete`. In an interactive terminal without `--yes` and without `--quiet`, THE CLI SHALL prompt for confirmation. The prompt and the non-interactive refusal SHALL show per-disposition candidate counts and protected counts, not one line per job.
3. WITHOUT confirmation, THE CLI SHALL delete nothing and exit nonzero. `--quiet` SHALL NOT prompt.
4. Freeze the previewed candidate IDs and dispositions for confirmation. After confirmation, the normal write open may upgrade the schema. Reserve the writer with `BEGIN IMMEDIATE` and revalidate the frozen set with the same cutoff and safety rules. Never add candidates or delete a row whose disposition changed after preview. If rows remain, use `pre_write_backup` with its separate reader before any delete or tombstone write, unless `--no-backup`. A backup failure SHALL abort the delete transaction.
5. Deletes SHALL run in one transaction, removing each candidate through the same child-row cleanup as `delete_job` (job_events, job_documents, posting_check_evidence) and upserting Tombstones. `delete_job` may also delete a company that has no jobs, watch, snapshot, review, or stability scores left; a watched company stays.
6. Before backup or deletion, the CLI SHALL refuse a prune if the configured CSV has pending edits. Hold the CSV lock across the check, delete, and refresh. After committing deletions, attempt one CSV export and preserve any CSV edits detected since the first check. An explicitly requested VACUUM is a separate post-commit operation and SHALL still be attempted if CSV refresh fails.
7. If no rows survive revalidation, take no backup and perform no deletes or tombstone writes. An ordinary prune with zero deletions skips CSV refresh and VACUUM. The explicit recovery modes work with zero candidates and never delete jobs, import CSV, or take backups. They are mutually exclusive and reject explicit prune filters, `--dry-run`, `--no-backup`, and `--vacuum`. `--vacuum-only` requires `--yes`.
8. Report committed deletion counts and the backup path even if CSV refresh, VACUUM, or final footprint measurement fails. Return nonzero with the failed steps and independent recovery commands. A retry must never depend on finding more rows to delete.

### Requirement 8: Output and space reclaim

**User Story:** As an agent, I want a compact machine-readable summary with per-disposition counts.

#### Acceptance Criteria

1. WITH `--json`, THE CLI SHALL print one object with `dryRun`, `mode` (`prune`, `refreshCsvOnly`, or `vacuumOnly`), `includeLegacy`, `olderThanDays`, `cutoff` (`null` when `--older-than-days` is 0), `dispositions`, `deleted` (counts per disposition `new` and `dismissed`, on both dry-run and real runs), `totalDeleted`, `protected`, `backupPath`, `vacuumed`, `skippedAfterConfirmation`, `warnings`, `postCommitErrors`, and `before` / `after`. `dryRun: true` means `deleted` is what would be deleted and nothing was written. Do not switch the key to `wouldDelete`. `protected` SHALL be an object with per-disposition counts plus `rows`: every protected match, each with `id`, `title`, `companyName`, and `disposition`. `after` SHALL be `null` on a dry-run. On a real run, measure it after the requested work, or return `null` and report a footprint error. `skippedAfterConfirmation` is the count of previewed candidates dropped during revalidation. `warnings` contains human-readable notices, including the legacy opt-in warning when applicable. `postCommitErrors` is an array of objects with `step` and `message`; it is empty on success and in previews. A failure after a prune commit or during a recovery operation SHALL use the same single JSON object and a nonzero exit. Set `vacuumed` to true only when the requested VACUUM operation completes successfully.
2. Human output SHALL print the same counts and, on dry-run, say nothing was written. Keep protected row details in JSON and report each recovery diagnostic once.
3. An ordinary `jt watches prune` SHALL leave free pages available for reuse. For immediate reclaim, document `jt watches prune --yes --vacuum`, with `--include-legacy` only when intended. Apply the new run cap first if combining run history and watch cleanup in one VACUUM, using a completed run or `jt maintenance prune --no-vacuum`. Explain that a later backup-producing `jt maintenance prune` rotates away the watch-prune recovery snapshot unless it was copied elsewhere. Use `jt sync` against the same data directory to apply pending CSV edits. When replacing the mirror is intended, use `jt watches prune --refresh-csv-only` for an export-only CSV recovery and `jt watches prune --vacuum-only --yes` for VACUUM recovery. Both can run independently of deletion.
4. WITH `--quiet` and `--json`, THE CLI SHALL print only that object. WITH `--quiet` and without `--json`, success SHALL print nothing.

### Requirement 9: Documentation

**User Story:** As an agent author, I want `AGENTS.md` and the README to document the new defaults and command.

#### Acceptance Criteria

1. `AGENTS.md` SHALL state the new default and per-run cap of 10, the independent Auto_Vacuum gates, watch-prune safety rules, legacy opt-in, backup rotation and recovery, and the immediate reclaim sequence. Document the canonical-URL and recognized ATS-ID override through single `jt add`, `jt add --file`, or desktop create. Widening a watch filter or reopening a posting does not clear a tombstone. No list or forget command is added.
2. `README.md` SHALL update "Defaults: --keep-days 30 --keep-runs 50" to 10 and add a `jt watches prune --dry-run` example.
3. `--help` for `maintenance prune` SHALL say default 10 runs; `--help` for `watches prune` SHALL describe the flags, the safety rules (including salary, description, and legacy edit tracking), the count-only confirmation, and the reclaim and recovery commands.
4. `scripts/documentation-contract.test.ts` SHALL keep passing.
