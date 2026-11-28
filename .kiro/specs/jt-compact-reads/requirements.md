# Requirements Document

## Introduction

This feature cuts the token and byte cost of reading Job Tracker data through the `jt` CLI, which is the agent interface documented in `AGENTS.md`. Today `jt list --json` and `jt watches list --json` serialize every matching row as a full `JobListItem` (`{ job: Job, companyName }`). The live pipeline (139 tracked jobs) produces about **252 KB** (~60K tokens) for `jt --json list`. Notes account for roughly 39% of that payload, description 18%, `url` plus `canonicalUrl` 12%, and `lastCheckResult` 6%. `jt watches list` defaults to 279 positions at about **350 KB**, also as full job objects. There is no field-selection flag, no compact preset, and no `updated_at` lower-bound filter. `--limit` already exists on both list commands.

The goal is to let agents list, filter, and rank jobs from a slim JSON projection (canonical URL plus appeal, application ease, and both stability scores) without opening each job, while leaving today's unflagged single-job and full-list command behavior unchanged. A compact list of the current 139 jobs shall stay under about **25 KB**.

This work is CLI-only. It does not change Tauri IPC, the Jobs page, or the SQLite schema.

## Glossary

- **CLI**: The `jt` / `job-tracker` binary implemented in `src-tauri/src/cli/` (`args.rs`, `handlers.rs`, `output.rs`, `mod.rs`).
- **Job**: The serde model in `src-tauri/src/models.rs`, serialized with `#[serde(rename_all = "camelCase")]`. Wire keys include `id`, `title`, `status`, `url`, `canonicalUrl`, `notes`, `description`, `lastCheckResult`, `appeal`, `applicationEase`, `companyStability`, `employmentStability`, and `updatedAt`.
- **JobListItem**: `{ "job": Job, "companyName": String }`. This is the current `jt list --json` and `jt watches list --json` element shape.
- **JobDetail**: `{ "job": Job, "company": Company, "events": [...], "attached": [...] }`. This is the current `jt get --json` shape.
- **Compact_Preset**: The named field set selected by `--compact`. JSON keys (exact wire names): `id`, `companyName`, `title`, `status`, `canonicalUrl`, `appeal`, `applicationEase`, `companyStability`, `employmentStability`, `updatedAt`. For watch listings, also `watchDisposition` and `source`.
- **Field_List**: The comma-separated camelCase (or accepted alias) names passed to `--fields`.
- **Projected_Object**: A flat JSON object containing only the selected keys at the top level (not nested under `job`).
- **Updated_Since**: A lower-bound filter on `jobs.updated_at` (`j.updated_at >= bound`).
- **Full_Payload**: Today's nested `JobListItem` / `JobDetail` JSON, including `notes`, `description`, and `lastCheckResult`.

## Out of scope

- **`jt exists <url>`** shipped separately (PR #11). This spec shall not add or change the `Exists` subcommand or `resolve_target_job_id`. `jt get <url>` already resolves a job by canonical URL (and by id, id prefix, and URL substring) via `resolve_target_job_id` in `src-tauri/src/cli/handlers.rs`. Agents that need a full record can call `jt get <url> --json`; agents that only need a yes/no should use `jt exists`.
- History retention, `VACUUM`, `jt watches prune`, backup-folder cleanup, and CSV column-alignment repairs.
- Pagination / `--offset` (out of scope unless required to hit the size target after projection; `--limit` already exists).
- Changing the Jobs page `JobSummary` / `JobListSummary` IPC types, except that the CLI may take inspiration from them. Those GUI types omit `url` and `canonicalUrl`, so they are not a drop-in compact CLI payload.
- Any change to the default behavior of `jt list`, `jt get`, or `jt watches list` when `--fields` and `--compact` are omitted. Today's full JSON and table output shall remain byte-compatible aside from the broken-pipe fix (which only changes process exit on `EPIPE`).

## Baseline measurements (live Application Support DB, Nov 27 2026)

| Command | Observed size | Notes |
| --- | --- | --- |
| `jt --json list` | ~252 KB for 139 jobs (~60K tokens) | Pretty-printed array of full `JobListItem`s. Composition: notes ~39%, description ~18%, `url`+`canonicalUrl` ~12%, `lastCheckResult` ~6%. |
| `jt list` (table) | ~151 KB | Wide `comfy_table` output. Piping to `head` panics: `failed printing to stdout: Broken pipe`. |
| `jt --json get <id>` | ~4.6 KB per job | Acceptable for a single detail read; still benefits from `--fields` / `--compact`. |
| `jt watches list --json` (default) | ~350 KB, 279 items | Full job objects. `--new-only` ≈ 247 items; `--all` ≈ 320 items. |
| `jt list --limit` / `jt watches list --limit` | already implemented | No `--fields`, `--compact`, or `--updated-since`. |

Target: `jt list --json --compact` for the same 139 jobs shall be under ~25 KB.

## Requirements

### Requirement 1: Field selection on `jt list`

**User Story:** As an agent or script reading the pipeline, I want to ask `jt list --json` for only the fields I need, so that a de-dupe or ranking pass does not pull notes, descriptions, or check results.

#### Acceptance Criteria

1. THE CLI `list` subcommand SHALL accept a `--fields <a,b,c>` flag whose value is a comma-separated list of field names (repeatable `--fields` and comma-separated values both accepted, matching the existing `value_delimiter = ','` style used by `--status`).
2. WHEN `--fields` is present and `--json` is set, THE CLI SHALL print a JSON array of Projected_Objects, each containing only the requested keys at the top level, using the Job model's camelCase wire names.
3. THE CLI SHALL accept the Compact_Preset wire names and the aliases `company` → `companyName`, plus snake_case forms of those names (`canonical_url`, `application_ease`, `company_stability`, `employment_stability`, `updated_at`, `company_name`, `watch_disposition`). Nested prefixes such as `job.id` or `job.canonicalUrl` SHALL be treated as the same as the flat name.
4. IF any requested field name is not a recognized Job, `companyName`, or watch-list key, THEN THE CLI SHALL exit nonzero, emit an error that names the unknown field and lists valid names, and print no job rows.
5. IF `--fields` is supplied with no names, THEN THE CLI SHALL exit nonzero and print no job rows.
6. WHEN `--fields` is present, THE projected objects SHALL omit `notes`, `description`, and `lastCheckResult` unless those keys were explicitly requested.
7. WHEN `--json` is omitted, `--fields` SHALL NOT change the human table columns (table output stays as it is today). The flag MAY be ignored for table mode or rejected with a message that it applies only to `--json`; either behavior is acceptable if it is documented in `--help`.
8. WHEN `--fields` and `--compact` are both supplied, THE CLI SHALL apply `--fields` (the explicit list wins).

### Requirement 2: Compact preset for `jt list`

**User Story:** As an agent, I want a `--compact` switch that always includes the keys I need to de-dupe and rank, so that I do not have to remember a field list.

#### Acceptance Criteria

1. THE CLI `list` subcommand SHALL accept a `--compact` flag.
2. WHEN `jt list --json --compact` runs, THE CLI SHALL print a JSON array of Projected_Objects whose keys are exactly: `id`, `companyName`, `title`, `status`, `canonicalUrl`, `appeal`, `applicationEase`, `companyStability`, `employmentStability`, `updatedAt`.
3. THE Compact_Preset SHALL include both company-owned stability scores (`companyStability` and `employmentStability`), not only employment stability, so a ranking pass does not need `jt get`.
4. WHEN `--compact` is set, THE Projected_Object SHALL NOT include `notes`, `description`, `lastCheckResult`, or the raw `url`. The raw `url` remains selectable through `--fields url`.
5. WHEN `--compact` is set, null scores SHALL still appear as JSON `null` for `appeal`, `applicationEase`, `companyStability`, and `employmentStability`.
6. FOR the live 139-job pipeline, `jt list --json --compact` SHALL produce a payload under ~25 KB.
7. WHEN neither `--compact` nor `--fields` is supplied, `jt list --json` SHALL keep today's Full_Payload shape (`[{ "job": {...}, "companyName": "..." }, ...]`) and pretty-printed formatting, so existing agent parsers keep working.

### Requirement 3: `--updated-since` filter on `jt list`

**User Story:** As an agent that already has a snapshot of the pipeline, I want to list only jobs whose `updatedAt` is at or after a timestamp, so that incremental syncs do not re-download the whole table.

#### Acceptance Criteria

1. THE CLI `list` subcommand SHALL accept `--updated-since <ISO>` where `<ISO>` is either a calendar date `YYYY-MM-DD` or an ISO-8601 datetime (for example `2026-11-01T00:00:00-08:00` or `2026-11-01T08:00:00Z`).
2. WHEN `--updated-since` is supplied, THE CLI SHALL return only jobs whose `jobs.updated_at` value is greater than or equal to the parsed bound. A date-only value SHALL mean the start of that calendar date (string-comparable with stored ISO timestamps, consistent with `date_from_boundary` in `jobs/service.rs`).
3. IF the supplied value is not a valid date or ISO-8601 datetime, THEN THE CLI SHALL exit nonzero, emit an error naming the invalid value, and print no job rows.
4. `--updated-since` SHALL combine with existing `ListArgs` filters (`--status`, `--search`, `--company`, `--limit`, stability minimums, and the rest) using AND semantics.
5. `JobFilters` today supports `date_field` values `appliedAt`, `postingDate`, and `lastCheckedAt` only (`date_column` in `jobs/service.rs`). THE implementation SHALL add an `updated_at` lower bound rather than overloading `--date-field` / `--date-from`, so existing date-range behavior stays unchanged.
6. `--updated-since` SHALL work with both Full_Payload and Projected_Object output.

### Requirement 4: Cheaper `jt watches list`

**User Story:** As an agent triaging board watches, I want the default JSON watch list to be a compact projection, so that 279 full job objects (~350 KB) are not required for every triage pass.

#### Acceptance Criteria

1. WHEN `jt watches list --json` runs without `--full` or `--fields`, THE CLI SHALL print Projected_Objects using the Compact_Preset plus `watchDisposition` and `source`.
2. THE CLI SHALL accept `--compact`, `--fields`, and `--full` on `watches list`. `--full` SHALL restore today's Full_Payload (`JobListItem` with nested `job`). `--fields` SHALL project as in Requirement 1. `--full` and `--fields` / `--compact` SHALL conflict (nonzero exit, no rows).
3. Existing filters `--new-only`, `--dismissed`, `--all`, `--provider`, `--company`, `--search`, and `--limit` SHALL keep their current meanings. Default (no `--new-only` / `--dismissed` / `--all`) SHALL remain "non-dismissed" as implemented in `load_watch_positions`.
4. `AGENTS.md` and `README.md` SHALL tell agents to prefer `jt watches list --new-only --json` (now compact by default) for triage, and to pass `--full` only when notes or description are required.
5. `--updated-since` SHALL also be accepted on `watches list` and SHALL filter on `j.updated_at` the same way as `jt list`.
6. Human table output for `watches list` SHALL remain unchanged when `--json` is omitted.

### Requirement 5: Field selection and compact preset on `jt get`

**User Story:** As an agent that already has a job id or URL, I want optional slim `jt get --json` output, so that I can fetch scores and URLs without notes, description, events, or attachments when I do not need them.

#### Acceptance Criteria

1. THE CLI `get` subcommand SHALL accept `--fields` and `--compact` with the same name grammar as `list`.
2. WHEN `jt get --json --compact` runs and the target resolves, THE CLI SHALL print one Projected_Object with the Compact_Preset keys (no `notes`, `description`, `lastCheckResult`, `events`, or `attached`).
3. WHEN `jt get --json --fields ...` runs, THE CLI SHALL print one Projected_Object with only the requested keys. `events` and `attached` SHALL be available as field names and SHALL be omitted unless requested.
4. WHEN neither flag is supplied, `jt get` (JSON and human detail) SHALL remain unchanged, including URL / id / prefix resolution via `resolve_target_job_id`.
5. This spec SHALL NOT add `jt exists`. A missing target SHALL keep today's `jt get` error and nonzero exit.

### Requirement 6: Broken-pipe handling

**User Story:** As a user piping `jt list` to `head` or another consumer that closes stdout early, I want a quiet exit rather than a Rust panic.

#### Acceptance Criteria

1. WHEN table or JSON output is written and stdout is a broken pipe (`EPIPE` / `ErrorKind::BrokenPipe`), THE CLI SHALL exit with status 0 and SHALL NOT panic with `failed printing to stdout: Broken pipe`.
2. THE fix SHALL cover `print_json`, `print_raw_json`, `format_jobs_table`, `format_watch_positions`, `format_job_detail`, `format_stats`, and other CLI `println!` paths in `src-tauri/src/cli/output.rs` (and handlers that print directly).
3. Other I/O errors on stdout MAY still surface as errors; only a broken pipe is required to be treated as a successful short-circuit.

### Requirement 7: Agent contract documentation

**User Story:** As an agent author, I want `AGENTS.md` and the README CLI section updated, so that the recommended read path is the compact one.

#### Acceptance Criteria

1. `AGENTS.md` SHALL document `jt list --json --compact`, `jt list --json --fields <keys>`, `jt list --json --updated-since <ISO>`, `jt watches list --new-only --json` (compact by default), and `jt watches list --json --full`.
2. `AGENTS.md` SHALL state that unflagged `jt list --json` and `jt get --json` still return the Full_Payload for compatibility, and that agents should prefer `--compact` to save tokens.
3. `README.md` CLI examples SHALL include at least one compact list example and one `--updated-since` example.
4. `--help` for `list`, `get`, and `watches list` SHALL describe the new flags and the Compact_Preset keys.

### Requirement 8: Compatibility of today's commands

**User Story:** As an existing script that already calls `jt list --json`, `jt get <id> --json`, or `jt watches list --new-only --json` with no new flags (except the watches default JSON shape change in Requirement 4), I want no surprise regressions in filters, exit codes, or single-job get/update behavior.

#### Acceptance Criteria

1. THE implementation SHALL NOT change the clap shape or output of `jt update`, `jt add`, `jt delete`, `jt note`, or other mutation commands.
2. `jt list` without `--fields` / `--compact` SHALL keep today's JSON schema, filters, `--limit` behavior, and table layout.
3. `jt get` without `--fields` / `--compact` SHALL keep today's resolution rules and Full_Payload / human detail output.
4. Changing the default JSON shape of `jt watches list` is intentional (Requirement 4). Human watches table output and `--full` JSON SHALL match today. `AGENTS.md` SHALL call out the default JSON change.
5. Adding fields to `ListArgs` / `GetArgs` / `WatchListArgs` SHALL also update the default no-subcommand `Commands::List(...)` construction in `run_cli` (`src-tauri/src/cli/mod.rs`) and `empty_list_args()` in `handlers.rs` tests, so existing tests still compile and default `jt` (no subcommand) stays a full list.

