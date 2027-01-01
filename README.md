# Job Tracker

Personal local Mac app for tracking job applications, resumes/cover letters, and company ATS watches.

The app is a **Tauri 2** desktop shell (`desktop/` UI + `src-tauri/` Rust backend).

## Requirements

- macOS 11+
- Node 20+
- Rust (stable) + Xcode Command Line Tools

```bash
# once
npm install
npm --prefix desktop install
rustup show   # or install from https://rustup.rs
```

## Quick start (Tauri)

```bash
npm run tauri:dev
# alias: npm run dev
```

Packaged `.app` (build only):

```bash
npm run tauri:build
# → src-tauri/target/release/bundle/macos/Job Tracker.app
```

Refresh the packaged app **and** retarget the jobs LaunchAgent:

```bash
npm run app:rebuild
```

Optional one-time setup so an app-path commit on the checked-out branch starts a background rebuild. Detached HEADs and dirty checkouts are skipped with a reason in `data/rebuild.log`:

```bash
npm run hooks:install
```

Day-to-day UI/Rust iteration still uses `npm run tauri:dev`; `app:rebuild` is for keeping the packaged `.app` (and LaunchAgent) current. It requires a clean checkout. It stages and verifies the app before replacement, keeps the previous verified app at `/Applications/Job Tracker.app.previous`, and restores the prior app and LaunchAgent configuration if promotion or LaunchAgent loading fails. If the app was running, it is relaunched and checked after installation.

## Data directory

| Mode | Path |
| --- | --- |
| Dev | repo `data/` (or `JOB_TRACKER_DATA_DIR`) |
| Release (no env override) | `~/Library/Application Support/com.jobtracker.local/` |

Override explicitly:

```bash
export JOB_TRACKER_DATA_DIR="/absolute/path/to/job-tracker/data"
```

Contents:

- `job-tracker.db` (+ WAL/SHM)
- `documents/`
- `jobs.csv` + `jobs.csv.sync.json`
- `jobs-worker.log`, `jobs-runner.lock`

Release builds may one-time migrate from a legacy repo `data/` tree into Application Support using a WAL checkpoint + copy of `db`/`-wal`/`-shm`, `documents/`, and CSV files (only when the destination DB is missing).

## Features

1. **Jobs** — paste a posting URL, set status/applied date/notes, rate overall appeal and how easy the application is, check whether the posting is still active
2. **Jobs CSV** — `jobs.csv` mirrors editable fields; rewritten after changes and by the jobs runner
3. **Documents** — import PDF/DOCX/TXT; open with the system viewer (`shell.open`), not raw web paths
4. **Companies / watches** — Greenhouse, Lever, Ashby board sync; careers pages produce review items
5. **Settings** — choose a CSV mirror path and tune watch/location preferences

### Closed status

`closed` is a normal persisted status: setting it (GUI, `jt update --status closed`, or a CSV row) keeps the job, records a `status_changed` event, preserves history, round-trips through CSV, and is counted in stats / `jt list --status closed`. It no longer deletes the job. Archiving (`archived`) is separate. Permanent deletion is `jt delete <id> --yes` (or the explicit Delete action in the app).

### Jobs CSV

- Editable columns: `url`, `title`, `company`, `status`, `applied_at`, `notes`, `location`, `latest_note`, `appeal`, `application_ease`, `company_stability`, `employment_stability`
- `appeal` is one overall score from 1 to 5 (**5 = most appealing**, 1 = least), covering salary, career growth, industry, role fit, and anything else that matters. Leave the cell blank for an unscored job. There is no default score, and a CSV that omits the column does not clear a score already stored in the app.
- `application_ease` is how easy that posting is to apply to, from 1 to 5 (**5 = easiest**, 1 = hardest). Leave the cell blank for an unscored job. There is no default score, and a CSV that omits the column does not clear a score already stored in the app.
- `company_stability` is a company-wide score from 1 to 5 (**5 = most stable**, 1 = least stable). `employment_stability` is a company-wide score from 1 to 5 (**5 = most secure**, 1 = least secure). The CSV repeats each company's stored score on every job row for that company. Leave either cell blank when that score is unscored. Blank score cells clear a stored score only when the import treats that cell as changed; omitting a score column, including the legacy omission of `employment_stability`, preserves the stored score.
- Company score metadata, including rationales, citations, scored-at timestamps, and scored-by sources, is not exported as CSV columns.
- The `.sync.json` sidecar beside the CSV stores the last-export baseline. In merge mode, a score cell is changed only when it differs from that baseline; for a row without a baseline, only a non-blank score cell counts as changed. In overwrite mode, present score columns are treated as changed. Changed score cells for one company and score must agree, including blank as a clear; disagreements create a company-level conflict and do not write that score, while other fields and companies continue to import.
- If the stored company score changed since the sidecar baseline, the stored value wins: the CSV score is reported as a conflict and does not overwrite the stored value. Invalid score cells must be an integer from 1 to 5 or blank; the entire row is skipped and reported with its row number and field/value, while other rows continue.
- A CSV import with **dry run** enabled reports the planned changes without writing jobs or scores. After a non-dry-run import, the mirror is exported again and the `.sync.json` sidecar baselines are rewritten to the current stored values.
- Conflicts (merge mode): DB wins when both sides changed since last export
- Desktop and CLI edits leave a pending CSV edit in place until the next sync. Sync merges the pending edit and keeps deletions made in Job Tracker since the last export.
- Blank `id` + url/title/company creates a job; missing CSV rows do not delete jobs
- By default, the mirror is `<data directory>/jobs.csv`. In **Settings**, choose another local
  `.csv` file to keep that mirror elsewhere; the app and background worker use the same saved
  location. Its `.sync.json` and `.lock` companion files live beside the selected CSV.

## Background worker

Hourly work must run even when the UI is closed. Prefer a LaunchAgent that invokes the **packaged binary**:

```bash
npm run app:rebuild
# or: npm run tauri:build && npm run jobs:install
launchctl list | grep com.jobtracker.local.jobs   # verify it is loaded
```

The installer unloads any previous `com.jobtracker.local.jobs` plist, rewrites it, and loads it (`launchctl load -w`; a load failure is reported with the manual command). Binary preference: `/Applications/Job Tracker.app/Contents/MacOS/job-tracker`, then the repo release bundle, release bin, debug bin:

```text
…/job-tracker --run-jobs --data-dir ~/Library/Application Support/com.jobtracker.local
```

The LaunchAgent, the GUI and packaged `jt` all use the **same Application Support DB**. Repo `data/` is dev-only. `JOB_TRACKER_DATA_DIR` overrides the installer default (it warns if that path is inside the repo), and release builds refuse `--run-jobs` against a data dir inside a git repo unless `--allow-dev-data` / `JOB_TRACKER_ALLOW_DEV_DATA=1` is given. `app:rebuild` keeps `rebuild.log`/`rebuild.lock` in repo `data/` but does not pass that path to `jobs:install`.

One-shot from the repo:

```bash
npm run jobs
# or: cargo run --manifest-path src-tauri/Cargo.toml -- --run-jobs
```

The runner is single-instance (flock on `jobs-runner.lock`) and emits `jobs-runner-progress` events when started from the UI.

Optional env vars:

```bash
JOB_TRACKER_DATA_DIR=/absolute/path/to/data
```

## Tests

```bash
npm test                 # Rust unit tests (CSV, safe_fetch, ATS parsers, …)
npm run test:desktop     # Desktop Vitest suite
npm run desktop:build    # Vite UI typecheck + build
```

Report CLI performance separately from correctness tests. The macOS harness uses identical temporary databases with 5,000 jobs, 8 KB descriptions, 6,000 events on one job, and 100 MiB of retained history. It runs three warmups and 30 measured repetitions, reporting median/p95 latency, output bytes, and peak RSS. Both executables must be release builds; it never uses the live database or network.

```bash
python3 scripts/benchmark-cli.py --baseline /path/to/before/job-tracker \
  --candidate src-tauri/target/release/job-tracker --output /tmp/jt-cli-benchmark.json
cargo test --manifest-path src-tauri/Cargo.toml --lib cli_projection_and_large_history -- --ignored --nocapture
```

## Scripts

| Command | Purpose |
| --- | --- |
| `npm run tauri:dev` | Run the Mac app (Vite + Rust) |
| `npm run tauri:build` | Produce `Job Tracker.app` |
| `npm run app:rebuild` | Build and verify packaged app, transactionally replace it, retarget LaunchAgent, notify |
| `npm run hooks:install` | Install local post-commit hook (background rebuild for clean app-code commits on the checked-out branch) |
| `npm run cli -- <cmd>` | Run Job Tracker CLI subcommands (e.g. `npm run cli -- list`, `stats`) |
| `npm run cli:install` | Symlink `jt` and `job-tracker` into `~/.local/bin/` for global terminal access |
| `npm run jobs` | One-shot posting / ATS / careers / CSV cycle |
| `npm run jobs:install` | Write/retarget the LaunchAgent plist |
| `npm test` | Rust unit tests |
| `npm run test:desktop` | Desktop UI unit tests |

## CLI / Terminal Usage

Job Tracker’s agent surface is the **CLI only** (no MCP server, no in-app chat). Terminal users and AI agents (Cursor, Claude Code, Grok Bot via local Shell, scripts) share the same `jt` binary as the packaged Mac app. Longer agent notes live in [`AGENTS.md`](AGENTS.md).

```bash
# Install global jt / job-tracker → packaged Job Tracker.app binary
npm run cli:install

# List & search (agents: always add --json)
jt list --status interviewing
jt list --search "Staff" --favorites --json
jt list --search "Remote" --json                 # Also searches location, careers URL, and job history
jt watches list --search "distributed systems" --new-only --json

# Compact reads (prefer for token savings; --compact / --fields apply to --json only)
jt list --json --compact                          # flat rows: id, companyName, title, status, canonicalUrl, scores, updatedAt
jt list --json --fields id,canonicalUrl,status,updatedAt
jt list --json --updated-since 2026-11-01         # only jobs with updatedAt >= bound (date or ISO-8601)
jt list --json --created-since 2026-11-01         # only jobs discovered on/after the bound (createdAt)
jt list --json --fields id,postingDate,lastCheckStatus,salaryMin,salaryMax
jt get <job_id_or_url> --json --compact
jt watches list --new-only --json                 # compact by default
jt watches list --new-only --json --created-since 2026-11-01
jt watches list --new-only --json --full          # legacy nested payload

# Pipeline overview
jt stats --json

# View job details and event history
jt get <job_id_or_url> --json

# Cheap URL de-dupe, including archived and closed jobs.
# Exit 0 if every URL is tracked, 1 if any is not, 2 if the check cannot run.
jt exists "https://boards.greenhouse.io/stripe/jobs/12345" --json
jt exists "https://example.com/a" "https://example.com/b/?utm_source=x" --json
jt exists --stdin --json <<'EOF'
https://example.com/a
https://example.com/b/
EOF

# Add job by URL (auto-scrapes title, company, location).
# Single add still fetches the page even when title and company are both supplied.
# A duplicate URL is an error: A job with this URL is already tracked.
jt add "https://boards.greenhouse.io/stripe/jobs/12345" --status wishlist --notes "Referred by Alex" --json

# Scored single-URL add. Appeal and application ease are 1-5. Salary is annual USD.
jt add "https://boards.greenhouse.io/stripe/jobs/12345" --appeal 4 --application-ease 3 --salary-min 150000 --salary-max 190000 --json

# Batch add. -F is the same as --file. One transaction, one rotated pre-write
# backup through pre_write_backup unless --no-backup, and one CSV rewrite after
# a commit that inserted rows. --dry-run writes nothing (no backup, no CSV
# refresh). --continue-on-error commits the rows that succeed. A rolled-back
# batch keeps its backup and reports added 0. Batch add skips duplicates as
# exists (ok, not a failure); a later same-file canonical URL is
# duplicate_in_file. A row with both title and company skips the page fetch;
# --skip-scrape skips it for every batch row. Single add still fetches.
# Adds are never auto-favorited: do not pass -f / --favorite, and do not write
# "favorite": true, unless the human explicitly asked to favorite.
jt add --file keepers.jsonl --json
jt add -F keepers.jsonl --dry-run --skip-scrape --json
jt add --file - --continue-on-error --no-backup --json

# Update status or log notes
jt update <job_id> --status applied --applied-at today --json
jt note <job_id> "Recruiter phone screen scheduled for Friday" --json

# Change a saved posting URL (id or current URL). --dry-run writes nothing.
# jt apply uses newUrl; url still identifies the existing job.
jt update <job_id> --url "https://boards.greenhouse.io/acme/jobs/456" --json
jt update "https://boards.greenhouse.io/acme/jobs/123" --url "https://boards.greenhouse.io/acme/jobs/456" --dry-run --json

# Same flags on several jobs: one transaction, one CSV rewrite, and one pre-write
# copy of the full database when changes are needed unless --no-backup; only the newest
# such backup is kept in <data_dir>/backups/. One-target
# `jt update` is unchanged (same output, no batch backup). This does not
# favorite a job and cannot delete. --dry-run writes nothing.
jt update <id1> <id2> --status applied --json
jt apply --file triage.jsonl --json
jt apply --file triage.jsonl --dry-run --json
jt apply --file - --continue-on-error --no-backup --json

# History retention: delete old runs / run_postings, careers snapshots and check
# evidence (never jobs, events, companies or watches), then checkpoint + VACUUM.
# Defaults: --keep-days 30 --keep-runs 10. --dry-run writes nothing. History
# prune still runs automatically at most once every 24 hours. LaunchAgent and
# CLI runs evaluate VACUUM on their own even when that prune is skipped (at most
# weekly, and only when >= 16 MiB is reclaimable). The desktop app does not
# auto-VACUUM.
jt maintenance prune --dry-run --json
jt maintenance prune --json
jt maintenance prune --keep-days 14 --keep-runs 24 --no-backup --json

# Read-only preview of old untriaged and dismissed watch discoveries.
jt watches prune --dry-run --json

# Permanently delete (closed status keeps the job; jt apply cannot delete; pass --yes for agents)
jt delete <job_id> --yes --json
jt delete <id_prefix> <job_id_or_url> --yes --json

# Overall appeal: 1 = least appealing, 5 = most. Blank means unscored.
jt update <job_id> --appeal 5 --json
jt update <job_id> --clear-appeal --json

# Application ease: 1 = hardest to apply, 5 = easiest. Blank means unscored.
jt update <job_id> --application-ease 5 --json
jt update <job_id> --clear-application-ease --json

# Annual USD salary bounds. Omit a flag to leave it unchanged; JSON null clears it in jt apply.
jt update <job_id> --salary-min 120000 --salary-max 180000 --json
jt update <job_id> --clear-salary-min --clear-salary-max --json

# ATS Watch triage
jt watches list --new-only --json
jt watches save <job_id>
jt watches dismiss <job_id>
```

Unchanged `jt update` / `jt apply` rows preserve timestamps and history. An entirely unchanged batch skips its backup and CSV export; a mixed batch keeps one full pre-write backup and one CSV export. Successful unchanged rows remain included in the existing `applied` count, and an unchanged batch returns `backupPath: null`. Compact and field-selected reads fetch only requested columns; current-schema CLI reads no longer run migrations on every invocation.

### Data directory for CLI vs GUI

Packaged `jt` defaults to the **same** release data dir as the GUI:

`~/Library/Application Support/com.jobtracker.local/`

Override with `--data-dir` or `JOB_TRACKER_DATA_DIR`. Debug/`cargo run` builds prefer the repo `data/` folder when present — that is **not** the live Application Support DB. Agents targeting the real pipeline should use packaged `jt` (or set `JOB_TRACKER_DATA_DIR` explicitly).

```bash
export JOB_TRACKER_DATA_DIR="$HOME/Library/Application Support/com.jobtracker.local"
jt list --status wishlist --json
```

`app:rebuild` flags: `--skip-jobs` (do not change the LaunchAgent), `--background` (used by the post-commit hook). Concurrent requests are serialized with an atomic `data/rebuild.lock`; the worker coalesces queued commits and rebuilds the latest clean HEAD. Requests accepted by the worker remain queued after a failure or dirty-checkout skip. A hook that sees a dirty checkout logs the skipped commit; run `npm run app:rebuild` after cleaning the checkout. Logs and pending requests live in `data/rebuild.log` and `data/rebuild-queue/`. Run deployment tooling checks with `npm run test:deployment`.

## Repo layout

```text
desktop/          Vite + React + Tailwind SPA
src-tauri/        Rust/Tauri backend (rusqlite, reqwest)
scripts/          LaunchAgent + rebuild + git hook installers
data/             Local SQLite + documents + CSV (gitignored)
```

## Code walkthrough

For a line-oriented explanation of the Tauri startup, React pages, Rust command bridge,
SQLite schema, integrations, CSV synchronization, CLI, and hourly worker, see
[`docs/CODE_WALKTHROUGH.md`](docs/CODE_WALKTHROUGH.md).
