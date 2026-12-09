//! `retry:` on a `type: task` step has no effect on any failure path
//! (`docs/internal/architecture/job-lifecycle.md` § Retry Mechanism, § Task
//! Actions): a timeout fails the step and cancels its live child, a child
//! result never overwrites a step that is no longer `running`, and the
//! task-level retry of a top-level parent still fires when a child fails.

use crate::common::pinned::{
    claim_once, execute_task, job_log_text, register_worker, worker_req, FIXTURE_WORKER_TOKEN,
};
use anyhow::Result;
use http::StatusCode;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use stroem_common::models::workflow::WorkspaceConfig;
use stroem_db::{JobRepo, JobRow, JobStepRepo, JobStepRow};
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
    let pool = test_db.pool.clone();
    let tmp = TempDir::new()?;
    let log_dir = tmp.path().join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let config = ServerConfig {
        listen: "127.0.0.1:0".to_string(),
        db: DbConfig { url: test_db.url },
        log_storage: LogStorageConfig {
            local_dir: log_dir.to_string_lossy().to_string(),
            s3: None,
            archive: None,
            read: Default::default(),
        },
        workspaces: HashMap::from([(
            "default".to_string(),
            WorkspaceSourceDef::Folder {
                triggers: true,
                display_name: None,
                description: None,
                path: tmp.path().to_string_lossy().to_string(),
            },
        )]),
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
    let mgr = WorkspaceManager::from_config("default", ws);
    let log_storage = LogStorage::new(&config.log_storage.local_dir);
    let state = AppState::new(pool.clone(), mgr, config, log_storage, HashMap::new(), None);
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
    let claimed = claim_once(&app.router, worker).await;
    assert_eq!(claimed["job_id"], json!(job_id.to_string()), "{claimed}");
    assert_eq!(claimed["step_name"], json!(name), "{claimed}");
    let (st, body) = worker_req(
        &app.router,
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
