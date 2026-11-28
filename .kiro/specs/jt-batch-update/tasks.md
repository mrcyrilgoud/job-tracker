# Implementation Plan — Batch `jt update` and `jt apply`

All work is in `src-tauri/src/cli/` (args, handlers, `run_cli`, tests) plus a small backup helper that uses `DataPaths`. Reuse `update_job`, `archive_job`, `unarchive_job`, `resolve_target_job_id`, and `sync_csv_after_mutation`. Do not call `delete_jobs`. Do not change one-target `jt update` output. Each step should leave existing CLI tests passing.

- [x] 1. Extend `UpdateArgs` for multiple targets and add `jt apply`
  - Change `UpdateArgs.target: String` to `targets: Vec<String>` with `num_args = 1..`, following `DeleteArgs`.
  - Add `--dry-run`, `--continue-on-error`, and `--no-backup` as batch-only flags (error if used with a single target, so Single_Update stays unchanged and does not write a ~117 MB backup).
  - Add `Commands::Apply(ApplyArgs)` with required `--file` (`-` = stdin) and the same three flags.
  - Dispatch `Apply` in `run_cli`.
  - Update every compile site (`parses_update_args`, `update_args()`, `args.target` uses) so one positional becomes `targets[0]`.
  - Tests: parse one target (still works), parse two targets + `--status`, parse `apply --file triage.jsonl` and `--file -`.
  - _Requirements: 1.1, 1.2, 1.3, 2.1, 2.6, 3.1_

- [x] 2. Extract Single_Update mapping and keep one-target behavior
  - Pull flag → `UpdateJobInput` (including `--append-note` concat, `today`/`now` applied dates, explicit-only favorite, archive short-circuit) into a shared helper used by one-target and batch paths.
  - `targets.len() == 1` still prints today's `JobDetail` JSON / human text and still calls `sync_csv_after_mutation` once; no Pre_Write_Backup.
  - Re-run existing update tests (appeal, ease, closed status, CSV cell, favorite flags).
  - _Requirements: 1.1, 1.2, 1.3, 1.4, 9.1, 9.2_

- [x] 3. JSONL row parser for `jt apply`
  - Accept `id` | `url` | `target`, camelCase fields listed in Requirement 3, and snake_case / `appendNote` aliases.
  - Omitted key = leave unchanged; conflicting clear/set pairs and out-of-range scores are row errors.
  - Reject `delete` / unknown keys (do not silently ignore a typo).
  - Unit-test append-note mapping, alias acceptance, delete-key rejection, favorite omitted vs explicit.
  - _Requirements: 3.2, 3.3, 3.4, 3.5, 3.6, 3.8, 8.1, 8.2, 9.1, 9.2_

- [x] 4. Batch transaction, one CSV refresh, no deletes
  - Implement `handle_batch_update`: resolve all targets, reject duplicate resolved ids, `BEGIN IMMEDIATE`, per-row `update_job` / archive helpers, All_Or_Nothing rollback vs `--continue-on-error` savepoints, `COMMIT`.
  - Call `sync_csv_after_mutation` exactly once after a commit that includes at least one successful write; never inside the row loop; never after a full rollback; never on `--dry-run`.
  - Do not call `delete_jobs`. `status=closed` and `--archive` keep today's keep-the-job semantics.
  - Tests: two-id status update writes two `status_changed` events and one CSV that reflects both; all-or-nothing mid-batch failure leaves DB + CSV untouched; `--continue-on-error` commits successes and syncs CSV once; apply JSONL `delete` does not remove the job.
  - _Requirements: 2.2, 2.3, 2.4, 2.5, 3.7, 4.1, 4.2, 4.3, 4.4, 4.5, 4.6, 7.1, 7.2, 7.3, 8.1, 8.2, 8.3_

- [x] 5. One pre-write backup and `--dry-run` summary
  - Add `backup_db_once` that copies `paths.db_path` (+ `-wal`/`-shm` if present) once into `<data_dir>/backups/`.
  - Take it only for Batch_Update writes, not on `--dry-run`, `--no-backup`, or Single_Update. Backup I/O failure aborts before writes.
  - Emit the summary envelope (`dryRun`, `backupPath`, `applied`, `failed`, `results[]` with `ok`, `target`, `id`, `status`, `error`).
  - Exit 0 only when `failed == 0`.
  - Tests: two-row apply creates exactly one backup file; `--no-backup` and `--dry-run` create none; dry-run writes nothing; per-row errors appear in `results`.
  - _Requirements: 5.1, 5.2, 5.3, 5.4, 6.1, 6.2, 6.3, 6.4, 6.5_

- [x] 6. Favorite invariance test and docs
  - Assert a multi-id status/score batch does not change `is_favorite` for previously favorited and unfavorited jobs unless `--favorite` / JSONL `favorite` is explicit.
  - Update `AGENTS.md` and `README.md`: multi-id update, `jt apply --file`, `--dry-run`, `--continue-on-error`, `--no-backup`, one transaction / one ~117 MB backup / one CSV rewrite, no deletes through apply, never auto-favorite, Single_Update unchanged. Permanent deletion remains `jt delete --yes`.
  - Confirm `--help` text for `update` and `apply`.
  - _Requirements: 5.5, 8.4, 9.1, 9.2, 9.3, 9.4, 10.1, 10.2, 10.3, 10.4_

- [x] 7. Verify
  - Run existing CLI tests plus the new batch/apply tests.
  - Sanity-check one-target `jt update --json` still returns a `JobDetail`, does not create `backups/`, and still refreshes CSV once; `jt delete` still works independently.
  - _Requirements: 1.1–1.4, 8.3_

