# Requirements Document

## Introduction

During a hunt the agent adds 3–7 keepers. Today each keeper costs one `jt add <URL>` call, then a separate `jt apply` (or single `jt update`) call to set appeal, application ease, and salary, and often a `jt sync`. `AddArgs` has no score or salary flags, and `jt add` takes exactly one URL. Every `jt add` also rewrites the Jobs CSV once, and `resolve_add_metadata_with` performs a network metadata fetch even when `--title` and `--company` were both supplied.

This spec adds (1) optional `--appeal`, `--application-ease`, `--salary-min`, and `--salary-max` on single-URL `jt add`, applied in the same create so the job is scored in one call, and (2) batch mode `jt add --file <PATH|->` (short `-F`, matching `jt apply`) that reads JSONL (one job per line), resolves metadata before any write transaction, writes all rows in one SQLite transaction, takes at most one rotated pre-write backup through `pre_write_backup`, refreshes the CSV once after commit, and prints a per-row JSON summary in the same envelope style as `jt apply`. Existing single-URL `jt add` behavior and JSON output stay unchanged when the new flags are omitted. Jobs are never auto-favorited. Single_Add still fetches metadata even when title and company were both supplied. Only Batch_Add skips that fetch.

This work is CLI-only. It does not change Tauri IPC or the SQLite schema.

## Coordination with landed update, apply, and list fields

`jt update` / `jt apply` already accept `salaryMin` / `salaryMax`, and `jt list` / `jt watches list` already accept `--created-since`, `postingDate`, and `lastCheckStatus`. This spec stays on `jt add` and must not change those commands' behavior.

- Do not add fields to `UpdateArgs`, `ApplyArgs`, `ApplyRow`, `ListArgs`, or `WatchListArgs`, and do not change `cli/project.rs`.
- Single_Add salary flags use the existing `parse_salary_bound` (`src-tauri/src/cli/args.rs`) and `SALARY_BOUNDS_MESSAGE` in `jobs/service.rs`. Do not add a second salary parser, and do not use clap's `range(0..)`, which would emit a different error than `jt update --salary-min`.
- Put the batch-add JSONL parser and loop in a new module `src-tauri/src/cli/add_batch.rs`. It may `pub(crate)` `parse_score` and `parse_salary_amount` from `apply.rs`, or copy their grammar. Accepted numbers match `jt apply`, except JSON `null` is a row error on add (`jt apply` uses `null` to clear). Do not change `jt apply` results.
- `pre_write_backup` in `handlers.rs` is private. Make it `pub(crate)` without changing its signature or its separate read-only connection when the caller already holds a write transaction. Do not call `backup_db_once` on the connection that holds `BEGIN IMMEDIATE`.

## Glossary

- **CLI**: The `jt` command implemented in `src-tauri/src/cli/`.
- **Single_Add**: Today's `jt add <URL> [flags]` path implemented by `handle_add` in `src-tauri/src/cli/handlers.rs`.
- **Batch_Add**: `jt add --file <PATH>` or `jt add -F <PATH>` (`-` means stdin), implemented in `src-tauri/src/cli/add_batch.rs`.
- **Add_File**: A UTF-8 JSON Lines file. Each non-blank line is one JSON object describing one job to add. `--file -` means stdin.
- **Source_Line**: The 1-based line number in the Add_File, counting blank and whitespace-only lines. `results[].line` and row errors use this number.
- **Canonical_URL**: The normalized URL from `normalize_canonical_url` (`src-tauri/src/util.rs`), stored in `jobs.canonical_url`, which has a UNIQUE index (`jobs_canonical_url_uidx`).
- **Existing_Job**: Any row in `jobs` with the same Canonical_URL, including archived, closed, dismissed-watch, and untriaged-watch rows.
- **Outcome**: Per-row Batch_Add result. `added` is a committed insert (`ok: true`). `planned` is a dry-run insert (`ok: true`). `exists` and `duplicate_in_file` are skipped duplicates (`ok: true`). `failed` is this row's own error (`ok: false`). `not_applied` is a valid row that was not committed because another row failed (`ok: false`).
- **Pre_Write_Backup**: One consistent snapshot of `job-tracker.db` into `<data_dir>/backups/` via `pre_write_backup` (`handlers.rs`), which calls `backup_db_once` on a separate read-only connection when the caller already holds a write transaction, and which keeps only the newest CLI backup.
- **CSV_Mirror**: The Jobs CSV written by `sync_csv_after_mutation`.
- **All_Or_Nothing**: Default Batch_Add semantics: any failed row rolls back every insert in the batch. Skipped duplicates are not failures.
- **Continue_On_Error**: Opt-in Batch_Add semantics (`--continue-on-error`): failed rows are recorded and later rows still run; successful inserts are committed.

## Out of scope

- Changing `jt apply`, multi-target `jt update`, `jt delete`, `jt exists`, compact reads, `--created-since`, or salary behavior on update/apply. Those already exist and stay as they are.
- Promoting an Existing_Job (for example a `new` watch posting) into the wishlist. Batch_Add reports it as `exists` and does not modify it; use `jt watches save` or `jt update`.
- Company-wide stability scores on add.
- Skipping the metadata fetch on Single_Add. Single_Add still fetches even when title and company were both supplied.
- Parallel HTTP scraping. Sequential scraping is fine for 3–7 rows.

## Requirements

### Requirement 1: Compatibility of today's single-URL `jt add`

**User Story:** As an existing script or agent that runs `jt add <URL> --json`, I want the same arguments, side effects, and output when I do not pass the new flags, so that only intentional new usage changes behavior.

#### Acceptance Criteria

1. WHEN `jt add <URL>` is invoked without `--file` and without `--appeal`, `--application-ease`, `--salary-min`, or `--salary-max`, THE CLI SHALL keep today's Single_Add behavior: the same metadata resolution, `today`/`now` applied-date handling, wishlist→applied promotion, status validation message, duplicate error `A job with this URL is already tracked`, favorite handling, one `sync_csv_after_mutation` call, and the same JSON `{ "job": ..., "company": ... }` or human `✓ Added job: ...` output.
2. WHEN none of the new score or salary flags is given, THE CLI SHALL NOT call `update_job` after the create and SHALL NOT take a Pre_Write_Backup.
3. WHEN `--file` is omitted, THE CLI SHALL require the positional URL.
4. IF `--dry-run`, `--continue-on-error`, `--no-backup`, or `--skip-scrape` is given without `--file`, THEN THE CLI SHALL reject the invocation before doing any work.

### Requirement 2: Score and salary flags on single-URL `jt add`

**User Story:** As an agent adding a keeper, I want to set appeal, application ease, and salary in the same `jt add` call, so that I do not need a follow-up `jt apply`.

#### Acceptance Criteria

1. THE CLI SHALL accept optional `--appeal` and `--application-ease` on Single_Add, each parsed with `clap::value_parser!(i64).range(1..=5)`, the same parser `UpdateArgs` uses for those flags.
2. WHEN `--salary-min` or `--salary-max` is passed to Single_Add, THE CLI SHALL parse that flag with `parse_salary_bound`, rejecting a negative value, a non-digit, or an empty value with `Salary must use non-negative USD amounts with minimum no greater than maximum`.
3. WHEN any of these flags is given, THE CLI SHALL apply them with `update_job` inside an enclosing `SAVEPOINT add_with_scores` around the existing `SAVEPOINT job_create` and `SAVEPOINT job_update`, and SHALL roll that savepoint back on a create or update failure so no job remains.
4. WHEN any of these flags is given and the add succeeds, THE CLI SHALL keep the `{ "job": ..., "company": ... }` JSON shape and include the new values on `job.appeal`, `job.applicationEase`, `job.salaryMin`, and `job.salaryMax`.
5. IF `--appeal` or `--application-ease` is outside 1 through 5, THEN THE CLI SHALL exit nonzero with clap's range error before creating the job.
6. IF both `--salary-min` and `--salary-max` are set and the minimum is greater than the maximum, THEN THE CLI SHALL exit nonzero with `Salary must use non-negative USD amounts with minimum no greater than maximum` before creating the job.

### Requirement 3: Never auto-favorite

**User Story:** As a user who leaves favorites for manual UI use, I want adds to leave `is_favorite = 0` unless `--favorite` or `"favorite": true` is explicit.

#### Acceptance Criteria

1. THE CLI SHALL set `is_favorite` only when `-f` / `--favorite` is passed to Single_Add or a Batch_Add row explicitly contains `"favorite": true`.
2. THE CLI SHALL NOT infer a favorite from status, appeal, ease, salary, or notes.
3. WHEN `set_job_favorite` returns an error during Single_Add, THE CLI SHALL ignore that error, still set the in-memory `job.is_favorite` flag, and still report the job as added, matching today's `let _ = set_job_favorite`.
4. WHEN `set_job_favorite` returns an error for a Batch_Add row, THE CLI SHALL mark that row `failed` and roll back that row's savepoint so the insert is not kept.
5. WHEN the agent contract is updated, THE CLI section of `AGENTS.md` SHALL repeat this rule: do not pass `-f` / `--favorite`, and do not write `"favorite": true`, unless the human explicitly asked to favorite.

### Requirement 4: Batch mode `jt add --file`

**User Story:** As an agent adding several keepers, I want one command that reads a JSONL file or stdin, so that 3–7 adds become one invocation.

#### Acceptance Criteria

1. WHEN `--file` or `-F` is given, THE CLI SHALL run Batch_Add, reading that path, or stdin when the value is `-`.
2. IF `--file` is given together with a positional URL or any single-add flag (`--title`, `--company`, `--status`, `--applied-at`, `--notes`, `--description`, `--location`, `--favorite`, `--appeal`, `--application-ease`, `--salary-min`, or `--salary-max`), THEN THE CLI SHALL reject the invocation before doing any work.
3. WHEN Batch_Add runs, THE CLI SHALL read the Add_File before opening SQLite, so a missing file does not create or migrate a database.
4. WHEN the Add_File is parsed, THE CLI SHALL skip blank and whitespace-only lines, treat every other line as one JSON object, and report a non-object line as a row error using its Source_Line.
5. WHEN a row is parsed, THE CLI SHALL require `url` as a non-empty string and accept optional `title`, `company` (alias `companyName` or `company_name`), `status`, `appliedAt` (`applied_at`), `notes`, `description`, `location`, `appeal`, `applicationEase` (`application_ease`), `salaryMin` (`salary_min`), `salaryMax` (`salary_max`), and `favorite`.
6. IF a row contains an unknown key, a `delete` key, two aliases of the same field, a wrong JSON type, an invalid status, an out-of-range score, a salary value `jt apply` would reject, or JSON `null` for appeal, application ease, salary, or favorite, THEN THE CLI SHALL record a row error for that Source_Line.
7. WHEN a score or salary value is a JSON integer or a digit-only string in range, THE CLI SHALL accept it using the same numeric grammar as `jt apply`.
8. WHEN `status` is omitted, THE CLI SHALL default that row to `wishlist`.
9. WHEN `appliedAt` is `today` or `now` and the effective status is `wishlist`, THE CLI SHALL set that row's status to `applied`, matching Single_Add.
10. WHEN `favorite` is omitted, THE CLI SHALL leave the row not favorite.
11. WHEN `favorite` is present, THE CLI SHALL require a JSON boolean.
12. WHEN the Add_File contains no JSON objects, THE CLI SHALL exit 0 and leave the database, the backup directory, and the CSV unchanged, reporting `added` 0, `skipped` 0, and `failed` 0.

### Requirement 5: Metadata resolution and scrape skipping

**User Story:** As an agent that already knows a posting's title and company, I want the batch to skip the network metadata fetch for that row, so that adding keepers is faster and does not depend on the posting page.

#### Acceptance Criteria

1. WHEN a row (or Single_Add) omits `title` or `company`, THE CLI SHALL resolve missing metadata with the existing `resolve_job_metadata` / `title_from_metadata` logic, as Single_Add does today.
2. WHEN a Batch_Add row provides both `title` and `company` (non-blank), THE CLI SHALL NOT perform the network metadata fetch for that row. `description` and `location` then come only from the row.
3. WHEN `--skip-scrape` is set, THE CLI SHALL skip the network fetch for every Batch_Add row, using `guess_title_from_url` when the title is missing and `Unknown company` when the company is missing.
4. WHEN Single_Add runs, THE CLI SHALL attempt the metadata fetch even when title and company were both supplied, leaving its scraped description unchanged.
5. WHEN Batch_Add resolves metadata, THE CLI SHALL finish every metadata fetch before opening the write transaction.

### Requirement 6: Duplicate handling by canonical URL

**User Story:** As an agent, I want rows that are already tracked to be reported cleanly instead of failing the whole batch, so that re-running an add file is safe.

#### Acceptance Criteria

1. WHEN a Batch_Add row has the same Canonical_URL as an Existing_Job, THE CLI SHALL treat that row as a duplicate, using the same lookup `create_job_from_url_with_careers_inner` performs (`SELECT id FROM jobs WHERE canonical_url = ?1`).
2. WHEN a row matches an Existing_Job, THE CLI SHALL report Outcome `exists` with `ok` true and that job's `id`, `status`, and `watchDisposition`, without modifying the job or counting the row toward `failed`.
3. WHEN two rows in the same Add_File normalize to the same Canonical_URL, THE CLI SHALL report the later row as `duplicate_in_file` with `ok` true and the earlier Source_Line, without inserting it.
4. IF a URL fails canonical normalization, THEN THE CLI SHALL record that row as `failed`.
5. WHEN Single_Add is given a duplicate URL, THE CLI SHALL exit nonzero with `A job with this URL is already tracked`.
6. WHEN `jt add --help` is displayed, THE CLI SHALL state that Single_Add errors on duplicates while Batch_Add skips them as `exists`.

### Requirement 7: One transaction, one backup, one CSV refresh

**User Story:** As a user of the live database, I want a batch add to be atomic by default, copy the database at most once, and rewrite `jobs.csv` once.

#### Acceptance Criteria

1. WHEN a Batch_Add will attempt inserts (not `--dry-run`), THE CLI SHALL perform all inserts in a single SQLite transaction (`BEGIN IMMEDIATE` / `COMMIT` / `ROLLBACK`).
2. WHEN a row is inserted, THE CLI SHALL run `create_job_from_url_with_careers` and any `update_job` or `set_job_favorite` call for that row inside one per-row savepoint.
3. WHEN the in-transaction duplicate re-check still leaves at least one row to insert, and neither `--dry-run` nor `--no-backup` is set, THE CLI SHALL take exactly one Pre_Write_Backup by calling `pre_write_backup` before any insert.
4. WHEN no row will be inserted (every row is `exists`, `duplicate_in_file`, or `failed`), THE CLI SHALL NOT take a Pre_Write_Backup.
5. WHEN a Batch_Add commits at least one insert, THE CLI SHALL call `sync_csv_after_mutation` exactly once after commit.
6. WHEN `--dry-run` is set, THE CLI SHALL write nothing, take no Pre_Write_Backup, and not refresh the CSV.
7. WHEN `--continue-on-error` is omitted and any row has already failed before the write transaction, THE CLI SHALL NOT open a write transaction, take a Pre_Write_Backup, or refresh the CSV.
8. WHEN a Batch_Add has taken a Pre_Write_Backup and then rolls the transaction back, THE CLI SHALL leave that backup file in place.
9. IF `pre_write_backup` fails, THEN THE CLI SHALL abort before any insert and leave the database and CSV unchanged.

### Requirement 8: All-or-nothing vs `--continue-on-error`

**User Story:** As an agent, I want a safe default that rolls back the whole batch on a bad row, and an opt-in to keep the good rows.

#### Acceptance Criteria

1. WHEN `--continue-on-error` is omitted and any row fails before or during the write transaction, THE CLI SHALL commit nothing and leave the database and CSV unchanged.
2. WHEN `--continue-on-error` is omitted and a row fails after the write transaction has started, THE CLI SHALL roll back that transaction and report each row that had been inserted as `not_applied` with `ok` false.
3. WHEN `--continue-on-error` is omitted and a row fails before the write transaction starts, THE CLI SHALL report that row as `failed` and report every other valid not-yet-written row as `not_applied` with `ok` false, without opening a transaction.
4. WHEN `--continue-on-error` is set, THE CLI SHALL commit the rows that succeeded, refresh the CSV once if any insert succeeded, and exit nonzero if any row failed.
5. WHEN a row's Outcome is `exists` or `duplicate_in_file`, THE CLI SHALL NOT roll the batch back because of that row.

### Requirement 9: Dry-run and per-row summary

**User Story:** As an agent, I want a machine-readable per-row summary and a dry run that shows what would be added.

#### Acceptance Criteria

1. WHEN Batch_Add is invoked with `--json`, THE CLI SHALL print one object whose `added` count is committed inserts only, whose `skipped` count is `exists` plus `duplicate_in_file`, whose `failed` count is results with `ok` false (including `not_applied`), and whose other fields are `dryRun`, `backupPath` (string or null), and `results`.
2. WHEN a result is emitted, THE CLI SHALL include `ok`, `line` (the Source_Line), `url`, `outcome`, `id` when known, `status`, `title`, `companyName`, and `error` when `ok` is false.
3. WHEN a result's Outcome is `exists` and the Existing_Job has a watch disposition, THE CLI SHALL include `watchDisposition` on that result.
4. WHEN a row's Outcome is `not_applied` after a rolled-back transaction, THE CLI SHALL set `ok` to false and set `error` to `rolled back because a later row failed: ` followed by the originating row's error.
5. WHEN a row's Outcome is `not_applied` because another row failed before the write transaction, THE CLI SHALL set `ok` to false and set `error` to `not applied because another row failed: ` followed by the originating row's error.
6. WHEN `--dry-run` is set, THE CLI SHALL resolve metadata subject to Requirement 5, validate rows, detect duplicates, and report would-be inserts as `outcome` `planned`.
7. WHEN `--quiet` is not set and `--json` is not set, THE CLI SHALL print one human line per row plus a totals line.
8. WHEN `--quiet` is set with `--json`, THE CLI SHALL print only the summary object.
9. WHEN `failed` is 0, THE CLI SHALL exit 0.
10. WHEN `failed` is greater than 0, THE CLI SHALL exit nonzero using the batch summary error code so no second error object is printed.

### Requirement 10: Agent contract documentation

**User Story:** As an agent author, I want `AGENTS.md` and the README CLI section to document one-pass and batch adds.

#### Acceptance Criteria

1. WHEN the agent contract is updated, THE CLI section of `AGENTS.md` SHALL document `jt add <URL> --appeal N --application-ease N --salary-min N --salary-max N` and `jt add --file keepers.jsonl --json`, including `-F`, `--dry-run`, `--continue-on-error`, `--no-backup`, and `--skip-scrape`.
2. WHEN the agent contract is updated, THE CLI section of `AGENTS.md` SHALL state that a batch uses one transaction, one rotated pre-write backup through `pre_write_backup` unless `--no-backup`, and one CSV refresh after a commit that inserted rows.
3. WHEN the agent contract is updated, THE CLI section of `AGENTS.md` SHALL state that Batch_Add skips duplicates as `exists`, that Single_Add still errors on duplicates, that a row with both title and company skips the page fetch, that a rolled-back batch keeps its backup and reports `added` 0, and that adds are never auto-favorited.
4. WHEN the README CLI section is updated, THE CLI examples SHALL include one scored single-URL `jt add` and one `jt add --file` example.
5. WHEN `jt add --help` is displayed, THE CLI SHALL describe the new score and salary flags, `-F`, batch semantics, the duplicate-handling difference, and scrape skipping.
6. WHEN `scripts/documentation-contract.test.ts` runs, THE CLI documentation contract SHALL pass.
