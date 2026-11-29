export const jobStatuses = [
  "wishlist",
  "applied",
  "interviewing",
  "offer",
  "rejected",
  "withdrawn",
  "closed",
  "archived",
] as const;

export type JobStatus = (typeof jobStatuses)[number];

export type JobSource =
  | "manual"
  | "greenhouse"
  | "lever"
  | "ashby"
  | "careers_page";

export type PostingState = "active" | "inactive" | "unknown";

export type WatchDisposition = "new" | "saved" | "dismissed";

export const documentKinds = [
  "resume",
  "cover_letter",
  "portfolio",
  "work_sample",
  "other",
] as const;

export type DocumentKind = (typeof documentKinds)[number];

export const watchProviders = ["greenhouse", "lever", "ashby"] as const;

export type WatchProvider = (typeof watchProviders)[number];

export type DetectedBoard = {
  provider: WatchProvider;
  boardSlug: string;
  boardUrl: string;
  postingId: string | null;
};

export type CompanyScoreSource = "manual" | "import";
/** Alias matching the backend score source name. */
export type ScoreSource = CompanyScoreSource;

/** Company-owned stability scores and their supporting metadata. */
export type CompanyScores = {
  /** Company operating stability, from 1 (least stable) to 5 (most stable). */
  companyStability: number | null;
  companyStabilityRationale: string | null;
  companyStabilityCitations: string[] | null;
  companyStabilityScoredAt: string | null;
  companyStabilityScoredBy: CompanyScoreSource | null;
  /** Employment security, from 1 (least secure) to 5 (most secure). */
  employmentStability: number | null;
  employmentStabilityRationale: string | null;
  employmentStabilityCitations: string[] | null;
  employmentStabilityScoredAt: string | null;
  employmentStabilityScoredBy: CompanyScoreSource | null;
};

export type Company = {
  id: string;
  name: string;
  careersUrl: string | null;
  createdAt: string;
  updatedAt: string;
} & CompanyScores;

export type Job = {
  id: string;
  companyId: string;
  title: string;
  url: string;
  canonicalUrl: string;
  sourceExternalId: string | null;
  status: JobStatus;
  appliedAt: string | null;
  postingState: PostingState;
  lastCheckedAt: string | null;
  lastCheckResult: string | null;
  source: JobSource;
  notes: string | null;
  description: string | null;
  location: string | null;
  isNewFromWatch: boolean;
  watchDisposition: WatchDisposition | null;
  missingFromSyncCount: number;
  isFavorite: boolean;
  createdAt: string;
  updatedAt: string;
  /** Overall appeal from 1 (least) to 5 (most). Null when unscored. */
  appeal: number | null;
  /** How easy this posting is to apply to, from 1 (hardest) to 5 (easiest). Null when unscored. */
  applicationEase: number | null;
  /** How stable the hiring company seems, from 1 (least) to 5 (most). Null when unscored. */
  companyStability: number | null;
  /** How secure employment at the company seems, from 1 (least secure) to 5 (most secure). Null when unscored. */
  employmentStability: number | null;
  /** Optional annual USD salary bounds; a missing bound is open-ended. */
  salaryMin: number | null;
  salaryMax: number | null;
};

export type MatchMode = "word" | "substring";

export type RemoteMode = "any" | "remoteOnly" | "onsiteOnly";

export type TitleCriteria = {
  include: string[];
  exclude: string[];
  matchMode: MatchMode;
};

export type LocationCriteria = {
  country: string | null;
  include: string[];
  exclude: string[];
  matchMode: MatchMode;
};

export type FilterCriteria = {
  version: number;
  title: TitleCriteria;
  location: LocationCriteria;
  remote: RemoteMode;
};

export type CompanyWatch = {
  id: string;
  companyId: string;
  provider: WatchProvider;
  boardSlug: string;
  lastSyncedAt: string | null;
  consecutiveSyncFailures: number;
  lastSyncError: string | null;
  filterCriteria?: FilterCriteria | null;
  createdAt: string;
  updatedAt: string;
};

export type JobEvent = {
  id: string;
  jobId: string;
  type: string;
  note: string | null;
  occurredAt: string;
};

export type Document = {
  id: string;
  originalFilename: string;
  storedFilename: string;
  mimeType: string;
  checksum: string;
  sizeBytes: number;
  importedAt: string;
};

export type JobDocument = {
  id: string;
  jobId: string;
  documentId: string;
  kind: DocumentKind;
  usedAt: string;
};

export type CareersPageReview = {
  id: string;
  companyId: string;
  previousHash: string | null;
  currentHash: string;
  summary: string;
  status: string;
  createdAt: string;
};

export type WeeklyActivity = {
  total: number;
  days: Array<{ key: string; label: string; count: number; isToday: boolean }>;
};

export type JobListItem = {
  job: Job;
  companyName: string;
};

export type JobSummary = Pick<
  Job,
  | "id"
  | "title"
  | "status"
  | "appliedAt"
  | "postingState"
  | "lastCheckedAt"
  | "source"
  | "isNewFromWatch"
  | "isFavorite"
  | "updatedAt"
  | "appeal"
  | "applicationEase"
  | "companyStability"
  | "employmentStability"
  | "location"
>;

export type JobListSummary = {
  job: JobSummary;
  companyName: string;
};

export type JobPageCursor = {
  updatedAt: string;
  id: string;
};

export type JobSort =
  | "newestPosting"
  | "oldest"
  | "appealHighToLow"
  | "appealLowToHigh"
  | "companyAz";

export type JobListSortField =
  | "appliedAt"
  | "postingDate"
  | "appeal"
  | "applicationEase"
  | "companyName"
  | "companyStability"
  | "employmentStability";

export type JobListSortDirection = "ascending" | "descending";

export type JobListSort = {
  field: JobListSortField;
  direction: JobListSortDirection;
};

/** @deprecated Use JobListSort for all Jobs-page views. */
export type AppliedJobSortField = JobListSortField;
/** @deprecated Use JobListSortDirection for all Jobs-page views. */
export type AppliedJobSortDirection = JobListSortDirection;
/** @deprecated Use JobListSort for all Jobs-page views. */
export type AppliedJobSort = JobListSort;

export type JobListPageCursor = {
  sort: JobSort;
  sortSpec: JobListSort;
  sortValue: string | null;
  appliedTab: boolean;
  id: string;
};

export type JobListPage = {
  jobs: JobListSummary[];
  nextCursor: JobListPageCursor | null;
  /** Rows matching the filters, ignoring the cursor; stable across pages. */
  totalCount: number;
};

/** Compact fields rendered by watch-role lists; detail-only job fields are omitted. */
export type WatchRoleSummaryJob = Pick<
  Job,
  | "id"
  | "companyId"
  | "title"
  | "url"
  | "status"
  | "postingState"
  | "source"
  | "location"
  | "isNewFromWatch"
  | "watchDisposition"
  | "updatedAt"
  | "salaryMin"
  | "salaryMax"
  | "companyStability"
  | "employmentStability"
>;

export type WatchRoleSummary = {
  job: WatchRoleSummaryJob;
  companyName: string;
};

export type WatchRolePage = {
  jobs: WatchRoleSummary[];
  nextCursor: JobPageCursor | null;
};

export type JobDetail = {
  job: Job;
  company: Company;
  events: JobEvent[];
  attached: Array<{
    attachment: JobDocument;
    document: Document;
  }>;
};

export type CompanyRow = {
  company: Company;
  watches: CompanyWatch[];
  reviews: CareersPageReview[];
  openPositionCount: number;
  /** Jobs linked to this company whose status is not "archived". */
  trackedJobCount: number;
  /** Pipeline_Jobs with status "wishlist". */
  wishlistJobCount: number;
  /** Pipeline_Jobs past wishlist (applied…withdrawn, or closed with applied_at). */
  appliedJobCount: number;
  /** Pipeline_Jobs with status "interviewing" or "offer". */
  interviewingJobCount: number;
  /** Latest user-activity event timestamp, stored string verbatim. */
  lastActivityAt: string | null;
  /** Latest applied_at, stored string verbatim. */
  lastAppliedAt: string | null;
  /** Mean application_ease of wishlist jobs (1–5), unrounded. */
  wishlistEaseAverage: number | null;
};

export type DocumentListItem = Document & {
  usedBy: string[];
  kinds: DocumentKind[];
};
