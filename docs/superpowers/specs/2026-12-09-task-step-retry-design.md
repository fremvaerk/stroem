# Retry on `type: task` steps — Design

Revision 2 (2026-12-09). Builds on Phase A (PR #26, branch
`fix/task-step-retry-timeout`), which makes `retry:` have no effect on a
`type: task` step on every path. This spec makes it work. Branch
`feat/task-step-retry`, stacked on Phase A while #26 is open.

Revision 2 answers the first Codex spec review (14 findings). The main
changes: the dispatch claim and the child's `INSERT` are one transaction
(§ 4.2); the step keeps its input template (§ 4.3); a server switch is the
activation boundary, and only rows created with it on can retry (§ 4.10).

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
  takes every `ready` `type: task` row and renders the stored `step.input`
  (`:681`). `JobStepRepo::claim_task_dispatch` (`stroem-db/src/repos/job_step.rs:767`)
  moves the row `ready` → `running` (status + task stamp, in its own
  statement); then the dispatcher overwrites `step.input` with the rendered
  values (`update_input`, `:904`) and `create_job_for_task_inner` creates
  the child in a separate transaction (`job_creator.rs:700`). Neither reads
  `retry_at`.
- **Before and after the claim**, a dispatcher fails the row with
  `fail_task_dispatch` (`expected = Ready` before, `Running` after), which
  checks only the status and the task stamp; `stamp_task_pin` (`:1394`)
  checks only `ready` and an empty stamp.
- **Worker steps** render their input from the flow definition at every
  claim (`web/worker_api/rendering.rs::render_step_input`), so a worker
  retry renders the template again, never the rendered values.
- **Child result.** `Settlement::propagate` writes `completed` /
  `cancelled` / `failed` (`"Child job <id> failed"`), each only while the
  step is `running` (Phase A), then advances the parent. It runs once per
  child, from the child's terminal-handling claim (`settlement/mod.rs:429`),
  before the child's own hooks.
- **Retry of other steps.** `JobStepRepo::fail_or_retry` resets a row to
  `ready` with `retry_at = Utc::now() + delay` (application clock), and
  `Settlement::step_failed` does not advance on `RetryScheduled`: a worker
  claims the row when `retry_at` is due. A task row has no worker; nothing on
  the server reads `retry_at` or advances a job when it passes.
- **Step timeout.** Phase 2 fails a timed-out row through
  `claimed_step_failed` with `StaleStepInfo::claim()`, which is `None` for a
  task row (no `worker_id`), so the write checks only `running`.
- **Recovery.** Phase 2.1 cancels a live `type: task` child whose parent step
  is not `running`. Phase 4.5 skips jobs that have a `ready` step; Phase 4.6
  re-advances only deferred `ready` rows. `Settlement::reconcile` handles a
  terminal child only while its parent step is `running`.
- **Defaults.** No server step or job timeout by default
  (`default_step_timeout`, `default_job_timeout`); a retry `delay` is 30 s by
  default and at least 1 s.

## 2. Goals and non-goals

Goals:

- G1. `retry:` on a `type: task` step or action, used by a flow step,
  re-runs the step as a NEW child job, after `delay` with `backoff` /
  `jitter`, up to `max_attempts` executions.
- G2. Each attempt has at most one child that can settle it. An earlier
  child never changes the step, and recovery cancels it.
- G3. Durable: a server stop or a leader change does not lose a scheduled
  retry and does not leave a step `running` with no child.
- G4. No new YAML.

Non-goals:

- Retry of approval steps (TODO.md, "Approval steps with `retry`
  configured").
- The task-level retry delay on a retry job's root steps when they are
  dispatched at creation (TODO.md, "The task-level retry delay does not
  apply…"). § 4.9 only keeps that update from shortening a step's own delay.
- A `type: task` action used directly as a hook: the hook job is a top-level
  job of the target task; the action's `retry:` does not apply (the target
  task's task-level `retry:` does).
- Local `stroem run`: it has no retry for any step.
- `agent_tool` children: unchanged.
- Durable cancellation (TODO.md, "Cancellation is not durable").

## 3. Decisions for the user

Proposed; none is decided yet. Each has a recommendation.

| # | Question | Recommendation | Alternatives |
|---|---|---|---|
| D1 | Which failures retry | A current child that ends `failed`, and a step timeout while the current child is live. Not a child that ends `cancelled`, and not a dispatch failure. § 4.4. | (b) Also dispatch failures, like a worker step's claim-time render failure, which retries. (c) Also a child that its own job `timeout:` ended: it ends `cancelled` through `Settlement::cancel`, the same as a user cancel, so this needs a persisted cancel reason (a new column). |
| D2 | Activation | A server switch, `task_step_retry`, off by default. The operator turns it on after every server replica runs this release. Only rows created while it is on get a budget (§ 4.10). | No switch: every `retry:` on a task step or action works at once, with a documented rollout window (§ 5). |
| D3 | Hooks of a failed child | Each child is a whole job: its task-level `on_error` fires once per failed attempt (workspace-level hooks never fire for a child job, `fire_hooks`). The parent's hooks fire only when the parent job ends. | Suppress the child's `on_error` when its failure scheduled a retry. `propagate` runs before the child's hooks in the same terminal handling (`settlement/mod.rs:429-513`), so it can return the outcome. |
| D4 | The child task's own task-level `retry:` | Unchanged: a child job never retries at task level (`terminal::plan` gates on top-level). | Use it as the step's default when neither the step nor the action has `retry:`. |
| D5 | Overlap after a timeout | Accept it and document it. Phase 2.1 asks for the earlier child's cancel in the same sweep (or a later one under backlog, § 4.7), and its running worker steps stop only at the worker's next cancellation poll, so the next attempt can start before they stop. A longer `delay:` makes the overlap less likely. | Dispatch the next attempt only when earlier children have no `running` step. An interrupted cancel leaves such a step `running` (TODO.md, "Cancellation is not durable"), so this can block the step until its timeout. |
| D6 | Wake-up when `retry_at` is due | An in-process timer on the replica that scheduled the retry, plus a new recovery phase as the durable fallback. § 4.6. | The recovery phase only: a retry then starts up to one sweep (`sweep_interval_secs`, 60 s by default) after `retry_at`. |
| D7 | UI | Show "attempt N" on each child job link when a step has more than one child. The attempt counter and the Retry History panel already work for rows with a budget. | No UI change. |
| D8 | Release | Release Phase A first (it fixes a bug and is MERGE-READY), and this feature in a later release. | Release both together. |
| D9 | An out-of-range `retry:` on a `type: task` action (action-level `retry:` is never range-checked, TODO.md) | `build_step` clamps a task row's budget to the validated range: at most 10 executions, `delay` at most 1 h. Worker rows are unchanged. | Reject it in validation (an error): a workspace that loads today may then fail to load. |

## 4. Design

### 4.1 Attempt and child identity

A new column, `job.parent_step_attempt INTEGER NULL` (migration 056). A
`type: task` child carries the `retry_attempt` of the parent row it was
created for, written by the child's own `INSERT`.

- **Current child** of a step: the job with the step's `parent_job_id` and
  `parent_step_name` whose `parent_step_attempt` equals the row's
  `retry_attempt`. Every other live child of the step is a **stale child**.
- At most one child per attempt: the claim (§ 4.2) is a compare-and-set on the
  attempt, and every retry increments `retry_attempt`.
- An **unstamped** child (`NULL`: created before migration 056, or by a
  replica that runs an older release) is never a current child. Its row
  cannot retry (§ 4.4), so it has only attempt 0, and the Phase A
  status-only rule applies to its result.

Why a stamp on the child, and not a `job_step.current_child_job_id` pointer:
the stamp is written by the same `INSERT` as the child, and every child keeps
its attempt number, which the API and UI show (§ 4.8). A pointer on the step
names only the latest child.

### 4.2 Dispatch: one transaction for the claim and the child

The pass reads the database time once (`SELECT NOW()`) and the rows. For
each `ready` task row it skips a row with `retry_at` after that time, and
keeps the `retry_attempt` it read (the **observed attempt**).

Before the claim (unchanged order: depth, pins, render): every write checks
the observed attempt. `fail_task_dispatch` (`expected = Ready`) and
`stamp_task_pin` add `AND retry_attempt = $observed`. A dispatcher that
stalled on a pin load while the row moved to a later attempt writes nothing.

The claim moves into `create_job_for_task_inner`'s creation transaction (as
`link_retry_tx` does for task-level retry), before the child's `INSERT`:

1. `SELECT status FROM job WHERE job_id = $parent FOR SHARE`; a parent that is
   not `pending`/`running` → rollback, nothing written.
2. `UPDATE job_step SET status = 'running', started_at = NOW(), input = $display
   WHERE job_id AND step_name AND status = 'ready' AND <task stamp>
   AND retry_attempt = $observed AND (retry_at IS NULL OR retry_at <= NOW())`;
   0 rows → rollback, a typed "lost" result, nothing written.
3. The child's `INSERT` with `parent_step_attempt = $observed`, then the
   rest of creation (steps, files, pins).

Results:

- A server stop cannot leave the row `running` with no child, or a child
  whose row was not claimed (G3).
- A parent cancel serialises with the claim on the job row: if the cancel
  commits first, the claim sees a terminal parent and creates nothing; if the
  claim commits first, `Settlement::cancel` finds the step `running` and the
  child in its child scan.
- A child creation error is now a failure before the claim
  (`fail_task_dispatch`, `expected = Ready`, observed attempt).
- The display input (`$display`, bucket C when the owner differs) is written
  in the claim, so a lost dispatcher never overwrites it.
- `mark_running_if_pending_server` (parent `pending` → `running`) stays after
  the commit: an `UPDATE` of the job row after `FOR SHARE` in the same
  transaction could deadlock two dispatchers of one parent.
- Lock order: parent job, parent step, child job. `fail_or_retry` and
  `release_claim` already take the job before the step.

### 4.3 Input: render the template, never the rendered values

A new column, `job_step.input_template JSONB NULL` (migration 056). `build_step`
writes the step's input template there for a `type: task` row (the value it
writes to `input` today); the deferred-row resolve writes it the same way.

- Dispatch renders `input_template` at each attempt; `input` is the display
  copy that the claim overwrites. A literal that looks like a template is
  rendered once per attempt, never twice (AGENTS.md "Render a value once").
- A row with no template (created by an older release) renders `input` as
  today; it is never retried (§ 4.4), so its `input` is still the template
  at its only dispatch.
- Each attempt renders with the context of its dispatch, as a worker retry
  does at its claim: upstream outputs and the job input are fixed; a secret,
  a connection or global state can have changed. A cross-workspace
  connection field gets the connection name again, never an expanded object.
- File inputs come from the parent job's `JobFiles`, fixed at job creation,
  so every attempt selects the same files; `FileGrant::TaskChild` (A2 against
  the parent) applies to every child.

### 4.4 Which failures retry (D1)

`fail_or_retry` retries a `type: task` row only when all of these hold:

- it has a budget (§ 4.10: created with the switch on) and an
  `input_template` (created by this release);
- the failure belongs to the current attempt: the caller passes
  `expected_attempt`, checked on the locked row;
- the failure comes from a stamped current child (child `failed`) or from a
  timeout while the stamped current child is live (below).

| Path | Phase A | This spec |
|---|---|---|
| Current child ends `failed` | step `failed` | `fail_or_retry(expected = [Running], expected_attempt = child's stamp)`: retry while budget is left |
| Unstamped child ends `failed` | step `failed` | unchanged: `failed`, no retry |
| Step timeout (Phase 2) | step `failed`; Phase 2.1 cancels the child | in the locked write (lock order parent job, step, child job): the selected attempt must still be the row's; the stamped current child is read `FOR SHARE`. Live → retry while budget is left. Already terminal → `NotApplied`: its own propagation settles the step (so a child the user cancelled ends the step `cancelled`, D1). None (unstamped) → `failed`, no retry. |
| Current child ends `cancelled` | step `cancelled` | unchanged, no retry |
| Dispatch failure (`fail_task_step`: depth, pin load, render, child creation) | step `failed` | unchanged, no retry |
| A step of a job that is no longer `pending`/`running` | never retried | unchanged |
| `for_each` placeholder | never retried | unchanged; each instance row retries its own child |

Phase 2 and Phase 3 in one sweep: Phase 2 can schedule a retry, then Phase 3
cancels the timed-out job; the cancel cancels the `ready` row, or (after a
dispatch) the new child through the parent's cancel.

The `retry_history` contract is unchanged: one entry per attempt that was
retried (`error` "Child job <id> failed" or "Step timed out"); the last
failure is only in `error_message`.

### 4.5 Child results check the attempt

- **Child `completed`:** `mark_completed_if_running` adds
  `AND retry_attempt = $stamp` (no check for an unstamped child).
- **Child `cancelled`:** `mark_cancelled` the same. Without it, Phase 2.1's
  cancel of a stale child would cancel the next attempt's step.
- **Child `failed`:** `fail_or_retry` through `Settlement::step_failed`
  (§ 4.4), so the `[retry]` / exhausted lines go to the parent's server log as
  for any step. `RetryScheduled` → start the wake-up (§ 4.6); `Failed` →
  advance the parent; `NotApplied` → log "child result not applied", advance.
- **`agent_tool` children:** unchanged.

### 4.6 Wake-up when `retry_at` is due (D6)

- **Deadline in the database.** `fail_or_retry` writes
  `retry_at = NOW() + make_interval(secs => $delay)`, the clock that the claim
  compares against (the pin-release path already does this). This applies to
  every step.
- **Fast path.** On `RetryScheduled` for a `type: task` row, the replica
  spawns a task that sleeps the delay plus 1 s and then calls
  `Settlement::advance(job)`. A stopped replica loses its timers.
- **Durable path.** New recovery Phase 4.7 (leader): `advance` every
  `pending`/`running` job that has a `ready`, non-deferred `type: task` row
  with `retry_at <= NOW()`. Bounded and resumable like Phase 4.6
  (`StalledSweepBounds`, a cursor, one beat per job; a failed listing is
  logged and the sweep goes on).
- Both are safe to repeat: `advance` is idempotent, and the claim lets one
  dispatcher win. A timer that fires on a terminal job does nothing.
- `on_suspended` hooks fire only for the approval steps that THIS call moved
  to `suspended` (`mark_suspended` returns whether it won). Today two
  concurrent `advance` calls can both see a step go `ready` → `suspended`
  and both fire the hooks; the timer and the sweep add such concurrent calls.
- The listing reads `ready` rows, which are few. The implementation checks its
  plan; a new index, if one is needed, goes in its own migration (AGENTS.md,
  Database tripwire).

### 4.7 Stale children and terminal handling

- **Phase 2.1:** `JobRepo::list_orphaned_task_children` lists a live
  `type: task` child when its parent step is not `running`, OR when the child
  is stamped and its stamp differs from the step's `retry_attempt`. An
  unstamped child under a `running` step is not listed: its row has only
  attempt 0.
- The stale child's `propagate` is a no-op (§ 4.5); the parent is advanced.
- **Reconcile:** `get_settled_descendants_with_running_parent_step` becomes
  "terminal, drained, not yet handled": a `type: task` descendant that is
  terminal, has no `running`/`claimed` step, and has no terminal-handling
  claim (`metrics_recorded_at IS NULL`), whatever its parent step's status.
  A stale child that settles at creation after a later attempt finished the
  step still gets its hooks and log archive; handled children are no longer
  listed again. (This also covers the TODO.md entry "A child that settles
  at creation can lose its own terminal handling".)
- **Bounds:** Phase 2.1 and Phase 4.7 do at most 50 jobs per sweep and start
  no new work after 60 s. Under a backlog, a cancel or a wake-up waits for a
  later sweep; there is no one-sweep bound.
- CONTEXT.md renames "Orphaned task child" to "Stale task child" with the new
  definition, and adds "Current child".

### 4.8 Lineage and display

- Every attempt's child: `source_type = 'task'`, the same `parent_job_id`,
  `parent_step_name` and `source_id`, and `parent_step_attempt`.
- No `retry_of_job_id` between children: that column is task-level retry
  lineage; it feeds the redaction closure and the "Later runs" card.
- Redaction is unchanged: each child reaches its parent through
  `parent_job_id`. `child_jobs[]` stays identifiers only; the new `attempt`
  field is an integer.
- API: each `child_jobs[]` entry gets `"attempt"` (`null` for an unstamped
  child). MCP `get_job` returns the same body.
- UI (D7): § 3.

### 4.9 Interactions

- **`continue_on_failure`:** applies after the last attempt, as for a worker
  step.
- **Cancel of the parent while a row waits:** `cancel_pending_steps` cancels
  the `ready` row; a later timer finds a terminal job.
- **Parent job `timeout:`:** retries do not extend it; Phase 3 cancels the
  parent and its children.
- **Step `timeout:`:** per attempt (the claim sets `started_at`). This
  includes the server `default_step_timeout` when it is set.
- **`for_each` with a task action:** each instance row retries its own child;
  the placeholder never retries (Phase A).
- **Pinned task (`ref:`, templated ref):** the task stamp stays on the row
  through `fail_or_retry`, so every attempt runs the same commit.
- **Unpinned task:** a same-workspace child of an unpinned parent takes the
  parent's revision at every attempt. A cross-workspace child takes the other
  workspace's current revision at each dispatch, as the first attempt does.
- **Task-level retry job:** `create_retry_job` writes
  `retry_at = GREATEST(retry_at, <its deadline>)`, so a root task step whose
  first child already failed keeps its own (later) step deadline.
- **Restart and Re-run:** a new job; its task rows start at attempt 0 with a
  template. Carried rows copy no retry state (`restart::Seed`).
- **Depth limit:** unchanged; exceeded is a dispatch failure (no retry).
- **Metrics:** none new.

### 4.10 Activation (D2) and removal of the Phase A rule

- Server config `task_step_retry: bool`, default `false`. `build_step`
  writes a retry budget on a `type: task` row only when it is `true`
  (clamped, D9); otherwise none, as in Phase A. A row keeps the budget it was
  created with, so turning the switch off later stops only new rows.
- `fail_or_retry`: the Phase A `action_type = 'task'` never-retry becomes the
  § 4.4 conditions. Keep the placeholder and terminal-job rules.
- Validation: remove the two warnings (`retry:` on a step that uses a
  `type: task` action, and on a `type: task` action).
- The Phase A tests that assert "no retry" keep asserting it with the switch
  off, and assert the retry with it on.

## 5. Rollout

- Migration 056: `ALTER TABLE job ADD COLUMN IF NOT EXISTS parent_step_attempt
  INTEGER` and `ALTER TABLE job_step ADD COLUMN IF NOT EXISTS input_template
  JSONB` (nullable, no default: catalog-only changes). An older binary does
  not start after it (sqlx `VersionMissing`); a rollback deletes the history
  row, and the migration stays re-runnable.
- Upgrade every server replica, then turn `task_step_retry` on (D2). Before
  that, nothing retries.
- Rows from earlier releases never retry: a row created before this release
  has no `input_template`, and a child from an older replica has no stamp.
- If the switch is turned on while an older replica still runs: that
  replica's claim ignores `retry_at` (a waiting row can start early), its
  children have no stamp, and its `propagate` does not check the attempt (a
  stale child that settles can settle a later attempt). The docs say to turn
  the switch on only after the upgrade.
- Workers: no change. The UI is embedded in the server.

## 6. Tests (each one RED before its fix)

stroem-db:

1. `fail_or_retry` retries a `type: task` row that has a budget and a
   template; not one without a template; not with an `expected_attempt` that
   differs (`NotApplied`, row unchanged).
2. The timeout write of a task row: selected attempt 0, the row moved to
   attempt 1 → `NotApplied`; current child terminal → `NotApplied`; no
   stamped child → `failed`, no retry.
3. The claim in the creation transaction: lost on a future `retry_at`, on a
   different attempt, on a terminal parent; on a win, the child carries the
   attempt and the row the display input.
4. `fail_task_dispatch` (`Ready`) and `stamp_task_pin` with an earlier
   observed attempt: nothing written.
5. `mark_completed_if_running` and `mark_cancelled` with an earlier attempt:
   nothing written.
6. `list_orphaned_task_children`: lists a stamped child of an earlier attempt
   under a `running` step; not the current child, not an unstamped child of a
   `running` step.
7. The reconcile listing: a terminal, drained, unhandled stale child under a
   `completed` step is listed; a handled one is not.
8. The Phase 4.7 listing: a due row is listed; a row not yet due, a deferred
   row, a row of a terminal job are not; the cursor reaches a second page.
9. `fail_or_retry` writes `retry_at` from the database clock.
10. `create_retry_job`'s update keeps a later step deadline.

stroem-server (`tests/task_step_retry_test.rs`, switch on unless named):

11. The child fails once, then succeeds: the step and the job complete; two
    children with attempts 0 and 1; one `retry_history` entry that names the
    first child.
12. Every attempt fails (`max_attempts: 2`): two children; the step fails;
    `retry_history` has exactly one entry and `error_message` names the second
    child; the parent's `on_error` fires once; with `continue_on_failure` the
    job completes.
13. Action-level `retry:` on a `type: task` action retries; `max_attempts: 50`
    on the action is clamped to 10 executions (D9).
14. Timeout retry: the next child starts (retry `delay` forced due in the
    fixture); Phase 2.1 cancels the earlier child although the step is
    `running`; that cancel leaves the next attempt `running`.
15. A stale child that completes after the next attempt started does not
    settle the step; the current child's result does.
16. Delay: a sibling step that settles before `retry_at` does not dispatch the
    waiting row; Phase 4.7 dispatches it after `retry_at` (moved into the past
    by SQL); the timer dispatches it after a 1 s delay without a sweep.
17. The user cancels the current child and its worker holds the
    acknowledgement past the step timeout: Phase 2 does not retry; the step
    ends `cancelled`.
18. A dispatch failure (render error): the step fails, no retry.
19. The parent is cancelled while a row waits, and while a dispatcher is
    between its render and its claim: the row is `cancelled` and no child is
    created.
20. A child creation error after the render: the row fails from `ready`;
    no row is left `running` without a child.
21. Input: a literal that looks like a template, and a cross-workspace
    connection field, render the same on attempt 2 as on attempt 1.
22. `for_each` over a task action: one instance retries, the others do not;
    the placeholder never retries.
23. A pinned task step: the second child has the same revision.
24. A `type: file` input reaches the second child.
25. Compatibility: a row with no template, and a row whose child is
    unstamped, never retry (child failure and timeout); an unstamped child
    settles its `running` step.
26. Switch off: no budget on new task rows; behaviour as Phase A.
27. Each failed child fires its own task-level `on_error` (D3 as
    recommended).
28. Two concurrent `advance` calls with a `ready` approval sibling fire
    `on_suspended` once.
29. A stale child that settles at creation after the step completed gets its
    terminal handling (hooks, archive).
30. The job detail API returns `child_jobs[].attempt`.

Other crates and the UI:

31. stroem-common validation: no warning for `retry:` on a `type: task` step
    or action (the Phase A test, inverted).
32. `job_creator` unit tests: `build_step` writes the clamped budget and the
    template for a task action with the switch on, and no budget with it off.
33. UI (vitest): the child job links show the attempt when a step has more
    than one child (D7).
34. `tests/e2e.sh` (switch on): a child task that fails on its first run (a
    marker file) and succeeds on the second.

## 7. Documentation

- `guides/retry.md`: retry on `type: task` steps (the switch, which failures,
  a new child per attempt, overlap after a timeout, child hooks, a task
  action used as a hook, wake-up timing); remove "has no effect".
- `reference/workflow-yaml.md`, `guides/action-types.md`, `guides/loops.md`:
  remove "has no effect" and the validation warning.
- Server configuration reference: `task_step_retry`.
- `operations/recovery.md`: Phase 2.1 (stale children), Phase 4.7, the
  reconcile rule.
- `docs/internal/architecture/job-lifecycle.md` § Retry Mechanism and § Task
  Actions; `operations.md` (phase list); `CONTEXT.md` ("Stale task child",
  "Current child").
- `docs/internal/TODO.md`: the Phase B Roadmap entry `[x]`; the 2026-09-08
  entry ("Step retry is honoured only on the seven `fail_step` paths") gets
  the `type: task` part done; "A child that settles at creation can lose its
  own terminal handling" `[x]`.
- `docs/internal/stroem-v2-plan.md` if the plan status changes; llms.txt
  regenerated.
