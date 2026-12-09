# Retry on `type: task` steps — Design

Revision 1 (2026-12-09). Builds on Phase A (PR #26, branch
`fix/task-step-retry-timeout`), which makes `retry:` have no effect on a
`type: task` step on every path. This spec makes it work. Branch
`feat/task-step-retry`, stacked on Phase A while #26 is open.

## 1. Problem

A user writes `retry:` on a `type: task` step (step-level, or on the
`type: task` action) and expects a failed child job to run again. After
Phase A, `retry:` there has no effect and validation warns.

It was turned off because a retry of a task step must start a NEW child job,
and the parent step had no way to tell its current child from an earlier one.
Before Phase A, a step timeout reset a task row to `ready` while its child
still ran, dispatch created a second child, and either child could settle the
step (Phase A, decision 8 "Known limit").

The code today (Phase A applied):

- **Dispatch.** `handle_task_steps_pass` (`settlement/dispatch.rs:470`)
  takes every `ready` `type: task` row. `JobStepRepo::claim_task_dispatch`
  (`stroem-db/src/repos/job_step.rs:767`) moves it `ready` → `running` while
  its task stamp is the one the pass resolved with, then
  `create_job_for_task_inner` creates the child. Neither reads `retry_at`.
- **After the claim**, a dispatcher writes the row again on a creation error
  (`fail_task_dispatch`, `expected = Running`, checks status + task stamp)
  and always persists the rendered input (`update_input`, unguarded).
- **Child result.** `Settlement::propagate` (`settlement/propagate.rs`)
  writes `completed` / `cancelled` / `failed` (`"Child job <id> failed"`),
  each only while the step is `running` (Phase A), then advances the parent.
  It runs once per child, from the child's terminal-handling claim
  (`settlement/mod.rs:429`).
- **Retry of other steps.** `JobStepRepo::fail_or_retry` resets a row to
  `ready` with `retry_at`, and `Settlement::step_failed` does NOT advance on
  `RetryScheduled`: a worker claims the row when `retry_at` is due
  (`claim_ready_step`). A task row has no worker. Nothing on the server reads
  `retry_at`, and nothing advances a job when it passes.
- **Recovery.** Phase 2.1 cancels a live `type: task` child whose parent step
  is not `running`. Phase 4.5 skips jobs that have a `ready` step; Phase 4.6
  re-advances only deferred `ready` rows.
- **Lineage.** A child has `source_type = 'task'`, `parent_job_id`,
  `parent_step_name`. The job detail API lists every child of a task step in
  `child_jobs[]` (`web/api/jobs.rs:478`), identifiers only.

## 2. Goals and non-goals

Goals:

- G1. `retry:` on a `type: task` step or action re-runs the step as a NEW
  child job, after `delay` with `backoff` / `jitter`, up to `max_attempts`
  executions.
- G2. Each attempt has at most one child that can settle it. An earlier
  child never changes the step, and recovery cancels it.
- G3. Durable: a server stop or a leader change does not lose a scheduled
  retry.
- G4. No new YAML.

Non-goals:

- Retry of approval steps (TODO.md, "Approval steps with `retry`
  configured"). The wake-up of § 4.5 could serve them later.
- The task-level retry delay on a retry job's root steps (TODO.md, "The
  task-level retry delay does not apply…"): creation dispatches those steps
  before `retry_at` is stamped; this spec does not change that.
- Local `stroem run`: it has no retry for any step.
- `agent_tool` children: unchanged.
- Durable cancellation (TODO.md, "Cancellation is not durable").

## 3. Decisions for the user

Proposed; none is decided yet. Each has a recommendation.

| # | Question | Recommendation | Alternatives |
|---|---|---|---|
| D1 | Which failures retry | A child that ends `failed`, and a step timeout. Not a child that ends `cancelled`, and not a dispatch failure. § 4.2. | (b) Also dispatch failures, like a worker step's claim-time render failure, which retries. (c) Also a child that its own job `timeout:` ended: it ends `cancelled` through `Settlement::cancel`, the same as a user cancel, so this needs a persisted cancel reason (a new column). |
| D2 | Activation | No opt-in. Every `retry:` on a task step or action starts to work when a replica runs this release. A release-note callout lists it. | A server switch, off by default for one release. |
| D3 | Hooks of a failed child | Each child is a whole job: its task-level `on_error` fires once per failed attempt (workspace-level hooks never fire for a child job, `fire_hooks`). The parent's hooks fire only when the parent job ends. | Suppress the child's `on_error` when its failure scheduled a retry. `propagate` runs before the child's hooks in the same terminal handling (`settlement/mod.rs:429-513`), so it can return the outcome. |
| D4 | The child task's own task-level `retry:` | Unchanged: a child job never retries at task level (`terminal::plan` gates on top-level). | Use it as the step's default when neither the step nor the action has `retry:`. |
| D5 | Overlap after a timeout | Accept it and document it. The earlier child is cancelled at once, but its running worker steps stop only at the worker's next cancellation poll, so the next attempt can start before they stop. `delay:` makes the overlap less likely. | Dispatch the next attempt only when earlier children have no `running` step. An interrupted cancel leaves such a step `running` (TODO.md, "Cancellation is not durable"), so this can block the step until its timeout. |
| D6 | Wake-up when `retry_at` is due | An in-process timer on the replica that scheduled the retry, plus a new recovery phase as the durable fallback. § 4.5. | The recovery phase only: the delay is then rounded up to the next sweep (`sweep_interval_secs`, 60 s by default). |
| D7 | UI | Show "attempt N" on each child job link when a step has more than one child. The attempt counter and the Retry History panel already work for rows with a budget. | No UI change. |
| D8 | Release | Release Phase A first (it fixes a bug and is MERGE-READY), and this feature in a later release. | Release both together. |

## 4. Design

### 4.1 Attempt and child identity

A new column, `job.parent_step_attempt INTEGER NULL` (migration 056). A
`type: task` child carries the `retry_attempt` of the parent row it was
created for, written by the child's own `INSERT` in the creation transaction.

- The attempt comes from the dispatch claim: `claim_task_dispatch` returns
  `Option<i32>` (`RETURNING retry_attempt`), `None` when it lost. The
  dispatcher passes that value to child creation and to every write it makes
  after the claim (§ 4.3).
- **Current child** of a step: a job with the step's `parent_job_id` and
  `parent_step_name` whose `parent_step_attempt` equals the row's
  `retry_attempt`. Every other live child of the step is a **stale child**.
- `NULL` (a child created before migration 056, or by a replica that runs an
  older release) matches any attempt: the Phase A status-only rule.
- At most one child per attempt: the claim is a compare-and-set, so one
  dispatcher per attempt creates a child, and every retry increments
  `retry_attempt`.

Why a stamp on the child, and not a `job_step.current_child_job_id` pointer:

- It is written in the same `INSERT` as the child. A pointer written after
  `create_job_for_task_inner` returns misses a child that settles at creation
  (`Settlement::reconcile`) and a server stop between creation and the write.
  A pointer written in the claim needs a job id chosen before creation; that
  works too, but:
- every child keeps its attempt number, which the API and UI show (§ 4.7). A
  single pointer on the step names only the latest child.

### 4.2 Which failures retry (D1)

| Path | Phase A | This spec (D1 as recommended) |
|---|---|---|
| Current child ends `failed` | step `failed` | `fail_or_retry`: retry while budget is left |
| Step timeout (recovery Phase 2) | step `failed`; Phase 2.1 cancels the child | retry while budget is left; Phase 2.1 cancels the now-stale child (§ 4.6) |
| Current child ends `cancelled` (a user cancel of the child, the child's own job `timeout:`, a cancel of the parent) | step `cancelled` | unchanged, no retry |
| Dispatch failure (`fail_task_step`: depth, pin load, render, child creation) | step `failed` | unchanged, no retry |
| A step of a job that is no longer `pending`/`running` | never retried | unchanged |
| `for_each` placeholder | never retried | unchanged; each instance row retries its own child |

### 4.3 Writes that check the attempt

Each write that applies a child's result, or a dispatcher's outcome, applies
only to the attempt it belongs to. "Checks the attempt" means
`AND retry_attempt = $attempt` in the same `UPDATE`, or a check on the row
that `fail_or_retry` locks; a child whose stamp is `NULL` adds no check.

- **`propagate`, child `completed`:** `mark_completed_if_running` checks the
  attempt.
- **`propagate`, child `cancelled`:** `mark_cancelled` checks the attempt.
  Without it, Phase 2.1's cancel of a stale child would cancel the next
  attempt's running step.
- **`propagate`, child `failed`:** `fail_or_retry` with
  `expected = [Running]` and a new precondition, `expected_attempt:
  Option<i32>`, checked on the locked row; `NotApplied` otherwise. It goes
  through `Settlement::step_failed`, so the `[retry]` / exhausted lines go
  to the parent's server log as for any step:
  - `RetryScheduled`: start the wake-up (§ 4.5); the parent is not advanced.
  - `Failed`: advance the parent (as today).
  - `NotApplied`: log "child result not applied" (as Phase A); advance.
- **Dispatcher writes after the claim:** `fail_task_dispatch` with
  `expected = Running`, and `update_input`, check the claimed attempt. A
  dispatcher of attempt N that is slower than the step timeout cannot fail
  attempt N+1 or overwrite its input. The child it creates late carries N, so
  it is stale and Phase 2.1 cancels it.
- **Phase 2 step timeout:** no change. `claimed_step_failed` already expects
  the claim (`worker_id`, `started_at`); the dispatch claim sets `started_at`,
  so it differs per attempt.
- **`agent_tool` children:** unchanged.

### 4.4 A waiting row is not dispatched early

A retried task row is `ready` with `retry_at`, as a worker row is.

- `handle_task_steps_pass` reads the database time once at its start
  (`SELECT NOW()`) and skips every `ready` task row with `retry_at` after it.
  A sibling step that settles therefore cannot dispatch a waiting row, and the
  pre-claim failure paths (`fail_task_dispatch`, `expected = Ready`) never
  run for one.
- `claim_task_dispatch` adds `AND (retry_at IS NULL OR retry_at <= NOW())`.
  The database clock decides. A row due at the start of the pass is due at
  its claim, which comes later.

### 4.5 Wake-up when `retry_at` is due (D6)

- **Fast path.** On `RetryScheduled` for a `type: task` row (from `propagate`
  or from the Phase 2 timeout), the replica spawns a task that sleeps
  `delay_secs` and then calls `Settlement::advance(job)`; with no delay it
  advances at once. A stopped replica loses its timers.
- **Durable path.** New recovery Phase 4.7 (leader): `advance` every
  `pending`/`running` job that has a `ready`, non-deferred `type: task` row
  with `retry_at <= NOW()`. Bounded and resumable like Phase 4.6
  (`StalledSweepBounds`, a cursor, one beat per job; a failed listing is
  logged and the sweep goes on). When a timer is lost, the retry starts at
  most one sweep (`sweep_interval_secs`, 60 s by default) after `retry_at`.
- Both are safe to repeat: `advance` is idempotent, and the claim lets one
  dispatcher win. A timer that fires on a terminal job does nothing.
- The listing reads `ready` rows, which are few. The implementation checks
  its plan; a new index, if one is needed, goes in its own migration (AGENTS.md,
  Database tripwire).

### 4.6 Stale children (Phase 2.1)

`JobRepo::list_orphaned_task_children` lists a live `type: task` child when
its parent step is not `running`, OR when the child's `parent_step_attempt`
is not `NULL` and differs from the step's `retry_attempt`.

- This covers a timeout retry with no delay, where the timer re-dispatches
  and the step is `running` with the next child before Phase 2.1 runs: the
  status-only rule would never list the earlier child.
- It also covers the late child of a slow dispatcher (§ 4.3).
- The stale child's `propagate` is a no-op (§ 4.3); the parent is advanced.
- `Settlement::reconcile` (`get_settled_descendants_with_running_parent_step`)
  is unchanged. It can list a settled stale child while the step runs a later
  attempt; that child then gets its own terminal handling, and `propagate`
  does not apply its result. Adding the attempt check there would leave a
  stale child that settles at creation without terminal handling.
- CONTEXT.md renames "Orphaned task child" to "Stale task child" with the new
  definition.

### 4.7 Lineage and display

- Every attempt's child: `source_type = 'task'`, the same `parent_job_id`,
  `parent_step_name` and `source_id`, and `parent_step_attempt`.
- No `retry_of_job_id` between children: that column is task-level retry
  lineage; it feeds the redaction closure and the "Later runs" card.
- Redaction is unchanged: each child reaches its parent through
  `parent_job_id`. `child_jobs[]` stays identifiers only; the new `attempt`
  field is an integer.
- The parent row's `retry_history` gets one entry per failed attempt, with
  `error` "Child job <id> failed" or "Step timed out" (today's texts).
- API: each `child_jobs[]` entry gets `"attempt"` (`null` for an unstamped
  child). MCP `get_job` returns the same body.
- UI (D7): § 3.

### 4.8 Interactions

- **`continue_on_failure`:** applies after the last attempt, as for a worker
  step.
- **Cancel of the parent while a row waits:** `cancel_pending_steps` cancels
  the `ready` row; a later timer finds a terminal job.
- **Parent job `timeout:`:** retries do not extend it; recovery Phase 3
  cancels the parent and its children.
- **Step `timeout:`:** per attempt (the claim sets `started_at`). This includes
  the server `default_step_timeout`, so a child that runs longer than the
  default now uses up the budget before the step fails.
- **`for_each` with a task action:** each instance row retries its own child;
  the placeholder never retries (Phase A).
- **Pinned task (`ref:`, templated ref):** the task stamp stays on the row
  through `fail_or_retry`, so every attempt runs the same commit.
- **Unpinned task:** a same-workspace child of an unpinned parent takes the
  parent's revision at every attempt. A cross-workspace child takes the other
  workspace's current revision at each dispatch, as the first attempt does.
- **Input:** rendered again at each dispatch, as a worker step's input is at
  each claim; the values change only if a secret or connection changed.
- **File inputs:** `FileGrant::TaskChild` (A2 against the parent) applies to
  every attempt, so each child gets the same files.
- **Restart and Re-run:** a new job; its task rows start at attempt 0. Carried
  rows copy no retry state (`restart::Seed`).
- **Depth limit:** unchanged; exceeded is a dispatch failure (no retry, D1).
- **Metrics:** none new.

### 4.9 Removal of the Phase A rule

- `fail_or_retry`: remove the `action_type = 'task'` never-retry. Keep the
  placeholder and terminal-job rules.
- `build_step`: write the retry columns for a task row again.
- Validation: remove the two warnings (`retry:` on a step that uses a
  `type: task` action, and on a `type: task` action). The range check of
  action-level `retry:` stays a separate TODO.
- The Phase A tests that assert "no retry" now assert the retry.

## 5. Rollout (D2, D8)

- Migration 056: `ALTER TABLE job ADD COLUMN IF NOT EXISTS parent_step_attempt
  INTEGER` (nullable, no default: a catalog-only change). An older binary does
  not start after it (sqlx `VersionMissing`); a rollback deletes the history
  row, and the migration stays re-runnable.
- No new YAML: a `retry:` that is already on a task step or action starts to
  work (D2).
- Upgrade every server replica, then rely on the retry. In a mixed fleet:
  - an older replica creates children with no stamp, which match any attempt;
  - an older replica's `propagate` does not check the attempt, so a stale
    child that settles while a later attempt runs can settle that attempt
    (only after a timeout retry, while the earlier child is still live);
  - a Phase A replica never retries a task row; a replica older than Phase A
    can still reset it on a timeout and start a second child.
- Workers: no change. The UI is embedded in the server.
- E2E: `tests/e2e.sh` gets a case (§ 6).

## 6. Tests (each one RED before its fix)

stroem-db:

1. `fail_or_retry` retries a `type: task` row (the Phase A test, inverted).
2. `fail_or_retry` with `expected_attempt` that differs: `NotApplied`, row
   unchanged.
3. `claim_task_dispatch` refuses a row whose `retry_at` is in the future, and
   returns the attempt when it wins.
4. `fail_task_dispatch` (`Running`), `update_input`,
   `mark_completed_if_running` and `mark_cancelled` with an earlier attempt:
   nothing written.
5. `list_orphaned_task_children`: lists a child of an earlier attempt under a
   `running` step; does not list the current child or a `NULL`-stamped child
   of a `running` step.
6. The Phase 4.7 listing: a due row is listed; a row not yet due, a deferred
   row, and a row of a terminal job are not.

stroem-server (`tests/task_step_retry_test.rs`):

7. The child fails once, then succeeds: the step and the job complete; two
   children with attempts 0 and 1; one `retry_history` entry that names the
   first child.
8. Every attempt fails (`max_attempts: 2`): two children, the step fails, the
   parent's `on_error` fires once; with `continue_on_failure` the job
   completes.
9. Action-level `retry:` on a `type: task` action retries.
10. Timeout retry with no delay: the next child starts; Phase 2.1 cancels the
    earlier child although the step is `running`; that cancel leaves the next
    attempt `running`.
11. A stale child that completes after the next attempt started does not
    settle the step; the current child's result does.
12. Delay: a sibling step that settles before `retry_at` does not dispatch
    the waiting row; Phase 4.7 dispatches it after `retry_at` (set in the past
    by SQL); the timer dispatches it after a 1 s delay without a sweep.
13. A slow dispatcher of an earlier attempt cannot fail the current attempt
    (`fail_task_dispatch` with the earlier attempt).
14. A child that ends `cancelled`: the step is `cancelled`, no retry.
15. A dispatch failure (render error): the step fails, no retry.
16. The parent is cancelled while a row waits: the row is `cancelled` and no
    child is created later.
17. `for_each` over a task action: one instance retries, the others do not;
    the placeholder never retries.
18. A pinned task step: the second child has the same revision.
19. A `type: file` input reaches the second child.
20. A `NULL`-stamped child settles a `running` step (compatibility).
21. Each failed child fires its own task-level `on_error` (D3 as recommended).
22. The job detail API returns `child_jobs[].attempt`.

Other crates and the UI:

23. stroem-common validation: no warning for `retry:` on a `type: task` step
    or action (the Phase A test, inverted).
24. `job_creator` unit test: `build_step` writes the budget for a task action
    (inverted).
25. UI (vitest): the child job links show the attempt when a step has more
    than one child (D7).
26. `tests/e2e.sh`: a child task that fails on its first run (a marker file)
    and succeeds on the second.

## 7. Documentation

- `guides/retry.md`: retry on `type: task` steps (which failures, a new child
  per attempt, overlap after a timeout, hooks, delay granularity); remove
  "has no effect".
- `reference/workflow-yaml.md`, `guides/action-types.md`, `guides/loops.md`:
  remove "has no effect" and the validation warning.
- `operations/recovery.md`: Phase 2.1 (stale children), new Phase 4.7.
- `docs/internal/architecture/job-lifecycle.md` § Retry Mechanism and § Task
  Actions; `operations.md` (phase list); `CONTEXT.md` ("Stale task child",
  "Current child").
- `docs/internal/TODO.md`: the Phase B Roadmap entry `[x]`; the 2026-09-08
  entry ("Step retry is honoured only on the seven `fail_step` paths") gets
  the `type: task` part done.
- `docs/internal/stroem-v2-plan.md` if the plan status changes; llms.txt
  regenerated.
