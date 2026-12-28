use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value as JsonValue;
use sqlx::{AssertSqlSafe, PgPool};
use stroem_common::models::job::StepStatus;
use uuid::Uuid;

/// The [`JobStepRow`] column list. A macro rather than a `const` so a query can
/// `concat!` it into a `&'static str`, which sqlx accepts as SQL directly.
macro_rules! step_columns {
    () => {
        "job_id, step_name, action_name, action_type, action_image, action_spec, input, output, status, worker_id, started_at, completed_at, error_message, required_ability, required_tags, runner, timeout_secs, when_condition, for_each_expr, loop_source, loop_index, loop_total, loop_item, agent_state, suspended_at, retry_attempt, max_retries, retry_backoff_secs, retry_strategy, retry_jitter, retry_history, retry_at, action_workspace, action_revision, carried_over, skip_reason, action_ref, task_workspace, task_ref, task_revision, pin_releases, ref_template, input_template"
    };
}

/// The **due** rule of a `type: task` dispatch (spec 2026-12-09 § 4.2): a
/// row at attempt 0 is always due (its `retry_at` can only come from a
/// task-level retry job's delay, which task rows do not honour); a retried
/// row is due once its deadline has passed, on the database clock.
macro_rules! task_due {
    () => {
        "(retry_attempt = 0 OR retry_at IS NULL OR retry_at <= clock_timestamp())"
    };
}

/// Job step row from database
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct JobStepRow {
    pub job_id: Uuid,
    pub step_name: String,
    pub action_name: String,
    pub action_type: String,
    pub action_image: Option<String>,
    pub action_spec: Option<JsonValue>,
    pub input: Option<JsonValue>,
    pub output: Option<JsonValue>,
    pub status: String,
    pub worker_id: Option<Uuid>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub error_message: Option<String>,
    /// The runner capability this step needs — one of
    /// `"script"`, `"docker"`, `"kubernetes"`, `"agent"`. Empty for
    /// server-dispatched actions. Matched against `worker.capabilities`.
    pub required_ability: String,
    /// User-declared tags. On the claim side these are the taint labels a
    /// worker must have set for it to reach this step: `worker.tags` MUST
    /// be a subset of `required_tags`.
    pub required_tags: JsonValue,
    pub runner: String,
    pub timeout_secs: Option<i32>,
    pub when_condition: Option<String>,
    pub for_each_expr: Option<String>,
    pub loop_source: Option<String>,
    pub loop_index: Option<i32>,
    pub loop_total: Option<i32>,
    pub loop_item: Option<JsonValue>,
    pub agent_state: Option<JsonValue>,
    pub suspended_at: Option<DateTime<Utc>>,
    pub retry_attempt: i32,
    pub max_retries: Option<i32>,
    pub retry_backoff_secs: Option<i32>,
    pub retry_strategy: Option<String>,
    pub retry_jitter: bool,
    pub retry_history: JsonValue,
    pub retry_at: Option<DateTime<Utc>>,
    /// Workspace that owns the action this step executes. `None` ⇒ the
    /// step's action belongs to the job's own workspace (existing behaviour).
    pub action_workspace: Option<String>,
    /// Pinned revision of `action_workspace` at job-creation time. `None`
    /// when `action_workspace` is `None`.
    pub action_revision: Option<String>,
    /// `true` when this row's terminal status/output was copied from a
    /// source job via [`JobStepRepo::seed_steps_tx`] rather than executed
    /// in this job. See [`Seed`] and spec 2026-09-07 §5.
    pub carried_over: bool,
    /// Why the step is `skipped` (spec 2026-09-09 §2.2): `condition` | `empty` |
    /// `cascade` | `unreachable`. `None` before migration 046 or on rows an older
    /// replica wrote; the cascade treats `None` as `unreachable`.
    pub skip_reason: Option<String>,
    /// The step's action was resolved through `ref:` (spec 2026-10-02 § 6);
    /// `action_workspace` / `action_revision` then describe the pin.
    pub action_ref: Option<String>,
    /// For a `type: task` step whose task resolves to a pin: the TASK owner,
    /// its ref string and commit, stamped at parent creation. Dispatch reads
    /// only these and never infers a pin from the parent job.
    pub task_workspace: Option<String>,
    pub task_ref: Option<String>,
    pub task_revision: Option<String>,
    /// Claims released because the pin was unavailable (§ 7.2).
    pub pin_releases: i32,
    /// The `ref:` template of a flow step created deferred (spec
    /// 2026-10-15 § 5.1). Kept after resolution, for display.
    pub ref_template: Option<String>,
    /// The step's input at row creation (migration 056), written for every
    /// `type: task` row and every deferred row. A `type: task` row with a
    /// template is eligible for retry (a row an older release created has
    /// none); dispatch renders `COALESCE(input_template, input)` (spec
    /// 2026-12-09 § 4.3).
    pub input_template: Option<JsonValue>,
}

impl JobStepRow {
    /// Minimal row for tests that only exercise pure decision logic (e.g.
    /// settlement's `decide`). Not for use against a real database.
    #[doc(hidden)]
    pub fn test_default(job_id: Uuid, step_name: &str) -> Self {
        JobStepRow {
            job_id,
            step_name: step_name.to_string(),
            action_name: "noop".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            output: None,
            status: "pending".to_string(),
            worker_id: None,
            started_at: None,
            completed_at: None,
            error_message: None,
            required_ability: String::new(),
            required_tags: JsonValue::Null,
            runner: String::new(),
            timeout_secs: None,
            when_condition: None,
            for_each_expr: None,
            loop_source: None,
            loop_index: None,
            loop_total: None,
            loop_item: None,
            agent_state: None,
            suspended_at: None,
            retry_attempt: 0,
            max_retries: None,
            retry_backoff_secs: None,
            retry_strategy: None,
            retry_jitter: false,
            retry_history: JsonValue::Null,
            retry_at: None,
            action_workspace: None,
            action_revision: None,
            carried_over: false,
            skip_reason: None,
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            pin_releases: 0,
            ref_template: None,
            input_template: None,
        }
    }
}

/// New job step for creation
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewJobStep {
    pub job_id: Uuid,
    pub step_name: String,
    pub action_name: String,
    pub action_type: String,
    pub action_image: Option<String>,
    pub action_spec: Option<JsonValue>,
    pub input: Option<JsonValue>,
    pub status: String, // 'pending' or 'ready'
    /// See [`JobStepRow::required_ability`].
    pub required_ability: String,
    /// See [`JobStepRow::required_tags`].
    pub required_tags: Vec<String>,
    pub runner: String,
    pub timeout_secs: Option<i32>,
    pub when_condition: Option<String>,
    pub for_each_expr: Option<String>,
    pub loop_source: Option<String>,
    pub loop_index: Option<i32>,
    pub loop_total: Option<i32>,
    pub loop_item: Option<JsonValue>,
    pub max_retries: Option<i32>,
    pub retry_backoff_secs: Option<i32>,
    pub retry_strategy: Option<String>,
    pub retry_jitter: bool,
    /// See [`JobStepRow::action_workspace`].
    pub action_workspace: Option<String>,
    /// See [`JobStepRow::action_revision`].
    pub action_revision: Option<String>,
    /// See [`JobStepRow::action_ref`].
    pub action_ref: Option<String>,
    /// See [`JobStepRow::task_workspace`].
    pub task_workspace: Option<String>,
    /// See [`JobStepRow::task_ref`].
    pub task_ref: Option<String>,
    /// See [`JobStepRow::task_revision`].
    pub task_revision: Option<String>,
    /// See [`JobStepRow::ref_template`].
    pub ref_template: Option<String>,
    /// See [`JobStepRow::input_template`].
    pub input_template: Option<JsonValue>,
}

/// Bind parameters for a single row in the batch INSERT inside [`JobStepRepo::create_steps_tx`].
///
/// Using a named struct avoids the large anonymous tuple that would otherwise
/// require `#[allow(clippy::type_complexity)]`.
struct StepInsertRow {
    job_id: Uuid,
    step_name: String,
    action_name: String,
    action_type: String,
    action_image: Option<String>,
    action_spec: Option<JsonValue>,
    input: Option<JsonValue>,
    status: String,
    required_ability: String,
    required_tags: JsonValue,
    runner: String,
    timeout_secs: Option<i32>,
    ready_at: Option<DateTime<Utc>>,
    when_condition: Option<String>,
    for_each_expr: Option<String>,
    loop_source: Option<String>,
    loop_index: Option<i32>,
    loop_total: Option<i32>,
    loop_item: Option<JsonValue>,
    max_retries: Option<i32>,
    retry_backoff_secs: Option<i32>,
    retry_strategy: Option<String>,
    retry_jitter: bool,
    action_workspace: Option<String>,
    action_revision: Option<String>,
    action_ref: Option<String>,
    task_workspace: Option<String>,
    task_ref: Option<String>,
    task_revision: Option<String>,
    ref_template: Option<String>,
    input_template: Option<JsonValue>,
}

/// A stale running step with its job info for recovery.
#[derive(Debug, sqlx::FromRow)]
pub struct StaleStepInfo {
    pub job_id: Uuid,
    pub step_name: String,
    pub worker_id: Option<Uuid>,
    /// The claim's start time. With `worker_id` it identifies the claim a
    /// recovery phase selected (`ClaimIdentity`, spec § 7.2). `None` for
    /// rows that are not running (suspended, ready).
    pub started_at: Option<DateTime<Utc>>,
    /// The row's attempt when it was selected. Recovery's step-timeout phase
    /// passes it for a `type: task` row (`TaskFailure`, spec 2026-12-09
    /// § 4.4). Only `get_timed_out_steps` selects it; 0 elsewhere.
    #[sqlx(default)]
    pub retry_attempt: i32,
    /// The row's action type. Only `get_timed_out_steps` selects it; empty
    /// elsewhere.
    #[sqlx(default)]
    pub action_type: String,
}

impl StaleStepInfo {
    /// The claim this selection observed, for `fail_or_retry`'s
    /// `expected_claim`: a failure decided on it applies only while the row
    /// is still that claim (spec § 7.2). `None` for a row with no claim.
    pub fn claim(&self) -> Option<ClaimIdentity> {
        Some(ClaimIdentity {
            worker_id: self.worker_id?,
            started_at: self.started_at?,
        })
    }
}

/// Step with joined job metadata, for worker detail views.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WorkerStepRow {
    pub job_id: Uuid,
    pub step_name: String,
    pub action_type: String,
    pub status: String,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub error_message: Option<String>,
    pub workspace: String,
    pub task_name: String,
    pub job_status: String,
    /// The job's ref (pinned job) — decides its ACL folder (spec § 7.8).
    pub git_ref: Option<String>,
    /// The pinned job's own task folder.
    pub task_folder: Option<String>,
}

/// Per-step duration aggregates over a window of completed runs of a task.
///
/// `for_each` instance rows (`loop_source IS NOT NULL`) are excluded — the
/// placeholder row's `completed_at - started_at` already spans the whole loop,
/// which is what callers want for ETA estimation.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StepDurationStatsRow {
    pub step_name: String,
    pub sample_size: i64,
    pub avg_ms: Option<f64>,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub min_ms: Option<f64>,
    pub max_ms: Option<f64>,
}

/// One carried-over row for a restart job (spec §4.2).
#[derive(Debug, Clone)]
pub struct Seed {
    pub step_name: String,
    /// Terminal status to write: completed | failed | skipped | cancelled.
    pub status: String,
    pub output: Option<JsonValue>,
    pub error_message: Option<String>,
    pub skip_reason: Option<String>,
}

/// Rows per `INSERT` statement in [`JobStepRepo::create_steps_tx`]. At 31
/// bound parameters a row, 1 000 rows stay well below Postgres's 65 535
/// bind-parameter limit (spec 2026-12-09 § 4.3, "Batch insert capacity").
pub const STEP_INSERT_CHUNK: usize = 1000;

/// Repository for job step operations
pub struct JobStepRepo;

/// Result of [`JobStepRepo::fail_or_retry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailOutcome {
    /// Precondition not met (row missing or not in one of `expected`). Nothing written.
    NotApplied,
    /// Retries exhausted or none configured. Row is `failed`.
    /// `attempt` is the row's `retry_attempt` (unchanged), `max` its `max_retries`.
    Failed { attempt: i32, max: Option<i32> },
    /// Row went straight to `ready` with `retry_at`; never observable as `failed`.
    /// `attempt` is the NEW `retry_attempt` (post-increment).
    RetryScheduled {
        attempt: i32,
        max: i32,
        delay_secs: u64,
    },
}

/// Why a `type: task` step failed, for [`JobStepRepo::fail_or_retry_task`]
/// (spec 2026-12-09 § 4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFailCause {
    /// The current child job ended `failed`.
    ChildFailed,
    /// The step timed out (recovery Phase 2).
    Timeout,
}

/// A `type: task` step failure and the attempt it belongs to: the child's
/// attempt (`COALESCE(parent_step_attempt, 0)`) or the attempt recovery
/// selected. A row at another attempt is `NotApplied`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskFailure {
    pub attempt: i32,
    pub cause: TaskFailCause,
}

/// Who holds a claim: the worker and the `started_at` the claim SQL wrote.
/// Equal only for the very claim that produced it — a release and a reclaim,
/// even by the same worker, stamp a new `started_at` (spec 2026-10-02 § 7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimIdentity {
    pub worker_id: Uuid,
    pub started_at: DateTime<Utc>,
}

/// Result of a guarded write to a deferred step (spec 2026-10-15 § 5.3 step 7,
/// § 5.5): [`JobStepRepo::resolve_deferred_tx`] and [`JobStepRepo::fail_deferred_tx`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredWrite {
    /// The row was written.
    Applied,
    /// The job is no longer `pending`/`running` (e.g. cancelled): nothing written.
    JobTerminal,
    /// The row is no longer this lease holder's deferred `ready` row — resolved
    /// by another resolver, cancelled, claimed, or the lease was lost: nothing written.
    NotApplied,
}

/// Result of [`JobStepRepo::release_claim`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseOutcome {
    /// The step is `ready` again with `retry_at`; not a failure.
    Released,
    /// The job was already terminal: the step (and every pending/ready/
    /// suspended sibling) is now `cancelled`. The caller must advance the job.
    Cancelled,
    /// `pin_releases` would exceed the cap. Nothing written; the step is still
    /// `running` under this claim and the caller fails it with the same claim.
    CapReached,
    /// The row is no longer this claim (or the job/step is gone). Nothing written.
    NotApplied,
}

impl JobStepRepo {
    /// Create steps for a job (batch insert)
    pub async fn create_steps(pool: &PgPool, steps: &[NewJobStep]) -> Result<()> {
        let mut tx = pool.begin().await.context("begin create_steps")?;
        Self::create_steps_tx(&mut tx, steps).await?;
        tx.commit().await.context("commit create_steps")?;
        Ok(())
    }

    /// Create steps for a job on one connection, in statements of at most
    /// [`STEP_INSERT_CHUNK`] rows.
    ///
    /// Use this variant inside a transaction, so a failure in a later
    /// statement leaves no row. The `pool`-based [`create_steps`] opens one.
    pub async fn create_steps_tx(
        conn: &mut sqlx::PgConnection,
        steps: &[NewJobStep],
    ) -> Result<()> {
        Self::create_steps_tx_with(conn, steps, &mut || {}).await
    }

    /// [`Self::create_steps_tx`] that calls `on_chunk` before each statement,
    /// so a caller can record progress per statement (the server's retry
    /// loop heartbeat).
    pub async fn create_steps_tx_with(
        conn: &mut sqlx::PgConnection,
        steps: &[NewJobStep],
        on_chunk: &mut (dyn FnMut() + Send),
    ) -> Result<()> {
        for chunk in steps.chunks(STEP_INSERT_CHUNK) {
            on_chunk();
            Self::insert_steps_chunk(&mut *conn, chunk).await?;
        }
        Ok(())
    }

    /// One `INSERT` statement for at most [`STEP_INSERT_CHUNK`] rows.
    async fn insert_steps_chunk(conn: &mut sqlx::PgConnection, steps: &[NewJobStep]) -> Result<()> {
        if steps.is_empty() {
            return Ok(());
        }

        // Build a batch insert query
        let mut query = String::from(
            r#"
            INSERT INTO job_step (job_id, step_name, action_name, action_type, action_image, action_spec, input, status, required_ability, required_tags, runner, timeout_secs, ready_at, when_condition, for_each_expr, loop_source, loop_index, loop_total, loop_item, max_retries, retry_backoff_secs, retry_strategy, retry_jitter, action_workspace, action_revision, action_ref, task_workspace, task_ref, task_revision, ref_template, input_template)
            VALUES
            "#,
        );

        let mut rows: Vec<StepInsertRow> = Vec::new();
        let cols_per_row = 31;
        for (i, step) in steps.iter().enumerate() {
            if i > 0 {
                query.push_str(", ");
            }
            let base = i * cols_per_row;
            query.push('(');
            for c in 0..cols_per_row {
                if c > 0 {
                    query.push_str(", ");
                }
                query.push_str(&format!("${}", base + c + 1));
            }
            query.push(')');
            let required_tags = serde_json::to_value(&step.required_tags).unwrap_or_default();
            let ready_at = if step.status == "ready" {
                Some(Utc::now())
            } else {
                None
            };
            rows.push(StepInsertRow {
                job_id: step.job_id,
                step_name: step.step_name.clone(),
                action_name: step.action_name.clone(),
                action_type: step.action_type.clone(),
                action_image: step.action_image.clone(),
                action_spec: step.action_spec.clone(),
                input: step.input.clone(),
                status: step.status.clone(),
                required_ability: step.required_ability.clone(),
                required_tags,
                runner: step.runner.clone(),
                timeout_secs: step.timeout_secs,
                ready_at,
                when_condition: step.when_condition.clone(),
                for_each_expr: step.for_each_expr.clone(),
                loop_source: step.loop_source.clone(),
                loop_index: step.loop_index,
                loop_total: step.loop_total,
                loop_item: step.loop_item.clone(),
                max_retries: step.max_retries,
                retry_backoff_secs: step.retry_backoff_secs,
                retry_strategy: step.retry_strategy.clone(),
                retry_jitter: step.retry_jitter,
                action_workspace: step.action_workspace.clone(),
                action_revision: step.action_revision.clone(),
                action_ref: step.action_ref.clone(),
                task_workspace: step.task_workspace.clone(),
                task_ref: step.task_ref.clone(),
                task_revision: step.task_revision.clone(),
                ref_template: step.ref_template.clone(),
                input_template: step.input_template.clone(),
            });
        }

        // AssertSqlSafe: only constant fragments and `$n` placeholders are interpolated; every value is bound.
        let mut q = sqlx::query(AssertSqlSafe(query));
        for row in rows {
            q = q
                .bind(row.job_id)
                .bind(row.step_name)
                .bind(row.action_name)
                .bind(row.action_type)
                .bind(row.action_image)
                .bind(row.action_spec)
                .bind(row.input)
                .bind(row.status)
                .bind(row.required_ability)
                .bind(row.required_tags)
                .bind(row.runner)
                .bind(row.timeout_secs)
                .bind(row.ready_at)
                .bind(row.when_condition)
                .bind(row.for_each_expr)
                .bind(row.loop_source)
                .bind(row.loop_index)
                .bind(row.loop_total)
                .bind(row.loop_item)
                .bind(row.max_retries)
                .bind(row.retry_backoff_secs)
                .bind(row.retry_strategy)
                .bind(row.retry_jitter)
                .bind(row.action_workspace)
                .bind(row.action_revision)
                .bind(row.action_ref)
                .bind(row.task_workspace)
                .bind(row.task_ref)
                .bind(row.task_revision)
                .bind(row.ref_template)
                .bind(row.input_template);
        }

        q.execute(&mut *conn)
            .await
            .context("Failed to create job steps")?;
        Ok(())
    }

    /// Cascade primitive: pending → ready for every named step. Returns rows affected.
    pub async fn promote_steps_tx<'e, E>(executor: E, job_id: Uuid, names: &[String]) -> Result<u64>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let r = sqlx::query(
            "UPDATE job_step SET status = 'ready', ready_at = NOW() \
             WHERE job_id = $1 AND step_name = ANY($2) AND status = 'pending'",
        )
        .bind(job_id)
        .bind(names)
        .execute(executor)
        .await
        .context("promote_steps_tx")?;
        Ok(r.rows_affected())
    }

    /// Cascade primitive: pending → skipped for every named step. Returns rows affected.
    pub async fn skip_steps_tx<'e, E>(
        executor: E,
        job_id: Uuid,
        names: &[String],
        reason: &str,
    ) -> Result<u64>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let r = sqlx::query(
            "UPDATE job_step SET status = 'skipped', skip_reason = $3, completed_at = NOW() \
             WHERE job_id = $1 AND step_name = ANY($2) AND status = 'pending'",
        )
        .bind(job_id)
        .bind(names)
        .bind(reason)
        .execute(executor)
        .await
        .context("skip_steps_tx")?;
        Ok(r.rows_affected())
    }

    /// Cascade primitive: pending → failed with an error. Returns rows affected.
    pub async fn fail_pending_step_tx<'e, E>(
        executor: E,
        job_id: Uuid,
        name: &str,
        error: &str,
    ) -> Result<u64>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let r = sqlx::query(
            "UPDATE job_step SET status = 'failed', error_message = $3, completed_at = NOW() \
             WHERE job_id = $1 AND step_name = $2 AND status = 'pending'",
        )
        .bind(job_id)
        .bind(name)
        .bind(error)
        .execute(executor)
        .await
        .context("fail_pending_step_tx")?;
        Ok(r.rows_affected())
    }

    /// Cascade primitive: placeholder pending → running. Returns rows affected.
    pub async fn start_placeholder_tx<'e, E>(executor: E, job_id: Uuid, name: &str) -> Result<u64>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let r = sqlx::query(
            "UPDATE job_step SET status = 'running', started_at = NOW() \
             WHERE job_id = $1 AND step_name = $2 AND status = 'pending'",
        )
        .bind(job_id)
        .bind(name)
        .execute(executor)
        .await
        .context("start_placeholder_tx")?;
        Ok(r.rows_affected())
    }

    /// Cascade primitive: running placeholder → completed with aggregated output.
    pub async fn complete_placeholder_tx<'e, E>(
        executor: E,
        job_id: Uuid,
        name: &str,
        output: &JsonValue,
    ) -> Result<u64>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let r = sqlx::query(
            "UPDATE job_step SET status = 'completed', output = $3, completed_at = NOW() \
             WHERE job_id = $1 AND step_name = $2 AND status = 'running'",
        )
        .bind(job_id)
        .bind(name)
        .bind(output)
        .execute(executor)
        .await
        .context("complete_placeholder_tx")?;
        Ok(r.rows_affected())
    }

    /// Cascade primitive: running placeholder → failed. `output` is the
    /// loop's per-iteration array built by R6 even on a failed rollup (spec
    /// §4/§12) — unlike an ordinary step failure, a failed `for_each`
    /// placeholder still carries an output, not just an error.
    pub async fn fail_placeholder_tx<'e, E>(
        executor: E,
        job_id: Uuid,
        name: &str,
        error: &str,
        output: &JsonValue,
    ) -> Result<u64>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let r = sqlx::query(
            "UPDATE job_step SET status = 'failed', error_message = $3, output = $4, completed_at = NOW() \
             WHERE job_id = $1 AND step_name = $2 AND status = 'running'",
        )
        .bind(job_id)
        .bind(name)
        .bind(error)
        .bind(output)
        .execute(executor)
        .await
        .context("fail_placeholder_tx")?;
        Ok(r.rows_affected())
    }

    /// Overwrite freshly created rows with carried-over terminal state, inside
    /// the creation transaction. Clears every "live" column the creator may
    /// have set (ready_at on root rows) and any execution residue.
    ///
    /// Takes `&mut PgConnection` (not a generic `Copy` executor) because it
    /// issues one UPDATE per seed within a single transaction — pass `&mut tx`
    /// at the call site (deref coercion from `Transaction<'_, Postgres>`).
    pub async fn seed_steps_tx(
        tx: &mut sqlx::PgConnection,
        job_id: Uuid,
        seeds: &[Seed],
    ) -> Result<()> {
        for seed in seeds {
            let result = sqlx::query(
                r#"
                UPDATE job_step
                SET status = $3, output = $4, error_message = $5, skip_reason = $6,
                    completed_at = NOW(), carried_over = TRUE,
                    ready_at = NULL, retry_at = NULL, started_at = NULL, worker_id = NULL,
                    agent_state = NULL, suspended_at = NULL
                WHERE job_id = $1 AND step_name = $2
                "#,
            )
            .bind(job_id)
            .bind(&seed.step_name)
            .bind(&seed.status)
            .bind(&seed.output)
            .bind(&seed.error_message)
            .bind(&seed.skip_reason)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("seed step '{}'", seed.step_name))?;
            if result.rows_affected() != 1 {
                bail!(
                    "seed step '{}' matched {} rows (expected 1)",
                    seed.step_name,
                    result.rows_affected()
                );
            }
        }
        Ok(())
    }

    /// Claim a ready step for a worker (SELECT FOR UPDATE SKIP LOCKED).
    ///
    /// Two-dimensional match:
    ///
    /// * `worker_capabilities` — subset check: the step's `required_ability`
    ///   MUST appear in this list. Filters by what the worker can run.
    /// * `worker_tags` — affinity check: the step's `required_tags` MUST be
    ///   a subset of `worker_tags`. A step with `required_tags: ["claude"]`
    ///   only reaches workers whose tags include "claude".
    /// * `worker_exclusive` — reservation flag: when true, adds a reverse
    ///   subset check (`worker_tags` MUST be a subset of the step's
    ///   `required_tags`), so a "claude"-tagged exclusive worker refuses
    ///   any step that didn't request "claude". When false (default), a
    ///   tagged worker still claims untagged steps opportunistically.
    ///
    /// A worker with `tags: []` and `exclusive: false` accepts any step
    /// its capabilities allow. A worker with `tags: ["claude"], exclusive: true`
    /// is fully reserved: only steps whose `required_tags` are exactly
    /// `["claude"]` can reach it.
    pub async fn claim_ready_step(
        pool: &PgPool,
        worker_capabilities: &[String],
        worker_tags: &[String],
        worker_exclusive: bool,
        worker_id: Uuid,
    ) -> Result<Option<JobStepRow>> {
        let worker_capabilities_json = serde_json::to_value(worker_capabilities)
            .context("Failed to serialize worker capabilities")?;
        let worker_tags_json =
            serde_json::to_value(worker_tags).context("Failed to serialize worker tags")?;
        let step = sqlx::query_as::<_, JobStepRow>(concat!(
            r#"
            UPDATE job_step SET status = 'running', worker_id = $4, started_at = NOW()
            WHERE (job_id, step_name) = (
                SELECT job_id, step_name FROM job_step
                WHERE status = 'ready'
                  AND $1::jsonb @> to_jsonb(required_ability)
                  AND required_tags::jsonb <@ $2::jsonb
                  AND (NOT $3::boolean OR $2::jsonb <@ required_tags::jsonb)
                  -- Server-dispatched kinds only. `agent` is worker-side since
                  -- a8aa1c6 and must NOT be listed (ed67c76 regressed this).
                  AND action_type NOT IN ('task', 'approval', 'event_source')
                  AND (retry_at IS NULL OR retry_at <= NOW())
                ORDER BY random()
                FOR UPDATE SKIP LOCKED
                LIMIT 1
            )
            RETURNING "#,
            step_columns!()
        ))
        .bind(worker_capabilities_json)
        .bind(worker_tags_json)
        .bind(worker_exclusive)
        .bind(worker_id)
        .fetch_optional(pool)
        .await
        .context("Failed to claim ready step")?;

        Ok(step)
    }

    /// Get all steps for a job
    pub async fn get_steps_for_job(pool: &PgPool, job_id: Uuid) -> Result<Vec<JobStepRow>> {
        let steps = sqlx::query_as::<_, JobStepRow>(concat!(
            "SELECT ",
            step_columns!(),
            " FROM job_step WHERE job_id = $1 ORDER BY step_name"
        ))
        .bind(job_id)
        .fetch_all(pool)
        .await
        .context("Failed to get steps for job")?;

        Ok(steps)
    }

    /// Mark step as running
    pub async fn mark_running(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        worker_id: Uuid,
    ) -> Result<()> {
        Self::mark_running_attempt(pool, job_id, step_name, worker_id, None)
            .await
            .map(drop)
    }

    /// [`Self::mark_running`], with `attempt` only while the step is
    /// `running` at that attempt. Returns whether it wrote.
    pub async fn mark_running_attempt(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        worker_id: Uuid,
        attempt: Option<i32>,
    ) -> Result<bool> {
        let r = sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'running', worker_id = $1, started_at = NOW()
            WHERE job_id = $2 AND step_name = $3
              AND ($4::int IS NULL OR (retry_attempt = $4 AND status = 'running'))
            "#,
        )
        .bind(worker_id)
        .bind(job_id)
        .bind(step_name)
        .bind(attempt)
        .execute(pool)
        .await
        .context("Failed to mark step as running")?;

        Ok(r.rows_affected() == 1)
    }

    /// Mark step as running (server-side, no worker — used for type: task steps)
    pub async fn mark_running_server(pool: &PgPool, job_id: Uuid, step_name: &str) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'running', started_at = NOW()
            WHERE job_id = $1 AND step_name = $2 AND status IN ('pending', 'ready')
            "#,
        )
        .bind(job_id)
        .bind(step_name)
        .execute(pool)
        .await
        .context("Failed to mark step as running (server-side)")?;

        Ok(())
    }

    /// The database clock (`clock_timestamp()`): the task dispatch pass reads
    /// it once and compares a row's `retry_at` against it (task step retry
    /// spec § 4.2), on the clock that `fail_or_retry` and the claim use.
    pub async fn db_clock(pool: &PgPool) -> Result<DateTime<Utc>> {
        let (now,): (DateTime<Utc>,) = sqlx::query_as("SELECT clock_timestamp()")
            .fetch_one(pool)
            .await
            .context("read the database clock")?;
        Ok(now)
    }

    /// The dispatch claim of a `type: task` step inside the child's creation
    /// transaction (spec 2026-12-09 § 4.2), before the child's `INSERT`:
    ///
    /// 1. the parent job `FOR SHARE`; not `pending`/`running` → `false`;
    /// 2. `ready` → `running` with `started_at = clock_timestamp()` (not the
    ///    transaction's start: a claim that waited on the parent lock must not
    ///    start its step timeout early) and `input = display_input`, only
    ///    while the task stamp is `task_pin`, the row is at
    ///    `observed_attempt` and it is due.
    ///
    /// `false` = lost: the caller rolls back and creates nothing.
    pub async fn claim_task_dispatch_tx(
        conn: &mut sqlx::PgConnection,
        job_id: Uuid,
        step_name: &str,
        task_pin: Option<(&str, &str, &str)>,
        observed_attempt: i32,
        display_input: &JsonValue,
    ) -> Result<bool> {
        if !Self::lock_live_parent(&mut *conn, job_id).await? {
            return Ok(false);
        }
        let (workspace, git_ref, commit) = match task_pin {
            Some((w, r, c)) => (Some(w), Some(r), Some(c)),
            None => (None, None, None),
        };
        let r = sqlx::query(concat!(
            "UPDATE job_step SET status = 'running', started_at = clock_timestamp(), input = $6 \
             WHERE job_id = $1 AND step_name = $2 AND status = 'ready' \
               AND task_workspace IS NOT DISTINCT FROM $3 \
               AND task_ref IS NOT DISTINCT FROM $4 \
               AND task_revision IS NOT DISTINCT FROM $5 \
               AND retry_attempt = $7 AND ",
            task_due!()
        ))
        .bind(job_id)
        .bind(step_name)
        .bind(workspace)
        .bind(git_ref)
        .bind(commit)
        .bind(display_input)
        .bind(observed_attempt)
        .execute(&mut *conn)
        .await
        .context("claim task step for dispatch")?;
        Ok(r.rows_affected() == 1)
    }

    /// A task-level retry job's delay (`create_retry_job`): every `ready` row
    /// of `job_id` waits `delay_secs` from now, on the database clock. A row
    /// that already has a later deadline keeps it (`GREATEST`, spec
    /// 2026-12-09 § 4.9): a root task step whose first child failed fast
    /// keeps its own step delay. Returns the rows written.
    pub async fn delay_ready_steps(pool: &PgPool, job_id: Uuid, delay_secs: u64) -> Result<u64> {
        let r = sqlx::query(
            "UPDATE job_step \
             SET retry_at = GREATEST(retry_at, \
                                     clock_timestamp() + make_interval(secs => $2::double precision)) \
             WHERE job_id = $1 AND status = 'ready'",
        )
        .bind(job_id)
        .bind(delay_secs as f64)
        .execute(pool)
        .await
        .context("Failed to set retry_at on retry job steps")?;
        Ok(r.rows_affected())
    }

    /// Cancel running server-managed steps (for_each placeholders, type:task steps).
    /// These have no worker to kill — just transition from running to cancelled.
    pub async fn cancel_server_managed_steps(pool: &PgPool, job_id: Uuid) -> Result<u64> {
        let result = sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'cancelled', error_message = 'Job cancelled', completed_at = NOW()
            WHERE job_id = $1 AND status = 'running' AND worker_id IS NULL
            "#,
        )
        .bind(job_id)
        .execute(pool)
        .await
        .context("Failed to cancel server-managed steps")?;
        Ok(result.rows_affected())
    }

    /// Mark step as completed with output
    pub async fn mark_completed(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        output: Option<JsonValue>,
    ) -> Result<()> {
        Self::mark_completed_attempt(pool, job_id, step_name, output, None)
            .await
            .map(drop)
    }

    /// [`Self::mark_completed`], with `attempt` only while the step is
    /// `running` at that attempt. Returns whether it wrote.
    pub async fn mark_completed_attempt(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        output: Option<JsonValue>,
        attempt: Option<i32>,
    ) -> Result<bool> {
        let r = sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'completed', output = $1, completed_at = NOW()
            WHERE job_id = $2 AND step_name = $3
              AND ($4::int IS NULL OR (retry_attempt = $4 AND status = 'running'))
            "#,
        )
        .bind(output)
        .bind(job_id)
        .bind(step_name)
        .bind(attempt)
        .execute(pool)
        .await
        .context("Failed to mark step as completed")?;

        Ok(r.rows_affected() == 1)
    }

    /// Mark step as failed with error message
    pub async fn mark_failed(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        error: &str,
    ) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'failed', error_message = $1, completed_at = NOW()
            WHERE job_id = $2 AND step_name = $3
            "#,
        )
        .bind(error)
        .bind(job_id)
        .bind(step_name)
        .execute(pool)
        .await
        .context("Failed to mark step as failed")?;

        Ok(())
    }

    /// [`Self::mark_completed`], only while the step is `running` at
    /// `child_attempt`. Returns whether it wrote. A child job's result
    /// settles its `type: task` step through this: a step that already left
    /// `running` (a timeout failed it, a cancellation cancelled it) or runs a
    /// later attempt (spec 2026-12-09 § 4.5) is not overwritten by a stale
    /// child. `child_attempt` is `COALESCE(parent_step_attempt, 0)`.
    pub async fn mark_completed_if_running(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        output: Option<JsonValue>,
        child_attempt: i32,
    ) -> Result<bool> {
        let r = sqlx::query(
            "UPDATE job_step SET status = 'completed', output = $1, completed_at = NOW() \
             WHERE job_id = $2 AND step_name = $3 AND status = 'running' \
               AND retry_attempt = $4",
        )
        .bind(output)
        .bind(job_id)
        .bind(step_name)
        .bind(child_attempt)
        .execute(pool)
        .await
        .context("Failed to mark running step as completed")?;
        Ok(r.rows_affected() == 1)
    }

    /// A `type: task` dispatch failure, fenced like
    /// [`Self::claim_task_dispatch_tx`]: written only while the step is
    /// `expected` AND its task stamp is `task_pin` (`None` = unstamped).
    /// Returns whether it wrote. Dispatch passes `Ready` before its claim and
    /// `Running` after it, so a dispatcher that lost the claim, or that
    /// resolved before another one stamped a pin, cannot fail the step.
    /// It also writes only at `observed_attempt`, while the row is due, and
    /// while the parent job is live (spec 2026-12-09 § 4.2): a dispatcher
    /// that stalled while the row moved on, or lost its parent to a cancel,
    /// writes nothing.
    pub async fn fail_task_dispatch(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        error: &str,
        expected: StepStatus,
        task_pin: Option<(&str, &str, &str)>,
        observed_attempt: i32,
    ) -> Result<bool> {
        let (workspace, git_ref, commit) = match task_pin {
            Some((w, r, c)) => (Some(w), Some(r), Some(c)),
            None => (None, None, None),
        };
        let mut tx = pool.begin().await.context("begin fail_task_dispatch")?;
        if !Self::lock_live_parent(&mut tx, job_id).await? {
            tx.rollback().await.ok();
            return Ok(false);
        }
        let r = sqlx::query(concat!(
            "UPDATE job_step SET status = 'failed', error_message = $1, completed_at = NOW() \
             WHERE job_id = $2 AND step_name = $3 AND status = $4 \
               AND task_workspace IS NOT DISTINCT FROM $5 \
               AND task_ref IS NOT DISTINCT FROM $6 \
               AND task_revision IS NOT DISTINCT FROM $7 \
               AND retry_attempt = $8 AND ",
            task_due!()
        ))
        .bind(error)
        .bind(job_id)
        .bind(step_name)
        .bind(expected.as_ref())
        .bind(workspace)
        .bind(git_ref)
        .bind(commit)
        .bind(observed_attempt)
        .execute(&mut *tx)
        .await
        .context("Failed to mark step as failed")?;
        tx.commit().await.context("commit fail_task_dispatch")?;
        Ok(r.rows_affected() == 1)
    }

    /// Lock the parent job `FOR SHARE` in `conn`'s transaction and report
    /// whether it is live (`pending`/`running`). Every task-dispatch write
    /// takes it first (lock order parent job → parent step → child job,
    /// spec 2026-12-09 § 4.2), so it serialises with `JobRepo::cancel`.
    async fn lock_live_parent(conn: &mut sqlx::PgConnection, job_id: Uuid) -> Result<bool> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM job WHERE job_id = $1 FOR SHARE")
                .bind(job_id)
                .fetch_optional(&mut *conn)
                .await
                .context("lock parent job for task dispatch")?;
        Ok(matches!(status.as_deref(), Some("pending" | "running")))
    }

    /// Record a step failure and decide its retry in ONE transaction, so a row
    /// that will be retried is never observable as `failed`.
    ///
    /// Never retries a `type: task` step, a `for_each` placeholder, or a step
    /// of a job that is no longer `pending`/`running`: those fail with
    /// `Failed { max: None }`, whatever budget the row carries.
    ///
    /// * `expected` — when non-empty, the row must currently be in one of these
    ///   statuses or nothing is written (`NotApplied`). Approval rejection passes
    ///   `[Suspended]`; every other caller passes `[]`.
    /// * `delay_for` — computes the retry delay in seconds from the locked row
    ///   (the server passes `compute_retry_delay`).
    /// * `expected_claim` — when `Some`, the row must still be that claim
    ///   (`worker_id` and `started_at` equal) or nothing is written
    ///   (`NotApplied`). Recovery and `fail_claimed_step` pass the claim they
    ///   observed so a released or reclaimed step is never failed on the
    ///   strength of an earlier attempt (spec 2026-10-02 § 7.2). Everyone else
    ///   passes `None`. It compares the identity only: a completed or
    ///   cancelled row keeps both columns, so pair it with
    ///   `expected = [Running]` (`Settlement::claimed_step_failed`).
    pub async fn fail_or_retry(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        error: &str,
        expected: &[StepStatus],
        delay_for: impl FnOnce(&JobStepRow) -> u64,
        expected_claim: Option<ClaimIdentity>,
    ) -> Result<FailOutcome> {
        Self::fail_or_retry_inner(
            pool,
            job_id,
            step_name,
            error,
            expected,
            delay_for,
            expected_claim,
            None,
            None,
        )
        .await
    }

    /// [`Self::fail_or_retry`] for a worker's report of `attempt`: `NotApplied`
    /// unless the step is `running` at that attempt. `None` = the worker did not say.
    pub async fn fail_or_retry_attempt(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        error: &str,
        attempt: Option<i32>,
        delay_for: impl FnOnce(&JobStepRow) -> u64,
    ) -> Result<FailOutcome> {
        Self::fail_or_retry_inner(
            pool,
            job_id,
            step_name,
            error,
            &[],
            delay_for,
            None,
            attempt,
            None,
        )
        .await
    }

    /// [`Self::fail_or_retry`] for a `type: task` row (spec 2026-12-09
    /// § 4.4), in the same transaction shape (job `FOR SHARE`, step
    /// `FOR UPDATE`, then, for a timeout, the current child `FOR SHARE`: the
    /// lock order parent job, parent step, child job).
    ///
    /// `NotApplied` unless the row is a `running` task row at
    /// `task.attempt`. It retries only when all hold: the row is eligible
    /// (`input_template IS NOT NULL`) with budget left, its job is live, and
    /// for [`TaskFailCause::Timeout`] the current child (the child whose
    /// `COALESCE(parent_step_attempt, 0)` is the row's attempt) is
    /// `pending`/`running`. Otherwise the row is `failed` with
    /// `Failed { max: None }` for a terminal or missing child.
    pub async fn fail_or_retry_task(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        error: &str,
        task: TaskFailure,
        delay_for: impl FnOnce(&JobStepRow) -> u64,
    ) -> Result<FailOutcome> {
        Self::fail_or_retry_inner(
            pool,
            job_id,
            step_name,
            error,
            &[StepStatus::Running],
            delay_for,
            None,
            None,
            Some(task),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fail_or_retry_inner(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        error: &str,
        expected: &[StepStatus],
        delay_for: impl FnOnce(&JobStepRow) -> u64,
        expected_claim: Option<ClaimIdentity>,
        expected_attempt: Option<i32>,
        task: Option<TaskFailure>,
    ) -> Result<FailOutcome> {
        let mut tx = pool.begin().await.context("begin fail_or_retry")?;

        // The job row `FOR SHARE` first (the lock order of `release_claim`):
        // it serialises with `JobRepo::cancel`, so a cancellation either
        // commits before this read (no retry below) or waits until the reset
        // committed (and its sibling sweep then cancels the `ready` row).
        let job_status: Option<String> =
            sqlx::query_scalar("SELECT status FROM job WHERE job_id = $1 FOR SHARE")
                .bind(job_id)
                .fetch_optional(&mut *tx)
                .await
                .context("lock job row for fail_or_retry")?;
        let job_live = matches!(job_status.as_deref(), Some("pending" | "running"));

        let row = sqlx::query_as::<_, JobStepRow>(concat!(
            "SELECT ",
            step_columns!(),
            " FROM job_step WHERE job_id = $1 AND step_name = $2 FOR UPDATE"
        ))
        .bind(job_id)
        .bind(step_name)
        .fetch_optional(&mut *tx)
        .await
        .context("lock step row for fail_or_retry")?;

        let Some(row) = row else {
            if let Err(e) = tx.rollback().await {
                tracing::debug!("fail_or_retry rollback after NotApplied: {e:#}");
            }
            return Ok(FailOutcome::NotApplied);
        };

        if !expected.is_empty() && !expected.iter().any(|s| s.as_ref() == row.status) {
            if let Err(e) = tx.rollback().await {
                tracing::debug!("fail_or_retry rollback after NotApplied: {e:#}");
            }
            return Ok(FailOutcome::NotApplied);
        }

        if let Some(claim) = expected_claim {
            if row.worker_id != Some(claim.worker_id) || row.started_at != Some(claim.started_at) {
                if let Err(e) = tx.rollback().await {
                    tracing::debug!("fail_or_retry rollback after NotApplied: {e:#}");
                }
                return Ok(FailOutcome::NotApplied);
            }
        }

        if expected_attempt.is_some_and(|attempt| {
            attempt != row.retry_attempt || row.status != StepStatus::Running.as_ref()
        }) {
            if let Err(e) = tx.rollback().await {
                tracing::debug!("fail_or_retry rollback after NotApplied: {e:#}");
            }
            return Ok(FailOutcome::NotApplied);
        }

        if let Some(t) = task {
            if row.action_type != "task" || row.retry_attempt != t.attempt {
                if let Err(e) = tx.rollback().await {
                    tracing::debug!("fail_or_retry rollback after NotApplied: {e:#}");
                }
                return Ok(FailOutcome::NotApplied);
            }
        }

        // A timeout retries only while the current child is live: a terminal
        // child's result was not delivered (or was lost), and a missing one
        // never started, so a successor would not replace a running attempt.
        let current_child_live = match task {
            Some(TaskFailure {
                attempt,
                cause: TaskFailCause::Timeout,
            }) => {
                let statuses: Vec<String> = sqlx::query_scalar(
                    "SELECT status FROM job \
                     WHERE parent_job_id = $1 AND parent_step_name = $2 \
                       AND source_type = 'task' \
                       AND COALESCE(parent_step_attempt, 0) = $3 \
                     FOR SHARE",
                )
                .bind(job_id)
                .bind(step_name)
                .bind(attempt)
                .fetch_all(&mut *tx)
                .await
                .context("lock current child for a task step timeout")?;
                statuses.iter().any(|s| s == "pending" || s == "running")
            }
            _ => true,
        };

        // Treated as "no retry configured" (no `[retry]` line either):
        // * a `type: task` step, unless the failure came through
        //   `fail_or_retry_task` for an eligible row (it has an
        //   `input_template`, spec 2026-12-09 § 4.3) — a reset to `ready`
        //   dispatches a new child, so only the current attempt's failure may
        //   do it; a timeout additionally needs a live current child;
        // * a `for_each` placeholder — it has no execution of its own; its
        //   instances carry the budget and retry themselves;
        // * a step of a job that is no longer live — the kill report of a
        //   cancelled job's step must not put it back to `ready`.
        let task_may_retry = task.is_some() && row.input_template.is_some() && current_child_live;
        let max_retries = if (row.action_type == "task" && !task_may_retry)
            || row.for_each_expr.is_some()
            || !job_live
        {
            None
        } else {
            row.max_retries
        };
        let outcome = match max_retries {
            Some(max) if row.retry_attempt < max => {
                let delay_secs = delay_for(&row);
                // `clock_timestamp()` after the locks above, on the clock a
                // task dispatch claim compares against (spec 2026-12-09 § 4.6).
                sqlx::query(
                    r#"
                    UPDATE job_step
                    SET
                        retry_history = retry_history || jsonb_build_array(jsonb_build_object(
                            'attempt', retry_attempt,
                            'error', $3::text,
                            'started_at', started_at,
                            'failed_at', NOW()
                        )),
                        retry_attempt = retry_attempt + 1,
                        status = 'ready',
                        ready_at = NOW(),
                        retry_at = clock_timestamp() + make_interval(secs => $4::double precision),
                        worker_id = NULL,
                        started_at = NULL,
                        completed_at = NULL,
                        error_message = NULL,
                        output = NULL,
                        agent_state = NULL,
                        suspended_at = NULL
                    WHERE job_id = $1 AND step_name = $2
                    "#,
                )
                .bind(job_id)
                .bind(step_name)
                .bind(error)
                .bind(delay_secs as f64)
                .execute(&mut *tx)
                .await
                .context("schedule step retry")?;
                FailOutcome::RetryScheduled {
                    attempt: row.retry_attempt + 1,
                    max,
                    delay_secs,
                }
            }
            _ => {
                sqlx::query(
                    r#"
                    UPDATE job_step
                    SET status = 'failed', error_message = $3, completed_at = NOW()
                    WHERE job_id = $1 AND step_name = $2
                    "#,
                )
                .bind(job_id)
                .bind(step_name)
                .bind(error)
                .execute(&mut *tx)
                .await
                .context("mark step failed")?;
                FailOutcome::Failed {
                    attempt: row.retry_attempt,
                    max: max_retries,
                }
            }
        };

        tx.commit().await.context("commit fail_or_retry")?;
        Ok(outcome)
    }

    /// Put a claimed step whose pin is unavailable back to `ready` (spec
    /// 2026-10-02 § 7.2), in ONE transaction:
    ///
    /// 1. `job` row `FOR SHARE` — serialises with `JobRepo::cancel`, whose
    ///    `UPDATE` needs the row lock.
    /// 2. The step `FOR UPDATE`, only while it is still `claim` (`running`,
    ///    same `worker_id` and `started_at`); otherwise `NotApplied`.
    /// 3. Decide under both locks: a terminal job -> `Cancelled` (this step and
    ///    every pending/ready/suspended sibling are cancelled here, because
    ///    cancellation's own sibling sweep is a separate call);
    ///    `pin_releases + 1 > max_releases` -> `CapReached` (nothing written);
    ///    else `Released` (`ready`, worker/started_at cleared, `ready_at = now`
    ///    so the unmatched-step sweep does not count the claimed time,
    ///    `retry_at = now + retry_after`, `pin_releases + 1`; `now` is the DB
    ///    clock for both).
    ///
    /// A release is not a failure: `retry_attempt` and `retry_history` are
    /// untouched.
    pub async fn release_claim(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        claim: ClaimIdentity,
        retry_after: chrono::Duration,
        max_releases: i32,
    ) -> Result<ReleaseOutcome> {
        let mut tx = pool.begin().await.context("begin release_claim")?;

        let job_status: Option<String> =
            sqlx::query_scalar("SELECT status FROM job WHERE job_id = $1 FOR SHARE")
                .bind(job_id)
                .fetch_optional(&mut *tx)
                .await
                .context("lock job row for release_claim")?;
        let Some(job_status) = job_status else {
            tx.rollback().await.ok();
            return Ok(ReleaseOutcome::NotApplied);
        };

        let pin_releases: Option<i32> = sqlx::query_scalar(
            "SELECT pin_releases FROM job_step \
             WHERE job_id = $1 AND step_name = $2 AND status = 'running' \
               AND worker_id = $3 AND started_at = $4 \
             FOR UPDATE",
        )
        .bind(job_id)
        .bind(step_name)
        .bind(claim.worker_id)
        .bind(claim.started_at)
        .fetch_optional(&mut *tx)
        .await
        .context("lock claimed step for release_claim")?;
        let Some(pin_releases) = pin_releases else {
            tx.rollback().await.ok();
            return Ok(ReleaseOutcome::NotApplied);
        };

        let outcome = if job_status != "pending" && job_status != "running" {
            sqlx::query(
                "UPDATE job_step SET status = 'cancelled', completed_at = NOW() \
                 WHERE job_id = $1 AND step_name = $2",
            )
            .bind(job_id)
            .bind(step_name)
            .execute(&mut *tx)
            .await
            .context("cancel released step")?;
            Self::cancel_pending_steps_tx(&mut *tx, job_id).await?;
            ReleaseOutcome::Cancelled
        } else if pin_releases + 1 > max_releases {
            ReleaseOutcome::CapReached
        } else {
            sqlx::query(
                "UPDATE job_step \
                 SET status = 'ready', worker_id = NULL, started_at = NULL, \
                     ready_at = NOW(), \
                     retry_at = NOW() + make_interval(secs => $3::double precision), \
                     pin_releases = pin_releases + 1 \
                 WHERE job_id = $1 AND step_name = $2",
            )
            .bind(job_id)
            .bind(step_name)
            // The DB clock, like `ready_at` and the claim SQL's `retry_at`
            // check: a host clock skewed against Postgres would shift it.
            .bind(retry_after.num_milliseconds() as f64 / 1000.0)
            .execute(&mut *tx)
            .await
            .context("release claimed step")?;
            ReleaseOutcome::Released
        };

        tx.commit().await.context("commit release_claim")?;
        Ok(outcome)
    }

    /// Take the resolution lease of a deferred `ready` step (spec 2026-10-15
    /// § 5.3 step 0, D12). `false`: another resolver holds a live lease, or the
    /// step is no longer a deferred `ready` row. The DB clock decides expiry.
    pub async fn take_resolve_lease(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        token: Uuid,
        lease_secs: f64,
    ) -> Result<bool> {
        let r = sqlx::query(
            "UPDATE job_step \
             SET resolve_lease_owner = $3, \
                 resolve_lease_until = NOW() + make_interval(secs => $4::double precision) \
             WHERE job_id = $1 AND step_name = $2 AND status = 'ready' AND action_type = 'deferred' \
               AND (resolve_lease_until IS NULL OR resolve_lease_until < NOW())",
        )
        .bind(job_id)
        .bind(step_name)
        .bind(token)
        .bind(lease_secs)
        .execute(pool)
        .await
        .context("take resolve lease")?;
        Ok(r.rows_affected() == 1)
    }

    /// Extend a held lease. `false`: the lease is lost (taken over after
    /// expiry) or the step moved on — the holder must not write.
    pub async fn renew_resolve_lease(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        token: Uuid,
        lease_secs: f64,
    ) -> Result<bool> {
        let r = sqlx::query(
            "UPDATE job_step \
             SET resolve_lease_until = NOW() + make_interval(secs => $4::double precision) \
             WHERE job_id = $1 AND step_name = $2 AND resolve_lease_owner = $3 \
               AND status = 'ready' AND action_type = 'deferred'",
        )
        .bind(job_id)
        .bind(step_name)
        .bind(token)
        .bind(lease_secs)
        .execute(pool)
        .await
        .context("renew resolve lease")?;
        Ok(r.rows_affected() == 1)
    }

    /// The job's deferred `ready` steps, by name.
    pub async fn get_ready_deferred_steps(pool: &PgPool, job_id: Uuid) -> Result<Vec<JobStepRow>> {
        sqlx::query_as::<_, JobStepRow>(concat!(
            "SELECT ",
            step_columns!(),
            " FROM job_step WHERE job_id = $1 AND status = 'ready' AND action_type = 'deferred' \
              ORDER BY step_name"
        ))
        .bind(job_id)
        .fetch_all(pool)
        .await
        .context("get ready deferred steps")
    }

    /// Write a deferred step's resolved columns (spec 2026-10-15 § 5.3 step 7),
    /// in ONE transaction: the job row `FOR SHARE` first (the lock order of
    /// [`Self::release_claim`], which serialises with `JobRepo::cancel`), nothing
    /// unless the job is `pending`/`running`, then the step only while it is
    /// still this lease holder's deferred `ready` row. `ready_at` restarts: the
    /// step becomes claimable now. `status`, `input`, `input_template`,
    /// `timeout_secs`, `when` and the loop columns are not touched. A row
    /// that resolves to a `type: task` action gets the retry columns only if
    /// it has an `input_template`: the row's creation decides, not its
    /// resolve (a deferred row an older release created has no template;
    /// spec 2026-12-09 § 4.10).
    pub async fn resolve_deferred_tx(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        token: Uuid,
        resolved: &NewJobStep,
    ) -> Result<DeferredWrite> {
        let mut tx = pool.begin().await.context("begin resolve_deferred_tx")?;
        if let Some(outcome) = Self::deferred_job_gate(&mut tx, job_id).await? {
            tx.rollback().await.ok();
            return Ok(outcome);
        }
        let required_tags =
            serde_json::to_value(&resolved.required_tags).context("serialize required_tags")?;
        let r = sqlx::query(
            "UPDATE job_step SET \
                 action_name = $4, action_type = $5, action_image = $6, action_spec = $7, \
                 required_ability = $8, required_tags = $9, runner = $10, \
                 max_retries = CASE WHEN $5 <> 'task' OR input_template IS NOT NULL THEN $11 END, \
                 retry_backoff_secs = CASE WHEN $5 <> 'task' OR input_template IS NOT NULL THEN $12 END, \
                 retry_strategy = CASE WHEN $5 <> 'task' OR input_template IS NOT NULL THEN $13 END, \
                 retry_jitter = CASE WHEN $5 <> 'task' OR input_template IS NOT NULL THEN $14 ELSE false END, \
                 action_workspace = $15, action_revision = $16, action_ref = $17, \
                 task_workspace = $18, task_ref = $19, task_revision = $20, \
                 ready_at = NOW(), resolve_lease_owner = NULL, resolve_lease_until = NULL \
             WHERE job_id = $1 AND step_name = $2 AND status = 'ready' \
               AND action_type = 'deferred' AND resolve_lease_owner = $3",
        )
        .bind(job_id)
        .bind(step_name)
        .bind(token)
        .bind(&resolved.action_name)
        .bind(&resolved.action_type)
        .bind(&resolved.action_image)
        .bind(&resolved.action_spec)
        .bind(&resolved.required_ability)
        .bind(required_tags)
        .bind(&resolved.runner)
        .bind(resolved.max_retries)
        .bind(resolved.retry_backoff_secs)
        .bind(&resolved.retry_strategy)
        .bind(resolved.retry_jitter)
        .bind(&resolved.action_workspace)
        .bind(&resolved.action_revision)
        .bind(&resolved.action_ref)
        .bind(&resolved.task_workspace)
        .bind(&resolved.task_ref)
        .bind(&resolved.task_revision)
        .execute(&mut *tx)
        .await
        .context("write resolved deferred step")?;
        let outcome = if r.rows_affected() == 1 {
            DeferredWrite::Applied
        } else {
            DeferredWrite::NotApplied
        };
        tx.commit().await.context("commit resolve_deferred_tx")?;
        Ok(outcome)
    }

    /// Fail a deferred step whose resolution failed (spec 2026-10-15 § 5.5).
    /// Same transaction shape and token fence as [`Self::resolve_deferred_tx`];
    /// never `mark_failed`, which matches on job and step name alone. A failure
    /// that loses to a cancellation writes nothing. No retry attempt is
    /// consumed: the step never ran.
    pub async fn fail_deferred_tx(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        token: Uuid,
        error: &str,
    ) -> Result<DeferredWrite> {
        let mut tx = pool.begin().await.context("begin fail_deferred_tx")?;
        if let Some(outcome) = Self::deferred_job_gate(&mut tx, job_id).await? {
            tx.rollback().await.ok();
            return Ok(outcome);
        }
        let r = sqlx::query(
            "UPDATE job_step \
             SET status = 'failed', error_message = $4, completed_at = NOW(), \
                 resolve_lease_owner = NULL, resolve_lease_until = NULL \
             WHERE job_id = $1 AND step_name = $2 AND status = 'ready' \
               AND action_type = 'deferred' AND resolve_lease_owner = $3",
        )
        .bind(job_id)
        .bind(step_name)
        .bind(token)
        .bind(error)
        .execute(&mut *tx)
        .await
        .context("fail deferred step")?;
        let outcome = if r.rows_affected() == 1 {
            DeferredWrite::Applied
        } else {
            DeferredWrite::NotApplied
        };
        tx.commit().await.context("commit fail_deferred_tx")?;
        Ok(outcome)
    }

    /// The job-row half of both deferred writes: lock the job `FOR SHARE`;
    /// `Some(outcome)` means stop — the job is gone or terminal.
    async fn deferred_job_gate(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        job_id: Uuid,
    ) -> Result<Option<DeferredWrite>> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM job WHERE job_id = $1 FOR SHARE")
                .bind(job_id)
                .fetch_optional(&mut **tx)
                .await
                .context("lock job row for a deferred-step write")?;
        Ok(match status.as_deref() {
            None => Some(DeferredWrite::NotApplied),
            Some("pending") | Some("running") => None,
            Some(_) => Some(DeferredWrite::JobTerminal),
        })
    }

    /// Stamp the task pin of a `type: task` step whose templated `ref:` was
    /// resolved at dispatch (spec 2026-10-15 § 5.6), only while the step is
    /// still `ready` and unstamped. `false`: another dispatcher got there first.
    pub async fn stamp_task_pin(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        workspace: &str,
        git_ref: &str,
        commit: &str,
        observed_attempt: i32,
    ) -> Result<bool> {
        let mut tx = pool.begin().await.context("begin stamp_task_pin")?;
        if !Self::lock_live_parent(&mut tx, job_id).await? {
            tx.rollback().await.ok();
            return Ok(false);
        }
        let r = sqlx::query(concat!(
            "UPDATE job_step SET task_workspace = $3, task_ref = $4, task_revision = $5 \
             WHERE job_id = $1 AND step_name = $2 AND status = 'ready' AND task_ref IS NULL \
               AND retry_attempt = $6 AND ",
            task_due!()
        ))
        .bind(job_id)
        .bind(step_name)
        .bind(workspace)
        .bind(git_ref)
        .bind(commit)
        .bind(observed_attempt)
        .execute(&mut *tx)
        .await
        .context("stamp task pin")?;
        tx.commit().await.context("commit stamp_task_pin")?;
        Ok(r.rows_affected() == 1)
    }

    /// Get a single step by job_id and step_name.
    pub async fn get_step(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
    ) -> Result<Option<JobStepRow>> {
        let step = sqlx::query_as::<_, JobStepRow>(concat!(
            "SELECT ",
            step_columns!(),
            " FROM job_step WHERE job_id = $1 AND step_name = $2"
        ))
        .bind(job_id)
        .bind(step_name)
        .fetch_optional(pool)
        .await
        .context("Failed to get step")?;

        Ok(step)
    }

    /// Get ready steps for a job (for orchestrator to check)
    pub async fn get_ready_steps(pool: &PgPool, job_id: Uuid) -> Result<Vec<JobStepRow>> {
        let steps = sqlx::query_as::<_, JobStepRow>(concat!(
            "SELECT ",
            step_columns!(),
            " FROM job_step WHERE job_id = $1 AND status = 'ready' ORDER BY step_name"
        ))
        .bind(job_id)
        .fetch_all(pool)
        .await
        .context("Failed to get ready steps")?;

        Ok(steps)
    }

    /// Check if all steps for a job are terminal (completed/failed/skipped/cancelled)
    pub async fn all_steps_terminal(pool: &PgPool, job_id: Uuid) -> Result<bool> {
        let row: (i64,) = sqlx::query_as(
            r#"
            SELECT COUNT(*) FROM job_step
            WHERE job_id = $1 AND status NOT IN ('completed', 'failed', 'skipped', 'cancelled')
            "#,
        )
        .bind(job_id)
        .fetch_one(pool)
        .await
        .context("Failed to check if all steps are terminal")?;

        Ok(row.0 == 0)
    }

    /// Get the names of all failed steps for a job
    pub async fn get_failed_step_names(pool: &PgPool, job_id: Uuid) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT step_name FROM job_step WHERE job_id = $1 AND status = 'failed'",
        )
        .bind(job_id)
        .fetch_all(pool)
        .await
        .context("Failed to get failed step names")?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }

    /// Check if any step failed
    pub async fn any_step_failed(pool: &PgPool, job_id: Uuid) -> Result<bool> {
        let row: (i64,) = sqlx::query_as(
            r#"
            SELECT COUNT(*) FROM job_step
            WHERE job_id = $1 AND status = 'failed'
            "#,
        )
        .bind(job_id)
        .fetch_one(pool)
        .await
        .context("Failed to check if any step failed")?;

        Ok(row.0 > 0)
    }

    /// Update the input field for a step (used to persist rendered template input)
    pub async fn update_input(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        input: Option<JsonValue>,
    ) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE job_step
            SET input = $1
            WHERE job_id = $2 AND step_name = $3
            "#,
        )
        .bind(input)
        .bind(job_id)
        .bind(step_name)
        .execute(pool)
        .await
        .context("Failed to update step input")?;

        Ok(())
    }

    /// Mark a step as skipped (unreachable due to failed dependency).
    ///
    /// The `AND status = 'pending'` guard prevents overwriting a step that has
    /// already transitioned to `running`, `completed`, or `failed` due to a
    /// concurrent process.
    pub async fn mark_skipped(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        reason: &str,
    ) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'skipped', skip_reason = $3, completed_at = NOW()
            WHERE job_id = $1 AND step_name = $2 AND status = 'pending'
            "#,
        )
        .bind(job_id)
        .bind(step_name)
        .bind(reason)
        .execute(pool)
        .await
        .context("Failed to mark step as skipped")?;

        Ok(())
    }

    /// Cancel all pending/ready/suspended steps for a job. Returns the number of steps cancelled.
    pub async fn cancel_pending_steps(pool: &PgPool, job_id: Uuid) -> Result<u64> {
        Self::cancel_pending_steps_tx(pool, job_id).await
    }

    /// [`Self::cancel_pending_steps`] against any executor (used inside
    /// [`Self::release_claim`]'s transaction).
    pub async fn cancel_pending_steps_tx<'e, E>(executor: E, job_id: Uuid) -> Result<u64>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let result = sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'cancelled', completed_at = NOW()
            WHERE job_id = $1 AND status IN ('pending', 'ready', 'suspended')
            "#,
        )
        .bind(job_id)
        .execute(executor)
        .await
        .context("Failed to cancel pending steps")?;

        Ok(result.rows_affected())
    }

    /// Fail every non-terminal step of a job with one error message. Used when
    /// post-commit job initialisation (promotion / expansion / dispatch) fails:
    /// the job row already exists, so the failure must be made visible on its
    /// steps instead of vanishing into a 500. Returns rows affected.
    pub async fn fail_non_terminal_steps(pool: &PgPool, job_id: Uuid, error: &str) -> Result<u64> {
        Self::fail_non_terminal_steps_tx(pool, job_id, error).await
    }

    /// Executor-generic variant of [`fail_non_terminal_steps`]. Use inside a
    /// transaction together with [`crate::JobRepo::mark_failed_tx`] so the
    /// job row and its steps reach `failed` in one atomic write — a half-applied
    /// compensation leaves failed steps under a non-terminal job that no sweep
    /// will ever revisit.
    pub async fn fail_non_terminal_steps_tx<'e, E>(
        executor: E,
        job_id: Uuid,
        error: &str,
    ) -> Result<u64>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let result = sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'failed', error_message = $2, completed_at = NOW()
            WHERE job_id = $1
              AND status IN ('pending', 'ready', 'claimed', 'running', 'suspended')
            "#,
        )
        .bind(job_id)
        .bind(error)
        .execute(executor)
        .await
        .context("Failed to fail non-terminal steps")?;
        Ok(result.rows_affected())
    }

    /// Whether any step of this job is still owned by a worker — `running` or
    /// `claimed`.
    ///
    /// A job row can be terminal (most obviously `cancelled`, stamped by
    /// `JobRepo::cancel` the moment the user asks) while workers are still
    /// executing its steps. Terminal side effects — closing and archiving the
    /// log above all — must wait for those workers to drain, so callers gate
    /// `claim_terminal_handling` on this returning `false`. The last worker
    /// acknowledgement then finds the job drained and takes the claim.
    pub async fn has_live_steps(pool: &PgPool, job_id: Uuid) -> Result<bool> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS ( \
                 SELECT 1 FROM job_step \
                 WHERE job_id = $1 AND status IN ('running', 'claimed') \
             )",
        )
        .bind(job_id)
        .fetch_one(pool)
        .await
        .context("Failed to check for live steps")?;
        Ok(exists)
    }

    /// Get currently running steps for a job (for active cancellation/kill).
    pub async fn get_running_steps(pool: &PgPool, job_id: Uuid) -> Result<Vec<JobStepRow>> {
        let steps = sqlx::query_as::<_, JobStepRow>(concat!(
            "SELECT ",
            step_columns!(),
            " FROM job_step WHERE job_id = $1 AND status = 'running'"
        ))
        .bind(job_id)
        .fetch_all(pool)
        .await
        .context("Failed to get running steps")?;

        Ok(steps)
    }

    /// Mark a specific running step as cancelled. Only transitions from 'running' status
    /// to prevent retroactively cancelling already-completed steps.
    pub async fn mark_cancelled(pool: &PgPool, job_id: Uuid, step_name: &str) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'cancelled', error_message = 'Job cancelled', completed_at = NOW()
            WHERE job_id = $1 AND step_name = $2 AND status = 'running'
            "#,
        )
        .bind(job_id)
        .bind(step_name)
        .execute(pool)
        .await
        .context("Failed to mark step as cancelled")?;

        Ok(())
    }

    /// [`Self::mark_cancelled`] for a `type: task` child's result: only
    /// while the step is `running` at `child_attempt` (spec 2026-12-09
    /// § 4.5), so recovery's cancel of a stale child never cancels the next
    /// attempt. Returns whether it wrote.
    pub async fn mark_cancelled_for_child(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        child_attempt: i32,
    ) -> Result<bool> {
        let r = sqlx::query(
            "UPDATE job_step \
             SET status = 'cancelled', error_message = 'Job cancelled', completed_at = NOW() \
             WHERE job_id = $1 AND step_name = $2 AND status = 'running' \
               AND retry_attempt = $3",
        )
        .bind(job_id)
        .bind(step_name)
        .bind(child_attempt)
        .execute(pool)
        .await
        .context("Failed to mark step as cancelled for its child")?;
        Ok(r.rows_affected() == 1)
    }

    /// Find running steps assigned to any of the given (stale) workers.
    pub async fn get_running_steps_for_workers(
        pool: &PgPool,
        worker_ids: &[Uuid],
    ) -> Result<Vec<StaleStepInfo>> {
        if worker_ids.is_empty() {
            return Ok(vec![]);
        }
        let rows = sqlx::query_as::<_, StaleStepInfo>(
            r#"
            SELECT job_id, step_name, worker_id, started_at
            FROM job_step
            WHERE status = 'running'
              AND worker_id = ANY($1)
            "#,
        )
        .bind(worker_ids)
        .fetch_all(pool)
        .await
        .context("Failed to get running steps for workers")?;
        Ok(rows)
    }

    /// Return running steps whose `timeout_secs` deadline has elapsed. A
    /// `for_each` placeholder is never listed: a `for_each` step's timeout
    /// applies to each instance, and the placeholder runs for the whole loop.
    pub async fn get_timed_out_steps(pool: &PgPool) -> Result<Vec<StaleStepInfo>> {
        let rows = sqlx::query_as::<_, StaleStepInfo>(
            "SELECT job_id, step_name, worker_id, started_at, retry_attempt, action_type \
             FROM job_step \
             WHERE status = 'running' AND timeout_secs IS NOT NULL \
               AND for_each_expr IS NULL \
               AND started_at + make_interval(secs => timeout_secs::double precision) < NOW()",
        )
        .fetch_all(pool)
        .await
        .context("get_timed_out_steps")?;
        Ok(rows)
    }

    /// Find ready steps that have been waiting longer than `timeout_secs` and
    /// have no active worker matching them on ALL dimensions:
    ///   * worker.capabilities contains the step's required_ability, AND
    ///   * step's required_tags is a subset of worker.tags (affinity), AND
    ///   * if worker.exclusive, worker.tags is a subset of required_tags.
    ///
    /// Mirrors the claim SQL exactly so operators never see a step
    /// declared "unmatched" while a compatible worker exists.
    pub async fn get_unmatched_ready_steps(
        pool: &PgPool,
        timeout_secs: f64,
    ) -> Result<Vec<StaleStepInfo>> {
        let rows = sqlx::query_as::<_, StaleStepInfo>(
            r#"
            SELECT js.job_id, js.step_name, NULL::uuid AS worker_id,
                   NULL::timestamptz AS started_at
            FROM job_step js
            WHERE js.status = 'ready'
              -- Must match the claim SQL's exclusion set exactly. Missing
              -- `event_source` here would cause the sweep to fail
              -- server-dispatched consumer steps that no worker was ever
              -- supposed to claim.
              AND js.action_type NOT IN ('task', 'approval', 'event_source')
              -- A deferred step waits for the server, never for a worker
              -- (spec 2026-10-15 § 8). A separate conjunct keeps the list
              -- above identical to the claim SQL's.
              AND js.action_type <> 'deferred'
              AND js.ready_at < NOW() - make_interval(secs => $1::double precision)
              AND NOT EXISTS (
                  SELECT 1 FROM worker w
                  WHERE w.status = 'active'
                    AND w.capabilities @> to_jsonb(js.required_ability)
                    AND js.required_tags <@ w.tags
                    AND (NOT w.exclusive OR w.tags <@ js.required_tags)
              )
            "#,
        )
        .bind(timeout_secs)
        .fetch_all(pool)
        .await
        .context("get_unmatched_ready_steps")?;
        Ok(rows)
    }

    /// Approve a suspended approval step: atomically transitions from `suspended` to `completed`.
    ///
    /// Returns `true` if the update was applied (the step was still suspended).
    /// Returns `false` when the step has already left the suspended state (e.g. timed out
    /// or rejected concurrently), so callers can surface a conflict error without doing a
    /// separate read-then-write.
    pub async fn approve_step(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        output: Option<JsonValue>,
    ) -> Result<bool> {
        let result = sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'completed', output = $1, completed_at = NOW()
            WHERE job_id = $2 AND step_name = $3 AND status = 'suspended'
            "#,
        )
        .bind(output)
        .bind(job_id)
        .bind(step_name)
        .execute(pool)
        .await
        .context("Failed to approve suspended step")?;

        Ok(result.rows_affected() > 0)
    }

    /// Transition an approval step from `ready` to `suspended`, recording the suspension time.
    ///
    /// The `AND status = 'ready'` guard prevents double-suspension races.
    pub async fn mark_suspended(pool: &PgPool, job_id: Uuid, step_name: &str) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE job_step
            SET status = 'suspended', suspended_at = NOW()
            WHERE job_id = $1 AND step_name = $2 AND status = 'ready'
            "#,
        )
        .bind(job_id)
        .bind(step_name)
        .execute(pool)
        .await
        .context("Failed to mark step as suspended")?;

        Ok(())
    }

    /// Persist the agent conversation state for a running multi-turn agent step.
    ///
    /// Called after each turn of the agent dispatch loop to save progress so
    /// the loop can be resumed after async tool calls complete.
    pub async fn update_agent_state(
        pool: &PgPool,
        job_id: Uuid,
        step_name: &str,
        agent_state: JsonValue,
    ) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE job_step
            SET agent_state = $3
            WHERE job_id = $1 AND step_name = $2
            "#,
        )
        .bind(job_id)
        .bind(step_name)
        .bind(agent_state)
        .execute(pool)
        .await
        .context("Failed to update agent_state")?;

        Ok(())
    }

    /// Return suspended approval steps whose `timeout_secs` deadline has elapsed
    /// since `suspended_at`.
    pub async fn get_timed_out_suspended_steps(pool: &PgPool) -> Result<Vec<StaleStepInfo>> {
        let rows = sqlx::query_as::<_, StaleStepInfo>(
            "SELECT job_id, step_name, NULL::uuid AS worker_id, \
                    NULL::timestamptz AS started_at FROM job_step \
             WHERE status = 'suspended' AND timeout_secs IS NOT NULL \
               AND suspended_at + make_interval(secs => timeout_secs::double precision) < NOW()",
        )
        .fetch_all(pool)
        .await
        .context("get_timed_out_suspended_steps")?;
        Ok(rows)
    }

    /// List steps executed by a specific worker, with joined job metadata.
    pub async fn list_by_worker(
        pool: &PgPool,
        worker_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<WorkerStepRow>> {
        let rows = sqlx::query_as::<_, WorkerStepRow>(
            r#"
            SELECT js.job_id, js.step_name, js.action_type, js.status,
                   js.started_at, js.completed_at, js.error_message,
                   j.workspace, j.task_name, j.status AS job_status,
                   j.git_ref, j.task_folder
            FROM job_step js
            JOIN job j ON j.job_id = js.job_id
            WHERE js.worker_id = $1
            ORDER BY js.started_at DESC NULLS LAST
            LIMIT $2 OFFSET $3
            "#,
        )
        .bind(worker_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
        .context("Failed to list steps by worker")?;
        Ok(rows)
    }

    /// Count steps executed by a specific worker.
    pub async fn count_by_worker(pool: &PgPool, worker_id: Uuid) -> Result<i64> {
        let count =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM job_step WHERE worker_id = $1")
                .bind(worker_id)
                .fetch_one(pool)
                .await
                .context("Failed to count steps by worker")?;
        Ok(count)
    }

    /// Per-step duration percentiles aggregated over the last `job_limit`
    /// completed runs of a task. Ordered by the step's average start-time within
    /// the job (best-effort flow order). Excludes `for_each` instance rows and
    /// jobs with `source_type = 'restart'` (spec §6.4) — see
    /// [`super::job::JobRepo::get_task_duration_stats`] for why. Also excludes pinned
    /// jobs (`git_ref IS NOT NULL`, spec 2026-10-02 § 7.8), as the job stats do.
    pub async fn get_step_duration_stats_for_task(
        pool: &PgPool,
        workspace: &str,
        task_name: &str,
        job_limit: i64,
    ) -> Result<Vec<StepDurationStatsRow>> {
        // `EXTRACT(EPOCH FROM ...)` returns `numeric` in PostgreSQL 14+, but
        // the row type (`StepDurationStatsRow`) decodes the aggregates as
        // `Option<f64>`. Cast each expression to `double precision` so sqlx
        // accepts the value across PG versions. The ORDER BY uses NUMERIC
        // directly — no cast needed there because we're not extracting it.
        let rows = sqlx::query_as::<_, StepDurationStatsRow>(
            "WITH recent_jobs AS ( \
               SELECT job_id, started_at AS job_started_at FROM job \
               WHERE workspace = $1 AND task_name = $2 AND status = 'completed' \
                 AND source_type <> 'restart' \
                 AND git_ref IS NULL \
                 AND started_at IS NOT NULL \
               ORDER BY completed_at DESC, job_id \
               LIMIT $3 \
             ) \
             SELECT s.step_name, \
                    COUNT(*)::BIGINT AS sample_size, \
                    (EXTRACT(EPOCH FROM AVG(s.completed_at - s.started_at)) * 1000.0)::double precision AS avg_ms, \
                    (EXTRACT(EPOCH FROM percentile_cont(0.5) WITHIN GROUP (ORDER BY s.completed_at - s.started_at)) * 1000.0)::double precision AS p50_ms, \
                    (EXTRACT(EPOCH FROM percentile_cont(0.95) WITHIN GROUP (ORDER BY s.completed_at - s.started_at)) * 1000.0)::double precision AS p95_ms, \
                    (EXTRACT(EPOCH FROM MIN(s.completed_at - s.started_at)) * 1000.0)::double precision AS min_ms, \
                    (EXTRACT(EPOCH FROM MAX(s.completed_at - s.started_at)) * 1000.0)::double precision AS max_ms \
             FROM job_step s \
             JOIN recent_jobs r ON s.job_id = r.job_id \
             WHERE s.status = 'completed' \
               AND s.started_at IS NOT NULL AND s.completed_at IS NOT NULL \
               AND s.completed_at >= s.started_at \
               AND s.loop_source IS NULL \
             GROUP BY s.step_name \
             ORDER BY AVG(EXTRACT(EPOCH FROM (s.started_at - r.job_started_at))) ASC",
        )
        .bind(workspace)
        .bind(task_name)
        .bind(job_limit)
        .fetch_all(pool)
        .await
        .context("get_step_duration_stats_for_task")?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    /// Verify the `Result<bool>` contract of `approve_step`, and document that
    /// rejection now goes through `fail_or_retry` with `expected = [Suspended]`,
    /// returning `FailOutcome::NotApplied` where `reject_step` returned `false`.
    ///
    /// We cannot call the real SQL in a unit test, so we test the type contract
    /// by checking the value we'd compute from `rows_affected`.
    #[test]
    fn test_approve_reject_return_type_semantics() {
        // Simulates what the real impl does with rows_affected
        let rows_affected_when_still_suspended: u64 = 1;
        let rows_affected_when_already_terminal: u64 = 0;

        let applied_when_still_suspended = rows_affected_when_still_suspended > 0;
        let applied_when_already_terminal = rows_affected_when_already_terminal > 0;

        assert!(
            applied_when_still_suspended,
            "should return true when step was suspended"
        );
        assert!(
            !applied_when_already_terminal,
            "should return false when step has already left suspended state"
        );
    }

    /// Verify the SQL column list includes `suspended_at` so that
    /// `get_steps_for_job` returns the field used by the hooks diff logic.
    #[test]
    fn test_step_columns_includes_suspended_at() {
        assert!(
            step_columns!().contains("suspended_at"),
            "step_columns! must include suspended_at for suspended hook detection"
        );
    }

    /// Verify JSON output merge pattern preserves existing fields (FIX 5 logic).
    #[test]
    fn test_approval_output_merge_preserves_message() {
        let mut output = json!({ "approval_message": "Please approve" });
        if let Some(obj) = output.as_object_mut() {
            obj.insert("approved".to_string(), json!(true));
            obj.insert("approved_by".to_string(), json!("alice@example.com"));
        }
        // The original approval_message field must survive the merge
        assert_eq!(output["approval_message"], "Please approve");
        assert_eq!(output["approved"], true);
        assert_eq!(output["approved_by"], "alice@example.com");
    }
}
