# Agent notes

This is a **Tauri 2** desktop app:

- `desktop/` — Vite + React UI
- `src-tauri/` — Rust backend (SQLite, jobs runner, ATS/careers monitoring)
- `scripts/install-launchd.ts` — macOS LaunchAgent installer for the hourly jobs runner

Do not reintroduce a Next.js or Node server stack. Prefer Rust for backend logic and the desktop Vite app for UI.

There is **no** Job Tracker MCP server and **no** in-app LLM/chat. External agents (Cursor, Claude Code, Grok Bot via local Shell, scripts) use the **CLI** for pipeline automation. Agents may also drive the Tauri WebView for UI testing.

## Agent ops (CLI contract)

### Binary and install

```bash
npm run cli:install   # symlinks ~/.local/bin/jt and job-tracker → packaged app binary
jt --help
```

Installed `jt` points at the **release** `Job Tracker.app` binary. Prefer global `jt` over `npm run cli` when talking to the same database the GUI uses.

### Which database (critical)

Resolution order (`src-tauri/src/db/paths.rs`):

1. `--data-dir <path>` or `JOB_TRACKER_DATA_DIR` (always wins)
2. Debug/`cargo` builds: repo `data/` when found
3. Release / packaged `jt`: `~/Library/Application Support/com.jobtracker.local/`

The live Mac GUI, packaged `jt`, and the hourly LaunchAgent (`com.jobtracker.local.jobs`, installed by `npm run jobs:install`) all use Application Support. Repo `data/` is dev-only (plus `rebuild.log`/`rebuild.lock`); release `--run-jobs` refuses a data dir inside a git repo unless `--allow-dev-data` is passed. Repo `data/job-tracker.db` is a separate tree and can be stale. **Default for agent work against the real pipeline:**

```bash
# packaged jt already defaults here; only set if you need an override
export JOB_TRACKER_DATA_DIR="$HOME/Library/Application Support/com.jobtracker.local"
jt stats --json
```

Or pass `--data-dir` on every command. Do not assume cwd/`data/` matches the GUI.

### Machine-readable I/O

Always pass **`--json`** for automation. Use **`-q` / `--quiet`** when you only want the payload (less status noise on stderr/stdout).

### Commands agents actually use

| Goal | Example |
| --- | --- |
| Pipeline overview | `jt stats --json` |
| Compact list (prefer this) | `jt list --json --compact` |
| Pick fields | `jt list --json --fields id,canonicalUrl,status,updatedAt` |
| Incremental sync | `jt list --json --updated-since 2026-11-01` |
| New discoveries only | `jt watches list --new-only --json --created-since 2026-11-01` |
| Search / de-dupe | `jt list --search "Stripe" --json` |
| URL already tracked? | `jt exists "<url>" --json` |
| Filter status | `jt list --status wishlist --json` |
| Full list (legacy payload) | `jt list --json` |
| Detail + history | `jt get <id_or_url> --json` |
| Compact detail | `jt get <id_or_url> --json --compact` |
| Add from URL | `jt add "<url>" --status wishlist --notes "…" --json` |
| Scored single add | `jt add <URL> --appeal N --application-ease N --salary-min N --salary-max N --json` |
| Batch add from JSONL | `jt add --file keepers.jsonl --json` (`-F` is the same as `--file`) |
| Status / applied date | `jt update <id> --status applied --applied-at today --json` |
| Same flags on several jobs | `jt update <id1> <id2> --status applied --json` |
| Apply a JSONL triage file | `jt apply --file triage.jsonl --json` |
| Plan a JSONL file without writing | `jt apply --file triage.jsonl --dry-run --json` |
| Apply stdin, keep later rows after a bad row | `jt apply --file - --continue-on-error --json` |
| Application ease (1–5, 5 = easiest; null if unset) | `jt update <id> --application-ease 4 --json` |
| Company stability (company-wide, 1–5, 5 = most stable; null if unscored) | `jt update <id> --company-stability 4 --json` |
| Employment stability (company-wide, 1–5, 5 = most secure; null if unscored) | `jt update <id> --employment-stability 4 --json` |
| Apply a Score_File | `jt scores import <path> --yes --json` |
| Permanently delete | `jt delete <id> [<id>...] --yes --json` |
| Append note | `jt note <id> "Recruiter screen Friday" --json` |
| Watch triage (compact by default) | `jt watches list --new-only --json` |
| Watch triage, full payload | `jt watches list --new-only --json --full` |
| Full sync cycle | `jt sync --json` (or `--run-jobs`) |
| Preview history cleanup (writes nothing) | `jt maintenance prune --dry-run --json` |
| Delete old history, then VACUUM | `jt maintenance prune --json` |

`jt add <URL> --appeal N --application-ease N --salary-min N --salary-max N` stores those values on the new job. `--appeal` and `--application-ease` are integers 1 through 5. `--salary-min` and `--salary-max` are non-negative annual USD amounts, and the minimum must not exceed the maximum. Omitting the new flags leaves Single_Add on today's path: no score update, no pre-write backup, and the same `{ job, company }` output. Single_Add still fetches the posting page even when title and company were both supplied. Single_Add still errors on duplicates with `A job with this URL is already tracked`.

`jt add --file keepers.jsonl --json` is Batch_Add. `-F` is the same flag as `--file`; the value `-` reads stdin. `--file` cannot be combined with a URL or a single-add flag. `--dry-run` plans without writing (no backup, no CSV refresh) but still resolves metadata, including a page fetch unless the row has both title and company or `--skip-scrape` is set. `--continue-on-error` commits the rows that succeed. `--no-backup` skips the backup. `--skip-scrape` skips the page fetch for every batch row, using a URL-guess title and `Unknown company` when those fields are missing.

A batch uses one transaction, one rotated pre-write backup through `pre_write_backup` unless `--no-backup`, and one CSV refresh after a commit that inserted rows (one CSV rewrite after a committing batch). The backup is taken only when at least one row will still be inserted, from a separate reader while the writer is in the transaction. A rolled-back batch keeps its backup and reports `added` 0. `exists` and `duplicate_in_file` do not roll the batch back. An empty or whitespace-only file exits 0 with `added` 0, `skipped` 0, and `failed` 0 and does not open SQLite.

Batch_Add skips duplicates as `exists` (ok, not a failure), including a duplicate found while inserting, and reports that job's id, status, and `watchDisposition` when it has one. A later row in the same file with the same canonical URL is `duplicate_in_file` (also ok) and is not inserted. A row with both title and company skips the page fetch; description and location then come only from the row. A failed fetch is not a row error. Adds are never auto-favorited. Do not pass `-f` / `--favorite`, and do not write `"favorite": true`, unless the human explicitly asked to favorite. An omitted `favorite` leaves the job not favorite. A status, appeal, ease, salary, or notes value does not favorite the job.

One-target `jt update` returns the same `JobDetail` JSON (or the same human text), refreshes CSV only when data changes, and takes no batch backup. `--dry-run`, `--continue-on-error`, and `--no-backup` are rejected on a single target and write nothing.

Two or more `jt update` targets, and every `jt apply`, share one transaction. Batches containing changes perform one CSV rewrite after commit and one pre-write copy of the full database under `<data_dir>/backups/` (about 117 MB before `jt maintenance prune` history-retention shrinks it; only the newest CLI backup is kept). `--no-backup` skips that copy. `--dry-run` resolves and validates but does not write SQLite, refresh the CSV, or take a backup. `--continue-on-error` commits the rows that succeed; the default rolls the whole batch back on the first error.

An update that leaves effective job fields and company scores unchanged is a no-op: it preserves timestamps and history and does not refresh CSV. Fully unchanged batches take no backup (`backupPath` is null); mixed batches still take one full backup before changing rows. Required cache repairs, newly inferred application dates, and effective metadata changes count as changes. The existing `applied` count includes successful unchanged rows; JSON keys and per-row results are unchanged. Batches reserve the database writer before resolving targets and back up from a separate reader before any row is modified. On an already upgraded database, list/get/stats/watch-list reads use migration-free read-only connections; first use and legacy upgrades still initialize/migrate the database.

Only the newest CLI pre-write backup is kept: after a new `<data_dir>/backups/job-tracker-<UTC timestamp>.db` snapshot succeeds, older files with exactly that name pattern (and their `-wal`/`-shm` sidecars) are removed. Nothing else in that folder (for example the old `backup-*` folders) is touched, and a failed backup never deletes the previous one. Copy a backup elsewhere if you want to keep it.

`jt maintenance prune [--keep-days N] [--keep-runs N] [--dry-run] [--no-vacuum] [--no-backup] [--json]` is the history-retention cleanup (defaults: 30 days, 50 runs). In one transaction it deletes only history: terminal `runs` older than N days or beyond the newest `--keep-runs` (with their `run_postings`; `source_run_id` links to them are cleared), `careers_page_snapshots` older than N days, and `posting_check_evidence` older than N days. It always keeps the newest terminal run, the newest snapshot per company, and per job the newest evidence row plus the newest conclusive (active/closed) one; runs still in progress are never deleted. It never deletes jobs, job events (status history), companies, watches, careers reviews, notes, scores, or settings. Unless `--no-backup`, it takes one rotated pre-write backup first (a failed backup aborts with nothing deleted); then it prunes, checkpoints and VACUUMs (skip with `--no-vacuum`). `--dry-run` runs the same deletes and rolls them back: same counts, no writes, no backup. `--json` reports `deleted` per table, `totalRowsDeleted`, `before`/`after` (`dbBytes`, `walBytes`, `freelistBytes`), `bytesFreed`, `vacuumed`, and `backupPath`. The sync cycle (hourly LaunchAgent, `jt sync`, and the app) also runs the default prune automatically, at most once per 24 hours (`app_settings.maintenance_last_prune_at`); only the LaunchAgent/CLI may VACUUM it, at most once per 7 days (`maintenance_last_vacuum_at`) and only when at least 16 MiB of free pages can be reclaimed, otherwise it just does a passive WAL checkpoint. Auto-prune takes no backup.

`jt apply` cannot delete jobs. A JSONL `delete` key is a row error and does not remove the job. Permanent deletion remains `jt delete <id> [<id>...] --yes`. Do not pass `-f` / `--favorite`, and do not put `"favorite": true` in JSONL, unless the human explicitly asked to favorite. A status or score change does not favorite the job.

`jt exists <url> [<url> ...]` answers whether a posting URL is already tracked without listing every job. It normalizes each URL with the same canonical-URL logic used when storing jobs and resolving `jt get <url>`, then matches `canonical_url`. An exact match on the stored raw `url` is the fallback. Archived and closed jobs are included, and a match reports that job's `status`. The command is read-only: it does not create a database, migrate, write rows, refresh the CSV mirror, or report backfill conflicts. `--stdin` appends newline-separated URLs (blank lines are ignored). With `--json`, one URL prints an object `{"url", "canonicalUrl", "exists", "id", "status"}` (`id` and `status` are omitted when `exists` is false; `canonicalUrl` is null when the input does not parse as a URL). Several URLs print a JSON array of those objects, in input order. Exit 0 when every URL is tracked, 1 when any is not, and 2 when the check cannot run (database missing or unreadable, stdin unreadable, or more than one job matches). Argument-parsing failures still use the CLI parser's existing exit status. A URL that fails normalization is not tracked and counts toward exit 1.

### Compact reads (prefer for token savings)

`jt list --json` and `jt get --json` still return today's Full_Payload (`[{ "job": {...}, "companyName": "..." }, ...]` and the nested `JobDetail` with `events` / `attached`) so existing parsers keep working. To save tokens, prefer the opt-in projections:

- `--compact` emits a flat object per row with exactly `id`, `companyName`, `title`, `status`, `canonicalUrl`, `appeal`, `applicationEase`, `companyStability`, `employmentStability`, `updatedAt` (watches list also adds `watchDisposition` and `source`). It drops `notes`, `description`, `lastCheckResult`, and the raw `url` (ask for it with `--fields url` if needed). Null scores stay as JSON `null`. Compact / `--fields` JSON is minified (one line); unflagged JSON stays pretty-printed.
- `--fields a,b,c` emits only those keys (camelCase; aliases `company`, snake_case, and `job.<name>` are accepted). An unknown name exits nonzero and names it. `--fields` wins over `--compact`. On `jt get`, `events` and `attached` are available as field names but are omitted unless requested.
- `--updated-since <ISO>` (on `jt list` and `jt watches list`) keeps only rows with `updatedAt >= bound`, where `<ISO>` is a `YYYY-MM-DD` date or a full ISO-8601 datetime. Invalid values exit nonzero with no rows. It ANDs with the other filters. `updatedAt` only moves when a user-visible field changes (the hourly sync and posting re-checks no longer stamp unchanged jobs), so it is a usable "changed since" cursor.
- `--created-since <ISO>` (on `jt list` and `jt watches list`) uses the same date and ISO-8601 grammar and rejects invalid strings with a non-zero exit and no rows. It keeps rows with `createdAt >= bound` (`j.created_at >= ?`). That timestamp is the posting discovery time (`postingDate`). Use it for `jt watches list --new-only` when a sync touch would make `--updated-since` return discoveries you already triaged. It ANDs with the other filters, including `--updated-since`.
- `--fields` also accepts `postingDate` (`posting_date`, `job.postingDate`), which is `created_at`, and `lastCheckStatus` (`last_check_status`). `lastCheckStatus` is the concise outcome of `last_check_result` (the text before the first `:`, lowercased, such as `active`, `inactive`, or `unknown`; a JSON object uses its `status` string). `postingState`, `lastCheckedAt`, and `lastCheckResult` are unchanged. Compact presets do not add these keys. `salaryMin` and `salaryMax` are readable the same way.
- **`jt watches list --json` is now compact by default** (Compact_Preset plus `watchDisposition` / `source`). Pass `--full` to restore the old nested `JobListItem` payload; `--full` conflicts with `--compact` / `--fields`.
- Flags apply to `--json` only; table output is unchanged. `jt list | head` and other early-closed pipes now exit 0 instead of panicking.
- For a quick "is this posting already tracked?" check use `jt exists <url>` (above); use `jt get <url> --json` to resolve a full record by canonical URL, id, id prefix, or URL substring.

`closed` is a normal persisted status: setting it (GUI, `jt update --status closed`, or a CSV row) keeps the job, records a `status_changed` event, preserves history, round-trips through CSV, and is counted in stats / `jt list --status closed`. It no longer deletes the job. Archiving (`archived`) is separate. Permanent deletion is `jt delete <id> [<id>...] --yes` (or the explicit Delete action in the app) and is not available through `jt apply`. Pass `--yes` so the command does not prompt; a missing or ambiguous id deletes nothing and exits nonzero.

Do **not** pass `-f` / `--favorite`, and do not put `"favorite": true` in JSONL, unless the human explicitly asked to favorite. Prefer leaving favorites for manual UI use. A batch status or score update leaves `is_favorite` unchanged.

Application ease is a per-job score for how easy that posting is to apply to: `jt update <id> --application-ease 1..5 --json`. `5` is easiest. Omit the flag to leave the stored score unchanged. `--clear-application-ease` sets it back to null. `jt get` and `jt list --json` return it as `applicationEase` (`null` when unscored). It does not favorite the job.

Salary bounds are per-job annual USD integers on `jobs.salary_min` and `jobs.salary_max`: `jt update <id> --salary-min 120000 --salary-max 180000 --json`. Omit a flag to leave that bound unchanged. `--clear-salary-min` and `--clear-salary-max` set that bound back to null. Values must be non-negative, and the minimum must not exceed the maximum (including a bound already stored). `jt apply` accepts `salaryMin` / `salary_min` and `salaryMax` / `salary_max`; JSON `null` clears that bound. An omitted key leaves it unchanged. These writes do not favorite the job. Read them back with `jt list --json --fields id,salaryMin,salaryMax` or `jt get <id> --json --fields salaryMin,salaryMax`.

Company stability is a company-wide score for whether the employer can keep operating: `jt update <id> --company-stability 1..5 --json`. `1` is least stable and `5` is most stable; any other value is rejected. The value applies to every job at that company, including archived and closed jobs. Omit the flag to leave it unchanged. `--clear-company-stability` clears the company score and all of its metadata. `--company-stability-rationale <text>` sets trimmed rationale; `--clear-company-stability-rationale` clears only that rationale while keeping the score. `jt list --min-company-stability <1..5> --json` returns only jobs whose company score is at least the threshold; unscored companies are excluded while the filter is set.

Employment stability is a company-wide score for how secure a typical engineering hire is: `jt update <id> --employment-stability 1..5 --json`. `1` is least secure and `5` is most secure; only integers 1 through 5 are accepted and any other value is rejected. The value applies to every job at that company, and there is no employment score column on `jobs`. Omit the flag to leave it unchanged. `--clear-employment-stability` clears the employment score and all of its metadata. `--employment-stability-rationale <text>` sets trimmed rationale; `--clear-employment-stability-rationale` clears only that rationale. `jt list --min-employment-stability <1..5> --json` excludes jobs at companies below the threshold and unscored companies; combined with `--min-company-stability`, it returns only jobs meeting both minimums. Both score parsers accept digit-only values from 1 through 5, including `03`; signs, whitespace, decimals, empty values, and out-of-range values are rejected with the scale-specific error.

`jt get --json` and `jt list --json` return both job keys, `companyStability` and `employmentStability`, as integers or `null`; the value is shared by every job at that company. The `company` object in `jt get <id> --json` carries `companyStability`, `companyStabilityRationale`, `companyStabilityCitations`, `companyStabilityScoredAt`, `companyStabilityScoredBy`, `employmentStability`, `employmentStabilityRationale`, `employmentStabilityCitations`, `employmentStabilityScoredAt`, and `employmentStabilityScoredBy`; citations are arrays of URLs or `null`, and source is `manual`, `import`, or `null`. The CLI has no citation-editing flag. CLI score writes and successful score-file imports refresh the Jobs CSV mirror. Setting or clearing either score or either rationale does not favorite jobs or alter the per-job `Appeal` or `Application_Ease` scores.

`jt scores import <path> --json` validates a JSON score file before opening SQLite and prints a dry-run plan. Without `--yes` it writes nothing and exits 0; add `--yes` to apply valid matched entries. Only JSON input is accepted. The supported entry mappings are `score` → company stability, `rationale` → company stability rationale, `citations` → company stability citations, `employment_stability` → employment stability, `employment_rationale` → employment stability rationale, and `employment_citations` → employment stability citations. An omitted key preserves the stored value; JSON `null` clears it. Names are matched case-insensitively after trimming, through `tracker_names` first and then `name`. An entry matching more than one company, or a company matched by more than one entry, is reported as a conflict and none of those entries are written. Invalid entries are skipped while remaining entries continue; unmatched companies are reported and never create a company or job. Applied scores use `Scored_By` `import` and take `Scored_At` from `as_of` when it parses; an invalid or absent `as_of` uses import time and adds a warning. `signals`, `employment_researched`, `jobs`, `job_ids`, `rubric`, and unknown fields are ignored. The file must contain a top-level object with `companies`; more than 5,000 entries is rejected before database writes.

Rationale flags trim surrounding whitespace, allow at most 2,000 characters, and are rejected when their score is null. Clearing a score also clears its Rationale, Citation_List, Scored_At, and Scored_By. The CLI has no flag that edits citations. Importer JSON/quiet output has exactly `dryRun`, `applied`, `unchanged`, `unmatched`, `conflicts`, `invalid`, `warnings`, and `failed` keys; `-q` / `--quiet` prints only that payload. With `--yes`, each entry is transactional, later entries continue after a failed entry, and a successful write refreshes the CSV mirror. Malformed file-level input exits nonzero before database access. After a valid file is planned/applied, unmatched, conflict, invalid, and warning groups exit successfully; failed writes or CSV mirror refresh failures exit nonzero. Score operations leave `Appeal`, `Application_Ease`, and favorite flags untouched.

On ordinary non-JSON, non-quiet commands, each unreported `Backfill_Conflict` is printed once to stderr as `Backfill_Conflict: <company> (<id>) has conflicting company stability values: <values>`, then marked reported only after the output succeeds. JSON, `--quiet`, and `--run-jobs` suppress this report.

### What not to build against

- No localhost HTTP API, Unix socket, or MCP for Job Tracker today
- Do not reintroduce a Node/Next server so agents can `fetch` the DB
- The GUI uses Tauri `invoke` (`desktop/src/lib/api.ts`). Agents may interact with the Tauri WebView to test UI behavior and appearance; use the CLI for pipeline automation.

Handlers live in `src-tauri/src/cli/` and call the same services as Tauri IPC, so CLI mutations also refresh the CSV mirror.

## Cursor Cloud specific instructions

Cloud agents run this repo on Linux. The environment install provides Tauri’s WebKitGTK packages and a Rust stable new enough to compile `src-tauri/Cargo.lock`. The default image’s Rust 1.83 stops on `edition2024` (for example `serde_spanned` 1.1.1). `Cargo.toml` `rust-version` is only a minimum and is older than what the lockfile needs.

- UI: `npm run tauri:dev` (needs a display). A browser tab at `http://localhost:1420/` only shows the “Open the desktop app” notice. Set `DISPLAY` and start a session bus with `dbus-launch` before the GUI. If the WebKit window is blank and the log mentions DRI3, set `WEBKIT_DISABLE_DMABUF_RENDERER=1`.
- CLI: `npm run cli -- --data-dir <dir> <command> --json`. Debug builds use repo `data/` when that directory exists. Packaged `jt`, the LaunchAgent, and `~/Library/Application Support/com.jobtracker.local` are macOS-only.
- Checks: `npm test`, `npm run test:desktop`, `npm run desktop:build`. On Node 22 / ICU 78, three Vitest assertions fail because `formatAnnualSalaryRange` renders `$120.0k` where the tests expect `$120k` (`maximumFractionDigits: 1` keeps a trailing zero). Rust tests and the Vite production build are the compile signal.
