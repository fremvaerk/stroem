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

tasks:
  child:
    flow:
      work:
        action: work
  failing-child:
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
"#;

struct App {
    state: AppState,
    router: axum::Router,
    pool: PgPool,
    _tmp: TempDir,
}

async fn app() -> Result<App> {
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
    assert!(run.max_retries.is_some(), "the retry budget is persisted");
    let kids = children(&app.pool, parent).await?;
    assert_eq!(kids.len(), 1, "one child at dispatch");
    assert_eq!(kids[0].status, "pending");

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
