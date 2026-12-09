# Retry on `type: task` steps — Design

Revision 3 (2026-12-09). Builds on Phase A (PR #26, branch
`fix/task-step-retry-timeout`), which makes `retry:` have no effect on a
`type: task` step on every path. This spec makes it work. Branch
`feat/task-step-retry`, stacked on Phase A while #26 is open.

Revision 2 answered the first Codex spec review: the dispatch claim and the
child's `INSERT` became one transaction (§ 4.2), the step keeps its input
template (§ 4.3), a server switch is the activation boundary (§ 4.10).
Revision 3 answers the second: an unstamped child is attempt 0 (§ 4.1);
eligibility is fixed when the row is created, deferred rows and `for_each`
instances included (§ 4.3); a timeout over a terminal child fails the step
(§ 4.4); the wake-up runs only the task dispatch pass (§ 4.6); reconcile and
approval handling stay unchanged; pre-existing gaps of job creation and
terminal handling are known limits (§ 5.1).

## 1. Problem

A user writes `retry:` on a `type: task` step (step-level, or on the
`type: task` action) and expects a failed child job to run again. After
Phase A, `retry:` there has no effect and validation warns.

It was turned off because a retry of a task step must start a NEW child job,
and the parent step had no way to tell its current child from an earlier one.
Before Phase A, a step timeout reset a task row to `ready` (and incremented
its `retry_attempt`) while its child still ran, dispatch created a second
child, and either child could settle the step (Phase A, decision 8 "Known
limit").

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
- **Deferred rows** (templated `ref:`) are written at creation with the flow
  step's `input`; the resolve (`settlement/deferred.rs:599`,
  `JobStepRepo` resolve `UPDATE` at `job_step.rs:1281`) rewrites the action
  and retry columns from the resolving replica's definition, not `input`.
  `for_each` instance rows copy the placeholder's columns one by one
  (`cascade.rs:532-560`).
- **Child result.** `Settlement::propagate` writes `completed` /
  `cancelled` / `failed` (`"Child job <id> failed"`), each only while the
  step is `running` (Phase A), then advances the parent. It runs once per
  child, after the child's terminal-handling claim (`settlement/mod.rs:429`)
  and before the child's own hooks.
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
  re-advances only deferred `ready` rows.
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
- G3. A server stop or a leader change does not lose a scheduled retry, and
  a dispatch never leaves its step `running` without a child.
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
- The pre-existing gaps of § 5.1.

## 3. Decisions for the user

Proposed; none is decided yet. Each has a recommendation.

| # | Question | Recommendation | Alternatives |
|---|---|---|---|
| D1 | Which failures retry | A current child that ends `failed`, and a step timeout while the current child is live. Not a child that ends `cancelled`, and not a dispatch failure. § 4.4. | (b) Also dispatch failures, like a worker step's claim-time render failure, which retries. (c) Also a child that its own job `timeout:` ended: it ends `cancelled` through `Settlement::cancel`, the same as a user cancel, so this needs a persisted cancel reason (a new column). |
| D2 | Activation | A server switch, `task_step_retry`, off by default. The operator turns it on after every server replica runs this release. Only rows created while it is on can retry (§ 4.10). | No switch: every `retry:` on a task step or action works at once, with a documented rollout window (§ 5). |
| D3 | Hooks of a failed child | Each child is a whole job: its task-level `on_error` fires once per failed attempt (workspace-level hooks never fire for a child job, `fire_hooks`). The parent's hooks fire only when the parent job ends. | Suppress the child's `on_error` when its failure scheduled a retry. `propagate` runs before the child's hooks in the same terminal handling (`settlement/mod.rs:429-513`), so it can return the outcome. |
| D4 | The child task's own task-level `retry:` | Unchanged: a child job never retries at task level (`terminal::plan` gates on top-level). | Use it as the step's default when neither the step nor the action has `retry:`. |
| D5 | Overlap after a timeout | Accept it and document it. Phase 2.1 asks for the earlier child's cancel in the same sweep (or a later one under backlog, § 4.7), and its running worker steps stop only at the worker's next cancellation poll, so the next attempt can start before they stop. A longer `delay:` makes the overlap less likely. | Dispatch the next attempt only when earlier children have no `running` step. An interrupted cancel leaves such a step `running` (TODO.md, "Cancellation is not durable"), so this can block the step until its timeout. |
| D6 | Wake-up when `retry_at` is due | An in-process timer on the replica that scheduled the retry, plus a new recovery phase as the durable fallback. § 4.6. | The recovery phase only: a retry then starts up to one sweep (`sweep_interval_secs`, 60 s by default) after `retry_at`. |
| D7 | UI | Show "attempt N" on each child job link when a step has more than one child. The attempt counter and the Retry History panel already work for rows with a budget. | No UI change. |
| D8 | Release | Release Phase A first (it fixes a bug and is MERGE-READY), and this feature in a later release. | Release both together. |
| D9 | An out-of-range `retry:` on a `type: task` action (action-level `retry:` is never range-checked, TODO.md) | `build_step` clamps a task row's budget to the validated range: at most 10 executions, `delay` at most 1 h. Worker rows are unchanged. | Reject it in validation (an error): a workspace that loads today may then fail to load. |
| D10 | A file-input template that selects between two attached files with global state | Document it: every attempt may use any file attached to the parent job (stable authorization), and the selection is rendered again at each attempt, like every other input field. | Freeze the selection of attempt 1 for later attempts (store the rendered file IDs). |

## 4. Design

### 4.1 Attempt and child identity

A new column, `job.parent_step_attempt INTEGER NULL` (migration 056). A
`type: task` child carries the `retry_attempt` of the parent row it was
created for, written by the child's own `INSERT`.

- The **attempt of a child** is `COALESCE(parent_step_attempt, 0)`: a child
  created before migration 056, or by a replica that runs an older release,
  counts as attempt 0.
- **Current child** of a step: the job with the step's `parent_job_id` and
  `parent_step_name` whose attempt equals the row's `retry_attempt`. Every
  other live child of the step is a **stale child**.
- At most one child per attempt from this release: the claim (§ 4.2) is a
  compare-and-set on the attempt, and every retry increments `retry_attempt`.
- A legacy row whose attempt was already spent (a timeout before Phase A set
  it to 1 while child 0 still ran): child 0 counts as attempt 0, so it is
  stale; Phase 2.1 cancels it and its result changes nothing. The row's
  attempt-1 child (dispatched by this release, stamped 1) is current. Such a
  row has no template, so it never retries again (§ 4.4).

Why a stamp on the child, and not a `job_step.current_child_job_id` pointer:
the stamp is written by the same `INSERT` as the child, and every child keeps
its attempt number, which the API and UI show (§ 4.8). A pointer on the step
names only the latest child.

### 4.2 Dispatch: one transaction for the claim and the child

The pass reads the rows and the database time once. For each `ready` task
row it skips a row with `retry_at` after that time, and keeps the
`retry_attempt` it read (the **observed attempt**).

**Before the claim** (unchanged order: depth, pins, render), every write
checks the observed attempt, that the row is due, and that the parent is
live: `fail_task_dispatch` (`expected = Ready`) and `stamp_task_pin` run in
a transaction that first locks the parent job `FOR SHARE` (not
`pending`/`running` → nothing written), and their `UPDATE` adds
`AND retry_attempt = $observed AND (retry_at IS NULL OR retry_at <=
clock_timestamp())`. A dispatcher that stalled on a pin load while the row
moved to a later attempt, got a later deadline (§ 4.9), or lost its parent
to a cancel writes nothing.

**The claim** moves into `create_job_for_task_inner`'s creation
transaction (as `link_retry_tx` does for task-level retry), before the
child's `INSERT`:

1. `SELECT status FROM job WHERE job_id = $parent FOR SHARE`; a parent that is
   not `pending`/`running` → rollback, nothing written.
2. `UPDATE job_step SET status = 'running', started_at = clock_timestamp(),
   input = $display WHERE job_id AND step_name AND status = 'ready' AND <task
   stamp> AND retry_attempt = $observed AND (retry_at IS NULL OR retry_at <=
   clock_timestamp())`; 0 rows → rollback, a typed "lost" result, nothing
   written.
3. The child's `INSERT` with `parent_step_attempt = $observed`, then the
   rest of creation (steps, files, pins).

`clock_timestamp()`, not `NOW()`: `NOW()` is the transaction's start, so a
claim that waited on the parent lock would start its step timeout early.

Results:

- A server stop cannot leave the row `running` without a child, or a child
  whose row was not claimed (G3). (A stop after the commit, during the
  child's own initialisation, is § 5.1.)
- A parent cancel serialises with the claim on the job row: if the cancel
  commits first, the claim sees a terminal parent and creates nothing; if the
  claim commits first, `Settlement::cancel` finds the step `running` and the
  child in its child scan.
- A child is always the current child when it is created: a dispatcher of an
  earlier attempt loses its claim. A child becomes stale only later, when a
  timeout retries its step while it is live (§ 4.4).
- A child creation error before the commit is a failure before the claim.
- The display input (`$display`, bucket C when the owner differs) is written
  in the claim, so a lost dispatcher never overwrites it.
- `mark_running_if_pending_server` (parent `pending` → `running`) stays after
  the commit: an `UPDATE` of the job row after `FOR SHARE` in the same
  transaction could deadlock two dispatchers of one parent.
- Lock order: parent job, parent step, child job. `fail_or_retry` and
  `release_claim` already take the job before the step.

### 4.3 Input template and eligibility

A new column, `job_step.input_template JSONB NULL` (migration 056). It is
written only when the row is created, and only while the switch is on
(§ 4.10):

- `build_step` writes the flow step's input there for a `type: task` row;
- `deferred_row` writes it for every deferred row (its action type is known
  only at the resolve, and only task dispatch reads the column); the resolve
  never writes it;
- `for_each` expansion copies it from the placeholder to each instance row,
  with the other columns it copies.

A row with a template is **eligible**; only an eligible row can retry (§ 4.4).
The template is the row's input at creation, so a workspace edit before the
dispatch or between attempts does not change it.

- Dispatch renders `COALESCE(input_template, input)`. `input` is the display
  copy that the claim overwrites; a row without a template is never retried,
  so its `input` is still the template at its only dispatch. A literal that
  looks like a template is rendered once per attempt, never twice (AGENTS.md
  "Render a value once").
- Each attempt renders with the context of its dispatch, as a worker retry
  does at its claim: upstream outputs and the job input are fixed; a secret,
  a connection or global state can have changed. A cross-workspace
  connection field gets the connection name again, never an expanded object.
- File inputs: every attempt may use any file attached to the parent job
  (`JobFiles`, fixed at job creation; `FileGrant::TaskChild` is A2 against the
  parent). A template that selects between attached files is rendered again
  at each attempt (D10).

### 4.4 Which failures retry (D1)

`fail_or_retry` retries a `type: task` row only when all of these hold:

- the row is eligible (it has an `input_template`) and has a budget;
- the failure belongs to the current attempt: the caller passes
  `expected_attempt`, checked on the locked row;
- the failure is the current child's `failed`, or a timeout while the current
  child is live.

| Path | Phase A | This spec |
|---|---|---|
| Current child ends `failed` | step `failed` | `fail_or_retry(expected = [Running], expected_attempt = child's attempt)`: retry while eligible with budget left |
| Step timeout (Phase 2) | step `failed`; Phase 2.1 cancels the child | in the locked write (lock order parent job, step, child job): the selected attempt must still be the row's (else `NotApplied`); the current child is read `FOR SHARE`. Live → retry while eligible with budget left. Terminal (its result was not delivered yet, or was lost) or missing → step `failed`, no retry. |
| Current child ends `cancelled` | step `cancelled` | unchanged, no retry |
| Dispatch failure (`fail_task_step`: depth, pin load, render, child creation) | step `failed` | unchanged, no retry |
| A step of a job that is no longer `pending`/`running` | never retried | unchanged |
| `for_each` placeholder | never retried | unchanged; each instance row retries its own child |

A timeout over a terminal child fails the step, as in Phase A, so a lost
child result still ends at the step timeout, and a child that the user
cancelled never gets a successor. When the timeout write wins first, the
cancelled child's propagation finds the step no longer `running` and changes
nothing; the step ends `failed` ("Step timed out"), not `cancelled`.

Phase 2 and Phase 3 in one sweep: Phase 2 can schedule a retry, then Phase 3
cancels the timed-out job; the cancel cancels the `ready` row, or (after a
dispatch) the new child through the parent's cancel.

The `retry_history` contract is unchanged: one entry per attempt that was
retried (`error` "Child job <id> failed" or "Step timed out"); the last
failure is only in `error_message`.

### 4.5 Child results check the attempt

- **Child `completed`:** `mark_completed_if_running` adds
  `AND retry_attempt = $child_attempt`.
- **Child `cancelled`:** `mark_cancelled` the same. Without it, Phase 2.1's
  cancel of a stale child would cancel the next attempt's step.
- **Child `failed`:** `fail_or_retry` through `Settlement::step_failed`
  (§ 4.4), so the `[retry]` / exhausted lines go to the parent's server log as
  for any step. `RetryScheduled` → start the wake-up (§ 4.6); `Failed` →
  advance the parent; `NotApplied` → log "child result not applied", advance.
- **`agent_tool` children:** unchanged.

### 4.6 Wake-up when `retry_at` is due (D6)

- **Deadline in the database.** `fail_or_retry` writes
  `retry_at = clock_timestamp() + make_interval(secs => $delay)` after it
  holds its locks, on the clock that the claim compares against. This
  applies to every step.
- **Narrow wake.** A new `Settlement::dispatch_due_task_steps(job)` resolves
  the job's config (as `advance` does, pins included) and runs only the task
  dispatch pass. It runs no cascade, no approval dispatch and no terminal
  handling, so it adds no concurrent caller to those. A dispatch failure
  re-orchestrates as today (`fail_task_step`).
- **Fast path.** On `RetryScheduled` for a `type: task` row, the replica
  spawns a task that sleeps the delay plus 1 s and then calls the narrow
  wake. A stopped replica loses its timers.
- **Durable path.** New recovery Phase 4.7 (leader): the narrow wake for
  every `pending`/`running` job that has a `ready`, non-deferred `type: task`
  row with `retry_at <= NOW()`. Bounded and resumable like Phase 4.6
  (`StalledSweepBounds`, a cursor, one beat per job; a failed listing is
  logged and the sweep goes on). A wake that could not load the job's pin
  leaves the row due, so the next sweep tries again.
- Both are safe to repeat: the claim lets one dispatcher win. A timer that
  fires on a terminal job does nothing.
- The listing reads `ready` rows, which are few. The implementation checks its
  plan; a new index, if one is needed, goes in its own migration (AGENTS.md,
  Database tripwire).

### 4.7 Stale children

- **Phase 2.1:** `JobRepo::list_orphaned_task_children` lists a live
  `type: task` child when its parent step is not `running`, OR when the
  child's attempt (§ 4.1) differs from the step's `retry_attempt`.
- The stale child's `propagate` is a no-op (§ 4.5); the parent is advanced.
- **Reconcile** (`get_settled_descendants_with_running_parent_step`) is
  unchanged. A child that settles at creation is the current child (§ 4.2),
  under a `running` step, so reconcile finds it as today; a stale child was
  live when it became stale, so its own settlement runs its terminal
  handling.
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
- API: each `child_jobs[]` entry gets `"attempt"` (the child's attempt,
  § 4.1). MCP `get_job` returns the same body.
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
  through `fail_or_retry`, so every attempt runs the same commit; a retry
  does not resolve the ref again.
- **Unpinned task:** a same-workspace child of an unpinned parent takes the
  parent's revision at every attempt. A cross-workspace child takes the other
  workspace's current revision at each dispatch, as the first attempt does.
- **Task-level retry job:** `create_retry_job` writes
  `retry_at = GREATEST(retry_at, <its deadline>)`, so a root task step whose
  first child already failed keeps its own (later) step deadline.
- **Restart and Re-run:** a new job; its task rows start at attempt 0, with a
  template when the switch is on. Carried rows copy no retry state
  (`restart::Seed`).
- **Depth limit:** unchanged; exceeded is a dispatch failure (no retry).
- **Metrics:** none new.

### 4.10 Activation (D2) and removal of the Phase A rule

- Server config `task_step_retry: bool`, default `false`. While it is on,
  row creation writes the template (§ 4.3) and `build_step` writes the
  (clamped, D9) budget on a `type: task` row. While it is off, neither: a
  task row is as in Phase A. The deferred resolve writes a task row's budget
  only when the row has a template, so the switch at the row's creation
  decides, not the switch at its resolve. A row keeps what it was created
  with: turning the switch off stops only new rows.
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
  that, nothing retries, and a legacy row with a spent attempt is handled by
  § 4.1.
- If the switch is turned on while an older replica still runs: that
  replica's claim ignores `retry_at` (a waiting row can start early), its
  children have no stamp, and its `propagate` does not check the attempt (a
  stale child that settles can settle a later attempt). The docs say to turn
  the switch on only after the upgrade.
- **Rollback** after the switch was on: turn the switch off, then wait until
  no non-terminal job has an eligible task row (a query in the operations
  docs), or cancel those jobs. Only then downgrade: an older release has no
  wake-up, so a waiting row whose job has no other live step would stay
  `ready`.
- Workers: no change. The UI is embedded in the server.

### 5.1 Known limits (pre-existing, TODO.md)

These exist today for the first child of every task step (and some for
every job). This spec does not change them; retry makes a few of them
reachable once per attempt.

- **A stop during a child's initialisation.** Creation commits the job, then
  initialises it (its own dispatch, approval suspension, settlement at
  creation). A stop in between leaves a `pending` child; if its only root is
  an approval, nothing starts it, and the parent step waits until its step
  timeout (none by default).
- **A cancel during a child's initialisation.** If initialisation then
  errors, its compensation marks the child `failed` without a status check;
  with retry, that failure can schedule another attempt.
- **A terminal child whose result is not delivered.** A stop after the
  child's last step but before its terminal handling, or between its
  terminal-handling claim and `propagate`, leaves the parent step `running`
  until its step timeout, which then fails it without retry (§ 4.4).
- **A templated task ref resolved by a losing dispatcher.** The job-wide pin
  memo (`job_ref_pin`, first writer wins) is written before the step stamp,
  so a dispatcher that then loses can still choose the commit for later
  steps. A retry does not resolve the ref again (§ 4.9).
- **Approval writes.** Two concurrent `advance` calls can both fire
  `on_suspended`; a slow approval render failure and the approval message
  write are not guarded on the step's status. The narrow wake (§ 4.6) adds no
  such caller.

## 6. Tests (each one RED before its fix)

stroem-db:

1. `fail_or_retry` retries an eligible `type: task` row with a budget; not a
   row without a template; not with an `expected_attempt` that differs
   (`NotApplied`, row unchanged).
2. The timeout write of a task row: the row moved to a later attempt →
   `NotApplied`; current child live → retry; current child terminal or
   missing → `failed`, no retry.
3. The claim in the creation transaction: lost on a future `retry_at`, on a
   different attempt, on a terminal parent; on a win, the child carries the
   attempt and the row the display input; `started_at` is after a held parent
   lock is released.
4. `fail_task_dispatch` (`Ready`) and `stamp_task_pin`: nothing written with
   an earlier observed attempt, with a later deadline, or under a cancelled
   parent.
5. `mark_completed_if_running` and `mark_cancelled` with an earlier attempt:
   nothing written; an unstamped child counts as attempt 0.
6. `list_orphaned_task_children`: lists a stamped child of an earlier attempt
   under a `running` step, and an unstamped child under a row at attempt 1;
   not the current child, not an unstamped child under a row at attempt 0.
7. The Phase 4.7 listing: a due row is listed; a row not yet due, a deferred
   row, a row of a terminal job are not; the cursor reaches a second page.
8. `fail_or_retry` writes `retry_at` from `clock_timestamp()` after a held
   lock is released.
9. `create_retry_job`'s update keeps a later step deadline.
10. The deferred resolve keeps the row's template and writes a task budget only
    with a template; `for_each` expansion copies the template.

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
    by SQL); the timer dispatches it after a 1 s delay without a sweep; the
    wake does not run approval dispatch.
17. The user cancels the current child and its worker holds the
    acknowledgement past the step timeout: the timeout fails the step
    ("Step timed out", no retry), no second child is created, and the child's
    late propagation changes nothing.
18. A dispatch failure (render error): the step fails, no retry.
19. The parent is cancelled while a row waits, and while a dispatcher is
    between its render and its claim: the row is `cancelled`, not `failed`,
    and no child is created.
20. A child creation error before the commit: the row fails from `ready`; no
    row is left `running` without a child.
21. Input: a literal that looks like a template, and a cross-workspace
    connection field, render the same on attempt 2 as on attempt 1; a flow
    edit after job creation does not change attempt 1 or 2.
22. `for_each` over a task action: one instance retries, the others do not;
    the placeholder never retries.
23. A pinned task step: the second child has the same revision. A templated
    ref: a row created with the switch off and resolved after it is turned on
    does not retry.
24. A `type: file` input reaches the second child.
25. Compatibility: a row with no template never retries (child failure and
    timeout); a legacy row at attempt 1 with a live unstamped child: Phase 2.1
    cancels that child, its result changes nothing, the attempt-1 child
    settles the step.
26. Switch off: no budget and no template on new task rows; behaviour as
    Phase A.
27. Each failed child fires its own task-level `on_error` (D3 as
    recommended).
28. The job detail API returns `child_jobs[].attempt`.

Other crates and the UI:

29. stroem-common validation: no warning for `retry:` on a `type: task` step
    or action (the Phase A test, inverted).
30. `job_creator` unit tests: `build_step` writes the clamped budget and the
    template for a task action with the switch on, and neither with it off.
31. UI (vitest): the child job links show the attempt when a step has more
    than one child (D7).
32. `tests/e2e.sh` (switch on): a child task that fails on its first run (a
    marker file) and succeeds on the second.

## 7. Documentation

- `guides/retry.md`: retry on `type: task` steps (the switch, which failures,
  a new child per attempt, overlap after a timeout, child hooks, file
  selection, a task action used as a hook, wake-up timing); remove "has no
  effect".
- `reference/workflow-yaml.md`, `guides/action-types.md`, `guides/loops.md`:
  remove "has no effect" and the validation warning.
- Server configuration reference: `task_step_retry`, and the rollback
  procedure.
- `operations/recovery.md`: Phase 2.1 (stale children), Phase 4.7.
- `docs/internal/architecture/job-lifecycle.md` § Retry Mechanism and § Task
  Actions; `operations.md` (phase list); `CONTEXT.md` ("Stale task child",
  "Current child", "Eligible task row").
- `docs/internal/TODO.md`: the Phase B Roadmap entry `[x]`; the 2026-09-08
  entry ("Step retry is honoured only on the seven `fail_step` paths") gets
  the `type: task` part done; the § 5.1 limits as entries (or added to the
  existing ones).
- `docs/internal/stroem-v2-plan.md` if the plan status changes; llms.txt
  regenerated.
