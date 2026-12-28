---
title: Recovery
description: Worker heartbeat monitoring, timeout enforcement, and unmatched step detection
---

If a worker dies mid-step (crash, OOM, network partition), or a step sits in `ready` state with no worker able to claim it, the server automatically detects the problem and recovers stuck jobs.

## How it works

The recovery sweeper runs on a configurable interval (default: 60s) and performs these phases:

1. **Stale worker detection**: Workers whose last heartbeat exceeds the timeout are marked `inactive`. Running steps assigned to inactive workers are failed.
2. **Step timeout enforcement**: Running steps that have exceeded their configured `timeout` are failed, or retried when the step has retries left. A `type: task` step retries on a timeout only when its current child job still runs, and only when a release with [task step retry](#task-step-retry) created it. A `for_each` step's timeout applies to each instance, not to the whole loop.
   - **Phase 2.1, stale child jobs**: the server cancels each live child job that can no longer settle its step: the child of a `type: task` step that is no longer running (it timed out or failed), and the child of an earlier attempt of a step that was retried. The result of such a child changes nothing on the parent. One sweep does at most 50 jobs and starts no new work after 60 s; the rest waits for a later sweep, and a sweep that stops before it starts a cancellation leaves it to a later sweep. A cancellation that the server started but did not finish (the server stopped) is not resumed: steps that a worker still runs end on their own. In a multi-replica deployment, upgrade every server replica before you rely on this: an older replica can still apply a late child result to a timed-out step.
3. **Job timeout enforcement**: Running jobs that have exceeded their configured `timeout` are cancelled.
4. **Unmatched step detection**: Steps stuck in `ready` state beyond `unmatched_step_timeout_secs` are checked against active workers. If no active worker has the required capability *and* tags to claim the step, it is failed with a clear error message.
5. **Stalled pinned jobs**: A running job on a [git ref](/guides/git-refs/) with no step `ready`, claimed, `running` or `suspended` is moved forward again. This picks up a job that could not continue because its commit was briefly unavailable (for example, a step finished on a replica that had not loaded the commit, during a git outage). If the commit can never load again, the job is failed. A job log line is written on every attempt while the commit stays unavailable.

Phases 1 and 2 fail a running step only while it is still the run they
observed (the same worker and start time). A step that finished, or that was
released and claimed again in the meantime, is left alone.

After each failure, the orchestrator cascades: dependent steps are skipped, the job is marked failed, and parent jobs are notified.

## Task step retry

A `type: task` step with `retry:` re-runs with a new child job when its child job fails, or when its step timeout expires while its child job still runs (see [Retry + task actions](/guides/retry/#retry--task-actions)). There is no setting. A step that an older release created never retries, and neither do the `for_each` instances that this release expands from a `for_each` step an older release created.

### The retry loop

A separate background loop, the **task step retry loop** (`retry_wake`), starts the next attempt. It runs on the leader replica only, every `recovery.sweep_interval_secs`. Each pass lists the jobs that have a `type: task` step whose retry delay has passed, and moves each job forward, which creates the next child job. One pass does at most 50 jobs; the next pass continues after the last job it did, so a job that cannot start its retry (for example, its commit is briefly unavailable) does not block the others. A replica that stops being the leader during a pass starts no further job of that pass. The recovery sweeper never starts a retry of a `type: task` step.

A retry therefore starts up to one sweep interval after its `delay` has passed, and later when a pass takes long: the loop waits one full sweep interval after each pass, so a retry that becomes due during a long pass (an earlier job of the pass takes long to move forward, or more than 50 jobs have a retry due at the same time) waits for that pass, then for the interval.

The loop has its own row, `retry_wake`, in [`/healthz/detail`](/operations/high-availability/#health-endpoints), in `stroem_background_task_alive` and in `stroem_background_task_last_tick_age_seconds`. It is stalled (`/livez` fails) on the same threshold as the recovery sweeper: 30 minutes or 5× `sweep_interval_secs`, whichever is longer. While it moves a job forward, it records progress for each step, child job and approval it creates, so a large batch is not a stall.

### Upgrade

**Behaviour change.** Before v0.18.7, `retry:` on a `type: task` step or on a `type: task` action had no effect. Validation gave a warning only for `retry:` on the step; `retry:` on a `type: task` action gave no warning, so examine your `type: task` actions too. After the upgrade, such a step runs its child task again when the child job fails or the step times out. Before you upgrade, make sure that each such child task can run more than once, or remove its `retry:`.

**Legacy steps.** v0.18.6 and every older release could reset a timed-out `type: task` step (or a `for_each` step) for a retry while its child job still ran. No such step may be live when you upgrade. This query lists them; it must return no row (if it does, let those jobs finish or cancel them). It works on the old schema:

```sql
SELECT s.job_id, s.step_name FROM job_step s JOIN job j USING (job_id)
WHERE s.retry_attempt > 0
  AND (s.action_type IN ('task', 'deferred') OR s.for_each_expr IS NOT NULL)
  AND s.status IN ('ready', 'running')
  AND j.status IN ('pending', 'running');
```

When you run it after the upgrade, add `AND s.input_template IS NULL`: a step of the new release that waits for its retry matches the query without that condition, and it is not a legacy step.

1. Run the query **after** the last old replica has stopped, with the condition above. v0.18.7 is the first release that creates no legacy step, so every release you can upgrade from can still create one. Until the last old replica stops, an old replica can create a legacy step, and it can apply the result of an earlier child job of such a step to the attempt that a new replica started. A run of the query before the upgrade is a useful first look, but it does not replace the run after it. With the `Recreate` strategy (see **During a rolling upgrade** below), every old replica stops before the first new one starts.
2. Upgrade every server replica. Workers need no change. After the upgrade, the leader logs a warning, `legacy task step row`, for each legacy step at its first retry loop pass (steps of this release that wait for a retry match the query too, but they are not logged). If a step is in the warning, let its job finish or cancel the job. The new release guarantees only this: the result of a child job that an older release started never changes a `type: task` step in the warning. The retry loop starts no retry before this check has run. The check runs once per server process: a legacy step that an older replica creates after it is not logged, so run the query after the last old replica has stopped.

**During a rolling upgrade.** Until the last old replica stops, old and new replicas run side by side (the Helm chart's default `RollingUpdate` does this). If a `type: task` step fails and retries in that period, an old replica:

- can start the next attempt before its `delay` has passed;
- creates that attempt's child job without an attempt number. The new release counts such a child as an earlier attempt: it cancels it and ignores its result, so the step fails when its step timeout expires (cancel the job if the step has no timeout);
- can apply the result of an earlier child job to a later attempt.

To avoid this window, stop every old replica before the first new one starts, at the cost of a short downtime. Scaling to one replica is not enough: the chart's default `RollingUpdate` (`maxSurge: 1`, `maxUnavailable: 0`) starts the new pod while the old one still serves. For the upgrade, set `--set server.strategy.type=Recreate --set server.strategy.rollingUpdate=null` (the same override as in [Upgrade to Tera 2](/operations/upgrade-tera-2/)).

### Roll back

An older release has no retry loop, and it ignores the retry `delay`. A `type: task` step that waits for its next attempt when you downgrade can start only when something else moves its job forward; if nothing does, the step stays `ready` and the job does not end. After the downgrade, this query lists the jobs that have a step that waits for its retry:

```sql
SELECT DISTINCT s.job_id FROM job_step s JOIN job j USING (job_id)
WHERE s.action_type = 'task' AND s.status = 'ready' AND s.retry_attempt > 0
  AND j.status IN ('pending', 'running');
```

The list holds candidates, not stuck jobs: many of them still move forward on their own. Examine each job before you cancel it.

The release adds migration `056`, which only adds two nullable columns (no table scan, no manual step). As with every migration, a server binary older than the migration refuses to start against the migrated database. To downgrade, stop every new replica, run `DELETE FROM _sqlx_migrations WHERE version = 56`, then start the old release; the columns can stay. A later upgrade applies `056` again without error.

## Configuration

Add an optional `recovery` section to `server-config.yaml`:

```yaml
recovery:
  heartbeat_timeout_secs: 120        # Seconds without heartbeat before stale (default: 120)
  sweep_interval_secs: 60            # How often the sweeper runs (default: 60)
  unmatched_step_timeout_secs: 30    # Seconds a ready step waits before checking for matching workers (default: 30)
```

When the `recovery` section is omitted, recovery runs with defaults. There is no way to disable it — it's always active.

In a multi-replica deployment the phases above run on the leader only. Each
tick also evicts pinned commits that no active job needs from the replica's
own [pin store](/getting-started/configuration/#pin_store); that runs on every
replica, because the store is local.

The default heartbeat timeout of 120 seconds means a worker must miss 4 consecutive heartbeats (sent every 30s) before being considered stale.

The `unmatched_step_timeout_secs` grace period prevents false positives when workers are temporarily restarting or scaling up. A step is only failed if it has been ready for longer than this timeout **and** no active worker matches on both routing dimensions.

### Capability + tag matching (Phase 4, post-041)

Migration 041 split the pre-041 single `tags` axis into two:

* **`required_ability`** on each step (derived from action type + runner). One of: `"script"`, `"docker"`, `"kubernetes"`, `"agent"`. Empty for `task`/`approval` (server-dispatched, excluded from Phase 4).
* **`required_tags`** on each step — only the user-declared action tags. **No longer contains an ability token prefix.**

| Action | Runner | Required ability |
|--------|--------|------------------|
| `script` | `local` (default) | `script` |
| `script` | `docker` | `docker` |
| `script` | `pod` | `kubernetes` |
| `docker` | — | `docker` |
| `pod` | — | `kubernetes` |
| `agent` | — | `agent` |
| `task`, `approval` | — | — (server-dispatched, excluded) |

Workers declare capabilities and (optional) affinity tags in `worker-config.yaml`:

```yaml
capabilities:                # runners this worker supports (required)
  - script
  - docker
  - kubernetes
tags: []      # empty = no affinity axis; add labels to route matching steps
              # to this worker.
exclusive: false             # set true to refuse steps that don't request
                             # all of this worker's tags — the "reserved
                             # worker" pattern.
```

Phase 4 uses three SQL clauses in AND (post-042 affinity semantics):

```sql
worker.capabilities @> to_jsonb(step.required_ability)          -- ability matches
AND step.required_tags <@ worker.tags                            -- affinity: worker offers everything step wants
AND (NOT worker.exclusive OR worker.tags <@ step.required_tags)  -- reservation clause
```

That is, worker's capabilities must **contain** the step's ability, AND the step's tags must be a **subset of** the worker's tags. If the worker is `exclusive`, the worker's tags must additionally be a subset of the step's tags (i.e., set equality). If no active worker satisfies these after `unmatched_step_timeout_secs`, the step is failed with:

```
No active worker with required capability/tags to run this step
```

`task`/`agent`/`approval`/`event_source` steps are excluded from Phase 4 — they are dispatched server-side, not claimed by workers.

## Recovery strategy

When a worker dies mid-step or a step has no matching worker, the step is **failed, not retried**:

- The step may have partially executed (side effects, partial writes)
- Retrying non-idempotent steps could cause data corruption
- Users can re-trigger the task manually or via `on_error` hooks

A step with its own [`retry:`](/guides/retry/) is retried after a lost worker. The retry of a pod step first removes the pod that the lost worker left; see [Retry + pods](/guides/retry/#retry--pods).

## Worker reactivation

If a worker comes back online after being marked inactive, it is automatically reactivated on its next heartbeat. It can then claim new steps normally.

## Data retention

Data retention is configured separately from recovery, in its own `retention` section. See [Retention](/operations/retention/) for details.

## Recovery visibility

Recovery events are logged as server events on affected jobs, visible in:
- The "Server Events" panel on the job detail page in the UI
- The `_server` step logs via API: `GET /api/jobs/{id}/steps/_server/logs`
