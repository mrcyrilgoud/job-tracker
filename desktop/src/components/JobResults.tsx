import { formatDistanceToNow } from "date-fns";
import { memo, type RefObject } from "react";
import { Link } from "react-router-dom";

import { APPEAL_SCALE_LABEL, AppealSelect } from "@/components/AppealSelect";
import { APPLICATION_EASE_SCALE_LABEL, ApplicationEaseSelect } from "@/components/ApplicationEaseSelect";
import { COMPANY_STABILITY_SCALE_LABEL, CompanyStabilitySelect } from "@/components/CompanyStabilitySelect";
import {
  EMPLOYMENT_STABILITY_SCALE_LABEL,
  EmploymentStabilitySelect,
} from "@/components/EmploymentStabilitySelect";
import { FavoriteButton } from "@/components/FavoriteButton";
import { ArchiveIcon, TrashIcon } from "@/components/icons";
import { JobsBoardView } from "@/components/JobsBoardView";
import { StatusQuickChange } from "@/components/StatusQuickChange";
import type { JobListSummary, JobStatus } from "@/lib/schema";
import {
  jobSourceLabel,
  postingStateMatters,
  postingStatePresentation,
  toneClasses,
} from "@/lib/ui";

type JobResultActions = {
  handleToggleFavorite: (id: string) => void;
  handleUpdateStatus: (id: string, status: JobStatus) => void;
  handleToggleArchive: (id: string, status: JobStatus) => void;
  requestDeleteJob: (job: { id: string; title: string; companyName: string }) => void;
  toggleJobSelection: (id: string) => void;
  retryStatus: (id: string) => void;
  handleSetAppeal: (id: string, score: number | null) => void;
  handleSetApplicationEase: (id: string, score: number | null) => void;
  handleSetCompanyStability: (id: string, score: number | null) => void;
  handleSetEmploymentStability: (id: string, score: number | null) => void;
};

type JobResultsProps = {
  jobs: JobListSummary[];
  viewMode: "list" | "board";
  isArchivedFilter: boolean;
  selectedJobIds: Set<string>;
  selectionDisabled: boolean;
  togglingFavId: string | null;
  statusChanges: Record<string, { pending: boolean; error?: string }>;
  jobActions: RefObject<JobResultActions>;
};

export const JobResults = memo(function JobResults({
  jobs,
  viewMode,
  isArchivedFilter,
  selectedJobIds,
  selectionDisabled,
  togglingFavId,
  statusChanges,
  jobActions,
}: JobResultsProps) {
  return (
    viewMode === "board" ? (
      <JobsBoardView
        jobs={jobs}
        onToggleFavorite={(id) => jobActions.current.handleToggleFavorite(id)}
        onUpdateStatus={(id, status) => jobActions.current.handleUpdateStatus(id, status)}
        onToggleArchive={(id, status) => jobActions.current.handleToggleArchive(id, status)}
        onDeleteJob={(job) => jobActions.current.requestDeleteJob(job)}
        selection={isArchivedFilter ? {
          selectedIds: selectedJobIds,
          disabled: selectionDisabled,
          onToggle: (id) => jobActions.current.toggleJobSelection(id),
        } : undefined}
        isPendingFavorite={(id) => togglingFavId === id}
        isPendingStatus={(id) => statusChanges[id]?.pending ?? false}
        statusError={(id) => statusChanges[id]?.error}
        onRetryStatus={(id) => jobActions.current.retryStatus(id)}
      />
    ) : (
      <ul className="space-y-3">
        {jobs.map(({ job, companyName }) => {
          const postingInfo = postingStateMatters(job.status)
            ? postingStatePresentation(job.postingState, job.lastCheckedAt)
            : null;
          const source = jobSourceLabel(job.source);
          const selected = selectedJobIds.has(job.id);
          return (
            <li
              key={job.id}
              className={`archived-selection-row relative ${selected ? "is-selected" : ""}`}
            >
              <Link
                to={`/jobs/${job.id}`}
                className={`card group block p-5 hover:shadow-[var(--shadow-md)] ${
                  isArchivedFilter ? "archived-job-card pl-12" : ""
                } ${selected ? "is-selected" : ""}`}
              >
                <div className="flex min-w-0 flex-col gap-3">
                  <div className="min-w-0 space-y-2">
                    <div className="flex flex-wrap items-center gap-2">
                      {job.status !== "archived" ? (
                        <StatusQuickChange
                          currentStatus={job.status}
                          pending={statusChanges[job.id]?.pending ?? false}
                          error={statusChanges[job.id]?.error}
                          onRetry={() => jobActions.current.retryStatus(job.id)}
                          onStatusChange={(nextStatus) => jobActions.current.handleUpdateStatus(job.id, nextStatus)}
                        />
                      ) : (
                        <span className="pill bg-[var(--stone-soft)] text-[var(--stone-ink)]">Archived</span>
                      )}
                      {postingInfo ? (
                        <span className={`pill ${toneClasses[postingInfo.tone]}`}>
                          <span className="pill-dot" />
                          {postingInfo.label}
                        </span>
                      ) : null}
                      {job.isNewFromWatch ? (
                        <span className="pill bg-[var(--accent-soft)] text-[var(--accent-ink)]">
                          New
                        </span>
                      ) : null}
                    </div>
                    <p className="break-words font-display text-lg font-medium leading-snug">{job.title}</p>
                    <p className="text-sm text-[var(--muted)]">
                      {companyName}
                      {job.appliedAt
                        ? ` · Applied ${formatDistanceToNow(new Date(job.appliedAt), {
                            addSuffix: true,
                          })}`
                        : ""}
                    </p>
                    {source ? <p className="text-xs text-[var(--faint)]">{source}</p> : null}
                  </div>
                  <div className="flex w-full min-w-0 flex-wrap items-center gap-2">
                    <div
                      className="flex items-center gap-1.5"
                      onMouseDown={(event) => event.stopPropagation()}
                      onClick={(event) => {
                        event.preventDefault();
                        event.stopPropagation();
                      }}
                    >
                      <label
                        htmlFor={`appeal-${job.id}`}
                        className="text-xs text-[var(--faint)]"
                        title={APPEAL_SCALE_LABEL}
                      >
                        Appeal
                      </label>
                      <AppealSelect
                        id={`appeal-${job.id}`}
                        value={job.appeal}
                        compact
                        onChange={(appeal) => void jobActions.current.handleSetAppeal(job.id, appeal)}
                      />
                    </div>
                    <div
                      className="flex items-center gap-1.5"
                      onMouseDown={(event) => event.stopPropagation()}
                      onClick={(event) => {
                        event.preventDefault();
                        event.stopPropagation();
                      }}
                    >
                      <label
                        htmlFor={`application-ease-${job.id}`}
                        className="text-xs text-[var(--faint)]"
                        title={APPLICATION_EASE_SCALE_LABEL}
                      >
                        Ease
                      </label>
                      <ApplicationEaseSelect
                        id={`application-ease-${job.id}`}
                        value={job.applicationEase}
                        compact
                        onChange={(applicationEase) =>
                          void jobActions.current.handleSetApplicationEase(job.id, applicationEase)
                        }
                      />
                    </div>
                    <div
                      className="flex items-center gap-1.5"
                      onMouseDown={(event) => event.stopPropagation()}
                      onClick={(event) => {
                        event.preventDefault();
                        event.stopPropagation();
                      }}
                    >
                      <label
                        htmlFor={`stability-${job.id}`}
                        className="text-xs text-[var(--faint)]"
                        title={COMPANY_STABILITY_SCALE_LABEL}
                      >
                        Company
                      </label>
                      <CompanyStabilitySelect
                        id={`stability-${job.id}`}
                        value={job.companyStability}
                        compact
                        onChange={(companyStability) =>
                          void jobActions.current.handleSetCompanyStability(job.id, companyStability)
                        }
                      />
                    </div>
                    <div
                      className="flex items-center gap-1.5"
                      onMouseDown={(event) => event.stopPropagation()}
                      onClick={(event) => {
                        event.preventDefault();
                        event.stopPropagation();
                      }}
                    >
                      <label
                        htmlFor={`employment-stability-${job.id}`}
                        className="text-xs text-[var(--faint)]"
                        title={EMPLOYMENT_STABILITY_SCALE_LABEL}
                      >
                        Employment
                      </label>
                      <EmploymentStabilitySelect
                        id={`employment-stability-${job.id}`}
                        value={job.employmentStability}
                        compact
                        onChange={(employmentStability) =>
                          void jobActions.current.handleSetEmploymentStability(job.id, employmentStability)
                        }
                      />
                    </div>
                    <button
                      type="button"
                      onClick={(e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        void jobActions.current.handleToggleArchive(job.id, job.status);
                      }}
                      className="rounded-lg p-1.5 text-[var(--muted)] hover:bg-[var(--surface-muted)] hover:text-[var(--accent)] transition-colors"
                      title={job.status === "archived" ? "Restore to active" : "Archive role"}
                    >
                      <ArchiveIcon size={16} />
                    </button>
                    <button
                      type="button"
                      onClick={(e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        jobActions.current.requestDeleteJob({ id: job.id, title: job.title, companyName });
                      }}
                      className="rounded-lg p-1.5 text-[var(--muted)] hover:bg-[var(--danger-soft)] hover:text-[var(--danger)] transition-colors"
                      title="Delete role"
                    >
                      <TrashIcon size={16} />
                    </button>
                    <FavoriteButton
                      isFavorite={job.isFavorite}
                      onToggle={() => jobActions.current.handleToggleFavorite(job.id)}
                      disabled={togglingFavId === job.id}
                    />
                    <p className="text-xs text-[var(--faint)] ml-1">
                      Updated{" "}
                      {formatDistanceToNow(new Date(job.updatedAt), { addSuffix: true })}
                    </p>
                  </div>
                </div>
              </Link>
              {isArchivedFilter ? (
                <input
                  type="checkbox"
                  checked={selected}
                  disabled={selectionDisabled}
                  onChange={() => jobActions.current.toggleJobSelection(job.id)}
                  aria-label={`Select ${job.title} at ${companyName}`}
                  className="archived-selection-checkbox absolute left-5 top-6 z-10 h-4 w-4 cursor-pointer accent-[var(--accent)] disabled:cursor-wait"
                />
              ) : null}
            </li>
          );
        })}
      </ul>
    )
  );
});
