import { formatDistanceToNow } from "date-fns";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link, useNavigate, useSearchParams } from "react-router-dom";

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
import {
  ArchiveIcon,
  BriefcaseIcon,
  ChatIcon,
  KanbanIcon,
  ListIcon,
  SendIcon,
  StarIcon,
  TrashIcon,
  TrophyIcon,
} from "@/components/icons";
import { CompaniesSidebar, type CompaniesLoadStatus } from "@/components/CompaniesSidebar";
import { JobsBoardView } from "@/components/JobsBoardView";
import { SidebarLink } from "@/components/SidebarLink";
import { StatusQuickChange } from "@/components/StatusQuickChange";
import { api } from "@/lib/api";
import {
  DEFAULT_APPLIED_SORT,
  DEFAULT_JOB_LIST_SORT,
  defaultJobListSortDirection,
  jobListSortFromUrl,
} from "@/lib/job-list-sort";
import {
  countActiveJobFilters,
  encodeMinEmploymentStabilityToUrl,
  encodeMinStabilityToUrl,
  encodeStatusesToUrl,
  filterDraftFromUrl,
  parseDateFilterFromUrl,
  parseMinEmploymentStabilityFromUrl,
  parseMinStabilityFromUrl,
  parseRemoteModeFromUrl,
  parseSalaryBound,
  parseStatusesFromUrl,
  validateDateRange,
  validateSalaryRange,
  type DateField,
  type MinStabilityDraft,
} from "@/lib/job-filters";
import {
  jobStatuses,
  type CompanyRow,
  type JobListPageCursor,
  type JobListSummary,
  type JobListSort,
  type JobListSortField,
  type JobListSortDirection,
  type JobSort,
  type JobStatus,
  type RemoteMode,
  type WeeklyActivity,
} from "@/lib/schema";
import { useRunMonitorActions } from "@/lib/RunMonitorContext";
import {
  jobSourceLabel,
  jobStatusPresentation,
  postingStateMatters,
  postingStatePresentation,
  toneClasses,
} from "@/lib/ui";

const SEARCH_DEBOUNCE_MS = 250;
const SUGGESTION_MIN_LENGTH = 3;
const MAX_SEARCH_SUGGESTIONS = 5;
const DEFAULT_JOB_SORT: JobSort = "newestPosting";
const JOB_SORTS: readonly JobSort[] = [
  "newestPosting",
  "oldest",
  "appealHighToLow",
  "appealLowToHigh",
  "companyAz",
];

type StatusMutation = {
  requestId: number;
  previousStatus: JobStatus;
  nextStatus: JobStatus;
  pending: boolean;
  error?: string;
};

export function JobsPage() {
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();
  const status = searchParams.get("status") ?? undefined;
  const companyId = searchParams.get("companyId") ?? undefined;
  const postingState = searchParams.get("postingState") ?? undefined;
  const search = searchParams.get("search") ?? undefined;
  const salaryMinParam = searchParams.get("salaryMin");
  const salaryMaxParam = searchParams.get("salaryMax");
  const salaryMin = parseSalaryBound(salaryMinParam);
  const salaryMax = parseSalaryBound(salaryMaxParam);
  const statusesParam = searchParams.get("statuses");
  const dateFieldParam = searchParams.get("dateField");
  const dateFromParam = searchParams.get("dateFrom");
  const dateToParam = searchParams.get("dateTo");
  const locationParam = searchParams.get("location");
  const remoteParam = searchParams.get("remote");
  const activeStatuses = useMemo(() => parseStatusesFromUrl(searchParams), [searchParams]);
  const activeDateFilter = useMemo(() => parseDateFilterFromUrl(searchParams), [searchParams]);
  const activeRemoteMode = useMemo(() => parseRemoteModeFromUrl(searchParams), [searchParams]);
  const activeLocation = (locationParam ?? "").trim();
  const activeMinStability = parseMinStabilityFromUrl(searchParams);
  const activeMinEmploymentStability = parseMinEmploymentStabilityFromUrl(searchParams);
  // A URL param was present but the parser dropped it as malformed / out-of-domain.
  const droppedFilterNotice = useMemo(() => {
    const statusesDropped = Boolean(statusesParam) && activeStatuses.length === 0;
    const dateFieldDropped = Boolean(dateFieldParam) && activeDateFilter.field === undefined;
    const dateFromDropped = Boolean(dateFromParam) && activeDateFilter.from === "";
    const dateToDropped = Boolean(dateToParam) && activeDateFilter.to === "";
    const remoteDropped = Boolean(remoteParam) && activeRemoteMode === "any" && remoteParam !== "any";
    return statusesDropped || dateFieldDropped || dateFromDropped || dateToDropped || remoteDropped;
  }, [
    statusesParam,
    activeStatuses,
    dateFieldParam,
    dateFromParam,
    dateToParam,
    activeDateFilter,
    remoteParam,
    activeRemoteMode,
  ]);
  const isFavoriteFilter = searchParams.get("favorites") === "true";
  const isArchivedFilter = searchParams.get("archived") === "true";
  const viewMode = (searchParams.get("view") as "list" | "board" | null) ?? (isFavoriteFilter ? "board" : "list");
  const requestedSort = searchParams.get("sort");
  const sort: JobSort = JOB_SORTS.includes(requestedSort as JobSort)
    ? requestedSort as JobSort
    : DEFAULT_JOB_SORT;
  const isAppliedTab = status === "applied";
  const sortSpec = useMemo(
    () => jobListSortFromUrl(searchParams, isAppliedTab, JOB_SORTS.includes(requestedSort as JobSort) ? sort : null),
    [searchParams, requestedSort, sort, isAppliedTab],
  );

  const [jobs, setJobs] = useState<JobListSummary[]>([]);
  const [nextCursor, setNextCursor] = useState<JobListPageCursor | null>(null);
  const [totalCount, setTotalCount] = useState<number | null>(null);
  const [loadingMore, setLoadingMore] = useState(false);
  const [counts, setCounts] = useState<Record<string, number>>({ all: 0, favorites: 0 });
  const [activity, setActivity] = useState<WeeklyActivity | null>(null);
  const [companyRows, setCompanyRows] = useState<CompanyRow[]>([]);
  const [companiesLoad, setCompaniesLoad] = useState<CompaniesLoadStatus>("loading");
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [filterDraft, setFilterDraft] = useState(() => filterDraftFromUrl(search ?? null, postingState ?? null, salaryMinParam, salaryMaxParam, searchParams));
  const [filterError, setFilterError] = useState<string | null>(null);
  const [droppedNoticeDismissed, setDroppedNoticeDismissed] = useState(false);
  const [liveSearch, setLiveSearch] = useState(search ?? "");
  const [appliedSearch, setAppliedSearch] = useState(search ?? "");
  const [searchMenuOpen, setSearchMenuOpen] = useState(false);
  const [filterPopoverOpen, setFilterPopoverOpen] = useState(false);
  const [activeSuggestionIndex, setActiveSuggestionIndex] = useState(-1);
  const [loadedRequestKey, setLoadedRequestKey] = useState("");
  const [togglingFavId, setTogglingFavId] = useState<string | null>(null);
  const [selectedJobIds, setSelectedJobIds] = useState<Set<string>>(() => new Set());
  const [matchingJobIds, setMatchingJobIds] = useState<string[] | null>(null);
  const [selectingAll, setSelectingAll] = useState(false);
  const [bulkAction, setBulkAction] = useState<"restore" | null>(null);
  const [deleteConfirmation, setDeleteConfirmation] = useState<{
    ids: string[];
    job?: { id: string; title: string; companyName: string };
    isBulk: boolean;
  } | null>(null);
  const [deleting, setDeleting] = useState(false);
  const [statusMutations, setStatusMutations] = useState<Record<string, StatusMutation>>({});
  const [statusAnnouncement, setStatusAnnouncement] = useState("");
  const filterButtonRef = useRef<HTMLButtonElement>(null);
  const filterPopoverRef = useRef<HTMLDivElement>(null);
  const salaryMinInputRef = useRef<HTMLInputElement>(null);
  const selectAllRef = useRef<HTMLInputElement>(null);
  const loadSequenceRef = useRef(0);
  const companiesLoadedRef = useRef(false);
  const selectAllSequenceRef = useRef(0);
  const appliedSearchRef = useRef(appliedSearch);
  appliedSearchRef.current = appliedSearch;
  const activeRequestKeyRef = useRef("");
  const statusRequestSequenceRef = useRef(0);
  const statusRequestByJobRef = useRef(new Map<string, number>());
  const statusOverridesRef = useRef(new Map<string, { requestId: number; status: JobStatus }>());
  const jobsQueueRef = useRef<{
    running: boolean;
    activeKey: string | null;
    activeSequence: number | null;
    pending: {
      key: string;
      sequence: number;
      pageKey: string;
      search: string;
      quiet: boolean;
      cursor: JobListPageCursor | null;
      sort: JobSort;
      sortSpec: JobListSort;
      filters: {
        status?: string;
        statuses?: string[];
        companyId?: string;
        postingState?: string;
        salaryMin?: number;
        salaryMax?: number;
        dateField?: DateField;
        dateFrom?: string;
        dateTo?: string;
        location?: string;
        remoteMode?: RemoteMode;
        isFavorite?: boolean;
        isArchived?: boolean;
        minCompanyStability?: number;
        minEmploymentStability?: number;
      };
    } | null;
  }>({ running: false, activeKey: null, activeSequence: null, pending: null });
  const lastPageFiltersKeyRef = useRef("");
  const { onRunSettled, reportRefreshFailed } = useRunMonitorActions();

  useEffect(() => {
    setFilterDraft(filterDraftFromUrl(search ?? null, postingState ?? null, salaryMinParam, salaryMaxParam, searchParams));
    setLiveSearch(search ?? "");
    setFilterError(null);
  }, [postingState, search, salaryMinParam, salaryMaxParam, searchParams]);

  // Re-show the malformed-filter notice whenever the dropped set changes.
  useEffect(() => {
    setDroppedNoticeDismissed(false);
  }, [statusesParam, dateFieldParam, dateFromParam, dateToParam, remoteParam]);

  useEffect(() => {
    if (!filterPopoverOpen) return;

    setSearchMenuOpen(false);
    salaryMinInputRef.current?.focus();

    function handlePointerDown(event: PointerEvent) {
      const target = event.target;
      if (!(target instanceof Node)) return;
      if (filterPopoverRef.current?.contains(target) || filterButtonRef.current?.contains(target)) return;
      setFilterPopoverOpen(false);
    }

    function handleKeyDown(event: KeyboardEvent) {
      if (event.key !== "Escape") return;
      event.preventDefault();
      setFilterPopoverOpen(false);
      filterButtonRef.current?.focus();
    }

    document.addEventListener("pointerdown", handlePointerDown);
    window.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("pointerdown", handlePointerDown);
      window.removeEventListener("keydown", handleKeyDown);
    };
  }, [filterPopoverOpen]);

  useEffect(() => {
    const timer = window.setTimeout(() => setAppliedSearch(liveSearch.trim()), SEARCH_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [liveSearch]);

  const filtersKey = JSON.stringify({
      status,
      statuses: activeStatuses,
      companyId,
      postingState,
      salaryMin,
      salaryMax,
      dateField: activeDateFilter.field,
      dateFrom: activeDateFilter.from,
      dateTo: activeDateFilter.to,
      location: activeLocation,
      remoteMode: activeRemoteMode,
      isFavorite: isFavoriteFilter,
      isArchived: isArchivedFilter,
      minCompanyStability: activeMinStability,
      minEmploymentStability: activeMinEmploymentStability,
      sort,
      sortSpec,
  });
  const selectionScopeKey = JSON.stringify({
    isArchived: isArchivedFilter,
    filtersKey,
    liveSearch: liveSearch.trim(),
    appliedSearch,
  });
  const requestKeyFor = (searchText: string) => JSON.stringify({
    filtersKey,
    minCompanyStability: activeMinStability,
    minEmploymentStability: activeMinEmploymentStability,
    search: searchText,
    sort,
    sortSpec,
  });
  activeRequestKeyRef.current = requestKeyFor(appliedSearch);
  const selectionReady = isArchivedFilter && loadedRequestKey === activeRequestKeyRef.current;
  const selectedCount = selectedJobIds.size;
  const allMatchingSelected = Boolean(
    matchingJobIds?.length && matchingJobIds.every((id) => selectedJobIds.has(id)),
  );
  const someVisibleSelected = selectedCount > 0 && !allMatchingSelected;

  const loadJobs = useCallback((searchText: string, quiet = true, force = false, cursor: JobListPageCursor | null = null) => {
    const queue = jobsQueueRef.current;
    const key = requestKeyFor(searchText);
    const pageKey = `${key}|${cursor ? JSON.stringify(cursor) : "first"}`;
    if (!force && queue.activeKey === pageKey) {
      queue.pending = null;
      if (queue.activeSequence !== null) loadSequenceRef.current = queue.activeSequence;
      if (cursor) setLoadingMore(false);
      return;
    }
    if (!force && queue.pending?.pageKey === pageKey) {
      if (cursor) setLoadingMore(false);
      return;
    }
    if (!cursor) {
      setNextCursor(null);
      setLoadingMore(false);
    }
    const sequence = ++loadSequenceRef.current;
    queue.pending = {
      key,
      pageKey,
      sequence,
      search: searchText,
      quiet,
      cursor,
      sort,
      sortSpec,
      filters: {
        status,
        statuses: activeStatuses.length > 0 ? activeStatuses : undefined,
        companyId,
        postingState,
        salaryMin,
        salaryMax,
        dateField: activeDateFilter.field,
        dateFrom: activeDateFilter.field ? (activeDateFilter.from || undefined) : undefined,
        dateTo: activeDateFilter.field ? (activeDateFilter.to || undefined) : undefined,
        location: activeLocation || undefined,
        remoteMode: activeRemoteMode !== "any" ? activeRemoteMode : undefined,
        isFavorite: isFavoriteFilter ? true : undefined,
        isArchived: isArchivedFilter
          ? true
          : !status && activeStatuses.length === 0 && !isFavoriteFilter
            ? false
            : undefined,
        minCompanyStability: activeMinStability,
        minEmploymentStability: activeMinEmploymentStability,
      },
    };
    if (!quiet && !queue.running) setLoading(true);
    setError(null);
    if (queue.running) return;

    queue.running = true;
    const drain = async () => {
      try {
        while (queue.pending) {
          const request = queue.pending;
          queue.pending = null;
          queue.activeKey = request.pageKey;
          queue.activeSequence = request.sequence;
          try {
            const result = await api.listJobsPage(
              { ...request.filters, search: request.search || undefined },
              request.cursor,
              request.sort,
              request.sortSpec,
            );
            if (request.sequence === loadSequenceRef.current && request.key === activeRequestKeyRef.current) {
              setJobs((previous) => {
                const mergedJobs = result.jobs.map((item) => {
                  const override = statusOverridesRef.current.get(item.job.id);
                  if (!override) return item;
                  if (item.job.status === override.status) {
                    statusOverridesRef.current.delete(item.job.id);
                    return item;
                  }
                  return { ...item, job: { ...item.job, status: override.status } };
                });
                if (!request.cursor) return mergedJobs;
                const seen = new Set(previous.map((item) => item.job.id));
                return [...previous, ...mergedJobs.filter((item) => !seen.has(item.job.id))];
              });
              setNextCursor(result.nextCursor);
              if (!request.cursor) setTotalCount(result.totalCount);
              setLoadedRequestKey(request.key);
            }
          } catch (err) {
            if (request.sequence === loadSequenceRef.current && request.key === activeRequestKeyRef.current) {
              const message = err instanceof Error ? err.message : "Failed to load jobs";
              setError(message);
              if (request.quiet) reportRefreshFailed(message);
            }
          } finally {
            queue.activeKey = null;
            queue.activeSequence = null;
            if (request.cursor) setLoadingMore(false);
          }
        }
      } finally {
        queue.running = false;
        if (!queue.pending) setLoading(false);
      }
    };
    void drain();
  }, [status, activeStatuses, companyId, postingState, salaryMin, salaryMax, activeDateFilter, activeLocation, activeRemoteMode, isFavoriteFilter, isArchivedFilter, activeMinStability, activeMinEmploymentStability, sort, sortSpec, filtersKey, reportRefreshFailed]);

  const loadMore = useCallback(() => {
    if (!nextCursor || loadingMore || loading) return;
    setLoadingMore(true);
    loadJobs(appliedSearch, true, false, nextCursor);
  }, [nextCursor, loadingMore, loading, loadJobs, appliedSearch]);

  const load = useCallback(async (opts?: { quiet?: boolean }) => {
    const searchText = appliedSearchRef.current;
    loadJobs(searchText, opts?.quiet ?? false, true);
    // Settle independently so a companies failure is reported in the sidebar
    // and a dashboard failure keeps its existing error/refresh-failed handling.
    const [dashboardResult, companiesResult] = await Promise.allSettled([
      api.getJobsDashboard(),
      api.listCompanies(),
    ]);
    if (companiesResult.status === "fulfilled") {
      setCompanyRows(companiesResult.value.companies);
      setCompaniesLoad("ready");
      companiesLoadedRef.current = true;
    } else if (!companiesLoadedRef.current) {
      // Only the first load shows the error state. A failed reload after a
      // successful one keeps the previous rows so sort and filters stay put.
      setCompanyRows([]);
      setCompaniesLoad("error");
    }
    if (dashboardResult.status === "fulfilled") {
      setCounts(dashboardResult.value.counts);
      setActivity(dashboardResult.value.weeklyActivity);
    } else {
      const err: unknown = dashboardResult.reason;
      const message = err instanceof Error ? err.message : "Failed to load jobs";
      setError(message);
      if (opts?.quiet) reportRefreshFailed(message);
    }
  }, [loadJobs, reportRefreshFailed]);

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(() => {
    if (lastPageFiltersKeyRef.current !== filtersKey) {
      lastPageFiltersKeyRef.current = filtersKey;
      return;
    }
    loadJobs(appliedSearch, true);
  }, [appliedSearch, loadJobs, filtersKey]);

  useEffect(() => {
    selectAllSequenceRef.current += 1;
    setSelectedJobIds(new Set());
    setMatchingJobIds(null);
    setSelectingAll(false);
  }, [selectionScopeKey]);

  useEffect(() => {
    if (selectAllRef.current) {
      selectAllRef.current.indeterminate = someVisibleSelected;
    }
  }, [someVisibleSelected]);

  useEffect(() => setActiveSuggestionIndex(-1), [appliedSearch, filtersKey]);

  useEffect(() => onRunSettled(() => { void load({ quiet: true }); }), [load, onRunSettled]);

  async function handleToggleFavorite(jobId: string) {
    setTogglingFavId(jobId);
    // Optimistic UI update
    setJobs((prev) =>
      prev.map((item) =>
        item.job.id === jobId
          ? { ...item, job: { ...item.job, isFavorite: !item.job.isFavorite } }
          : item,
      ),
    );
    try {
      const res = await api.toggleFavorite(jobId);
      setJobs((prev) =>
        prev.map((item) => item.job.id === jobId
          ? {
              ...item,
              job: {
                ...item.job,
                isFavorite: res.item.job.isFavorite,
                updatedAt: res.item.job.updatedAt,
              },
            }
          : item),
      );
      setCounts((prev) => ({
        ...prev,
        favorites: Math.max(0, (prev.favorites ?? 0) + (res.item.job.isFavorite ? 1 : -1)),
      }));
    } catch (err) {
      // Revert on error
      await load({ quiet: true });
      setError(err instanceof Error ? err.message : "Failed to update favorite");
    } finally {
      setTogglingFavId(null);
    }
  }

  async function handleSetAppeal(jobId: string, appeal: number | null) {
    const previous = jobs.find((item) => item.job.id === jobId)?.job.appeal ?? null;
    setJobs((prev) =>
      prev.map((item) =>
        item.job.id === jobId ? { ...item, job: { ...item.job, appeal } } : item,
      ),
    );
    try {
      const res = await api.updateJob(jobId, { appeal });
      setJobs((prev) =>
        prev.map((item) =>
          item.job.id === jobId
            ? { ...item, job: { ...item.job, appeal: res.detail.job.appeal, updatedAt: res.detail.job.updatedAt } }
            : item,
        ),
      );
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to update appeal score");
      setJobs((prev) =>
        prev.map((item) =>
          item.job.id === jobId ? { ...item, job: { ...item.job, appeal: previous } } : item,
        ),
      );
    }
  }

  async function handleSetApplicationEase(jobId: string, applicationEase: number | null) {
    const previous = jobs.find((item) => item.job.id === jobId)?.job.applicationEase ?? null;
    setJobs((prev) =>
      prev.map((item) =>
        item.job.id === jobId ? { ...item, job: { ...item.job, applicationEase } } : item,
      ),
    );
    try {
      const res = await api.updateJob(jobId, { applicationEase });
      setJobs((prev) =>
        prev.map((item) =>
          item.job.id === jobId
            ? {
                ...item,
                job: {
                  ...item.job,
                  applicationEase: res.detail.job.applicationEase,
                  updatedAt: res.detail.job.updatedAt,
                },
              }
            : item,
        ),
      );
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to update application ease");
      setJobs((prev) =>
        prev.map((item) =>
          item.job.id === jobId
            ? { ...item, job: { ...item.job, applicationEase: previous } }
            : item,
        ),
      );
    }
  }

  async function handleSetCompanyScore(
    jobId: string,
    companyStability: number | null,
    employmentStability: number | null,
    field: "companyStability" | "employmentStability",
  ) {
    const edited = jobs.find((item) => item.job.id === jobId);
    if (!edited) return;
    const previousByJob = new Map(
      jobs
        .filter((item) => item.companyName === edited.companyName)
        .map((item) => [item.job.id, item.job[field]] as const),
    );
    setJobs((prev) =>
      prev.map((item) =>
        item.companyName === edited.companyName
          ? { ...item, job: { ...item.job, [field]: field === "companyStability" ? companyStability : employmentStability } }
          : item,
      ),
    );
    const updates = field === "companyStability"
      ? { companyStability }
      : { employmentStability };
    try {
      const res = await api.updateJob(jobId, updates);
      const returnedValue = res.detail.job[field];
      setJobs((prev) =>
        prev.map((item) =>
          item.companyName === edited.companyName
            ? { ...item, job: { ...item.job, [field]: returnedValue } }
            : item,
        ),
      );
    } catch (err) {
      setError(
        err instanceof Error && err.message
          ? err.message
          : field === "companyStability"
            ? "Failed to update company stability"
            : "Failed to update employment stability",
      );
      setJobs((prev) =>
        prev.map((item) => {
          const previous = previousByJob.get(item.job.id);
          return previousByJob.has(item.job.id)
            ? { ...item, job: { ...item.job, [field]: previous } }
            : item;
        }),
      );
      return;
    }
    // Refresh only the sidebar. Keep loaded rows and their positions unchanged.
    try {
      const companies = await api.listCompanies();
      setCompanyRows(companies.companies);
    } catch {
      // A saved score remains visible even when the sidebar refetch fails.
    }
  }

  async function handleSetCompanyStability(jobId: string, companyStability: number | null) {
    const edited = jobs.find((item) => item.job.id === jobId);
    await handleSetCompanyScore(jobId, companyStability, edited?.job.employmentStability ?? null, "companyStability");
  }

  async function handleSetEmploymentStability(jobId: string, employmentStability: number | null) {
    const edited = jobs.find((item) => item.job.id === jobId);
    await handleSetCompanyScore(jobId, edited?.job.companyStability ?? null, employmentStability, "employmentStability");
  }

  async function handleUpdateStatus(jobId: string, nextStatus: JobStatus) {
    const currentItem = jobs.find((item) => item.job.id === jobId);
    const currentMutation = statusMutations[jobId];
    if (!currentItem || currentItem.job.status === nextStatus || currentMutation?.pending) return;
    const previousStatus = currentItem.job.status;
    const requestId = ++statusRequestSequenceRef.current;
    statusRequestByJobRef.current.set(jobId, requestId);
    statusOverridesRef.current.set(jobId, { requestId, status: nextStatus });
    setStatusMutations((current) => ({
      ...current,
      [jobId]: { requestId, previousStatus, nextStatus, pending: true },
    }));
    setJobs((prev) =>
      prev.map((item) =>
        item.job.id === jobId ? { ...item, job: { ...item.job, status: nextStatus } } : item,
      ),
    );
    try {
      const res = await api.updateJob(jobId, { status: nextStatus });
      if (statusRequestByJobRef.current.get(jobId) !== requestId) return;
      setJobs((prev) =>
        prev.map((item) =>
          item.job.id === jobId
            ? {
                ...item,
                job: {
                  ...item.job,
                  status: res.detail.job.status,
                  appliedAt: res.detail.job.appliedAt,
                  updatedAt: res.detail.job.updatedAt,
                },
              }
            : item,
        ),
      );
      statusOverridesRef.current.set(jobId, { requestId, status: res.detail.job.status });
      setStatusMutations((current) => {
        const next = { ...current };
        delete next[jobId];
        return next;
      });
      statusRequestByJobRef.current.delete(jobId);
      setStatusAnnouncement(`Moved ${currentItem.job.title} to ${jobStatusPresentation(res.detail.job.status).label}.`);
      await load({ quiet: true });
    } catch (err) {
      if (statusRequestByJobRef.current.get(jobId) !== requestId) return;
      const message = err instanceof Error ? err.message : "Failed to update job status";
      statusOverridesRef.current.delete(jobId);
      setJobs((prev) =>
        prev.map((item) =>
          item.job.id === jobId ? { ...item, job: { ...item.job, status: previousStatus } } : item,
        ),
      );
      setStatusMutations((current) => ({
        ...current,
        [jobId]: { requestId, previousStatus, nextStatus, pending: false, error: message },
      }));
      setStatusAnnouncement(`Could not move ${currentItem.job.title}.`);
    }
  }

  function retryStatus(jobId: string) {
    const mutation = statusMutations[jobId];
    if (mutation && !mutation.pending) void handleUpdateStatus(jobId, mutation.nextStatus);
  }

  async function handleToggleArchive(jobId: string, currentStatus: JobStatus) {
    try {
      if (currentStatus === "archived") {
        await api.unarchiveJob(jobId);
      } else {
        await api.archiveJob(jobId);
      }
      await load({ quiet: true });
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to update archive status");
    }
  }

  function toggleJobSelection(jobId: string) {
    if (!selectionReady || bulkAction || deleting) return;
    setSelectedJobIds((current) => {
      const next = new Set(current);
      if (next.has(jobId)) next.delete(jobId);
      else next.add(jobId);
      return next;
    });
  }

  function toggleAllVisibleJobs() {
    if (!selectionReady || selectingAll || bulkAction || deleting) return;
    const requestSequence = ++selectAllSequenceRef.current;
    setSelectingAll(true);
    const filters = {
      status,
      statuses: activeStatuses.length > 0 ? activeStatuses : undefined,
      companyId,
      postingState,
      salaryMin,
      salaryMax,
      dateField: activeDateFilter.field,
      dateFrom: activeDateFilter.field ? (activeDateFilter.from || undefined) : undefined,
      dateTo: activeDateFilter.field ? (activeDateFilter.to || undefined) : undefined,
      location: activeLocation || undefined,
      remoteMode: activeRemoteMode !== "any" ? activeRemoteMode : undefined,
      search: appliedSearch || undefined,
      isFavorite: isFavoriteFilter ? true : undefined,
      isArchived: true,
      minCompanyStability: activeMinStability,
      minEmploymentStability: activeMinEmploymentStability,
    };
    void api.listJobIds(filters).then(({ ids }) => {
      if (requestSequence !== selectAllSequenceRef.current) return;
      setMatchingJobIds(ids);
      setSelectedJobIds((current) => {
        if (ids.length > 0 && ids.every((id) => current.has(id))) return new Set();
        return new Set(ids);
      });
    }).catch((err) => {
      if (requestSequence !== selectAllSequenceRef.current) return;
      setError(err instanceof Error ? err.message : "Failed to select matching postings");
    }).finally(() => {
      if (requestSequence === selectAllSequenceRef.current) setSelectingAll(false);
    });
  }

  function clearJobSelection() {
    setSelectedJobIds(new Set());
  }

  async function restoreSelectedJobs() {
    const ids = [...selectedJobIds];
    if (ids.length === 0 || !selectionReady || bulkAction || deleting) return;
    setBulkAction("restore");
    setError(null);
    try {
      await api.unarchiveJobs(ids);
      const restoredIds = new Set(ids);
      setJobs((previous) => previous.filter((item) => !restoredIds.has(item.job.id)));
      setSelectedJobIds(new Set());
      await load({ quiet: true });
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to restore selected postings");
    } finally {
      setBulkAction(null);
    }
  }

  function requestDeleteJob(job: { id: string; title: string; companyName: string }) {
    setDeleteConfirmation({ ids: [job.id], job, isBulk: false });
  }

  function requestDeleteSelectedJobs() {
    const ids = [...selectedJobIds];
    if (ids.length === 0 || !selectionReady || bulkAction || deleting) return;
    setDeleteConfirmation({ ids, isBulk: true });
  }

  async function confirmDeleteJob() {
    const confirmation = deleteConfirmation;
    if (!confirmation || deleting) return;
    setDeleting(true);
    setError(null);
    try {
      if (confirmation.isBulk) {
        await api.deleteJobs(confirmation.ids);
      } else {
        await api.deleteJob(confirmation.ids[0]);
      }
      const deletedIds = new Set(confirmation.ids);
      setJobs((prev) => prev.filter((item) => !deletedIds.has(item.job.id)));
      setDeleteConfirmation(null);
      if (confirmation.isBulk) setSelectedJobIds(new Set());
      await load({ quiet: true });
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to delete selected postings");
    } finally {
      setDeleting(false);
    }
  }

  useEffect(() => {
    if (!deleteConfirmation) return;
    function handleKeyDown(e: KeyboardEvent) {
      if (e.key === "Escape" && !deleting) {
        setDeleteConfirmation(null);
      }
    }
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [deleteConfirmation, deleting]);

  function clearAllFilters() {
    setLiveSearch("");
    setAppliedSearch("");
    setFilterDraft(filterDraftFromUrl(null, null, null, null, new URLSearchParams()));
    setFilterError(null);
    setSearchMenuOpen(false);
    setFilterPopoverOpen(false);
  }

  function setView(nextView: "list" | "board") {
    const next = new URLSearchParams(searchParams);
    next.set("view", nextView);
    setSearchParams(next);
  }

  function setSortField(field: JobListSortField) {
    const next = new URLSearchParams(searchParams);
    writeSortToParams(next, { field, direction: defaultJobListSortDirection(field) }, isAppliedTab);
    setSearchParams(next);
  }

  function setSortDirection(direction: JobListSortDirection) {
    const next = new URLSearchParams(searchParams);
    writeSortToParams(next, { ...sortSpec, direction }, isAppliedTab);
    setSearchParams(next);
  }

  function writeSortToParams(params: URLSearchParams, spec: JobListSort, appliedTab: boolean) {
    params.delete("sort");
    params.delete("appliedSort");
    params.delete("appliedOrder");
    const defaultSpec = appliedTab ? DEFAULT_APPLIED_SORT : DEFAULT_JOB_LIST_SORT;
    if (spec.field === defaultSpec.field && spec.direction === defaultSpec.direction) {
      params.delete("sortBy");
      params.delete("sortOrder");
    } else {
      params.set("sortBy", spec.field);
      params.set("sortOrder", spec.direction);
    }
  }

  function withCurrentSort(to: string) {
    const [pathname, query = ""] = to.split("?", 2);
    const next = new URLSearchParams(query);
    const targetAppliedTab = next.get("status") === "applied";
    const targetSpec = targetAppliedTab
      && requestedSort === "oldest"
      && !searchParams.has("sortBy")
      && !searchParams.has("appliedSort")
      ? { field: "appliedAt", direction: "ascending" } as JobListSort
      : !targetAppliedTab && sortSpec.field === "appliedAt"
        ? DEFAULT_JOB_LIST_SORT
        : sortSpec;
    writeSortToParams(next, targetSpec, targetAppliedTab);
    const serialized = next.toString();
    return serialized ? `${pathname}?${serialized}` : pathname;
  }

  const activeStatus = jobStatuses.find((value) => value === status);
  const heading = isFavoriteFilter
    ? "Favorites Board"
    : isArchivedFilter
      ? "Archived Postings"
      : activeStatus
        ? jobStatusPresentation(activeStatus).label
        : "All active jobs";
  const subtitle = isFavoriteFilter
    ? jobs.length === 0
      ? "No starred roles yet."
      : nextCursor
        ? `Showing 100+ priority roles on your favorite board.`
        : `${jobs.length} ${jobs.length === 1 ? "priority role" : "priority roles"} on your favorite board.`
    : isArchivedFilter
      ? jobs.length === 0
        ? "No archived roles."
        : nextCursor
          ? "Showing 100+ archived roles saved for reference."
          : `${jobs.length} ${jobs.length === 1 ? "archived role" : "archived roles"} saved for reference.`
      : jobs.length === 0
        ? "Nothing here yet."
        : nextCursor
          ? "Showing 100+ roles on your radar."
          : `${jobs.length} ${jobs.length === 1 ? "role" : "roles"} on your radar.`;

  const hasNewDimensionFilters = Boolean(
    activeStatuses.length > 0
    || (activeDateFilter.field && (activeDateFilter.from || activeDateFilter.to))
    || activeLocation
    || activeRemoteMode !== "any"
    || activeMinStability !== undefined
    || activeMinEmploymentStability !== undefined,
  );
  const isFiltered = Boolean(status || companyId || postingState || liveSearch.trim() || salaryMinParam || salaryMaxParam || isFavoriteFilter || isArchivedFilter || hasNewDimensionFilters);
  const hasDraftFilters = Boolean(
    filterDraft.search.trim()
    || filterDraft.postingState
    || filterDraft.salaryMin.trim()
    || filterDraft.salaryMax.trim()
    || filterDraft.statuses.length > 0
    || (filterDraft.dateField && (filterDraft.dateFrom.trim() || filterDraft.dateTo.trim()))
    || filterDraft.location.trim()
    || filterDraft.remoteMode !== "any"
    || filterDraft.minStability !== ""
    || filterDraft.minEmploymentStability !== ""
    || status
    || companyId
    || isFavoriteFilter
    || isArchivedFilter,
  );
  const activeFilterCount = countActiveJobFilters({
    salaryMin,
    salaryMax,
    postingState,
    statuses: activeStatuses,
    dateField: activeDateFilter.field ?? "",
    dateFrom: activeDateFilter.from,
    dateTo: activeDateFilter.to,
    location: activeLocation,
    remoteMode: activeRemoteMode,
    minStability: activeMinStability,
    minEmploymentStability: activeMinEmploymentStability,
  });

  function handleFilterSubmit(event: React.FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const next = new URLSearchParams();
    const nextSearch = filterDraft.search.trim();
    const nextPosting = filterDraft.postingState;
    const nextSalaryMin = filterDraft.salaryMin.trim();
    const nextSalaryMax = filterDraft.salaryMax.trim();
    const nextDateFrom = filterDraft.dateFrom.trim();
    const nextDateTo = filterDraft.dateTo.trim();
    // Validate the date range first; on failure retain the applied Filter_State
    // (do not call setSearchParams), per Req 2.7 / 2.8.
    const dateError = validateDateRange(nextDateFrom, nextDateTo);
    if (dateError) {
      setFilterError(dateError);
      return;
    }
    const salaryError = validateSalaryRange(nextSalaryMin, nextSalaryMax);
    if (salaryError) {
      setFilterError(salaryError);
      return;
    }
    setFilterError(null);
    if (isFavoriteFilter) next.set("favorites", "true");
    if (isArchivedFilter) next.set("archived", "true");
    if (status) next.set("status", status);
    if (companyId) next.set("companyId", companyId);
    if (nextSearch) next.set("search", nextSearch);
    if (nextPosting) next.set("postingState", nextPosting);
    if (nextSalaryMin) next.set("salaryMin", nextSalaryMin);
    if (nextSalaryMax) next.set("salaryMax", nextSalaryMax);
    encodeStatusesToUrl(next, filterDraft.statuses);
    if (filterDraft.dateField && (nextDateFrom || nextDateTo)) {
      next.set("dateField", filterDraft.dateField);
      if (nextDateFrom) next.set("dateFrom", nextDateFrom);
      if (nextDateTo) next.set("dateTo", nextDateTo);
    }
    const nextLocation = filterDraft.location.trim();
    if (nextLocation) next.set("location", nextLocation);
    if (filterDraft.remoteMode !== "any") next.set("remote", filterDraft.remoteMode);
    encodeMinStabilityToUrl(next, filterDraft.minStability === "" ? undefined : Number(filterDraft.minStability));
    encodeMinEmploymentStabilityToUrl(next, filterDraft.minEmploymentStability === "" ? undefined : Number(filterDraft.minEmploymentStability));
    if (viewMode) next.set("view", viewMode);
    writeSortToParams(next, sortSpec, isAppliedTab);
    setSearchParams(next);
    if (filterPopoverOpen) {
      setFilterPopoverOpen(false);
      filterButtonRef.current?.focus();
    }
  }

  const activeJobsCount = Math.max(0, (counts.all ?? 0) - (counts.archivedTotal ?? 0));
  const normalizedLiveSearch = liveSearch.trim();
  const suggestionsReady = normalizedLiveSearch.length >= SUGGESTION_MIN_LENGTH
    && normalizedLiveSearch === appliedSearch
    && loadedRequestKey === activeRequestKeyRef.current;
  const suggestionMenuExpanded = searchMenuOpen && suggestionsReady;
  const suggestions = suggestionsReady ? jobs.slice(0, MAX_SEARCH_SUGGESTIONS) : [];

  return (
    <>
      <div className="grid gap-8 lg:grid-cols-[240px_1fr]">
        <aside className="space-y-6">
          <section className="card p-5">
            <h2 className="mb-4 text-sm font-semibold text-[var(--muted)]">Pipeline</h2>
            <div className="space-y-1">
              <SidebarLink
                to={withCurrentSort("/")}
                active={!status && !isFavoriteFilter && !isArchivedFilter}
                label="All active"
                count={activeJobsCount}
              />
              <SidebarLink
                to={withCurrentSort("/?favorites=true")}
                active={isFavoriteFilter}
                label="Favorites"
                Icon={StarIcon}
                count={counts.favorites ?? 0}
              />
              {(["wishlist", "applied", "interviewing", "offer"] as const).map((key) => (
                <SidebarLink
                  key={key}
                  to={withCurrentSort(`/?status=${key}`)}
                  active={status === key && !isFavoriteFilter && !isArchivedFilter}
                  label={jobStatusPresentation(key).label}
                  count={counts[key] ?? 0}
                />
              ))}
              <SidebarLink
                to={withCurrentSort("/?archived=true")}
                active={isArchivedFilter}
                label="Archived"
                Icon={ArchiveIcon}
                count={counts.archivedTotal ?? (counts.archived ?? 0)}
              />
            </div>
          </section>

          <section className="card p-5">
            <div className="mb-4 flex items-center justify-between">
              <h2 className="text-sm font-semibold text-[var(--muted)]">Companies</h2>
              <Link to="/companies" className="text-xs font-medium text-[var(--accent)]">
                Manage
              </Link>
            </div>
            <CompaniesSidebar
              rows={companyRows}
              load={companiesLoad}
              activeCompanyId={companyId}
              hrefForCompany={(id) => withCurrentSort(`/?companyId=${id}`)}
            />
          </section>
        </aside>

        <section className="space-y-5">
          <div className="flex flex-col gap-4 md:flex-row md:flex-wrap md:items-end md:justify-between">
            <div className="max-w-full md:shrink-0">
              <div className="flex items-center gap-2.5">
                {isFavoriteFilter ? (
                  <span className="flex h-8 w-8 items-center justify-center rounded-xl bg-amber-100 text-amber-600 dark:bg-amber-950/40 dark:text-amber-400">
                    <StarIcon size={18} filled />
                  </span>
                ) : isArchivedFilter ? (
                  <span className="flex h-8 w-8 items-center justify-center rounded-xl bg-[var(--surface-muted)] text-[var(--muted)]">
                    <ArchiveIcon size={18} />
                  </span>
                ) : null}
                <h1 className="font-display text-3xl font-semibold tracking-tight">{heading}</h1>
              </div>
              <p className="mt-1 text-sm text-[var(--muted)]">
                {subtitle}
              </p>
              <p className="mt-1 text-xs text-[var(--faint)]">
                Company stability and employment stability apply to all jobs at that company.
              </p>
            </div>
            <div className="flex flex-wrap items-center gap-2 self-start md:self-auto">
              <label htmlFor="jobs-sort-field" className="jobs-sort-control">
                <span className="jobs-sort-label">Sort by</span>
                <select
                  id="jobs-sort-field"
                  aria-label="Sort by"
                  value={sortSpec.field}
                  onChange={(event) => setSortField(event.target.value as JobListSortField)}
                  className="jobs-sort-select"
                  aria-describedby={sortSpec.field === "postingDate" ? "jobs-posting-date-sort-hint" : undefined}
                >
                  {isAppliedTab ? <option value="appliedAt">Date applied</option> : null}
                  <option value="postingDate">Date added</option>
                  <option value="appeal">Appeal</option>
                  <option value="applicationEase">Ease</option>
                  <option value="companyStability">Company stability</option>
                  <option value="employmentStability">Employment stability</option>
                  <option value="companyName">Company name</option>
                </select>
              </label>
              <label htmlFor="jobs-sort-order" className="jobs-sort-control jobs-sort-control--compact">
                <span className="jobs-sort-label">Order</span>
                <select
                  id="jobs-sort-order"
                  aria-label="Sort order"
                  value={sortSpec.direction}
                  onChange={(event) => setSortDirection(event.target.value as JobListSortDirection)}
                  className="jobs-sort-select"
                >
                  <option value="ascending">Ascending order</option>
                  <option value="descending">Descending order</option>
                </select>
              </label>
              {sortSpec.field === "postingDate" ? (
                <span id="jobs-posting-date-sort-hint" className="jobs-sort-hint">
                  Based on when the job was added to the tracker.
                </span>
              ) : null}
              {/* View Switcher: List vs Board */}
              <div className="inline-flex rounded-xl border border-[var(--border)] bg-[var(--surface)] p-1 shadow-[var(--shadow-sm)]">
                <button
                  type="button"
                  onClick={() => setView("list")}
                  className={`inline-flex items-center gap-1.5 rounded-lg px-2.5 py-1 text-xs font-medium transition-colors ${
                    viewMode === "list"
                      ? "bg-[var(--accent-soft)] text-[var(--accent-ink)]"
                      : "text-[var(--muted)] hover:text-[var(--foreground)]"
                  }`}
                  title="List view"
                >
                  <ListIcon size={14} />
                  List
                </button>
                <button
                  type="button"
                  onClick={() => setView("board")}
                  className={`inline-flex items-center gap-1.5 rounded-lg px-2.5 py-1 text-xs font-medium transition-colors ${
                    viewMode === "board"
                      ? "bg-[var(--accent-soft)] text-[var(--accent-ink)]"
                      : "text-[var(--muted)] hover:text-[var(--foreground)]"
                  }`}
                  title="Board view"
                >
                  <KanbanIcon size={14} />
                  Board
                </button>
              </div>

              <Link to="/jobs/new" className="btn btn-primary">
                + Add job
              </Link>
            </div>
          </div>

          <div className="flex items-center">
            <form noValidate onSubmit={handleFilterSubmit} className="flex w-full flex-wrap items-center gap-2">
              <div
                className="relative min-w-0 w-full max-w-sm flex-1"
                onBlur={(event) => {
                  if (!event.currentTarget.contains(event.relatedTarget as Node | null)) {
                    setSearchMenuOpen(false);
                  }
                }}
              >
                <input
                  type="search"
                  name="search"
                  value={filterDraft.search}
                  onChange={(event) => {
                    const value = event.target.value;
                    setFilterDraft((current) => ({ ...current, search: value }));
                    setLiveSearch(value);
                    setActiveSuggestionIndex(-1);
                    setSearchMenuOpen(true);
                  }}
                  onFocus={() => {
                    setFilterPopoverOpen(false);
                    setSearchMenuOpen(true);
                  }}
                  onKeyDown={(event) => {
                    if (event.key === "Escape") {
                      event.preventDefault();
                      setSearchMenuOpen(false);
                      setActiveSuggestionIndex(-1);
                    } else if (suggestions.length > 0 && event.key === "ArrowDown") {
                      event.preventDefault();
                      setSearchMenuOpen(true);
                      setActiveSuggestionIndex((current) => (current + 1) % suggestions.length);
                    } else if (suggestions.length > 0 && event.key === "ArrowUp") {
                      event.preventDefault();
                      setSearchMenuOpen(true);
                      setActiveSuggestionIndex((current) => current <= 0 ? suggestions.length - 1 : current - 1);
                    } else if (event.key === "Enter" && searchMenuOpen && suggestionsReady) {
                      event.preventDefault();
                      const selected = suggestions[Math.max(activeSuggestionIndex, 0)];
                      if (selected) navigate(`/jobs/${selected.job.id}`);
                    }
                  }}
                  placeholder="Search title, company, or posting URL…"
                  aria-label="Search jobs"
                  aria-autocomplete="list"
                  aria-expanded={suggestionMenuExpanded}
                  aria-controls="job-search-suggestions"
                  aria-activedescendant={suggestionMenuExpanded && activeSuggestionIndex >= 0 ? `job-search-option-${activeSuggestionIndex}` : undefined}
                  className="field jobs-search-field w-full"
                />
                <svg
                  aria-hidden="true"
                  className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-[var(--muted)]"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="1.8"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                >
                  <circle cx="10.8" cy="10.8" r="6.3" />
                  <path d="m16 16 4.2 4.2" />
                </svg>
                {suggestionMenuExpanded ? (
                  <div className="absolute left-0 right-0 top-full z-30 mt-1 overflow-hidden rounded-xl border border-[var(--border)] bg-[var(--surface)] shadow-[var(--shadow-md)]">
                    <ul id="job-search-suggestions" role="listbox" aria-label="Matching jobs" className="max-h-80 overflow-y-auto py-1">
                      {suggestions.map((item, index) => (
                        <li key={item.job.id}>
                          <button
                            id={`job-search-option-${index}`}
                            type="button"
                            role="option"
                            aria-selected={index === activeSuggestionIndex}
                            className={`block w-full px-3 py-2 text-left ${index === activeSuggestionIndex ? "bg-[var(--accent-soft)]" : "hover:bg-[var(--surface-muted)]"}`}
                            onMouseDown={(event) => event.preventDefault()}
                            onMouseEnter={() => setActiveSuggestionIndex(index)}
                            onClick={() => navigate(`/jobs/${item.job.id}`)}
                          >
                            <span className="block truncate text-sm font-medium text-[var(--foreground)]">{item.job.title}</span>
                            <span className="block truncate text-xs text-[var(--muted)]">{item.companyName}</span>
                          </button>
                        </li>
                      ))}
                    </ul>
                    {suggestions.length === 0 ? (
                      <p role="status" className="px-3 py-2 text-sm text-[var(--muted)]">No matching jobs</p>
                    ) : null}
                  </div>
                ) : null}
              </div>
              <div className="relative shrink-0">
                <button
                  ref={filterButtonRef}
                  type="button"
                  className={`btn btn-secondary btn-sm ${filterPopoverOpen || activeFilterCount > 0 ? "border-[var(--accent)] text-[var(--accent-ink)]" : ""}`}
                  aria-label={activeFilterCount > 0 ? `Filters, ${activeFilterCount} active` : "Filters"}
                  aria-haspopup="dialog"
                  aria-expanded={filterPopoverOpen}
                  aria-controls="jobs-filter-popover"
                  onClick={() => setFilterPopoverOpen((open) => !open)}
                >
                  Filters
                  {activeFilterCount > 0 ? (
                    <span aria-hidden="true" className="ml-0.5 inline-flex min-w-5 items-center justify-center rounded-full bg-[var(--accent-soft)] px-1.5 py-0.5 text-[0.6875rem] font-semibold leading-none text-[var(--accent-ink)]">
                      {activeFilterCount}
                    </span>
                  ) : null}
                </button>
                {filterPopoverOpen ? (
                  <div
                    id="jobs-filter-popover"
                    ref={filterPopoverRef}
                    role="dialog"
                    aria-modal="false"
                    aria-labelledby="jobs-filter-heading"
                    className="jobs-filter-popover absolute right-0 top-full z-30 mt-2 rounded-xl border border-[var(--border)] bg-[var(--surface)] p-4 shadow-[var(--shadow-md)]"
                  >
                    <h2 id="jobs-filter-heading" className="mb-4 text-sm font-semibold text-[var(--foreground)]">Filters</h2>
                    <fieldset>
                      <legend className="field-label">Annual income (USD)</legend>
                      <div className="grid grid-cols-2 gap-3">
                        <label htmlFor="salary-min" className="text-xs font-medium text-[var(--muted)]">
                          Minimum
                          <input
                            ref={salaryMinInputRef}
                            id="salary-min"
                            type="number"
                            min="0"
                            step="1"
                            inputMode="numeric"
                            value={filterDraft.salaryMin}
                            aria-invalid={filterError ? true : undefined}
                            aria-describedby={filterError ? "salary-range-error" : undefined}
                            onChange={(event) => {
                              setFilterDraft((current) => ({ ...current, salaryMin: event.target.value }));
                              setFilterError(null);
                            }}
                            placeholder="No minimum"
                            className="field mt-1.5 text-sm"
                          />
                        </label>
                        <label htmlFor="salary-max" className="text-xs font-medium text-[var(--muted)]">
                          Maximum
                          <input
                            id="salary-max"
                            type="number"
                            min="0"
                            step="1"
                            inputMode="numeric"
                            value={filterDraft.salaryMax}
                            aria-invalid={filterError ? true : undefined}
                            aria-describedby={filterError ? "salary-range-error" : undefined}
                            onChange={(event) => {
                              setFilterDraft((current) => ({ ...current, salaryMax: event.target.value }));
                              setFilterError(null);
                            }}
                            placeholder="No maximum"
                            className="field mt-1.5 text-sm"
                          />
                        </label>
                      </div>
                    </fieldset>
                    {filterError ? (
                      <p id="salary-range-error" role="alert" className="mt-2 text-xs text-[var(--danger)]">
                        {filterError}
                      </p>
                    ) : null}
                    <label htmlFor="posting-state" className="field-label mt-4">Posting status</label>
                    <select
                      id="posting-state"
                      name="postingState"
                      value={filterDraft.postingState}
                      onChange={(event) => setFilterDraft((current) => ({ ...current, postingState: event.target.value }))}
                      className="field text-sm"
                    >
                      <option value="">All postings</option>
                      <option value="active">Active</option>
                      <option value="inactive">Inactive</option>
                    </select>
                    <fieldset className="mt-4">
                      <legend className="field-label">Status</legend>
                      <div className="mt-1 grid grid-cols-2 gap-x-3 gap-y-1.5">
                        {jobStatuses.map((statusValue) => {
                          const checked = filterDraft.statuses.includes(statusValue);
                          return (
                            <label
                              key={statusValue}
                              htmlFor={`status-filter-${statusValue}`}
                              className="flex cursor-pointer items-center gap-2 text-xs font-medium text-[var(--muted)]"
                            >
                              <input
                                id={`status-filter-${statusValue}`}
                                type="checkbox"
                                checked={checked}
                                onChange={(event) => {
                                  const isChecked = event.target.checked;
                                  setFilterDraft((current) => ({
                                    ...current,
                                    statuses: isChecked
                                      ? [...current.statuses, statusValue]
                                      : current.statuses.filter((value) => value !== statusValue),
                                  }));
                                }}
                                className="h-4 w-4 cursor-pointer accent-[var(--accent)]"
                              />
                              <span>{jobStatusPresentation(statusValue).label}</span>
                            </label>
                          );
                        })}
                      </div>
                    </fieldset>
                    <fieldset className="mt-4">
                      <legend className="field-label">Date range</legend>
                      <select
                        id="date-field"
                        name="dateField"
                        aria-label="Date field"
                        value={filterDraft.dateField}
                        onChange={(event) => {
                          const value = event.target.value as "" | DateField;
                          setFilterDraft((current) => ({ ...current, dateField: value }));
                          setFilterError(null);
                        }}
                        className="field mt-1 text-sm"
                      >
                        <option value="">No date filter</option>
                        <option value="appliedAt">Date applied</option>
                        <option value="postingDate">Date added</option>
                        <option value="lastCheckedAt">Last checked</option>
                      </select>
                      <div className="mt-2 grid grid-cols-2 gap-3">
                        <label htmlFor="date-from" className="text-xs font-medium text-[var(--muted)]">
                          From
                          <input
                            id="date-from"
                            type="date"
                            value={filterDraft.dateFrom}
                            disabled={!filterDraft.dateField}
                            aria-invalid={filterError ? true : undefined}
                            aria-describedby={filterError ? "salary-range-error" : undefined}
                            onChange={(event) => {
                              const value = event.target.value;
                              setFilterDraft((current) => ({ ...current, dateFrom: value }));
                              setFilterError(null);
                            }}
                            className="field mt-1.5 text-sm"
                          />
                        </label>
                        <label htmlFor="date-to" className="text-xs font-medium text-[var(--muted)]">
                          To
                          <input
                            id="date-to"
                            type="date"
                            value={filterDraft.dateTo}
                            disabled={!filterDraft.dateField}
                            aria-invalid={filterError ? true : undefined}
                            aria-describedby={filterError ? "salary-range-error" : undefined}
                            onChange={(event) => {
                              const value = event.target.value;
                              setFilterDraft((current) => ({ ...current, dateTo: value }));
                              setFilterError(null);
                            }}
                            className="field mt-1.5 text-sm"
                          />
                        </label>
                      </div>
                    </fieldset>
                    <label htmlFor="location-filter" className="field-label mt-4">Location</label>
                    <input
                      id="location-filter"
                      name="location"
                      type="text"
                      maxLength={200}
                      value={filterDraft.location}
                      onChange={(event) => {
                        const value = event.target.value;
                        setFilterDraft((current) => ({ ...current, location: value }));
                      }}
                      placeholder="City, region, or keyword"
                      className="field text-sm"
                    />
                    <label htmlFor="remote-mode" className="field-label mt-4">Remote</label>
                    <select
                      id="remote-mode"
                      name="remoteMode"
                      value={filterDraft.remoteMode}
                      onChange={(event) =>
                        setFilterDraft((current) => ({
                          ...current,
                          remoteMode: event.target.value as RemoteMode,
                        }))
                      }
                      className="field text-sm"
                    >
                      <option value="any">Any location</option>
                      <option value="remoteOnly">Remote only</option>
                      <option value="onsiteOnly">On-site only</option>
                    </select>
                    <label htmlFor="jobs-min-stability" className="field-label mt-4">Minimum company stability</label>
                    <select
                      id="jobs-min-stability"
                      name="minStability"
                      value={filterDraft.minStability}
                      onChange={(event) =>
                        setFilterDraft((current) => ({
                          ...current,
                          minStability: event.target.value as MinStabilityDraft,
                        }))
                      }
                      className="field text-sm"
                    >
                      <option value="">Any</option>
                      <option value="1">1+</option>
                      <option value="2">2+</option>
                      <option value="3">3+</option>
                      <option value="4">4+</option>
                      <option value="5">5</option>
                    </select>
                    <label htmlFor="jobs-min-employment-stability" className="field-label mt-4">Minimum employment stability</label>
                    <select
                      id="jobs-min-employment-stability"
                      name="minEmploymentStability"
                      value={filterDraft.minEmploymentStability}
                      onChange={(event) =>
                        setFilterDraft((current) => ({
                          ...current,
                          minEmploymentStability: event.target.value as MinStabilityDraft,
                        }))
                      }
                      className="field text-sm"
                    >
                      <option value="">Any</option>
                      <option value="1">1+</option>
                      <option value="2">2+</option>
                      <option value="3">3+</option>
                      <option value="4">4+</option>
                      <option value="5">5</option>
                    </select>
                    <div className="mt-4 flex items-center justify-between gap-3 border-t border-[var(--border)] pt-3">
                      {isFiltered || hasDraftFilters ? (
                        <Link
                          to="/"
                          className="btn btn-ghost btn-sm"
                          onClick={clearAllFilters}
                        >
                          Clear all
                        </Link>
                      ) : <span />}
                      <button type="submit" className="btn btn-secondary btn-sm">
                        Apply
                      </button>
                    </div>
                  </div>
                ) : null}
              </div>
            </form>

          </div>

          {!isFiltered ? (
            <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
              <StatCard
                label="Tracking"
                value={activeJobsCount}
                Icon={BriefcaseIcon}
                tint="bg-[var(--accent-soft)] text-[var(--accent-ink)]"
              />
              <StatCard
                label="Applied"
                value={counts.applied ?? 0}
                Icon={SendIcon}
                tint="bg-[var(--blue-soft)] text-[var(--blue-ink)]"
              />
              <StatCard
                label="Interviewing"
                value={counts.interviewing ?? 0}
                Icon={ChatIcon}
                tint="bg-[var(--amber-soft)] text-[var(--amber-ink)]"
              />
              <StatCard
                label="Offers"
                value={counts.offer ?? 0}
                Icon={TrophyIcon}
                tint="bg-[var(--green-soft)] text-[var(--green-ink)]"
              />
            </div>
          ) : (
            <PipelineSummary
              activeJobsCount={activeJobsCount}
              appliedCount={counts.applied ?? 0}
              interviewingCount={counts.interviewing ?? 0}
              offerCount={counts.offer ?? 0}
            />
          )}

          {!isFiltered && activity ? <ActivityLine activity={activity} /> : null}
          {isFiltered && totalCount !== null ? (
            <p className="text-sm text-[var(--muted)]" aria-live="polite">
              {totalCount} matching {totalCount === 1 ? "job" : "jobs"}
            </p>
          ) : null}

          {isArchivedFilter && jobs.length > 0 ? (
            <div className={`card archived-selection-toolbar flex flex-wrap items-center gap-x-4 gap-y-3 px-4 py-3 ${
              selectedCount > 0 ? "has-selection" : ""
            }`}>
              <label className="flex min-h-8 cursor-pointer items-center gap-2 text-sm text-[var(--muted)]">
                <input
                  ref={selectAllRef}
                  type="checkbox"
                  checked={allMatchingSelected}
                  disabled={!selectionReady || selectingAll || bulkAction !== null || deleting}
                  onChange={toggleAllVisibleJobs}
                  aria-label="Select all matching archived postings"
                  className="archived-selection-checkbox h-4 w-4 cursor-pointer accent-[var(--accent)] disabled:cursor-wait"
                />
                <span>{selectingAll ? "Selecting matching postings…" : "Select all matching postings"}</span>
              </label>
              {selectedCount > 0 ? (
                <div className="ml-auto flex flex-wrap items-center gap-2">
                  <span role="status" aria-live="polite" className="mr-1 text-xs font-medium text-[var(--muted)]">
                    {selectedCount} selected
                  </span>
                  <button
                    type="button"
                    onClick={() => void restoreSelectedJobs()}
                    disabled={!selectionReady || bulkAction !== null || deleting}
                    className="btn btn-secondary btn-sm inline-flex items-center gap-1.5"
                  >
                    {bulkAction === "restore" ? <span className="spinner" /> : <ArchiveIcon size={14} />}
                    <span>{bulkAction === "restore" ? "Restoring…" : "Restore selected"}</span>
                  </button>
                  <button
                    type="button"
                    onClick={requestDeleteSelectedJobs}
                    disabled={!selectionReady || bulkAction !== null || deleting}
                    className="btn btn-sm inline-flex items-center gap-1.5 bg-[var(--danger-soft)] text-[var(--danger)] hover:opacity-80"
                  >
                    <TrashIcon size={14} />
                    <span>Delete selected</span>
                  </button>
                  <button
                    type="button"
                    onClick={clearJobSelection}
                    disabled={bulkAction !== null || deleting}
                    className="btn btn-ghost btn-sm"
                  >
                    Clear
                  </button>
                </div>
              ) : null}
            </div>
          ) : null}

          {droppedFilterNotice && !droppedNoticeDismissed ? (
            <div
              role="status"
              aria-live="polite"
              className="flex items-start justify-between gap-3 rounded-xl bg-[var(--amber-soft)] px-3.5 py-2.5 text-sm text-[var(--amber-ink)]"
            >
              <span>An invalid filter value in the link was ignored.</span>
              <button
                type="button"
                onClick={() => setDroppedNoticeDismissed(true)}
                className="shrink-0 text-xs font-medium underline"
                aria-label="Dismiss invalid filter notice"
              >
                Dismiss
              </button>
            </div>
          ) : null}

          {error ? (
            <p role="alert" className="rounded-xl bg-[var(--danger-soft)] px-3.5 py-2.5 text-sm text-[var(--danger)]">
              {error}
            </p>
          ) : null}
          <p className="sr-only" aria-live="polite">{statusAnnouncement}</p>

          {loading && jobs.length === 0 ? (
            <div className="space-y-3">
              {[1, 2, 3].map((i) => (
                <div
                  key={i}
                  className="card flex h-24 items-center justify-between p-4 animate-pulse bg-[var(--surface-muted)]/50"
                />
              ))}
            </div>
          ) : jobs.length === 0 ? (
            <div className="card flex flex-col items-center justify-center gap-3 p-12 text-center">
              <span className="flex h-12 w-12 items-center justify-center rounded-2xl bg-[var(--surface-muted)] text-[var(--muted)]">
                {isFavoriteFilter ? (
                  <StarIcon size={24} filled />
                ) : isArchivedFilter ? (
                  <ArchiveIcon size={24} />
                ) : (
                  <BriefcaseIcon size={24} />
                )}
              </span>
              {isFiltered ? (
                <>
                  <p className="font-display text-lg text-[var(--foreground)]">No matching jobs</p>
                  <p className="text-sm text-[var(--muted)]">
                    Try adjusting your search or clearing active filters.
                  </p>
                  <Link to="/" className="btn btn-secondary mt-1" onClick={clearAllFilters}>
                    Clear filters
                  </Link>
                </>
              ) : isFavoriteFilter ? (
                <>
                  <p className="font-display text-lg text-[var(--foreground)]">No favorites yet</p>
                  <p className="max-w-sm text-sm text-[var(--muted)]">
                    Click the star on any job to pin it here and track your highest-priority applications across a dedicated Kanban board.
                  </p>
                  <Link to="/" className="btn btn-secondary mt-1">
                    Browse all jobs
                  </Link>
                </>
              ) : isArchivedFilter ? (
                <>
                  <p className="font-display text-lg text-[var(--foreground)]">No archived jobs</p>
                  <p className="max-w-sm text-sm text-[var(--muted)]">
                    Jobs that you archive or close will be saved here for reference.
                  </p>
                  <Link to="/" className="btn btn-secondary mt-1">
                    Browse active jobs
                  </Link>
                </>
              ) : (
                <>
                  <p className="font-display text-lg text-[var(--foreground)]">Your board is empty</p>
                  <p className="max-w-sm text-sm text-[var(--muted)]">
                    Paste a posting URL and Job Tracker will keep an eye on it for you.
                  </p>
                  <Link to="/jobs/new" className="btn btn-primary mt-1">
                    Add your first job
                  </Link>
                </>
              )}
            </div>
          ) : viewMode === "board" ? (
            <JobsBoardView
              jobs={jobs}
              onToggleFavorite={handleToggleFavorite}
              onUpdateStatus={handleUpdateStatus}
              onToggleArchive={handleToggleArchive}
              onDeleteJob={requestDeleteJob}
              selection={isArchivedFilter ? {
                selectedIds: selectedJobIds,
                disabled: !selectionReady || bulkAction !== null || deleting,
                onToggle: toggleJobSelection,
              } : undefined}
              isPendingFavorite={(id) => togglingFavId === id}
              isPendingStatus={(id) => statusMutations[id]?.pending ?? false}
              statusError={(id) => statusMutations[id]?.error}
              onRetryStatus={retryStatus}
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
                                pending={statusMutations[job.id]?.pending ?? false}
                                error={statusMutations[job.id]?.error}
                                onRetry={() => retryStatus(job.id)}
                                onStatusChange={(nextStatus) => handleUpdateStatus(job.id, nextStatus)}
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
                              onChange={(appeal) => void handleSetAppeal(job.id, appeal)}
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
                                void handleSetApplicationEase(job.id, applicationEase)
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
                                void handleSetCompanyStability(job.id, companyStability)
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
                                void handleSetEmploymentStability(job.id, employmentStability)
                              }
                            />
                          </div>
                          <button
                            type="button"
                            onClick={(e) => {
                              e.preventDefault();
                              e.stopPropagation();
                              void handleToggleArchive(job.id, job.status);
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
                              requestDeleteJob({ id: job.id, title: job.title, companyName });
                            }}
                            className="rounded-lg p-1.5 text-[var(--muted)] hover:bg-[var(--danger-soft)] hover:text-[var(--danger)] transition-colors"
                            title="Delete role"
                          >
                            <TrashIcon size={16} />
                          </button>
                          <FavoriteButton
                            isFavorite={job.isFavorite}
                            onToggle={() => handleToggleFavorite(job.id)}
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
                        disabled={!selectionReady || bulkAction !== null || deleting}
                        onChange={() => toggleJobSelection(job.id)}
                        aria-label={`Select ${job.title} at ${companyName}`}
                        className="archived-selection-checkbox absolute left-5 top-6 z-10 h-4 w-4 cursor-pointer accent-[var(--accent)] disabled:cursor-wait"
                      />
                    ) : null}
                  </li>
                );
              })}
            </ul>
          )}
          {nextCursor ? (
            <div className="flex justify-center pt-2">
              <button
                type="button"
                onClick={loadMore}
                disabled={loadingMore || loading}
                className="btn btn-secondary"
              >
                {loadingMore ? "Loading…" : "Load more"}
              </button>
            </div>
          ) : null}
        </section>
      </div>

      {deleteConfirmation ? (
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
                  {deleteConfirmation.isBulk
                    ? `Delete ${deleteConfirmation.ids.length} job ${deleteConfirmation.ids.length === 1 ? "posting" : "postings"}?`
                    : "Delete job posting?"}
                </h3>
                <p className="text-xs text-[var(--muted)]">Permanent removal from database and CSV</p>
              </div>
            </div>

            {deleteConfirmation.isBulk ? (
              <p className="text-sm text-[var(--muted)] leading-relaxed">
                Permanently delete {deleteConfirmation.ids.length} selected {deleteConfirmation.ids.length === 1 ? "posting" : "postings"}?
              </p>
            ) : deleteConfirmation.job ? (
              <p className="text-sm text-[var(--muted)] leading-relaxed">
                Are you sure you want to delete <strong className="text-[var(--foreground)]">{deleteConfirmation.job.title}</strong> at{" "}
                <strong className="text-[var(--foreground)]">{deleteConfirmation.job.companyName}</strong>?
              </p>
            ) : null}
            <p className="text-xs text-[var(--faint)]">
              This will permanently delete {deleteConfirmation.isBulk ? "these postings and their" : "this posting, its"} timeline history and document attachment links from your local database and the synchronized CSV file. This cannot be undone.
            </p>

            <div className="flex items-center justify-end gap-2 pt-2">
              <button
                type="button"
                onClick={() => setDeleteConfirmation(null)}
                disabled={deleting}
                className="btn btn-secondary"
              >
                Cancel
              </button>
              <button
                type="button"
                onClick={() => void confirmDeleteJob()}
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

function ActivityLine({ activity }: { activity: WeeklyActivity }) {
  const peak = Math.max(1, ...activity.days.map((day) => day.count));
  return (
    <div className="card flex items-center justify-between gap-6 px-5 py-3">
      <div className="flex items-baseline gap-2">
        <span className="text-sm text-[var(--muted)]">This week</span>
        <span className="font-display text-lg leading-none">{activity.total}</span>
        <span className="text-xs text-[var(--faint)]">
          {activity.total === 1 ? "update" : "updates"}
        </span>
      </div>
      <div className="flex h-9 items-end gap-1.5">
        {activity.days.map((day, index) => {
          const height = day.count === 0 ? 4 : 8 + Math.round((day.count / peak) * 20);
          return (
            <span
              key={day.key}
              className="flex flex-col items-center gap-1"
              title={`${day.count} ${day.count === 1 ? "update" : "updates"}`}
            >
              <span
                className={`w-1.5 rounded-full ${
                  day.count > 0 ? "bg-[var(--accent)]" : "bg-[var(--border)]"
                } ${day.isToday && day.count === 0 ? "bg-[var(--accent-soft)]" : ""}`}
                style={{ height }}
              />
              <span
                className={`text-[9px] leading-none ${
                  day.isToday
                    ? "font-semibold text-[var(--accent-ink)]"
                    : "text-[var(--faint)]"
                }`}
              >
                {day.label}
                <span className="sr-only"> day {index + 1} of 7</span>
              </span>
            </span>
          );
        })}
      </div>
    </div>
  );
}

function StatCard({
  label,
  value,
  Icon,
  tint,
}: {
  label: string;
  value: number;
  Icon: (props: { size?: number; className?: string }) => React.JSX.Element;
  tint: string;
}) {
  return (
    <div className="card flex items-center gap-3 p-4">
      <span
        className={`flex h-10 w-10 shrink-0 items-center justify-center rounded-xl ${tint}`}
      >
        <Icon size={18} />
      </span>
      <div className="min-w-0">
        <div className="font-display text-2xl leading-none">{value}</div>
        <div className="mt-1 truncate text-xs text-[var(--muted)]">{label}</div>
      </div>
    </div>
  );
}

function PipelineSummary({
  activeJobsCount,
  appliedCount,
  interviewingCount,
  offerCount,
}: {
  activeJobsCount: number;
  appliedCount: number;
  interviewingCount: number;
  offerCount: number;
}) {
  const metrics = [
    { label: "Tracking", value: activeJobsCount },
    { label: "Applied", value: appliedCount },
    { label: "Interviewing", value: interviewingCount },
    { label: "Offers", value: offerCount },
  ];

  return (
    <section
      aria-label="Pipeline totals across all jobs"
      className="card flex flex-wrap items-center gap-x-6 gap-y-3 px-4 py-3"
    >
      <div>
        <h2 className="text-sm font-semibold text-[var(--muted)]">Pipeline</h2>
        <p className="text-xs text-[var(--faint)]">All jobs</p>
      </div>
      <dl className="grid flex-1 grid-cols-2 gap-x-5 gap-y-2 sm:grid-cols-4">
        {metrics.map((metric) => (
          <div key={metric.label} className="flex items-baseline justify-between gap-2 sm:block">
            <dt className="text-xs text-[var(--muted)]">{metric.label}</dt>
            <dd className="font-display text-lg leading-none text-[var(--foreground)]">{metric.value}</dd>
          </div>
        ))}
      </dl>
    </section>
  );
}

