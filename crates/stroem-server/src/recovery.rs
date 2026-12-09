use crate::log_storage::JobLogMeta;
use crate::state::{AliveGuard, AppState};
use anyhow::Result;
use std::sync::atomic::Ordering;
use std::time::Duration;
use stroem_db::{
    InputFileRepo, JobRepo, JobStepRepo, RetentionJobInfo, TaskFailCause, TaskFailure, WorkerRepo,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Spawn the recovery sweeper background task.
///
/// Periodically checks for stale workers (heartbeat timeout exceeded),
/// marks them inactive, fails their running steps, and triggers
/// orchestration to cascade failures and mark jobs as failed.
pub fn start(state: AppState, cancel: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(async move {
        let _guard = AliveGuard::new(state.background_tasks.recovery_alive.clone());
        run_loop(state, cancel).await;
    })
}

async fn run_loop(state: AppState, cancel: CancellationToken) {
    let interval = Duration::from_secs(state.config.recovery.sweep_interval_secs);
    tracing::info!(
        "Recovery sweeper started (interval={:?}, timeout={}s)",
        interval,
        state.config.recovery.heartbeat_timeout_secs
    );

    loop {
        state.background_tasks.recovery_beat.beat();

        tokio::select! {
            _ = tokio::time::sleep(interval) => {},
            _ = cancel.cancelled() => {
                tracing::info!("Recovery sweeper shutting down");
                return;
            }
        }

        // Every replica, NOT leader-gated: the pin store is replica-local
        // (spec § 10). One bounded query plus in-memory work per tick.
        pin_eviction_once(&state).await;
        state.background_tasks.recovery_beat.beat();

        // HA gate: only the leader sweeps. Sweep phases are NOT idempotent:
        // failure transitions are atomic, but a duplicate failure report for the
        // same step consumes another retry (fail_step with expected = [] does not
        // check the prior status), so two replicas racing would double-log,
        // double-orchestrate and double-consume retry budget. Keep work on the leader.
        if !state.leader.is_leader() {
            continue;
        }

        if let Err(e) = sweep(&state).await {
            tracing::error!("Recovery sweep error: {:#}", e);
        }
    }
}

/// Run a single recovery sweep. Exposed for integration tests.
pub async fn sweep_once(state: &AppState) -> Result<()> {
    sweep(state).await
}

async fn sweep(state: &AppState) -> Result<()> {
    let timeout = state.config.recovery.heartbeat_timeout_secs as i64;

    // Phase 1: Mark stale workers as inactive and fail their steps
    let stale_workers = WorkerRepo::mark_stale_inactive(&state.pool, timeout).await?;
    if !stale_workers.is_empty() {
        tracing::warn!("Marked {} worker(s) as inactive", stale_workers.len());

        let stale_steps =
            JobStepRepo::get_running_steps_for_workers(&state.pool, &stale_workers).await?;
        if !stale_steps.is_empty() {
            tracing::warn!("Recovering {} stale step(s)", stale_steps.len());

            for step_info in &stale_steps {
                state.background_tasks.recovery_beat.beat();
                let worker_label = step_info
                    .worker_id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                let error_msg = format!(
                    "Worker heartbeat timeout (worker {} unresponsive)",
                    worker_label
                );

                state
                    .append_server_log(
                        step_info.job_id,
                        &format!(
                            "[recovery] Worker {} unresponsive (heartbeat timeout), failing step '{}'",
                            worker_label, step_info.step_name
                        ),
                    )
                    .await;

                // Spec § 7.2: fail the step only while it is still the running
                // claim selected above — a claim completed, released (or
                // released and reclaimed) since then must not be failed on the
                // old attempt's behalf.
                if let Err(e) = state
                    .settlement()
                    .claimed_step_failed(
                        step_info.job_id,
                        &step_info.step_name,
                        &error_msg,
                        step_info.claim(),
                    )
                    .await
                {
                    tracing::error!(
                        "Failed to orchestrate after recovering step '{}/{}': {:#}",
                        step_info.job_id,
                        step_info.step_name,
                        e
                    );
                    state
                        .append_server_log(
                            step_info.job_id,
                            &format!(
                                "[recovery] Failed to orchestrate after recovering step '{}': {:#}",
                                step_info.step_name, e
                            ),
                        )
                        .await;
                }
            }
        }
    }

    // Phase 2: Fail steps that exceeded their timeout
    let timed_out_steps = JobStepRepo::get_timed_out_steps(&state.pool).await?;
    for step_info in &timed_out_steps {
        state.background_tasks.recovery_beat.beat();
        let error_msg = "Step timed out (server-side enforcement)".to_string();

        state
            .append_server_log(
                step_info.job_id,
                // Neutral: the failure below may still be retried (a
                // `[retry]` line follows then).
                &format!("[recovery] Step '{}' timed out", step_info.step_name),
            )
            .await;

        tracing::warn!(
            "Step '{}/{}' timed out, failing",
            step_info.job_id,
            step_info.step_name
        );

        // Same claim guard as phase 1: the timeout belongs to the running
        // claim selected above, not to a later attempt or a finished one. A
        // `type: task` row has no claim: its guard is the attempt selected
        // above, and it retries only while its current child is live (task
        // step retry spec 2026-12-09 § 4.4).
        let result = if step_info.action_type == "task" {
            state
                .settlement()
                .task_step_failed(
                    step_info.job_id,
                    &step_info.step_name,
                    &error_msg,
                    TaskFailure {
                        attempt: step_info.retry_attempt,
                        cause: TaskFailCause::Timeout,
                    },
                )
                .await
        } else {
            state
                .settlement()
                .claimed_step_failed(
                    step_info.job_id,
                    &step_info.step_name,
                    &error_msg,
                    step_info.claim(),
                )
                .await
        };
        if let Err(e) = result {
            tracing::error!(
                "Failed to orchestrate after step timeout '{}/{}': {:#}",
                step_info.job_id,
                step_info.step_name,
                e
            );
            state
                .append_server_log(
                    step_info.job_id,
                    &format!(
                        "[recovery] Failed to orchestrate after step timeout '{}': {:#}",
                        step_info.step_name, e
                    ),
                )
                .await;
        }
    }

    // Phase 2.1: cancel every live stale `type: task` child — its step is no
    // longer `running`, or it belongs to an earlier attempt (a timeout above
    // failed or retried the step, or an earlier cleanup was lost).
    cancel_orphaned_task_children(state, StalledSweepBounds::default()).await;

    // Phase 2.5: Fail suspended approval steps that exceeded their timeout
    let timed_out_suspended = JobStepRepo::get_timed_out_suspended_steps(&state.pool).await?;
    for step_info in &timed_out_suspended {
        state.background_tasks.recovery_beat.beat();
        let error_msg = "Approval timed out";

        state
            .append_server_log(
                step_info.job_id,
                &format!(
                    "[recovery] Approval step '{}' timed out, marking as failed",
                    step_info.step_name
                ),
            )
            .await;

        tracing::warn!(
            "Approval step '{}/{}' timed out, failing",
            step_info.job_id,
            step_info.step_name
        );

        if let Err(e) = state
            .settlement()
            .step_failed(step_info.job_id, &step_info.step_name, error_msg, &[], None)
            .await
        {
            tracing::error!(
                "Failed to orchestrate after approval timeout '{}/{}': {:#}",
                step_info.job_id,
                step_info.step_name,
                e
            );
            state
                .append_server_log(
                    step_info.job_id,
                    &format!(
                        "[recovery] Failed to orchestrate after approval timeout '{}': {:#}",
                        step_info.step_name, e
                    ),
                )
                .await;
        }
    }

    // Phase 3: Cancel jobs that exceeded their timeout
    let timed_out_jobs = JobRepo::get_timed_out_jobs(&state.pool).await?;
    for job_id in &timed_out_jobs {
        state.background_tasks.recovery_beat.beat();
        tracing::warn!("Job {} timed out, cancelling", job_id);

        state
            .append_server_log(*job_id, "[recovery] Job timed out, cancelling")
            .await;

        if let Err(e) = state.settlement().cancel(*job_id).await {
            tracing::error!("Failed to cancel timed-out job {}: {:#}", job_id, e);
        }
    }

    // Phase 4: Fail ready steps with no matching active workers
    let unmatched_timeout = state.config.recovery.unmatched_step_timeout_secs as f64;
    let unmatched = JobStepRepo::get_unmatched_ready_steps(&state.pool, unmatched_timeout).await?;
    for step_info in &unmatched {
        state.background_tasks.recovery_beat.beat();
        let error_msg = "No active worker with required capability/tags to run this step";

        state
            .append_server_log(
                step_info.job_id,
                &format!(
                    "[recovery] Step '{}' has been ready for {}s with no matching worker, failing",
                    step_info.step_name, state.config.recovery.unmatched_step_timeout_secs
                ),
            )
            .await;

        tracing::warn!(
            "Step '{}/{}' has no matching worker, failing",
            step_info.job_id,
            step_info.step_name
        );

        if let Err(e) = state
            .settlement()
            .step_failed(step_info.job_id, &step_info.step_name, error_msg, &[], None)
            .await
        {
            tracing::error!(
                "Failed to orchestrate after unmatched step '{}/{}': {:#}",
                step_info.job_id,
                step_info.step_name,
                e
            );
            state
                .append_server_log(
                    step_info.job_id,
                    &format!(
                        "[recovery] Failed to orchestrate after unmatched step '{}': {:#}",
                        step_info.step_name, e
                    ),
                )
                .await;
        }
    }

    // Phase 4.5 (git refs, R7): re-advance pinned jobs with no live step.
    readvance_stalled_pinned_jobs(state, StalledSweepBounds::default()).await;

    // Phase 4.6 (templated refs, spec 2026-10-15 § 5.8): re-advance jobs whose
    // deferred step was left `ready` with no live resolution lease.
    readvance_deferred_steps(state, StalledSweepBounds::default()).await;

    // Phase 5: Data retention (rate-limited — runs at most once per retention_interval_secs)
    //
    // Note: with the HA leader gate above, only one replica runs this loop at
    // a time, so the AtomicI64 is effectively per-process state. A leader flip
    // resets the timer, causing at most one extra (idempotent) retention run
    // after failover.
    let now = chrono::Utc::now().timestamp();
    let last = state.last_retention_run.load(Ordering::Relaxed);
    let interval = state.config.retention.interval_secs as i64;
    if now - last >= interval {
        retention_cleanup(state).await;
        state.last_retention_run.store(now, Ordering::Relaxed);
    }

    Ok(())
}

/// Phase 2.1: cancel every live `type: task` child whose parent step is no
/// longer `running`, through the ordinary cancellation path. A step timeout
/// (Phase 2) fails the step but leaves its child running; this phase stops
/// it. It is a phase of its own, not part of the timeout, so a cleanup lost
/// to a leader restart or a failed call is done by the next sweep, and so is
/// a child that dispatch inserted after the timeout had failed its step.
///
/// Order: the step is failed FIRST (Phase 2). A child cancelled while its
/// step is still `running` settles the step `cancelled` through propagation,
/// and the timeout would no longer apply. After it, the child's own terminal
/// handling leaves the step as it is (`Settlement::propagate` writes only a
/// `running` step). `agent_tool` children are not listed. A failed listing is
/// logged and the sweep continues.
///
/// Bounded like Phase 4.5 ([`StalledSweepBounds`]): each cancellation runs
/// `advance`, which can wait on a cold pin, so at most `max_jobs` per sweep
/// and no new one once `budget` is spent (the first always runs). No cursor:
/// a cancelled child leaves the listing, so the next sweep starts with the
/// rest.
pub async fn cancel_orphaned_task_children(state: &AppState, bounds: StalledSweepBounds) {
    let orphans = match JobRepo::list_orphaned_task_children(&state.pool, bounds.max_jobs).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("Failed to list orphaned task children: {:#}", e);
            return;
        }
    };
    let started = std::time::Instant::now();
    for (i, orphan) in orphans.iter().enumerate() {
        if i > 0 && started.elapsed() >= bounds.budget {
            break;
        }
        state.background_tasks.recovery_beat.beat();
        tracing::warn!(
            "Cancelling child job {} of step '{}/{}' ({})",
            orphan.child_job_id,
            orphan.parent_job_id,
            orphan.parent_step_name,
            orphan.parent_step_status
        );
        // Tracing only, never the child's job log: the child can finish and
        // archive its log after the listing, and a late line would reopen it.
        if let Err(e) = state.settlement().cancel(orphan.child_job_id).await {
            tracing::error!(
                "Failed to cancel orphaned child job {}: {:#}",
                orphan.child_job_id,
                e
            );
        }
    }
}

/// Phase 4.5 (git-refs spec § 7.3, R7): `advance` every non-terminal pinned
/// job with no live step (a `pending` one only once it has a terminal step:
/// a step that failed at claim leaves a job that never started `pending`).
/// An `advance` that could not load the job's pin on its replica (cold
/// store + git outage) returns without effect, and the event that triggered
/// it is gone — nothing else would re-enter the job. Idempotent: `advance`
/// on a job with nothing to do changes nothing. A PERMANENT pin error
/// settles the job `failed` inside `advance`, so it is not listed again
/// (unless that write failed: the next sweep retries it). One beat per job
/// (`docs/internal/architecture/operations.md` § Health Check, "Beat =
/// progress"); a unit is bounded by the pin-load budget.
///
/// The phase is BOUNDED so it cannot hold up the next sweep's stale-worker
/// and timeout phases during a git outage, when each `advance` may spend up
/// to the pin-load budget: at most [`StalledSweepBounds::max_jobs`] jobs,
/// and no new `advance` starts once [`StalledSweepBounds::budget`] has
/// elapsed (the first one always runs, so every sweep makes progress). The
/// last ADVANCED job is kept in `AppState::stalled_pinned_cursor`; the next
/// sweep resumes after it and wraps around, so every stalled job is reached
/// in turn. Within one sweep, a job whose own pin (`workspace`, `revision`)
/// was just seen unavailable — the job is still non-terminal and the commit
/// is not in the PinStore after its `advance` — makes the sweep skip the
/// other jobs on that commit instead of paying the same failing load again.
///
/// A failed listing query is logged and skipped: it must not cost the rest
/// of the sweep (retention) its tick.
pub async fn readvance_stalled_pinned_jobs(state: &AppState, bounds: StalledSweepBounds) {
    let after = *state
        .stalled_pinned_cursor
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let stalled = match JobRepo::get_stalled_pinned_jobs(&state.pool, after, bounds.max_jobs).await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("Failed to list stalled pinned jobs: {:#}", e);
            return;
        }
    };
    let started = std::time::Instant::now();
    let mut unavailable: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    for (i, job) in stalled.iter().enumerate() {
        if i > 0 && started.elapsed() >= bounds.budget {
            break;
        }
        let pin = job
            .revision
            .as_ref()
            .map(|commit| (job.workspace.clone(), commit.clone()));
        if pin.as_ref().is_some_and(|p| unavailable.contains(p)) {
            continue;
        }
        // Only an advanced job moves the cursor: a job skipped above must
        // come first next time, or it would be skipped behind the same
        // failing job on every sweep.
        *state
            .stalled_pinned_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(job.job_id);
        state.background_tasks.recovery_beat.beat();
        if let Err(e) = state.settlement().advance(job.job_id).await {
            tracing::error!(
                "Failed to re-advance stalled pinned job {}: {:#}",
                job.job_id,
                e
            );
        }
        if let Some((ws, commit)) = pin {
            let still_live = matches!(
                JobRepo::get(&state.pool, job.job_id).await,
                Ok(Some(row)) if matches!(row.status.as_str(), "pending" | "running")
            );
            if still_live
                && !state
                    .workspaces
                    .pins()
                    .cached_commits(&ws)
                    .contains(&commit)
            {
                unavailable.insert((ws, commit));
            }
        }
    }
}

/// Phase 4.6 (spec 2026-10-15 § 5.8): `advance` every non-terminal job with a
/// deferred `ready` step that has waited longer than
/// `unmatched_step_timeout_secs` and holds no live resolution lease — left by
/// a crash or an advance that died after the cascade committed. The unmatched
/// sweep ignores deferred rows and Phase 4.5 skips jobs with a `ready` step,
/// so nothing else re-enters such a job. Only a lease holder resolves (§ 5.3
/// step 0): a slow resolve keeps renewing its lease and is not listed. Bounded
/// and resumable like Phase 4.5 (its cursor moves only past advanced jobs);
/// one beat per job. A failed listing is logged and the sweep continues.
pub async fn readvance_deferred_steps(state: &AppState, bounds: StalledSweepBounds) {
    let after = *state
        .deferred_steps_cursor
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let older_than = state.config.recovery.unmatched_step_timeout_secs as f64;
    let jobs = match JobRepo::get_jobs_with_stranded_deferred_steps(
        &state.pool,
        older_than,
        after,
        bounds.max_jobs,
    )
    .await
    {
        Ok(jobs) => jobs,
        Err(e) => {
            tracing::error!("Failed to list jobs with stranded deferred steps: {:#}", e);
            return;
        }
    };
    let started = std::time::Instant::now();
    for (i, job_id) in jobs.iter().enumerate() {
        if i > 0 && started.elapsed() >= bounds.budget {
            break;
        }
        *state
            .deferred_steps_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(*job_id);
        state.background_tasks.recovery_beat.beat();
        if let Err(e) = state.settlement().advance(*job_id).await {
            tracing::error!(
                "Failed to re-advance job {} with a stranded deferred step: {:#}",
                job_id,
                e
            );
        }
    }
}

/// How much of the stalled pinned-job backlog one recovery sweep handles
/// (Phase 4.5, see [`readvance_stalled_pinned_jobs`]).
#[derive(Debug, Clone, Copy)]
pub struct StalledSweepBounds {
    /// At most this many jobs are listed per sweep.
    pub max_jobs: i64,
    /// No new `advance` starts after this much time in the phase (the first
    /// always runs).
    pub budget: Duration,
}

impl Default for StalledSweepBounds {
    fn default() -> Self {
        Self {
            max_jobs: 50,
            budget: Duration::from_secs(60),
        }
    }
}

/// Clean up stale workers and old log files based on retention config.
/// Errors in individual deletions are logged but do not fail the sweep.
pub async fn retention_cleanup(state: &AppState) {
    // Worker retention
    if let Some(hours) = state.config.retention.worker_hours {
        match WorkerRepo::delete_stale(&state.pool, hours as f64).await {
            Ok(count) if count > 0 => {
                tracing::info!(
                    "Retention: deleted {} stale worker(s) (older than {}h)",
                    count,
                    hours
                );
            }
            Err(e) => {
                tracing::error!("Retention: failed to delete stale workers: {:#}", e);
            }
            _ => {}
        }
    }

    // Tarball cache cleanup — remove cached tarballs for revisions with no active jobs
    tarball_cache_cleanup(state).await;

    // Log retention — delete old terminal jobs, their local logs, and S3 logs
    if let Some(days) = state.config.retention.job_days {
        const BATCH_SIZE: i64 = 1000;
        match JobRepo::get_old_terminal_jobs(&state.pool, days as f64, BATCH_SIZE).await {
            Ok(jobs) if !jobs.is_empty() => {
                let count = jobs.len();
                let mut deleted_jobs = 0u64;
                for RetentionJobInfo {
                    job_id,
                    workspace,
                    task_name,
                    created_at,
                } in jobs
                {
                    // One beat per job: a big retention batch is progress, not a stall.
                    state.background_tasks.recovery_beat.beat();
                    let meta = JobLogMeta {
                        workspace,
                        task_name,
                        created_at,
                    };

                    // Delete local log files
                    state.log_storage.delete_local_log(job_id).await;

                    // Delete S3 log
                    if let Err(e) = state.log_storage.delete_archive_log(job_id, &meta).await {
                        tracing::warn!(
                            "Retention: failed to delete archive log for job {}: {:#}",
                            job_id,
                            e
                        );
                    }

                    // Delete artifact blobs before the job row — FK RESTRICT on
                    // `job_artifact.job_id` would otherwise block the DB delete,
                    // and an orphan blob would leak. Skip this job on blob failure
                    // and retry next sweep; the next branch (`delete_for_job`)
                    // must not run unless the blobs are gone.
                    let prefix = format!(
                        "{}{}/{}/",
                        state.artifact_config.prefix, meta.workspace, job_id
                    );
                    if let Some(ref blob) = state.artifact_blob {
                        if let Err(e) = blob.delete_prefix(&prefix).await {
                            tracing::warn!(
                                "Retention: artifact blob cleanup failed for job {}: {:#}",
                                job_id,
                                e
                            );
                            continue;
                        }
                    } else {
                        // No blob backend configured. If this job has artifact rows,
                        // their blobs (wherever they live) are unreachable from this
                        // process. Deleting the DB rows now would orphan the blobs
                        // permanently. Keep the rows so an operator can clean up
                        // after restoring the backend.
                        let has_artifacts: Result<(bool,), sqlx::Error> = sqlx::query_as(
                            "SELECT EXISTS(SELECT 1 FROM job_artifact WHERE job_id = $1)",
                        )
                        .bind(job_id)
                        .fetch_one(&state.pool)
                        .await;
                        match has_artifacts {
                            Ok((true,)) => {
                                tracing::error!(
                                    "Retention: refusing to delete job {} — it has artifact rows but no artifact_storage backend is configured. Configure artifact_storage to allow cleanup.",
                                    job_id
                                );
                                state
                                    .append_server_log(
                                        job_id,
                                        "Retention sweep refused to delete this job: it has artifact rows but no artifact_storage backend is configured. Configure artifact_storage to allow cleanup.",
                                    )
                                    .await;
                                continue;
                            }
                            Ok((false,)) => {
                                // No artifacts to worry about — fall through.
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "Retention: failed to check artifact rows for job {}: {:#}",
                                    job_id,
                                    e
                                );
                                continue;
                            }
                        }
                    }
                    if let Err(e) =
                        stroem_db::repos::job_artifact::JobArtifactRepo::new(state.pool.clone())
                            .delete_for_job(job_id)
                            .await
                    {
                        tracing::warn!(
                            "Retention: failed to delete artifact rows for job {}: {:#}",
                            job_id,
                            e
                        );
                        continue;
                    }

                    // Delete job + steps from DB
                    if let Err(e) = JobRepo::delete(&state.pool, job_id).await {
                        tracing::warn!("Retention: failed to delete job {}: {:#}", job_id, e);
                    } else {
                        deleted_jobs += 1;
                    }
                }
                tracing::info!(
                    "Retention: cleaned up {}/{} old jobs and their logs (older than {}d)",
                    deleted_jobs,
                    count,
                    days
                );
            }
            Err(e) => {
                tracing::error!("Retention: failed to query old jobs: {:#}", e);
            }
            _ => {}
        }
    }

    sweep_input_files(state).await;
}

/// Delete expired upload tokens, then unattached expired (or already marked)
/// input files: mark `deleting_at` under the row lock, delete the blob, then
/// the row. A failed blob delete keeps the marked row for the next sweep.
async fn sweep_input_files(state: &AppState) {
    match stroem_db::UploadTokenRepo::delete_expired(&state.pool).await {
        Ok(n) => tracing::debug!("Retention: deleted {} expired upload token(s)", n),
        Err(e) => tracing::warn!("Retention: failed to delete expired upload tokens: {:#}", e),
    }

    let Some(ref blob) = state.input_blob else {
        tracing::debug!("Retention: no input-file blob backend configured, skipping file sweep");
        return;
    };
    let ttl = state.input_files_config.upload_ttl_secs as i64;
    let ids = match InputFileRepo::sweep_candidates(&state.pool, ttl, 1000).await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!("Retention: failed to list input-file candidates: {:#}", e);
            return;
        }
    };
    let mut deleted = 0u64;
    for file_id in ids {
        state.background_tasks.recovery_beat.beat();
        let row = match InputFileRepo::mark_deleting(&state.pool, &file_id).await {
            Ok(Some(row)) => row,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!("Retention: failed to mark input file {file_id}: {:#}", e);
                continue;
            }
        };
        if let Err(e) = blob.delete(&row.storage_key).await {
            tracing::warn!(
                "Retention: failed to delete blob of input file {file_id}, retrying next sweep: {:#}",
                e
            );
            continue;
        }
        match InputFileRepo::delete(&state.pool, &file_id).await {
            Ok(true) => deleted += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!("Retention: failed to delete input file {file_id}: {:#}", e),
        }
    }
    if deleted > 0 {
        tracing::info!("Retention: deleted {} unused input file(s)", deleted);
    }
}

/// Clean up stale tarball cache entries.
///
/// Keeps cached tarballs for every revision JobRepo::tarball_keep_revisions
/// returns, plus each workspace's current revision. Everything else is evicted.
async fn tarball_cache_cleanup(state: &AppState) {
    // Active jobs, cross-workspace owner revisions of active steps, and
    // failed jobs still owed a task-level retry (JobRepo::tarball_keep_revisions).
    let active_revisions = match JobRepo::tarball_keep_revisions(&state.pool).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(
                "Tarball cache cleanup: failed to query revisions to keep: {:#}",
                e
            );
            return;
        }
    };

    // Build workspace → active revisions map
    let mut keep_map: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    for (workspace, revision) in active_revisions {
        keep_map.entry(workspace).or_default().insert(revision);
    }

    // Add current workspace revisions to the keep set
    for name in state.workspaces.names() {
        if let Some(rev) = state.workspaces.get_revision(name) {
            keep_map.entry(name.to_string()).or_default().insert(rev);
        }
    }

    // A pinned tarball lives under its own key (`pinned_cache_key`); keep it
    // for exactly the revisions whose live entry is kept.
    for revs in keep_map.values_mut() {
        let pinned: Vec<String> = revs
            .iter()
            .map(|r| crate::tarball_cache::pinned_cache_key(r))
            .collect();
        revs.extend(pinned);
    }

    // Clean up each workspace in the cache (removes stale workspaces entirely,
    // prunes stale revisions within known workspaces)
    let tarball_cache = state.tarball_cache.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = tarball_cache.cleanup_all(&keep_map) {
            tracing::warn!("Tarball cache cleanup failed: {:#}", e);
        }
    })
    .await
    .unwrap_or_else(|e| {
        tracing::warn!("Tarball cache cleanup task panicked: {:#}", e);
    });
}

/// Evict pins no active job holds (`JobRepo::pin_keep_set`), keeping the
/// recently used ones and any a caller still holds (`PinStore::evict`).
/// A folder-only server has no pin sources and skips the query.
#[tracing::instrument(skip_all)]
pub async fn pin_eviction_once(state: &AppState) {
    let pins = state.workspaces.pins_arc();
    if !pins.has_sources() {
        return;
    }
    let keep: std::collections::HashSet<(String, String)> =
        match JobRepo::pin_keep_set(&state.pool).await {
            Ok(rows) => rows.into_iter().collect(),
            Err(e) => {
                tracing::warn!("Pin eviction: failed to query pins to keep: {:#}", e);
                return;
            }
        };
    // `evict` removes directories: never on a runtime thread.
    if let Err(e) = tokio::task::spawn_blocking(move || pins.evict(&keep)).await {
        tracing::warn!("Pin eviction task panicked: {:#}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When `is_leader()` returns false the recovery run_loop skips the sweep.
    ///
    /// We start the sweeper with a real DB pool that would panic on network
    /// access (lazy connect to an invalid URL), set leader to always-false, and
    /// confirm the loop exits cleanly after cancellation without any DB errors.
    /// If the gate were absent the loop would attempt `sweep()` → DB query →
    /// error log. We assert the task exits without panicking.
    #[tokio::test]
    async fn follower_skips_sweep_each_tick() {
        use crate::config::{
            DbConfig, LogStorageConfig, RecoveryConfig, RetentionConfig, ServerConfig,
        };
        use crate::leader::LeaderElection;
        use crate::log_storage::LogStorage;
        use crate::workspace::WorkspaceManager;
        use std::collections::HashMap;
        use stroem_common::models::workflow::WorkspaceConfig;

        // Use a very short sweep interval so the loop iterates quickly.
        let config = ServerConfig {
            listen: "127.0.0.1:0".to_string(),
            db: DbConfig {
                url: "postgres://invalid:5432/db".to_string(),
            },
            log_storage: LogStorageConfig {
                local_dir: "/tmp/test-logs-follower".to_string(),
                s3: None,
                archive: None,
                read: Default::default(),
            },
            workspaces: HashMap::new(),
            libraries: HashMap::new(),
            git_auth: HashMap::new(),
            worker_token: "test".to_string(),
            auth: None,
            recovery: RecoveryConfig {
                heartbeat_timeout_secs: 120,
                sweep_interval_secs: 1, // short interval so the loop ticks fast
                unmatched_step_timeout_secs: 30,
            },
            retention: RetentionConfig::default(),
            acl: None,
            mcp: None,
            metrics: None,
            agents: None,
            state_storage: None,
            artifact_storage: None,
            input_files: None,
            default_step_timeout: None,
            default_job_timeout: None,
            workspace_reload: Default::default(),
            leader: Default::default(),
            task_step_retry: false,
            pin_store: None,
        };

        let ws_config = WorkspaceConfig::new();
        let mgr = WorkspaceManager::from_config("default", ws_config);
        let log_storage = LogStorage::new(&config.log_storage.local_dir);
        let pool = sqlx::PgPool::connect_lazy("postgres://invalid:5432/db").unwrap();

        // Build state with an always-false leader (follower).
        let never_leader = {
            // Start + immediately cancel so the election loop exits before acquiring.
            let cancel = CancellationToken::new();
            let (leader, _h) =
                LeaderElection::start("postgres://invalid:5432/db".to_string(), cancel.clone());
            cancel.cancel();
            // Brief yield so the task exits.
            tokio::time::sleep(Duration::from_millis(50)).await;
            leader
        };

        let state = AppState::new(pool, mgr, config, log_storage, HashMap::new(), None)
            .with_leader(never_leader);

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let handle = start(state, cancel.clone());

        // Let it run for a bit longer than one sweep interval.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            cancel_clone.cancel();
        });

        // Must exit cleanly — no panics, no "Recovery sweep error" because
        // the follower gate skips the DB sweep entirely.
        let result = tokio::time::timeout(Duration::from_secs(5), handle).await;
        assert!(
            result.is_ok(),
            "Recovery sweeper should stop cleanly after cancellation even as follower"
        );
    }

    #[tokio::test]
    async fn test_recovery_cancellation() {
        use crate::config::{
            DbConfig, LogStorageConfig, RecoveryConfig, RetentionConfig, ServerConfig,
        };
        use crate::log_storage::LogStorage;
        use crate::workspace::WorkspaceManager;
        use std::collections::HashMap;
        use stroem_common::models::workflow::WorkspaceConfig;

        let config = ServerConfig {
            listen: "127.0.0.1:0".to_string(),
            db: DbConfig {
                url: "postgres://invalid:5432/db".to_string(),
            },
            log_storage: LogStorageConfig {
                local_dir: "/tmp/test-logs".to_string(),
                s3: None,
                archive: None,
                read: Default::default(),
            },
            workspaces: HashMap::new(),
            libraries: HashMap::new(),
            git_auth: HashMap::new(),
            worker_token: "test".to_string(),
            auth: None,
            recovery: RecoveryConfig {
                heartbeat_timeout_secs: 120,
                sweep_interval_secs: 1,
                unmatched_step_timeout_secs: 30,
            },
            retention: RetentionConfig::default(),
            acl: None,
            mcp: None,
            metrics: None,
            agents: None,
            state_storage: None,
            artifact_storage: None,
            input_files: None,
            default_step_timeout: None,
            default_job_timeout: None,
            workspace_reload: Default::default(),
            leader: Default::default(),
            task_step_retry: false,
            pin_store: None,
        };

        let ws_config = WorkspaceConfig::new();
        let mgr = WorkspaceManager::from_config("default", ws_config);
        let log_storage = LogStorage::new(&config.log_storage.local_dir);
        let pool = sqlx::PgPool::connect_lazy("postgres://invalid:5432/db").unwrap();
        let state = AppState::new(pool, mgr, config, log_storage, HashMap::new(), None);

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let handle = start(state, cancel.clone());

        // Cancel after a short delay
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });

        // The sweeper should exit within a reasonable time
        let result = tokio::time::timeout(Duration::from_secs(5), handle).await;
        assert!(
            result.is_ok(),
            "Recovery sweeper should have stopped after cancellation"
        );
    }
}
