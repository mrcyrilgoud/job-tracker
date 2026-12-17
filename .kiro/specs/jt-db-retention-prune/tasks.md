# Implementation plan — Run retention and watch discovery pruning

Use isolated databases and consistent SQLite snapshots for destructive testing. This plan changes the Rust CLI, shared database and job services, ATS sync, and documentation. Existing Tauri commands continue to use the shared services.

- [x] 1. Lower the default terminal run cap to 10
  - Change `runs::store::DEFAULT_KEEP_RUNS` and the CLI default. The maintenance default already aliases the shared constant. Update the CLI help and tests.
  - Verify that both automatic pruning paths enforce the default, explicit `--keep-runs` still works, and the existing 30-day policy, active run, newest terminal run, snapshot, and evidence protections hold. Confirm the retained job and company data on an isolated copy.
  - _Requirements 1, 3_

- [x] 2. Decouple automatic VACUUM from the daily prune gate
  - Keep the 24-hour history prune gate. Evaluate VACUUM on every eligible LaunchAgent/CLI automatic pass, including when history prune was skipped. Keep the 7-day cooldown, the 16 MiB free-page threshold, and the desktop exclusion. Stamp the VACUUM timestamp only after success.
  - On one consistent live snapshot copy, record dry-run and manual-prune footprints and retained/deleted counts. Keep manual VACUUM behavior. Use a separate fresh copy and controlled timestamps for the automatic entry point and production trigger mapping.
  - Verify a desktop pass followed within 24 hours by a LaunchAgent/CLI pass. Test threshold and cooldown boundaries, successful timestamping, and retry after a failed VACUUM. Report main database bytes reclaimed against the 50–60 MiB target, and report final database and WAL sizes separately.
  - _Requirements 2, 3_

- [x] 3. Upgrade existing databases to schema version 2
  - Add `watch_prune_tombstones` and its provider/external-ID index with idempotent DDL. Add `jobs.watch_prune_edit_tracked` defaulting to 0. Advance `SCHEMA_VERSION` and retain the migration lock and newer-version rejection.
  - Pass an actual version-1 fixture through the production connection opener. Verify both additions, preservation of existing rows, and a successful reopen. Also test fresh initialization. Document restarting the desktop and replacing any active old runner before the first destructive prune.
  - _Requirements 5.5–5.6, 6.6_

- [x] 4. Track effective user edits on watch discoveries
  - Set the edit-tracking column on new discoveries at ATS insertion. Keep existing rows legacy on subsequent sync.
  - Record `watch_discovery_edited` through the shared job-update service in the same transaction as an effective user edit to job-level fields on a `new` or `dismissed` discovery. Cover title-only, URL-only, location-only, and values later cleared. Exclude effective no-ops, company-wide score-only changes, cache repairs, and automated updates.
  - _Requirements 5.1–5.7_

- [x] 5. Add command arguments, dedicated preview, and candidate selection
  - Add `watches prune` with age 0–36,500 (default 30), a nonempty subset of `new,dismissed`, `--include-legacy`, `--dry-run`, `--yes`, `--no-backup`, and `--vacuum`. Add `--refresh-csv-only` and `--vacuum-only` with the conflicts in Requirements 4 and 7. Preserve existing list and bare `watches` dispatch.
  - Open a dedicated read-only preview before any other Watches opener. Accept version 1 with all rows treated as legacy, and version 2. Error on missing and unsupported databases without creating or changing them. Preview, dry-run, and refusal must make no schema or conflict-marker changes. Dry-run takes precedence over `--vacuum`.
  - Use one query policy for preview and revalidation. Test each field, status, event, and attachment protection. Cover legacy default protection and opt-in, `created_at` cutoff and boundary, age 0, archived protected matches, and zero candidates.
  - _Requirements 4, 5, 7.1–7.3_

- [x] 6. Freeze confirmation, revalidate under lock, and back up before writing
  - Freeze the candidate IDs and dispositions and the cutoff. Prompt only in interactive human mode and require `--yes` for JSON, quiet, or non-terminal stdin. Show counts by disposition and the legacy limitation where applicable. Apply the same frozen-set rule under `--yes`.
  - After confirmation, open the write connection, lock the configured CSV, and reserve the database writer with `BEGIN IMMEDIATE`. Refuse pending CSV edits before taking a backup. Recheck the frozen set against current protection and disposition. Take one `pre_write_backup` using its separate reader after revalidation and before any mutation, unless `--no-backup`. Skip backup and all deletion work if the set is empty.
  - Upsert tombstones and call `delete_job` in one transaction. Test no prompt on dry-run, no writes on refusal, a candidate becoming protected, a candidate changing disposition, newly eligible rows excluded, zero after revalidation, snapshot contents, backup failure, rollback, and idempotent upsert.
  - _Requirements 6.1–6.2, 7.1–7.7_

- [x] 7. Honor tombstones in sync and clear them on explicit add
  - Check canonical URL or provider/external ID only after the existing job lookups fail. Keep skipped remote IDs in the seen set. Update the watch-sync comment.
  - Clear matching tombstones inside the shared create savepoint, using canonical URL plus any recognized provider/posting ID from the offline board parser. A custom or unrecognized URL uses canonical URL alone.
  - Verify the next sync suppresses a pruned role, including a changed provider URL with the same ID. Verify existing job updates, successful single and batch add, failed create and batch rollback, custom URL fallback, and an unrelated provider/ID.
  - _Requirements 6.3–6.7_

- [x] 8. Make post-commit work reportable and independently recoverable
  - After a committing delete, refresh the CSV once with a fallible export-only helper. Attempt requested VACUUM independently and measure the final footprint. Skip both operations on an ordinary no-op.
  - Implement `--refresh-csv-only` using the configured CSV path and file lock, and `--vacuum-only --yes` using `maintenance::vacuum`. Both modes bypass candidate selection, delete nothing, and take no backup. CSV recovery must not import from the mirror.
  - Emit one JSON summary with the mode, legacy opt-in, actual or preview counts, protected details, revalidation skips, backup path, VACUUM result, footprints, legacy warning, and post-commit errors. A late failure returns nonzero with the committed counts and recovery instructions. Suppress the generic follow-up JSON envelope. Verify quiet and human output.
  - Inject CSV, VACUUM, and footprint failures after a commit. Verify the report and complete recovery without deleting any further jobs.
  - _Requirements 7.6–7.8, 8_

- [x] 9. Update docs and verify through the CLI
  - Document the defaults, independent VACUUM gates, safety rules, legacy opt-in and its limits, tombstone identity and explicit-add override, and recovery modes in the help and `AGENTS.md`. Update the README default and add the read-only preview example.
  - Document reclaim with one VACUUM. Apply the run cap first, then run the confirmed watch prune with `--vacuum`. If the prune has no deletions, use the dedicated VACUUM mode. Explain that a later backup-producing command can rotate away the recovery snapshot.
  - Run the Rust and documentation contract tests. Use a consistent DB copy to try 30-day and all-age previews with and without legacy opt-in, followed by a confirmed deletion and recovery. Compare actual results to the corresponding preview and current fixture data. The December 11 counts are historical measurements. Confirm saved, manual, archived, and touched jobs survive.
  - _Requirements 1–9_
