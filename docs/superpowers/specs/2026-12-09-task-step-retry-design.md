# Retry on `type: task` steps — Design

Revision 13 (2026-12-10). Builds on Phase A (PR #26, branch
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
Revision 4 answers the third: the wake-up is a full `advance` again (§ 4.6);
an unstamped child is current while its row has no stamped child (§ 4.1);
the dispatcher finishes a child that settled at creation (§ 4.2); the
compensation after an initialisation error keeps a cancel (§ 4.2); a retry
does not resolve a templated task ref again (§ 4.9).
Revision 5 answers the fourth: an unstamped child is attempt 0 again, and the
ambiguous legacy rows are a rollout precondition with a bounded outcome
(§ 4.1, § 5); reconcile lists only unhandled children, and stamped ones
whatever their parent step's status (§ 4.7), which replaces the dispatcher
handoff of revision 4; the API shows `null` for an unstamped child (§ 4.8);
the redaction bound limits large retried trees (§ 4.9).
Revision 6 answers the fifth: the `on_suspended` claim of revision 5 is
dropped (it reached into approval hook delivery: three emitters, partial
hook creation, the message write); the duplicate-hook race of concurrent
`advance` calls is decision D11 (§ 4.6); reconcile leaves cancelled children
to the cancellation path (§ 4.7); the legacy precondition names its order,
its step states and `for_each` placeholders (§ 4.1, § 5).
Revision 7 answers the sixth: the per-job timer deduplication of revision 6
is dropped (it was a mitigation for D11, not a guarantee, and its rearm rules
added cases): one timer per `RetryScheduled`, no rearm (§ 4.6); reconcile
lists a stale child only through the stamped branch, never a cancelled one
(§ 4.7); the precondition also lists deferred placeholders (§ 5).
Revision 8 answers the seventh by removal: since round 3 almost every finding
came from two optional mechanisms, the in-process timer and the widened
reconcile branch. Both are gone: the leader's recovery Phase 4.7 is the only
wake-up (D6), so D11 becomes a § 5.1 limit; reconcile keeps today's branch,
narrowed to the current child and to children not yet handled, and a stale
child that settles at creation is the existing TODO.md limit (§ 5.1). The
leader warning skips rows of this release (§ 5).
Revision 9 answers the eighth: a Phase 4.7 wake stops creating retry children
at the sweep's deadline (§ 4.6); `for_each` instances follow their
placeholder's activation (§ 4.10).
Revision 10 answers the ninth (every finding was about retry work on the
recovery leader) with the user's choice of 2026-12-09: recovery Phase 4.7
and its deadline are replaced by a separate leader-gated retry loop, the
only creator of retry children, so recovery never does retry work (§ 4.6).
The user accepted every recommendation of § 3.
Revision 11 answers the tenth: a task row's deadline applies only at
`retry_attempt > 0`, so an attempt-0 row keeps today's behaviour (§ 4.2);
the retry loop beats at every unit of progress, not only per child (§ 4.6).
Revision 12 answers the eleventh: the batch insert of `for_each` instances is
split into statements of at most 1 000 rows (§ 4.3); every per-row loop that
an `advance` runs beats the retry loop (§ 4.6); test 18c reproduces the
round-10 order.
Revision 13 records a user decision after the implementation gate: D2 is
reversed, there is no server switch (§ 3, § 4.10, § 5). Every row that this
release creates is eligible; a row an older release created is not. The
rolling-upgrade window and the weaker rollback are accepted and documented.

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

Decided (user, 2026-12-09): every recommendation below is accepted. For D6
the user chose a separate retry loop over a recovery phase (§ 4.6); the cost
of D6 is unchanged. On 2026-12-10, after the implementation gate, the user
reversed D2: no switch (its alternative); § 4.10 and § 5 describe it.

| # | Question | Recommendation | Alternatives |
|---|---|---|---|
| D1 | Which failures retry | A current child that ends `failed`, and a step timeout while the current child is live. Not a child that ends `cancelled`, and not a dispatch failure. § 4.4. | (b) Also dispatch failures, like a worker step's claim-time render failure, which retries. (c) Also a child that its own job `timeout:` ended: it ends `cancelled` through `Settlement::cancel`, the same as a user cancel, so this needs a persisted cancel reason (a new column). |
| D2 | Activation | **Reversed by the user (2026-12-10): no switch, the alternative.** Was: a server switch, `task_step_retry`, off by default. The operator turns it on after every server replica runs this release. Only rows created while it is on can retry (§ 4.10). | No switch: every `retry:` on a task step or action works at once, with a documented rollout window (§ 5). |
| D3 | Hooks of a failed child | Each child is a whole job: its task-level `on_error` fires once per failed attempt (workspace-level hooks never fire for a child job, `fire_hooks`). The parent's hooks fire only when the parent job ends. | Suppress the child's `on_error` when its failure scheduled a retry. `propagate` runs before the child's hooks in the same terminal handling (`settlement/mod.rs:429-513`), so it can return the outcome. |
| D4 | The child task's own task-level `retry:` | Unchanged: a child job never retries at task level (`terminal::plan` gates on top-level). | Use it as the step's default when neither the step nor the action has `retry:`. |
| D5 | Overlap after a timeout | Accept it and document it. Phase 2.1 asks for the earlier child's cancel in the same sweep (or a later one under backlog, § 4.7), and its running worker steps stop only at the worker's next cancellation poll, so the next attempt can start before they stop. A longer `delay:` makes the overlap less likely. | Dispatch the next attempt only when earlier children have no `running` step. An interrupted cancel leaves such a step `running` (TODO.md, "Cancellation is not durable"), so this can block the step until its timeout. |
| D6 | Wake-up when `retry_at` is due | A leader-gated retry loop at the recovery sweep interval, the only creator of retry children (§ 4.6). Cost: a retry starts at the first sweep after `retry_at`, so up to `sweep_interval_secs` (60 s by default) later than `delay` says, or later under a backlog (§ 4.7, bounds). | An in-process timer as a fast path. It would need: one wake per job at a time (1 000 `for_each` instances due together must not cause 1 000 full `advance` calls), a rule for a wake that could not dispatch, and a fix of the races of concurrent `advance` calls that it makes more frequent (§ 5.1: a cancel in progress, `on_suspended`). |
| D7 | UI | Show "attempt N" on each child job link when a step has more than one child. The attempt counter and the Retry History panel already work for rows with a budget. | No UI change. |
| D8 | Release | Release Phase A first (it fixes a bug and is MERGE-READY), and this feature in a later release. | Release both together. |
| D9 | An out-of-range `retry:` on a `type: task` action (action-level `retry:` is never range-checked, TODO.md) | `build_step` clamps a task row's budget to the validated range: at most 10 executions, `delay` at most 1 h. Worker rows are unchanged. | Reject it in validation (an error): a workspace that loads today may then fail to load. |
| D10 | A file-input template that selects between two attached files with global state | Document it: every attempt may use any file attached to the parent job (stable authorization), and the selection is rendered again at each attempt, like every other input field. | Freeze the selection of attempt 1 for later attempts (store the rendered file IDs). |

## 4. Design

### 4.1 Attempt and child identity

A new column, `job.parent_step_attempt INTEGER NULL` (migration 056). A
`type: task` child carries the `retry_attempt` of the parent row it was
created for, written by the child's own `INSERT`.

- The **attempt of a child** is `COALESCE(parent_step_attempt, 0)`. An
  **unstamped** child (created before migration 056, or by a replica that
  runs an older release) counts as attempt 0. This is exact for every row
  that Phase A or a later release created or dispatched: Phase A never
  increments a task row's `retry_attempt`, so such a row is at attempt 0
  until this release retries it, and this release stamps every child.
- **Current child** of a step: the child (same `parent_job_id` and
  `parent_step_name`) whose attempt equals the row's `retry_attempt`. Every
  other live child of the step is a **stale child**.
- At most one stamped child per attempt: the claim (§ 4.2) is a
  compare-and-set on the attempt, and every retry increments `retry_attempt`.
- **Legacy rows.** Before Phase A, the step-timeout path (and only that path:
  the other callers of `fail_or_retry` handle worker or approval rows) could
  reset a task row to `ready` at attempt ≥ 1 while its child still ran. Such
  a row is ambiguous: an unstamped child of it can be attempt 0 or a later
  one. § 5 makes "no live legacy row" a rollout precondition, with a query.
  If it is not met, the rule above treats every unstamped child of such a row
  as stale: Phase 2.1 cancels it, its result changes nothing, and the step
  ends at its own step timeout (every such row has one, since a timeout reset
  it), `failed` without retry, unless this release dispatched the row and its
  stamped child settles it. The step never takes a wrong child's result.
  A legacy `for_each` placeholder (reset by the same bug) has no such
  fallback: Phase 2 does not time out placeholders (Phase A) and dispatch
  skips them (§ 4.2), so its job must finish or be cancelled before the
  upgrade (§ 5).

Why a stamp on the child, and not a `job_step.current_child_job_id` pointer:
the stamp is written by the same `INSERT` as the child, and every child keeps
its attempt number, which the API and UI show (§ 4.8). A pointer on the step
names only the latest child.

### 4.2 Dispatch: one transaction for the claim and the child

The pass reads the rows and the database time once. For each `ready` task
row it skips a row at `retry_attempt > 0` with `retry_at` after that time
(the **due** rule; an attempt-0 row is always due, see below) and a `for_each`
placeholder row (`for_each_expr IS NOT NULL`: cascade moves a placeholder from
`pending` to `running` when it expands it, so only the timeout bug before
Phase A could leave one `ready`; it must never get a child) and, outside the
retry loop's scope, a row at `retry_attempt > 0` (§ 4.6). It keeps the
`retry_attempt` it read (the **observed attempt**).

The due rule ignores `retry_at` at attempt 0, as dispatch does today: there it
comes only from `create_retry_job`'s task-level delay (§ 4.9), which a task
row does not honour (§ 2, non-goals), and that update can reach a row that
cascade promoted after the retry job's creation; a skipped attempt-0 row
would wait for an event that may never come (the retry loop lists attempt
> 0 only). Every SQL form of "due" below is
`(retry_attempt = 0 OR retry_at IS NULL OR retry_at <= clock_timestamp())`.

**Before the claim** (unchanged order: depth, pins, render), every write
checks the observed attempt, that the row is due, and that the parent is
live: `fail_task_dispatch` (`expected = Ready`) and `stamp_task_pin` run in
a transaction that first locks the parent job `FOR SHARE` (not
`pending`/`running` → nothing written), and their `UPDATE` adds
`AND retry_attempt = $observed AND <due>`. A dispatcher that stalled on a pin load while the row
moved to a later attempt, got a later deadline (§ 4.9), or lost its parent
to a cancel writes nothing.

**The claim** moves into `create_job_for_task_inner`'s creation
transaction (as `link_retry_tx` does for task-level retry), before the
child's `INSERT`:

1. `SELECT status FROM job WHERE job_id = $parent FOR SHARE`; a parent that is
   not `pending`/`running` → rollback, nothing written.
2. `UPDATE job_step SET status = 'running', started_at = clock_timestamp(),
   input = $display WHERE job_id AND step_name AND status = 'ready' AND <task
   stamp> AND retry_attempt = $observed AND <due>`; 0 rows → rollback, a typed "lost" result, nothing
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
- **A child that settled at creation** gets its terminal handling from
  reconcile while it is the current child of a `running` step, as today
  (§ 4.7); if a timeout made it stale during its initialisation, § 5.1.
- **An initialisation error after the commit:** the compensation marks the
  child `failed` only while it is still `pending`/`running`
  (`mark_failed_tx` gets a status check, and the steps are failed only if
  it applied). A child that a user cancelled during its initialisation stays
  `cancelled`, so its step is not retried (D1).
- The display input (`$display`, bucket C when the owner differs) is written
  in the claim, so a lost dispatcher never overwrites it.
- `mark_running_if_pending_server` (parent `pending` → `running`) stays after
  the commit: an `UPDATE` of the job row after `FOR SHARE` in the same
  transaction could deadlock two dispatchers of one parent.
- Lock order: parent job, parent step, child job. `fail_or_retry` and
  `release_claim` already take the job before the step.

### 4.3 Input template and eligibility

A new column, `job_step.input_template JSONB NULL` (migration 056). It is
written only when the row is created (§ 4.10):

- `build_step` writes the flow step's input there for a `type: task` row;
- `deferred_row` writes it for every deferred row (its action type is known
  only at the resolve, and only task dispatch reads the column); the resolve
  never writes it;
- `for_each` expansion copies it from the placeholder to each instance row,
  with the other columns it copies.
- **Batch insert capacity.** `JobStepRepo::create_steps_tx` writes all rows in
  one `INSERT` with 30 bound parameters per row today, so a loop of more than
  2 184 instances already fails at the 65 535-parameter limit. One more
  column would lower that to 2 114. The insert is split into statements of
  at most 1 000 rows, in the same transaction (one commit, as today), so no
  loop that works today fails, and larger loops work too.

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
  `AND retry_attempt = $child_attempt` (§ 4.1).
- **Child `cancelled`:** `mark_cancelled` the same. Without it, Phase 2.1's
  cancel of a stale child would cancel the next attempt's step.
- **Child `failed`:** `fail_or_retry` through `Settlement::step_failed`
  (§ 4.4) with `expected_attempt = $child_attempt` on the locked row, so the `[retry]` / exhausted lines go to the parent's server log as
  for any step. `RetryScheduled` → no advance, the row waits for the retry loop (§ 4.6); `Failed` →
  advance the parent; `NotApplied` → log "child result not applied", advance.
- **`agent_tool` children:** unchanged.

### 4.6 Wake-up when `retry_at` is due (D6)

- **Deadline in the database.** `fail_or_retry` writes
  `retry_at = clock_timestamp() + make_interval(secs => $delay)` after it
  holds its locks, on the clock that the claim compares against. This
  applies to every step.
- **The wake is a full `Settlement::advance(job)`.** It must do all that an
  event does: a dispatch failure can promote an approval or settle the job
  (terminal handling, propagation to its own parent), a child can settle at
  creation, and a permanent pin error settles the job `failed` and continues
  to its terminal handling. A transient pin error leaves the row due.
- **The retry loop is the only wake-up (D6).** A new leader-gated background
  loop, `retry_wake` (beside the scheduler, recovery and event sources; it
  starts and stops with leadership like recovery). Every
  `recovery.sweep_interval_secs` it lists the `pending`/`running` jobs that
  have a **due retry row**: `ready`, `action_type = 'task'`, `for_each_expr
  IS NULL`, `retry_attempt > 0`, `retry_at IS NULL OR retry_at <= NOW()`
  (the claim's predicate, § 4.2). It calls `advance` for each job in turn;
  one `advance` dispatches every due row of the job.
- **Only the retry loop creates retry children.** The loop runs each
  `advance` inside a retry-wake scope (a tokio task-local that carries its
  heartbeat). The task dispatch pass creates a child for a row at
  `retry_attempt > 0` only inside that scope; every other `advance` (worker
  and child events, recovery phases, the propagation of a Phase 2.1 cancel)
  leaves the row `ready`. Recovery therefore never does retry work, and a
  large retry batch delays only other retries, never recovery's timeouts.
  Work spawned on another tokio task leaves the scope: there a due row waits
  for the next tick (fail-safe).
- **Bounds and fairness.** At most 50 jobs per tick (`StalledSweepBounds`
  count), with a cursor that moves past each job whatever its result, so a
  job whose wake fails (a transient pin error leaves its row due) does not
  hold the head of the list. There is no time limit inside one job: its
  whole batch is dispatched (a first dispatch of a large loop is not bounded
  either). A failed listing is logged and the next tick retries it.
- **Health** (AGENTS.md, Operations tripwire). An `AliveGuard`, a beat per
  tick and per job, and a row `retry_wake` in `health::background_report`
  with recovery's stall threshold (`max(1800 s, 5 × sweep_interval_secs)`).
  Inside the scope, code beats at every unit of progress, at any depth.
  The rule: **every per-row loop that an `advance` runs calls
  `retry_wake::beat()` once per iteration** (a no-op outside the scope).
  Today these are: the task dispatch pass (per row: a child created or a
  failure recorded), the approval dispatch (per row suspended or failed),
  deferred resolution (per row), reconcile (per descendant), cascade's
  apply (per change, so per `for_each` expansion) and the job creator (per
  flow step prepared, pin resolution before the creation transaction). A
  retry child whose initialisation creates 10 000 grandchildren or suspends
  2 000 approvals, a batch of 10 000 render failures, or one child with 200
  cold pins is progress, not a stall. A stall is one unit that takes longer
  than the threshold (one pin load, one database call). A new per-row loop
  in `settlement/` or `job_creator.rs` follows the same rule (a line in
  `job-lifecycle.md` § Retry Mechanism).
- `RetryScheduled` for a `type: task` row does not advance the job (as for
  a worker row): the row waits for the retry loop.
- Safe to repeat: `advance` is idempotent, and the claim lets one dispatcher
  win. The retry loop is one more leader-only, sequential `advance` caller,
  like recovery's phases; the races of `advance` with a concurrent event of
  the same job are § 5.1.
- The listing reads `ready` rows, which are few. The implementation checks its
  plan; a new index, if one is needed, goes in its own migration (AGENTS.md,
  Database tripwire).

### 4.7 Stale children

- **Phase 2.1:** `JobRepo::list_orphaned_task_children` lists a live
  `type: task` child when its parent step is not `running`, OR when its
  attempt (§ 4.1) differs from the step's `retry_attempt`.
- The stale child's `propagate` is a no-op (§ 4.5); the parent is advanced.
- **Reconcile** (`get_settled_descendants_with_running_parent_step`) keeps
  today's single branch, with two filters added: the descendant is the
  current child (§ 4.1) of a `running` step, and it is not yet handled
  (`metrics_recorded_at IS NULL`). Terminal and drained as today.
  - Current child: a stale child (after a timeout retry) is never listed; a
    stale `cancelled` child is left to the cancellation path, which ends with
    the child's own `advance`.
  - Not yet handled: a handled predecessor is no longer advanced again on
    every sibling event (with many retried instances that was quadratic).
  - A child that settles at creation after a timeout made it stale is not
    listed: the existing TODO.md limit "A child that settles at creation can
    lose its own terminal handling" (§ 5.1). Today the same child is lost when
    the timeout fails its step; with retry the step is `ready` or runs a
    later attempt instead.
  - The terminal-handling claim still decides between concurrent callers.
- **Bounds:** Phase 2.1 does at most 50 jobs per sweep and starts no new
  work after 60 s; the retry loop does at most 50 jobs per tick (§ 4.6).
  Under a backlog, a cancel or a wake-up waits for a later sweep or tick;
  there is no one-sweep bound.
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
- API: each `child_jobs[]` entry gets `"attempt"`: the stored stamp,
  `null` for an unstamped child (its attempt is not known for a legacy row).
  MCP `get_job` returns the same body. The UI labels only stamped children.
- UI (D7): § 3.

### 4.9 Interactions

- **`continue_on_failure`:** applies after the last attempt, as for a worker
  step.
- **Cancel of the parent while a row waits:** `cancel_pending_steps` cancels
  the `ready` row; the retry loop no longer lists the job.
- **Parent job `timeout:`:** retries do not extend it; Phase 3 cancels the
  parent and its children.
- **Step `timeout:`:** per attempt (the claim sets `started_at`). This
  includes the server `default_step_timeout` when it is set.
- **`for_each` with a task action:** each instance row retries its own child;
  the placeholder never retries (Phase A).
- **Pinned task (`ref:`, templated ref):** the task stamp stays on the row
  through `fail_or_retry`, so every attempt runs the same commit. A retry
  (`retry_attempt > 0`) never renders a templated task ref again: attempt 0
  claimed the row, and the claim comes after the ref is resolved, so a row
  without a stamp at a retry resolved to "no ref" and stays unpinned.
- **Unpinned task:** a same-workspace child of an unpinned parent takes the
  parent's revision at every attempt. A cross-workspace child takes the other
  workspace's current revision at each dispatch, as the first attempt does.
- **Task-level retry job:** `create_retry_job` writes
  `retry_at = GREATEST(retry_at, <its deadline>)`, so a root task step whose
  first child already failed keeps its own (later) step deadline.
- **Restart and Re-run:** a new job; its task rows start at attempt 0, with a
  template. Carried rows copy no retry state
  (`restart::Seed`).
- **Depth limit:** unchanged; exceeded is a dispatch failure (no retry).
- **Tree size:** every attempt is a job. A `for_each` over N task instances
  with `max_attempts: M` can have up to N × M child jobs; past the redaction
  bound (20 000 jobs per tree, `redaction.rs`) the tree's content is masked
  (fail closed), retry errors included. The docs state this limit.
- **Metrics:** none new.

### 4.10 Activation (D2) and removal of the Phase A rule

- No switch (D2 reversed, 2026-12-10). Row creation writes the template
  (§ 4.3) and `build_step` writes the (clamped, D9) budget on every
  `type: task` row. A `for_each` placeholder's creation decides for all its
  instances: expansion copies the placeholder's template and budget, so a
  placeholder that an older release created (no template) gives instances
  that never retry. The deferred resolve writes a task row's budget only when
  the row has a template, so the row's creation decides, not its resolve. A
  row that an older release created has no template and behaves as in
  Phase A.
- `fail_or_retry`: the Phase A `action_type = 'task'` never-retry becomes the
  § 4.4 conditions. Keep the placeholder and terminal-job rules.
- Validation: remove the two warnings (`retry:` on a step that uses a
  `type: task` action, and on a `type: task` action).
- The Phase A tests that assert "no retry" are deleted where a retry test
  covers the same path, or keep their assertion on a step without `retry:`
  or on a row without a template.

## 5. Rollout

- **Precondition: no live legacy row.** This query (in the operations docs)
  must return no row; if it does, let those jobs finish or cancel them:
  `SELECT s.job_id, s.step_name FROM job_step s JOIN job j USING (job_id)
  WHERE s.retry_attempt > 0 AND (s.action_type IN ('task', 'deferred') OR
  s.for_each_expr IS NOT NULL) AND s.status IN ('ready', 'running') AND
  j.status IN ('pending', 'running')`.
  - Run it when no replica older than Phase A runs any more: such a replica
    can still create a legacy row. With D8 (Phase A released first), run it
    before this upgrade; when this upgrade replaces a release older than
    Phase A directly, run it after the last old replica has stopped, and
    § 4.1 bounds the outcome for a row created during the rolling update.
  - Only `ready` and `running` rows: a terminal legacy row can no longer
    dispatch or take a child's result.
  - It lists legacy `for_each` placeholders too (of any action type, and
    still deferred ones: a resolve keeps `ready` and `for_each_expr`); for
    them the precondition is required (§ 4.1). A deferred row can resolve to
    a task action, so it is listed too.
  - Phase A creates no new such row.
  - Run after the upgrade, the query adds `AND s.input_template IS NULL`: a
    row of this release in retry backoff is not legacy.
  - The leader logs a warning for each row that matches the query AND has no
    `input_template` (rows of this release that are in retry backoff match
    the query but are not legacy), at its first sweep after the upgrade. The
    query in the docs runs on the old schema too.
  - If the precondition is not met, § 4.1 bounds the outcome, except while an older
  replica still runs: its `propagate` has no attempt check, so a legacy
  child 0 that completes can settle the attempt-1 step that this release
  dispatched.
- Migration 056: `ALTER TABLE job ADD COLUMN IF NOT EXISTS parent_step_attempt
  INTEGER` and `ALTER TABLE job_step ADD COLUMN IF NOT EXISTS input_template
  JSONB` (nullable, no default: catalog-only changes). An older binary does
  not start after it (sqlx `VersionMissing`); a rollback deletes the history
  row, and the migration stays re-runnable.
- Upgrade every server replica (D2 reversed: no switch). From the upgrade on,
  `retry:` on a `type: task` step or action acts; before, it had no effect
  and validation warned. The docs tell the operator to check that each such
  child task can run more than once, or to remove its `retry:`.
- **Rolling-upgrade window** (accepted by the user, 2026-12-10): while an
  older replica still runs, its claim ignores `retry_at` (a waiting row can
  start early), its children have no stamp (this release counts them as
  attempt 0, so they are stale: Phase 2.1 cancels them and the step fails at
  its step timeout), and its `propagate` does not check the attempt (a stale
  child that settles can settle a later attempt). The docs name the window
  and how to avoid it: `strategy: Recreate` during the upgrade (one replica
  is not enough: the chart's `RollingUpdate` has `maxSurge: 1`).
- **Rollback**: no drain step. An older release has no wake-up, and its
  dispatch ignores `retry_at`: a waiting row starts at the next event that
  advances its job, and a waiting row whose job has no other live step stays
  `ready`. The operations docs give a query that lists the candidate jobs
  after the downgrade (every live job with a waiting row); the operator
  examines each before a cancel. The docs give no rule for the cancel and
  no promise of when the row starts.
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
- **A terminal child whose result is not delivered.** A stop after the
  child's last step but before its terminal handling, or between its
  terminal-handling claim and `propagate`, leaves the parent step `running`
  until its step timeout, which then fails it without retry (§ 4.4).
- **A templated task ref resolved by a losing dispatcher.** The job-wide pin
  memo (`job_ref_pin`, first writer wins) is written before the step stamp,
  so a dispatcher that then loses can still choose the commit for later
  steps. A retry does not resolve the ref again (§ 4.9).
- **A long `advance` in recovery.** Recovery Phases 4.5 and 4.6 call
  `advance` with one beat per job; an `advance` whose child initialisation
  runs for longer than recovery's stall threshold makes `/livez` fail
  today. The retry loop beats per row (§ 4.6); recovery is unchanged.
- **Concurrent `advance` calls.** Two concurrent `advance` calls of one job
  can both see an approval (or an agent `ask_user`) step become `suspended`
  and both fire its hooks; an `advance` that runs between a cancel's job write
  and its step writes can run the job's terminal handling (hooks, log
  archive) before the cancel's log line. This exists today for any two
  concurrent events of a job; the retry loop is one more leader-only,
  sequential caller, as recovery's phases are. A slow approval render failure and the approval
  message write are not guarded on the step's status.
- **A child that settles at creation after its step left `running`** (the
  existing TODO.md entry): with retry, a timeout during the child's
  initialisation can make it stale, and its terminal handling (hooks, metric,
  archive) can be missed, as it can today when the timeout fails the step.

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
   nothing written; an unstamped child's write applies only to a row at
   attempt 0.
6. `list_orphaned_task_children`: lists a stamped child of an earlier attempt
   under a `running` step, and an unstamped child under a row at attempt 1;
   not the current child, not an unstamped child under a row at attempt 0.
7. The reconcile listing: lists a terminal, drained, unhandled current child
   of a `running` step (stamped, or unstamped at attempt 0); not a handled
   child; not a stale child (`cancelled` or not) under a `running`
   replacement.
8. The retry loop listing: a due row is listed (also with `retry_at` NULL);
   a row not yet due, a row at attempt 0, a deferred row, a `for_each`
   placeholder, a row of a terminal job are not; the cursor reaches a second
   page.
9. `fail_or_retry` writes `retry_at` from `clock_timestamp()` after a held
   lock is released.
10. `create_retry_job`'s update keeps a later step deadline.
11. The deferred resolve keeps the row's template and writes a task budget only
    with a template; `for_each` expansion copies the template.
12. The compensation after an initialisation error leaves a `cancelled` child
    `cancelled`.

stroem-server (`tests/task_step_retry_test.rs`):

13. The child fails once, then succeeds: the step and the job complete; two
    children with attempts 0 and 1; one `retry_history` entry that names the
    first child.
14. Every attempt fails (`max_attempts: 2`): two children; the step fails;
    `retry_history` has exactly one entry and `error_message` names the second
    child; the parent's `on_error` fires once; with `continue_on_failure` the
    job completes.
15. Action-level `retry:` on a `type: task` action retries; `max_attempts: 50`
    on the action is clamped to 10 executions (D9).
16. Timeout retry: the next child starts (retry `delay` forced due in the
    fixture); Phase 2.1 cancels the earlier child although the step is
    `running`; that cancel leaves the next attempt `running`. A timeout
    during a child's initialisation makes it stale (Phase 2.1 lists it while
    it is live).
17. A stale child that completes after the next attempt started does not
    settle the step; the current child's result does.
18. Delay: a sibling step that settles before `retry_at` does not dispatch the
    waiting row; the retry loop dispatches it after `retry_at` (moved into
    the past by SQL), with one `advance` per job however many rows are due.
    Through the retry loop: a retry child that settles at creation (every
    step skipped) settles the step; a render failure during the wake promotes
    an approval successor and suspends it, and, as the last step of a nested
    job, settles that job and propagates to its parent; a permanent pin error
    during the backoff settles the job and propagates; a transient one leaves
    the row due for the next tick, and the cursor moves on to a second due
    job in the same tick.
18a. Only the retry loop creates retry children: with a due row, an
    `advance` from a sibling's completion, from recovery Phases 4.5/4.6, and
    from the propagation of a Phase 2.1 cancel leaves the row `ready` (no
    child); the retry loop then dispatches it. A due row of a nested job
    reached by propagation inside the retry-wake scope is dispatched.
18b. Health: `background_report` has a `retry_wake` row; `unfit_loop` names
    it when it is stalled or stopped after it started. Inside the scope (beat
    count, not wall time), one case per per-row loop of § 4.6: a retry child
    whose initialisation creates grandchildren; a batch whose rows all fail
    to render; a child with several statically pinned steps; a retry child
    whose initialisation suspends several approvals; a job with several
    deferred rows to resolve; an advance that reconciles several
    descendants. Each beats once per row. Outside the scope nothing beats.
18d. Batch insert: a `for_each` of 2 150 instances expands (more than one
    insert statement, one transaction); a failure in the second statement
    leaves no instance row and the placeholder not started.
18c. Attempt 0 ignores `retry_at`, in the round-10 order: cascade promotes a
    task row of a task-level retry job to `ready`; then `create_retry_job`'s
    delay update runs; the row is at attempt 0 with a future `retry_at`
    (asserted); the next ordinary `advance` creates its child, and the claim
    accepts it.
19. The user cancels the current child and its worker holds the
    acknowledgement past the step timeout: the timeout fails the step
    ("Step timed out", no retry), no second child is created, and the child's
    late propagation changes nothing. A child cancelled during its
    initialisation, which then errors, stays `cancelled` and is not retried.
20. A dispatch failure (render error): the step fails, no retry.
21. The parent is cancelled while a row waits, and while a dispatcher is
    between its render and its claim: the row is `cancelled`, not `failed`,
    and no child is created.
22. A child creation error before the commit: the row fails from `ready`; no
    row is left `running` without a child.
23. Input: a literal that looks like a template, and a cross-workspace
    connection field, render the same on attempt 2 as on attempt 1; a flow
    edit after job creation does not change attempt 1 or 2.
24. `for_each` over a task action: one instance retries, the others do not;
    the placeholder never retries.
25. A pinned task step: the second child has the same revision. A templated
    ref: a deferred row without a template (an older release created it)
    does not retry after this release resolves it; a templated task ref that rendered empty on attempt 0 and
    would render a tag on attempt 1 stays unpinned.
26. A `type: file` input reaches the second child.
27. Compatibility: a row with no template never retries (child failure and
    timeout); a Phase A row at attempt 0 with an unstamped child settles from
    that child; a legacy row at attempt 1 with a live unstamped child 0,
    dispatched by this release: Phase 2.1 cancels child 0, its result changes
    nothing, the stamped attempt-1 child settles the step; the same row with
    an unstamped attempt-1 child from an older release: both are cancelled,
    and the step fails at its step timeout; the leader logs the legacy row
    but not a row of this release in retry backoff;
    a `ready` legacy `for_each` placeholder gets no child from dispatch; the
    precondition query lists a spent placeholder that is still deferred.
28. A `for_each` placeholder without a template (an older release created
    it) gives instances without one, which never retry.
29. Each failed child fires its own task-level `on_error` (D3 as
    recommended).
30. The job detail API returns `child_jobs[].attempt`: the stamp, `null` for
    an unstamped child.

Other crates and the UI:

31. stroem-common validation: no warning for `retry:` on a `type: task` step
    or action (the Phase A test, inverted).
32. `job_creator` unit tests: `build_step` writes the clamped budget and the
    template for a task action, and no template for a worker action.
33. UI (vitest): the child job links show the attempt when a step has more
    than one child (D7).
34. `tests/e2e.sh`: a child task that fails on its first run (a
    marker file) and succeeds on the second.

## 7. Documentation

- `guides/retry.md`: retry on `type: task` steps (which failures,
  a new child per attempt, overlap after a timeout, child hooks, file
  selection, a task action used as a hook, wake-up timing: up to one sweep
  interval after `delay`); remove "has no effect".
- `reference/workflow-yaml.md`, `guides/action-types.md`, `guides/loops.md`:
  remove "has no effect" and the validation warning.
- `operations/recovery.md`: the upgrade (the behaviour change, the
  rolling-upgrade window) and the rollback procedure.
- `operations/recovery.md`: Phase 2.1 (stale children); the retry loop.
- The health docs (`/livez`, `/healthz` background loops): the `retry_wake`
  row; `operations.md` § Health Check.
- `docs/internal/architecture/job-lifecycle.md` § Retry Mechanism and § Task
  Actions; `operations.md` (phase list); `CONTEXT.md` ("Stale task child",
  "Current child", "Eligible task row").
- `docs/internal/TODO.md`: the Phase B Roadmap entry `[x]`; the 2026-09-08
  entry ("Step retry is honoured only on the seven `fail_step` paths") gets
  the `type: task` part done; the § 5.1 limits as entries (or added to the
  existing ones).
- `docs/internal/stroem-v2-plan.md` if the plan status changes; llms.txt
  regenerated.
