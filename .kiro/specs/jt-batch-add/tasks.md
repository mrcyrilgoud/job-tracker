# Implementation Plan — One-pass and batch `jt add`

## Overview

Add optional appeal, application ease, and salary to single-URL `jt add`, and add `jt add --file` / `-F` so several keepers insert in one transaction with one backup and one CSV refresh.

## Tasks

Work is in `src-tauri/src/cli/` (`args.rs`, `handlers.rs`, `mod.rs`, new `add_batch.rs`) plus `AGENTS.md` and `README.md`. Reuse `create_job_from_url_with_careers`, `update_job`, `set_job_favorite`, `resolve_job_metadata`, `parse_salary_bound`, `pre_write_backup`, and `sync_csv_after_mutation`. Each step should leave existing CLI tests passing.

- [x] 1. Extend `AddArgs` and dispatch
  - Make the positional URL `Option<String>` with `required_unless_present = "file"`.
  - Add `--appeal` and `--application-ease` with `clap::value_parser!(i64).range(1..=5)`, the same parser `UpdateArgs` uses.
  - Add `--salary-min` and `--salary-max` with `value_parser = parse_salary_bound`, so a negative, a non-digit, or an empty value returns `SALARY_BOUNDS_MESSAGE`. Do not use clap `range(0..)`.
  - Add `--file` / `-F` `<PATH|->`, and batch-only `--dry-run`, `--continue-on-error`, `--no-backup`, and `--skip-scrape` (`requires = "file"`).
  - Reject `--file` combined with a URL or a single-add flag (clap `conflicts_with`, or a check in `handle_add` if the defaulted `--status` defeats conflicts).
  - In `cli/mod.rs`, read the Add_File before opening SQLite when `--file` is present. Update the `AddArgs { ... }` literal near the round-trip test (around `cli/mod.rs:873`).
  - Tests: plain add still parses; scored add parses; `--appeal 6` is a clap range error; `--salary-min -1` and `--salary-min 1.5` use `SALARY_BOUNDS_MESSAGE`; `add --file keepers.jsonl`, `add -F keepers.jsonl`, and `--file -` parse; `--dry-run` without `--file` is rejected.
  - _Requirements: 1.1, 1.3, 1.4, 2.1, 2.2, 2.5, 4.1, 4.2_

- [x] 2. Single-URL add with scores and salary
  - Check salary min against max with `SALARY_BOUNDS_MESSAGE` before any create.
  - When any new score or salary flag is set, wrap create and `update_job` in `SAVEPOINT add_with_scores`. `create_job_from_url_with_careers` and `update_job` keep their own nested savepoints. On either error, `ROLLBACK TO add_with_scores` and `RELEASE` before returning. Do not use `?` on the create while that savepoint is open.
  - Keep today's favorite handling: `let _ = set_job_favorite`, then set the in-memory `is_favorite` flag even if that call fails. Keep one CSV sync and the `{ job, company }` JSON / human output. The new values appear on `job`.
  - With no new score or salary flags, do not open `add_with_scores` and do not call `update_job`.
  - Tests: scored single add stores appeal, ease, and salary; an inverted salary range leaves no job; a single add without the new flags keeps its output and creates no `backups/`; a duplicate URL still errors.
  - _Requirements: 1.1, 1.2, 2.3, 2.4, 2.6, 3.1, 3.3, 6.5_

- [x] 3. JSONL row parser for batch add (`cli/add_batch.rs`)
  - Parse `url` (required, non-empty), `title`, `company` / `companyName` / `company_name`, `status`, `appliedAt` / `applied_at`, `notes`, `description`, `location`, `appeal`, `applicationEase` / `application_ease`, `salaryMin` / `salary_min`, `salaryMax` / `salary_max`, and `favorite`.
  - Accept a score or salary as a JSON integer or a digit-only string, using the same grammar as `parse_score` and `parse_salary_amount`. JSON `null` is a row error, not a clear.
  - Row errors: unknown keys, `delete`, duplicate aliases, wrong types, invalid status, out-of-range scores, and salary values `jt apply` would reject. Report the Source_Line (1-based, blank lines still count). Skip blank and whitespace-only lines.
  - Apply Single_Add defaults: omitted status is `wishlist`; `today` / `now` promotes wishlist to `applied`. Omitted `favorite` means not favorite. Present `favorite` must be a boolean.
  - Unit tests: aliases, defaults, unknown and `delete` keys, digit-string salary, `null` salary rejected, whitespace-only lines, `favorite` omitted versus `true`.
  - _Requirements: 3.1, 3.2, 4.4, 4.5, 4.6, 4.7, 4.8, 4.9, 4.10, 4.11_

- [x] 4. Planning: duplicates and metadata resolution before any write transaction
  - Compute canonical URLs. Look up existing jobs by `canonical_url`, including watch rows, and mark `exists` with id, status, and `watchDisposition`, without modifying the job. Mark a later same-file canonical URL `duplicate_in_file` with the earlier Source_Line. A URL that fails normalization is `failed`.
  - Resolve metadata only for rows that will be inserted. Skip the fetch when the row has non-blank title and company, or when `--skip-scrape` is set (then `guess_title_from_url` / `Unknown company`). A failed fetch is not a row error; keep today's `.ok()` fallback. Single_Add still fetches even when title and company were both supplied.
  - Do all of this before `BEGIN IMMEDIATE`.
  - Tests: an existing watch posting is `exists` and unmodified; an in-file duplicate is skipped; the fetch is not called when title and company are given.
  - _Requirements: 5.1, 5.2, 5.3, 5.4, 5.5, 6.1, 6.2, 6.3, 6.4_

- [x] 5. Batch transaction, one backup, one CSV refresh
  - If `--continue-on-error` is omitted and any row is already `failed`, do not open a write transaction, do not take a backup, and do not refresh the CSV. Report the bad rows as `failed` and the other valid rows as `not_applied` with `not applied because another row failed: ...`.
  - Otherwise `BEGIN IMMEDIATE`, re-check duplicates, and convert a late `A job with this URL is already tracked` into `exists`.
  - Make `pre_write_backup` `pub(crate)` without changing its signature. Call it only after that re-check, only when at least one row will still be inserted, and not with `--no-backup` or `--dry-run`. It must use its separate read-only connection while the writer is in a transaction. A backup failure aborts before any insert and leaves the previous snapshot.
  - Per-row `SAVEPOINT add_row`: create, then `update_job` for scores or salary, then `set_job_favorite` only when `favorite` is true. Propagate a favorite error so the row savepoint rolls back. Do not copy Single_Add's `let _ = set_job_favorite`.
  - Without `--continue-on-error`, the first in-transaction failure rolls the outer transaction back, sets `added` to 0, marks inserted rows `not_applied` with `rolled back because a later row failed: ...`, keeps the backup, and does not refresh the CSV.
  - With `--continue-on-error`, commit the successful rows and call `sync_csv_after_mutation` once if any insert committed. `exists` and `duplicate_in_file` do not cause a rollback.
  - Tests: three-row add leaves one backup and one CSV refresh; an all-`exists` batch takes no backup and does not refresh the CSV; a parse error takes no backup; an in-transaction all-or-nothing failure leaves the database and CSV unchanged, keeps the backup, and reports `added` 0; `--continue-on-error` commits the good rows; `--no-backup` creates none; a favorite error fails that row; omitted favorite does not favorite the job.
  - _Requirements: 3.4, 7.1, 7.2, 7.3, 7.4, 7.5, 7.7, 7.8, 7.9, 8.1, 8.2, 8.3, 8.4, 8.5_

- [x] 6. Dry-run and per-row summary
  - Emit `{ dryRun, backupPath, added, skipped, failed, results[] }`. `added` counts only committed inserts. `skipped` counts `exists` and `duplicate_in_file`. `failed` counts results with `ok` false, including `not_applied`.
  - Each result includes `ok`, `line` (Source_Line), `url`, `outcome`, `id` when known, `status`, `title`, `companyName`, and `error` when `ok` is false. An `exists` row includes `watchDisposition` when the job has one.
  - Dry-run reports `planned` and writes nothing, including no backup and no CSV refresh. An empty or whitespace-only file exits 0 with all counts at 0 and does not open SQLite.
  - Human output is one line per row plus a totals line. `--quiet` with `--json` prints only the summary object.
  - Exit nonzero when `failed > 0`, using `BATCH_UPDATE_FAILED_CODE` with category `summary` so no second error object prints.
  - Tests: dry-run summary and no writes; empty file; per-row errors appear in `results` with the two `not_applied` error prefixes.
  - Property test in `add_batch.rs`: **Property 1: Batch summary counts are the outcome tally**. Use `proptest` for at least 100 generated result lists. `added` equals the count of `outcome` `added`, `skipped` equals `exists` plus `duplicate_in_file`, and `failed` equals the count of `ok` false. `planned` counts toward neither `added` nor `skipped`.
  - **Validates: Requirements 9.1**
  - _Requirements: 4.12, 7.6, 9.1, 9.2, 9.3, 9.4, 9.5, 9.6, 9.7, 9.8, 9.9, 9.10_

- [x] 7. Docs and help
  - `jt add --help`: new flags, `-F`, batch semantics, Single_Add versus Batch_Add duplicate handling, and scrape skipping.
  - `AGENTS.md` and `README.md`: scored single add, `jt add --file` / `-F`, `--dry-run`, `--continue-on-error`, `--no-backup`, `--skip-scrape`, one transaction, one rotated backup through `pre_write_backup`, one CSV rewrite after a committing batch, a rolled-back batch keeps its backup and reports `added` 0, duplicates skipped as `exists` in batch but an error in single add, title-and-company rows skip the page fetch, and never auto-favorite.
  - Run `node --test scripts/documentation-contract.test.ts` (or the repo's docs test command).
  - _Requirements: 3.5, 6.6, 10.1, 10.2, 10.3, 10.4, 10.5, 10.6_

- [x] 8. Checkpoint — verify batch add
  - Run `cargo test` for the crate and confirm the existing add tests still pass.
  - On a copy of the live database (never the live file), dry-run a 3-row file that includes one already-tracked URL and confirm `planned` / `exists`, no backup, and no CSV refresh.
  - _Requirements: 1.1, 6.2, 7.6, 9.6_

## Notes

`jt update` / `jt apply` already accept salary, and list already accepts `--created-since`, `postingDate`, and `lastCheckStatus`. Do not change those commands. Do not add fields to `UpdateArgs`, `ApplyArgs`, `ApplyRow`, `ListArgs`, or `WatchListArgs`, and do not change `cli/project.rs`. Making `pre_write_backup` `pub(crate)`, or `pub(crate)` on `parse_score` / `parse_salary_amount`, is allowed only if their signatures and `jt apply` results stay the same. JSON `null` clears a salary on `jt apply` and must be a row error on add. Single_Add still swallows a favorite error. Batch add must not.

## Task Dependency Graph

```json
{
  "waves": [
    { "id": 0, "tasks": ["1", "3"] },
    { "id": 1, "tasks": ["2", "4"] },
    { "id": 2, "tasks": ["5"] },
    { "id": 3, "tasks": ["6"] },
    { "id": 4, "tasks": ["7"] },
    { "id": 5, "tasks": ["8"] }
  ]
}
```
