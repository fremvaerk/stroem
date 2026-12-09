//! Retry on `type: task` steps (spec 2026-12-09-task-step-retry-design.md):
//! the repository layer. Test numbers (T1…) are the spec's § 6 numbers.

use anyhow::Result;
use sqlx::PgPool;
use stroem_db::{JobRepo, JobStepRepo, NewJobStep};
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
