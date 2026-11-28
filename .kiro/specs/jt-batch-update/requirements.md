# Requirements Document

## Introduction

This feature lets agents apply a triage pass in one `jt` invocation instead of one `jt update` per job. Today `UpdateArgs.target` is a single `String`. Each call opens SQLite, runs `update_job` (which already writes a `status_changed` event inside a `SAVEPOINT job_update`), and then calls `sync_csv_after_mutation`. Agents that copy the live database before every write also pay a full ~117 MB copy per job, because the CLI itself does not currently take a pre-write backup and the database is dominated by unpruned run history.

This spec adds (1) multi-target `jt update id1 id2 ...` with the same flags applied to every resolved job, and (2) `jt apply --file <jsonl>|` `-` for per-row field maps. Both paths use a single SQLite transaction, at most one pre-write database backup, and exactly one CSV mirror refresh after a successful write batch. Batch mode never deletes jobs. Today's single-job `jt update`, `jt delete`, and `jt note` behavior stays unchanged. Jobs are never auto-favorited.

This work is CLI-only. It does not change Tauri IPC or add a retention/VACUUM job.

## Glossary

- **Single_Update**: Today's `jt update <one target> [flags]` path implemented by `handle_update` in `src-tauri/src/cli/handlers.rs`.
- **Batch_Update**: Either `jt update` with two or more targets, or any `jt apply` invocation.
- **Apply_File**: A UTF-8 JSON Lines file (`.jsonl`). Each non-empty line is one JSON object naming a job and the fields to change. `--file -` means stdin.
- **UpdateJobInput**: The existing mutation struct in `src-tauri/src/jobs/service.rs` (`#[serde(rename_all = "camelCase")]`).
- **Status_History**: A `job_events` row with `type = 'status_changed'` that `update_job` already inserts when status actually changes.
- **CSV_Mirror**: The Jobs CSV written by `sync_csv_after_mutation` / `export_jobs_csv`.
- **Pre_Write_Backup**: One filesystem copy of `paths.db_path` (`job-tracker.db`, plus `-wal`/`-shm` if present) taken before the batch transaction. Today's agent-side backups copy the full ~117 MB database; this command must not multiply that cost per row.
- **All_Or_Nothing**: Default Batch_Update semantics: any row error rolls back every change in the batch.
- **Continue_On_Error**: Opt-in Batch_Update semantics (`--continue-on-error`): failed rows are recorded and later rows still run; successful row writes are committed.

## Out of scope

- Permanent deletion in any batch path. `jt delete` already accepts multiple ids, `--dry-run`, `--yes`, and a single transaction (`DeleteArgs` / `handle_delete`). Batch_Update shall not grow a delete operation and shall not call `delete_jobs`.
- `jt exists`, field selection / `--compact` (see `.kiro/specs/jt-compact-reads/`), history retention, and VACUUM.
- Changing Single_Update flags, favorite defaults, or the JSON/human output of a one-target `jt update`.
- Editing citations (the CLI still has no citation-editing flag).
- Salary fields (`UpdateJobInput.salary_min` / `salary_max` exist for IPC but have no `jt update` flags today; do not add them through `jt apply` in this spec).

## Requirements

### Requirement 1: Compatibility of today's single-job `jt update`

**User Story:** As an existing script or agent that already runs `jt update <id> --status applied --json`, I want that command to keep the same arguments, side effects, and output, so that only intentional batch invocations change behavior.

#### Acceptance Criteria

1. WHEN `jt update` is invoked with exactly one target (id, unique prefix, or URL) and without `--file`, THE CLI SHALL preserve today's Single_Update behavior: the same flag set, the same `resolve_target_job_id` rules, the same `UpdateJobInput` mapping, the same `status_changed` event behavior, the same favorite / archive short-circuit rules, the same JSON or human output, and one `sync_csv_after_mutation` call as today.
2. THE implementation SHALL NOT require new flags (such as `--yes`) for a one-target update.
3. WHEN a one-target update is run, THE CLI SHALL NOT take a Pre_Write_Backup (backups are a Batch_Update concern only, so everyday single edits do not write another ~117 MB file).
4. `jt delete`, `jt note`, `jt add`, and `jt description` SHALL remain unchanged.

### Requirement 2: Multi-target `jt update`

**User Story:** As an agent applying the same status or score change to several already-known jobs, I want to pass multiple ids to `jt update`, so that one invocation updates all of them.

#### Acceptance Criteria

1. THE `update` subcommand SHALL accept one or more targets (`num_args = 1..`), each a job id, unique prefix, or URL, following the same resolution rules as today's `target: String` and as `jt delete`'s `targets: Vec<String>`.
2. WHEN two or more targets are supplied, THE CLI SHALL apply the same parsed flags to every resolved job (status, `--append-note`, scores, title, location, and every other existing update flag).
3. WHEN two or more targets are supplied, THE invocation is a Batch_Update and SHALL follow Requirements 4–9 (one transaction, one backup, one CSV refresh, no deletes, summary JSON).
4. IF any target is missing or ambiguous, THEN under All_Or_Nothing THE CLI SHALL change no jobs, take no CSV refresh, and exit nonzero. Under `--continue-on-error` THE CLI SHALL record that row as failed and continue.
5. IF the same job is resolved more than once in one invocation (duplicate ids or a URL and an id that map to one job), THEN THE CLI SHALL reject the batch before writing (nonzero exit, no changes) and name the duplicated id.
6. `--help` SHALL show that multiple targets are accepted and that flags apply to every target.

### Requirement 3: `jt apply --file` JSONL (or stdin)

**User Story:** As an agent running a mixed triage pass, I want to apply per-job field changes from a JSONL file or stdin, so that each row can have a different status, note, or score without one process per job.

#### Acceptance Criteria

1. THE CLI SHALL add an `apply` subcommand: `jt apply --file <path>` and `jt apply --file -` (stdin). `--file` is required.
2. THE CLI SHALL treat each non-empty line as one JSON object. Blank lines SHALL be skipped. Lines that are not a JSON object SHALL be a row error.
3. EACH row SHALL identify the job with exactly one of `id`, `url`, or `target` (string). An object with none of those, or more than one that disagree after resolution, is a row error. `id` and `url` that resolve to the same job are accepted.
4. EACH row MAY include any subset of the fields already supported by Single_Update, using camelCase wire names (snake_case aliases accepted). Supported keys:
   - `status`
   - `appliedAt` (including the `today` / `now` tokens today's CLI accepts)
   - `notes` (replace) and `appendNote` (aliases: `notesAppend`, `notes_append`, `append_note`) — same combine behavior as `--append-note` in `handle_update`
   - `description`, `clearDescription`
   - `title`, `company` / `companyName`, `location`
   - `appeal`, `clearAppeal`
   - `applicationEase`, `clearApplicationEase`
   - `companyStability`, `clearCompanyStability`, `companyStabilityRationale`, `clearCompanyStabilityRationale`
   - `employmentStability`, `clearEmploymentStability`, `employmentStabilityRationale`, `clearEmploymentStabilityRationale`
   - `archive`, `unarchive`
   - `favorite`, `unfavorite` (only when the key is explicitly present; see Requirement 9)
5. A key that is omitted SHALL leave the stored value unchanged (same `Option` / `OptionalField` semantics as `UpdateJobInput`). JSON `null` on a clearable field SHALL mean clear, matching `Some(None)` on notes/description/scores where today's update supports a clear flag.
6. Unknown keys, conflicting pairs (for example `appeal` and `clearAppeal`, `archive` and `unarchive`, `favorite` and `unfavorite`), and out-of-range scores SHALL be row errors, using the same range messages as today's clap parsers.
7. `jt apply` is always a Batch_Update, including a one-line file, and SHALL follow Requirements 4–9.
8. `jt apply` SHALL NOT accept a `--delete` flag, a `delete` key in a JSONL row, or any other way to permanently remove a job.

### Requirement 4: Single transaction and one CSV refresh per batch

**User Story:** As a user of the live database, I want a batch to commit atomically (by default) and to rewrite `jobs.csv` only once, so that a mid-batch failure does not leave a partial pipeline or N CSV exports.

#### Acceptance Criteria

1. WHEN a Batch_Update runs without `--dry-run`, THE CLI SHALL wrap the writes in a single SQLite transaction (`BEGIN IMMEDIATE` / `COMMIT` / `ROLLBACK`, same pattern as `handle_delete` in `handlers.rs`).
2. THE implementation SHALL reuse `update_job` (and `archive_job` / `unarchive_job` when those flags/keys are set) so each row still runs inside `update_job`'s existing `SAVEPOINT job_update` and still inserts a `status_changed` event when status actually changes.
3. WHEN a Batch_Update successfully commits one or more writes, THE CLI SHALL call `sync_csv_after_mutation` **exactly once** after the transaction commits, not after each row, and not before commit.
4. WHEN a Batch_Update rolls back under All_Or_Nothing, THE CLI SHALL NOT call `sync_csv_after_mutation`.
5. WHEN `--continue-on-error` is set and at least one row write succeeded, THE CLI SHALL call `sync_csv_after_mutation` exactly once after the transaction commits.
6. `--dry-run` SHALL NOT write SQLite rows, SHALL NOT refresh the CSV, and SHALL NOT take a Pre_Write_Backup.

### Requirement 5: One pre-write backup per batch

**User Story:** As an agent that currently copies the whole ~117 MB database before every write, I want the batch command itself to take at most one backup, so that a 20-job triage pass does not create 20 full copies.

#### Acceptance Criteria

1. WHEN a Batch_Update will attempt writes (not `--dry-run`), THE CLI SHALL take exactly one Pre_Write_Backup of `DataPaths.db_path` (and sidecar `-wal`/`-shm` files if they exist) into `<data_dir>/backups/job-tracker-<UTC-or-local-ISO>.db` (or an equivalent timestamped name under `backups/`), created once before `BEGIN IMMEDIATE`.
2. THE CLI SHALL NOT copy the database once per row.
3. `--no-backup` SHALL skip the Pre_Write_Backup for callers that already copied the file.
4. A backup I/O failure SHALL abort the batch before any row is written (nonzero exit).
5. Help text and `AGENTS.md` SHALL note that each backup currently copies the full database (about 117 MB until a separate history-retention change lands).

### Requirement 6: Dry-run and per-row result summary

**User Story:** As an agent, I want a machine-readable per-row summary and a dry-run that shows what would change, so that I can plan a triage pass without writing.

#### Acceptance Criteria

1. Batch_Update SHALL accept `--dry-run`. With `--json` (the agent path), THE CLI SHALL print one JSON object with at least: `dryRun` (bool), `backupPath` (string or `null`), `applied` (number of successful writes; 0 on dry-run), `failed` (number of row errors), `unchanged` (optional count of resolved jobs with no effective change), and `results` (an array of per-row objects).
2. EACH `results[]` element SHALL include `ok` (bool), the input `target`, resolved `id` when known, and on success the resulting `status` (and enough identity to audit: `title` and `companyName` recommended). On failure it SHALL include `error` (string).
3. `--dry-run` SHALL resolve targets, validate fields, and populate `results` as if applying, but write nothing.
4. Human non-`--json` output MAY be a short table or line per row; `--quiet` with `--json` SHALL print only the summary object.
5. Exit status: 0 when every row succeeded or was a valid dry-run plan with no row errors; nonzero if any row failed (including All_Or_Nothing rollback).

### Requirement 7: All-or-nothing vs `--continue-on-error`

**User Story:** As an agent, I want a safe default that rolls back the whole batch on the first error, and an opt-in to keep going after a bad row, so that a typo cannot half-apply a triage file.

#### Acceptance Criteria

1. WHEN `--continue-on-error` is omitted and any row fails, THE CLI SHALL roll back the entire transaction, leave every job and the CSV mirror unchanged, report every planned/failed result it has, and exit nonzero.
2. WHEN `--continue-on-error` is set, THE CLI SHALL use a per-row savepoint (or equivalent) so a failed row does not roll back earlier successful rows in the same batch, SHALL continue with later rows, SHALL commit the successful writes, SHALL refresh the CSV once if any write succeeded, and SHALL exit nonzero if `failed > 0`.
3. `--continue-on-error` and `--dry-run` MAY be combined (validate every row, write nothing, still exit nonzero if any row is invalid).

### Requirement 8: Batch mode never allows deletes

**User Story:** As a user of the live pipeline, I want batch update and apply to be unable to permanently delete jobs, so that a bad JSONL file cannot wipe rows. Deletion stays on the existing `jt delete` command.

#### Acceptance Criteria

1. `jt update` with multiple targets and `jt apply` SHALL NOT accept `--delete`, `--yes` used as a delete confirm, a JSONL key `delete`, or a nested delete action.
2. THE Batch_Update implementation SHALL NOT call `delete_jobs` or otherwise `DELETE FROM jobs`.
3. Setting `status` to `closed` SHALL keep the job and record `status_changed`, exactly as Single_Update does today. `--archive` / `archive: true` SHALL archive, not hard-delete.
4. `AGENTS.md` SHALL state that permanent deletion is still only `jt delete <id> [<id>...] --yes` and is not available through `jt apply`.

### Requirement 9: Never auto-favorite

**User Story:** As a user who leaves favorites for manual UI use, I want batch updates to leave `is_favorite` alone unless a row or flag explicitly sets it.

#### Acceptance Criteria

1. WHEN a Batch_Update flag set or JSONL row does not explicitly include `favorite` / `--favorite` or `unfavorite` / `--unfavorite`, THE CLI SHALL pass `is_favorite: None` through `UpdateJobInput` and SHALL NOT change the stored favorite flag.
2. THE CLI SHALL NOT infer a favorite from status, appeal, ease, stability, notes, or archive changes.
3. `AGENTS.md` SHALL repeat the existing rule: do not pass `-f` / `--favorite` (and do not put `"favorite": true` in JSONL) unless the human explicitly asked to favorite.
4. Tests SHALL cover a batch status/score change that leaves `is_favorite` untouched, including when some jobs in the batch were already favorited.

### Requirement 10: Agent contract documentation

**User Story:** As an agent author, I want `AGENTS.md` and the README CLI section to document batch update and apply, so that triage passes use one call and one CSV rewrite.

#### Acceptance Criteria

1. `AGENTS.md` SHALL document `jt update <id> [<id>...] --status ... --json` and `jt apply --file <path> --json` (plus `--dry-run`, `--continue-on-error`, `--no-backup`).
2. `AGENTS.md` SHALL state: one transaction, one pre-write backup (unless `--no-backup`), one CSV refresh per batch, no deletes in batch/apply, never auto-favorite, and Single_Update behavior is unchanged.
3. `README.md` SHALL include at least one multi-id update example and one `jt apply --file` example.
4. `--help` for `update` and `apply` SHALL describe batch semantics, backup size, and the no-delete rule.

