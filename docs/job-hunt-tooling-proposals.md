# Job Tracker tooling proposals (free / reasonable build)

**Status:** draft for review
**Date:** 2026-09-29
**Context:** Feature ideas for Job Tracker and `jt`, covering job digests, live checks of Ashby/Greenhouse postings, and application prep. Goal: improve search quality and speed with tools that can be built or incorporated for free (or near-free).

**Suggested first build:** `jt vet-url` + safe archive close — supports every search and cleanup pass.

---

## Highest leverage — extend Job Tracker / `jt`

### 1. `jt vet-url` / batch live-vet
Given Ashby / Greenhouse / Lever URLs, return:
- open vs closed
- title, location, posted compensation
- Ashby `isListed` (or GH board presence)

Checking boards by hand is slow; one CLI command would cut a large share of search time and reduce “already tracked” / SPA-shell confusion.

### 2. Safe close = archive by default
Document and/or fix the quirk where `jt update --status closed` hard-deletes rows in the current CLI build. Add something like:

```bash
jt close <id> --reason "…"
```

Behavior: always `--archive`, append a dated note, then sync CSV.

### 3. Comp parser on wishlist
Pull posted bands from Ashby/Greenhouse into `comp_min` / `comp_max` (or equivalent). Enable filters such as:

```bash
jt list --max-comp <amount>
```

Directly supports cleanup passes by compensation without manual note scraping.

### 4. Ghost-job heuristics flag
Signals (non-exhaustive):
- age since publish / YC `lastActive`
- empty Work at a Startup sibling page
- SPA shell title “Jobs” with no JD body
- soft-close copy without a hard “closed” state

Set `posting_state=suspect` (or similar) **without** auto-closing — operator reviews.

### 5. Company risk notes join
Optional link from company → risk tier in a user-supplied spreadsheet so digests can surface the tier next to wishlist roles.

---

## Free sources / connectors (use or wire — don’t buy)

### 6. Full job lists from email digests
Browser playbook: open the digest link while signed in, export the job table to CSV for de-dupe against Job Tracker. Digest emails often show only a teaser of the full list.

### 7. Job newsletter archive watcher
Cron/routine that diffs a newsletter’s archive titles since the last run.

### 8. SEC Form D + Crunchbase-lite
Free EDGAR Form D pull for “months since last raise” on MEDIUM-risk names. Small script; no paid PitchBook.

### 9. Greenhouse / Ashby board watch diffs
Watches already exist. Expose triage such as:

```bash
jt watches triage --since 7d --fit-keywords "<keyword>,<keyword>"
```

Avoids manually dismissing unrelated roles from large boards while keeping possible fits.

---

## Apply-side (free; high friction today)

### 10. Apply-packet generator from template
Given a wishlist id:
1. Copy the base CV into `apply-packets/<Co>-<Role>-<date>/` (never mutate the original).
2. Draft bullet diffs for **approval only** before any new version is written.
3. Pull JD text into `jd.md`.

Keep edits minimal and show proposed edits first.

### 11. Gmail application-receipt matcher
Search a connected Gmail account for application confirmations and suggest flipping wishlist → applied.

---

## Nice-to-have (still free)

### 12. Public careers sitemap / API ping
For non-Ashby employers (e.g. Apple jobs API) with clearer open/closed than HTML string guessing.

### 13. Duplicate-company merger
Merge duplicate company rows (e.g. “Example Lab” vs “Example Labs”) in `jt` / app.

### 14. Weekly risk refresh script
Re-run Form D + news queries only for MEDIUM/HIGH rows in the risk spreadsheet.

---

## Skip / not worth free DIY

| Idea | Why skip |
|------|----------|
| Paid LinkedIn Sales Nav / Layoffs.fyi Pro | Headcount signals too noisy for the cost |
| Auto-apply bots | Against process and usually against ATS ToS |
| Full PitchBook clone | Form D + company blogs covered ~80% of risk-screen needs |

---

## Workflow constraints these tools must respect

- Never auto-favorite / pin jobs (favorites are set manually).
- Live-vet canonical ATS URLs before recommending.
- Comp thresholds, priority themes, and company exclusions are user settings. Keep them out of the repository.
- Keep Job Tracker app and CSV mirror in sync (`jt sync`).
- Digests: workflow log → new vetted keepers → still-open wishlist.

---

## Review checklist

- [ ] Agree on first build: `jt vet-url` + `jt close --reason`?
- [ ] Comp fields schema (`comp_min` / `comp_max` / currency / source)?
- [ ] Ghost flag UX: badge in app vs CLI-only?
- [ ] Digest export: browser playbook skill vs in-app helper?
- [ ] Any of 10–14 to schedule after the first build?
