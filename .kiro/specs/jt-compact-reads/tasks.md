# Implementation Plan — Compact CLI reads

All work is in `src-tauri/src/cli/` and a small `JobFilters` / `job_filter_sql` addition in `src-tauri/src/jobs/service.rs`, plus `AGENTS.md` and `README.md`. Do not change Tauri IPC, the Jobs page, or `resolve_target_job_id`. Do not add `jt exists`. Each step should leave `cargo test -p job-tracker-lib --lib cli` (or the crate's existing CLI test command) passing.

- [x] 1. Extend clap args and all `ListArgs` / `WatchListArgs` / `GetArgs` literals
  - Add `ProjectionArgs` (or equivalent fields) `--fields` and `--compact` to `ListArgs`, `GetArgs`, and `WatchListArgs` in `src-tauri/src/cli/args.rs`.
  - Add `--updated-since` to `ListArgs` and `WatchListArgs`.
  - Add `--full` to `WatchListArgs` with `conflicts_with_all = ["compact", "fields"]`.
  - Update the default no-subcommand `Commands::List(...)` block in `src-tauri/src/cli/mod.rs` (`run_cli`) and `empty_list_args()` in `handlers.rs` tests so the crate compiles.
  - Add `parses_list_compact_and_fields_and_updated_since` (and a watches `--full` parse test) next to `parses_list_args` in `cli/mod.rs`.
  - _Requirements: 1.1, 2.1, 3.1, 4.2, 5.1, 8.5_

- [x] 2. Implement field projection helpers and `CliJobCompact`
  - Add `CliJobCompact`, `COMPACT_FIELDS`, `flatten_list_item`, `canonical_field_name`, and `project_fields` in `src-tauri/src/cli/output.rs` or `src-tauri/src/cli/project.rs` as specified in `design.md`.
  - Compact preset must include `id`, `companyName`, `title`, `status`, `canonicalUrl`, `appeal`, `applicationEase`, `companyStability`, `employmentStability`, `updatedAt`.
  - Watches compact also includes `watchDisposition` and `source`.
  - Unit-test: compact drops `notes` / `description` / `lastCheckResult`; unknown `--fields` names error; aliases (`company`, snake_case, `job.id`) resolve; `--fields` wins over `--compact`.
  - _Requirements: 1.2, 1.3, 1.4, 1.5, 1.6, 1.8, 2.2, 2.3, 2.4, 2.5, 4.1_

- [x] 3. Wire projection into `handle_list`, `handle_get`, and `handle_watch_list`
  - Unflagged `jt list --json` and `jt get --json` stay on `print_json` of the full `JobListItem` / `JobDetail` (pretty-printed, nested).
  - `--json --compact` / `--fields` emit a flat Projected_Object (array for list/watches, one object for get).
  - `jt watches list --json` defaults to compact; `--full` restores today's nested payload.
  - Table / human detail output unchanged when `--json` is omitted.
  - _Requirements: 1.2, 1.7, 2.2, 2.7, 4.1, 4.2, 4.6, 5.2, 5.3, 5.4, 8.2, 8.3, 8.4_

- [x] 4. Add `--updated-since` to `JobFilters` and watch SQL
  - Add `updated_since: Option<String>` to `JobFilters` and a `j.updated_at >= ?` clause in `job_filter_sql`.
  - Validate the flag in the CLI (date or ISO-8601 datetime; date-only uses the existing start-bound idea). Invalid values exit nonzero and print no rows, like invalid `--status`.
  - Apply the same predicate in `load_watch_positions`.
  - Do not overload `--date-field` / `--date-from`. Update every `JobFilters { ... }` literal in tests that won't compile.
  - Tests: filter includes/excludes by `updated_at`; garbage input rejected; combines with `--status` / `--limit`.
  - _Requirements: 3.1, 3.2, 3.3, 3.4, 3.5, 3.6, 4.5_

- [x] 5. Fix broken-pipe panics in CLI output
  - Introduce `write_stdout_line` (or equivalent) that exits 0 on `ErrorKind::BrokenPipe`.
  - Use it from `print_json`, `print_raw_json`, `format_jobs_table`, `format_watch_positions`, `format_job_detail`, `format_stats`, and other CLI `println!` writers.
  - Add a unit test that injects a `BrokenPipe` error on a generic `Write`.
  - _Requirements: 6.1, 6.2, 6.3_

- [x] 6. Measure compact list size and update agent docs
  - Against a fixture or the documented 139-job baseline, confirm `jt list --json --compact` is under ~25 KB. If pretty-print exceeds the target, minify only the compact/fields JSON path.
  - Update `AGENTS.md` (agent command table and prose) and `README.md` CLI examples: `--compact`, `--fields`, `--updated-since`, watches `--new-only` (compact default) and `--full`.
  - Call out the watches JSON default change and that `jt exists` shipped separately (PR #11).
  - Confirm `--help` text lists Compact_Preset keys.
  - _Requirements: 2.6, 4.3, 4.4, 7.1, 7.2, 7.3, 7.4, 8.4_

- [x] 7. Verify compatibility
  - Run the existing CLI test modules (`cli::args`, `cli::handlers`, `cli::mod` tests) plus the new tests.
  - Sanity-check unflagged `jt list --json` still nests `job` + `companyName` and still includes `notes` when present; unflagged `jt get` still returns `events` / `attached`; `jt update` / `jt delete` clap surfaces are untouched.
  - _Requirements: 5.5, 8.1, 8.2, 8.3, 8.5_


- [x] 8. Preserve `--fields` key order
  - In `src-tauri/Cargo.toml`, change `serde_json = "1"` to `serde_json = { version = "1", features = ["preserve_order"] }`.
  - Add a test asserting `jt list --json --fields title,id` emits `title` before `id`.
  - Re-run all Rust tests; fix any test that relied on alphabetical key order from `json!`/`Map`.

- [x] 9. Make `--updated-since` meaningful: stop the background jobs from stamping every row
  - Root cause: `ats/sync.rs` set `updated_at = synced_at` on every existing remote role and on every missing-role miss, and `jobs/posting_check/persist.rs` set `updated_at` on every posting check (all ~1,874 rows hourly).
  - Fix: `updated_at` now changes only when a user-visible field changes (title, url, location, watch hint, source/company assignment, posting_state). `missing_from_sync_count` bumps and same-state re-checks leave `updated_at` alone (`last_checked_at` / `last_check_result` are still recorded).
  - Tests: `ats::sync::tests::resync_with_identical_data_leaves_updated_at_unchanged`, `resync_with_changed_title_or_location_bumps_updated_at`, `missing_role_counter_does_not_bump_updated_at_until_it_deactivates`; `posting_check::persist::tests::recheck_with_same_state_records_the_check_but_not_updated_at`, `recheck_with_changed_state_bumps_updated_at`.
