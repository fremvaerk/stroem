use crate::state::{AliveGuard, AppState};
use crate::workspace::WorkspaceManager;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use croner::Cron;
use std::collections::HashMap;
use stroem_common::models::workflow::ConcurrencyPolicy;
use stroem_db::JobRepo;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Key that uniquely identifies a trigger: "{workspace}/{trigger_name}"
pub(crate) type TriggerKey = String;

/// State tracked for each active trigger. `pub(crate)` so the in-module
/// tests can construct one directly to exercise per-tick state transitions.
#[derive(Clone)]
pub(crate) struct TriggerState {
    pub(crate) cron: Cron,
    pub(crate) cron_expr: String,
    pub(crate) workspace: String,
    pub(crate) task: String,
    /// The trigger's `ref:` — the task runs pinned to it (spec § 7.5).
    pub(crate) git_ref: Option<String>,
    pub(crate) input: HashMap<String, serde_json::Value>,
    pub(crate) trigger_name: String,
    pub(crate) concurrency: ConcurrencyPolicy,
    /// Parsed IANA timezone. None means UTC.
    pub(crate) timezone: Option<Tz>,
    /// The raw timezone string from config (for hot-reload comparison).
    pub(crate) timezone_str: Option<String>,
    pub(crate) force_refresh: bool,
    /// The whole `TriggerDef` this state was built from, serialized. A fire
    /// only goes ahead while the current config still holds an identical one.
    pub(crate) definition: serde_json::Value,
    pub(crate) last_run: Option<DateTime<Utc>>,
    pub(crate) next_run: Option<DateTime<Utc>>,
}

/// Advance trigger state after a tick — set `last_run = now` and recompute
/// `next_run` from the cron expression. Called for every due trigger in
/// `run_loop`, whether or not the leader actually fired (followers advance
/// the same way so a new leader after failover doesn't backfire every cron
/// tick the old leader missed). Pulled out so unit tests can exercise the
/// state transition without needing a live `AppState`.
pub(crate) fn advance_state_after_tick(tstate: &mut TriggerState, now: DateTime<Utc>) {
    tstate.last_run = Some(now);
    tstate.next_run = compute_next_run(&tstate.cron, Some(now), now, tstate.timezone);
}

/// Longest the loop sleeps in one go, however far away the next trigger is —
/// keeps `BackgroundTasks::scheduler_beat` fresh for the liveness check.
pub(crate) const MAX_SLEEP: std::time::Duration = std::time::Duration::from_secs(30);

/// Time until the next trigger fires, capped at [`MAX_SLEEP`].
pub(crate) fn sleep_duration(
    triggers: &HashMap<TriggerKey, TriggerState>,
    now: DateTime<Utc>,
) -> std::time::Duration {
    triggers
        .values()
        .filter_map(|s| s.next_run)
        .map(|next| {
            (next - now)
                .to_std()
                .unwrap_or(std::time::Duration::from_secs(1))
        })
        .min()
        .map_or(MAX_SLEEP, |d| d.min(MAX_SLEEP))
}

/// Spawn the scheduler background task.
///
/// Iterates triggers across all workspaces, computes smart sleep intervals,
/// and fires jobs at the correct time. Supports config hot-reload (preserving
/// last_run state for unchanged triggers) and clean shutdown via CancellationToken.
pub fn start(state: AppState, cancel: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(async move {
        let _guard = AliveGuard::new(state.background_tasks.scheduler_alive.clone());
        run_loop(state, cancel).await;
    })
}

async fn run_loop(state: AppState, cancel: CancellationToken) {
    let workspaces = &state.workspaces;
    tracing::info!("Scheduler started");

    // Beat before the first load: a loop that hangs before its first beat
    // would read as healthy forever (`task_health(true, None, _)`).
    state.background_tasks.scheduler_beat.beat();
    let mut triggers = load_triggers(workspaces, None).await;
    tracing::info!("Scheduler loaded {} trigger(s)", triggers.len());

    loop {
        state.background_tasks.scheduler_beat.beat();

        // HA gate: only the leader replica fires triggers. Followers still
        // hot-reload trigger state below so they can take over instantly on
        // failover; they just don't fire.
        let is_leader = state.leader.is_leader();

        let now = Utc::now();

        // Compute next_run for triggers that need it, and collect keys to fire
        let mut to_fire = Vec::new();
        for (key, tstate) in triggers.iter_mut() {
            if tstate.next_run.is_none() {
                tstate.next_run =
                    compute_next_run(&tstate.cron, tstate.last_run, now, tstate.timezone);
            }

            if let Some(next) = tstate.next_run {
                if now >= next {
                    to_fire.push(key.clone());
                }
            }
        }

        // Fire due triggers — leader only. Followers advance trigger state
        // *as if* they fired so that when one becomes leader it doesn't
        // backfire every cron tick that elapsed during the previous
        // leader's lifetime.
        for key in &to_fire {
            // One beat per trigger: a long batch of fires is progress, not a stall.
            state.background_tasks.scheduler_beat.beat();
            if is_leader {
                let tstate = triggers
                    .get(key)
                    .expect("key came from iterating the triggers map");
                fire_trigger(&state, workspaces, tstate).await;
            }

            let tstate = triggers
                .get_mut(key)
                .expect("key came from iterating the triggers map");
            advance_state_after_tick(tstate, Utc::now());
        }

        // Determine sleep duration: minimum time until next trigger fires
        let sleep_duration = sleep_duration(&triggers, Utc::now());

        tracing::debug!("Scheduler sleeping for {:?}", sleep_duration);

        // Beat again AFTER the work: the sleep below must not be charged to a
        // unit that finished just inside its budget.
        state.background_tasks.scheduler_beat.beat();

        // Sleep until next trigger or cancellation
        tokio::select! {
            _ = tokio::time::sleep(sleep_duration) => {},
            _ = cancel.cancelled() => {
                tracing::info!("Scheduler shutting down");
                return;
            }
        }

        // Hot-reload: re-scan workspace configs, preserving state for unchanged triggers
        triggers = load_triggers(workspaces, Some(&triggers)).await;
    }
}

/// Load triggers from all workspaces.
///
/// If `previous` is provided, preserves `last_run` and `next_run` for triggers
/// whose cron expression hasn't changed (hot-reload).
async fn load_triggers(
    workspaces: &WorkspaceManager,
    previous: Option<&HashMap<TriggerKey, TriggerState>>,
) -> HashMap<TriggerKey, TriggerState> {
    let mut triggers = HashMap::new();

    for ws_name in workspaces.names() {
        // `workspaces.<name>.triggers: false` in the server config: load the
        // workspace but never schedule anything from it on this server.
        if !workspaces.triggers_enabled(ws_name) {
            continue;
        }
        let config = match workspaces.get_config(ws_name).await {
            Some(c) => c,
            None => {
                // Unavailable is not "no triggers": keep the last known
                // schedule until the workspace loads again. A fire that lands
                // in the outage fails loudly in `fire_trigger`.
                if let Some(prev) = previous {
                    for (key, old) in prev.iter().filter(|(_, t)| t.workspace == ws_name) {
                        triggers.insert(key.clone(), old.clone());
                    }
                }
                continue;
            }
        };

        for (trigger_name, trigger_def) in &config.triggers {
            // Only process enabled scheduler triggers
            let (cron_expr, task, git_ref, input, concurrency, tz_str, refresh) = match trigger_def
            {
                stroem_common::models::workflow::TriggerDef::Scheduler {
                    git_ref,
                    cron,
                    task,
                    input,
                    enabled,
                    concurrency,
                    timezone,
                    force_refresh,
                } if *enabled => (
                    cron.clone(),
                    task.clone(),
                    git_ref.clone(),
                    input.clone(),
                    *concurrency,
                    timezone.clone(),
                    *force_refresh,
                ),
                _ => continue,
            };

            let cron = match stroem_common::cron::parse(&cron_expr) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(
                        "Skipping trigger '{}/{}': invalid cron '{}': {}",
                        ws_name,
                        trigger_name,
                        cron_expr,
                        e
                    );
                    continue;
                }
            };

            // Parse timezone (validated at config load time, but handle gracefully)
            let tz: Option<Tz> = tz_str.as_deref().and_then(|s| match s.parse::<Tz>() {
                Ok(tz) => Some(tz),
                Err(_) => {
                    tracing::warn!(
                        "Trigger '{}/{}': invalid timezone '{}', using UTC",
                        ws_name,
                        trigger_name,
                        s
                    );
                    None
                }
            });

            let key = format!("{}/{}", ws_name, trigger_name);

            // Preserve state from previous cycle if cron expression and timezone unchanged
            let (last_run, next_run) = match previous {
                Some(prev) => match prev.get(&key) {
                    Some(old) if old.cron_expr == cron_expr && old.timezone_str == tz_str => {
                        (old.last_run, old.next_run)
                    }
                    _ => (None, None),
                },
                None => (None, None),
            };

            triggers.insert(
                key,
                TriggerState {
                    cron,
                    cron_expr,
                    workspace: ws_name.to_string(),
                    task,
                    git_ref,
                    input,
                    trigger_name: trigger_name.clone(),
                    concurrency,
                    timezone: tz,
                    timezone_str: tz_str,
                    force_refresh: refresh,
                    definition: serde_json::to_value(trigger_def).unwrap_or_default(),
                    last_run,
                    next_run,
                },
            );
        }
    }

    triggers
}

/// Compute the next run time for a trigger.
///
/// When a timezone is provided, converts the start time to the local timezone,
/// finds the next cron occurrence in local time, then converts back to UTC.
/// This ensures DST transitions are handled correctly by the `croner` crate.
fn compute_next_run(
    cron: &Cron,
    last_run: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    timezone: Option<Tz>,
) -> Option<DateTime<Utc>> {
    // Start searching from the later of last_run or now
    let start = match last_run {
        Some(lr) if lr > now => lr,
        _ => now,
    };

    match timezone {
        Some(tz) => {
            // Convert to local timezone, find next occurrence there, convert back to UTC
            let local_start = start.with_timezone(&tz);
            match cron.find_next_occurrence(&local_start, false) {
                Ok(next_local) => Some(next_local.with_timezone(&Utc)),
                Err(e) => {
                    tracing::warn!("Failed to compute next occurrence (tz={}): {:#}", tz, e);
                    None
                }
            }
        }
        None => {
            // UTC (existing behavior)
            match cron.find_next_occurrence(&start, false) {
                Ok(next) => Some(next),
                Err(e) => {
                    tracing::warn!("Failed to compute next occurrence: {:#}", e);
                    None
                }
            }
        }
    }
}

/// Fire ONE trigger exactly as the loop would — not a full tick: no leader
/// gate, no due check. Exposed for integration tests (like
/// `recovery::sweep_once`); panics if `key` is not defined in `remembered`.
/// `remembered` supplies the trigger definition (what the scheduler loaded
/// earlier), `workspaces` is what it can see now.
#[doc(hidden)]
pub async fn fire_trigger_once(
    state: &AppState,
    workspaces: &WorkspaceManager,
    remembered: &WorkspaceManager,
    key: &str,
) {
    let triggers = load_triggers(remembered, None).await;
    let tstate = triggers.get(key).expect("trigger defined in `remembered`");
    fire_trigger(state, workspaces, tstate).await;
}

/// Fire a trigger by creating a job via the shared job_creator.
///
/// Applies concurrency policy before creating the job:
/// - `Allow`: no check (default, existing behavior)
/// - `Skip`: if there's an active job from this trigger, skip firing
/// - `CancelPrevious`: cancel any active jobs from this trigger, then fire
async fn fire_trigger(app_state: &AppState, workspaces: &WorkspaceManager, tstate: &TriggerState) {
    let source_id = format!("{}/{}", tstate.workspace, tstate.trigger_name);
    let input = serde_json::to_value(&tstate.input).unwrap_or_default();

    // Force-refresh workspace before job creation if configured
    if tstate.force_refresh {
        match app_state.workspaces.reload(&tstate.workspace).await {
            Ok(()) => {
                // Notify peer replicas that the workspace has been refreshed so
                // they converge without waiting for their own poll tick.
                app_state
                    .event_bus
                    .publish_workspace_reloaded(&tstate.workspace)
                    .await;
            }
            Err(e) if e.downcast_ref::<crate::workspace::ReloadBusy>().is_some() => {
                // New policy (spec § 4.5 (8)): fire from the published snapshot
                // if it is healthy; an errored workspace is still MISSED below.
                tracing::info!(
                    "Trigger '{}': force_refresh skipped — a reload is already in progress",
                    source_id
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Trigger '{}': force_refresh failed, continuing with cached revision: {:#}",
                    source_id,
                    e
                );
            }
        }
    }

    // Availability BEFORE the concurrency policy: a fire that cannot create
    // its job must not cancel the previous run or record a skipped row. A
    // retained trigger of a workspace in load error ends here.
    let config = match workspaces.get_config(&tstate.workspace).await {
        Some(c) => c,
        None => {
            tracing::error!(
                "Trigger '{}' MISSED: workspace '{}' is unavailable (load error)",
                source_id,
                tstate.workspace
            );
            return;
        }
    };

    // The `TriggerState` may be older than `config` (retained through an
    // outage, or loaded before a reload): only fire a trigger the CURRENT
    // config still defines IDENTICALLY — schedule, task, input, concurrency,
    // everything. `load_triggers` catches up next pass.
    let still_defined = config
        .triggers
        .get(&tstate.trigger_name)
        .and_then(|def| serde_json::to_value(def).ok())
        .is_some_and(|def| def == tstate.definition);
    if !still_defined {
        tracing::warn!(
            "Trigger '{}' not fired: it is no longer defined this way in workspace '{}'",
            source_id,
            tstate.workspace
        );
        return;
    }

    // Spec § 7.5: resolve the target — cross-workspace `ws.task` and/or
    // `ref:` — BEFORE the concurrency policy. A fire that cannot create its
    // job must not cancel the previous run or record a skipped row.
    let target = match crate::trigger_target::resolve_trigger_target(
        workspaces,
        &tstate.workspace,
        &config,
        &tstate.task,
        tstate.git_ref.as_deref(),
    )
    .await
    {
        Ok(target) => target,
        Err(e) => {
            tracing::error!("Trigger '{}' MISSED: {:#}", source_id, e);
            return;
        }
    };

    // Spec 2026-10-29 § 4.5: a trigger never carries a file, so a target
    // with a required `file` field (or a `file` value in the trigger input)
    // can never run: the same MISSED branch, before the concurrency policy.
    if let Some(task) = target.config.config().tasks.get(&target.task_name) {
        if let Err(e) = crate::input_files::preflight(&task.input, &input) {
            tracing::error!("Trigger '{}' MISSED: {:#}", source_id, e);
            return;
        }
    }

    // Apply concurrency policy
    match tstate.concurrency {
        ConcurrencyPolicy::Skip => {
            match JobRepo::count_active_by_source(&app_state.pool, "trigger", &source_id).await {
                Ok(count) if count > 0 => {
                    tracing::info!(
                        "Trigger '{}': skipping (concurrency=skip, {} active job(s))",
                        source_id,
                        count
                    );
                    // Record the skipped trigger fire for visibility
                    match JobRepo::create_skipped(
                        &app_state.pool,
                        &target.workspace,
                        &target.task_name,
                        Some(input.clone()),
                        "trigger",
                        Some(&source_id),
                        target.revision(&app_state.workspaces).as_deref(),
                        target.pin_cols().as_ref(),
                    )
                    .await
                    {
                        Ok(job_id) => {
                            tracing::info!(
                                "Trigger '{}': recorded skipped job {}",
                                source_id,
                                job_id
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Trigger '{}': failed to record skipped job: {:#}",
                                source_id,
                                e
                            );
                        }
                    }
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        "Trigger '{}': failed to check active jobs: {:#}",
                        source_id,
                        e
                    );
                    // Proceed anyway — fail-open is safer than skipping silently
                }
                _ => {}
            }
        }
        ConcurrencyPolicy::CancelPrevious => {
            match JobRepo::get_active_job_ids_by_source(&app_state.pool, "trigger", &source_id)
                .await
            {
                Ok(active_job_ids) => {
                    for job_id in &active_job_ids {
                        tracing::info!(
                            "Trigger '{}': cancelling previous job {} (concurrency=cancel_previous)",
                            source_id,
                            job_id
                        );
                        if let Err(e) = app_state.settlement().cancel(*job_id).await {
                            tracing::warn!(
                                "Failed to cancel job {} for trigger '{}': {:#}",
                                job_id,
                                source_id,
                                e
                            );
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "Trigger '{}': failed to get active jobs for cancellation: {:#}",
                        source_id,
                        e
                    );
                }
            }
        }
        ConcurrencyPolicy::Allow => {} // No check needed
    }

    tracing::info!(
        "Scheduler firing trigger '{}' -> task '{}/{}'{}",
        source_id,
        target.workspace,
        target.task_name,
        target
            .pin
            .as_ref()
            .map(|p| format!(" @ {} ({})", p.git_ref, p.commit))
            .unwrap_or_default()
    );

    match crate::trigger_target::create_target_job(app_state, &target, input, "trigger", &source_id)
        .await
    {
        Ok(created) => {
            let job_id = created.job_id;
            tracing::info!("Trigger '{}' created job {}", source_id, job_id);
            // Fire on_suspended hooks for any root-level approval steps that were
            // suspended during job creation (FIX 2).
            crate::settlement::dispatch::fire_initial_suspended_hooks(app_state, job_id).await;
            app_state.settlement().job_created(created).await;
        }
        Err(e) => {
            tracing::error!("Trigger '{}' failed to create job: {:#}", source_id, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;
    use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

    /// Helper: minimal `TriggerState` with the requested cron expression and
    /// a past `next_run`, so the per-tick code path treats it as due.
    fn due_trigger(cron_expr: &str, past_next_run: DateTime<Utc>) -> TriggerState {
        let cron = stroem_common::cron::parse(cron_expr).unwrap();
        TriggerState {
            cron,
            cron_expr: cron_expr.to_string(),
            workspace: "default".to_string(),
            task: "noop".to_string(),
            git_ref: None,
            input: HashMap::new(),
            trigger_name: "test".to_string(),
            concurrency: ConcurrencyPolicy::Allow,
            timezone: None,
            timezone_str: None,
            force_refresh: false,
            definition: serde_json::Value::Null,
            last_run: None,
            next_run: Some(past_next_run),
        }
    }

    /// HA: when this replica is a follower, `run_loop` still advances trigger
    /// state for every due trigger so a new leader after failover doesn't
    /// backfire every cron tick the old leader missed. The advance logic
    /// itself is extracted into [`advance_state_after_tick`] (used by both
    /// the leader and follower branches), so the assertion below is the same
    /// shape exercised in production for both roles.
    #[test]
    fn follower_advances_last_run_and_next_run_without_firing() {
        // Pretend "now" is well after a once-per-minute cron's last scheduled
        // tick. Without an advance, the next loop iteration would keep
        // re-pushing this key into to_fire forever.
        let now = Utc::now();
        let due_at = now - chrono::Duration::seconds(30);
        let mut t = due_trigger("* * * * *", due_at);

        assert!(
            t.next_run.unwrap() < now,
            "test precondition: trigger must be due"
        );
        assert!(
            t.last_run.is_none(),
            "test precondition: no prior run on file"
        );

        // This is the exact call the follower branch in `run_loop` makes
        // (and so does the leader, after `fire_trigger`).
        advance_state_after_tick(&mut t, now);

        assert_eq!(t.last_run, Some(now), "last_run must move forward to `now`");
        let new_next = t.next_run.expect("next_run must be recomputed");
        assert!(
            new_next > now,
            "next_run must be strictly in the future after the tick (got {new_next:?}, now={now:?})"
        );
        // For every-minute cron, next_run should be within ~60s of now.
        assert!(
            (new_next - now) <= chrono::Duration::seconds(61),
            "next_run for `* * * * *` should fire within the next minute"
        );
    }

    fn workspace_with_cron_trigger(name: &str, cron: &str) -> WorkspaceConfig {
        let mut config = WorkspaceConfig::new();
        config.triggers.insert(
            name.to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: cron.to_string(),
                task: "t".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: ConcurrencyPolicy::Allow,
                timezone: None,
                force_refresh: false,
            },
        );
        config
    }

    /// Prod 2026-09-16: a 60 s GitHub blip put the workspace into its
    /// load-error state and every trigger silently vanished from the
    /// scheduler. "Workspace unavailable" is not "triggers removed": keep the
    /// last known schedule (a fire that lands in the outage fails loudly).
    #[tokio::test]
    async fn test_load_triggers_keeps_schedule_of_unavailable_workspace() {
        let mgr = WorkspaceManager::from_config(
            "default",
            workspace_with_cron_trigger("nightly", "0 1 * * *"),
        );
        let mut triggers = load_triggers(&mgr, None).await;
        let last_run = Utc::now();
        triggers.get_mut("default/nightly").unwrap().last_run = Some(last_run);

        mgr.mark_errored_for_test("default", "SSH key credential rejected by remote");
        assert!(mgr.get_config("default").await.is_none());

        let reloaded = load_triggers(&mgr, Some(&triggers)).await;
        let kept = reloaded.get("default/nightly").expect("schedule kept");
        assert_eq!(kept.last_run, Some(last_run));
        assert_eq!(kept.task, "t");
    }

    /// A workspace that is unavailable from the start has nothing to keep,
    /// and a trigger removed from a HEALTHY workspace still disappears.
    #[tokio::test]
    async fn test_load_triggers_drops_trigger_removed_from_healthy_workspace() {
        let with = WorkspaceManager::from_config(
            "default",
            workspace_with_cron_trigger("nightly", "0 1 * * *"),
        );
        let triggers = load_triggers(&with, None).await;
        assert_eq!(triggers.len(), 1);

        let without = WorkspaceManager::from_config("default", WorkspaceConfig::new());
        assert!(load_triggers(&without, Some(&triggers)).await.is_empty());

        without.mark_errored_for_test("default", "boom");
        assert!(load_triggers(&without, None).await.is_empty());
    }

    /// The loop must come round at least every `MAX_SLEEP` so its heartbeat
    /// stays fresh even when the next trigger is hours away.
    #[test]
    fn test_sleep_duration_is_capped_for_far_future_trigger() {
        let now = Utc::now();
        let mut triggers = HashMap::new();
        let mut t = due_trigger("0 0 1 1 *", now);
        t.next_run = Some(now + chrono::Duration::hours(24));
        triggers.insert("ws/yearly".to_string(), t);
        assert_eq!(sleep_duration(&triggers, now), MAX_SLEEP);
    }

    #[test]
    fn test_sleep_duration_wakes_for_imminent_trigger() {
        let now = Utc::now();
        let mut triggers = HashMap::new();
        let mut t = due_trigger("* * * * *", now);
        t.next_run = Some(now + chrono::Duration::seconds(5));
        triggers.insert("ws/soon".to_string(), t);
        assert_eq!(
            sleep_duration(&triggers, now),
            std::time::Duration::from_secs(5)
        );
        // Overdue -> 1s, no triggers -> the cap.
        triggers.get_mut("ws/soon").unwrap().next_run = Some(now - chrono::Duration::seconds(5));
        assert_eq!(
            sleep_duration(&triggers, now),
            std::time::Duration::from_secs(1)
        );
        assert_eq!(sleep_duration(&HashMap::new(), now), MAX_SLEEP);
    }

    #[test]
    fn test_cron_parse_standard() {
        // 5-field: every minute
        let cron: Result<Cron, _> = "* * * * *".parse();
        assert!(cron.is_ok());
    }

    #[test]
    fn test_cron_parse_with_seconds() {
        // 6-field: every 10 seconds
        let cron = stroem_common::cron::parse("*/10 * * * * *");
        assert!(cron.is_ok());
    }

    #[test]
    fn test_cron_invalid_expression() {
        let cron: Result<Cron, _> = "not a cron".parse();
        assert!(cron.is_err());
    }

    #[test]
    fn test_compute_next_run_finds_future_time() {
        let cron: Cron = "* * * * *".parse().unwrap();
        let now = Utc::now();
        let next = compute_next_run(&cron, None, now, None);
        assert!(next.is_some());
        assert!(next.unwrap() > now);
    }

    #[test]
    fn test_compute_next_run_after_last_run() {
        let cron: Cron = "* * * * *".parse().unwrap();
        let now = Utc::now();
        let last_run = Some(now);
        let next = compute_next_run(&cron, last_run, now, None);
        assert!(next.is_some());
        assert!(next.unwrap() > now);
    }

    #[tokio::test]
    async fn test_load_triggers_skips_workspace_with_triggers_disabled() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        let mk = |task: &str| {
            let mut config = WorkspaceConfig::new();
            config.triggers.insert(
                "every-minute".to_string(),
                TriggerDef::Scheduler {
                    git_ref: None,
                    cron: "* * * * *".to_string(),
                    task: task.to_string(),
                    input: HashMap::new(),
                    enabled: true,
                    concurrency: Default::default(),
                    timezone: None,
                    force_refresh: false,
                },
            );
            config
        };

        let mgr = WorkspaceManager::from_configs(vec![
            ("quiet".to_string(), mk("a"), None),
            ("loud".to_string(), mk("b"), None),
        ])
        .with_triggers_disabled("quiet");

        let triggers = load_triggers(&mgr, None).await;
        assert_eq!(triggers.len(), 1, "only the enabled workspace contributes");
        assert!(triggers.contains_key("loud/every-minute"));
        assert!(!triggers.contains_key("quiet/every-minute"));
    }

    #[tokio::test]
    async fn test_load_triggers_from_workspace() {
        use stroem_common::models::workflow::{
            ActionDef, FlowStep, TaskDef, TriggerDef, WorkspaceConfig,
        };

        let mut config = WorkspaceConfig::new();
        config.actions.insert(
            "greet".to_string(),
            ActionDef {
                git_ref: None,
                action_type: "script".to_string(),
                name: None,
                description: None,
                task: None,
                cmd: None,
                script: Some("echo hello".to_string()),
                source: None,
                runner: None,
                language: None,
                dependencies: vec![],
                interpreter: None,
                args: vec![],
                tags: vec![],
                image: None,
                command: None,
                entrypoint: None,
                env: None,
                workdir: None,
                resources: None,
                input: HashMap::new(),
                output: None,
                manifest: None,
                provider: None,
                model: None,
                system_prompt: None,
                prompt: None,
                temperature: None,
                max_tokens: None,
                tools: vec![],
                max_turns: None,
                interactive: false,
                message: None,
                retry: None,
            },
        );

        let mut flow = HashMap::new();
        flow.insert(
            "step1".to_string(),
            FlowStep {
                git_ref: None,
                action: "greet".to_string(),
                name: None,
                description: None,
                depends_on: vec![],
                input: HashMap::new(),
                continue_on_failure: false,
                legacy_continue_when_skipped: None,
                timeout: None,
                when: None,
                for_each: None,
                sequential: false,
                retry: None,
                inline_action: None,
            },
        );
        config.tasks.insert(
            "hello".to_string(),
            TaskDef {
                name: None,
                description: None,
                mode: "distributed".to_string(),
                folder: None,
                input: HashMap::new(),
                flow,
                timeout: None,
                retry: None,
                on_success: vec![],
                on_error: vec![],
                on_suspended: vec![],
                on_cancel: vec![],
            },
        );
        config.triggers.insert(
            "every-minute".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "* * * * *".to_string(),
                task: "hello".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );

        let mgr = WorkspaceManager::from_config("default", config);
        let triggers = load_triggers(&mgr, None).await;

        assert_eq!(triggers.len(), 1);
        assert!(triggers.contains_key("default/every-minute"));

        let t = &triggers["default/every-minute"];
        assert_eq!(t.workspace, "default");
        assert_eq!(t.task, "hello");
        assert_eq!(t.trigger_name, "every-minute");
        assert_eq!(t.cron_expr, "* * * * *");
    }

    #[tokio::test]
    async fn test_load_triggers_skips_disabled() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        let mut config = WorkspaceConfig::new();
        config.triggers.insert(
            "disabled-trigger".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "* * * * *".to_string(),
                task: "test".to_string(),
                input: HashMap::new(),
                enabled: false,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );

        let mgr = WorkspaceManager::from_config("default", config);
        let triggers = load_triggers(&mgr, None).await;
        assert!(triggers.is_empty());
    }

    #[tokio::test]
    async fn test_load_triggers_skips_webhook() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        let mut config = WorkspaceConfig::new();
        config.triggers.insert(
            "on-push".to_string(),
            TriggerDef::Webhook {
                git_ref: None,
                name: "on-push".to_string(),
                task: "test".to_string(),
                secret: None,
                input: HashMap::new(),
                enabled: true,
                mode: None,
                timeout_secs: None,
                force_refresh: false,
            },
        );

        let mgr = WorkspaceManager::from_config("default", config);
        let triggers = load_triggers(&mgr, None).await;
        assert!(triggers.is_empty());
    }

    #[tokio::test]
    async fn test_load_triggers_preserves_last_run() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        let mut config = WorkspaceConfig::new();
        config.triggers.insert(
            "nightly".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "0 0 2 * * *".to_string(),
                task: "test".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );

        let mgr = WorkspaceManager::from_config("default", config);

        // First load
        let mut triggers = load_triggers(&mgr, None).await;
        assert_eq!(triggers.len(), 1);

        // Simulate a run
        let run_time = Utc::now();
        triggers.get_mut("default/nightly").unwrap().last_run = Some(run_time);

        // Reload (simulating hot-reload) — should preserve last_run
        let reloaded = load_triggers(&mgr, Some(&triggers)).await;
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded["default/nightly"].last_run, Some(run_time));
    }

    #[test]
    fn test_compute_next_run_uses_last_run_when_future() {
        // When last_run is in the future (e.g., clock skew), search from last_run
        let cron: Cron = "* * * * *".parse().unwrap();
        let now = Utc::now();
        let future_last_run = now + chrono::Duration::minutes(5);
        let next = compute_next_run(&cron, Some(future_last_run), now, None);
        assert!(next.is_some());
        // next should be after the future last_run, not after now
        assert!(next.unwrap() > future_last_run);
    }

    #[tokio::test]
    async fn test_load_triggers_skips_invalid_cron() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        let mut config = WorkspaceConfig::new();
        config.triggers.insert(
            "bad-cron".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "not valid cron".to_string(),
                task: "test".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );

        let mgr = WorkspaceManager::from_config("default", config);
        let triggers = load_triggers(&mgr, None).await;
        assert!(triggers.is_empty());
    }

    #[tokio::test]
    async fn test_load_triggers_resets_state_on_cron_change() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        // First load with "* * * * *"
        let mut config1 = WorkspaceConfig::new();
        config1.triggers.insert(
            "my-trigger".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "* * * * *".to_string(),
                task: "test".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );

        let mgr1 = WorkspaceManager::from_config("default", config1);
        let mut triggers = load_triggers(&mgr1, None).await;
        assert_eq!(triggers.len(), 1);

        // Simulate a run
        let run_time = Utc::now();
        triggers.get_mut("default/my-trigger").unwrap().last_run = Some(run_time);
        triggers.get_mut("default/my-trigger").unwrap().next_run =
            Some(run_time + chrono::Duration::minutes(1));

        // Reload with a DIFFERENT cron — state should be reset
        let mut config2 = WorkspaceConfig::new();
        config2.triggers.insert(
            "my-trigger".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "0 * * * *".to_string(), // changed from * to 0
                task: "test".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );

        let mgr2 = WorkspaceManager::from_config("default", config2);
        let reloaded = load_triggers(&mgr2, Some(&triggers)).await;
        assert_eq!(reloaded.len(), 1);
        // State should be reset because cron expression changed
        assert!(reloaded["default/my-trigger"].last_run.is_none());
        assert!(reloaded["default/my-trigger"].next_run.is_none());
        assert_eq!(reloaded["default/my-trigger"].cron_expr, "0 * * * *");
    }

    #[tokio::test]
    async fn test_load_triggers_multiple_triggers() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        let mut config = WorkspaceConfig::new();
        config.triggers.insert(
            "every-minute".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "* * * * *".to_string(),
                task: "task-a".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );
        config.triggers.insert(
            "nightly".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "0 0 2 * * *".to_string(),
                task: "task-b".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );
        // This one should be skipped (disabled)
        config.triggers.insert(
            "disabled-one".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "0 0 * * *".to_string(),
                task: "task-c".to_string(),
                input: HashMap::new(),
                enabled: false,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );

        let mgr = WorkspaceManager::from_config("default", config);
        let triggers = load_triggers(&mgr, None).await;

        assert_eq!(triggers.len(), 2);
        assert!(triggers.contains_key("default/every-minute"));
        assert!(triggers.contains_key("default/nightly"));
        assert!(!triggers.contains_key("default/disabled-one"));

        assert_eq!(triggers["default/every-minute"].task, "task-a");
        assert_eq!(triggers["default/nightly"].task, "task-b");
    }

    #[tokio::test]
    async fn test_load_triggers_preserves_input() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        let mut input = HashMap::new();
        input.insert("env".to_string(), json!("production"));
        input.insert("retries".to_string(), json!(3));

        let mut config = WorkspaceConfig::new();
        config.triggers.insert(
            "deploy".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "0 0 * * *".to_string(),
                task: "deploy-task".to_string(),
                input: input.clone(),
                enabled: true,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );

        let mgr = WorkspaceManager::from_config("default", config);
        let triggers = load_triggers(&mgr, None).await;

        assert_eq!(triggers.len(), 1);
        let t = &triggers["default/deploy"];
        assert_eq!(t.input.len(), 2);
        assert_eq!(t.input["env"], json!("production"));
        assert_eq!(t.input["retries"], json!(3));
    }

    #[tokio::test]
    async fn test_scheduler_cancellation() {
        use crate::config::{
            DbConfig, LogStorageConfig, RecoveryConfig, RetentionConfig, ServerConfig,
        };
        use crate::log_storage::LogStorage;
        use tokio_util::sync::CancellationToken;

        // Create a workspace with no triggers so the scheduler sleeps for 60s
        let ws_config = WorkspaceConfig::new();
        let mgr = WorkspaceManager::from_config("default", ws_config);

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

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
                sweep_interval_secs: 60,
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
        let log_storage = LogStorage::new(&config.log_storage.local_dir);
        let pool = sqlx::PgPool::connect_lazy("postgres://invalid:5432/db").unwrap();
        let state = AppState::new(pool, mgr, config, log_storage, HashMap::new(), None);

        let handle = start(state, cancel.clone());

        // Cancel after a short delay
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });

        // The scheduler should exit within a reasonable time
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
        assert!(
            result.is_ok(),
            "Scheduler should have stopped after cancellation"
        );
    }

    #[test]
    fn test_update_wakeup_takes_minimum() {
        // Verify the min-duration logic: create two crons with different intervals
        let cron1: Cron = "* * * * *".parse().unwrap(); // every minute
        let cron2: Cron = "0 * * * *".parse().unwrap(); // every hour

        let now = Utc::now();
        let next1 = cron1.find_next_occurrence(&now, false).unwrap();
        let next2 = cron2.find_next_occurrence(&now, false).unwrap();

        // next1 should be sooner (every minute vs every hour)
        assert!(next1 <= next2);

        // The min of the two durations should be next1 - now
        let durations = vec![next1 - now, next2 - now];
        let min_dur = durations.into_iter().min().unwrap();
        assert_eq!(min_dur, next1 - now);
    }

    #[test]
    fn test_compute_next_run_with_timezone() {
        use chrono_tz::Tz;

        // Pin "now" to noon UTC on 2024-01-15 (January → CET = UTC+1, no DST).
        let now = DateTime::parse_from_rfc3339("2024-01-15T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let cron: Cron = "0 2 * * *".parse().unwrap();

        // Without timezone: next 02:00 UTC is 2024-01-16T02:00:00Z
        let next_utc = compute_next_run(&cron, None, now, None);
        assert!(next_utc.is_some());
        let expected_utc = DateTime::parse_from_rfc3339("2024-01-16T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            next_utc.unwrap(),
            expected_utc,
            "Without timezone, next 02:00 cron should fire at 2024-01-16T02:00:00Z"
        );

        // With Europe/Copenhagen (CET = UTC+1 in January):
        // 02:00 Copenhagen = 01:00 UTC, so next occurrence is 2024-01-16T01:00:00Z
        let tz_cph: Tz = "Europe/Copenhagen".parse().unwrap();
        let next_cph = compute_next_run(&cron, None, now, Some(tz_cph));
        assert!(next_cph.is_some());
        let expected_cph = DateTime::parse_from_rfc3339("2024-01-16T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            next_cph.unwrap(),
            expected_cph,
            "With Europe/Copenhagen (UTC+1 in Jan), next 02:00 local cron should fire at 2024-01-16T01:00:00Z"
        );
    }

    #[tokio::test]
    async fn test_load_triggers_resets_on_timezone_change() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        // Load with timezone = None
        let mut config1 = WorkspaceConfig::new();
        config1.triggers.insert(
            "tz-trigger".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "0 2 * * *".to_string(),
                task: "test".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: None,
                force_refresh: false,
            },
        );

        let mgr1 = WorkspaceManager::from_config("default", config1);
        let mut triggers = load_triggers(&mgr1, None).await;
        assert_eq!(triggers.len(), 1);

        // Simulate a run
        let run_time = Utc::now();
        triggers.get_mut("default/tz-trigger").unwrap().last_run = Some(run_time);
        triggers.get_mut("default/tz-trigger").unwrap().next_run =
            Some(run_time + chrono::Duration::hours(1));

        // Reload with timezone changed — state should be reset
        let mut config2 = WorkspaceConfig::new();
        config2.triggers.insert(
            "tz-trigger".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "0 2 * * *".to_string(), // same cron
                task: "test".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: Some("Europe/Copenhagen".to_string()), // timezone changed
                force_refresh: false,
            },
        );

        let mgr2 = WorkspaceManager::from_config("default", config2);
        let reloaded = load_triggers(&mgr2, Some(&triggers)).await;
        assert_eq!(reloaded.len(), 1);
        // State should be reset because timezone changed
        assert!(reloaded["default/tz-trigger"].last_run.is_none());
        assert!(reloaded["default/tz-trigger"].next_run.is_none());
        assert!(reloaded["default/tz-trigger"].timezone.is_some());
    }

    #[tokio::test]
    async fn test_load_triggers_resets_on_timezone_removed() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        // First load: trigger has timezone = Some("Europe/Copenhagen")
        let mut config1 = WorkspaceConfig::new();
        config1.triggers.insert(
            "tz-trigger".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "0 2 * * *".to_string(),
                task: "test".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: Some("Europe/Copenhagen".to_string()),
                force_refresh: false,
            },
        );

        let mgr1 = WorkspaceManager::from_config("default", config1);
        let mut triggers = load_triggers(&mgr1, None).await;
        assert_eq!(triggers.len(), 1);

        // Simulate a completed run: set last_run and next_run
        let run_time = DateTime::parse_from_rfc3339("2024-01-15T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t = triggers.get_mut("default/tz-trigger").unwrap();
        t.last_run = Some(run_time);
        t.next_run = Some(run_time + chrono::Duration::hours(24));

        // Reload with timezone removed (None) — same cron expression, different timezone_str
        let mut config2 = WorkspaceConfig::new();
        config2.triggers.insert(
            "tz-trigger".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "0 2 * * *".to_string(), // same cron
                task: "test".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: None, // timezone removed
                force_refresh: false,
            },
        );

        let mgr2 = WorkspaceManager::from_config("default", config2);
        let reloaded = load_triggers(&mgr2, Some(&triggers)).await;

        assert_eq!(reloaded.len(), 1);
        let t = &reloaded["default/tz-trigger"];
        // State must be reset: timezone_str changed (Some → None)
        assert!(
            t.last_run.is_none(),
            "last_run should be reset when timezone removed"
        );
        assert!(
            t.next_run.is_none(),
            "next_run should be reset when timezone removed"
        );
        assert!(
            t.timezone.is_none(),
            "timezone should be None after removal"
        );
    }

    #[tokio::test]
    async fn test_load_triggers_invalid_timezone_falls_back_to_utc() {
        use stroem_common::models::workflow::{TriggerDef, WorkspaceConfig};

        // Construct a trigger with an invalid timezone string, bypassing validation
        let mut config = WorkspaceConfig::new();
        config.triggers.insert(
            "bad-tz".to_string(),
            TriggerDef::Scheduler {
                git_ref: None,
                cron: "0 2 * * *".to_string(),
                task: "test".to_string(),
                input: HashMap::new(),
                enabled: true,
                concurrency: Default::default(),
                timezone: Some("Garbage/Zone".to_string()),
                force_refresh: false,
            },
        );

        let mgr = WorkspaceManager::from_config("default", config);
        let triggers = load_triggers(&mgr, None).await;

        // The trigger must still be present (graceful fallback, not skipped)
        assert_eq!(
            triggers.len(),
            1,
            "Trigger with invalid timezone should not be skipped"
        );
        assert!(triggers.contains_key("default/bad-tz"));

        let t = &triggers["default/bad-tz"];
        // timezone field should be None (fell back to UTC)
        assert!(
            t.timezone.is_none(),
            "Invalid timezone should fall back to UTC (timezone = None)"
        );
    }

    #[test]
    fn test_compute_next_run_dst_spring_forward() {
        use chrono_tz::Tz;

        // Europe/London springs forward on the last Sunday of March 2024 (2024-03-31).
        // At 01:00 GMT the clocks jump to 02:00 BST, so 01:30 local time does not exist.
        // "now" is 00:30 UTC — before the gap.
        let now = DateTime::parse_from_rfc3339("2024-03-31T00:30:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // "30 1 * * *" targets 01:30 local time, which falls inside the DST gap.
        let cron: Cron = "30 1 * * *".parse().unwrap();
        let tz_london: Tz = "Europe/London".parse().unwrap();

        let next = compute_next_run(&cron, None, now, Some(tz_london));

        // croner must return *some* future time (skip the gap, schedule the next valid day)
        assert!(
            next.is_some(),
            "Should find a next occurrence even when cron falls in DST gap"
        );
        assert!(
            next.unwrap() > now,
            "Next occurrence must be strictly in the future"
        );
    }

    #[test]
    fn test_compute_next_run_dst_fall_back() {
        use chrono_tz::Tz;

        // America/New_York falls back on the first Sunday of November 2024 (2024-11-03).
        // At 02:00 EDT (06:00 UTC) clocks go back to 01:00 EST, so 01:30 local time
        // occurs *twice* on this day.
        // "now" is 04:00 UTC (midnight EDT), before the fall-back.
        let now = DateTime::parse_from_rfc3339("2024-11-03T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // "30 1 * * *" targets 01:30 local, which is ambiguous on this day.
        let cron: Cron = "30 1 * * *".parse().unwrap();
        let tz_ny: Tz = "America/New_York".parse().unwrap();

        let next = compute_next_run(&cron, None, now, Some(tz_ny));

        // croner must return *some* future time (handle the ambiguous hour without panicking)
        assert!(
            next.is_some(),
            "Should find a next occurrence even on DST fall-back day"
        );
        assert!(
            next.unwrap() > now,
            "Next occurrence must be strictly in the future"
        );
    }
}
