export interface WorkspaceInfo {
  /** Workspace key from the server config; used in every URL and API path */
  name: string;
  /** Human-readable label from the server config, absent if unset */
  display_name?: string;
  /** Free-text description from the server config, absent if unset */
  description?: string;
  tasks_count: number;
  actions_count: number;
  triggers_count: number;
  /** false when the server config sets `triggers: false` for this workspace */
  triggers_enabled: boolean;
  revision?: string;
  error?: string;
  warnings?: string[];
  /** "fresh" or "errored" — the server watcher's view of this workspace */
  availability?: "fresh" | "errored";
  /** ISO timestamp of the last successful load, absent if never */
  last_successful_load?: string;
}

export interface TaskListItem {
  id: string;
  name?: string;
  description?: string;
  mode: string;
  workspace: string;
  folder?: string;
  has_triggers: boolean;
  can_execute?: boolean;
}

export interface InputField {
  type: string;
  name?: string;
  description?: string;
  default?: unknown;
  required?: boolean;
  secret?: boolean;
  options?: string[];
  allow_custom?: boolean;
  multiple?: boolean;
  order?: number;
}

/** Every dependency resolves, once terminal, to exactly one of these.
 *  Mirrors `stroem_common::depends_on::Outcome`. */
export type Outcome = "completed" | "failed" | "cancelled" | "skipped" | "omitted";

/** One entry in a `depends_on` list. Mirrors
 *  `stroem_common::depends_on::DependsOnEntry` (untagged on the wire):
 *  a bare step name, a `{step, accept}` pair, or an `all`/`any` group. */
export type DependsOnEntry =
  | string
  | { step: string; accept?: Outcome[] | "any" }
  | { all: DependsOnEntry[] }
  | { any: DependsOnEntry[] };

/** All step names referenced anywhere in a `depends_on` tree, duplicates
 *  preserved — mirrors `stroem_common::depends_on::collect_names`. For
 *  callers (DAG edges, topo sort) that only need bare names and don't care
 *  about accept-set/grouping structure. */
export function collectDependsOnNames(entries: DependsOnEntry[]): string[] {
  const names: string[] = [];
  for (const entry of entries) {
    if (typeof entry === "string") {
      names.push(entry);
    } else if ("step" in entry) {
      names.push(entry.step);
    } else if ("all" in entry) {
      names.push(...collectDependsOnNames(entry.all));
    } else if ("any" in entry) {
      names.push(...collectDependsOnNames(entry.any));
    }
  }
  return names;
}

export interface FlowStep {
  action: string;
  name?: string;
  description?: string;
  input?: Record<string, unknown>;
  depends_on?: DependsOnEntry[];
  continue_on_failure?: boolean;
  continue_when_skipped?: boolean;
  when?: string;
  for_each?: string | string[] | unknown[];
  sequential?: boolean;
}

export interface TriggerInfo {
  name: string;
  type: string;
  cron: string | null;
  task: string;
  enabled: boolean;
  input: Record<string, unknown>;
  next_runs: string[];
  last_run?: TriggerLastRun | null;
  last_run_hidden?: boolean;
  missed?: MissedRuns | null;
}

export interface TriggerLastRun {
  job_id: string;
  created_at: string;
  status: string;
  retry_job_id?: string;
}

export interface MissedRuns {
  count: number;
  capped: boolean;
  first: string;
}

export interface AttentionTrigger extends TriggerInfo {
  workspace: string;
  last_run_failed: boolean;
}

export interface TaskDetail {
  id: string;
  name?: string;
  description?: string;
  mode: string;
  folder?: string;
  input: Record<string, InputField>;
  flow: Record<string, FlowStep>;
  triggers: TriggerInfo[];
  connections?: Record<string, string[]>;
  can_execute?: boolean;
}

export interface JobListItem {
  job_id: string;
  workspace: string;
  task_name: string;
  mode: string;
  status: string;
  source_type: string;
  source_id: string | null;
  revision: string | null;
  ref: string | null;
  created_at: string;
  started_at: string | null;
  completed_at: string | null;
}

export type SkipReason = "condition" | "empty" | "cascade" | "unreachable";

export interface ChildJobRef {
  id: string;
  workspace: string;
  task_name: string;
  status: string;
  created_at: string;
  ref?: string | null;
  revision?: string | null;
  /**
   * The step attempt that created the child (task step retry), counted from
   * 0; `null` for an unstamped child. Optional: older servers omit it.
   */
  attempt?: number | null;
}

/** A Restart or Re-run created from a job: one `derived_jobs[]` entry of job detail. */
export interface DerivedJobRef {
  id: string;
  source_type: "restart" | "rerun";
  status: string;
  created_at: string;
  restart_from_step: string | null;
  /** Start steps of a Restart failed steps job. Absent from an older server. */
  restart_from_steps?: string[] | null;
}

export interface JobStep {
  step_name: string;
  action_name: string;
  action_type: string;
  action_image: string | null;
  runner: string;
  input: Record<string, unknown> | null;
  output: Record<string, unknown> | null;
  status: string;
  worker_id: string | null;
  started_at: string | null;
  completed_at: string | null;
  suspended_at: string | null;
  error_message: string | null;
  when_condition: string | null;
  depends_on: DependsOnEntry[];
  for_each_expr: string | null;
  loop_source: string | null;
  loop_index: number | null;
  loop_total: number | null;
  retry_attempt: number;
  max_retries: number | null;
  retry_history: Array<{
    attempt: number;
    error: string | null;
    started_at: string | null;
    failed_at: string | null;
  }>;
  retry_at: string | null;
  approval_message: string | null;
  approval_fields: Record<string, unknown> | null;
  carried_over: boolean;
  skip_reason: SkipReason | null;
  action_workspace: string | null;
  action_revision: string | null;
  action_ref: string | null;
  task_workspace: string | null;
  task_ref: string | null;
  task_revision: string | null;
  /** The `ref:` template of a step created deferred (templated refs). Optional: older servers omit it. */
  ref_template?: string | null;
  child_jobs?: ChildJobRef[];
}

/** An input file of a job (`input_files[]` in the job detail). */
export interface InputFileRef {
  field: string;
  file_id: string;
  name: string;
  size_bytes: number;
  content_type: string;
}

export interface JobDetail {
  job_id: string;
  workspace: string;
  task_name: string;
  mode: string;
  input: Record<string, unknown> | null;
  raw_input: Record<string, unknown> | null;
  output: Record<string, unknown> | null;
  status: string;
  source_type: string;
  source_id: string | null;
  source_job_id: string | null;
  restart_from_step: string | null;
  /** Start steps of a Restart failed steps job. Absent from an older server. */
  restart_from_steps?: string[] | null;
  parent_job_id: string | null;
  parent_step_name: string | null;
  revision: string | null;
  ref: string | null;
  worker_id: string | null;
  created_at: string;
  started_at: string | null;
  completed_at: string | null;
  retry_of_job_id: string | null;
  retry_job_id: string | null;
  retry_attempt: number;
  max_retries: number | null;
  steps: JobStep[];
  /** Restarts and Re-runs created from this job, newest first. Optional: older servers omit it. */
  derived_jobs?: DerivedJobRef[];
  /** Files supplied to `file` input fields. Optional: older servers omit it. */
  input_files?: InputFileRef[];
}

export interface PaginatedResponse<T> {
  items: T[];
  total: number;
}

export interface RecentDuration {
  job_id: string;
  duration_ms: number;
  completed_at: string;
}

export interface TaskDurationStats {
  sample_size: number;
  avg_ms: number | null;
  p50_ms: number | null;
  p95_ms: number | null;
  min_ms: number | null;
  max_ms: number | null;
  recent: RecentDuration[];
}

export interface StepDurationStats {
  step_name: string;
  sample_size: number;
  avg_ms: number | null;
  p50_ms: number | null;
  p95_ms: number | null;
  min_ms: number | null;
  max_ms: number | null;
}

export interface TaskStatsResponse {
  window: number;
  task: TaskDurationStats;
  steps: StepDurationStats[];
}

export interface WorkerListItem {
  worker_id: string;
  name: string;
  status: string;
  /**
   * Runner types this worker supports — one or more of "script",
   * "docker", "kubernetes", "agent". Introduced by migration 041; see
   * `docs/operations/recovery.md`.
   */
  capabilities: string[];
  /**
   * Reservation labels (taints). Empty = permissive. Non-empty = worker
   * ONLY claims steps whose action tags include ALL of these labels.
   */
  tags: string[];
  version: string | null;
  last_heartbeat: string | null;
  registered_at: string;
}

export interface WorkerStepItem {
  job_id: string;
  workspace: string;
  task_name: string;
  job_status: string;
  step_name: string;
  action_type: string;
  status: string;
  started_at: string | null;
  completed_at: string | null;
  error_message: string | null;
}

export interface WorkerDetail extends WorkerListItem {
  steps: PaginatedResponse<WorkerStepItem>;
}

export interface UserListItem {
  user_id: string;
  name: string | null;
  email: string;
  auth_methods: string[];
  created_at: string;
  last_login_at: string | null;
  is_admin?: boolean;
  groups?: string[];
}

export interface UserDetail {
  user_id: string;
  name: string | null;
  email: string;
  auth_methods: string[];
  created_at: string;
  last_login_at: string | null;
  is_admin?: boolean;
  groups?: string[];
}

export interface TokenResponse {
  access_token: string;
}

export interface AuthUser {
  user_id: string;
  name: string;
  email: string;
  created_at: string;
  is_admin?: boolean;
  groups?: string[];
}

export interface ExecuteTaskResponse {
  job_id: string;
}

export interface ApiKey {
  prefix: string;
  name: string;
  created_at: string;
  expires_at: string | null;
  last_used_at: string | null;
}

export interface CreateApiKeyResponse {
  key: string;
  name: string;
  prefix: string;
  expires_at: string | null;
}
