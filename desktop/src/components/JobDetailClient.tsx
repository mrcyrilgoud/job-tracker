import { formatDistanceToNow } from "date-fns";
import { Link } from "react-router-dom";
import { useCallback, useEffect, useState } from "react";

import { APPEAL_SCALE_LABEL, AppealSelect } from "@/components/AppealSelect";
import {
  APPLICATION_EASE_SCALE_LABEL,
  ApplicationEaseSelect,
} from "@/components/ApplicationEaseSelect";
import {
  COMPANY_STABILITY_SCALE_LABEL,
  CompanyStabilitySelect,
} from "@/components/CompanyStabilitySelect";
import {
  EMPLOYMENT_STABILITY_SCALE_LABEL,
  EmploymentStabilitySelect,
} from "@/components/EmploymentStabilitySelect";
import { FavoriteButton } from "@/components/FavoriteButton";
import { AlertIcon, ArchiveIcon, ArrowUpRightIcon, CheckIcon, TrashIcon } from "@/components/icons";
import { api, type UpdateJobInput } from "@/lib/api";
import { jobStatuses, type JobDetail, type JobStatus, type PostingState } from "@/lib/schema";
import {
  checkResultNote,
  jobStatusPresentation,
  postingStateMatters,
  postingStatePresentation,
  toneClasses,
} from "@/lib/ui";

type Initial = {
  title: string;
  companyName: string;
  status: JobStatus;
  appliedAt: string | null;
  notes: string | null;
  description: string | null;
  postingState: PostingState;
  lastCheckedAt: string | null;
  lastCheckResult: string | null;
  url: string;
  companyId: string;
  isNewFromWatch: boolean;
  isFavorite: boolean;
  appeal: number | null;
  applicationEase: number | null;
  companyStability: number | null;
  companyStabilityRationale: string | null;
  companyStabilityCitations: string[] | null;
  employmentStability: number | null;
  employmentStabilityRationale: string | null;
  employmentStabilityCitations: string[] | null;
  salaryMin: number | null;
  salaryMax: number | null;
};

/** The editable subset of a job. Compared against the last persisted copy to
 *  decide whether there is anything to save. */
type Draft = {
  title: string;
  companyName: string;
  status: JobStatus;
  appliedAt: string;
  notes: string;
  description: string;
  isFavorite: boolean;
  appeal: number | null;
  applicationEase: number | null;
  companyStability: number | null;
  employmentStability: number | null;
  salaryMin: string;
  salaryMax: string;
};

export type JobDetailUpdateMode = "save" | "check" | "attachment" | "full";

type SaveState = "saving" | "unsaved" | "just-saved" | "clean";

type ScoreDetails = {
  companyStability: number | null;
  companyStabilityRationale: string | null;
  companyStabilityCitations: string[] | null;
  employmentStability: number | null;
  employmentStabilityRationale: string | null;
  employmentStabilityCitations: string[] | null;
};

function scoreDetailsFromInitial(initial: Initial): ScoreDetails {
  return {
    companyStability: initial.companyStability,
    companyStabilityRationale: initial.companyStabilityRationale,
    companyStabilityCitations: initial.companyStabilityCitations,
    employmentStability: initial.employmentStability,
    employmentStabilityRationale: initial.employmentStabilityRationale,
    employmentStabilityCitations: initial.employmentStabilityCitations,
  };
}

function scoreDetailsFromCompany(company: JobDetail["company"]): ScoreDetails {
  return {
    companyStability: company.companyStability,
    companyStabilityRationale: company.companyStabilityRationale,
    companyStabilityCitations: company.companyStabilityCitations,
    employmentStability: company.employmentStability,
    employmentStabilityRationale: company.employmentStabilityRationale,
    employmentStabilityCitations: company.employmentStabilityCitations,
  };
}

function toDraft(initial: Initial): Draft {
  return {
    title: initial.title,
    companyName: initial.companyName,
    status: initial.status,
    appliedAt: initial.appliedAt ? initial.appliedAt.slice(0, 10) : "",
    notes: initial.notes ?? "",
    description: initial.description ?? "",
    isFavorite: initial.isFavorite,
    appeal: initial.appeal,
    applicationEase: initial.applicationEase,
    companyStability: initial.companyStability,
    employmentStability: initial.employmentStability,
    salaryMin: initial.salaryMin === null ? "" : String(initial.salaryMin),
    salaryMax: initial.salaryMax === null ? "" : String(initial.salaryMax),
  };
}

function draftsMatch(a: Draft, b: Draft): boolean {
  return (
    a.title === b.title &&
    a.companyName === b.companyName &&
    a.status === b.status &&
    a.appliedAt === b.appliedAt &&
    a.notes === b.notes &&
    a.description === b.description &&
    a.isFavorite === b.isFavorite &&
    a.appeal === b.appeal &&
    a.applicationEase === b.applicationEase &&
    a.companyStability === b.companyStability &&
    a.employmentStability === b.employmentStability &&
    a.salaryMin === b.salaryMin &&
    a.salaryMax === b.salaryMax
  );
}

function saveStateCopy(state: SaveState): { label: string; className: string } {
  switch (state) {
    case "saving":
      return { label: "Saving…", className: "text-[var(--muted)]" };
    case "unsaved":
      return { label: "Unsaved changes", className: "text-[var(--amber-ink)]" };
    case "just-saved":
      return { label: "Saved", className: "text-[var(--green-ink)]" };
    case "clean":
      return { label: "All changes saved", className: "text-[var(--faint)]" };
    default: {
      const _exhaustive: never = state;
      return _exhaustive;
    }
  }
}

export function JobDetailClient({
  jobId,
  initial,
  companyNames,
  onUpdated,
  onDeleted,
}: {
  jobId: string;
  initial: Initial;
  companyNames: string[];
  onUpdated: (payload: { detail?: JobDetail; mode: JobDetailUpdateMode }) => void;
  onDeleted?: () => void;
}) {
  // `saved` mirrors what the database holds; `draft` is what the person sees.
  // The gap between the two is the entire save story this card tells.
  const [saved, setSaved] = useState<Draft>(() => toDraft(initial));
  const [draft, setDraft] = useState<Draft>(() => toDraft(initial));
  const [scoreDetails, setScoreDetails] = useState<ScoreDetails>(() => scoreDetailsFromInitial(initial));
  const [posting, setPosting] = useState({
    state: initial.postingState,
    lastCheckedAt: initial.lastCheckedAt,
    lastCheckResult: initial.lastCheckResult,
  });
  const [saving, setSaving] = useState(false);
  const [checking, setChecking] = useState(false);
  const [archiving, setArchiving] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [showDeleteModal, setShowDeleteModal] = useState(false);
  const [justSaved, setJustSaved] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // A background run can refresh the parent detail while this editor remains
  // mounted. Keep the read-only posting status in sync without overwriting any
  // unsaved draft fields.
  useEffect(() => {
    setPosting({
      state: initial.postingState,
      lastCheckedAt: initial.lastCheckedAt,
      lastCheckResult: initial.lastCheckResult,
    });
  }, [initial.postingState, initial.lastCheckedAt, initial.lastCheckResult]);

  useEffect(() => {
    setScoreDetails(scoreDetailsFromInitial(initial));
  }, [
    initial.companyStability,
    initial.companyStabilityRationale,
    initial.companyStabilityCitations,
    initial.employmentStability,
    initial.employmentStabilityRationale,
    initial.employmentStabilityCitations,
  ]);

  const isDirty = !draftsMatch(draft, saved);
  const postingInfo = postingStateMatters(draft.status)
    ? postingStatePresentation(posting.state, posting.lastCheckedAt)
    : null;
  const checkNote = checkResultNote(posting.lastCheckResult);

  const saveState: SaveState = saving
    ? "saving"
    : isDirty
      ? "unsaved"
      : justSaved
        ? "just-saved"
        : "clean";
  const saveCopy = saveStateCopy(saveState);

  useEffect(() => {
    if (!justSaved) return;
    const timer = setTimeout(() => setJustSaved(false), 4000);
    return () => clearTimeout(timer);
  }, [justSaved]);

  useEffect(() => {
    if (!isDirty) return;
    function warn(event: BeforeUnloadEvent) {
      event.preventDefault();
    }
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  }, [isDirty]);

  function update<K extends keyof Draft>(key: K, value: Draft[K]) {
    setDraft((current) => ({ ...current, [key]: value }));
    setJustSaved(false);
    setError(null);
  }

  const save = useCallback(async () => {
    setSaving(true);
    setError(null);
    const attempted = draft;
    try {
      const updates: UpdateJobInput = {};
      if (attempted.title !== saved.title) updates.title = attempted.title;
      if (attempted.companyName !== saved.companyName) updates.companyName = attempted.companyName;
      if (attempted.status !== saved.status) updates.status = attempted.status;
      if (attempted.appliedAt !== saved.appliedAt) {
        updates.appliedAt = attempted.appliedAt ? new Date(attempted.appliedAt).toISOString() : null;
      }
      if (attempted.notes !== saved.notes) updates.notes = attempted.notes;
      if (attempted.description !== saved.description) updates.description = attempted.description;
      if (attempted.isFavorite !== saved.isFavorite) updates.isFavorite = attempted.isFavorite;
      if (attempted.appeal !== saved.appeal) updates.appeal = attempted.appeal;
      if (attempted.applicationEase !== saved.applicationEase) {
        updates.applicationEase = attempted.applicationEase;
      }
      if (attempted.salaryMin !== saved.salaryMin) {
        updates.salaryMin = attempted.salaryMin.trim() === "" ? null : Number(attempted.salaryMin);
      }
      if (attempted.salaryMax !== saved.salaryMax) {
        updates.salaryMax = attempted.salaryMax.trim() === "" ? null : Number(attempted.salaryMax);
      }
      if (attempted.companyStability !== saved.companyStability) {
        updates.companyStability = attempted.companyStability;
      }
      if (attempted.employmentStability !== saved.employmentStability) {
        updates.employmentStability = attempted.employmentStability;
      }
      const result = await api.updateJob(jobId, updates);
      const detail = result.detail;
      setScoreDetails(scoreDetailsFromCompany(detail.company));
      const baseline: Draft = {
        title: detail.job.title,
        companyName: detail.company.name,
        status: detail.job.status,
        appliedAt: detail.job.appliedAt ? detail.job.appliedAt.slice(0, 10) : "",
        notes: detail.job.notes ?? "",
        description: detail.job.description ?? "",
        isFavorite: detail.job.isFavorite,
        appeal: detail.job.appeal,
        applicationEase: detail.job.applicationEase,
        companyStability: detail.job.companyStability,
        employmentStability: detail.job.employmentStability,
        salaryMin: detail.job.salaryMin === null ? "" : String(detail.job.salaryMin),
        salaryMax: detail.job.salaryMax === null ? "" : String(detail.job.salaryMax),
      };
      setSaved(baseline);
      // Keep only newer local edits over the fresh values returned by the save.
      setDraft((current) => {
        const merged = { ...baseline };
        for (const key of Object.keys(current) as (keyof Draft)[]) {
          if (current[key] !== attempted[key]) Object.assign(merged, { [key]: current[key] });
        }
        return merged;
      });
      setJustSaved(true);
      onUpdated({ detail, mode: "save" });
    } catch (err) {
      setError(err instanceof Error ? err.message : "Save failed");
    } finally {
      setSaving(false);
    }
  }, [draft, jobId, onUpdated, saved]);

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.key !== "s" || !(event.metaKey || event.ctrlKey)) return;
      event.preventDefault();
      if (isDirty && !saving) void save();
    }
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [isDirty, saving, save]);

  async function toggleFavoriteDirectly() {
    const nextFav = !draft.isFavorite;
    update("isFavorite", nextFav);
    try {
      const res = await api.setFavorite(jobId, nextFav);
      setSaved((prev) => ({ ...prev, isFavorite: res.item.job.isFavorite }));
      setDraft((prev) => ({ ...prev, isFavorite: res.item.job.isFavorite }));
      onUpdated({ mode: "save" });
    } catch {
      // Revert if direct call fails
      update("isFavorite", !nextFav);
    }
  }

  async function checkPosting() {
    setChecking(true);
    setError(null);
    try {
      const result = await api.checkJobPosting(jobId);
      setPosting({
        state: result.postingState as PostingState,
        lastCheckedAt: result.lastCheckedAt,
        lastCheckResult: result.lastCheckResult,
      });
      onUpdated({ mode: "check" });
    } catch (err) {
      setError(err instanceof Error ? err.message : "Check failed");
    } finally {
      setChecking(false);
    }
  }

  async function toggleArchive() {
    setArchiving(true);
    setError(null);
    try {
      if (draft.status === "archived") {
        const res = await api.unarchiveJob(jobId);
        const detail = res.detail;
        const baseline = toDraft({
          ...initial,
          title: detail.job.title,
          companyName: detail.company.name,
          status: detail.job.status,
          appliedAt: detail.job.appliedAt,
          notes: detail.job.notes,
          isFavorite: detail.job.isFavorite,
          appeal: detail.job.appeal,
          applicationEase: detail.job.applicationEase,
          companyStability: detail.job.companyStability,
          employmentStability: detail.job.employmentStability,
          salaryMin: detail.job.salaryMin,
          salaryMax: detail.job.salaryMax,
        });
        setSaved(baseline);
        setDraft(baseline);
        setJustSaved(true);
        onUpdated({ detail, mode: "save" });
      } else {
        const res = await api.archiveJob(jobId);
        const detail = res.detail;
        const baseline = toDraft({
          ...initial,
          title: detail.job.title,
          companyName: detail.company.name,
          status: detail.job.status,
          appliedAt: detail.job.appliedAt,
          notes: detail.job.notes,
          isFavorite: detail.job.isFavorite,
          appeal: detail.job.appeal,
          applicationEase: detail.job.applicationEase,
          companyStability: detail.job.companyStability,
          employmentStability: detail.job.employmentStability,
          salaryMin: detail.job.salaryMin,
          salaryMax: detail.job.salaryMax,
        });
        setSaved(baseline);
        setDraft(baseline);
        setJustSaved(true);
        onUpdated({ detail, mode: "save" });
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to update archive status");
    } finally {
      setArchiving(false);
    }
  }

  async function confirmDelete() {
    setDeleting(true);
    setError(null);
    try {
      await api.deleteJob(jobId);
      setShowDeleteModal(false);
      onDeleted?.();
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to delete job");
      setDeleting(false);
    }
  }

  useEffect(() => {
    if (!showDeleteModal) return;
    function handleKeyDown(e: KeyboardEvent) {
      if (e.key === "Escape" && !deleting) {
        setShowDeleteModal(false);
      }
    }
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [showDeleteModal, deleting]);

  return (
    <>
      <form
        onSubmit={(event) => {
          event.preventDefault();
          void save();
        }}
        className="card overflow-hidden"
      >
        {/* Reversed on narrow screens so the status sits above a full-width title
            instead of squeezing it into a clipped column. */}
        <div className="flex flex-col-reverse gap-3 p-6 pb-5 sm:flex-row sm:items-start sm:justify-between sm:gap-4">
          <div className="min-w-0 flex-1 space-y-1">
            <div className="flex items-center gap-2">
              <input
                value={draft.title}
                onChange={(event) => update("title", event.target.value)}
                aria-label="Job title"
                className="field-quiet w-full max-w-xl font-display text-2xl font-semibold tracking-tight"
              />
              <FavoriteButton
                isFavorite={draft.isFavorite}
                onToggle={() => void toggleFavoriteDirectly()}
                size={20}
              />
            </div>
            <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-sm text-[var(--muted)]">
              <input
                value={draft.companyName}
                onChange={(event) => update("companyName", event.target.value)}
                aria-label="Company"
                autoComplete="organization"
                list="job-company-options"
                required
                size={Math.min(Math.max(draft.companyName.length, 6), 36)}
                className="field-quiet"
              />
              <datalist id="job-company-options">
                {companyNames.map((name) => (
                  <option key={name} value={name} />
                ))}
              </datalist>
              <span aria-hidden="true" className="text-[var(--faint)]">
                ·
              </span>
              <a
                href={initial.url}
                target="_blank"
                rel="noreferrer"
                className="inline-flex items-center gap-1 font-medium text-[var(--accent)] hover:underline"
              >
                Open posting
                <ArrowUpRightIcon size={13} />
              </a>
            </div>
          </div>

          <div className="flex shrink-0 flex-row items-center gap-2 sm:flex-col sm:items-end sm:gap-1.5 sm:text-right">
            {postingInfo ? (
              <span className={`pill ${toneClasses[postingInfo.tone]}`}>
                <span className="pill-dot" />
                {postingInfo.label}
              </span>
            ) : null}
            {posting.lastCheckedAt ? (
              <span className="text-xs text-[var(--faint)]">
                Checked{" "}
                {formatDistanceToNow(new Date(posting.lastCheckedAt), { addSuffix: true })}
              </span>
            ) : null}
          </div>
        </div>

        <div className="space-y-5 border-t border-[var(--border)] p-6">
          <div className="grid max-w-3xl gap-4 sm:grid-cols-3">
            <div>
              <label htmlFor="job-stage" className="field-label">
                Stage
              </label>
              <select
                id="job-stage"
                value={draft.status}
                onChange={(event) => update("status", event.target.value as JobStatus)}
                className="field"
              >
                {jobStatuses.map((value) => (
                  <option key={value} value={value}>
                    {jobStatusPresentation(value).label}
                  </option>
                ))}
              </select>
            </div>

            <div>
              <label htmlFor="job-applied" className="field-label">
                Applied
              </label>
              <input
                id="job-applied"
                type="date"
                value={draft.appliedAt}
                onChange={(event) => update("appliedAt", event.target.value)}
                aria-describedby={draft.appliedAt ? undefined : "job-applied-hint"}
                className="field"
              />
              {draft.appliedAt ? (
                <button
                  type="button"
                  onClick={() => update("appliedAt", "")}
                  className="btn btn-ghost btn-sm mt-1 -ml-2.5"
                >
                  Clear date
                </button>
              ) : (
                <p id="job-applied-hint" className="mt-1.5 text-xs text-[var(--faint)]">
                  No date set yet
                </p>
              )}
            </div>

            <div>
              <label htmlFor="job-appeal" className="field-label" title={APPEAL_SCALE_LABEL}>
                {APPEAL_SCALE_LABEL}
              </label>
              <AppealSelect
                id="job-appeal"
                value={draft.appeal}
                onChange={(appeal) => update("appeal", appeal)}
              />
              <p className="mt-1.5 text-xs text-[var(--faint)]">
                One overall score for salary, growth, industry, and role fit. Leave unscored until you decide.
              </p>
            </div>
            <div>
              <label htmlFor="job-application-ease" className="field-label" title={APPLICATION_EASE_SCALE_LABEL}>
                {APPLICATION_EASE_SCALE_LABEL}
              </label>
              <ApplicationEaseSelect
                id="job-application-ease"
                value={draft.applicationEase}
                onChange={(applicationEase) => update("applicationEase", applicationEase)}
              />
              <p className="mt-1.5 text-xs text-[var(--faint)]">
                How easy this posting is to apply to. 5 is easiest. Leave unscored until you decide.
              </p>
            </div>
            <div>
              <label htmlFor="job-company-stability" className="field-label" title={COMPANY_STABILITY_SCALE_LABEL}>
                {COMPANY_STABILITY_SCALE_LABEL}
              </label>
              <CompanyStabilitySelect
                id="job-company-stability"
                value={draft.companyStability}
                onChange={(companyStability) => update("companyStability", companyStability)}
              />
            </div>
            <div>
              <label htmlFor="job-employment-stability" className="field-label" title={EMPLOYMENT_STABILITY_SCALE_LABEL}>
                {EMPLOYMENT_STABILITY_SCALE_LABEL}
              </label>
              <EmploymentStabilitySelect
                id="job-employment-stability"
                value={draft.employmentStability}
                onChange={(employmentStability) => update("employmentStability", employmentStability)}
              />
            </div>
            <div className="sm:col-span-2">
              <span className="field-label">Salary range (USD per year)</span>
              <div className="grid grid-cols-2 gap-3">
                <label className="sr-only" htmlFor="job-salary-min">Minimum annual salary in USD</label>
                <input
                  id="job-salary-min"
                  type="number"
                  min="0"
                  step="1"
                  inputMode="numeric"
                  value={draft.salaryMin}
                  onChange={(event) => update("salaryMin", event.target.value)}
                  placeholder="Minimum (optional)"
                  className="field"
                />
                <label className="sr-only" htmlFor="job-salary-max">Maximum annual salary in USD</label>
                <input
                  id="job-salary-max"
                  type="number"
                  min="0"
                  step="1"
                  inputMode="numeric"
                  value={draft.salaryMax}
                  onChange={(event) => update("salaryMax", event.target.value)}
                  placeholder="Maximum (optional)"
                  className="field"
                />
              </div>
            </div>
          </div>

          <div className="space-y-3 rounded-xl bg-[var(--surface-muted)] px-4 py-3 text-sm text-[var(--muted)]">
            <p>
              Company and employment stability apply to every job at {initial.companyName}.{" "}
              <Link
                to={`/companies/${initial.companyId}`}
                className="font-medium text-[var(--accent)] hover:underline"
              >
                View company details
              </Link>
              .
            </p>
            <div className="grid gap-3 sm:grid-cols-2">
              {scoreDetails.companyStability !== null &&
              (scoreDetails.companyStabilityRationale || scoreDetails.companyStabilityCitations?.length) ? (
                <div>
                  <p className="text-xs font-medium text-[var(--foreground)]">Company stability evidence</p>
                  {scoreDetails.companyStabilityRationale ? (
                    <p className="mt-1 whitespace-pre-wrap">{scoreDetails.companyStabilityRationale}</p>
                  ) : null}
                  {scoreDetails.companyStabilityCitations?.length ? (
                    <ul className="mt-1 space-y-0.5">
                      {scoreDetails.companyStabilityCitations.map((citation) => (
                        <li key={citation}>
                          <a
                            href={citation}
                            target="_blank"
                            rel="noreferrer"
                            className="break-all text-[var(--accent)] hover:underline"
                          >
                            {citation}
                          </a>
                        </li>
                      ))}
                    </ul>
                  ) : null}
                </div>
              ) : null}
              {scoreDetails.employmentStability !== null &&
              (scoreDetails.employmentStabilityRationale || scoreDetails.employmentStabilityCitations?.length) ? (
                <div>
                  <p className="text-xs font-medium text-[var(--foreground)]">Employment stability evidence</p>
                  {scoreDetails.employmentStabilityRationale ? (
                    <p className="mt-1 whitespace-pre-wrap">{scoreDetails.employmentStabilityRationale}</p>
                  ) : null}
                  {scoreDetails.employmentStabilityCitations?.length ? (
                    <ul className="mt-1 space-y-0.5">
                      {scoreDetails.employmentStabilityCitations.map((citation) => (
                        <li key={citation}>
                          <a
                            href={citation}
                            target="_blank"
                            rel="noreferrer"
                            className="break-all text-[var(--accent)] hover:underline"
                          >
                            {citation}
                          </a>
                        </li>
                      ))}
                    </ul>
                  ) : null}
                </div>
              ) : null}
            </div>
          </div>

          <div>
            <label htmlFor="job-description" className="field-label flex items-center justify-between">
              <span>Job Description</span>
              <span className="text-xs font-normal text-[var(--faint)]">Scraped or pasted role details</span>
            </label>
            <textarea
              id="job-description"
              value={draft.description}
              onChange={(event) => update("description", event.target.value)}
              rows={6}
              placeholder="Paste full job description, role expectations, qualifications, or requirements…"
              className="field font-mono text-xs leading-relaxed"
            />
          </div>

          <div>
            <label htmlFor="job-notes" className="field-label flex items-center justify-between">
              <span>Notes</span>
              <span className="text-xs font-normal text-[var(--faint)]">Personal thoughts & prep</span>
            </label>
            <textarea
              id="job-notes"
              value={draft.notes}
              onChange={(event) => update("notes", event.target.value)}
              rows={4}
              placeholder="Anything worth remembering about this one (referrals, compensation, prep thoughts)…"
              className="field"
            />
          </div>

          {checkNote ? <p className="text-xs text-[var(--muted)]">{checkNote}</p> : null}

          {error ? (
            <p className="flex items-center gap-2 rounded-xl bg-[var(--danger-soft)] px-3.5 py-2.5 text-sm text-[var(--danger)]">
              <AlertIcon size={15} />
              <span className="flex-1">{error}</span>
              <button type="button" className="font-medium underline" onClick={() => setError(null)}>
                Dismiss
              </button>
            </p>
          ) : null}
        </div>

        <div className="card-footer">
          <div className="flex flex-wrap items-center gap-3">
            <p aria-live="polite" className={`save-state ${saveCopy.className}`}>
              {saveState === "saving" ? (
                <span className="spinner" />
              ) : saveState === "just-saved" ? (
                <CheckIcon size={14} />
              ) : (
                <span className="save-state-dot" />
              )}
              {saveCopy.label}
            </p>

            <button
              type="button"
              onClick={() => setShowDeleteModal(true)}
              disabled={deleting || saving}
              className="btn btn-ghost text-[var(--danger)] hover:bg-[var(--danger-soft)] flex items-center gap-1.5 text-xs py-1.5 px-2.5"
              title="Permanently delete job from database and CSV"
            >
              <TrashIcon size={14} />
              <span>Delete job</span>
            </button>
          </div>

          <div className="ml-auto flex flex-wrap items-center gap-2">
            <button
              type="button"
              onClick={() => void toggleArchive()}
              disabled={archiving || saving}
              className="btn btn-secondary flex items-center gap-1.5"
              title={
                draft.status === "archived"
                  ? "Restore this role to the active pipeline"
                  : "Archive this role if you are not actively considering it"
              }
            >
              {archiving ? (
                <span className="spinner" />
              ) : (
                <ArchiveIcon size={14} />
              )}
              <span>{draft.status === "archived" ? "Restore role" : "Archive"}</span>
            </button>

            {isDirty ? (
              <button
                type="button"
                onClick={() => {
                  setDraft(saved);
                  setError(null);
                }}
                disabled={saving}
                className="btn btn-ghost"
              >
                Discard
              </button>
            ) : null}
            <button
              type="button"
              onClick={() => void checkPosting()}
              disabled={checking}
              className="btn btn-secondary"
            >
              {checking ? <span className="spinner" /> : null}
              {checking ? "Checking…" : "Check posting"}
            </button>
            <button type="submit" disabled={!isDirty || saving} className="btn btn-primary">
              {saving ? "Saving…" : "Save"}
            </button>
          </div>
        </div>
      </form>

      {showDeleteModal ? (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4 backdrop-blur-sm"
          role="presentation"
        >
          <section
            role="dialog"
            aria-modal="true"
            aria-labelledby="delete-job-dialog-title"
            className="card w-full max-w-md p-6 shadow-[var(--shadow-lg)] space-y-4"
          >
            <div className="flex items-center gap-3">
              <span className="flex h-10 w-10 shrink-0 items-center justify-center rounded-xl bg-[var(--danger-soft)] text-[var(--danger)]">
                <TrashIcon size={20} />
              </span>
              <div>
                <h3
                  id="delete-job-dialog-title"
                  className="font-display text-lg font-semibold text-[var(--foreground)]"
                >
                  Delete job posting?
                </h3>
                <p className="text-xs text-[var(--muted)]">Permanent removal from database and CSV</p>
              </div>
            </div>

            <p className="text-sm text-[var(--muted)] leading-relaxed">
              Are you sure you want to delete <strong className="text-[var(--foreground)]">{draft.title}</strong> at{" "}
              <strong className="text-[var(--foreground)]">{draft.companyName}</strong>?
            </p>
            <p className="text-xs text-[var(--faint)]">
              This will permanently delete this job, its timeline history, and document attachment links from your local database and the synchronized CSV file. This cannot be undone.
            </p>

            <div className="flex items-center justify-end gap-2 pt-2">
              <button
                type="button"
                onClick={() => setShowDeleteModal(false)}
                disabled={deleting}
                className="btn btn-secondary"
              >
                Cancel
              </button>
              <button
                type="button"
                onClick={() => void confirmDelete()}
                disabled={deleting}
                className="btn bg-[var(--danger)] text-white hover:opacity-90 flex items-center gap-1.5"
              >
                {deleting ? <span className="spinner" /> : <TrashIcon size={14} />}
                <span>{deleting ? "Deleting…" : "Delete permanently"}</span>
              </button>
            </div>
          </section>
        </div>
      ) : null}
    </>
  );
}
