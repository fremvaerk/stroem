# Retry on `type: task` steps — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `retry:` on a `type: task` step or action re-runs the step as a new child job, behind the server switch `task_step_retry`.

> **Update 2026-12-10:** after the implementation gate the user reversed D2 and the switch was removed (Task 9, spec revision 13). The switch in Tasks 3–8 below is history: every row this release creates is eligible.

**Architecture:** Each child carries the parent row's attempt (`job.parent_step_attempt`); the dispatch claim moves into the child's creation transaction and compares the attempt; child results and the step timeout check the attempt; a new leader-gated loop `retry_wake` is the only creator of retry children. The design and every decision are in the spec; this plan names files, interfaces and tests.

**Tech Stack:** Rust (tokio, axum, sqlx runtime queries, PostgreSQL), React 19 + vitest for one UI label, bash e2e.

**Spec:** `docs/superpowers/specs/2026-12-09-task-step-retry-design.md` (revision 12, Codex MERGE-READY). Test numbers below (T1…T34, T18a–d) are the spec's § 6 numbers.

## Global Constraints

- Every cargo command: `lockf -k /Users/ala/.tmp/stroem-cargo.lock env CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 TESTCONTAINERS_RYUK_DISABLED=true cargo …`. Never set `CARGO_TARGET_DIR`. One cargo build at a time; no `bun run build` during a cargo build.
- If a test binary reports "not found" although it exists: `cargo clean -p stroem-server` in the same lock hold.
- `df -h /` before a full run; stop and report if less than 20 GB is free.
- sqlx runtime queries only; values through `.bind()`. Migration 056 is re-runnable (`IF NOT EXISTS`).
- New test files are a `mod` line in the crate's `tests/main.rs`; Postgres from `stroem-test-support`.
- `cascade::run` stays pure (no DB): beats go on the apply side.
- `max_retries` column = `max_attempts - 1`; D9 clamp = at most 10 executions (`max_retries <= 9`), `delay` at most 3600 s. Messages count executions.
- `clock_timestamp()` (not `NOW()`) in the claim and in `fail_or_retry`'s `retry_at`.
- Due rule SQL: `(retry_attempt = 0 OR retry_at IS NULL OR retry_at <= clock_timestamp())`.
- Removed mechanisms that must NOT appear: an in-process retry timer, recovery Phase 4.7, a reconcile branch for stamped children whatever the parent status, a `suspended_hook_for` claim, a deadline inside one job's dispatch.
- Conventional commits, no AI co-author trailer. Before every push: `git rev-parse --abbrev-ref HEAD` = `feat/task-step-retry` and `git rev-parse feat/task-step-retry` = `HEAD`.

## Review Focus

1. Switch off: a workspace with `retry:` on task steps behaves exactly as Phase A (no budget, no template, no retry; attempt-0 rows dispatched by every `advance`). → T28, T18c (switch off) in Task 6.
2. A `for_each` over a task action with one failing instance: only that instance gets a second child; the loop's other instances and the placeholder are untouched. → T24 in Task 6.
3. A user cancel during the backoff (row `ready`, `retry_at` in the future): the row ends `cancelled`, no child is created later by the retry loop. → T21 in Task 6, plus a retry-loop tick after the cancel in the same test.
4. A server restart during the backoff: the scheduled retry still starts (durable `retry_at` + loop listing). → T18 in Task 7: create the row state by SQL, run one tick on a fresh `Settlement`.
5. A large loop (2 150 instances) still expands after the new column. → T18d in Task 1.

---

### Task 1: Migration 056 and the batch insert

**Files:**
- Create: `crates/stroem-db/migrations/056_task_step_retry.sql`
- Modify: `crates/stroem-db/src/repos/job_step.rs` (`step_columns!`, `JobStepRow`, `NewJobStep`, `create_steps_tx`), `crates/stroem-db/src/repos/job.rs` (`JobRow` + column list: `parent_step_attempt`)
- Test: `crates/stroem-db/tests/` (existing job_step test module), T18d

**Interfaces:**
- Produces: `JobStepRow.input_template: Option<JsonValue>`, `NewJobStep.input_template: Option<JsonValue>`, `JobRow.parent_step_attempt: Option<i32>`; `create_steps_tx` writes at most `STEP_INSERT_CHUNK = 1000` rows per statement on the same executor.

- [x] Step 1: Write T18d at the repo level: `create_steps_tx` inside one transaction with 2 150 `NewJobStep`s succeeds and all rows exist; a forced failure in the second chunk (duplicate `step_name` at index 1 500) rolls back every row. Run: RED ("too many arguments" / bind-limit error on 2 150 × 31 params once the column is added).
- [x] Step 2: Migration: `ALTER TABLE job ADD COLUMN IF NOT EXISTS parent_step_attempt INTEGER;` and `ALTER TABLE job_step ADD COLUMN IF NOT EXISTS input_template JSONB;` with a header comment (catalog-only, nullable, no default).
- [x] Step 3: Add the columns to the row structs, `step_columns!`, the job column list and the insert (31 columns); chunk the insert. `create_steps_tx` must take an executor that can run several statements (change the bound to `&mut PgConnection` / `Acquire` as needed; keep `create_steps(pool, …)` working by opening a transaction).
- [x] Step 4: Run stroem-db tests; GREEN.
- [x] Step 5: Commit `feat(db): migration 056 (parent_step_attempt, input_template), chunked step insert`. Also fix the spec's stale § 4.5 sentence ("`RetryScheduled` → start the wake-up") to "the row waits for the retry loop (§ 4.6)" in this commit. Done 2026-12-09: ee71c53f.

### Task 2: Attempt-aware repo writes (stroem-db)

**Files:**
- Modify: `crates/stroem-db/src/repos/job_step.rs`, `crates/stroem-db/src/repos/job.rs`
- Test: stroem-db tests T1, T2, T4, T5, T6, T7, T9, T10, T11, T12, T8

**Interfaces:**
- Produces:
  - `pub enum TaskFailCause { ChildFailed, Timeout }`; `pub struct TaskFailure { pub attempt: i32, pub cause: TaskFailCause }`.
  - `JobStepRepo::fail_or_retry_task(pool, job_id, step_name, error, task: TaskFailure, delay_for: impl FnOnce(&JobStepRow) -> u64) -> Result<FailOutcome>`: job `FOR SHARE`, row `FOR UPDATE`; `NotApplied` unless the row is `running`, `action_type = 'task'` and `retry_attempt = task.attempt`; retry only if `input_template IS NOT NULL`, budget left, job live, and for `Timeout` the current child (`parent_job_id`, `parent_step_name`, `COALESCE(parent_step_attempt,0) = attempt`) read `FOR SHARE` is `pending`/`running`; else `Failed`. `fail_or_retry` keeps the Phase A never-retry for task rows.
  - `retry_at` in both functions: `clock_timestamp() + make_interval(secs => $delay)`.
  - `mark_completed_if_running(…, child_attempt: i32)` and `mark_cancelled_for_child(pool, job_id, step_name, child_attempt: i32)` add `AND retry_attempt = $child_attempt` (keep `mark_cancelled` for its other callers).
  - `fail_task_dispatch(…, observed_attempt: i32)` (`Ready` case) and `stamp_task_pin(…, observed_attempt: i32)`: one transaction, parent `FOR SHARE` (not live → nothing), `AND retry_attempt = $observed AND <due>`.
  - `JobStepRepo::claim_task_dispatch_tx(tx, job_id, step_name, task_pin, observed_attempt, display_input) -> Result<bool>`: parent `FOR SHARE`, then the guarded `UPDATE … status='running', started_at=clock_timestamp(), input=$display`.
  - `JobRepo::list_orphaned_task_children`: adds the attempt-mismatch branch.
  - `JobRepo::get_settled_descendants_with_running_parent_step`: adds current-child and `metrics_recorded_at IS NULL` filters.
  - `JobRepo::list_due_retry_jobs(pool, after: Option<Uuid>, limit: i64) -> Result<Vec<Uuid>>` (T8; `retry_at <= NOW()` with the attempt > 0 predicate of spec § 4.6; ordered by `job_id`, cursor).
  - `JobRepo::list_legacy_task_rows(pool) -> Result<Vec<(Uuid, String)>>` (spec § 5 query + `input_template IS NULL`).
  - `JobRepo::mark_failed_tx` gets a status check (`pending`/`running`) and returns `bool` applied (T12).
  - `create_retry_job`'s update becomes `GREATEST(retry_at, $deadline)` (T10, in `settlement/retry.rs`; test here or in Task 6).
  - The deferred resolve writes a task budget only when `input_template IS NOT NULL` and never writes the template (T11).
- [x] Steps: one RED → GREEN → commit cycle per bullet group (fail/retry T1/T2/T9; child writes T5; pre-claim and claim T3/T4; listings T6/T7/T8; compensation T12; resolve/expansion T11). Commit messages `feat(db): …`. Done 2026-12-09: 324ee94e, 555d9c09, 8bf99c33, ccb70f0d, ff84e01e.

### Task 3: Switch, template and budget at row creation

**Files:**
- Modify: `crates/stroem-server/src/config.rs` (`ServerConfig.task_step_retry: bool`, serde default `false`; `JobDefaults.task_step_retry`), `crates/stroem-server/src/job_creator.rs` (`build_step`, `deferred_row`, `retry_cols` clamp), `crates/stroem-server/src/cascade.rs` (instance rows copy `input_template`)
- Test: `job_creator` unit tests T32; cascade unit test (instance copies the template)

**Interfaces:**
- Consumes: Task 1 columns.
- Produces: with `defaults.task_step_retry`, a task row has `input_template = flow input` and the clamped budget; a deferred row has `input_template`; otherwise neither. `fn clamp_task_retry(RetryCols) -> RetryCols` (D9).
- [x] Steps: T32 RED (both switch states) → implement → GREEN → commit `feat(server): task_step_retry switch writes template and budget`. Done 2026-12-09: 8a5f39a4.

### Task 4: Dispatch claim in the creation transaction

**Files:**
- Modify: `crates/stroem-server/src/settlement/dispatch.rs` (`handle_task_steps_pass`), `crates/stroem-server/src/job_creator.rs` (`create_job_for_task_inner` + its tx block, compensation)
- Test: `crates/stroem-server/tests/task_step_retry_test.rs` T20, T21, T22, T23, T25 (pin parts), T26

**Interfaces:**
- Consumes: Task 2 `claim_task_dispatch_tx`, guarded pre-claim writes.
- Produces: `pub(crate) struct TaskClaim { job_id: Uuid, step_name: String, observed_attempt: i32, task_pin: Option<(String,String,String)>, display_input: JsonValue }` passed to `create_job_for_task_inner` (new `claim: Option<TaskClaim>` parameter); a lost claim returns `Err` carrying `TaskClaimLost` (typed, `downcast_ref`). The child `INSERT` writes `parent_step_attempt = observed_attempt`. Dispatch renders `COALESCE(input_template, input)`; no separate `update_input` after the claim. The pass skips placeholder rows and (outside the retry scope, Task 7) rows at attempt > 0; it skips attempt > 0 rows that are not due.
- [x] Steps: RED for each named test → implement → GREEN → existing `task_step_retry_test` (Phase A) and dispatch tests green → commit `feat(server): claim task dispatch in the child creation transaction`. Done 2026-12-09: 3ba379b2.

### Task 5: Child results, timeout and stale children

**Files:**
- Modify: `crates/stroem-server/src/settlement/propagate.rs`, `crates/stroem-server/src/settlement/mod.rs` (`task_step_failed`), `crates/stroem-server/src/recovery.rs` (Phase 2 for task rows passes `TaskFailure { cause: Timeout, attempt }`; `StaleStepInfo` carries `retry_attempt`; Phase 2.1 listing), validation (`crates/stroem-common/src/validation.rs`: remove the two warnings, T31)
- Test: T13, T14, T15, T16, T17, T19, T24, T27, T29

**Interfaces:**
- Consumes: Task 2 writes; Task 4 stamp.
- Produces: `Settlement::task_step_failed(job_id, step_name, error, task: TaskFailure) -> Result<FailOutcome>` (server-log line as `step_failed`; `Failed` → advance; `RetryScheduled` → no advance; `NotApplied` → log "child result not applied", advance).
- [x] Steps: RED per test → implement → GREEN → commit `feat(server): retry a type: task step on child failure and timeout`. Done 2026-12-09: 7323f5f6, 45fb17d5 (validation warnings removed).

### Task 6: Retry-loop-independent integration cases

**Files:** `crates/stroem-server/tests/task_step_retry_test.rs`
- [x] T18c (both switch states), T21 + a tick after the cancel, T25 (templated ref), T28, T10 → RED/GREEN as needed → commit `test(server): task step retry interactions`. Done 2026-12-09: d1ab77ae, 83df5b64.

### Task 7: `retry_wake` loop, scope, beats, health

**Files:**
- Create: `crates/stroem-server/src/retry_wake.rs`
- Modify: `crates/stroem-server/src/state.rs` (`BackgroundTasks.retry_wake_alive`, `retry_wake_beat`), `crates/stroem-server/src/web/health.rs` (`background_report_of` → 4 rows, `retry_wake` uses `recovery_stall_secs`), `crates/stroem-server/src/main.rs` / runtime spawn (leader-gated like recovery; copy recovery's standby beat behaviour exactly), `settlement/dispatch.rs`, `settlement/deferred.rs`, `settlement/mod.rs` (reconcile loop), `cascade.rs` apply loop, `job_creator.rs` (per flow step), recovery's leader start-up warning (`list_legacy_task_rows`)
- Test: T18, T18a, T18b; health unit tests (`unfit_loop` names `retry_wake`)

**Interfaces:**
- Produces: `pub async fn retry_wake::scope<F: Future>(beat: Arc<Heartbeat>, f: F) -> F::Output` (tokio `task_local!`), `pub fn retry_wake::in_scope() -> bool`, `pub fn retry_wake::beat()` (no-op outside), `pub async fn retry_wake::tick(state: &AppState, cursor: &mut Option<Uuid>) -> Result<usize>` (≤ 50 jobs, `advance` each inside `scope`, cursor moves past every job), `pub async fn retry_wake::run(state, …)` (loop every `recovery.sweep_interval_secs`, `AliveGuard`, beats per tick and per job).
- Beat counter for tests: `Heartbeat` exposes a beat count or the test scope uses a counting heartbeat (choose the smallest change).
- [x] Steps: RED per test (T18a first: a sibling's `advance` must not dispatch a due attempt-1 row) → implement → GREEN → full suite (Task 8 precondition) → commit `feat(server): retry_wake loop, the only creator of retry children`. Done 2026-12-09: 3e41ccf5, e893b441, 07f17cc1, 96555838, dffa3559, a650967b.

### Task 8: API `attempt`, UI label, e2e, docs

**Files:**
- Modify: `crates/stroem-server/src/web/api/jobs.rs` (`child_jobs[].attempt`, T30), `ui/src/…` child job link component + vitest (T33), `tests/e2e.sh` (T34: switch on, short `recovery.sweep_interval_secs`, marker-file child), docs per spec § 7, `CONTEXT.md`, `docs/internal/TODO.md`, `docs/internal/architecture/job-lifecycle.md`, `operations.md`, `docs/internal/stroem-v2-plan.md`, llms.txt regenerate.
- [x] Steps: T30 RED/GREEN → commit; T33 RED/GREEN (`bun run lint`, `bun run build`) → commit; e2e → commit; docs → commit. Done 2026-12-09: f09913e4 (API `child_jobs[].attempt`), afa72a4d (UI label), bc08d65b + 15c73f22 (docs, CONTEXT.md, TODO.md, AGENTS.md tripwire), 39a85a44 (read-path audit key set), c088dc5f (e2e section 23, passed locally).

### Task 9: Gate

- [ ] `df -h /`; `cargo fmt --check --all`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace --no-fail-fast`; `cd ui && bun run lint && bun run build`; `./tests/e2e.sh` if Docker allows.
- [ ] Codex implementation gate (fresh thread, scope rule + § 5.1 + removed mechanisms in the first prompt) until MERGE-READY.
- [ ] Branch checks, push, PR with base `fix/task-step-retry-timeout` while #26 is open. Do not merge.

### Task 9: Remove the switch (user decision 2026-12-10)

- [x] `ServerConfig.task_step_retry` and `JobDefaults.task_step_retry` removed; `build_step` and `deferred_row` always write the template; the hook step needs no override (a `type: task` hook action creates its job in its own branch). Tests: the switch pairs become with/without `retry:`; T25, T27a and T28 build the row without a template by SQL (a row of an older release); the Phase A never-retry tests are deleted where a retry test covers the path, or use a fixture without `retry:`. The e2e override and the config docs lose the setting; `operations/recovery.md` documents the behaviour change, the rolling-upgrade window and a rollback without a drain step.
