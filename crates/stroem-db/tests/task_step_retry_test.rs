//! Retry on `type: task` steps (spec 2026-12-09-task-step-retry-design.md):
//! the repository layer. Test numbers (T1…) are the spec's § 6 numbers.

use anyhow::Result;
use serde_json::json;
use sqlx::PgPool;
use stroem_common::models::job::StepStatus;
use stroem_db::{FailOutcome, JobRepo, JobStepRepo, NewJobStep, TaskFailCause, TaskFailure};
use uuid::Uuid;

async fn make_job(pool: &PgPool) -> Result<Uuid> {
    JobRepo::create(
        pool,
        "default",
        "retry-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await
}

fn script_step(job_id: Uuid, name: &str, status: &str) -> NewJobStep {
    NewJobStep {
        job_id,
        step_name: name.to_string(),
        action_name: "a".to_string(),
        action_type: "script".to_string(),
        status: status.to_string(),
        required_ability: "script".to_string(),
        runner: "local".to_string(),
        ..Default::default()
    }
}

async fn count_steps(pool: &PgPool, job_id: Uuid) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM job_step WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(pool)
            .await?,
    )
}

// ─── T18d: batch insert capacity ──────────────────────────────────────

/// 2 150 rows fit at 30 parameters a row (64 500) but not at 31 (66 650,
/// above the 65 535 bind limit): the insert must be split.
#[tokio::test]
async fn t18d_insert_of_2150_rows_succeeds_in_one_transaction() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job_id = make_job(&pool).await?;
    let steps: Vec<NewJobStep> = (0..2150)
        .map(|i| script_step(job_id, &format!("s{i}"), "pending"))
        .collect();

    let mut tx = pool.begin().await?;
    JobStepRepo::create_steps_tx(&mut tx, &steps).await?;
    tx.commit().await?;

    assert_eq!(count_steps(&pool, job_id).await?, 2150);
    Ok(())
}

/// A failure in a later statement rolls the whole insert back, and with it
/// the placeholder transition of the same transaction (cascade's expansion).
#[tokio::test]
async fn t18d_failure_in_a_later_chunk_writes_nothing() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job_id = make_job(&pool).await?;
    let mut placeholder = script_step(job_id, "loop", "pending");
    placeholder.for_each_expr = Some("{{ input.items }}".to_string());
    JobStepRepo::create_steps(&pool, &[placeholder]).await?;

    let mut steps: Vec<NewJobStep> = (0..2150)
        .map(|i| script_step(job_id, &format!("loop[{i}]"), "pending"))
        .collect();
    // A duplicate primary key in the second statement.
    steps[1500].step_name = "loop[3]".to_string();

    let mut tx = pool.begin().await?;
    let started = JobStepRepo::start_placeholder_tx(&mut *tx, job_id, "loop").await?;
    assert_eq!(started, 1);
    let err = JobStepRepo::create_steps_tx(&mut tx, &steps).await;
    assert!(err.is_err(), "duplicate step name must fail the insert");
    tx.rollback().await?;

    assert_eq!(count_steps(&pool, job_id).await?, 1, "only the placeholder");
    let status: String =
        sqlx::query_scalar("SELECT status FROM job_step WHERE job_id = $1 AND step_name = 'loop'")
            .bind(job_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(status, "pending");
    Ok(())
}

/// `create_steps` (the pool form) is one transaction too.
#[tokio::test]
async fn t18d_pool_insert_of_2150_rows_succeeds() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job_id = make_job(&pool).await?;
    let steps: Vec<NewJobStep> = (0..2150)
        .map(|i| script_step(job_id, &format!("s{i}"), "pending"))
        .collect();
    JobStepRepo::create_steps(&pool, &steps).await?;
    assert_eq!(count_steps(&pool, job_id).await?, 2150);
    Ok(())
}

/// `create_steps` (the pool form): a failure in the second statement leaves
/// no row of the first one.
#[tokio::test]
async fn t18d_pool_insert_failure_in_a_later_chunk_writes_nothing() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job_id = make_job(&pool).await?;
    let mut steps: Vec<NewJobStep> = (0..2150)
        .map(|i| script_step(job_id, &format!("s{i}"), "pending"))
        .collect();
    // A duplicate primary key in the second statement.
    steps[1500].step_name = "s3".to_string();
    let err = JobStepRepo::create_steps(&pool, &steps).await;
    assert!(err.is_err(), "duplicate step name must fail the insert");
    assert_eq!(count_steps(&pool, job_id).await?, 0);
    Ok(())
}

/// `create_steps_tx_with` calls its progress callback once per insert
/// statement (the server's retry loop beats there, spec § 4.6): 2 150 rows
/// are three statements; no rows are none.
#[tokio::test]
async fn t18d_insert_progress_is_reported_per_statement() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job_id = make_job(&pool).await?;
    let steps: Vec<NewJobStep> = (0..2150)
        .map(|i| script_step(job_id, &format!("s{i}"), "pending"))
        .collect();
    let mut tx = pool.begin().await?;
    let mut calls = 0;
    JobStepRepo::create_steps_tx_with(&mut tx, &steps, &mut || calls += 1).await?;
    tx.commit().await?;
    assert_eq!(calls, 3);
    assert_eq!(count_steps(&pool, job_id).await?, 2150);
    let mut tx = pool.begin().await?;
    let mut calls = 0;
    JobStepRepo::create_steps_tx_with(&mut tx, &[], &mut || calls += 1).await?;
    assert_eq!(calls, 0);
    Ok(())
}

// ─── helpers for `type: task` rows and their children ─────────────────

/// A `type: task` row. `eligible` writes an `input_template` (this release
/// created the row; an older release writes none); `max_retries` is the
/// budget column.
fn task_step(job_id: Uuid, name: &str, eligible: bool, max_retries: Option<i32>) -> NewJobStep {
    NewJobStep {
        job_id,
        step_name: name.to_string(),
        action_name: "child".to_string(),
        action_type: "task".to_string(),
        input: Some(json!({"x": "{{ input.x }}"})),
        input_template: eligible.then(|| json!({"x": "{{ input.x }}"})),
        status: "ready".to_string(),
        runner: "none".to_string(),
        max_retries,
        retry_backoff_secs: Some(5),
        ..Default::default()
    }
}

/// Put the row at `attempt`, `running` (as after a claim).
async fn set_running(pool: &PgPool, job_id: Uuid, step: &str, attempt: i32) -> Result<()> {
    sqlx::query(
        "UPDATE job_step SET status = 'running', started_at = NOW(), retry_attempt = $3 \
         WHERE job_id = $1 AND step_name = $2",
    )
    .bind(job_id)
    .bind(step)
    .bind(attempt)
    .execute(pool)
    .await?;
    Ok(())
}

/// A `type: task` child of `parent`'s `step`, stamped with `attempt`
/// (`None` = unstamped), in `status`.
async fn make_child(
    pool: &PgPool,
    parent: Uuid,
    step: &str,
    attempt: Option<i32>,
    status: &str,
) -> Result<Uuid> {
    let child = make_job(pool).await?;
    sqlx::query(
        "UPDATE job SET parent_job_id = $2, parent_step_name = $3, source_type = 'task', \
                        parent_step_attempt = $4, status = $5 WHERE job_id = $1",
    )
    .bind(child)
    .bind(parent)
    .bind(step)
    .bind(attempt)
    .bind(status)
    .execute(pool)
    .await?;
    Ok(child)
}

async fn step_row(pool: &PgPool, job_id: Uuid, step: &str) -> Result<stroem_db::JobStepRow> {
    Ok(JobStepRepo::get_step(pool, job_id, step)
        .await?
        .expect("step exists"))
}

fn child_failed(attempt: i32) -> TaskFailure {
    TaskFailure {
        attempt,
        cause: TaskFailCause::ChildFailed,
    }
}

fn timeout(attempt: i32) -> TaskFailure {
    TaskFailure {
        attempt,
        cause: TaskFailCause::Timeout,
    }
}

// ─── T1: fail_or_retry_task ───────────────────────────────────────────

#[tokio::test]
async fn t1_eligible_task_row_with_budget_retries_on_child_failure() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 0).await?;

    let out = JobStepRepo::fail_or_retry_task(
        &pool,
        job,
        "run",
        "Child job c failed",
        child_failed(0),
        |_| 7,
    )
    .await?;
    assert_eq!(
        out,
        FailOutcome::RetryScheduled {
            attempt: 1,
            max: 2,
            delay_secs: 7
        }
    );
    let row = step_row(&pool, job, "run").await?;
    assert_eq!(row.status, "ready");
    assert_eq!(row.retry_attempt, 1);
    assert!(row.retry_at.is_some());
    assert_eq!(row.retry_history[0]["error"], json!("Child job c failed"));
    Ok(())
}

#[tokio::test]
async fn t1_task_row_without_template_never_retries() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", false, Some(2))]).await?;
    set_running(&pool, job, "run", 0).await?;

    let out = JobStepRepo::fail_or_retry_task(
        &pool,
        job,
        "run",
        "Child job c failed",
        child_failed(0),
        |_| 7,
    )
    .await?;
    assert_eq!(
        out,
        FailOutcome::Failed {
            attempt: 0,
            max: None
        }
    );
    assert_eq!(step_row(&pool, job, "run").await?.status, "failed");
    Ok(())
}

#[tokio::test]
async fn t1_failure_of_another_attempt_is_not_applied() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 1).await?;

    let out = JobStepRepo::fail_or_retry_task(
        &pool,
        job,
        "run",
        "Child job c failed",
        child_failed(0),
        |_| 7,
    )
    .await?;
    assert_eq!(out, FailOutcome::NotApplied);
    let row = step_row(&pool, job, "run").await?;
    assert_eq!(row.status, "running");
    assert_eq!(row.retry_attempt, 1);
    Ok(())
}

#[tokio::test]
async fn t1_exhausted_budget_fails_the_row() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(1))]).await?;
    set_running(&pool, job, "run", 1).await?;

    let out = JobStepRepo::fail_or_retry_task(
        &pool,
        job,
        "run",
        "Child job d failed",
        child_failed(1),
        |_| 7,
    )
    .await?;
    assert_eq!(
        out,
        FailOutcome::Failed {
            attempt: 1,
            max: Some(1)
        }
    );
    let row = step_row(&pool, job, "run").await?;
    assert_eq!(row.status, "failed");
    assert_eq!(row.error_message.as_deref(), Some("Child job d failed"));
    Ok(())
}

/// The Phase A rule stays for every other caller: `fail_or_retry` never
/// retries a task row, even an eligible one.
#[tokio::test]
async fn t1_plain_fail_or_retry_never_retries_a_task_row() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 0).await?;

    let out = JobStepRepo::fail_or_retry(&pool, job, "run", "x", &[], |_| 7, None).await?;
    assert_eq!(
        out,
        FailOutcome::Failed {
            attempt: 0,
            max: None
        }
    );
    Ok(())
}

// ─── T2: the timeout write of a task row ──────────────────────────────

#[tokio::test]
async fn t2_timeout_with_a_live_current_child_retries() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 1).await?;
    make_child(&pool, job, "run", Some(0), "cancelled").await?;
    make_child(&pool, job, "run", Some(1), "running").await?;

    let out =
        JobStepRepo::fail_or_retry_task(&pool, job, "run", "Step timed out", timeout(1), |_| 7)
            .await?;
    assert!(
        matches!(out, FailOutcome::RetryScheduled { attempt: 2, .. }),
        "{out:?}"
    );
    Ok(())
}

#[tokio::test]
async fn t2_timeout_with_a_terminal_current_child_fails() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 0).await?;
    make_child(&pool, job, "run", Some(0), "cancelled").await?;

    let out =
        JobStepRepo::fail_or_retry_task(&pool, job, "run", "Step timed out", timeout(0), |_| 7)
            .await?;
    assert_eq!(
        out,
        FailOutcome::Failed {
            attempt: 0,
            max: None
        }
    );
    assert_eq!(step_row(&pool, job, "run").await?.status, "failed");
    Ok(())
}

#[tokio::test]
async fn t2_timeout_with_no_current_child_fails() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 1).await?;
    // Only a child of attempt 0: attempt 1 has none.
    make_child(&pool, job, "run", Some(0), "running").await?;

    let out =
        JobStepRepo::fail_or_retry_task(&pool, job, "run", "Step timed out", timeout(1), |_| 7)
            .await?;
    assert_eq!(
        out,
        FailOutcome::Failed {
            attempt: 1,
            max: None
        }
    );
    Ok(())
}

/// An unstamped child is attempt 0.
#[tokio::test]
async fn t2_timeout_with_a_live_unstamped_child_at_attempt_0_retries() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 0).await?;
    make_child(&pool, job, "run", None, "running").await?;

    let out =
        JobStepRepo::fail_or_retry_task(&pool, job, "run", "Step timed out", timeout(0), |_| 7)
            .await?;
    assert!(
        matches!(out, FailOutcome::RetryScheduled { attempt: 1, .. }),
        "{out:?}"
    );
    Ok(())
}

#[tokio::test]
async fn t2_timeout_selected_at_an_earlier_attempt_is_not_applied() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 1).await?;
    make_child(&pool, job, "run", Some(1), "running").await?;

    let out =
        JobStepRepo::fail_or_retry_task(&pool, job, "run", "Step timed out", timeout(0), |_| 7)
            .await?;
    assert_eq!(out, FailOutcome::NotApplied);
    assert_eq!(step_row(&pool, job, "run").await?.status, "running");
    Ok(())
}

// ─── T9: retry_at on the database clock, after the locks ──────────────

/// A failure that waits on a held step lock writes a deadline measured from
/// when it got the lock, not from when it was called.
#[tokio::test]
async fn t9_retry_at_counts_from_after_a_held_lock() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 0).await?;

    let mut holder = pool.begin().await?;
    sqlx::query("SELECT 1 FROM job_step WHERE job_id = $1 AND step_name = 'run' FOR UPDATE")
        .bind(job)
        .execute(&mut *holder)
        .await?;
    let p2 = pool.clone();
    let failing = tokio::spawn(async move {
        JobStepRepo::fail_or_retry_task(
            &p2,
            job,
            "run",
            "Child job c failed",
            child_failed(0),
            |_| 5,
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let released_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *holder)
        .await?;
    holder.commit().await?;
    failing.await??;

    let row = step_row(&pool, job, "run").await?;
    let retry_at = row.retry_at.expect("retry_at written");
    assert!(
        retry_at >= released_at + chrono::Duration::seconds(5),
        "retry_at {retry_at} must be at least 5 s after the lock release {released_at}"
    );
    Ok(())
}

// ─── T5: child results check the attempt ──────────────────────────────

#[tokio::test]
async fn t5_completed_child_of_an_earlier_attempt_writes_nothing() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 1).await?;

    let written =
        JobStepRepo::mark_completed_if_running(&pool, job, "run", Some(json!({"a": 1})), 0).await?;
    assert!(!written);
    assert_eq!(step_row(&pool, job, "run").await?.status, "running");

    let written =
        JobStepRepo::mark_completed_if_running(&pool, job, "run", Some(json!({"a": 2})), 1).await?;
    assert!(written);
    let row = step_row(&pool, job, "run").await?;
    assert_eq!(row.status, "completed");
    assert_eq!(row.output, Some(json!({"a": 2})));
    Ok(())
}

#[tokio::test]
async fn t5_cancelled_child_of_an_earlier_attempt_writes_nothing() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_running(&pool, job, "run", 1).await?;

    assert!(!JobStepRepo::mark_cancelled_for_child(&pool, job, "run", 0).await?);
    assert_eq!(step_row(&pool, job, "run").await?.status, "running");

    assert!(JobStepRepo::mark_cancelled_for_child(&pool, job, "run", 1).await?);
    assert_eq!(step_row(&pool, job, "run").await?.status, "cancelled");
    Ok(())
}

/// An unstamped child is attempt 0: its result settles only a row at 0.
#[tokio::test]
async fn t5_unstamped_child_settles_only_a_row_at_attempt_0() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            task_step(job, "zero", false, None),
            task_step(job, "one", false, None),
        ],
    )
    .await?;
    set_running(&pool, job, "zero", 0).await?;
    set_running(&pool, job, "one", 1).await?;

    assert!(JobStepRepo::mark_completed_if_running(&pool, job, "zero", None, 0).await?);
    assert!(!JobStepRepo::mark_completed_if_running(&pool, job, "one", None, 0).await?);
    Ok(())
}

// ─── T3 / T4: dispatch writes check the observed attempt ──────────────

/// The row at `attempt`, `ready`, with `retry_at` `secs` from now (`None`
/// = no deadline).
async fn set_ready(
    pool: &PgPool,
    job_id: Uuid,
    step: &str,
    attempt: i32,
    retry_in_secs: Option<i64>,
) -> Result<()> {
    sqlx::query(
        "UPDATE job_step SET status = 'ready', retry_attempt = $3, \
                retry_at = CASE WHEN $4::bigint IS NULL THEN NULL \
                                ELSE clock_timestamp() + make_interval(secs => $4::double precision) END \
         WHERE job_id = $1 AND step_name = $2",
    )
    .bind(job_id)
    .bind(step)
    .bind(attempt)
    .bind(retry_in_secs)
    .execute(pool)
    .await?;
    Ok(())
}

async fn set_job_status(pool: &PgPool, job_id: Uuid, status: &str) -> Result<()> {
    sqlx::query("UPDATE job SET status = $2 WHERE job_id = $1")
        .bind(job_id)
        .bind(status)
        .execute(pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn t4_fail_task_dispatch_writes_nothing_with_an_earlier_observed_attempt() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_ready(&pool, job, "run", 1, Some(-1)).await?;

    let w = JobStepRepo::fail_task_dispatch(&pool, job, "run", "boom", StepStatus::Ready, None, 0)
        .await?;
    assert!(!w);
    assert_eq!(step_row(&pool, job, "run").await?.status, "ready");
    assert!(
        JobStepRepo::fail_task_dispatch(&pool, job, "run", "boom", StepStatus::Ready, None, 1)
            .await?
    );
    assert_eq!(step_row(&pool, job, "run").await?.status, "failed");
    Ok(())
}

#[tokio::test]
async fn t4_fail_task_dispatch_writes_nothing_before_a_later_deadline() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_ready(&pool, job, "run", 1, Some(600)).await?;

    let w = JobStepRepo::fail_task_dispatch(&pool, job, "run", "boom", StepStatus::Ready, None, 1)
        .await?;
    assert!(!w);
    assert_eq!(step_row(&pool, job, "run").await?.status, "ready");
    Ok(())
}

#[tokio::test]
async fn t4_fail_task_dispatch_writes_nothing_under_a_cancelled_parent() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_job_status(&pool, job, "cancelled").await?;

    let w = JobStepRepo::fail_task_dispatch(&pool, job, "run", "boom", StepStatus::Ready, None, 0)
        .await?;
    assert!(!w);
    assert_eq!(step_row(&pool, job, "run").await?.status, "ready");
    Ok(())
}

#[tokio::test]
async fn t4_stamp_task_pin_checks_attempt_deadline_and_parent() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            task_step(job, "early", true, Some(2)),
            task_step(job, "later", true, Some(2)),
            task_step(job, "ok", true, Some(2)),
        ],
    )
    .await?;
    set_ready(&pool, job, "early", 1, Some(-1)).await?;
    set_ready(&pool, job, "later", 1, Some(600)).await?;
    set_ready(&pool, job, "ok", 1, Some(-1)).await?;
    const C: &str = "0123456789abcdef0123456789abcdef01234567";

    assert!(!JobStepRepo::stamp_task_pin(&pool, job, "early", "etl", "main", C, 0).await?);
    assert!(!JobStepRepo::stamp_task_pin(&pool, job, "later", "etl", "main", C, 1).await?);
    assert!(JobStepRepo::stamp_task_pin(&pool, job, "ok", "etl", "main", C, 1).await?);

    set_ready(&pool, job, "ok", 1, Some(-1)).await?;
    sqlx::query("UPDATE job_step SET task_ref = NULL, task_workspace = NULL, task_revision = NULL WHERE job_id = $1")
        .bind(job)
        .execute(&pool)
        .await?;
    set_job_status(&pool, job, "cancelled").await?;
    assert!(!JobStepRepo::stamp_task_pin(&pool, job, "ok", "etl", "main", C, 1).await?);
    Ok(())
}

/// The claim inside the creation transaction (§ 4.2).
async fn claim(pool: &PgPool, job: Uuid, step: &str, attempt: i32) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let won = JobStepRepo::claim_task_dispatch_tx(
        &mut tx,
        job,
        step,
        None,
        attempt,
        &json!({"x": "rendered"}),
    )
    .await?;
    tx.commit().await?;
    Ok(won)
}

#[tokio::test]
async fn t3_claim_is_lost_on_a_future_deadline_another_attempt_or_a_terminal_parent() -> Result<()>
{
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            task_step(job, "later", true, Some(2)),
            task_step(job, "moved", true, Some(2)),
        ],
    )
    .await?;
    set_ready(&pool, job, "later", 1, Some(600)).await?;
    set_ready(&pool, job, "moved", 2, Some(-1)).await?;

    assert!(!claim(&pool, job, "later", 1).await?);
    assert!(!claim(&pool, job, "moved", 1).await?);

    let job2 = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job2, "run", true, Some(2))]).await?;
    set_job_status(&pool, job2, "cancelled").await?;
    assert!(!claim(&pool, job2, "run", 0).await?);
    assert_eq!(step_row(&pool, job2, "run").await?.status, "ready");
    Ok(())
}

#[tokio::test]
async fn t3_claim_win_writes_running_and_the_display_input() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;
    set_ready(&pool, job, "run", 1, Some(-1)).await?;

    assert!(claim(&pool, job, "run", 1).await?);
    let row = step_row(&pool, job, "run").await?;
    assert_eq!(row.status, "running");
    assert_eq!(row.input, Some(json!({"x": "rendered"})));
    assert_eq!(row.input_template, Some(json!({"x": "{{ input.x }}"})));
    assert!(!claim(&pool, job, "run", 1).await?, "a second claim loses");
    Ok(())
}

/// An attempt-0 row is always due: `create_retry_job`'s delay update can
/// write a future `retry_at` on it (spec § 4.2, round-10 order).
#[tokio::test]
async fn t3_claim_of_an_attempt_0_row_ignores_retry_at() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", false, None)]).await?;
    set_ready(&pool, job, "run", 0, Some(600)).await?;

    assert!(claim(&pool, job, "run", 0).await?);
    Ok(())
}

#[tokio::test]
async fn t3_claim_started_at_is_after_a_held_parent_lock() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[task_step(job, "run", true, Some(2))]).await?;

    let mut holder = pool.begin().await?;
    sqlx::query("SELECT 1 FROM job WHERE job_id = $1 FOR UPDATE")
        .bind(job)
        .execute(&mut *holder)
        .await?;
    let p2 = pool.clone();
    let claiming = tokio::spawn(async move { claim(&p2, job, "run", 0).await });
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let released_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *holder)
        .await?;
    holder.commit().await?;
    assert!(claiming.await??);

    let started_at = step_row(&pool, job, "run")
        .await?
        .started_at
        .expect("started");
    assert!(started_at >= released_at, "{started_at} < {released_at}");
    Ok(())
}

// ─── T6: stale children for Phase 2.1 ─────────────────────────────────

async fn orphan_ids(pool: &PgPool) -> Result<Vec<Uuid>> {
    Ok(JobRepo::list_orphaned_task_children(pool, 500)
        .await?
        .into_iter()
        .map(|o| o.child_job_id)
        .collect())
}

#[tokio::test]
async fn t6_stale_children_of_a_running_step_are_listed() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            task_step(job, "a", true, Some(2)),
            task_step(job, "b", true, Some(2)),
            task_step(job, "c", true, Some(2)),
        ],
    )
    .await?;
    // a: attempt 1 runs; its attempt-0 child is stale, its attempt-1 child current.
    set_running(&pool, job, "a", 1).await?;
    let stale_stamped = make_child(&pool, job, "a", Some(0), "running").await?;
    let current = make_child(&pool, job, "a", Some(1), "running").await?;
    // b: attempt 1 runs; an unstamped child is attempt 0, so stale.
    set_running(&pool, job, "b", 1).await?;
    let stale_unstamped = make_child(&pool, job, "b", None, "running").await?;
    // c: attempt 0 runs; its unstamped child is the current one.
    set_running(&pool, job, "c", 0).await?;
    let current_unstamped = make_child(&pool, job, "c", None, "running").await?;

    let ids = orphan_ids(&pool).await?;
    assert!(ids.contains(&stale_stamped));
    assert!(ids.contains(&stale_unstamped));
    assert!(!ids.contains(&current));
    assert!(!ids.contains(&current_unstamped));
    Ok(())
}

// ─── T7: the reconcile listing ────────────────────────────────────────

async fn settled_ids(pool: &PgPool, root: Uuid) -> Result<Vec<Uuid>> {
    Ok(
        JobRepo::get_settled_descendants_with_running_parent_step(pool, root)
            .await?
            .into_iter()
            .map(|j| j.job_id)
            .collect(),
    )
}

#[tokio::test]
async fn t7_reconcile_lists_only_the_unhandled_current_child() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            task_step(job, "a", true, Some(2)),
            task_step(job, "b", false, None),
            task_step(job, "c", true, Some(2)),
        ],
    )
    .await?;
    // a: attempt 1 runs; a stale completed and a stale cancelled child of
    // attempt 0, and a completed current child.
    set_running(&pool, job, "a", 1).await?;
    let stale_done = make_child(&pool, job, "a", Some(0), "completed").await?;
    let stale_cancelled = make_child(&pool, job, "a", Some(0), "cancelled").await?;
    let current_done = make_child(&pool, job, "a", Some(1), "completed").await?;
    // b: attempt 0 runs; an unstamped completed child is current.
    set_running(&pool, job, "b", 0).await?;
    let unstamped_done = make_child(&pool, job, "b", None, "failed").await?;
    // c: attempt 0 runs; its current child is terminal but already handled.
    set_running(&pool, job, "c", 0).await?;
    let handled = make_child(&pool, job, "c", Some(0), "completed").await?;
    sqlx::query("UPDATE job SET metrics_recorded_at = NOW() WHERE job_id = $1")
        .bind(handled)
        .execute(&pool)
        .await?;

    let ids = settled_ids(&pool, job).await?;
    assert!(ids.contains(&current_done), "{ids:?}");
    assert!(ids.contains(&unstamped_done), "{ids:?}");
    assert!(!ids.contains(&stale_done));
    assert!(!ids.contains(&stale_cancelled));
    assert!(!ids.contains(&handled));
    Ok(())
}

// ─── T8: the retry loop listing ───────────────────────────────────────

#[tokio::test]
async fn t8_due_retry_rows_are_listed_by_job() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let due = make_job(&pool).await?;
    let due_null = make_job(&pool).await?;
    let not_due = make_job(&pool).await?;
    let attempt0 = make_job(&pool).await?;
    let deferred = make_job(&pool).await?;
    let placeholder = make_job(&pool).await?;
    let terminal = make_job(&pool).await?;
    for j in [
        due,
        due_null,
        not_due,
        attempt0,
        deferred,
        placeholder,
        terminal,
    ] {
        JobStepRepo::create_steps(&pool, &[task_step(j, "run", true, Some(2))]).await?;
    }
    set_ready(&pool, due, "run", 1, Some(-1)).await?;
    set_ready(&pool, due_null, "run", 1, None).await?;
    set_ready(&pool, not_due, "run", 1, Some(600)).await?;
    set_ready(&pool, attempt0, "run", 0, Some(-1)).await?;
    set_ready(&pool, deferred, "run", 1, Some(-1)).await?;
    sqlx::query("UPDATE job_step SET action_type = 'deferred' WHERE job_id = $1")
        .bind(deferred)
        .execute(&pool)
        .await?;
    set_ready(&pool, placeholder, "run", 1, Some(-1)).await?;
    sqlx::query("UPDATE job_step SET for_each_expr = '{{ input.xs }}' WHERE job_id = $1")
        .bind(placeholder)
        .execute(&pool)
        .await?;
    set_ready(&pool, terminal, "run", 1, Some(-1)).await?;
    set_job_status(&pool, terminal, "cancelled").await?;

    let ids = JobRepo::list_due_retry_jobs(&pool, None, 50).await?;
    let mut expected = vec![due, due_null];
    expected.sort();
    assert_eq!(ids, expected);

    // The cursor: a page of one, then the next one, then nothing.
    let first = JobRepo::list_due_retry_jobs(&pool, None, 1).await?;
    assert_eq!(first, vec![expected[0]]);
    let second = JobRepo::list_due_retry_jobs(&pool, Some(first[0]), 1).await?;
    assert_eq!(second, vec![expected[1]]);
    assert!(JobRepo::list_due_retry_jobs(&pool, Some(second[0]), 1)
        .await?
        .is_empty());
    Ok(())
}

/// A job with several due rows is listed once.
#[tokio::test]
async fn t8_a_job_with_several_due_rows_is_listed_once() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            task_step(job, "a", true, Some(2)),
            task_step(job, "b", true, Some(2)),
        ],
    )
    .await?;
    set_ready(&pool, job, "a", 1, Some(-1)).await?;
    set_ready(&pool, job, "b", 2, Some(-1)).await?;
    assert_eq!(
        JobRepo::list_due_retry_jobs(&pool, None, 50).await?,
        vec![job]
    );
    Ok(())
}

// ─── § 5: legacy rows ─────────────────────────────────────────────────

#[tokio::test]
async fn legacy_rows_are_listed_but_not_rows_of_this_release() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    let mut deferred_placeholder = task_step(job, "loop", false, None);
    deferred_placeholder.action_type = "deferred".to_string();
    deferred_placeholder.for_each_expr = Some("{{ input.xs }}".to_string());
    let mut script_placeholder = script_step(job, "sloop", "ready");
    script_placeholder.for_each_expr = Some("{{ input.xs }}".to_string());
    JobStepRepo::create_steps(
        &pool,
        &[
            task_step(job, "legacy", false, None),
            task_step(job, "mine", true, Some(2)),
            task_step(job, "fresh", false, None),
            task_step(job, "done", false, None),
            deferred_placeholder,
            script_placeholder,
            script_step(job, "worker", "ready"),
        ],
    )
    .await?;
    set_running(&pool, job, "legacy", 1).await?;
    set_ready(&pool, job, "mine", 1, Some(30)).await?;
    set_ready(&pool, job, "loop", 1, None).await?;
    set_ready(&pool, job, "sloop", 1, None).await?;
    set_ready(&pool, job, "worker", 1, None).await?;
    sqlx::query("UPDATE job_step SET status = 'failed', retry_attempt = 1 WHERE job_id = $1 AND step_name = 'done'")
        .bind(job)
        .execute(&pool)
        .await?;

    let mut names: Vec<String> = JobRepo::list_legacy_task_rows(&pool)
        .await?
        .into_iter()
        .map(|(_, n)| n)
        .collect();
    names.sort();
    assert_eq!(names, vec!["legacy", "loop", "sloop"]);
    Ok(())
}

// ─── T12: the compensation keeps a cancelled child cancelled ─────────

#[tokio::test]
async fn t12_compensation_does_not_fail_a_cancelled_child() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let child = make_job(&pool).await?;
    set_job_status(&pool, child, "cancelled").await?;

    let mut tx = pool.begin().await?;
    let applied = JobRepo::mark_failed_tx(&mut *tx, child).await?;
    tx.commit().await?;
    assert!(!applied);
    assert_eq!(
        JobRepo::get(&pool, child).await?.unwrap().status,
        "cancelled"
    );

    let live = make_job(&pool).await?;
    let mut tx = pool.begin().await?;
    assert!(JobRepo::mark_failed_tx(&mut *tx, live).await?);
    tx.commit().await?;
    assert_eq!(JobRepo::get(&pool, live).await?.unwrap().status, "failed");
    Ok(())
}

// ─── T10: a task-level retry job's delay keeps a later step deadline ──

#[tokio::test]
async fn t10_retry_job_delay_keeps_a_later_step_deadline() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            task_step(job, "later", true, Some(2)),
            task_step(job, "plain", false, None),
            task_step(job, "running", false, None),
        ],
    )
    .await?;
    // `later` already failed its first child and waits 600 s.
    set_ready(&pool, job, "later", 1, Some(600)).await?;
    set_running(&pool, job, "running", 0).await?;
    let before = step_row(&pool, job, "later").await?.retry_at.unwrap();

    let n = JobStepRepo::delay_ready_steps(&pool, job, 30).await?;
    assert_eq!(n, 2, "only the ready rows");

    assert_eq!(
        step_row(&pool, job, "later").await?.retry_at.unwrap(),
        before
    );
    let plain = step_row(&pool, job, "plain")
        .await?
        .retry_at
        .expect("delayed");
    assert!(plain < before);
    assert!(step_row(&pool, job, "running").await?.retry_at.is_none());
    Ok(())
}

// ─── T11: the deferred resolve and the template ───────────────────────

fn deferred_task_step(job_id: Uuid, name: &str, eligible: bool) -> NewJobStep {
    NewJobStep {
        job_id,
        step_name: name.to_string(),
        action_name: "child".to_string(),
        action_type: "deferred".to_string(),
        status: "ready".to_string(),
        required_ability: "deferred".to_string(),
        runner: "none".to_string(),
        input: Some(json!({"x": "{{ input.x }}"})),
        input_template: eligible.then(|| json!({"x": "{{ input.x }}"})),
        ref_template: Some("{{ input.branch }}".to_string()),
        ..Default::default()
    }
}

async fn resolve_to_task(pool: &PgPool, job: Uuid, step: &str) -> Result<()> {
    let token = Uuid::new_v4();
    assert!(JobStepRepo::take_resolve_lease(pool, job, step, token, 60.0).await?);
    let resolved = NewJobStep {
        job_id: job,
        step_name: step.to_string(),
        action_name: "child".to_string(),
        action_type: "task".to_string(),
        runner: "none".to_string(),
        max_retries: Some(2),
        retry_backoff_secs: Some(5),
        retry_strategy: Some("fixed".to_string()),
        retry_jitter: true,
        ..Default::default()
    };
    let w = JobStepRepo::resolve_deferred_tx(pool, job, step, token, &resolved).await?;
    assert_eq!(w, stroem_db::DeferredWrite::Applied);
    Ok(())
}

#[tokio::test]
async fn t11_resolve_writes_a_task_budget_only_with_a_template() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            deferred_task_step(job, "on", true),
            deferred_task_step(job, "off", false),
        ],
    )
    .await?;
    resolve_to_task(&pool, job, "on").await?;
    resolve_to_task(&pool, job, "off").await?;

    let on = step_row(&pool, job, "on").await?;
    assert_eq!(on.action_type, "task");
    assert_eq!(on.max_retries, Some(2));
    assert_eq!(
        on.input_template,
        Some(json!({"x": "{{ input.x }}"})),
        "kept"
    );

    let off = step_row(&pool, job, "off").await?;
    assert_eq!(off.action_type, "task");
    assert_eq!(off.max_retries, None);
    assert_eq!(off.retry_backoff_secs, None);
    assert_eq!(off.retry_strategy, None);
    assert!(!off.retry_jitter);
    assert_eq!(off.input_template, None);
    Ok(())
}

/// A resolve to a worker action keeps its budget whatever the template.
#[tokio::test]
async fn t11_resolve_to_a_worker_action_keeps_its_budget() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    JobStepRepo::create_steps(&pool, &[deferred_task_step(job, "w", false)]).await?;
    let token = Uuid::new_v4();
    assert!(JobStepRepo::take_resolve_lease(&pool, job, "w", token, 60.0).await?);
    let resolved = NewJobStep {
        job_id: job,
        step_name: "w".to_string(),
        action_name: "hello".to_string(),
        action_type: "script".to_string(),
        required_ability: "script".to_string(),
        runner: "local".to_string(),
        max_retries: Some(3),
        ..Default::default()
    };
    JobStepRepo::resolve_deferred_tx(&pool, job, "w", token, &resolved).await?;
    assert_eq!(step_row(&pool, job, "w").await?.max_retries, Some(3));
    Ok(())
}

// ─── recovery Phase 2 sees the attempt of a timed-out task row ────────

#[tokio::test]
async fn timed_out_task_row_reports_its_attempt_and_type() -> Result<()> {
    let pool = stroem_test_support::test_pool().await;
    let job = make_job(&pool).await?;
    let mut step = task_step(job, "run", true, Some(2));
    step.timeout_secs = Some(1);
    JobStepRepo::create_steps(&pool, &[step]).await?;
    sqlx::query(
        "UPDATE job_step SET status = 'running', retry_attempt = 1, \
                started_at = NOW() - INTERVAL '1 minute' WHERE job_id = $1",
    )
    .bind(job)
    .execute(&pool)
    .await?;

    let stale = JobStepRepo::get_timed_out_steps(&pool).await?;
    let row = stale.iter().find(|s| s.job_id == job).expect("timed out");
    assert_eq!(row.retry_attempt, 1);
    assert_eq!(row.action_type, "task");
    Ok(())
}
