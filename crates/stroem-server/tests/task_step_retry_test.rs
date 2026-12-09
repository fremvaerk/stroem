//! `retry:` on a `type: task` step (spec
//! `docs/superpowers/specs/2026-12-09-task-step-retry-design.md`). With the
//! server switch `task_step_retry` off, a task row is as in Phase A: no
//! failure path retries it, a timeout fails the step and cancels its live
//! child, and a child result never overwrites a step that is no longer
//! `running`. With the switch on, a child failure or a timeout retries the
//! step with a new child, and every write checks the attempt. Only the
//! retry loop (`retry_wake`) creates a retry child; `wake_retries` runs one
//! of its ticks.

use crate::common::capture::capture;
use crate::common::pinned::{
    api_req, claim_once, execute_task, job_log_text, pinned_workspace_fixture, register_worker,
    worker_req, PinnedFixture, PinnedFixtureOpts, ETL_MAIN, ETL_RELEASE, FIXTURE_WORKER_TOKEN,
};
use anyhow::Result;
use http::StatusCode;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use stroem_common::models::workflow::WorkspaceConfig;
use stroem_db::{JobRepo, JobRow, JobStepRepo, JobStepRow};
use stroem_server::blob_storage::{BlobArchive, LocalBlobArchive};
use stroem_server::config::{
    DbConfig, LogStorageConfig, RecoveryConfig, RetentionConfig, ServerConfig, WorkspaceSourceDef,
};
use stroem_server::log_storage::LogStorage;
use stroem_server::state::AppState;
use stroem_server::web::build_router;
use stroem_server::workspace::WorkspaceManager;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const WORKSPACE: &str = r#"
actions:
  work:
    type: script
    script: "echo hi"
  fail:
    type: script
    script: "exit 1"
  run-child:
    type: task
    task: child
  run-child-retrying:
    type: task
    task: child
    retry:
      max_attempts: 3
      delay: 1s
  run-failing-child:
    type: task
    task: failing-child
  work-retrying:
    type: script
    script: "echo hi"
    retry:
      max_attempts: 3
      delay: 1s
  run-retrying-child:
    type: task
    task: retrying-child
  run-bad-default-child:
    type: task
    task: bad-default-child
  run-child-fifty:
    type: task
    task: child
    retry:
      max_attempts: 50
      delay: 1s
  run-failing-child-hooked:
    type: task
    task: failing-child-hooked
  run-files-child:
    type: task
    task: files-child
  run-files2-child:
    type: task
    task: files2-child
  run-fan1000:
    type: task
    task: fan1000
  run-fan1001:
    type: task
    task: fan1001
  # A cross-workspace task with a connection-typed input.
  call-deploy:
    type: task
    task: owner.deploy
  # A hook action no `script` worker claims.
  note:
    type: docker
    image: alpine:3
    cmd: "true"
  gate-action:
    type: approval
    message: "ok?"
  run-retry-plain:
    type: task
    task: retry-plain
  run-fan-child:
    type: task
    task: fan-child
  run-three-steps:
    type: task
    task: three-steps
  run-three-gates:
    type: task
    task: three-gates
  run-fan-child1:
    type: task
    task: fan-child1
  run-one-gate:
    type: task
    task: one-gate

tasks:
  child:
    flow:
      work:
        action: work
  failing-child:
    flow:
      boom:
        action: fail
  retrying-child:
    flow:
      work:
        action: work-retrying
  failing-child-hooked:
    on_error:
      - action: note
    flow:
      boom:
        action: fail

  # Step-level retry on a `type: task` step that times out.
  step-retry-timeout:
    flow:
      run:
        action: run-child
        timeout: 1m
        retry:
          max_attempts: 3
          delay: 1s

  # Action-level retry (on the `type: task` action) that times out.
  action-retry-timeout:
    flow:
      run:
        action: run-child-retrying
        timeout: 1m

  # No retry: a timeout fails the step.
  plain-timeout:
    flow:
      run:
        action: run-child
        timeout: 1m

  plain:
    flow:
      run:
        action: run-child

  # A task step whose child suspends three approvals at its initialisation.
  plain-gates:
    flow:
      run:
        action: run-three-gates

  # Task-level retry on a top-level parent whose child fails.
  parent-task-retry:
    retry:
      max_attempts: 2
      delay: 1s
    flow:
      run:
        action: run-failing-child

  # Step-level retry on a `type: task` step whose child fails.
  parent-step-retry:
    flow:
      run:
        action: run-failing-child
        retry:
          max_attempts: 3
          delay: 1s

  # The child's own step has a retry budget; the parent step times out.
  retrying-child-timeout:
    flow:
      run:
        action: run-retrying-child
        timeout: 1m

  fan-child:
    flow:
      fan:
        action: run-child
        for_each: [1, 2, 3]
  three-steps:
    flow:
      s1:
        action: work
      s2:
        action: work
      s3:
        action: work
  three-gates:
    flow:
      g1:
        action: gate-action
      g2:
        action: gate-action
      g3:
        action: gate-action
  # Three approvals that one `advance` of the job suspends.
  gates-after-work:
    flow:
      first:
        action: work
      g1:
        action: gate-action
        depends_on: [first]
      g2:
        action: gate-action
        depends_on: [first]
      g3:
        action: gate-action
        depends_on: [first]

  # T18: a task step with a long retry delay and two worker siblings.
  retry-with-siblings:
    flow:
      run:
        action: run-child
        retry:
          max_attempts: 3
          delay: 1h
      side1:
        action: work
      side2:
        action: work

  # T18: a retrying task step beside a chain whose promotion can fail.
  retry-and-chain:
    flow:
      run:
        action: run-child
        retry:
          max_attempts: 3
          delay: 1s
      x:
        action: work
      y:
        action: work
        depends_on: [x]

  # T18a: two task steps; only `b` retries.
  two-task-steps:
    flow:
      a:
        action: run-child
      b:
        action: run-child
        retry:
          max_attempts: 3
          delay: 1s

  # T18: a failed retry dispatch promotes an approval successor.
  retry-then-gate:
    flow:
      run:
        action: run-child
        continue_on_failure: true
        retry:
          max_attempts: 3
          delay: 1s
      gate:
        action: gate-action
        depends_on: [{ step: run, accept: [completed, failed] }]

  # T18: a retrying task step one level down.
  nest-retry-plain:
    flow:
      outer:
        action: run-retry-plain

  # T18b: retry children whose creation or initialisation has many rows.
  retry-fan:
    flow:
      run:
        action: run-fan-child
        retry:
          max_attempts: 3
          delay: 1s
  retry-three-steps:
    flow:
      run:
        action: run-three-steps
        retry:
          max_attempts: 3
          delay: 1s
  retry-three-gates:
    flow:
      run:
        action: run-three-gates
        retry:
          max_attempts: 3
          delay: 1s
  three-task-steps:
    flow:
      a:
        action: run-child
      b:
        action: run-child
      c:
        action: run-child

  # A sequential for_each with a per-step timeout shorter than the loop.
  seq-loop-timeout:
    flow:
      fan:
        action: work
        for_each: [1, 2, 3]
        sequential: true
        timeout: 1m

  # Task step retry (switch on): a task step with a step-level retry.
  retry-plain:
    flow:
      run:
        action: run-child
        retry:
          max_attempts: 3
          delay: 1s

  # A retried task step with 1 vs 4 input fields that render through Tera
  # (not a bare `{{ path }}`, which is read from the context directly).
  retry-fields1:
    flow:
      run:
        action: run-child
        input:
          f1: "v{{ 1 + 1 }}"
        retry:
          max_attempts: 3
          delay: 1s
  retry-fields4:
    flow:
      run:
        action: run-child
        input:
          f1: "v{{ 1 + 1 }}"
          f2: "v{{ 1 + 1 }}"
          f3: "v{{ 1 + 1 }}"
          f4: "v{{ 1 + 1 }}"
        retry:
          max_attempts: 3
          delay: 1s

  # The step input fails to render at dispatch.
  render-fail:
    flow:
      run:
        action: run-child
        input:
          x: "{{ input.nope.deep }}"
        retry:
          max_attempts: 3
          delay: 1s

  # A literal whose rendered value looks like a template.
  raw-literal:
    flow:
      run:
        action: run-child
        input:
          x: "{% raw %}{{ not_rendered }}{% endraw %}"
        retry:
          max_attempts: 3
          delay: 1s

  # The child task's own input default fails to render at creation.
  creation-error:
    flow:
      run:
        action: run-bad-default-child
        retry:
          max_attempts: 3
          delay: 1s

  bad-default-child:
    input:
      x:
        type: string
        default: "{{ secret.missing.deep }}"
    flow:
      work:
        action: work

  files-child:
    input:
      data_file:
        type: file
    flow:
      work:
        action: work

  # T26: a file input passed on to the child.
  file-retry:
    input:
      data_file:
        type: file
    flow:
      run:
        action: run-files-child
        input:
          data_file: "{{ input.data_file }}"
        retry:
          max_attempts: 3
          delay: 1s

  # T18b: the same with two file inputs.
  files2-child:
    input:
      data_file:
        type: file
      extra_file:
        type: file
    flow:
      work:
        action: work
  file2-retry:
    input:
      data_file:
        type: file
      extra_file:
        type: file
    flow:
      run:
        action: run-files2-child
        input:
          data_file: "{{ input.data_file }}"
          extra_file: "{{ input.extra_file }}"
        retry:
          max_attempts: 3
          delay: 1s

  # T18b: retry children whose loop expands into one insert statement
  # (1 000 rows) or two (1 001 rows).
  fan1000:
    flow:
      fan:
        action: work
        for_each: "{{ range(end=1000) | json_encode() }}"
  fan1001:
    flow:
      fan:
        action: work
        for_each: "{{ range(end=1001) | json_encode() }}"
  retry-fan1000:
    flow:
      run:
        action: run-fan1000
        retry:
          max_attempts: 3
          delay: 1s
  retry-fan1001:
    flow:
      run:
        action: run-fan1001
        retry:
          max_attempts: 3
          delay: 1s

  # T18c: a task-level retry (long delay) of a job whose `type: task`
  # step waits for a worker step.
  gated-task-retry:
    retry:
      max_attempts: 2
      delay: 1h
    flow:
      first:
        action: work
      second:
        action: run-child
        depends_on: [first]

  # T23: a task step promoted after a worker step.
  after-work:
    flow:
      first:
        action: work
      second:
        action: run-child
        depends_on: [first]
        retry:
          max_attempts: 3
          delay: 1s

  # T23: a connection NAME crosses into the owner workspace on every attempt.
  xws-conn-retry:
    flow:
      run:
        action: call-deploy
        input:
          db: owner-db
        retry:
          max_attempts: 3
          delay: 1s

  # T28: a task loop behind a worker step.
  gated-loop:
    flow:
      first:
        action: work
      fan:
        action: run-child
        depends_on: [first]
        for_each: [1]
        retry:
          max_attempts: 3
          delay: 1s

  # T14/T29: every attempt fails; the parent and each child have on_error.
  retry-two-fails:
    on_error:
      - action: note
    flow:
      run:
        action: run-failing-child-hooked
        retry:
          max_attempts: 2
          delay: 1s

  # T14: the same with continue_on_failure.
  retry-two-fails-continue:
    flow:
      run:
        action: run-failing-child
        continue_on_failure: true
        retry:
          max_attempts: 2
          delay: 1s

  # T15: action-level retry on a `type: task` action.
  action-retry:
    flow:
      run:
        action: run-child-retrying

  # T15: an out-of-range action-level budget (D9).
  action-retry-fifty:
    flow:
      run:
        action: run-child-fifty

  # T24: a for_each over a `type: task` action with retry.
  task-loop-retry:
    flow:
      fan:
        action: run-child
        for_each: [1, 2]
        retry:
          max_attempts: 3
          delay: 1s

  # A for_each over a `type: task` action, with retry and timeout.
  task-loop-timeout:
    flow:
      fan:
        action: run-child
        for_each: [1, 2]
        timeout: 1m
        retry:
          max_attempts: 3
          delay: 1s

  # Differential beat tests (spec § 4.6): the same flow with fewer items.
  fan-child1:
    flow:
      fan:
        action: run-child
        for_each: [1]
  retry-fan1:
    flow:
      run:
        action: run-fan-child1
        retry:
          max_attempts: 3
          delay: 1s
  task-loop-retry3:
    flow:
      fan:
        action: run-child
        for_each: [1, 2, 3]
        retry:
          max_attempts: 3
          delay: 1s
  one-gate:
    flow:
      g1:
        action: gate-action
  retry-one-gate:
    flow:
      run:
        action: run-one-gate
        retry:
          max_attempts: 3
          delay: 1s
  gate-after-work:
    flow:
      first:
        action: work
      g1:
        action: gate-action
        depends_on: [first]
  # Conditional steps that one cascade renders (2 or 4).
  when2:
    flow:
      first:
        action: work
      c1:
        action: work
        depends_on: [first]
        when: "{{ true }}"
      c2:
        action: work
        depends_on: [first]
        when: "{{ true }}"
  when4:
    flow:
      first:
        action: work
      c1:
        action: work
        depends_on: [first]
        when: "{{ true }}"
      c2:
        action: work
        depends_on: [first]
        when: "{{ true }}"
      c3:
        action: work
        depends_on: [first]
        when: "{{ true }}"
      c4:
        action: work
        depends_on: [first]
        when: "{{ true }}"
  # Conditional loops whose `when` and `for_each` one cascade renders.
  loops1:
    flow:
      first:
        action: work
      l1:
        action: work
        depends_on: [first]
        when: "{{ true }}"
        for_each: "{{ [1] | json_encode() }}"
  loops3:
    flow:
      first:
        action: work
      l1:
        action: work
        depends_on: [first]
        when: "{{ true }}"
        for_each: "{{ [1] | json_encode() }}"
      l2:
        action: work
        depends_on: [first]
        when: "{{ true }}"
        for_each: "{{ [1] | json_encode() }}"
      l3:
        action: work
        depends_on: [first]
        when: "{{ true }}"
        for_each: "{{ [1] | json_encode() }}"
  # A chain behind a false `when`: one cascade skips it one step per pass.
  skipchain2:
    flow:
      first:
        action: work
      head:
        action: work
        depends_on: [first]
        when: "{{ false }}"
      s2:
        action: work
        depends_on: [head]
  skipchain5:
    flow:
      first:
        action: work
      head:
        action: work
        depends_on: [first]
        when: "{{ false }}"
      s2:
        action: work
        depends_on: [head]
      s3:
        action: work
        depends_on: [s2]
      s4:
        action: work
        depends_on: [s3]
      s5:
        action: work
        depends_on: [s4]
"#;

/// Workspace `owner`: a task with a connection-typed input, and a shared
/// connection that the `default` workspace passes by name.
const OWNER_WORKSPACE: &str = r#"
connection_types:
  pg:
    host:
      type: string
connections:
  owner-db:
    type: pg
    shared: true
    host: owner-host
actions:
  go:
    type: script
    script: "echo go"
tasks:
  deploy:
    input:
      db:
        type: pg
    flow:
      go:
        action: go
"#;

struct App {
    state: AppState,
    router: axum::Router,
    pool: PgPool,
    _tmp: TempDir,
}

async fn app() -> Result<App> {
    app_with(false).await
}

/// The test app with the `task_step_retry` switch set.
async fn app_with(task_step_retry: bool) -> Result<App> {
    let test_db = stroem_test_support::test_db().await;
    app_on(test_db.pool.clone(), test_db.url, task_step_retry).await
}

/// A replica on an existing database, with the `task_step_retry` switch set.
async fn app_on(pool: PgPool, db_url: String, task_step_retry: bool) -> Result<App> {
    let tmp = TempDir::new()?;
    let log_dir = tmp.path().join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let config = ServerConfig {
        listen: "127.0.0.1:0".to_string(),
        db: DbConfig { url: db_url },
        log_storage: LogStorageConfig {
            local_dir: log_dir.to_string_lossy().to_string(),
            s3: None,
            archive: None,
            read: Default::default(),
        },
        workspaces: HashMap::from([
            (
                "default".to_string(),
                WorkspaceSourceDef::Folder {
                    triggers: true,
                    display_name: None,
                    description: None,
                    path: tmp.path().to_string_lossy().to_string(),
                },
            ),
            (
                "owner".to_string(),
                WorkspaceSourceDef::Folder {
                    triggers: true,
                    display_name: None,
                    description: None,
                    path: tmp.path().to_string_lossy().to_string(),
                },
            ),
        ]),
        libraries: HashMap::new(),
        git_auth: HashMap::new(),
        worker_token: FIXTURE_WORKER_TOKEN.to_string(),
        auth: None,
        // Long enough that no other sweep phase touches these jobs.
        recovery: RecoveryConfig {
            heartbeat_timeout_secs: 3600,
            sweep_interval_secs: 60,
            unmatched_step_timeout_secs: 3600,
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
        task_step_retry,
        pin_store: None,
    };
    let ws: WorkspaceConfig = serde_yaml::from_str(WORKSPACE)?;
    let owner: WorkspaceConfig = serde_yaml::from_str(OWNER_WORKSPACE)?;
    let mgr = WorkspaceManager::from_configs(vec![
        ("default".to_string(), ws, None),
        ("owner".to_string(), owner, None),
    ]);
    let log_storage = LogStorage::new(&config.log_storage.local_dir);
    let inputs: Arc<dyn BlobArchive> = Arc::new(LocalBlobArchive::new(tmp.path().join("inputs")));
    let state = AppState::new(pool.clone(), mgr, config, log_storage, HashMap::new(), None)
        .with_input_blob(Some(inputs));
    let router = build_router(state.clone(), CancellationToken::new());
    Ok(App {
        state,
        router,
        pool,
        _tmp: tmp,
    })
}

async fn execute(app: &App, task: &str) -> Result<Uuid> {
    let (status, body) = execute_task(&app.router, "default", task, json!({}), None).await;
    assert_eq!(status, StatusCode::OK, "execute {task}: {body}");
    Ok(body["job_id"].as_str().expect("job_id").parse()?)
}

async fn step(pool: &PgPool, job_id: Uuid, name: &str) -> Result<JobStepRow> {
    Ok(JobStepRepo::get_step(pool, job_id, name)
        .await?
        .unwrap_or_else(|| panic!("step {name} of job {job_id}")))
}

async fn job(pool: &PgPool, job_id: Uuid) -> Result<JobRow> {
    Ok(JobRepo::get(pool, job_id)
        .await?
        .unwrap_or_else(|| panic!("job {job_id}")))
}

/// Every child job of `parent`, any status, oldest first.
async fn children(pool: &PgPool, parent: Uuid) -> Result<Vec<JobRow>> {
    let mut rows = JobRepo::list_children(pool, parent).await?;
    rows.reverse();
    Ok(rows)
}

/// Move the step's start an hour back, so its `timeout` has elapsed.
async fn backdate_start(pool: &PgPool, job_id: Uuid, name: &str) -> Result<()> {
    sqlx::query(
        "UPDATE job_step SET started_at = NOW() - INTERVAL '1 hour' \
         WHERE job_id = $1 AND step_name = $2",
    )
    .bind(job_id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(())
}

/// Claim the one ready step on `worker` and report `result` for it.
async fn claim_and_report(app: &App, worker: &str, job_id: Uuid, name: &str, result: Value) {
    claim_and_report_on(&app.router, worker, job_id, name, result).await
}

/// [`claim_and_report`] through any replica's router.
async fn claim_and_report_on(
    router: &axum::Router,
    worker: &str,
    job_id: Uuid,
    name: &str,
    result: Value,
) {
    let claimed = claim_once(router, worker).await;
    assert_eq!(claimed["job_id"], json!(job_id.to_string()), "{claimed}");
    assert_eq!(claimed["step_name"], json!(name), "{claimed}");
    let (st, body) = worker_req(
        router,
        "POST",
        &format!("/worker/jobs/{job_id}/steps/{name}/complete"),
        Some(result),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "complete {name}: {body}");
}

/// What a timed-out `type: task` step with a retry budget left behind.
#[derive(Debug, PartialEq)]
struct Snapshot {
    step_status: String,
    retry_attempt: i32,
    children: usize,
    first_child_status: String,
}

async fn snapshot(pool: &PgPool, parent: Uuid) -> Result<Snapshot> {
    let run = step(pool, parent, "run").await?;
    let kids = children(pool, parent).await?;
    Ok(Snapshot {
        step_status: run.status,
        retry_attempt: run.retry_attempt,
        children: kids.len(),
        first_child_status: kids.first().map(|c| c.status.clone()).unwrap_or_default(),
    })
}

/// The recovery step-timeout sweep fails a `type: task` step that has a
/// retry budget instead of resetting it to `ready`, and cancels the live
/// child. A later `advance` of the job (any event: a sibling step, a
/// recovery tick) must not dispatch a second child.
async fn timeout_never_retries_task_step(task: &str) -> Result<()> {
    let app = app().await?;
    let parent = execute(&app, task).await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(run.status, "running", "the task step is dispatched");
    assert!(
        run.max_retries.is_none(),
        "a new type: task row carries no retry budget"
    );
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 1, "one child at dispatch");
    assert_eq!(kids[0].status, "pending");

    // A row created by a pre-fix replica still carries the budget.
    sqlx::query("UPDATE job_step SET max_retries = 2 WHERE job_id = $1 AND step_name = 'run'")
        .bind(parent)
        .execute(&app.pool)
        .await?;
    backdate_start(&app.pool, parent, "run").await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    let after_sweep = snapshot(&app.pool, parent).await?;

    app.state.settlement().advance(parent).await?;
    let after_advance = snapshot(&app.pool, parent).await?;

    let expected = Snapshot {
        step_status: "failed".into(),
        retry_attempt: 0,
        children: 1,
        first_child_status: "cancelled".into(),
    };
    assert_eq!(
        (&after_sweep, &after_advance),
        (&expected, &expected),
        "(after the timeout sweep, after a later advance)"
    );

    let run = step(&app.pool, parent, "run").await?;
    assert!(
        run.error_message
            .as_deref()
            .is_some_and(|e| e.contains("timed out")),
        "{:?}",
        run.error_message
    );
    assert_eq!(job(&app.pool, parent).await?.status, "failed");
    let log = job_log_text(&app.pool, &app.state, parent).await;
    assert!(
        !log.contains("[retry]"),
        "a task step never retries, so no retry line: {log}"
    );
    Ok(())
}

#[tokio::test]
async fn step_retry_on_task_step_is_not_taken_on_timeout() -> Result<()> {
    timeout_never_retries_task_step("step-retry-timeout").await
}

#[tokio::test]
async fn action_retry_on_task_action_is_not_taken_on_timeout() -> Result<()> {
    timeout_never_retries_task_step("action-retry-timeout").await
}

/// A child that finishes after a timeout failed its parent step does not
/// overwrite that step (the natural path: the worker reports the child's
/// running step after the sweep).
#[tokio::test]
async fn child_finishing_after_parent_step_timeout_does_not_settle_it() -> Result<()> {
    let app = app().await?;
    let parent = execute(&app, "plain-timeout").await?;
    let child = children(&app.pool, parent).await?[0].job_id;
    let worker = register_worker(&app.router, &["script"]).await;
    let claimed = claim_once(&app.router, &worker).await;
    assert_eq!(claimed["job_id"], json!(child.to_string()), "{claimed}");

    backdate_start(&app.pool, parent, "run").await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    assert_eq!(step(&app.pool, parent, "run").await?.status, "failed");
    assert_eq!(job(&app.pool, parent).await?.status, "failed");

    let (st, body) = worker_req(
        &app.router,
        "POST",
        &format!("/worker/jobs/{child}/steps/work/complete"),
        Some(json!({"exit_code": 0, "output": {"late": true}})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");

    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(
        (run.status.as_str(), run.output.is_none()),
        ("failed", true),
        "the late child result must not overwrite the timed-out step"
    );
    assert_eq!(job(&app.pool, parent).await?.status, "failed");
    assert_eq!(job(&app.pool, child).await?.status, "cancelled");
    Ok(())
}

/// `propagate` writes the parent step only while it is `running`: a stale
/// child, completed or failed, leaves a step that is already terminal as it
/// is. A `running` step is still settled by its child.
#[tokio::test]
async fn propagate_settles_only_a_running_parent_step() -> Result<()> {
    let app = app().await?;

    for child_status in ["completed", "failed"] {
        let parent = execute(&app, "plain").await?;
        let child = children(&app.pool, parent).await?[0].job_id;
        sqlx::query(
            "UPDATE job_step SET status = 'failed', error_message = 'Step timed out', \
             completed_at = NOW() WHERE job_id = $1 AND step_name = 'run'",
        )
        .bind(parent)
        .execute(&app.pool)
        .await?;
        sqlx::query(
            "UPDATE job SET status = $2, output = '{\"late\": true}'::jsonb, \
             completed_at = NOW() WHERE job_id = $1",
        )
        .bind(child)
        .bind(child_status)
        .execute(&app.pool)
        .await?;

        let child_row = job(&app.pool, child).await?;
        app.state
            .settlement()
            .propagate(&child_row, parent, "run")
            .await?;

        let run = step(&app.pool, parent, "run").await?;
        assert_eq!(
            (
                run.status.as_str(),
                run.error_message.as_deref(),
                run.output.is_none()
            ),
            ("failed", Some("Step timed out"), true),
            "a {child_status} stale child must not overwrite a failed step"
        );
    }

    // Control: a running step is settled by its child.
    let parent = execute(&app, "plain").await?;
    let child = children(&app.pool, parent).await?[0].job_id;
    sqlx::query(
        "UPDATE job SET status = 'completed', output = '{\"ok\": true}'::jsonb, \
         completed_at = NOW() WHERE job_id = $1",
    )
    .bind(child)
    .execute(&app.pool)
    .await?;
    let child_row = job(&app.pool, child).await?;
    app.state
        .settlement()
        .propagate(&child_row, parent, "run")
        .await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(run.status, "completed");
    assert_eq!(run.output, Some(json!({"ok": true})));
    Ok(())
}

/// The task-level `retry:` of a TOP-LEVEL parent fires when a child failure
/// fails the parent (`guides/retry.md` § Retry + task actions).
#[tokio::test]
async fn task_level_retry_of_parent_fires_when_child_fails() -> Result<()> {
    let app = app().await?;
    let parent = execute(&app, "parent-task-retry").await?;
    let child = children(&app.pool, parent).await?[0].job_id;
    let worker = register_worker(&app.router, &["script"]).await;
    claim_and_report(
        &app,
        &worker,
        child,
        "boom",
        json!({"exit_code": 1, "error": "boom"}),
    )
    .await;

    assert_eq!(job(&app.pool, child).await?.status, "failed");
    assert_eq!(step(&app.pool, parent, "run").await?.status, "failed");
    let parent_row = job(&app.pool, parent).await?;
    assert_eq!(parent_row.status, "failed");
    let retry_id = parent_row
        .retry_job_id
        .expect("the failed parent has a retry job");
    let retry = job(&app.pool, retry_id).await?;
    assert_eq!(retry.source_type, "retry");
    assert_eq!(retry.retry_of_job_id, Some(parent));
    assert_eq!(retry.task_name, "parent-task-retry");
    assert!(retry.parent_job_id.is_none(), "the retry is top-level");
    Ok(())
}

/// Step-level `retry:` on a `type: task` step is not taken when the child
/// fails: the step fails on its first attempt, no second child.
#[tokio::test]
async fn step_retry_on_task_step_is_not_taken_when_child_fails() -> Result<()> {
    let app = app().await?;
    let parent = execute(&app, "parent-step-retry").await?;
    let child = children(&app.pool, parent).await?[0].job_id;
    let worker = register_worker(&app.router, &["script"]).await;
    claim_and_report(
        &app,
        &worker,
        child,
        "boom",
        json!({"exit_code": 1, "error": "boom"}),
    )
    .await;

    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("failed", 0));
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    assert_eq!(job(&app.pool, parent).await?.status, "failed");
    Ok(())
}

/// A live child whose parent step already left `running` without its child
/// being cancelled (the leader restarted after the timeout committed, or the
/// child was inserted after the timeout failed its step) is cancelled by a
/// later sweep.
#[tokio::test]
async fn later_sweep_cancels_child_of_a_failed_task_step() -> Result<()> {
    let app = app().await?;
    let parent = execute(&app, "plain").await?;
    let child = children(&app.pool, parent).await?[0].job_id;
    sqlx::query(
        "UPDATE job_step SET status = 'failed', error_message = 'Step timed out', \
         completed_at = NOW() WHERE job_id = $1 AND step_name = 'run'",
    )
    .bind(parent)
    .execute(&app.pool)
    .await?;

    stroem_server::recovery::sweep_once(&app.state).await?;

    assert_eq!(job(&app.pool, child).await?.status, "cancelled");
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(
        (run.status.as_str(), run.error_message.as_deref()),
        ("failed", Some("Step timed out"))
    );
    assert_eq!(job(&app.pool, parent).await?.status, "failed");
    // The cleanup's diagnostic is tracing only: a job-log line could reopen
    // a child log that was archived after the listing.
    let log = job_log_text(&app.pool, &app.state, child).await;
    assert!(!log.contains("cancelling this job"), "{log}");
    Ok(())
}

/// The kill report of a cancelled child's running step does not retry the
/// step, although it has a retry budget: no worker runs it again.
#[tokio::test]
async fn cancelled_child_step_with_retry_is_not_retried() -> Result<()> {
    let app = app().await?;
    let parent = execute(&app, "retrying-child-timeout").await?;
    let child = children(&app.pool, parent).await?[0].job_id;
    let worker = register_worker(&app.router, &["script"]).await;
    let claimed = claim_once(&app.router, &worker).await;
    assert_eq!(claimed["job_id"], json!(child.to_string()), "{claimed}");

    backdate_start(&app.pool, parent, "run").await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    assert_eq!(job(&app.pool, child).await?.status, "cancelled");

    let (st, body) = worker_req(
        &app.router,
        "POST",
        &format!("/worker/jobs/{child}/steps/work/complete"),
        Some(json!({"exit_code": -1, "error": "Process killed (job cancelled)"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");

    let work = step(&app.pool, child, "work").await?;
    assert_eq!(
        (work.status.as_str(), work.retry_attempt),
        ("failed", 0),
        "the kill of a cancelled job's step is not retried"
    );
    assert_eq!(job(&app.pool, child).await?.status, "cancelled");
    assert_eq!(step(&app.pool, parent, "run").await?.status, "failed");
    Ok(())
}

/// The same for a job a user cancels directly.
#[tokio::test]
async fn user_cancel_of_job_with_retryable_running_step_does_not_retry() -> Result<()> {
    let app = app().await?;
    let job_id = execute(&app, "retrying-child").await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let claimed = claim_once(&app.router, &worker).await;
    assert_eq!(claimed["job_id"], json!(job_id.to_string()), "{claimed}");

    let (st, body) = crate::common::pinned::api_req(
        &app.router,
        "POST",
        &format!("/api/jobs/{job_id}/cancel"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let (st, body) = worker_req(
        &app.router,
        "POST",
        &format!("/worker/jobs/{job_id}/steps/work/complete"),
        Some(json!({"exit_code": -1, "error": "Process killed (job cancelled)"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");

    let work = step(&app.pool, job_id, "work").await?;
    assert_eq!((work.status.as_str(), work.retry_attempt), ("failed", 0));
    assert_eq!(job(&app.pool, job_id).await?.status, "cancelled");
    Ok(())
}

/// A `for_each` step's `timeout` applies to each instance, not to the whole
/// loop: a sequential loop that runs longer than the timeout is not failed
/// through its placeholder, and it settles.
#[tokio::test]
async fn for_each_timeout_applies_per_instance_not_to_the_loop() -> Result<()> {
    let app = app().await?;
    let job_id = execute(&app, "seq-loop-timeout").await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let done = json!({"exit_code": 0});
    claim_and_report(&app, &worker, job_id, "fan[0]", done.clone()).await;
    let claimed = claim_once(&app.router, &worker).await;
    assert_eq!(claimed["step_name"], json!("fan[1]"), "{claimed}");

    backdate_start(&app.pool, job_id, "fan").await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    assert_eq!(
        step(&app.pool, job_id, "fan").await?.status,
        "running",
        "the placeholder does not time out"
    );

    let (st, body) = worker_req(
        &app.router,
        "POST",
        &format!("/worker/jobs/{job_id}/steps/fan[1]/complete"),
        Some(done.clone()),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    claim_and_report(&app, &worker, job_id, "fan[2]", done).await;

    assert_eq!(step(&app.pool, job_id, "fan").await?.status, "completed");
    assert_eq!(job(&app.pool, job_id).await?.status, "completed");
    Ok(())
}

/// A `for_each` over a `type: task` action: the placeholder neither times
/// out nor retries (no child of its own); a timed-out instance fails without
/// a retry and its child is cancelled, the other instance runs on.
#[tokio::test]
async fn task_loop_timeout_fails_only_the_instance() -> Result<()> {
    let app = app().await?;
    let parent = execute(&app, "task-loop-timeout").await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2, "one child per instance");

    backdate_start(&app.pool, parent, "fan").await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    app.state.settlement().advance(parent).await?;
    assert_eq!(step(&app.pool, parent, "fan").await?.status, "running");
    assert_eq!(children(&app.pool, parent).await?.len(), 2);

    backdate_start(&app.pool, parent, "fan[0]").await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    app.state.settlement().advance(parent).await?;

    let fan0 = step(&app.pool, parent, "fan[0]").await?;
    assert_eq!((fan0.status.as_str(), fan0.retry_attempt), ("failed", 0));
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2, "no retry child");
    let by_step = |name: &str| {
        kids.iter()
            .find(|c| c.parent_step_name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("child of {name}"))
            .status
            .clone()
    };
    assert_eq!(by_step("fan[0]"), "cancelled");
    assert_eq!(by_step("fan[1]"), "pending");
    assert_eq!(step(&app.pool, parent, "fan[1]").await?.status, "running");
    Ok(())
}

/// Phase 2.1 is bounded like Phase 4.5: each cancellation runs `advance`,
/// which can wait on a cold pin, so no new cancellation starts once the
/// budget is spent (the first always runs) and the rest wait for the next
/// sweep.
#[tokio::test]
async fn orphan_cleanup_is_bounded_and_resumes_on_the_next_sweep() -> Result<()> {
    let app = app().await?;
    let mut kids = Vec::new();
    for _ in 0..2 {
        let parent = execute(&app, "plain").await?;
        kids.push(children(&app.pool, parent).await?[0].job_id);
        sqlx::query(
            "UPDATE job_step SET status = 'failed', completed_at = NOW() \
             WHERE job_id = $1 AND step_name = 'run'",
        )
        .bind(parent)
        .execute(&app.pool)
        .await?;
    }
    let cancelled = |pool: sqlx::PgPool, kids: Vec<uuid::Uuid>| async move {
        let mut n = 0;
        for k in kids {
            if job(&pool, k).await?.status == "cancelled" {
                n += 1;
            }
        }
        anyhow::Ok(n)
    };
    let spent = stroem_server::recovery::StalledSweepBounds {
        max_jobs: 50,
        budget: std::time::Duration::ZERO,
    };

    stroem_server::recovery::cancel_orphaned_task_children(&app.state, spent).await;
    assert_eq!(cancelled(app.pool.clone(), kids.clone()).await?, 1);
    stroem_server::recovery::cancel_orphaned_task_children(&app.state, spent).await;
    assert_eq!(cancelled(app.pool.clone(), kids.clone()).await?, 2);
    Ok(())
}

/// A retry that committed just before a cancel leaves a `ready` row under a
/// cancelled job until the cancel retires it (`JobRepo::cancel`, then
/// `cancel_pending_steps`, two calls). A worker that claims the row in that
/// window — or after a server stop between the two calls — does not run it:
/// the claim cancels the step and its siblings and runs terminal handling.
#[tokio::test]
async fn claim_of_a_cancelled_jobs_retry_does_not_run_it() -> Result<()> {
    let app = app().await?;
    let job_id = execute(&app, "retrying-child").await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let claimed = claim_once(&app.router, &worker).await;
    assert_eq!(claimed["job_id"], json!(job_id.to_string()), "{claimed}");
    let (st, body) = worker_req(
        &app.router,
        "POST",
        &format!("/worker/jobs/{job_id}/steps/work/complete"),
        Some(json!({"exit_code": 1, "error": "boom"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let work = step(&app.pool, job_id, "work").await?;
    assert_eq!((work.status.as_str(), work.retry_attempt), ("ready", 1));
    sqlx::query("UPDATE job_step SET retry_at = NULL WHERE job_id = $1")
        .bind(job_id)
        .execute(&app.pool)
        .await?;

    // Only the first of the cancel's two writes.
    assert!(JobRepo::cancel(&app.pool, job_id).await?);
    let claimed = claim_once(&app.router, &worker).await;
    assert!(claimed["job_id"].is_null(), "{claimed}");

    assert_eq!(step(&app.pool, job_id, "work").await?.status, "cancelled");
    assert_eq!(job(&app.pool, job_id).await?.status, "cancelled");
    let handled: bool =
        sqlx::query_scalar("SELECT metrics_recorded_at IS NOT NULL FROM job WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(&app.pool)
            .await?;
    assert!(handled, "terminal handling ran");
    Ok(())
}

/// A `ready` row under a job whose terminal handling already ran (an agent
/// step a late tool result put back to `ready`): its claim cancels the row,
/// and does not write to the job log, which is closed and archived.
#[tokio::test]
async fn late_claim_after_terminal_handling_leaves_the_log_alone() -> Result<()> {
    let app = app().await?;
    let job_id = execute(&app, "retrying-child").await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let claimed = claim_once(&app.router, &worker).await;
    assert_eq!(claimed["job_id"], json!(job_id.to_string()), "{claimed}");
    app.state.settlement().cancel(job_id).await?;
    let (st, body) = worker_req(
        &app.router,
        "POST",
        &format!("/worker/jobs/{job_id}/steps/work/complete"),
        Some(json!({"exit_code": -1, "error": "Process killed (job cancelled)"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let handled: bool =
        sqlx::query_scalar("SELECT metrics_recorded_at IS NOT NULL FROM job WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(&app.pool)
            .await?;
    assert!(handled, "terminal handling ran");

    sqlx::query(
        "UPDATE job_step SET status = 'ready', worker_id = NULL, started_at = NULL, \
         completed_at = NULL, retry_at = NULL WHERE job_id = $1 AND step_name = 'work'",
    )
    .bind(job_id)
    .execute(&app.pool)
    .await?;
    let claimed = claim_once(&app.router, &worker).await;
    assert!(claimed["job_id"].is_null(), "{claimed}");
    assert_eq!(step(&app.pool, job_id, "work").await?.status, "cancelled");
    let log = job_log_text(&app.pool, &app.state, job_id).await;
    assert!(!log.contains("[claim]"), "{log}");
    Ok(())
}

// ── Task step retry (spec 2026-12-09): dispatch ───────────────────────────

/// Put the step back to `ready` at `attempt`, due `due_in_secs` from now (a
/// negative value is in the past): the state `fail_or_retry_task` leaves
/// behind when it schedules a retry.
async fn schedule_retry(
    pool: &PgPool,
    job_id: Uuid,
    name: &str,
    attempt: i32,
    due_in_secs: i64,
) -> Result<()> {
    sqlx::query(
        "UPDATE job_step SET status = 'ready', started_at = NULL, retry_attempt = $3, \
         retry_at = clock_timestamp() + make_interval(secs => $4::double precision) \
         WHERE job_id = $1 AND step_name = $2",
    )
    .bind(job_id)
    .bind(name)
    .bind(attempt)
    .bind(due_in_secs as f64)
    .execute(pool)
    .await?;
    Ok(())
}

/// `advance` inside the retry loop's scope (`retry_wake`).
async fn advance_in_retry_scope(app: &App, job_id: Uuid) -> Result<()> {
    let hb = std::sync::Arc::new(stroem_server::state::Heartbeat::default());
    stroem_server::retry_wake::scope(hb, app.state.settlement().advance(job_id)).await
}

/// T20: a dispatch failure (render error) fails the step; it is not retried.
#[tokio::test]
async fn dispatch_render_failure_fails_the_step_without_retry() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "render-fail").await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(run.status, "failed", "{:?}", run.error_message);
    assert_eq!(run.retry_attempt, 0);
    assert!(children(&app.pool, parent).await?.is_empty());
    Ok(())
}

/// T21: the parent is cancelled while a retry waits: the row is
/// `cancelled`, not `failed`, and the retry loop creates no child.
#[tokio::test]
async fn parent_cancel_while_a_retry_waits_cancels_the_row() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    schedule_retry(&app.pool, parent, "run", 1, 3600).await?;
    app.state.settlement().cancel(parent).await?;
    assert_eq!(step(&app.pool, parent, "run").await?.status, "cancelled");
    // Even when due, a cancelled row gets no child.
    sqlx::query("UPDATE job_step SET retry_at = NOW() - INTERVAL '1 hour' WHERE job_id = $1")
        .bind(parent)
        .execute(&app.pool)
        .await?;
    advance_in_retry_scope(&app, parent).await?;
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    assert_eq!(step(&app.pool, parent, "run").await?.status, "cancelled");
    Ok(())
}

/// T21: a dispatcher that rendered before the parent's cancel committed
/// claims nothing: the claim locks the parent and sees it terminal, so no
/// child is created and the row is left to the cancellation.
#[tokio::test]
async fn dispatch_after_the_parent_turned_terminal_creates_no_child() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    // The cancel's job write committed; its step writes have not run yet.
    sqlx::query("UPDATE job SET status = 'cancelled' WHERE job_id = $1")
        .bind(parent)
        .execute(&app.pool)
        .await?;
    let cfg = app
        .state
        .workspaces
        .get_config("default")
        .await
        .expect("ws");
    let task = cfg.tasks.get("retry-plain").expect("task").clone();
    let hb = std::sync::Arc::new(stroem_server::state::Heartbeat::default());
    stroem_server::retry_wake::scope(
        hb,
        stroem_server::settlement::dispatch::handle_task_steps(
            &app.state.workspaces,
            &app.pool,
            &cfg,
            "default",
            parent,
            &task,
            app.state.job_defaults(),
            &stroem_server::render_context::Snapshots::default(),
        ),
    )
    .await?;
    assert_eq!(
        children(&app.pool, parent).await?.len(),
        1,
        "no second child"
    );
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(
        run.status, "ready",
        "nothing written: {:?}",
        run.error_message
    );
    Ok(())
}

/// Wait until a backend of this test's database waits on a lock, or `done`
/// is set (the work under test finished without waiting).
async fn wait_for_a_lock_waiter(pool: &PgPool, done: &std::sync::atomic::AtomicBool) -> Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if done.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE wait_event_type = 'Lock' AND datname = current_database()",
        )
        .fetch_one(pool)
        .await?;
        if waiting > 0 {
            return Ok(());
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "nothing waited on a lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// T21 (in flight): the parent's cancel commits while a dispatcher that
/// already read the row `ready` (and the job `running`) waits to claim it.
/// The claim sees the job terminal: no child, the row is left as it was.
#[tokio::test]
async fn a_cancel_that_commits_during_the_dispatch_wins_over_the_claim() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    let cfg = app
        .state
        .workspaces
        .get_config("default")
        .await
        .expect("ws");
    let task = cfg.tasks.get("retry-plain").expect("task").clone();

    // The cancel's job write, in flight: it holds the job row.
    let mut cancel = app.pool.begin().await?;
    sqlx::query("SELECT 1 FROM job WHERE job_id = $1 FOR UPDATE")
        .bind(parent)
        .execute(&mut *cancel)
        .await?;

    let done = std::sync::atomic::AtomicBool::new(false);
    let hb = Arc::new(stroem_server::state::Heartbeat::default());
    let dispatch = async {
        let r = stroem_server::retry_wake::scope(
            hb,
            stroem_server::settlement::dispatch::handle_task_steps(
                &app.state.workspaces,
                &app.pool,
                &cfg,
                "default",
                parent,
                &task,
                app.state.job_defaults(),
                &stroem_server::render_context::Snapshots::default(),
            ),
        )
        .await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        r
    };
    let commit_the_cancel = async {
        wait_for_a_lock_waiter(&app.pool, &done).await?;
        sqlx::query("UPDATE job SET status = 'cancelled' WHERE job_id = $1")
            .bind(parent)
            .execute(&mut *cancel)
            .await?;
        cancel.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (dispatched, committed) = tokio::join!(dispatch, commit_the_cancel);
    committed?;
    dispatched?;

    assert_eq!(
        children(&app.pool, parent).await?.len(),
        1,
        "no child after the cancel"
    );
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(
        (run.status.as_str(), run.retry_attempt),
        ("ready", 1),
        "nothing written: {:?}",
        run.error_message
    );
    Ok(())
}

/// Record, each time a step of a child job turns `suspended` (an approval
/// that the child's initialisation suspends), the child's parent's status
/// and whether the parent has a start time (a trigger in the test database).
async fn record_the_parent_at_each_child_suspension(pool: &PgPool) -> Result<()> {
    sqlx::raw_sql(
        r#"
        CREATE TABLE parent_seen (parent_status TEXT, parent_started BOOLEAN);
        CREATE FUNCTION record_parent_seen() RETURNS trigger AS $$
        BEGIN
          INSERT INTO parent_seen
            SELECT p.status, p.started_at IS NOT NULL
            FROM job c JOIN job p ON p.job_id = c.parent_job_id
            WHERE c.job_id = NEW.job_id;
          RETURN NEW;
        END
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER record_parent_seen AFTER UPDATE OF status ON job_step
          FOR EACH ROW
          WHEN (NEW.status = 'suspended' AND OLD.status IS DISTINCT FROM 'suspended')
          EXECUTE FUNCTION record_parent_seen();
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Task step retry spec § 4.2: the parent job is `running`, with its start,
/// when its task child's initialisation begins (after the creation commit):
/// a child that finishes during its own initialisation can settle the
/// parent only from `running`. The child here suspends three approvals in
/// its initialisation; each suspension records the parent.
async fn the_parent_runs_before_its_task_child_initialises(
    task_step_retry: bool,
    task: &str,
) -> Result<()> {
    let app = app_with(task_step_retry).await?;
    record_the_parent_at_each_child_suspension(&app.pool).await?;
    let parent = execute(&app, task).await?;
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    let seen: Vec<(String, bool)> =
        sqlx::query_as("SELECT parent_status, parent_started FROM parent_seen")
            .fetch_all(&app.pool)
            .await?;
    assert_eq!(seen, vec![("running".to_string(), true); 3]);
    Ok(())
}

#[tokio::test]
async fn the_parent_runs_before_its_task_child_initialises_switch_off() -> Result<()> {
    the_parent_runs_before_its_task_child_initialises(false, "plain-gates").await
}

#[tokio::test]
async fn the_parent_runs_before_its_task_child_initialises_switch_on() -> Result<()> {
    the_parent_runs_before_its_task_child_initialises(true, "retry-three-gates").await
}

/// Task step retry spec § 4.2: only a claim that wins starts the parent
/// job. A pending parent whose only root is a `type: task` step; its
/// dispatcher waits to claim the row while a cancel's step write holds it,
/// and the cancel commits: the claim loses, no child exists, and the parent
/// is still `pending`, without a start time.
async fn a_lost_claim_does_not_start_the_parent(task_step_retry: bool, task: &str) -> Result<()> {
    let app = app_with(task_step_retry).await?;
    let parent = execute(&app, task).await?;
    // Back to a `pending` parent whose root task row was never dispatched.
    sqlx::query("DELETE FROM job WHERE parent_job_id = $1")
        .bind(parent)
        .execute(&app.pool)
        .await?;
    sqlx::query(
        "UPDATE job_step SET status = 'ready', started_at = NULL \
         WHERE job_id = $1 AND step_name = 'run'",
    )
    .bind(parent)
    .execute(&app.pool)
    .await?;
    sqlx::query("UPDATE job SET status = 'pending', started_at = NULL WHERE job_id = $1")
        .bind(parent)
        .execute(&app.pool)
        .await?;
    let cfg = app
        .state
        .workspaces
        .get_config("default")
        .await
        .expect("ws");
    let task_def = cfg.tasks.get(task).expect("task").clone();

    // The cancel's step write, in flight: it holds the row.
    let mut cancel = app.pool.begin().await?;
    sqlx::query("SELECT 1 FROM job_step WHERE job_id = $1 AND step_name = 'run' FOR UPDATE")
        .bind(parent)
        .execute(&mut *cancel)
        .await?;

    let done = std::sync::atomic::AtomicBool::new(false);
    let dispatch = async {
        let r = stroem_server::settlement::dispatch::handle_task_steps(
            &app.state.workspaces,
            &app.pool,
            &cfg,
            "default",
            parent,
            &task_def,
            app.state.job_defaults(),
            &stroem_server::render_context::Snapshots::default(),
        )
        .await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        r
    };
    let commit_the_cancel = async {
        wait_for_a_lock_waiter(&app.pool, &done).await?;
        sqlx::query(
            "UPDATE job_step SET status = 'cancelled' WHERE job_id = $1 AND step_name = 'run'",
        )
        .bind(parent)
        .execute(&mut *cancel)
        .await?;
        cancel.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (dispatched, committed) = tokio::join!(dispatch, commit_the_cancel);
    committed?;
    dispatched?;

    assert!(
        children(&app.pool, parent).await?.is_empty(),
        "the claim lost: no child"
    );
    let p = job(&app.pool, parent).await?;
    assert_eq!(
        (p.status.as_str(), p.started_at.is_none()),
        ("pending", true),
        "a lost claim does not start the parent"
    );
    Ok(())
}

#[tokio::test]
async fn a_lost_claim_does_not_start_the_parent_switch_off() -> Result<()> {
    a_lost_claim_does_not_start_the_parent(false, "plain").await
}

#[tokio::test]
async fn a_lost_claim_does_not_start_the_parent_switch_on() -> Result<()> {
    a_lost_claim_does_not_start_the_parent(true, "retry-plain").await
}

/// T22: a child creation error before the commit fails the row from
/// `ready`: it never ran (no `started_at`), and no row is left `running`
/// without a child.
#[tokio::test]
async fn child_creation_error_fails_the_row_from_ready() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "creation-error").await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(run.status, "failed");
    assert!(run.started_at.is_none(), "the row was never claimed");
    assert!(children(&app.pool, parent).await?.is_empty());
    Ok(())
}

/// T23 (part): a retry renders the stored input template, never the
/// display copy that the claim overwrote: a literal that renders to text
/// that looks like a template gives the same input on attempt 2. Each child
/// carries the attempt it was created for.
#[tokio::test]
async fn retry_renders_the_input_template_not_the_display_copy() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "raw-literal").await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 1);
    assert_eq!(
        kids[0].input.as_ref().unwrap()["x"],
        json!("{{ not_rendered }}")
    );
    assert_eq!(kids[0].parent_step_attempt, Some(0));
    assert_eq!(
        step(&app.pool, parent, "run").await?.input.unwrap()["x"],
        json!("{{ not_rendered }}"),
        "the display copy holds the rendered value"
    );

    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    advance_in_retry_scope(&app, parent).await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2, "attempt 1 dispatched");
    assert_eq!(
        kids[1].input.as_ref().unwrap()["x"],
        json!("{{ not_rendered }}")
    );
    assert_eq!(kids[1].parent_step_attempt, Some(1));
    assert_eq!(step(&app.pool, parent, "run").await?.status, "running");
    Ok(())
}

/// Spec § 4.6: only the retry loop creates retry children. An `advance`
/// outside its scope leaves a due row at attempt 1 `ready`.
#[tokio::test]
async fn retry_row_is_dispatched_only_inside_the_retry_scope() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    app.state.settlement().advance(parent).await?;
    assert_eq!(
        children(&app.pool, parent).await?.len(),
        1,
        "outside the scope"
    );
    assert_eq!(step(&app.pool, parent, "run").await?.status, "ready");
    advance_in_retry_scope(&app, parent).await?;
    assert_eq!(
        children(&app.pool, parent).await?.len(),
        2,
        "inside the scope"
    );
    Ok(())
}

/// Spec § 4.2 due rule: a row at attempt 1 whose `retry_at` is in the
/// future is not dispatched, even inside the retry scope.
#[tokio::test]
async fn retry_row_not_yet_due_is_not_dispatched() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    schedule_retry(&app.pool, parent, "run", 1, 3600).await?;
    advance_in_retry_scope(&app, parent).await?;
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    assert_eq!(step(&app.pool, parent, "run").await?.status, "ready");
    Ok(())
}

/// Spec § 4.2: a `for_each` placeholder never gets a child, even when the
/// timeout bug before Phase A left it `ready`.
#[tokio::test]
async fn ready_for_each_placeholder_gets_no_child() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "task-loop-timeout").await?;
    sqlx::query("UPDATE job_step SET status = 'ready' WHERE job_id = $1 AND step_name = 'fan'")
        .bind(parent)
        .execute(&app.pool)
        .await?;
    app.state.settlement().advance(parent).await?;
    let of_placeholder = children(&app.pool, parent)
        .await?
        .into_iter()
        .filter(|c| c.parent_step_name.as_deref() == Some("fan"))
        .count();
    assert_eq!(of_placeholder, 0);
    Ok(())
}

// ── Task step retry (spec 2026-12-09): child results and the timeout ──────

/// One tick of the retry loop after every waiting retry row of `job_id` is
/// made due.
async fn wake_retries(app: &App, job_id: Uuid) -> Result<()> {
    wake_retries_on(&app.pool, &app.state, job_id).await
}

/// [`wake_retries`] on any replica.
async fn wake_retries_on(pool: &PgPool, state: &AppState, job_id: Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE job_step SET retry_at = NOW() - INTERVAL '1 hour' \
         WHERE job_id = $1 AND status = 'ready' AND retry_attempt > 0",
    )
    .bind(job_id)
    .execute(pool)
    .await?;
    let mut cursor = None;
    stroem_server::retry_wake::tick(state, &mut cursor).await?;
    Ok(())
}

/// Fail the child's `step` and settle the child (its result propagates).
async fn fail_child(app: &App, child: Uuid, step: &str) -> Result<()> {
    fail_child_on(&app.pool, &app.state, child, step).await
}

/// [`fail_child`] on any replica.
async fn fail_child_on(pool: &PgPool, state: &AppState, child: Uuid, step: &str) -> Result<()> {
    JobStepRepo::mark_failed(pool, child, step, "boom").await?;
    state.settlement().advance(child).await
}

/// Hook jobs whose `source_job_id` is `job_id`.
async fn hook_jobs_of(pool: &PgPool, job_id: Uuid) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM job WHERE source_type = 'hook' AND source_job_id = $1",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await?)
}

fn failed_run() -> Value {
    json!({"exit_code": 1, "error": "boom"})
}

/// T13: the child fails once, then succeeds: the step and the job complete,
/// with two children (attempts 0 and 1) and one `retry_history` entry that
/// names the first child.
#[tokio::test]
async fn child_fails_once_then_the_retry_child_succeeds() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let first = children(&app.pool, parent).await?[0].job_id;
    claim_and_report(&app, &worker, first, "work", failed_run()).await;

    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(
        (run.status.as_str(), run.retry_attempt),
        ("ready", 1),
        "{:?}",
        run.error_message
    );
    assert!(run.retry_at.is_some());

    wake_retries(&app, parent).await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(
        kids.iter()
            .map(|k| k.parent_step_attempt)
            .collect::<Vec<_>>(),
        vec![Some(0), Some(1)]
    );
    claim_and_report(
        &app,
        &worker,
        kids[1].job_id,
        "work",
        json!({"exit_code": 0}),
    )
    .await;

    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(run.status, "completed");
    assert_eq!(job(&app.pool, parent).await?.status, "completed");
    let history = run.retry_history.as_array().expect("history");
    assert_eq!(history.len(), 1, "{history:?}");
    assert_eq!(
        history[0]["error"],
        json!(format!("Child job {first} failed"))
    );
    let log = job_log_text(&app.pool, &app.state, parent).await;
    assert!(
        log.contains("[retry] Step 'run' attempt 1/3 failed"),
        "{log}"
    );
    Ok(())
}

/// The `child_jobs` of the step `name` in `GET /api/jobs/{job_id}`.
async fn api_child_jobs(app: &App, job_id: Uuid, name: &str) -> Vec<Value> {
    let (status, body) = api_req(
        &app.router,
        "GET",
        &format!("/api/jobs/{job_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["step_name"] == name)
        .expect("step in the detail")["child_jobs"]
        .as_array()
        .expect("child_jobs")
        .clone()
}

/// T30: each `child_jobs[]` entry of the job detail carries `attempt`: the
/// child's stamp, `null` for an unstamped child. It is an integer, never
/// content (`child_jobs` holds identifiers only).
#[tokio::test]
async fn job_detail_child_jobs_carry_the_attempt() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    fail_child(&app, first, "work").await?;
    wake_retries(&app, parent).await?;
    let second = children(&app.pool, parent).await?[1].job_id;

    let refs = api_child_jobs(&app, parent, "run").await;
    let attempts: Vec<(String, Value)> = refs
        .iter()
        .map(|r| (r["id"].as_str().unwrap().to_string(), r["attempt"].clone()))
        .collect();
    // Newest first (`list_children`).
    assert_eq!(
        attempts,
        vec![
            (second.to_string(), json!(1)),
            (first.to_string(), json!(0)),
        ]
    );

    // An unstamped child (a release older than task step retry): `null`.
    sqlx::query("UPDATE job SET parent_step_attempt = NULL WHERE job_id = $1")
        .bind(first)
        .execute(&app.pool)
        .await?;
    let refs = api_child_jobs(&app, parent, "run").await;
    let old = refs
        .iter()
        .find(|r| r["id"] == json!(first.to_string()))
        .expect("first child");
    assert!(
        old.as_object().unwrap().contains_key("attempt"),
        "the key is present: {old}"
    );
    assert_eq!(old["attempt"], Value::Null);
    Ok(())
}

/// T14 + T29: every attempt fails (`max_attempts: 2`): two children, the
/// step fails with one `retry_history` entry and the second child in
/// `error_message`; each failed child fires its own task-level `on_error`
/// (D3), the parent's fires once. With `continue_on_failure` the job
/// completes.
#[tokio::test]
async fn every_attempt_fails_and_each_child_fires_its_on_error() -> Result<()> {
    let app = app_with(true).await?;
    let worker = register_worker(&app.router, &["script"]).await;

    let parent = execute(&app, "retry-two-fails").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    claim_and_report(&app, &worker, first, "boom", failed_run()).await;
    wake_retries(&app, parent).await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    let second = kids[1].job_id;
    claim_and_report(&app, &worker, second, "boom", failed_run()).await;

    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("failed", 1));
    assert_eq!(run.retry_history.as_array().map(Vec::len), Some(1));
    assert_eq!(
        run.error_message.as_deref(),
        Some(format!("Child job {second} failed").as_str())
    );
    assert_eq!(job(&app.pool, parent).await?.status, "failed");
    assert_eq!(children(&app.pool, parent).await?.len(), 2);
    assert_eq!(hook_jobs_of(&app.pool, first).await?, 1, "child 0 on_error");
    assert_eq!(
        hook_jobs_of(&app.pool, second).await?,
        1,
        "child 1 on_error"
    );
    assert_eq!(hook_jobs_of(&app.pool, parent).await?, 1, "parent on_error");

    let parent = execute(&app, "retry-two-fails-continue").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    claim_and_report(&app, &worker, first, "boom", failed_run()).await;
    wake_retries(&app, parent).await?;
    let second = children(&app.pool, parent).await?[1].job_id;
    claim_and_report(&app, &worker, second, "boom", failed_run()).await;
    assert_eq!(step(&app.pool, parent, "run").await?.status, "failed");
    assert_eq!(job(&app.pool, parent).await?.status, "completed");
    Ok(())
}

/// T15: action-level `retry:` on a `type: task` action retries; an
/// out-of-range `max_attempts: 50` is clamped to 10 executions (D9).
#[tokio::test]
async fn action_level_retry_on_a_task_action_retries() -> Result<()> {
    let app = app_with(true).await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let parent = execute(&app, "action-retry").await?;
    assert_eq!(step(&app.pool, parent, "run").await?.max_retries, Some(2));
    let first = children(&app.pool, parent).await?[0].job_id;
    claim_and_report(&app, &worker, first, "work", failed_run()).await;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("ready", 1));

    let parent = execute(&app, "action-retry-fifty").await?;
    assert_eq!(step(&app.pool, parent, "run").await?.max_retries, Some(9));
    Ok(())
}

/// T16: a step timeout while the current child is live retries the step
/// with a new child; Phase 2.1 cancels the earlier child, also while the
/// next attempt's step is `running`, and that cancel leaves it `running`.
#[tokio::test]
async fn timeout_retries_with_a_new_child() -> Result<()> {
    let app = app_with(true).await?;

    // Through the sweep: Phase 2 schedules the retry, Phase 2.1 cancels the
    // earlier child (its step is `ready`).
    let parent = execute(&app, "step-retry-timeout").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    backdate_start(&app.pool, parent, "run").await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(
        (run.status.as_str(), run.retry_attempt),
        ("ready", 1),
        "{:?}",
        run.error_message
    );
    assert_eq!(job(&app.pool, first).await?.status, "cancelled");
    assert_eq!(step(&app.pool, parent, "run").await?.status, "ready");
    // The timeout line is neutral: the step is retried, not failed.
    let log = job_log_text(&app.pool, &app.state, parent).await;
    assert!(
        log.contains("[recovery] Step 'run' timed out") && log.contains("[retry]"),
        "{log}"
    );
    assert!(!log.contains("marking as failed"), "{log}");
    wake_retries(&app, parent).await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    assert_eq!(kids[1].parent_step_attempt, Some(1));
    assert_eq!(step(&app.pool, parent, "run").await?.status, "running");

    // The earlier child is still live when the next attempt runs: Phase 2.1
    // cancels it although the step is `running`, and the step stays
    // `running` at attempt 1.
    let parent = execute(&app, "step-retry-timeout").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    let outcome = app
        .state
        .settlement()
        .task_step_failed(
            parent,
            "run",
            "Step timed out",
            stroem_db::TaskFailure {
                attempt: 0,
                cause: stroem_db::TaskFailCause::Timeout,
            },
        )
        .await?;
    assert!(
        matches!(outcome, stroem_db::FailOutcome::RetryScheduled { .. }),
        "{outcome:?}"
    );
    wake_retries(&app, parent).await?;
    assert_eq!(job(&app.pool, first).await?.status, "pending");
    stroem_server::recovery::sweep_once(&app.state).await?;
    assert_eq!(job(&app.pool, first).await?.status, "cancelled");
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("running", 1));
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids[1].status, "pending", "the current child runs on");
    Ok(())
}

/// T17: a stale child that completes after the next attempt started does
/// not settle the step; the current child's result does.
#[tokio::test]
async fn stale_child_result_does_not_settle_the_next_attempt() -> Result<()> {
    let app = app_with(true).await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let parent = execute(&app, "step-retry-timeout").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    let claimed = claim_once(&app.router, &worker).await;
    assert_eq!(claimed["job_id"], json!(first.to_string()), "{claimed}");

    backdate_start(&app.pool, parent, "run").await?;
    let outcome = app
        .state
        .settlement()
        .task_step_failed(
            parent,
            "run",
            "Step timed out",
            stroem_db::TaskFailure {
                attempt: 0,
                cause: stroem_db::TaskFailCause::Timeout,
            },
        )
        .await?;
    assert!(
        matches!(outcome, stroem_db::FailOutcome::RetryScheduled { .. }),
        "{outcome:?}"
    );
    wake_retries(&app, parent).await?;
    let second = children(&app.pool, parent).await?[1].job_id;

    let (st, body) = worker_req(
        &app.router,
        "POST",
        &format!("/worker/jobs/{first}/steps/work/complete"),
        Some(json!({"exit_code": 0, "output": {"stale": true}})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(job(&app.pool, first).await?.status, "completed");
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(
        (run.status.as_str(), run.retry_attempt, run.output.is_none()),
        ("running", 1, true),
        "the stale child settles nothing"
    );

    claim_and_report(&app, &worker, second, "work", json!({"exit_code": 0})).await;
    assert_eq!(step(&app.pool, parent, "run").await?.status, "completed");
    assert_eq!(job(&app.pool, parent).await?.status, "completed");
    Ok(())
}

/// T19: the user cancels the current child and its worker holds the
/// acknowledgement past the step timeout: the timeout fails the step
/// ("Step timed out", no retry), no second child is created, and the
/// child's late propagation changes nothing.
#[tokio::test]
async fn timeout_over_a_cancelled_child_fails_without_retry() -> Result<()> {
    let app = app_with(true).await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let parent = execute(&app, "step-retry-timeout").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    let claimed = claim_once(&app.router, &worker).await;
    assert_eq!(claimed["job_id"], json!(first.to_string()), "{claimed}");
    let (st, body) = crate::common::pinned::api_req(
        &app.router,
        "POST",
        &format!("/api/jobs/{first}/cancel"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(job(&app.pool, first).await?.status, "cancelled");
    assert_eq!(step(&app.pool, parent, "run").await?.status, "running");

    backdate_start(&app.pool, parent, "run").await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("failed", 0));
    assert!(
        run.error_message
            .as_deref()
            .is_some_and(|e| e.contains("timed out")),
        "{:?}",
        run.error_message
    );

    let (st, body) = worker_req(
        &app.router,
        "POST",
        &format!("/worker/jobs/{first}/steps/work/complete"),
        Some(json!({"exit_code": -1, "error": "Process killed (job cancelled)"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    wake_retries(&app, parent).await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(run.status, "failed", "the late propagation changes nothing");
    assert!(run.error_message.unwrap_or_default().contains("timed out"));
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    Ok(())
}

/// T24: a `for_each` over a task action: only the failed instance retries;
/// the other instance and the placeholder do not.
#[tokio::test]
async fn task_loop_retries_only_the_failed_instance() -> Result<()> {
    let app = app_with(true).await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let parent = execute(&app, "task-loop-retry").await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    let child_of = |name: &str| {
        kids.iter()
            .find(|c| c.parent_step_name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("child of {name}"))
            .job_id
    };
    let (fan0, fan1) = (child_of("fan[0]"), child_of("fan[1]"));
    for _ in 0..2 {
        let claimed = claim_once(&app.router, &worker).await;
        let id: Uuid = claimed["job_id"].as_str().expect("claimed").parse()?;
        let result = if id == fan0 {
            failed_run()
        } else {
            assert_eq!(id, fan1);
            json!({"exit_code": 0})
        };
        let (st, body) = worker_req(
            &app.router,
            "POST",
            &format!("/worker/jobs/{id}/steps/work/complete"),
            Some(result),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
    }
    let row0 = step(&app.pool, parent, "fan[0]").await?;
    assert_eq!((row0.status.as_str(), row0.retry_attempt), ("ready", 1));
    let row1 = step(&app.pool, parent, "fan[1]").await?;
    assert_eq!((row1.status.as_str(), row1.retry_attempt), ("completed", 0));

    wake_retries(&app, parent).await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 3);
    let retry = kids
        .iter()
        .find(|c| c.parent_step_name.as_deref() == Some("fan[0]") && c.job_id != fan0)
        .expect("retry child of fan[0]");
    assert_eq!(retry.parent_step_attempt, Some(1));
    claim_and_report(&app, &worker, retry.job_id, "work", json!({"exit_code": 0})).await;

    assert_eq!(step(&app.pool, parent, "fan[0]").await?.status, "completed");
    let fan = step(&app.pool, parent, "fan").await?;
    assert_eq!((fan.status.as_str(), fan.retry_attempt), ("completed", 0));
    assert_eq!(job(&app.pool, parent).await?.status, "completed");
    Ok(())
}

/// T27 (a): a row without a template (created with the switch off) never
/// retries, on a child failure or a timeout, even with the switch on and a
/// budget on the row.
#[tokio::test]
async fn row_without_template_never_retries() -> Result<()> {
    let app = app_with(true).await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let drop_template = |pool: PgPool, job_id: Uuid| async move {
        sqlx::query(
            "UPDATE job_step SET input_template = NULL, max_retries = 2 \
             WHERE job_id = $1 AND step_name = 'run'",
        )
        .bind(job_id)
        .execute(&pool)
        .await?;
        anyhow::Ok(())
    };

    let parent = execute(&app, "parent-step-retry").await?;
    drop_template(app.pool.clone(), parent).await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    claim_and_report(&app, &worker, first, "boom", failed_run()).await;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("failed", 0));

    let parent = execute(&app, "step-retry-timeout").await?;
    drop_template(app.pool.clone(), parent).await?;
    backdate_start(&app.pool, parent, "run").await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("failed", 0));
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    Ok(())
}

/// T27 (b): a Phase A row at attempt 0 with an unstamped child settles from
/// that child.
#[tokio::test]
async fn unstamped_child_settles_an_attempt_0_row() -> Result<()> {
    let app = app_with(true).await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let parent = execute(&app, "retry-plain").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    sqlx::query("UPDATE job SET parent_step_attempt = NULL WHERE job_id = $1")
        .bind(first)
        .execute(&app.pool)
        .await?;
    claim_and_report(&app, &worker, first, "work", json!({"exit_code": 0})).await;
    assert_eq!(step(&app.pool, parent, "run").await?.status, "completed");
    Ok(())
}

/// T27 (c): a legacy row at attempt 1 (reset by the timeout bug before
/// Phase A) with a live unstamped child 0, dispatched by this release:
/// Phase 2.1 cancels child 0, its result changes nothing, and the stamped
/// attempt-1 child settles the step.
#[tokio::test]
async fn legacy_row_dispatched_by_this_release_settles_from_its_stamped_child() -> Result<()> {
    let app = app_with(true).await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let parent = execute(&app, "retry-plain").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    sqlx::query("UPDATE job SET parent_step_attempt = NULL WHERE job_id = $1")
        .bind(first)
        .execute(&app.pool)
        .await?;
    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    sqlx::query("UPDATE job_step SET input_template = NULL WHERE job_id = $1")
        .bind(parent)
        .execute(&app.pool)
        .await?;
    advance_in_retry_scope(&app, parent).await?;
    let second = children(&app.pool, parent).await?[1].job_id;
    assert_eq!(job(&app.pool, second).await?.parent_step_attempt, Some(1));

    stroem_server::recovery::sweep_once(&app.state).await?;
    assert_eq!(job(&app.pool, first).await?.status, "cancelled");
    assert_eq!(step(&app.pool, parent, "run").await?.status, "running");
    claim_and_report(&app, &worker, second, "work", json!({"exit_code": 0})).await;
    assert_eq!(step(&app.pool, parent, "run").await?.status, "completed");
    Ok(())
}

/// T27 (d): the same legacy row with an unstamped attempt-1 child from an
/// older release: both children are cancelled (an unstamped child is
/// attempt 0), and the step fails at its own step timeout, without retry.
#[tokio::test]
async fn legacy_row_with_only_unstamped_children_fails_at_its_timeout() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "step-retry-timeout").await?;
    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    sqlx::query("UPDATE job_step SET input_template = NULL WHERE job_id = $1")
        .bind(parent)
        .execute(&app.pool)
        .await?;
    advance_in_retry_scope(&app, parent).await?;
    sqlx::query("UPDATE job SET parent_step_attempt = NULL WHERE parent_job_id = $1")
        .bind(parent)
        .execute(&app.pool)
        .await?;

    stroem_server::recovery::sweep_once(&app.state).await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    assert!(kids.iter().all(|k| k.status == "cancelled"), "{kids:?}");
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("running", 1));

    backdate_start(&app.pool, parent, "run").await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(run.status, "failed");
    assert!(run.error_message.unwrap_or_default().contains("timed out"));
    assert_eq!(children(&app.pool, parent).await?.len(), 2);
    Ok(())
}

// ── Task step retry: interactions (spec § 4.9, § 4.10) ─────────────────────

/// T18c: attempt 0 ignores `retry_at`, in the round-10 order (spec § 4.2,
/// due rule). In a task-level retry job, a cascade promotes the `type: task`
/// row to `ready` after the job's creation; then `create_retry_job`'s delay
/// update reaches it; the row is at attempt 0 with a future `retry_at`; the
/// next ordinary `advance` creates its child and the claim accepts it.
async fn promoted_task_row_ignores_the_retry_jobs_delay(task_step_retry: bool) -> Result<()> {
    let app = app_with(task_step_retry).await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let first = execute(&app, "gated-task-retry").await?;
    claim_and_report(&app, &worker, first, "first", failed_run()).await;
    let failed = job(&app.pool, first).await?;
    assert_eq!(failed.status, "failed");
    let retry_job = failed.retry_job_id.expect("a task-level retry job");
    assert_eq!(
        step(&app.pool, retry_job, "second").await?.status,
        "pending"
    );

    // An advance of the retry job: its cascade has run, its dispatch not yet.
    JobStepRepo::mark_completed(&app.pool, retry_job, "first", None).await?;
    let cfg = app
        .state
        .workspaces
        .get_config("default")
        .await
        .expect("ws");
    let task = cfg.tasks.get("gated-task-retry").expect("task").clone();
    stroem_server::cascade::execute(
        &app.pool,
        retry_job,
        &task,
        Some(&cfg),
        &stroem_server::render_context::Snapshots::default(),
    )
    .await?;
    assert_eq!(step(&app.pool, retry_job, "second").await?.status, "ready");
    // `create_retry_job`'s delay update.
    assert_eq!(
        JobStepRepo::delay_ready_steps(&app.pool, retry_job, 3600).await?,
        1
    );
    let second = step(&app.pool, retry_job, "second").await?;
    assert_eq!((second.status.as_str(), second.retry_attempt), ("ready", 0));
    let now = JobStepRepo::db_clock(&app.pool).await?;
    assert!(second.retry_at.expect("delayed") > now, "a future retry_at");

    app.state.settlement().advance(retry_job).await?;
    let second = step(&app.pool, retry_job, "second").await?;
    assert_eq!(second.status, "running", "{:?}", second.error_message);
    let kids = children(&app.pool, retry_job).await?;
    assert_eq!(kids.len(), 1, "the ordinary advance created the child");
    assert_eq!(kids[0].parent_step_attempt, Some(0));
    Ok(())
}

#[tokio::test]
async fn promoted_task_row_ignores_the_retry_jobs_delay_switch_on() -> Result<()> {
    promoted_task_row_ignores_the_retry_jobs_delay(true).await
}

#[tokio::test]
async fn promoted_task_row_ignores_the_retry_jobs_delay_switch_off() -> Result<()> {
    promoted_task_row_ignores_the_retry_jobs_delay(false).await
}

/// T23 (cross-workspace connection): the step passes a connection NAME into
/// another workspace's connection-typed input. The retry renders the stored
/// template, so attempt 2 passes the name again, and both children get the
/// owner's shared connection.
#[tokio::test]
async fn cross_workspace_connection_name_renders_the_same_on_the_retry() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "xws-conn-retry").await?;
    let run = step(&app.pool, parent, "run").await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 1, "{:?}", run.error_message);
    fail_child(&app, kids[0].job_id, "go").await?;
    let retry = step(&app.pool, parent, "run").await?;
    assert_eq!((retry.status.as_str(), retry.retry_attempt), ("ready", 1));

    wake_retries(&app, parent).await?;
    let again = step(&app.pool, parent, "run").await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2, "{:?}", again.error_message);
    assert_eq!(again.status, "running");
    for kid in &kids {
        assert_eq!(kid.workspace, "owner");
        assert_eq!(
            kid.input.as_ref().expect("input")["db"]["host"],
            json!("owner-host")
        );
    }
    assert_eq!(kids[1].input, kids[0].input);
    assert_eq!(again.input, run.input, "the same display input");
    // The display copy holds the resolved connection (the action is the
    // caller's own); only the template holds the name. A retry that rendered
    // the display copy would pass an object across the boundary.
    assert_eq!(
        again.input.as_ref().expect("input")["db"]["host"],
        json!("owner-host")
    );
    assert_eq!(
        again.input_template.as_ref().expect("template")["db"],
        json!("owner-db")
    );
    Ok(())
}

/// T23 (flow edit): the rows keep what the job was created with. An edit of
/// the live flow (the step input) and of the `type: task` action (its task)
/// after creation changes neither attempt.
#[tokio::test]
async fn flow_edit_after_creation_changes_no_attempt() -> Result<()> {
    let app = app_with(true).await?;
    let worker = register_worker(&app.router, &["script"]).await;
    let parent = execute(&app, "after-work").await?;

    let action = (
        "  run-child:\n    type: task\n    task: child\n",
        "  run-child:\n    type: task\n    task: failing-child\n",
    );
    let flow = (
        "      second:\n        action: run-child\n        depends_on: [first]\n        retry:\n",
        "      second:\n        action: run-child\n        depends_on: [first]\n        input:\n          x: edited\n        retry:\n",
    );
    let mut edited = WORKSPACE.to_string();
    for (from, to) in [action, flow] {
        assert_eq!(edited.matches(from).count(), 1, "{from}");
        edited = edited.replacen(from, to, 1);
    }
    app.state
        .workspaces
        .replace_config_for_test("default", serde_yaml::from_str(&edited)?)
        .await;

    claim_and_report(&app, &worker, parent, "first", json!({"exit_code": 0})).await;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 1);
    fail_child(&app, kids[0].job_id, "work").await?;
    wake_retries(&app, parent).await?;

    let second = step(&app.pool, parent, "second").await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2, "{:?}", second.error_message);
    for kid in &kids {
        assert_eq!(kid.task_name, "child");
        assert!(
            kid.input.as_ref().and_then(|i| i.get("x")).is_none(),
            "{:?}",
            kid.input
        );
    }
    assert!(second
        .input_template
        .as_ref()
        .and_then(|t| t.get("x"))
        .is_none());
    Ok(())
}

/// T26: a `type: file` input reaches the retry child.
#[tokio::test]
async fn file_input_reaches_the_retry_child() -> Result<()> {
    let app = app_with(true).await?;
    let body: futures_core::stream::BoxStream<'static, anyhow::Result<bytes::Bytes>> = Box::pin(
        futures_util::stream::iter(vec![Ok(bytes::Bytes::from_static(b"a,b\n"))]),
    );
    let file_id = stroem_server::input_files::upload::store_upload(
        &app.state,
        stroem_server::input_files::upload::UploadTarget {
            workspace: "default",
            task_name: "file-retry",
            original_name: "data.csv",
            content_type: "text/csv",
            user_id: None,
            origin: "api",
        },
        body,
        None,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?
    .file_id;
    let (st, resp) = execute_task(
        &app.router,
        "default",
        "file-retry",
        json!({ "data_file": file_id }),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    let parent: Uuid = resp["job_id"].as_str().expect("job_id").parse()?;
    let attached = |job_id: Uuid| {
        let pool = app.pool.clone();
        async move {
            stroem_db::JobInputFileRepo::get_for_field(&pool, job_id, "data_file")
                .await
                .unwrap()
                .map(|r| r.file_id)
        }
    };

    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 1);
    assert_eq!(
        attached(kids[0].job_id).await.as_deref(),
        Some(file_id.as_str())
    );
    fail_child(&app, kids[0].job_id, "work").await?;
    wake_retries(&app, parent).await?;
    let run = step(&app.pool, parent, "run").await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2, "{:?}", run.error_message);
    assert_eq!(
        attached(kids[1].job_id).await.as_deref(),
        Some(file_id.as_str())
    );
    Ok(())
}

/// T28 (switch off): a new task row gets no budget and no template, and a
/// child failure fails it (Phase A).
#[tokio::test]
async fn switch_off_writes_no_budget_or_template() -> Result<()> {
    let app = app_with(false).await?;
    let parent = execute(&app, "retry-plain").await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(run.max_retries, None);
    assert_eq!(run.input_template, None);
    let child = children(&app.pool, parent).await?[0].job_id;
    fail_child(&app, child, "work").await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("failed", 0));
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    Ok(())
}

/// T28 (placeholder): a `for_each` placeholder created with the switch on
/// decides for its instances. A replica with the switch off expands it, and
/// its instance still retries.
#[tokio::test]
async fn loop_created_with_the_switch_on_retries_after_it_went_off() -> Result<()> {
    let db = stroem_test_support::test_db().await;
    let on = app_on(db.pool.clone(), db.url.clone(), true).await?;
    let off = app_on(db.pool.clone(), db.url, false).await?;
    let parent = execute(&on, "gated-loop").await?;
    assert!(step(&on.pool, parent, "fan")
        .await?
        .input_template
        .is_some());

    let worker = register_worker(&off.router, &["script"]).await;
    claim_and_report(&off, &worker, parent, "first", json!({"exit_code": 0})).await;
    let inst = step(&off.pool, parent, "fan[0]").await?;
    assert_eq!(inst.status, "running", "{:?}", inst.error_message);
    assert_eq!(inst.max_retries, Some(2));
    assert!(inst.input_template.is_some());
    let child = children(&off.pool, parent).await?[0].job_id;
    fail_child(&off, child, "work").await?;
    let inst = step(&off.pool, parent, "fan[0]").await?;
    assert_eq!((inst.status.as_str(), inst.retry_attempt), ("ready", 1));

    wake_retries(&off, parent).await?;
    let kids = children(&off.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    assert_eq!(kids[1].parent_step_attempt, Some(1));
    assert_eq!(kids[1].parent_step_name.as_deref(), Some("fan[0]"));
    Ok(())
}

// ── Pinned task steps (T25) ────────────────────────────────────────────────

/// `etl` main for T25: a `type: task` action whose templated ref reads the
/// step input, a `nightly` of its own (release/2.3 has another), and the
/// retry flows.
const TR_MAIN_ACTIONS: &str = "\nactions:\n  call-nightly-at:\n    type: task\n    task: nightly\n    ref: \"{{ input.branch }}\"\n  call-main:\n    type: task\n    task: nightly\n";

/// Appended to `ETL_MAIN`'s `tasks:` section (its last key).
const TR_MAIN_TASKS: &str = r#"
  nightly:
    flow:
      a:
        action: hello
  retry-pinned:
    flow:
      call:
        action: call-nightly
        retry:
          max_attempts: 3
          delay: 1s
  retry-deferred-later:
    flow:
      first:
        action: hello
      call:
        action: call-local
        ref: "{{ 'release/' ~ '2.3' }}"
        depends_on: [first]
        retry:
          max_attempts: 3
          delay: 1s
  retry-empty-ref:
    flow:
      call:
        action: call-nightly-at
        input:
          branch: ""
        retry:
          max_attempts: 3
          delay: 1s
  retry-main:
    flow:
      call:
        action: call-main
        retry:
          max_attempts: 3
          delay: 1h
  pinned-and-retry:
    flow:
      a:
        action: call-nightly
      b:
        action: call-main
        retry:
          max_attempts: 3
          delay: 1h
  retry-beside-deferred:
    flow:
      run:
        action: call-main
        retry:
          max_attempts: 3
          delay: 1h
      first:
        action: hello
      d:
        action: call-local
        ref: "{{ 'release/' ~ '2.3' }}"
        depends_on: [first]
  one-deferred:
    flow:
      first:
        action: hello
      d1:
        action: call-local
        ref: "{{ 'release/' ~ '2.3' }}"
        depends_on: [first]
  three-deferred:
    flow:
      first:
        action: hello
      d1:
        action: call-local
        ref: "{{ 'release/' ~ '2.3' }}"
        depends_on: [first]
      d2:
        action: call-local
        ref: "{{ 'release/' ~ '2.3' }}"
        depends_on: [first]
      d3:
        action: call-local
        ref: "{{ 'release/' ~ '2.3' }}"
        depends_on: [first]
"#;

async fn tr_fixture(task_step_retry: bool) -> Result<PinnedFixture> {
    assert_eq!(ETL_MAIN.matches("\nactions:\n").count(), 1);
    pinned_workspace_fixture(PinnedFixtureOpts {
        etl_main: Some(format!(
            "{}{TR_MAIN_TASKS}",
            ETL_MAIN.replacen("\nactions:\n", TR_MAIN_ACTIONS, 1)
        )),
        task_step_retry,
        ..Default::default()
    })
    .await
}

async fn execute_etl(router: &axum::Router, task: &str) -> Result<Uuid> {
    let (st, body) = execute_task(router, "etl", task, json!({}), None).await;
    assert_eq!(st, StatusCode::OK, "execute {task}: {body}");
    Ok(body["job_id"].as_str().expect("job_id").parse()?)
}

/// T25 (static pin): the second child runs the same commit as the first,
/// although the branch has moved on since.
#[tokio::test]
async fn pinned_task_step_retries_at_the_same_revision() -> Result<()> {
    let fx = tr_fixture(true).await?;
    let parent = execute_etl(&fx.router, "retry-pinned").await?;
    let kids = children(&fx.pool, parent).await?;
    assert_eq!(
        kids.len(),
        1,
        "{:?}",
        step(&fx.pool, parent, "call").await?.error_message
    );
    let release = fx.commits.etl_release.as_str();
    assert_eq!(kids[0].revision.as_deref(), Some(release));

    let moved = fx.etl.commit(
        "release/2.3",
        "release/2.3",
        &[("workflow.yaml", &ETL_RELEASE.replace("echo v1", "echo v2"))],
    );
    assert_ne!(moved, release);
    fail_child_on(&fx.pool, &fx.state, kids[0].job_id, "a").await?;
    let call = step(&fx.pool, parent, "call").await?;
    assert_eq!(
        (call.status.as_str(), call.retry_attempt),
        ("ready", 1),
        "{:?}",
        call.error_message
    );

    wake_retries_on(&fx.pool, &fx.state, parent).await?;
    let call = step(&fx.pool, parent, "call").await?;
    let kids = children(&fx.pool, parent).await?;
    assert_eq!(kids.len(), 2, "{:?}", call.error_message);
    assert_eq!(kids[1].parent_step_attempt, Some(1));
    assert_eq!(kids[1].git_ref.as_deref(), Some("release/2.3"));
    assert_eq!(kids[1].revision.as_deref(), Some(release));
    assert_eq!(call.task_revision.as_deref(), Some(release));
    Ok(())
}

/// T25 (templated ref): the switch at the row's creation decides, not the
/// switch at its resolve. A deferred row created with the switch off and
/// resolved by a replica with it on does not retry; the same row created
/// with the switch on does.
#[tokio::test]
async fn templated_ref_row_created_with_the_switch_off_does_not_retry() -> Result<()> {
    let fx = tr_fixture(false).await?;
    let on = fx.second_replica_with(true).await?;
    let worker = register_worker(&on.router, &["script"]).await;
    for (created_on, retries) in [(&fx.router, false), (&on.router, true)] {
        let job_id = execute_etl(created_on, "retry-deferred-later").await?;
        assert_eq!(
            step(&fx.pool, job_id, "call").await?.action_type,
            "deferred"
        );
        claim_and_report_on(
            &on.router,
            &worker,
            job_id,
            "first",
            json!({"exit_code": 0}),
        )
        .await;
        let call = step(&fx.pool, job_id, "call").await?;
        assert_eq!(call.status, "running", "{:?}", call.error_message);
        assert_eq!(
            call.task_revision.as_deref(),
            Some(fx.commits.etl_release.as_str())
        );
        assert_eq!(call.input_template.is_some(), retries);
        let kids = children(&fx.pool, job_id).await?;
        assert_eq!(kids.len(), 1);
        fail_child_on(&fx.pool, &on.state, kids[0].job_id, "a").await?;
        let call = step(&fx.pool, job_id, "call").await?;
        if retries {
            assert_eq!(call.max_retries, Some(2));
            assert_eq!((call.status.as_str(), call.retry_attempt), ("ready", 1));
        } else {
            assert_eq!(call.max_retries, None);
            assert_eq!((call.status.as_str(), call.retry_attempt), ("failed", 0));
        }
    }
    Ok(())
}

/// T25 (empty ref): a templated task ref that rendered empty on attempt 0
/// resolved to "no ref". The retry does not render it again, although it
/// would now render a branch: the second child stays unpinned.
#[tokio::test]
async fn empty_templated_task_ref_stays_unpinned_on_the_retry() -> Result<()> {
    let fx = tr_fixture(true).await?;
    let parent = execute_etl(&fx.router, "retry-empty-ref").await?;
    let call = step(&fx.pool, parent, "call").await?;
    assert_eq!(call.status, "running", "{:?}", call.error_message);
    assert!(call.task_ref.is_none() && call.task_revision.is_none());
    let kids = children(&fx.pool, parent).await?;
    assert_eq!(kids.len(), 1);
    assert_eq!(kids[0].git_ref, None);

    sqlx::query(
        "UPDATE job_step SET input = $3, input_template = $3 \
         WHERE job_id = $1 AND step_name = $2",
    )
    .bind(parent)
    .bind("call")
    .bind(json!({"branch": "release/2.3"}))
    .execute(&fx.pool)
    .await?;
    fail_child_on(&fx.pool, &fx.state, kids[0].job_id, "a").await?;
    let call = step(&fx.pool, parent, "call").await?;
    assert_eq!((call.status.as_str(), call.retry_attempt), ("ready", 1));

    wake_retries_on(&fx.pool, &fx.state, parent).await?;
    let call = step(&fx.pool, parent, "call").await?;
    let kids = children(&fx.pool, parent).await?;
    assert_eq!(kids.len(), 2, "{:?}", call.error_message);
    assert_eq!(kids[1].parent_step_attempt, Some(1));
    assert_eq!(kids[1].git_ref, None, "unpinned");
    assert_eq!(kids[1].revision, kids[0].revision);
    assert!(call.task_ref.is_none() && call.task_revision.is_none());
    Ok(())
}

// ── Task step retry (spec 2026-12-09 § 4.6): the retry loop ──────────────

/// Make every waiting retry row of `job_id` due.
async fn make_due(pool: &PgPool, job_id: Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE job_step SET retry_at = NOW() - INTERVAL '1 hour' \
         WHERE job_id = $1 AND status = 'ready' AND retry_attempt > 0",
    )
    .bind(job_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// A worker step of `job_id` completes, and the job is advanced (an event
/// outside the retry loop).
async fn complete_step(app: &App, job_id: Uuid, name: &str) -> Result<()> {
    JobStepRepo::mark_completed(&app.pool, job_id, name, Some(json!({}))).await?;
    app.state.settlement().step_settled(job_id, name).await
}

/// One tick of the retry loop from a fresh cursor.
async fn tick_once(state: &AppState) -> Result<usize> {
    let mut cursor = None;
    stroem_server::retry_wake::tick(state, &mut cursor).await
}

/// Run `f` inside the retry-wake scope; the number of beats it gave.
async fn beats_of<F: std::future::Future<Output = Result<()>>>(f: F) -> Result<u64> {
    let hb = Arc::new(stroem_server::state::Heartbeat::default());
    stroem_server::retry_wake::scope(Arc::clone(&hb), f).await?;
    Ok(hb.beats())
}

/// A differential beat bound (spec § 4.6): the flow with `k` more items of
/// one beat site gives at least `per_item` more beats per item, where
/// `per_item` counts every beat site that runs once per item of that flow
/// (listed at each call). So removing any one of those sites, the one under
/// test included, fails the bound, and a site that beats a constant number
/// of times (a pass, a promotion statement) cannot satisfy it.
#[track_caller]
fn assert_beats_per_item(fewer: u64, more: u64, k: u64, per_item: u64) {
    assert!(
        more >= fewer + k * per_item,
        "fewer items: {fewer} beats, {k} more items: {more} beats; expected at least \
         {per_item} more per item"
    );
}

/// The beats of the `advance` that creates the retry child of `task`'s
/// `run` row (scheduled due at attempt 1).
async fn retry_child_beats(app: &App, task: &str) -> Result<(Uuid, u64)> {
    let parent = execute(app, task).await?;
    assert_eq!(children(&app.pool, parent).await?.len(), 1, "{task}");
    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    let beats = beats_of(app.state.settlement().advance(parent)).await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2, "{task}: the retry child");
    Ok((kids[1].job_id, beats))
}

/// The beats of the `advance` of a fresh `task` job after its `first` step
/// completed.
async fn beats_after_first(app: &App, task: &str) -> Result<(Uuid, u64)> {
    let job_id = execute(app, task).await?;
    JobStepRepo::mark_completed(&app.pool, job_id, "first", Some(json!({}))).await?;
    let beats = beats_of(app.state.settlement().advance(job_id)).await?;
    Ok((job_id, beats))
}

/// Replace the input template of `job_id`'s `step` (task rows only) with
/// one that fails to render.
async fn break_template(pool: &PgPool, job_id: Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE job_step SET input_template = '{\"x\": \"{{ input.nope.deep }}\"}'::jsonb \
         WHERE job_id = $1 AND action_type = 'task'",
    )
    .bind(job_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// T18 + T18a: a sibling that settles before `retry_at` does not dispatch
/// the waiting row, and neither does one that settles after it (only the
/// retry loop creates retry children); the loop's tick does, once due.
#[tokio::test]
async fn only_the_retry_loop_dispatches_a_retry_and_only_once_due() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-with-siblings").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    fail_child(&app, first, "work").await?;
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("ready", 1));

    assert_eq!(tick_once(&app.state).await?, 0, "not due yet");
    complete_step(&app, parent, "side1").await?;
    assert_eq!(children(&app.pool, parent).await?.len(), 1);

    make_due(&app.pool, parent).await?;
    complete_step(&app, parent, "side2").await?;
    assert_eq!(
        children(&app.pool, parent).await?.len(),
        1,
        "a sibling's event never creates a retry child"
    );
    assert_eq!(step(&app.pool, parent, "run").await?.status, "ready");

    assert_eq!(tick_once(&app.state).await?, 1);
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    assert_eq!(kids[1].parent_step_attempt, Some(1));
    assert_eq!(step(&app.pool, parent, "run").await?.status, "running");
    Ok(())
}

/// T18: one tick advances a job once, however many of its rows are due.
#[tokio::test]
async fn one_tick_advances_a_job_once_for_all_its_due_rows() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "task-loop-retry").await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    for kid in &kids {
        fail_child(&app, kid.job_id, "work").await?;
    }
    make_due(&app.pool, parent).await?;
    assert_eq!(tick_once(&app.state).await?, 1, "one job");
    assert_eq!(children(&app.pool, parent).await?.len(), 4, "two retries");
    Ok(())
}

/// T18: a wake that cannot dispatch leaves its row due, and the cursor moves
/// past it: the next job is woken in the same tick, and with a bound of one
/// job the next tick goes on after it, then wraps.
#[tokio::test]
async fn a_wake_that_cannot_dispatch_does_not_hold_the_cursor() -> Result<()> {
    let app = app_with(true).await?;
    let mut jobs = Vec::new();
    for _ in 0..2 {
        let parent = execute(&app, "retry-plain").await?;
        let first = children(&app.pool, parent).await?[0].job_id;
        fail_child(&app, first, "work").await?;
        make_due(&app.pool, parent).await?;
        jobs.push(parent);
    }
    jobs.sort();
    let (broken, good) = (jobs[0], jobs[1]);
    // The first job in cursor order cannot be advanced: its workspace is gone.
    sqlx::query("UPDATE job SET workspace = 'gone' WHERE job_id = $1")
        .bind(broken)
        .execute(&app.pool)
        .await?;

    let mut cursor = None;
    let n = stroem_server::retry_wake::tick_bounded(&app.state, &mut cursor, 1).await?;
    assert_eq!((n, cursor), (1, Some(broken)));
    assert_eq!(children(&app.pool, broken).await?.len(), 1);
    assert_eq!(step(&app.pool, broken, "run").await?.status, "ready");

    let n = stroem_server::retry_wake::tick_bounded(&app.state, &mut cursor, 1).await?;
    assert_eq!((n, cursor), (1, Some(good)));
    assert_eq!(children(&app.pool, good).await?.len(), 2, "the next job");

    let n = stroem_server::retry_wake::tick_bounded(&app.state, &mut cursor, 1).await?;
    assert_eq!((n, cursor), (0, None), "end of the list: the cursor wraps");
    let n = stroem_server::retry_wake::tick_bounded(&app.state, &mut cursor, 1).await?;
    assert_eq!((n, cursor), (1, Some(broken)), "the broken job again");
    Ok(())
}

/// T18: a wake whose `advance` errors is logged, and the tick goes on to
/// the next job.
#[tokio::test]
async fn a_wake_that_errors_does_not_stop_the_tick() -> Result<()> {
    let app = app_with(true).await?;
    let mut jobs = Vec::new();
    for _ in 0..2 {
        let parent = execute(&app, "retry-and-chain").await?;
        let first = children(&app.pool, parent).await?[0].job_id;
        fail_child(&app, first, "work").await?;
        make_due(&app.pool, parent).await?;
        jobs.push(parent);
    }
    jobs.sort();
    let (broken, good) = (jobs[0], jobs[1]);
    // The first job's cascade has a change to write (`y` is promoted)...
    JobStepRepo::mark_completed(&app.pool, broken, "x", Some(json!({}))).await?;
    // ...and from now on every write to its steps fails.
    sqlx::raw_sql(
        r#"
CREATE TABLE t18_broken (job_id uuid PRIMARY KEY);
CREATE FUNCTION t18_fail_write() RETURNS trigger AS $$
BEGIN
  IF EXISTS (SELECT 1 FROM t18_broken WHERE job_id = OLD.job_id) THEN
    RAISE EXCEPTION 't18: write failed';
  END IF;
  RETURN NEW;
END $$ LANGUAGE plpgsql;
CREATE TRIGGER t18_fail BEFORE UPDATE ON job_step
  FOR EACH ROW EXECUTE FUNCTION t18_fail_write();
"#,
    )
    .execute(&app.pool)
    .await?;
    sqlx::query("INSERT INTO t18_broken VALUES ($1)")
        .bind(broken)
        .execute(&app.pool)
        .await?;

    assert!(
        app.state.settlement().advance(broken).await.is_err(),
        "the first job's advance errors"
    );
    let mut cursor = None;
    let n = stroem_server::retry_wake::tick(&app.state, &mut cursor).await?;
    assert_eq!((n, cursor), (2, None));
    assert_eq!(children(&app.pool, broken).await?.len(), 1);
    assert_eq!(step(&app.pool, broken, "run").await?.status, "ready");
    assert_eq!(step(&app.pool, broken, "y").await?.status, "pending");
    assert_eq!(children(&app.pool, good).await?.len(), 2, "the next job");
    Ok(())
}

/// T18a: recovery's phases (here a whole sweep, with Phase 2.1 cancelling a
/// stale child whose propagation advances the parent) leave a due retry row
/// `ready`; the tick dispatches it.
#[tokio::test]
async fn recovery_never_dispatches_a_retry() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    let stale = children(&app.pool, parent).await?[0].job_id;
    // A timeout retried the step while its child 0 still runs.
    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    stroem_server::recovery::sweep_once(&app.state).await?;
    assert_eq!(job(&app.pool, stale).await?.status, "cancelled");
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    assert_eq!(step(&app.pool, parent, "run").await?.status, "ready");

    assert_eq!(tick_once(&app.state).await?, 1);
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    assert_eq!(kids[1].parent_step_attempt, Some(1));
    Ok(())
}

/// T18a: inside the scope, a due row of another job reached by propagation
/// is dispatched too (the scope is the task, not the job).
#[tokio::test]
async fn a_due_row_reached_by_propagation_inside_the_scope_is_dispatched() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "two-task-steps").await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    let a_child = kids
        .iter()
        .find(|k| k.parent_step_name.as_deref() == Some("a"))
        .expect("child of a")
        .job_id;
    schedule_retry(&app.pool, parent, "b", 1, -1).await?;

    JobStepRepo::mark_completed(&app.pool, a_child, "work", Some(json!({}))).await?;
    advance_in_retry_scope(&app, a_child).await?;
    assert_eq!(step(&app.pool, parent, "a").await?.status, "completed");
    assert_eq!(
        children(&app.pool, parent).await?.len(),
        3,
        "b's retry dispatched"
    );
    Ok(())
}

/// T18: a retry child that settles at creation (every step skipped) settles
/// the step through the tick.
#[tokio::test]
async fn a_retry_child_that_settles_at_creation_settles_the_step() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    fail_child(&app, first, "work").await?;
    let from = "\n  child:\n    flow:\n      work:\n        action: work\n";
    let to =
        "\n  child:\n    flow:\n      work:\n        action: work\n        when: \"{{ false }}\"\n";
    assert_eq!(WORKSPACE.matches(from).count(), 1);
    app.state
        .workspaces
        .replace_config_for_test(
            "default",
            serde_yaml::from_str(&WORKSPACE.replacen(from, to, 1))?,
        )
        .await;
    make_due(&app.pool, parent).await?;

    assert_eq!(tick_once(&app.state).await?, 1);
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    assert_eq!(kids[1].status, "completed");
    assert_eq!(step(&app.pool, parent, "run").await?.status, "completed");
    assert_eq!(job(&app.pool, parent).await?.status, "completed");
    Ok(())
}

/// T18: a render failure during the wake fails the step (no retry) and
/// promotes and suspends its approval successor.
#[tokio::test]
async fn a_render_failure_at_the_wake_promotes_an_approval_successor() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-then-gate").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    fail_child(&app, first, "work").await?;
    break_template(&app.pool, parent).await?;
    make_due(&app.pool, parent).await?;

    assert_eq!(tick_once(&app.state).await?, 1);
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("failed", 1));
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    let gate = step(&app.pool, parent, "gate").await?;
    assert_eq!(gate.status, "suspended", "{:?}", gate.skip_reason);
    Ok(())
}

/// T18: the render failure as the last step of a nested job settles that
/// job and propagates to its parent.
#[tokio::test]
async fn a_render_failure_at_the_wake_settles_a_nested_job_and_propagates() -> Result<()> {
    let app = app_with(true).await?;
    let top = execute(&app, "nest-retry-plain").await?;
    let mid = children(&app.pool, top).await?[0].job_id;
    let leaf = children(&app.pool, mid).await?[0].job_id;
    fail_child(&app, leaf, "work").await?;
    assert_eq!(step(&app.pool, mid, "run").await?.status, "ready");
    break_template(&app.pool, mid).await?;
    make_due(&app.pool, mid).await?;

    assert_eq!(tick_once(&app.state).await?, 1);
    assert_eq!(job(&app.pool, mid).await?.status, "failed");
    assert_eq!(step(&app.pool, top, "outer").await?.status, "failed");
    assert_eq!(job(&app.pool, top).await?.status, "failed");
    Ok(())
}

/// T21: a tick after the parent's cancel creates no child.
#[tokio::test]
async fn a_tick_after_the_parents_cancel_creates_no_child() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    fail_child(&app, first, "work").await?;
    app.state.settlement().cancel(parent).await?;
    make_due(&app.pool, parent).await?;
    assert_eq!(tick_once(&app.state).await?, 0);
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    assert_eq!(step(&app.pool, parent, "run").await?.status, "cancelled");
    Ok(())
}

/// T18b: a retry child whose initialisation creates grandchildren beats
/// once per grandchild created (1 vs 3 grandchildren).
#[tokio::test]
async fn beats_per_grandchild_created_in_a_retry_childs_initialisation() -> Result<()> {
    let app = app_with(true).await?;
    let (_, one) = retry_child_beats(&app, "retry-fan1").await?;
    let (kid, three) = retry_child_beats(&app, "retry-fan").await?;
    assert_eq!(children(&app.pool, kid).await?.len(), 3);
    // Per grandchild (9): its row dispatched (`dispatch.rs` task row), its
    // flow step prepared and inserted (`job_creator.rs` flow step, insert
    // statement), its depth level read (`compute_depth`), and its own
    // initialisation's dispatch round, deferred pass, task pass and cascade
    // (`cascade::run`: one fixpoint pass and one promote pass).
    assert_beats_per_item(one, three, 2, 9);
    Ok(())
}

/// T18b: a batch whose rows all fail to render beats once per row (2 vs 3
/// rows).
#[tokio::test]
async fn beats_per_row_of_a_batch_that_fails_to_render() -> Result<()> {
    let app = app_with(true).await?;
    let mut beats = Vec::new();
    for (task, rows) in [("task-loop-retry", 2), ("task-loop-retry3", 3)] {
        let parent = execute(&app, task).await?;
        for kid in children(&app.pool, parent).await? {
            fail_child(&app, kid.job_id, "work").await?;
        }
        break_template(&app.pool, parent).await?;
        make_due(&app.pool, parent).await?;
        beats.push(beats_of(app.state.settlement().advance(parent)).await?);
        assert_eq!(
            children(&app.pool, parent).await?.len(),
            rows,
            "{task}: no retry child"
        );
    }
    // Per row (4): its dispatch (`dispatch.rs` task row), its input render
    // (the render progress hook), and the cascade that its failure runs
    // (`cascade::run`: one fixpoint pass and one promote pass). Every site
    // is counted, so removing the task-row beat fails the bound.
    assert_beats_per_item(beats[0], beats[1], 1, 4);
    Ok(())
}

/// T18b: the job creator beats once per flow step it prepares (a retry
/// child of 1 vs 3 flow steps).
#[tokio::test]
async fn beats_per_flow_step_prepared_by_the_creator() -> Result<()> {
    let app = app_with(true).await?;
    let (_, one) = retry_child_beats(&app, "retry-plain").await?;
    let (_, three) = retry_child_beats(&app, "retry-three-steps").await?;
    // Per flow step (1): its preparation (`job_creator.rs` flow step).
    assert_beats_per_item(one, three, 2, 1);
    Ok(())
}

/// Upload one file for `task` (the caller's own upload).
async fn upload_for(app: &App, task: &str, name: &str) -> Result<String> {
    let body: futures_core::stream::BoxStream<'static, anyhow::Result<bytes::Bytes>> = Box::pin(
        futures_util::stream::iter(vec![Ok(bytes::Bytes::from_static(b"a,b\n"))]),
    );
    Ok(stroem_server::input_files::upload::store_upload(
        &app.state,
        stroem_server::input_files::upload::UploadTarget {
            workspace: "default",
            task_name: task,
            original_name: name,
            content_type: "text/csv",
            user_id: None,
            origin: "api",
        },
        body,
        None,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?
    .file_id)
}

/// The beats of the `advance` that creates the retry child of `task`'s
/// `run` row; each of `fields` gets its own uploaded file, which the retry
/// child must have attached.
async fn file_retry_beats(app: &App, task: &str, fields: &[&str]) -> Result<u64> {
    let mut input = serde_json::Map::new();
    for f in fields {
        input.insert(f.to_string(), json!(upload_for(app, task, f).await?));
    }
    let (st, resp) = execute_task(&app.router, "default", task, Value::Object(input), None).await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    let parent: Uuid = resp["job_id"].as_str().expect("job_id").parse()?;
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    let beats = beats_of(app.state.settlement().advance(parent)).await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    for f in fields {
        assert!(
            stroem_db::JobInputFileRepo::get_for_field(&app.pool, kids[1].job_id, f)
                .await?
                .is_some(),
            "{f} attached to the retry child"
        );
    }
    Ok(beats)
}

/// T18b (spec § 4.6): attaching the files of a retry child beats once per
/// file field (one lock, check and insert each, in the creation
/// transaction): 1 vs 2 fields.
#[tokio::test]
async fn beats_scale_with_the_file_fields_of_a_retry_child() -> Result<()> {
    let app = app_with(true).await?;
    let one = file_retry_beats(&app, "file-retry", &["data_file"]).await?;
    let two = file_retry_beats(&app, "file2-retry", &["data_file", "extra_file"]).await?;
    // Per field (2): its attachment (`input_files/accept.rs`) and its
    // input render (the render progress hook).
    assert_beats_per_item(one, two, 1, 2);
    Ok(())
}

/// The beats of the `advance` that creates the retry child of `task`'s
/// `run` row, whose loop expands into `rows` instances.
async fn fan_retry_beats(app: &App, task: &str, rows: i64) -> Result<u64> {
    let parent = execute(app, task).await?;
    assert_eq!(children(&app.pool, parent).await?.len(), 1);
    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    let beats = beats_of(app.state.settlement().advance(parent)).await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 2);
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM job_step WHERE job_id = $1 AND loop_source IS NOT NULL",
    )
    .bind(kids[1].job_id)
    .fetch_one(&app.pool)
    .await?;
    assert_eq!(n, rows);
    Ok(beats)
}

/// T18b (spec § 4.6): a retry child's loop expansion beats once per insert
/// statement: 1 001 rows take two statements, 1 000 rows one.
#[tokio::test]
async fn beats_per_insert_chunk_of_a_retry_childs_loop() -> Result<()> {
    let app = app_with(true).await?;
    let one_chunk = fan_retry_beats(&app, "retry-fan1000", 1000).await?;
    let two_chunks = fan_retry_beats(&app, "retry-fan1001", 1001).await?;
    // Per insert statement (1): the progress callback (`cascade.rs`
    // expansion).
    assert_beats_per_item(one_chunk, two_chunks, 1, 1);
    Ok(())
}

/// T18b (spec § 4.6): the task dispatch repeats its pass while a pass fails
/// a row, and each pass beats. A due row that fails to render takes two
/// passes (the second finds nothing); a row that is not due takes one.
#[tokio::test]
async fn beats_per_task_dispatch_pass() -> Result<()> {
    let app = app_with(true).await?;
    let cfg = app
        .state
        .workspaces
        .get_config("default")
        .await
        .expect("ws");
    let task = cfg.tasks.get("retry-plain").expect("task").clone();
    let mut beats = Vec::new();
    for due_in in [3600, -1] {
        let parent = execute(&app, "retry-plain").await?;
        schedule_retry(&app.pool, parent, "run", 1, due_in).await?;
        break_template(&app.pool, parent).await?;
        beats.push(
            beats_of(stroem_server::settlement::dispatch::handle_task_steps(
                &app.state.workspaces,
                &app.pool,
                &cfg,
                "default",
                parent,
                &task,
                app.state.job_defaults(),
                &stroem_server::render_context::Snapshots::default(),
            ))
            .await?,
        );
        let expected = if due_in > 0 { "ready" } else { "failed" };
        assert_eq!(step(&app.pool, parent, "run").await?.status, expected);
    }
    // The due row adds (5): one more pass (`dispatch.rs` pass), the row it
    // fails (`dispatch.rs` task row), the row's input render (the render
    // progress hook) and the cascade of the failure (`cascade::run`: one
    // fixpoint pass and one promote pass). Every site is counted, so
    // removing the pass beat or the task-row beat fails the bound.
    assert_beats_per_item(beats[0], beats[1], 1, 5);
    Ok(())
}

/// T18b: a retry child whose initialisation suspends approvals beats once
/// per approval (1 vs 3 approvals).
#[tokio::test]
async fn beats_per_approval_suspended_in_a_retry_childs_initialisation() -> Result<()> {
    let app = app_with(true).await?;
    let (_, one) = retry_child_beats(&app, "retry-one-gate").await?;
    let (kid, three) = retry_child_beats(&app, "retry-three-gates").await?;
    for g in ["g1", "g2", "g3"] {
        assert_eq!(step(&app.pool, kid, g).await?.status, "suspended");
    }
    // Per approval (3): its flow step prepared (`job_creator.rs` flow
    // step), its suspension (`dispatch.rs` approval row) and its message
    // render (the render progress hook).
    assert_beats_per_item(one, three, 2, 3);
    Ok(())
}

/// T18b: an `advance` that suspends approvals beats once per approval it
/// suspends AND once per approval in the pass that logs and fires the
/// `on_suspended` hooks of the newly suspended steps (1 vs 3 approvals).
#[tokio::test]
async fn beats_per_approval_suspended_and_announced_by_an_advance() -> Result<()> {
    let app = app_with(true).await?;
    let (_, one) = beats_after_first(&app, "gate-after-work").await?;
    let (job_id, three) = beats_after_first(&app, "gates-after-work").await?;
    for g in ["g1", "g2", "g3"] {
        assert_eq!(step(&app.pool, job_id, g).await?.status, "suspended");
    }
    // Per approval (3): its suspension (`dispatch.rs` approval row), its
    // message render (the render progress hook) and its announcement
    // (`settlement/mod.rs` on_suspended pass).
    assert_beats_per_item(one, three, 2, 3);
    Ok(())
}

/// The beats of a reconcile of a fresh `task` job whose children (one per
/// step in `steps`) all finished without their terminal handling.
async fn reconcile_beats(app: &App, task: &str, steps: &[&str]) -> Result<u64> {
    let parent = execute(app, task).await?;
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), steps.len());
    for kid in &kids {
        JobStepRepo::mark_completed(&app.pool, kid.job_id, "work", Some(json!({}))).await?;
        sqlx::query("UPDATE job SET status = 'completed', completed_at = NOW() WHERE job_id = $1")
            .bind(kid.job_id)
            .execute(&app.pool)
            .await?;
    }
    let settlement = app.state.settlement();
    let beats = beats_of(async {
        settlement.reconcile(parent).await;
        Ok(())
    })
    .await?;
    for name in steps {
        assert_eq!(step(&app.pool, parent, name).await?.status, "completed");
    }
    Ok(beats)
}

/// T18b: an advance that reconciles several descendants beats once per
/// descendant (1 vs 3).
#[tokio::test]
async fn beats_per_descendant_reconciled() -> Result<()> {
    let app = app_with(true).await?;
    let one = reconcile_beats(&app, "plain", &["run"]).await?;
    let three = reconcile_beats(&app, "three-task-steps", &["a", "b", "c"]).await?;
    // Per descendant (7): the advance that its propagation runs (a dispatch
    // round, a deferred pass, a task pass, and the two passes of the
    // cascade of its parent step's result) and at least two walk steps
    // (`settlement/mod.rs` reconcile: each propagation's advance walks the
    // remaining descendants again, so 3 descendants take 3 + 2 + 1 steps).
    assert_beats_per_item(one, three, 2, 7);
    Ok(())
}

/// T18b (spec § 4.6): the cascade's plan renders each `when` once per row
/// (a `vals` filter can wait on an external process), and beats once per
/// render: 2 vs 4 conditional steps that one cascade promotes.
#[tokio::test]
async fn beats_per_when_rendered_by_the_cascade() -> Result<()> {
    let app = app_with(true).await?;
    let (_, two) = beats_after_first(&app, "when2").await?;
    let (job_id, four) = beats_after_first(&app, "when4").await?;
    for c in ["c1", "c2", "c3", "c4"] {
        assert_eq!(step(&app.pool, job_id, c).await?.status, "ready");
    }
    // Per row (2): its `when` render (`cascade.rs` promote phase, and the
    // render progress hook); the promotion is one statement for all rows.
    assert_beats_per_item(two, four, 2, 2);
    Ok(())
}

/// T18b (spec § 4.6): the cascade's plan renders each loop's `when` and
/// `for_each` once per placeholder, and beats once per render: 1 vs 3
/// conditional loops that one cascade expands.
#[tokio::test]
async fn beats_per_loop_rendered_by_the_cascade() -> Result<()> {
    let app = app_with(true).await?;
    let (_, one) = beats_after_first(&app, "loops1").await?;
    let (job_id, three) = beats_after_first(&app, "loops3").await?;
    for l in ["l1", "l2", "l3"] {
        assert_eq!(step(&app.pool, job_id, l).await?.status, "running");
    }
    // Per loop (6): its `when` render and its `for_each` render
    // (`cascade.rs` placeholder phase, and the render progress hook for
    // each), its expansion (`cascade.rs` apply, one change) and its insert
    // statement.
    assert_beats_per_item(one, three, 2, 6);
    Ok(())
}

/// The beats of `cascade::apply` of two skips of `gates-after-work`'s `g1`
/// and `g2`, with `reasons`.
async fn skip_apply_beats(
    app: &App,
    reasons: [stroem_server::cascade::SkipReason; 2],
) -> Result<u64> {
    use stroem_server::cascade::{Change, Plan};
    let job_id = execute(app, "gates-after-work").await?;
    let plan = Plan {
        changes: vec![
            Change::Skip {
                step: "g1".into(),
                reason: reasons[0],
            },
            Change::Skip {
                step: "g2".into(),
                reason: reasons[1],
            },
        ],
    };
    let mut tx = app.pool.begin().await?;
    let beats = beats_of(async {
        stroem_server::cascade::apply(&mut tx, job_id, &plan).await?;
        Ok(())
    })
    .await?;
    tx.commit().await?;
    for g in ["g1", "g2"] {
        assert_eq!(step(&app.pool, job_id, g).await?.status, "skipped");
    }
    Ok(beats)
}

/// T18b (spec § 4.6): the cascade applies a run of skips as one statement
/// per skip reason, and beats once per statement: two skips with one reason
/// vs two reasons.
#[tokio::test]
async fn beats_per_skip_statement_of_the_cascade() -> Result<()> {
    use stroem_server::cascade::SkipReason;
    let app = app_with(true).await?;
    let one = skip_apply_beats(&app, [SkipReason::Condition, SkipReason::Condition]).await?;
    let two = skip_apply_beats(&app, [SkipReason::Condition, SkipReason::Unreachable]).await?;
    // Per statement (1): the skip bucket (`cascade.rs` apply).
    assert_beats_per_item(one, two, 1, 1);
    Ok(())
}

/// T18b (spec § 4.6): the cascade relays a skip down a dependency chain one
/// step per pass of its promote phase (each pass rebuilds the template
/// context), and beats once per pass: a chain of 2 vs 5 steps behind a
/// false `when`.
#[tokio::test]
async fn beats_per_pass_of_a_cascade_skip_chain() -> Result<()> {
    let app = app_with(true).await?;
    let (_, two) = beats_after_first(&app, "skipchain2").await?;
    let (job_id, five) = beats_after_first(&app, "skipchain5").await?;
    for s in ["head", "s2", "s3", "s4", "s5"] {
        assert_eq!(step(&app.pool, job_id, s).await?.status, "skipped", "{s}");
    }
    // Per chain step (1): the promote pass that skips it (`cascade.rs`);
    // the skips are one statement per reason, the `when` one render.
    assert_beats_per_item(two, five, 3, 1);
    Ok(())
}

/// T18b (spec § 4.6): every `vals` process call of a render reports one
/// unit of progress (the stroem-common render progress hook, installed by
/// the retry-wake scope), so a render with many `| vals` values (a step's
/// input fields, templated defaults, JSON values, `when`, `for_each`, an
/// approval message) beats once per call inside the scope: 1 vs 4 calls.
/// Each call fails here (no `vals` binary, or the file is missing), so one
/// render makes one call; the hook runs after the process call either way.
#[tokio::test]
async fn beats_per_vals_call_of_a_render() -> Result<()> {
    async fn renders(n: usize) -> Result<u64> {
        beats_of(async move {
            for _ in 0..n {
                let r = stroem_common::template::render_template(
                    "{{ 'ref+file:///nonexistent-stroem-test/x.txt' | vals }}",
                    &json!({}),
                );
                assert!(r.is_err(), "the reference does not resolve");
            }
            Ok(())
        })
        .await
    }
    let one = renders(1).await?;
    let four = renders(4).await?;
    // Per render of one `vals` call (2): the render progress hook
    // (`retry_wake::beat`) after the `vals` process call and after the
    // render itself.
    assert_beats_per_item(one, four, 3, 2);
    Ok(())
}

/// T18b (spec § 4.6): every render is a unit of progress, with or without
/// `vals` (the render progress hook runs once per render): a retry whose
/// step input has 4 template fields beats once more per field than one with
/// 1 field.
#[tokio::test]
async fn beats_per_template_field_rendered_by_a_retry() -> Result<()> {
    let app = app_with(true).await?;
    let (one_kid, one) = retry_child_beats(&app, "retry-fields1").await?;
    let (four_kid, four) = retry_child_beats(&app, "retry-fields4").await?;
    let one_input = JobRepo::get(&app.pool, one_kid)
        .await?
        .expect("child")
        .input;
    let four_input = JobRepo::get(&app.pool, four_kid)
        .await?
        .expect("child")
        .input;
    assert_eq!(one_input, Some(json!({"f1": "v2"})));
    assert_eq!(
        four_input,
        Some(json!({"f1": "v2", "f2": "v2", "f3": "v2", "f4": "v2"}))
    );
    // Per field (1): its render at the retry's dispatch (the render
    // progress hook, `template::render_template_with`).
    assert_beats_per_item(one, four, 3, 1);
    Ok(())
}

/// T18b: outside the scope nothing beats.
#[tokio::test]
async fn nothing_beats_outside_the_scope() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-three-steps").await?;
    schedule_retry(&app.pool, parent, "run", 1, -1).await?;
    app.state.settlement().advance(parent).await?;
    assert_eq!(
        children(&app.pool, parent).await?.len(),
        1,
        "no retry child"
    );
    assert!(app.state.background_tasks.retry_wake_beat.age().is_none());
    Ok(())
}

/// The retry loop runs on its own task: it dispatches a due retry, holds
/// its alive flag and beats while it runs, and drops the flag on shutdown.
/// A replica that is not the leader still beats (its loop comes round) but
/// creates no child.
#[tokio::test]
async fn the_retry_loop_dispatches_on_the_leader_and_beats_on_a_standby() -> Result<()> {
    let app = app_with(true).await?;
    let parent = execute(&app, "retry-plain").await?;
    let first = children(&app.pool, parent).await?[0].job_id;
    fail_child(&app, first, "work").await?;
    make_due(&app.pool, parent).await?;
    let mut config = (*app.state.config).clone();
    config.recovery.sweep_interval_secs = 1;

    let mut standby = app.state.clone();
    standby.config = Arc::new(config.clone());
    standby.leader = stroem_server::leader::LeaderElection::never();
    standby.background_tasks = stroem_server::state::BackgroundTasks::new();
    let cancel = CancellationToken::new();
    let handle = stroem_server::retry_wake::start(standby.clone(), cancel.clone());
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert!(standby
        .background_tasks
        .retry_wake_alive
        .load(std::sync::atomic::Ordering::Relaxed));
    let age = standby
        .background_tasks
        .retry_wake_beat
        .age()
        .expect("beat");
    assert!(age < std::time::Duration::from_secs(2), "{age:?}");
    assert_eq!(children(&app.pool, parent).await?.len(), 1, "a standby");
    cancel.cancel();
    handle.await?;
    assert!(!standby
        .background_tasks
        .retry_wake_alive
        .load(std::sync::atomic::Ordering::Relaxed));

    let mut leader = app.state.clone();
    leader.config = Arc::new(config);
    leader.background_tasks = stroem_server::state::BackgroundTasks::new();
    let cancel = CancellationToken::new();
    let handle = stroem_server::retry_wake::start(leader.clone(), cancel.clone());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while children(&app.pool, parent).await?.len() < 2 {
        assert!(std::time::Instant::now() < deadline, "no retry child");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    cancel.cancel();
    handle.await?;
    Ok(())
}

/// The `legacy task step row` warnings in `captured`, one line each.
fn legacy_warnings(captured: &crate::common::capture::Captured) -> Vec<String> {
    captured
        .text()
        .lines()
        .filter(|l| l.contains("legacy task step row (retry_attempt > 0"))
        .map(str::to_string)
        .collect()
}

/// T27 (leader warning): the loop's leader tick warns about a legacy row
/// (attempt > 0, no input template), with its job and step, but not about
/// a row of this release in retry backoff.
#[tokio::test]
async fn the_leader_warns_about_legacy_rows_only() -> Result<()> {
    let app = app_with(true).await?;
    let ours = execute(&app, "retry-plain").await?;
    schedule_retry(&app.pool, ours, "run", 1, 3600).await?;
    let legacy = execute(&app, "retry-plain").await?;
    schedule_retry(&app.pool, legacy, "run", 1, 3600).await?;
    sqlx::query("UPDATE job_step SET input_template = NULL WHERE job_id = $1")
        .bind(legacy)
        .execute(&app.pool)
        .await?;

    let (captured, _guard) = capture();
    let mut ls = stroem_server::retry_wake::LoopState::default();
    let ran = stroem_server::retry_wake::leader_tick(&app.state, &mut ls).await?;
    assert_eq!(ran, Some(0), "nothing is due");
    assert!(ls.legacy_checked);
    let warnings = legacy_warnings(&captured);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains(&format!("job_id={legacy}")),
        "{warnings:?}"
    );
    assert!(warnings[0].contains("step=run"), "{warnings:?}");
    assert!(!warnings[0].contains(&ours.to_string()), "{warnings:?}");
    Ok(())
}

/// Make `job_id`'s `run` row a live legacy row: attempt 1 in retry backoff
/// (due in an hour), without an input template.
async fn make_legacy(app: &App, job_id: Uuid) -> Result<()> {
    schedule_retry(&app.pool, job_id, "run", 1, 3600).await?;
    sqlx::query("UPDATE job_step SET input_template = NULL WHERE job_id = $1")
        .bind(job_id)
        .execute(&app.pool)
        .await?;
    Ok(())
}

/// A new `retry-plain` job whose `run` row is a live legacy row.
async fn legacy_row(app: &App) -> Result<Uuid> {
    let job_id = execute(app, "retry-plain").await?;
    make_legacy(app, job_id).await?;
    Ok(job_id)
}

/// T27 (spec § 4.6): the legacy-row scan runs outside the retry scope and
/// logs one warning per row, so it beats the loop's own heartbeat once per
/// row: 1 vs 4 legacy rows.
#[tokio::test]
async fn the_legacy_scan_beats_per_row_warned() -> Result<()> {
    let app = app_with(true).await?;
    let hb = Arc::clone(&app.state.background_tasks.retry_wake_beat);
    let scan_beats = || async {
        let before = hb.beats();
        let rows = stroem_server::retry_wake::warn_legacy_rows(&app.state).await?;
        anyhow::Ok((rows.len(), hb.beats() - before))
    };
    legacy_row(&app).await?;
    let (rows, one) = scan_beats().await?;
    assert_eq!(rows, 1);
    for _ in 0..3 {
        legacy_row(&app).await?;
    }
    let (rows, four) = scan_beats().await?;
    assert_eq!(rows, 4);
    // Per row (1): its warning (`retry_wake::warn_legacy_rows`).
    assert_beats_per_item(one, four, 3, 1);
    Ok(())
}

/// T27 (leader warning): a leader tick whose legacy scan fails (the
/// database unreachable) runs no tick, so a due legacy row is not
/// dispatched before a scan has named it; the next leader tick scans, warns
/// about the row, and only then dispatches it. The retry child settles at
/// its creation, so the row is no longer live after the dispatch: a scan
/// after the tick would not name it. A scan that succeeded is not repeated
/// in the process.
#[tokio::test]
async fn a_failed_legacy_scan_runs_no_tick_and_is_tried_again() -> Result<()> {
    let app = app_with(true).await?;
    // Live at attempt 0 (its child runs) until it turns legacy after the
    // scan, below.
    let late = execute(&app, "retry-plain").await?;
    let legacy = execute(&app, "retry-plain").await?;
    schedule_retry(&app.pool, legacy, "run", 1, -1).await?;
    sqlx::query("UPDATE job_step SET input_template = NULL WHERE job_id = $1")
        .bind(legacy)
        .execute(&app.pool)
        .await?;
    // The next child skips its only step, so it completes at its creation.
    let from = "\n  child:\n    flow:\n      work:\n        action: work\n";
    let to =
        "\n  child:\n    flow:\n      work:\n        action: work\n        when: \"{{ false }}\"\n";
    assert_eq!(WORKSPACE.matches(from).count(), 1);
    app.state
        .workspaces
        .replace_config_for_test(
            "default",
            serde_yaml::from_str(&WORKSPACE.replacen(from, to, 1))?,
        )
        .await;

    let mut unreachable = app.state.clone();
    unreachable.pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy_with((*app.pool.connect_options()).clone());
    unreachable.pool.close().await;

    let (captured, _guard) = capture();
    let mut ls = stroem_server::retry_wake::LoopState::default();
    let ran = stroem_server::retry_wake::leader_tick(&unreachable, &mut ls).await;
    assert!(
        matches!(ran, Ok(None)),
        "no tick after a failed scan: {ran:?}"
    );
    assert!(!ls.legacy_checked, "a failed scan is not a check");
    assert!(legacy_warnings(&captured).is_empty());
    assert_eq!(
        children(&app.pool, legacy).await?.len(),
        1,
        "not dispatched"
    );

    let ran = stroem_server::retry_wake::leader_tick(&app.state, &mut ls).await?;
    assert_eq!(ran, Some(1), "the scan, then the tick");
    assert!(ls.legacy_checked);
    let kids = children(&app.pool, legacy).await?;
    assert_eq!(kids.len(), 2, "dispatched");
    assert_eq!(kids[1].status, "completed", "settled at its creation");
    assert_eq!(step(&app.pool, legacy, "run").await?.status, "completed");
    let warnings = legacy_warnings(&captured);
    assert_eq!(warnings.len(), 1, "named before the dispatch: {warnings:?}");
    assert!(
        warnings[0].contains(&format!("job_id={legacy}")),
        "{warnings:?}"
    );

    // A legacy row that turns up after the scan (an older replica during a
    // direct rolling upgrade) is not named: one scan per process.
    make_legacy(&app, late).await?;
    assert!(
        JobRepo::list_legacy_task_rows(&app.pool)
            .await?
            .iter()
            .any(|(j, _)| *j == late),
        "the late row is a live legacy row"
    );
    stroem_server::retry_wake::leader_tick(&app.state, &mut ls).await?;
    let warnings = legacy_warnings(&captured);
    assert_eq!(warnings.len(), 1, "once per process: {warnings:?}");
    assert!(!warnings[0].contains(&late.to_string()), "{warnings:?}");
    Ok(())
}

/// A replica that loses the leadership during a tick starts no further
/// job of that tick: the job in progress finishes, the next one is left to
/// the new leader, and the cursor stays at the last job done.
#[tokio::test]
async fn a_tick_stops_at_a_lost_leadership() -> Result<()> {
    let app = app_with(true).await?;
    let mut jobs = Vec::new();
    for _ in 0..2 {
        let parent = execute(&app, "retry-plain").await?;
        let first = children(&app.pool, parent).await?[0].job_id;
        fail_child(&app, first, "work").await?;
        make_due(&app.pool, parent).await?;
        jobs.push(parent);
    }
    jobs.sort();
    let (a, b) = (jobs[0], jobs[1]);

    // The first job's claim waits on a lock that this test holds.
    let mut holder = app.pool.begin().await?;
    sqlx::query("SELECT 1 FROM job WHERE job_id = $1 FOR UPDATE")
        .bind(a)
        .execute(&mut *holder)
        .await?;
    let done = std::sync::atomic::AtomicBool::new(false);
    let mut cursor = None;
    let tick = async {
        let r = stroem_server::retry_wake::tick(&app.state, &mut cursor).await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        r
    };
    let lose_the_leadership = async {
        wait_for_a_lock_waiter(&app.pool, &done).await?;
        app.state.leader.set_for_test(false);
        holder.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (ticked, lost) = tokio::join!(tick, lose_the_leadership);
    lost?;
    assert_eq!(ticked?, 1);
    assert_eq!(cursor, Some(a));
    assert_eq!(
        children(&app.pool, a).await?.len(),
        2,
        "the job in progress"
    );
    assert_eq!(
        children(&app.pool, b).await?.len(),
        1,
        "no new job as a follower"
    );
    Ok(())
}

/// `etl` release/2.3 with a retrying `type: task` step one level down
/// (`nest-retry-wrapper` → `retry-wrapper` → `nightly`).
fn tr_release() -> String {
    assert_eq!(ETL_RELEASE.matches("\ntasks:\n").count(), 1);
    let release = ETL_RELEASE.replacen(
        "\ntasks:\n",
        "\n  run-retry-wrapper:\n    type: task\n    task: retry-wrapper\ntasks:\n",
        1,
    );
    format!(
        "{release}  retry-wrapper:
    flow:
      call:
        action: call-local
        retry:
          max_attempts: 3
          delay: 1h
  nest-retry-wrapper:
    flow:
      outer:
        action: run-retry-wrapper
"
    )
}

async fn tr_wake_fixture() -> Result<PinnedFixture> {
    pinned_workspace_fixture(PinnedFixtureOpts {
        etl_main: Some(format!(
            "{}{TR_MAIN_TASKS}",
            ETL_MAIN.replacen("\nactions:\n", TR_MAIN_ACTIONS, 1)
        )),
        etl_release: Some(tr_release()),
        task_step_retry: true,
        ..Default::default()
    })
    .await
}

/// A pinned `nest-retry-wrapper` whose `retry-wrapper` child waits for its
/// attempt 1 (not due: `delay: 1h`). Returns `(top, mid)`.
async fn pinned_waiting_retry(fx: &PinnedFixture) -> Result<(Uuid, Uuid)> {
    let top = fx
        .create_pinned_etl_job_with("nest-retry-wrapper", fx.state.job_defaults())
        .await?;
    let mid = children(&fx.pool, top).await?[0].job_id;
    let leaf = children(&fx.pool, mid).await?[0].job_id;
    fail_child_on(&fx.pool, &fx.state, leaf, "a").await?;
    let call = step(&fx.pool, mid, "call").await?;
    assert_eq!(
        (call.status.as_str(), call.retry_attempt),
        ("ready", 1),
        "{:?}",
        call.error_message
    );
    Ok((top, mid))
}

/// T18 (through the tick): a PERMANENT error of the job's own pin during a
/// backoff settles the job `failed`, and the failure reaches its parent.
#[tokio::test]
async fn a_permanent_pin_error_during_a_backoff_settles_the_job_and_propagates() -> Result<()> {
    let fx = tr_wake_fixture().await?;
    let (top, mid) = pinned_waiting_retry(&fx).await?;
    // The job's commit is gone (force-push + gc) while its retry waits.
    sqlx::query("UPDATE job SET revision = $1 WHERE job_id = $2")
        .bind("0123456789abcdef0123456789abcdef01234567")
        .bind(mid)
        .execute(&fx.pool)
        .await?;
    make_due(&fx.pool, mid).await?;

    assert_eq!(tick_once(&fx.state).await?, 1);
    assert_eq!(job(&fx.pool, mid).await?.status, "failed");
    assert_eq!(children(&fx.pool, mid).await?.len(), 1, "no retry child");
    assert_eq!(
        step(&fx.pool, mid, "call").await?.status,
        "cancelled",
        "nothing of a failed job may still start"
    );
    assert_eq!(step(&fx.pool, top, "outer").await?.status, "failed");
    assert_eq!(job(&fx.pool, top).await?.status, "failed");
    assert_eq!(tick_once(&fx.state).await?, 0);
    Ok(())
}

/// T18 (through the tick): a TRANSIENT pin error (a cold replica while git
/// is down) leaves the row due, and the cursor moves on: the next due job
/// is woken in the same tick. Once git is back, a tick dispatches it.
#[tokio::test]
async fn a_transient_pin_error_leaves_the_row_due_and_the_tick_goes_on() -> Result<()> {
    let fx = tr_wake_fixture().await?;
    let (_top, mid) = pinned_waiting_retry(&fx).await?;
    // An unpinned job with a waiting retry AFTER `mid` in cursor order.
    let other = loop {
        let job_id = execute_etl(&fx.router, "retry-main").await?;
        if job_id > mid {
            break job_id;
        }
    };
    let leaf = children(&fx.pool, other).await?[0].job_id;
    fail_child_on(&fx.pool, &fx.state, leaf, "a").await?;
    assert_eq!(step(&fx.pool, other, "call").await?.retry_attempt, 1);
    make_due(&fx.pool, mid).await?;
    make_due(&fx.pool, other).await?;

    let cold = fx.second_replica_with(true).await?;
    fx.etl.break_remote();
    let mut cursor = None;
    let n = stroem_server::retry_wake::tick(&cold.state, &mut cursor).await?;
    assert_eq!(n, 2);
    let call = step(&fx.pool, mid, "call").await?;
    assert_eq!(
        (call.status.as_str(), call.retry_attempt),
        ("ready", 1),
        "{:?}",
        call.error_message
    );
    assert_eq!(children(&fx.pool, mid).await?.len(), 1);
    assert!(matches!(
        job(&fx.pool, mid).await?.status.as_str(),
        "pending" | "running"
    ));
    assert_eq!(children(&fx.pool, other).await?.len(), 2, "the next job");

    fx.etl.restore_remote();
    let n = stroem_server::retry_wake::tick(&cold.state, &mut cursor).await?;
    assert_eq!(n, 1);
    let kids = children(&fx.pool, mid).await?;
    assert_eq!(kids.len(), 2);
    assert_eq!(
        kids[1].revision.as_deref(),
        Some(fx.commits.etl_release.as_str())
    );
    Ok(())
}

/// T18b: an advance that resolves deferred rows beats once per deferred row
/// (1 vs 3 rows).
#[tokio::test]
async fn beats_per_deferred_row_resolved() -> Result<()> {
    let fx = tr_fixture(true).await?;
    let mut beats = Vec::new();
    for (task, rows) in [("one-deferred", 1), ("three-deferred", 3)] {
        let job_id = execute_etl(&fx.router, task).await?;
        JobRepo::mark_running_if_pending_server(&fx.pool, job_id).await?;
        JobStepRepo::mark_completed(&fx.pool, job_id, "first", Some(json!({}))).await?;
        let settlement = fx.state.settlement();
        beats.push(beats_of(settlement.step_settled(job_id, "first")).await?);
        assert_eq!(children(&fx.pool, job_id).await?.len(), rows, "{task}");
    }
    // Per row (15): its resolution (`deferred.rs` row, pin load, its `ref:`
    // render through the render progress hook, commit selection, row build,
    // memo write), its dispatch (`dispatch.rs` task row), its child's
    // creation (two flow steps, one insert statement) and the child's
    // initialisation (a dispatch round, a deferred pass, a task pass, and a
    // cascade: `cascade::run`'s fixpoint pass and promote pass).
    assert_beats_per_item(beats[0], beats[1], 2, 15);
    Ok(())
}

/// The beats of one deferred-resolution pass over `task`'s deferred rows
/// (promoted by a cascade after `first` completed), with the job's pin memo
/// seeded with `pins` (workspace, ref, commit) first, minus the beats of a
/// resolution that finds no deferred row (its per-pass beat). Every
/// deferred row resolves.
async fn deferred_pass_beats(
    fx: &PinnedFixture,
    task_name: &str,
    pins: &[(&str, &str, &str)],
) -> Result<u64> {
    let job_id = execute_etl(&fx.router, task_name).await?;
    JobRepo::mark_running_if_pending_server(&fx.pool, job_id).await?;
    JobStepRepo::mark_completed(&fx.pool, job_id, "first", Some(json!({}))).await?;
    let cfg = fx.state.workspaces.get_config("etl").await.expect("etl");
    let task = cfg.tasks.get(task_name).expect("task").clone();
    let snapshots = stroem_server::render_context::Snapshots::default();
    stroem_server::cascade::execute(&fx.pool, job_id, &task, Some(&cfg), &snapshots).await?;
    for (ws, git_ref, commit) in pins {
        stroem_db::JobRefPinRepo::insert_first_wins(&fx.pool, job_id, ws, git_ref, commit).await?;
    }
    let deferred: Vec<String> = JobStepRepo::get_steps_for_job(&fx.pool, job_id)
        .await?
        .into_iter()
        .filter(|s| s.action_type == "deferred")
        .map(|s| s.step_name)
        .collect();
    assert!(!deferred.is_empty());
    let resolve = || {
        stroem_server::settlement::deferred::resolve_deferred_steps(
            &fx.state.workspaces,
            &fx.pool,
            &cfg,
            "etl",
            job_id,
            &task,
            fx.state.job_defaults(),
            &snapshots,
        )
    };
    let beats = beats_of(resolve()).await?;
    for name in &deferred {
        let row = step(&fx.pool, job_id, name).await?;
        assert_eq!(
            (row.status.as_str(), row.action_type.as_str()),
            ("ready", "task"),
            "{name}: {:?}",
            row.error_message
        );
    }
    // Nothing is deferred any more: the per-pass beats only.
    let idle = beats_of(resolve()).await?;
    Ok(beats - idle)
}

/// T18b: one deferred-resolution pass beats once per row for each unit of
/// its work (1 vs 3 rows with the same work).
#[tokio::test]
async fn deferred_resolution_beats_scale_with_the_rows() -> Result<()> {
    let fx = tr_fixture(true).await?;
    let release = fx.commits.etl_release.clone();
    let memo = [("etl", "release/2.3", release.as_str())];
    let one = deferred_pass_beats(&fx, "one-deferred", &memo).await?;
    let three = deferred_pass_beats(&fx, "three-deferred", &memo).await?;
    // Per row (6): the row (`deferred.rs` row), its pin load
    // (`ref_secret_set`), its `ref:` render (the render progress hook), its
    // commit selection, its row build, its memo write.
    assert_beats_per_item(one, three, 2, 6);
    Ok(())
}

/// The beats of one deferred-resolution pass of a fresh `task` job whose
/// deferred rows (promoted after `first` completed) another resolver holds
/// the leases of.
async fn held_lease_pass_beats(fx: &PinnedFixture, task_name: &str, rows: usize) -> Result<u64> {
    let job_id = execute_etl(&fx.router, task_name).await?;
    JobRepo::mark_running_if_pending_server(&fx.pool, job_id).await?;
    JobStepRepo::mark_completed(&fx.pool, job_id, "first", Some(json!({}))).await?;
    let cfg = fx.state.workspaces.get_config("etl").await.expect("etl");
    let task = cfg.tasks.get(task_name).expect("task").clone();
    let snapshots = stroem_server::render_context::Snapshots::default();
    stroem_server::cascade::execute(&fx.pool, job_id, &task, Some(&cfg), &snapshots).await?;
    let deferred: Vec<String> = JobStepRepo::get_steps_for_job(&fx.pool, job_id)
        .await?
        .into_iter()
        .filter(|s| s.action_type == "deferred" && s.status == "ready")
        .map(|s| s.step_name)
        .collect();
    assert_eq!(deferred.len(), rows);
    // Another resolver's leases, for an hour.
    let other = Uuid::new_v4();
    for name in &deferred {
        assert!(JobStepRepo::take_resolve_lease(&fx.pool, job_id, name, other, 3600.0).await?);
    }
    let resolve = || {
        stroem_server::settlement::deferred::resolve_deferred_steps(
            &fx.state.workspaces,
            &fx.pool,
            &cfg,
            "etl",
            job_id,
            &task,
            fx.state.job_defaults(),
            &snapshots,
        )
    };
    let beats = beats_of(resolve()).await?;
    for name in &deferred {
        let row = step(&fx.pool, job_id, name).await?;
        assert_eq!(
            (row.status.as_str(), row.action_type.as_str()),
            ("ready", "deferred"),
            "{name}: left to the lease holder"
        );
    }
    Ok(beats)
}

/// T18b (spec § 4.6): deferred resolution beats once per row even when a
/// row does no work of its own: another resolver holds every row's lease,
/// so each row is skipped before any pin load or memo write (1 vs 3 rows).
#[tokio::test]
async fn deferred_resolution_beats_per_row_whose_lease_is_held() -> Result<()> {
    let fx = tr_fixture(true).await?;
    let one = held_lease_pass_beats(&fx, "one-deferred", 1).await?;
    let three = held_lease_pass_beats(&fx, "three-deferred", 3).await?;
    // Per row (1): the row only (`deferred.rs` row).
    assert_beats_per_item(one, three, 2, 1);
    Ok(())
}

/// T18b: deferred resolution beats once per pin it loads (the ref secret
/// set of each row reads every commit of the job's pin memo) and once per
/// memo entry it writes back (1 vs 3 pins).
#[tokio::test]
async fn deferred_resolution_beats_scale_with_the_pins() -> Result<()> {
    let fx = tr_fixture(true).await?;
    let c = &fx.commits;
    let release = [("etl", "release/2.3", c.etl_release.as_str())];
    let three_pins = [
        ("etl", "release/2.3", c.etl_release.as_str()),
        ("etl", "main", c.etl_main.as_str()),
        ("billing", "main", c.billing_main.as_str()),
    ];
    let one = deferred_pass_beats(&fx, "one-deferred", &release).await?;
    let three = deferred_pass_beats(&fx, "one-deferred", &three_pins).await?;
    // Per pin (2): its load (`ref_secret_set`) and its memo write.
    assert_beats_per_item(one, three, 2, 2);
    Ok(())
}

/// T19 part 2 (spec § 4.2, D1): a child that a user cancels during its
/// initialisation, and whose initialisation then errors, stays `cancelled`:
/// the compensation does not fail it, and its step is not retried.
#[tokio::test]
async fn a_child_cancelled_during_initialisation_that_then_errors_stays_cancelled() -> Result<()> {
    let app = app_with(true).await?;
    // The cancel lands as the child commits (its row turns `cancelled` in
    // the creation transaction); its initialisation then errors at its first
    // approval suspension. The sequence counts the errors (it survives the
    // rollback).
    sqlx::raw_sql(
        r#"
CREATE SEQUENCE t19_errors;
CREATE FUNCTION t19_cancel_child() RETURNS trigger AS $$
BEGIN
  IF NEW.parent_job_id IS NOT NULL THEN
    UPDATE job SET status = 'cancelled', completed_at = NOW() WHERE job_id = NEW.job_id;
  END IF;
  RETURN NULL;
END $$ LANGUAGE plpgsql;
CREATE TRIGGER t19_cancel AFTER INSERT ON job
  FOR EACH ROW EXECUTE FUNCTION t19_cancel_child();
CREATE FUNCTION t19_fail_suspension() RETURNS trigger AS $$
BEGIN
  PERFORM nextval('t19_errors');
  RAISE EXCEPTION 't19: suspension failed';
END $$ LANGUAGE plpgsql;
CREATE TRIGGER t19_fail BEFORE UPDATE ON job_step
  FOR EACH ROW WHEN (NEW.status = 'suspended') EXECUTE FUNCTION t19_fail_suspension();
"#,
    )
    .execute(&app.pool)
    .await?;

    let parent = execute(&app, "retry-three-gates").await?;
    let errors: i64 = sqlx::query_scalar("SELECT last_value FROM t19_errors")
        .fetch_one(&app.pool)
        .await?;
    let called: bool = sqlx::query_scalar("SELECT is_called FROM t19_errors")
        .fetch_one(&app.pool)
        .await?;
    assert!(called && errors >= 1, "the child's initialisation errored");
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 1);
    assert_eq!(kids[0].status, "cancelled");
    for g in ["g1", "g2", "g3"] {
        assert_ne!(step(&app.pool, kids[0].job_id, g).await?.status, "failed");
    }
    let run = step(&app.pool, parent, "run").await?;
    assert_eq!(
        (
            run.status.as_str(),
            job(&app.pool, parent).await?.status.as_str()
        ),
        ("cancelled", "cancelled"),
        "the cancel reaches the step and the job: {:?}",
        run.error_message
    );
    assert_eq!(run.retry_attempt, 0);
    make_due(&app.pool, parent).await?;
    tick_once(&app.state).await?;
    assert_eq!(children(&app.pool, parent).await?.len(), 1, "no retry");
    Ok(())
}

/// The child of `job_id`'s step `name`.
async fn child_of(pool: &PgPool, job_id: Uuid, name: &str) -> Result<Uuid> {
    Ok(children(pool, job_id)
        .await?
        .into_iter()
        .find(|k| k.parent_step_name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("no child of {name}"))
        .job_id)
}

/// T18a (recovery Phase 4.5): re-advancing a stalled pinned child settles it
/// and propagates to its parent, whose due retry row stays `ready`; the
/// tick dispatches it.
#[tokio::test]
async fn phase_4_5_propagation_never_dispatches_a_retry() -> Result<()> {
    let fx = tr_fixture(true).await?;
    let parent = execute_etl(&fx.router, "pinned-and-retry").await?;
    let stalled = child_of(&fx.pool, parent, "a").await?;
    let first_b = child_of(&fx.pool, parent, "b").await?;
    fail_child_on(&fx.pool, &fx.state, first_b, "a").await?;
    assert_eq!(step(&fx.pool, parent, "b").await?.retry_attempt, 1);
    make_due(&fx.pool, parent).await?;
    // The pinned child's steps finished, but nothing advanced it.
    JobRepo::mark_running_if_pending_server(&fx.pool, stalled).await?;
    for name in ["a", "b"] {
        JobStepRepo::mark_completed(&fx.pool, stalled, name, Some(json!({}))).await?;
    }
    let listed: Vec<Uuid> = JobRepo::get_stalled_pinned_jobs(&fx.pool, None, 1000)
        .await?
        .into_iter()
        .map(|j| j.job_id)
        .collect();
    assert_eq!(listed, vec![stalled], "Phase 4.5 selects the child only");

    stroem_server::recovery::sweep_once(&fx.state).await?;
    assert_eq!(job(&fx.pool, stalled).await?.status, "completed");
    assert_eq!(step(&fx.pool, parent, "a").await?.status, "completed");
    let b = step(&fx.pool, parent, "b").await?;
    assert_eq!((b.status.as_str(), b.retry_attempt), ("ready", 1));
    assert_eq!(children(&fx.pool, parent).await?.len(), 2);

    assert_eq!(tick_once(&fx.state).await?, 1);
    assert_eq!(children(&fx.pool, parent).await?.len(), 3);
    assert_eq!(step(&fx.pool, parent, "b").await?.status, "running");
    Ok(())
}

/// T18a (recovery Phase 4.6): re-advancing a job for its stranded deferred
/// row resolves and dispatches that row, and leaves the job's due retry row
/// `ready`; the tick dispatches it.
#[tokio::test]
async fn phase_4_6_never_dispatches_a_retry() -> Result<()> {
    let fx = tr_fixture(true).await?;
    let parent = execute_etl(&fx.router, "retry-beside-deferred").await?;
    let first_run = child_of(&fx.pool, parent, "run").await?;
    fail_child_on(&fx.pool, &fx.state, first_run, "a").await?;
    assert_eq!(step(&fx.pool, parent, "run").await?.retry_attempt, 1);
    make_due(&fx.pool, parent).await?;
    // `first` finished and the cascade promoted `d`, then the advance died.
    JobStepRepo::mark_completed(&fx.pool, parent, "first", Some(json!({}))).await?;
    sqlx::query(
        "UPDATE job_step SET status = 'ready', ready_at = NOW() - INTERVAL '1 day' \
         WHERE job_id = $1 AND step_name = 'd'",
    )
    .bind(parent)
    .execute(&fx.pool)
    .await?;
    let older_than = fx.state.config.recovery.unmatched_step_timeout_secs as f64;
    let listed =
        JobRepo::get_jobs_with_stranded_deferred_steps(&fx.pool, older_than, None, 1000).await?;
    assert_eq!(listed, vec![parent], "Phase 4.6 selects the job");

    stroem_server::recovery::sweep_once(&fx.state).await?;
    let d = step(&fx.pool, parent, "d").await?;
    assert_eq!(d.status, "running", "{:?}", d.error_message);
    let run = step(&fx.pool, parent, "run").await?;
    assert_eq!((run.status.as_str(), run.retry_attempt), ("ready", 1));
    assert_eq!(children(&fx.pool, parent).await?.len(), 2, "d's child only");

    assert_eq!(tick_once(&fx.state).await?, 1);
    assert_eq!(children(&fx.pool, parent).await?.len(), 3);
    assert_eq!(step(&fx.pool, parent, "run").await?.status, "running");
    Ok(())
}
