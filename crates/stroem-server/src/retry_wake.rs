//! The retry wake-up of `type: task` steps (task step retry spec 2026-12-09
//! § 4.6): the only code that creates a retry child.
//!
//! The task dispatch pass creates a child for a row at `retry_attempt > 0`
//! only inside a retry-wake [`scope`]; every other `advance` leaves such a
//! row `ready` for the retry loop. The scope is a tokio task-local, so work
//! spawned on another task leaves it (fail-safe: the row waits for the next
//! tick). It carries the loop's heartbeat: every per-row loop that an
//! `advance` runs calls [`beat`], a no-op outside the scope.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::state::{AliveGuard, AppState, Heartbeat};

tokio::task_local! {
    static RETRY_WAKE: Arc<Heartbeat>;
}

/// Run `f` inside the retry-wake scope, beating `beat` at each unit of
/// progress that `f` reports through [`beat`].
///
/// The first scope installs [`beat`] as the stroem-common render progress
/// hook: every render inside the scope, and every `vals` process call of a
/// render, is one unit of progress (step input fields, defaults, JSON
/// values, `ref:` templates, `when`, `for_each`, approval messages: spec
/// § 4.6).
pub async fn scope<F: Future>(beat: Arc<Heartbeat>, f: F) -> F::Output {
    static RENDER_HOOK: std::sync::Once = std::sync::Once::new();
    RENDER_HOOK.call_once(|| {
        stroem_common::template::set_render_progress_hook(self::beat);
    });
    RETRY_WAKE.scope(beat, f).await
}

/// Whether the current task runs inside a retry-wake [`scope`].
pub fn in_scope() -> bool {
    RETRY_WAKE.try_with(|_| ()).is_ok()
}

/// One unit of progress inside the scope; a no-op outside it.
pub fn beat() {
    let _ = RETRY_WAKE.try_with(|hb| hb.beat());
}

/// Spawn the retry loop: every `recovery.sweep_interval_secs`, on the leader
/// only, one [`tick`]. Like recovery it beats on every replica each time it
/// comes round, so a standby is not a stalled loop (`/livez`).
pub fn start(state: AppState, cancel: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(async move {
        let _guard = AliveGuard::new(Arc::clone(&state.background_tasks.retry_wake_alive));
        run_loop(state, cancel).await;
    })
}

async fn run_loop(state: AppState, cancel: CancellationToken) {
    let interval = Duration::from_secs(state.config.recovery.sweep_interval_secs);
    tracing::info!("Task step retry loop started (interval={:?})", interval);
    let mut ls = LoopState::default();
    loop {
        state.background_tasks.retry_wake_beat.beat();
        tokio::select! {
            _ = tokio::time::sleep(interval) => {},
            _ = cancel.cancelled() => {
                tracing::info!("Task step retry loop shutting down");
                return;
            }
        }
        state.background_tasks.retry_wake_beat.beat();
        // HA gate: only the leader creates retry children.
        if !state.leader.is_leader() {
            continue;
        }
        if let Err(e) = leader_tick(&state, &mut ls).await {
            tracing::error!("Task step retry tick failed: {:#}", e);
        }
    }
}

/// What the loop keeps between its leader ticks.
#[derive(Debug, Default)]
pub struct LoopState {
    /// Where the next tick's listing starts ([`tick`]).
    pub cursor: Option<Uuid>,
    /// A legacy-row scan succeeded in this process.
    pub legacy_checked: bool,
}

/// One pass of the loop on the leader: the legacy-row scan until one has
/// succeeded in this process, then one [`tick`]. `Ok(None)`: no tick ran
/// (the scan failed); `Ok(Some(n))`: the tick advanced `n` jobs.
pub async fn leader_tick(state: &AppState, ls: &mut LoopState) -> Result<Option<usize>> {
    check_legacy_rows_once(state, &mut ls.legacy_checked).await;
    // No tick before a scan has succeeded: a tick could dispatch a due
    // legacy row that then ends before a later scan names it (and with the
    // database unreachable the tick would fail anyway).
    if !ls.legacy_checked {
        return Ok(None);
    }
    tick(state, &mut ls.cursor).await.map(Some)
}

/// The warning for a legacy row (spec § 5). It names the action only: the
/// outcome of a legacy row depends on what this and other replicas do with
/// it, and the recovery guide states the one guarantee (§ 4.1).
const LEGACY_ROW_WARNING: &str = "legacy task step row (retry_attempt > 0, no input template): \
     the rollout precondition of task step retry is not met; let the job finish or cancel it \
     (see the recovery guide, \"Upgrade and turn it on\")";

/// The loop's legacy-row check at a leader tick: [`warn_legacy_rows`]
/// until one scan succeeds (`checked`), so once per process. Returns the
/// rows it warned about, `None` when it did not scan or the scan failed.
async fn check_legacy_rows_once(
    state: &AppState,
    checked: &mut bool,
) -> Option<Vec<(Uuid, String)>> {
    if *checked {
        return None;
    }
    // Checked only once a scan succeeded: a failed scan (the database
    // briefly unreachable) is tried again at the next leader tick.
    match warn_legacy_rows(state).await {
        Ok(rows) => {
            *checked = true;
            Some(rows)
        }
        Err(e) => {
            tracing::error!("Failed to list legacy task step rows: {:#}", e);
            None
        }
    }
}

/// Log a warning for every **legacy** row (task step retry spec § 5): a
/// live row at `retry_attempt > 0` without an input template, which only a
/// release older than Phase A could write. The rollout precondition says
/// there is none; returns the rows it warned about.
pub async fn warn_legacy_rows(state: &AppState) -> Result<Vec<(Uuid, String)>> {
    let rows = stroem_db::JobRepo::list_legacy_task_rows(&state.pool).await?;
    for (job_id, step_name) in &rows {
        // Outside the retry-wake scope (`beat()` is a no-op here): one unit
        // of progress of the loop's own heartbeat per row logged (§ 4.6).
        state.background_tasks.retry_wake_beat.beat();
        tracing::warn!(
            %job_id,
            step = %step_name,
            "{LEGACY_ROW_WARNING}"
        );
    }
    Ok(rows)
}

/// One tick of the retry loop with the default bound
/// ([`crate::recovery::StalledSweepBounds`] count: 50 jobs).
pub async fn tick(state: &AppState, cursor: &mut Option<Uuid>) -> Result<usize> {
    tick_bounded(
        state,
        cursor,
        crate::recovery::StalledSweepBounds::default().max_jobs,
    )
    .await
}

/// One tick of the retry loop, at most `max_jobs` jobs: list the jobs with a
/// due retry row after `cursor` and `advance` each inside the retry-wake
/// scope, while this replica is the leader. Returns the number of jobs it
/// advanced.
///
/// The cursor moves past every job whatever its result, so a job whose wake
/// cannot dispatch (its row stays due) never holds the head of the list; a
/// listing shorter than the bound wraps it. There is no time limit inside
/// one job: a slow batch beats at every unit of progress instead.
pub async fn tick_bounded(
    state: &AppState,
    cursor: &mut Option<Uuid>,
    max_jobs: i64,
) -> Result<usize> {
    let beat = Arc::clone(&state.background_tasks.retry_wake_beat);
    let jobs = stroem_db::JobRepo::list_due_retry_jobs(&state.pool, *cursor, max_jobs).await?;
    for (done, &job_id) in jobs.iter().enumerate() {
        // HA gate per job, not only per tick: a replica that lost the
        // leadership during a long `advance` starts no further job of this
        // batch (the new leader's loop does). The cursor stays at the last
        // job done.
        if !state.leader.is_leader() {
            tracing::info!(
                jobs_done = done,
                "task step retry tick stopped: no longer the leader"
            );
            return Ok(done);
        }
        beat.beat();
        if let Err(e) = scope(Arc::clone(&beat), state.settlement().advance(job_id)).await {
            tracing::warn!(%job_id, "task step retry wake failed: {:#}", e);
        }
        *cursor = Some(job_id);
    }
    if i64::try_from(jobs.len()).unwrap_or(i64::MAX) < max_jobs {
        *cursor = None;
    }
    Ok(jobs.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The warning names the action and the guide, and predicts no outcome
    /// (spec § 5; the guide keeps the § 4.1 guarantee).
    #[test]
    fn the_legacy_warning_names_the_action_and_no_outcome() {
        assert!(LEGACY_ROW_WARNING.contains("rollout precondition of task step retry is not met"));
        assert!(LEGACY_ROW_WARNING.contains("let the job finish or cancel it"));
        assert!(LEGACY_ROW_WARNING.contains("Upgrade and turn it on"));
        for prediction in ["timeout", "settles", "completed", "failed", "waits"] {
            assert!(
                !LEGACY_ROW_WARNING.contains(prediction),
                "no outcome prediction: {prediction}"
            );
        }
    }

    #[tokio::test]
    async fn the_scope_is_seen_inside_and_beats_only_there() {
        assert!(!in_scope());
        beat(); // a no-op outside the scope
        let hb = Arc::new(Heartbeat::default());
        scope(Arc::clone(&hb), async {
            assert!(in_scope());
            beat();
        })
        .await;
        assert!(
            hb.age().is_some(),
            "a beat inside the scope reaches the heartbeat"
        );
        assert!(!in_scope());
        // Work spawned on another task leaves the scope.
        let inner = scope(Arc::new(Heartbeat::default()), async {
            tokio::spawn(async { in_scope() }).await.unwrap()
        })
        .await;
        assert!(!inner);
    }
}
