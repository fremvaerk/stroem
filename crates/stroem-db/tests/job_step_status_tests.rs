use anyhow::Result;
use sqlx::PgPool;
use stroem_db::{JobRepo, JobStepRepo, NewJobStep, WorkerRepo};
use uuid::Uuid;

// ─── Test infrastructure ──────────────────────────────────────────────

async fn setup_db() -> Result<PgPool> {
    Ok(stroem_test_support::test_pool().await)
}

/// Create a minimal job and return its ID.
async fn make_job(pool: &PgPool, task_name: &str) -> Result<Uuid> {
    JobRepo::create(
        pool,
        "default",
        task_name,
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await
}

/// Build a `NewJobStep` with sensible defaults.  Only `step_name` and `status`
/// need to differ between most test cases; everything else can be shared.
fn make_step(job_id: Uuid, step_name: &str, status: &str) -> NewJobStep {
    NewJobStep {
        action_ref: None,
        task_workspace: None,
        task_ref: None,
        task_revision: None,
        ref_template: None,
        job_id,
        step_name: step_name.to_string(),
        action_name: "test-action".to_string(),
        action_type: "script".to_string(),
        action_image: None,
        action_spec: None,
        input: None,
        status: status.to_string(),
        required_ability: "script".to_string(),
        required_tags: vec![],
        runner: "local".to_string(),
        timeout_secs: None,
        when_condition: None,
        for_each_expr: None,
        loop_source: None,
        loop_index: None,
        loop_total: None,
        loop_item: None,
        max_retries: None,
        retry_backoff_secs: None,
        retry_strategy: None,
        retry_jitter: false,
        action_workspace: None,
        action_revision: None,
        input_template: None,
    }
}

// ─── mark_failed tests ────────────────────────────────────────────────

/// `mark_failed` sets status to "failed", records the error message, and
/// populates `completed_at`.
#[tokio::test]
async fn test_mark_failed_sets_status_and_error_message() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "fail-test").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "step1", "ready")]).await?;

    JobStepRepo::mark_failed(&pool, job_id, "step1", "exit code 1").await?;

    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert_eq!(steps.len(), 1);
    let step = &steps[0];

    assert_eq!(step.status, "failed");
    assert_eq!(step.error_message.as_deref(), Some("exit code 1"));
    assert!(step.completed_at.is_some(), "completed_at must be set");

    Ok(())
}

/// `mark_failed` should persist a long, multiline error message verbatim.
#[tokio::test]
async fn test_mark_failed_preserves_multiline_error_message() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "fail-multiline").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "step1", "ready")]).await?;

    let long_error = "Error on line 1\nError on line 2\nError on line 3";
    JobStepRepo::mark_failed(&pool, job_id, "step1", long_error).await?;

    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert_eq!(
        steps[0].error_message.as_deref(),
        Some(long_error),
        "full multiline error must survive the round-trip"
    );

    Ok(())
}

/// `mark_failed` with an empty string stores an empty `error_message`, not NULL.
#[tokio::test]
async fn test_mark_failed_with_empty_error_string() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "fail-empty-err").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "step1", "ready")]).await?;

    JobStepRepo::mark_failed(&pool, job_id, "step1", "").await?;

    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    let step = &steps[0];
    assert_eq!(step.status, "failed");
    // The DB column is TEXT NOT NULL-equivalent via the binding; an empty string
    // is stored as an empty string, not NULL.
    assert_eq!(
        step.error_message.as_deref(),
        Some(""),
        "empty error string must not be coerced to NULL"
    );

    Ok(())
}

/// `mark_failed` applied to a step that is already in a terminal state
/// (`completed`) overwrites the status — the UPDATE matches and writes.
/// This documents the current (unconditional UPDATE) behaviour.
#[tokio::test]
async fn test_mark_failed_overwrites_completed_step() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "fail-overwrite").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "step1", "ready")]).await?;

    // First complete the step normally.
    JobStepRepo::mark_completed(
        &pool,
        job_id,
        "step1",
        Some(serde_json::json!({"result": "ok"})),
    )
    .await?;

    {
        let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
        assert_eq!(steps[0].status, "completed");
    }

    // Now mark it failed — the unconditional UPDATE applies.
    JobStepRepo::mark_failed(&pool, job_id, "step1", "late failure").await?;

    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert_eq!(steps[0].status, "failed");
    assert_eq!(steps[0].error_message.as_deref(), Some("late failure"));

    Ok(())
}

/// `mark_failed` on a non-existent step is a no-op (zero rows updated) and
/// must not return an error.
#[tokio::test]
async fn test_mark_failed_on_nonexistent_step_is_noop() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "fail-noop").await?;

    // No steps created — updating a ghost step must succeed without panicking.
    let result = JobStepRepo::mark_failed(&pool, job_id, "ghost-step", "no such step").await;
    assert!(result.is_ok(), "mark_failed on missing step must not error");

    // The job has no steps; nothing changed.
    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert!(steps.is_empty());

    Ok(())
}

// ─── mark_skipped tests ───────────────────────────────────────────────

/// `mark_skipped` sets status to "skipped" and populates `completed_at`.
/// `error_message` is left NULL because skipping carries no error.
#[tokio::test]
async fn test_mark_skipped_sets_status_and_completed_at() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "skip-test").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "step1", "pending")]).await?;

    JobStepRepo::mark_skipped(&pool, job_id, "step1", "unreachable").await?;

    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert_eq!(steps.len(), 1);
    let step = &steps[0];

    assert_eq!(step.status, "skipped");
    assert!(step.completed_at.is_some(), "completed_at must be set");
    assert!(
        step.error_message.is_none(),
        "skipped step must not have an error_message"
    );
    assert_eq!(step.skip_reason.as_deref(), Some("unreachable"));

    Ok(())
}

/// `mark_skipped` on a step that starts as "ready" is a no-op — the status
/// guard (`AND status = 'pending'`) prevents overwriting a step that has
/// already been claimed or promoted.
#[tokio::test]
async fn test_mark_skipped_on_ready_step() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "skip-ready").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "step1", "ready")]).await?;

    JobStepRepo::mark_skipped(&pool, job_id, "step1", "unreachable").await?;

    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    // Step stays ready — mark_skipped only transitions from pending
    assert_eq!(steps[0].status, "ready");
    assert!(
        steps[0].skip_reason.is_none(),
        "guard must not write a reason either"
    );

    Ok(())
}

/// `mark_skipped` on an already-completed step is a no-op — the status
/// guard prevents overwriting terminal states.
#[tokio::test]
async fn test_mark_skipped_does_not_overwrite_completed_step() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "skip-overwrite").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "step1", "ready")]).await?;

    JobStepRepo::mark_completed(&pool, job_id, "step1", None).await?;
    {
        let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
        assert_eq!(steps[0].status, "completed");
    }

    JobStepRepo::mark_skipped(&pool, job_id, "step1", "unreachable").await?;

    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    // Step stays completed — mark_skipped only transitions from pending
    assert_eq!(steps[0].status, "completed");

    Ok(())
}

/// `mark_skipped` on a non-existent step is a no-op and must not return an
/// error.
#[tokio::test]
async fn test_mark_skipped_on_nonexistent_step_is_noop() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "skip-noop").await?;

    let result = JobStepRepo::mark_skipped(&pool, job_id, "ghost-step", "unreachable").await;
    assert!(
        result.is_ok(),
        "mark_skipped on missing step must not error"
    );

    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert!(steps.is_empty());

    Ok(())
}

/// `skip_steps_tx` writes the reason on every row it skips and only on
/// pending rows.
#[tokio::test]
async fn test_skip_steps_tx_writes_reason_on_pending_rows_only() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "skip-reason").await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            make_step(job_id, "a", "pending"),
            make_step(job_id, "b", "pending"),
            make_step(job_id, "c", "ready"),
        ],
    )
    .await?;

    let mut tx = pool.begin().await?;
    let n = JobStepRepo::skip_steps_tx(
        &mut *tx,
        job_id,
        &["a".to_string(), "b".to_string(), "c".to_string()],
        "cascade",
    )
    .await?;
    tx.commit().await?;
    assert_eq!(n, 2, "only the two pending rows are skipped");

    let by: std::collections::HashMap<_, _> = JobStepRepo::get_steps_for_job(&pool, job_id)
        .await?
        .into_iter()
        .map(|s| (s.step_name.clone(), s))
        .collect();
    assert_eq!(by["a"].skip_reason.as_deref(), Some("cascade"));
    assert_eq!(by["b"].skip_reason.as_deref(), Some("cascade"));
    assert_eq!(by["c"].status, "ready");
    assert!(by["c"].skip_reason.is_none());
    Ok(())
}

// ─── Parent/child relationship column tests ───────────────────────────

/// A child job created with `create_with_parent` stores `parent_job_id` and
/// `parent_step_name` and those values are retrievable via `JobRepo::get`.
#[tokio::test]
async fn test_job_with_parent_columns_are_stored_and_retrieved() -> Result<()> {
    let pool = setup_db().await?;

    // Create the parent job.
    let parent_id = JobRepo::create(
        &pool,
        "default",
        "parent-task",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Create a child job that references the parent.
    let child_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "child-task",
        "distributed",
        None,
        "task",
        Some(&format!("{}/{}", parent_id, "dispatch-step")),
        Some(parent_id),
        Some("dispatch-step"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    let child = JobRepo::get(&pool, child_id)
        .await?
        .expect("child job must exist");

    assert_eq!(
        child.parent_job_id,
        Some(parent_id),
        "parent_job_id must equal the parent's job_id"
    );
    assert_eq!(
        child.parent_step_name.as_deref(),
        Some("dispatch-step"),
        "parent_step_name must match the step that spawned this child"
    );
    assert_eq!(child.source_type, "task");

    Ok(())
}

/// A job created via the normal `create` path has NULL parent columns.
#[tokio::test]
async fn test_job_without_parent_has_null_parent_columns() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "root-task",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    let job = JobRepo::get(&pool, job_id).await?.expect("job must exist");

    assert!(
        job.parent_job_id.is_none(),
        "top-level job must have no parent_job_id"
    );
    assert!(
        job.parent_step_name.is_none(),
        "top-level job must have no parent_step_name"
    );

    Ok(())
}

/// Multiple generations of nesting are stored correctly: grandchild references
/// child which references root.
#[tokio::test]
async fn test_job_grandchild_parent_chain() -> Result<()> {
    let pool = setup_db().await?;

    let root_id = JobRepo::create(
        &pool,
        "default",
        "root",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    let child_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "child",
        "distributed",
        None,
        "task",
        None,
        Some(root_id),
        Some("step-a"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    let grandchild_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "grandchild",
        "distributed",
        None,
        "task",
        None,
        Some(child_id),
        Some("step-b"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    let grandchild = JobRepo::get(&pool, grandchild_id)
        .await?
        .expect("grandchild must exist");

    assert_eq!(grandchild.parent_job_id, Some(child_id));
    assert_eq!(grandchild.parent_step_name.as_deref(), Some("step-b"));

    let child = JobRepo::get(&pool, child_id)
        .await?
        .expect("child must exist");
    assert_eq!(child.parent_job_id, Some(root_id));
    assert_eq!(child.parent_step_name.as_deref(), Some("step-a"));

    Ok(())
}

// ─── Step status transition tests ────────────────────────────────────

/// Full "happy path" transition: ready → running → failed.
/// Verifies each intermediate state and that the correct timestamps are set.
#[tokio::test]
async fn test_step_transition_ready_to_running_to_failed() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "transition-fail").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "work", "ready")]).await?;

    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "worker-1",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    // ready → running
    JobStepRepo::mark_running(&pool, job_id, "work", worker_id).await?;
    {
        let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
        let step = &steps[0];
        assert_eq!(step.status, "running");
        assert!(step.started_at.is_some());
        assert!(step.completed_at.is_none());
        assert_eq!(step.worker_id, Some(worker_id));
    }

    // running → failed
    JobStepRepo::mark_failed(&pool, job_id, "work", "command not found").await?;
    {
        let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
        let step = &steps[0];
        assert_eq!(step.status, "failed");
        assert!(step.started_at.is_some(), "started_at must persist");
        assert!(step.completed_at.is_some());
        assert_eq!(step.error_message.as_deref(), Some("command not found"));
    }

    Ok(())
}

/// Full transition: pending → (promoted to) ready → running → skipped.
/// `mark_skipped` is not normally called on a running step by the orchestrator,
/// but the DB layer itself does not enforce this constraint.
#[tokio::test]
async fn test_step_transition_pending_to_skipped() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "transition-skip").await?;
    // Create two steps: step1 (ready), step2 (pending, depends on step1).
    let steps = vec![
        make_step(job_id, "step1", "ready"),
        make_step(job_id, "step2", "pending"),
    ];
    JobStepRepo::create_steps(&pool, &steps).await?;

    // step1 fails.
    JobStepRepo::mark_failed(&pool, job_id, "step1", "oops").await?;

    // step2 is still pending.
    {
        let all = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
        let s2 = all.iter().find(|s| s.step_name == "step2").unwrap();
        assert_eq!(s2.status, "pending");
    }

    // Orchestrator decides to skip step2.
    JobStepRepo::mark_skipped(&pool, job_id, "step2", "unreachable").await?;

    let all = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    let s2 = all.iter().find(|s| s.step_name == "step2").unwrap();
    assert_eq!(s2.status, "skipped");
    assert!(s2.completed_at.is_some());
    assert!(s2.error_message.is_none());

    Ok(())
}

// ─── Transaction tests ────────────────────────────────────────────────

/// Committing a transaction that creates a child job (with parent columns) and
/// its steps persists everything atomically.
#[tokio::test]
async fn test_transaction_commit_persists_child_job_and_steps() -> Result<()> {
    let pool = setup_db().await?;

    let parent_id = make_job(&pool, "parent-tx").await?;
    let child_id = Uuid::new_v4();

    let mut tx = pool.begin().await?;

    JobRepo::create_with_parent_tx_id(
        &mut *tx,
        child_id,
        "default",
        "child-tx",
        "distributed",
        None,
        "task",
        Some(&format!("{}/{}", parent_id, "spawn-step")),
        Some(parent_id),
        Some("spawn-step"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    let steps = vec![make_step(child_id, "run", "ready")];
    JobStepRepo::create_steps_tx(&mut tx, &steps).await?;

    tx.commit().await?;

    // Verify child job exists with correct parent columns.
    let child = JobRepo::get(&pool, child_id)
        .await?
        .expect("child job must exist after commit");
    assert_eq!(child.parent_job_id, Some(parent_id));
    assert_eq!(child.parent_step_name.as_deref(), Some("spawn-step"));
    assert_eq!(child.task_name, "child-tx");

    // Verify steps were also committed.
    let job_steps = JobStepRepo::get_steps_for_job(&pool, child_id).await?;
    assert_eq!(job_steps.len(), 1);
    assert_eq!(job_steps[0].step_name, "run");

    Ok(())
}

/// Rolling back a transaction that created a child job and its steps leaves
/// neither row visible outside the transaction.
#[tokio::test]
async fn test_transaction_rollback_discards_child_job_and_steps() -> Result<()> {
    let pool = setup_db().await?;

    let parent_id = make_job(&pool, "parent-rollback").await?;
    let child_id = Uuid::new_v4();

    let mut tx = pool.begin().await?;

    JobRepo::create_with_parent_tx_id(
        &mut *tx,
        child_id,
        "default",
        "child-rollback",
        "distributed",
        None,
        "task",
        None,
        Some(parent_id),
        Some("spawn-step"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    let steps = vec![make_step(child_id, "run", "ready")];
    JobStepRepo::create_steps_tx(&mut tx, &steps).await?;

    // Verify visibility within the transaction.
    let row = sqlx::query_as::<_, (i64,)>("SELECT COUNT(*) FROM job WHERE job_id = $1")
        .bind(child_id)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(row.0, 1, "child job must be visible inside the transaction");

    let row = sqlx::query_as::<_, (i64,)>("SELECT COUNT(*) FROM job_step WHERE job_id = $1")
        .bind(child_id)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(row.0, 1, "step must be visible inside the transaction");

    // Roll back.
    tx.rollback().await?;

    // Verify neither row is visible outside.
    let child = JobRepo::get(&pool, child_id).await?;
    assert!(child.is_none(), "child job must not exist after rollback");

    let job_steps = JobStepRepo::get_steps_for_job(&pool, child_id).await?;
    assert!(job_steps.is_empty(), "steps must not exist after rollback");

    Ok(())
}

// ─── `all_steps_terminal` with mixed terminal statuses ───────────────

/// `all_steps_terminal` returns true when every step is in one of the three
/// terminal states: completed, failed, or skipped (mixed).
#[tokio::test]
async fn test_all_steps_terminal_with_mixed_terminal_states() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "mixed-terminal").await?;
    let steps = vec![
        make_step(job_id, "step1", "ready"),
        make_step(job_id, "step2", "ready"),
        make_step(job_id, "step3", "pending"),
    ];
    JobStepRepo::create_steps(&pool, &steps).await?;

    // Not terminal yet.
    assert!(!JobStepRepo::all_steps_terminal(&pool, job_id).await?);

    JobStepRepo::mark_completed(&pool, job_id, "step1", None).await?;
    assert!(!JobStepRepo::all_steps_terminal(&pool, job_id).await?);

    JobStepRepo::mark_failed(&pool, job_id, "step2", "boom").await?;
    assert!(!JobStepRepo::all_steps_terminal(&pool, job_id).await?);

    JobStepRepo::mark_skipped(&pool, job_id, "step3", "unreachable").await?;
    // Now all three terminal statuses are represented.
    assert!(
        JobStepRepo::all_steps_terminal(&pool, job_id).await?,
        "job should be terminal when all steps are completed/failed/skipped"
    );

    Ok(())
}

/// `get_failed_step_names` returns only the names of failed steps, not
/// completed or skipped ones.
#[tokio::test]
async fn test_get_failed_step_names_filters_correctly() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "failed-names").await?;
    let steps = vec![
        make_step(job_id, "step1", "ready"),
        make_step(job_id, "step2", "ready"),
        make_step(job_id, "step3", "ready"),
    ];
    JobStepRepo::create_steps(&pool, &steps).await?;

    JobStepRepo::mark_failed(&pool, job_id, "step1", "err").await?;
    JobStepRepo::mark_completed(&pool, job_id, "step2", None).await?;
    JobStepRepo::mark_skipped(&pool, job_id, "step3", "unreachable").await?;

    let mut failed = JobStepRepo::get_failed_step_names(&pool, job_id).await?;
    failed.sort();
    assert_eq!(failed, vec!["step1".to_string()]);

    Ok(())
}

/// `get_failed_step_names` returns an empty vec when no steps have failed.
#[tokio::test]
async fn test_get_failed_step_names_empty_when_no_failures() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "no-failures").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "step1", "ready")]).await?;

    JobStepRepo::mark_completed(&pool, job_id, "step1", None).await?;

    let failed = JobStepRepo::get_failed_step_names(&pool, job_id).await?;
    assert!(failed.is_empty());

    Ok(())
}

// ─── action_workspace / action_revision round-trip (migration 043) ────

/// A step created with `action_workspace` / `action_revision` set (a
/// cross-workspace action reference) round-trips both values through
/// `create_steps` and `get_steps_for_job` unchanged.
#[tokio::test]
async fn test_action_workspace_and_revision_round_trip_when_set() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "cross-workspace-owner").await?;
    let step = NewJobStep {
        action_workspace: Some("jobs".to_string()),
        action_revision: Some("abc123".to_string()),
        ..make_step(job_id, "step1", "ready")
    };
    JobStepRepo::create_steps(&pool, &[step]).await?;

    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert_eq!(steps.len(), 1);
    let step = &steps[0];

    assert_eq!(
        step.action_workspace.as_deref(),
        Some("jobs"),
        "action_workspace must survive the round-trip"
    );
    assert_eq!(
        step.action_revision.as_deref(),
        Some("abc123"),
        "action_revision must survive the round-trip"
    );

    Ok(())
}

/// A step created without `action_workspace` / `action_revision` (the
/// default — action belongs to the job's own workspace) round-trips both
/// as NULL, not empty strings or some other sentinel.
#[tokio::test]
async fn test_action_workspace_and_revision_round_trip_when_null() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "same-workspace-owner").await?;
    // make_step already leaves action_workspace/action_revision as None.
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "step1", "ready")]).await?;

    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert_eq!(steps.len(), 1);
    let step = &steps[0];

    assert!(
        step.action_workspace.is_none(),
        "action_workspace must be NULL when not set (job's own workspace)"
    );
    assert!(
        step.action_revision.is_none(),
        "action_revision must be NULL when not set"
    );

    Ok(())
}

// ─── fail_or_retry ───────────────────────────────────────────────────

use stroem_common::models::job::StepStatus;
use stroem_db::FailOutcome;

/// Insert one running step with the given retry budget.
///
/// EVERY column the retry branch is supposed to clear is seeded non-NULL, so the
/// NULL assertions in the tests below are non-vacuous, and `retry_history` starts
/// with a sentinel entry so "appended" can be told from "overwritten".
async fn make_running_step_with_retry(
    pool: &PgPool,
    job_id: Uuid,
    name: &str,
    max_retries: Option<i32>,
) -> Result<()> {
    let step = make_step(job_id, name, "running");
    JobStepRepo::create_steps(pool, &[step]).await?;
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        pool,
        worker_id,
        &format!("worker-{name}"),
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;
    sqlx::query(
        "UPDATE job_step SET max_retries = $3, retry_backoff_secs = 7, retry_strategy = 'fixed', \
         worker_id = $4, \
         started_at = NOW() - INTERVAL '5 seconds', \
         completed_at = NOW() - INTERVAL '1 second', \
         error_message = 'stale', \
         output = '{\"partial\": true}'::jsonb, \
         agent_state = '{\"turn\": 1}'::jsonb, \
         suspended_at = NOW() - INTERVAL '3 seconds', \
         retry_history = '[{\"attempt\": -1, \"error\": \"seed\"}]'::jsonb \
         WHERE job_id = $1 AND step_name = $2",
    )
    .bind(job_id)
    .bind(name)
    .bind(max_retries)
    .bind(worker_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The sentinel `retry_history` entry seeded by `make_running_step_with_retry`.
fn seed_history_entry() -> serde_json::Value {
    serde_json::json!({"attempt": -1, "error": "seed"})
}

/// A worker's report counts only for the attempt that runs now: not for an
/// earlier one, and not once recovery failed the step for good.
#[tokio::test]
async fn test_worker_reports_apply_only_to_the_running_attempt() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    make_running_step_with_retry(&pool, job_id, "s", Some(1)).await?;
    let step = || async { anyhow::Ok(JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap()) };
    let worker = step().await?.worker_id.unwrap();

    let out = JobStepRepo::fail_or_retry_attempt(&pool, job_id, "s", "a", Some(0), |_| 0).await?;
    assert!(matches!(
        out,
        FailOutcome::RetryScheduled { attempt: 1, .. }
    ));

    // `ready` at attempt 1, then `running` at attempt 1: attempt 0 is late.
    for claimed in [false, true] {
        if claimed {
            JobStepRepo::mark_running(&pool, job_id, "s", worker).await?;
        }
        let before = step().await?;
        assert!(!JobStepRepo::mark_running_attempt(&pool, job_id, "s", worker, Some(0)).await?);
        assert!(!JobStepRepo::mark_completed_attempt(&pool, job_id, "s", None, Some(0)).await?);
        let out =
            JobStepRepo::fail_or_retry_attempt(&pool, job_id, "s", "b", Some(0), |_| 0).await?;
        assert_eq!(out, FailOutcome::NotApplied);
        let after = step().await?;
        assert_eq!(after.status, before.status);
        assert_eq!(after.retry_attempt, 1);
        assert_eq!(after.started_at, before.started_at);
    }

    // The current attempt fails for good; its worker resumes afterwards.
    assert!(JobStepRepo::mark_running_attempt(&pool, job_id, "s", worker, Some(1)).await?);
    let out = JobStepRepo::fail_or_retry_attempt(&pool, job_id, "s", "c", Some(1), |_| 0).await?;
    assert!(matches!(out, FailOutcome::Failed { attempt: 1, .. }));
    assert!(!JobStepRepo::mark_running_attempt(&pool, job_id, "s", worker, Some(1)).await?);
    assert!(!JobStepRepo::mark_completed_attempt(&pool, job_id, "s", None, Some(1)).await?);
    assert_eq!(step().await?.status, "failed");

    // A worker that does not send its attempt is not fenced.
    assert!(JobStepRepo::mark_completed_attempt(&pool, job_id, "s", None, None).await?);
    assert_eq!(step().await?.status, "completed");
    Ok(())
}

#[tokio::test]
async fn test_fail_or_retry_schedules_retry_when_budget_remains() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    make_running_step_with_retry(&pool, job_id, "s", Some(2)).await?;

    let before = chrono::Utc::now();
    let outcome = JobStepRepo::fail_or_retry(&pool, job_id, "s", "boom", &[], |_| 7, None).await?;
    let after = chrono::Utc::now();
    assert_eq!(
        outcome,
        FailOutcome::RetryScheduled {
            attempt: 1,
            max: 2,
            delay_secs: 7
        }
    );

    let row = JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap();
    assert_eq!(row.status, "ready");
    assert_eq!(row.retry_attempt, 1);
    assert!(row.retry_at.is_some(), "retry_at must be set");
    let retry_in = (row.retry_at.unwrap() - chrono::Utc::now()).num_seconds();
    assert!(
        (5..=7).contains(&retry_in),
        "retry_at ≈ now + 7s, got {retry_in}s"
    );
    assert!(row.worker_id.is_none());
    assert!(row.started_at.is_none());
    assert!(row.completed_at.is_none());
    assert!(row.error_message.is_none());
    assert!(row.output.is_none());
    assert!(row.agent_state.is_none());
    assert!(row.suspended_at.is_none());

    let history = row.retry_history.as_array().unwrap();
    assert_eq!(history.len(), 2, "the entry is APPENDED, not written fresh");
    assert_eq!(history[0], seed_history_entry(), "seed entry untouched");
    assert_eq!(history[1]["attempt"], 0, "pre-increment attempt");
    assert_eq!(history[1]["error"], "boom", "the incoming failure");

    // `started_at` is this attempt's start, copied from the row (seeded 5s old),
    // NOT the time of the failure write.
    let started_at = parse_ts(&history[1]["started_at"]);
    let started_age = (before - started_at).num_seconds();
    assert!(
        (4..=15).contains(&started_age),
        "started_at must be the row's own (seeded ~5s before the call), got {started_age}s before"
    );

    // `failed_at` is this failure's time, taken from the DB clock inside the write.
    let failed_at = parse_ts(&history[1]["failed_at"]);
    assert!(
        failed_at >= before - chrono::Duration::seconds(1)
            && failed_at <= after + chrono::Duration::seconds(1),
        "failed_at {failed_at} must fall inside [{before}, {after}] (±1s)"
    );
    Ok(())
}

/// Parse a timestamp that Postgres rendered into `retry_history` JSON.
fn parse_ts(v: &serde_json::Value) -> chrono::DateTime<chrono::Utc> {
    let s = v
        .as_str()
        .unwrap_or_else(|| panic!("expected a timestamp string, got {v}"));
    chrono::DateTime::parse_from_rfc3339(s)
        .unwrap_or_else(|e| panic!("{s} is not RFC3339: {e}"))
        .with_timezone(&chrono::Utc)
}

#[tokio::test]
async fn test_fail_or_retry_fails_when_budget_exhausted() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    make_running_step_with_retry(&pool, job_id, "s", Some(1)).await?;
    sqlx::query("UPDATE job_step SET retry_attempt = 1 WHERE job_id = $1 AND step_name = 's'")
        .bind(job_id)
        .execute(&pool)
        .await?;

    let outcome = JobStepRepo::fail_or_retry(&pool, job_id, "s", "boom", &[], |_| 7, None).await?;
    assert_eq!(
        outcome,
        FailOutcome::Failed {
            attempt: 1,
            max: Some(1)
        }
    );

    let row = JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap();
    assert_eq!(row.status, "failed");
    assert_eq!(row.error_message.as_deref(), Some("boom"));
    assert!(row.completed_at.is_some());
    assert_eq!(row.retry_attempt, 1, "unchanged");
    assert_eq!(
        row.retry_history.as_array().unwrap(),
        &vec![seed_history_entry()],
        "the fail branch must not append to retry_history"
    );
    assert!(row.output.is_some(), "mark_failed never touches output");
    Ok(())
}

#[tokio::test]
async fn test_fail_or_retry_fails_when_no_retry_configured() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    make_running_step_with_retry(&pool, job_id, "s", None).await?;

    let outcome = JobStepRepo::fail_or_retry(&pool, job_id, "s", "boom", &[], |_| 7, None).await?;
    assert_eq!(
        outcome,
        FailOutcome::Failed {
            attempt: 0,
            max: None
        }
    );
    let row = JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap();
    assert_eq!(row.status, "failed");
    Ok(())
}

/// A `type: task` step never takes the retry branch, whatever retry budget
/// its row carries (`build_step` persists one from step- or action-level
/// `retry:`): the outcome reports no retry configured, so no `[retry]` line.
#[tokio::test]
async fn test_fail_or_retry_never_retries_task_step() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    make_running_step_with_retry(&pool, job_id, "s", Some(2)).await?;
    sqlx::query(
        "UPDATE job_step SET action_type = 'task', required_ability = 'task', worker_id = NULL \
         WHERE job_id = $1 AND step_name = 's'",
    )
    .bind(job_id)
    .execute(&pool)
    .await?;

    let outcome = JobStepRepo::fail_or_retry(
        &pool,
        job_id,
        "s",
        "Step timed out",
        &[StepStatus::Running],
        |_| 7,
        None,
    )
    .await?;
    assert_eq!(
        outcome,
        FailOutcome::Failed {
            attempt: 0,
            max: None
        }
    );

    let row = JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap();
    assert_eq!(row.status, "failed");
    assert_eq!(row.error_message.as_deref(), Some("Step timed out"));
    assert_eq!(row.retry_attempt, 0, "unchanged");
    assert!(row.retry_at.is_none());
    assert_eq!(
        row.retry_history.as_array().unwrap(),
        &vec![seed_history_entry()],
        "no retry entry is appended"
    );
    Ok(())
}

/// A `for_each` placeholder never takes the retry branch: it has no execution
/// of its own (its instances carry the retry budget and retry themselves).
#[tokio::test]
async fn test_fail_or_retry_never_retries_placeholder() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    make_running_step_with_retry(&pool, job_id, "fan", Some(2)).await?;
    sqlx::query(
        "UPDATE job_step SET for_each_expr = '[1, 2]', worker_id = NULL \
         WHERE job_id = $1 AND step_name = 'fan'",
    )
    .bind(job_id)
    .execute(&pool)
    .await?;

    let outcome =
        JobStepRepo::fail_or_retry(&pool, job_id, "fan", "boom", &[], |_| 7, None).await?;
    assert_eq!(
        outcome,
        FailOutcome::Failed {
            attempt: 0,
            max: None
        }
    );
    let row = JobStepRepo::get_step(&pool, job_id, "fan").await?.unwrap();
    assert_eq!((row.status.as_str(), row.retry_attempt), ("failed", 0));
    Ok(())
}

/// A step of a job that is already terminal (cancelled, failed) never takes
/// the retry branch: the kill report of a cancelled job's running step must
/// not put the step back to `ready`, where a worker would claim it again.
#[tokio::test]
async fn test_fail_or_retry_never_retries_step_of_terminal_job() -> Result<()> {
    let pool = setup_db().await?;
    for job_status in ["cancelled", "failed"] {
        let job_id = make_job(&pool, "t").await?;
        make_running_step_with_retry(&pool, job_id, "s", Some(2)).await?;
        sqlx::query("UPDATE job SET status = $2, completed_at = NOW() WHERE job_id = $1")
            .bind(job_id)
            .bind(job_status)
            .execute(&pool)
            .await?;

        let outcome = JobStepRepo::fail_or_retry(
            &pool,
            job_id,
            "s",
            "Process exited with code -1",
            &[],
            |_| 7,
            None,
        )
        .await?;
        assert_eq!(
            outcome,
            FailOutcome::Failed {
                attempt: 0,
                max: None
            },
            "job {job_status}"
        );
        let row = JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap();
        assert_eq!(
            (row.status.as_str(), row.retry_attempt),
            ("failed", 0),
            "job {job_status}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn test_fail_or_retry_precondition() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    make_running_step_with_retry(&pool, job_id, "s", Some(2)).await?;

    // Expected suspended, row is running → nothing written.
    let outcome = JobStepRepo::fail_or_retry(
        &pool,
        job_id,
        "s",
        "rejected",
        &[StepStatus::Suspended],
        |_| 7,
        None,
    )
    .await?;
    assert_eq!(outcome, FailOutcome::NotApplied);
    let row = JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap();
    assert_eq!(row.status, "running");
    assert_eq!(row.retry_attempt, 0);
    assert_eq!(
        row.error_message.as_deref(),
        Some("stale"),
        "nothing was written, so the seeded error_message survives"
    );

    // Now suspend it and the precondition holds.
    sqlx::query("UPDATE job_step SET status = 'suspended' WHERE job_id = $1 AND step_name = 's'")
        .bind(job_id)
        .execute(&pool)
        .await?;
    let outcome = JobStepRepo::fail_or_retry(
        &pool,
        job_id,
        "s",
        "rejected",
        &[StepStatus::Suspended],
        |_| 7,
        None,
    )
    .await?;
    assert!(matches!(outcome, FailOutcome::RetryScheduled { .. }));
    Ok(())
}

#[tokio::test]
async fn test_fail_or_retry_missing_row_is_not_applied() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    let outcome =
        JobStepRepo::fail_or_retry(&pool, job_id, "nope", "boom", &[], |_| 7, None).await?;
    assert_eq!(outcome, FailOutcome::NotApplied);
    Ok(())
}

/// The retry branch is ONE UPDATE: a concurrent reader can only ever observe
/// `running` (before) or `ready` (after), never `failed`. Probabilistic check;
/// the structural guarantee is the single statement in the implementation.
#[tokio::test]
async fn test_fail_or_retry_never_exposes_failed_on_retry_path() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    for i in 0..50 {
        let name = format!("s{i}");
        make_running_step_with_retry(&pool, job_id, &name, Some(5)).await?;
    }
    let reader_pool = pool.clone();
    let reader = tokio::spawn(async move {
        let mut unexpected: Vec<String> = Vec::new();
        let mut short_polls = 0u32;
        for _ in 0..2000 {
            let statuses: Vec<String> =
                sqlx::query_scalar("SELECT status FROM job_step WHERE job_id = $1")
                    .bind(job_id)
                    .fetch_all(&reader_pool)
                    .await
                    .unwrap();
            if statuses.len() != 50 {
                short_polls += 1;
            }
            for s in statuses {
                if s != "running" && s != "ready" {
                    unexpected.push(s);
                }
            }
            tokio::task::yield_now().await;
        }
        (unexpected, short_polls)
    });
    for i in 0..50 {
        let name = format!("s{i}");
        JobStepRepo::fail_or_retry(&pool, job_id, &name, "boom", &[], |_| 1, None).await?;
    }
    let (unexpected, short_polls) = reader.await?;
    assert!(
        unexpected.is_empty(),
        "every observed status must be running or ready, saw {unexpected:?}"
    );
    assert_eq!(
        short_polls, 0,
        "every poll must have seen all 50 rows (a shorter read would make the \
         status assertion vacuous)"
    );
    Ok(())
}

/// Characterization: `fail_or_retry` with `expected = []` does not look at the
/// prior status, so a duplicate failure report for the same step consumes a
/// second retry. This is why the recovery sweep is leader-gated rather than
/// safe to run on every replica (see `recovery.rs`).
#[tokio::test]
async fn test_fail_or_retry_duplicate_reports_consume_budget() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    make_running_step_with_retry(&pool, job_id, "s", Some(2)).await?;

    let first = JobStepRepo::fail_or_retry(&pool, job_id, "s", "boom", &[], |_| 7, None).await?;
    let second =
        JobStepRepo::fail_or_retry(&pool, job_id, "s", "boom again", &[], |_| 7, None).await?;
    assert!(
        matches!(first, FailOutcome::RetryScheduled { attempt: 1, .. }),
        "got {first:?}"
    );
    assert!(
        matches!(second, FailOutcome::RetryScheduled { attempt: 2, .. }),
        "the second report is not rejected as a duplicate, got {second:?}"
    );

    let row = JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap();
    assert_eq!(row.retry_attempt, 2, "both reports consumed budget");
    let history = row.retry_history.as_array().unwrap();
    assert_eq!(history.len(), 3, "seed + one entry per report");
    assert_eq!(history[0], seed_history_entry());
    assert_eq!(history[1]["error"], "boom");
    assert_eq!(history[2]["error"], "boom again");
    Ok(())
}

/// A rejection that arrives after the step was already approved (and completed)
/// is not applied: the `[Suspended]` precondition fails and the row is untouched.
#[tokio::test]
async fn test_fail_or_retry_reject_after_approve_is_not_applied() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    make_running_step_with_retry(&pool, job_id, "s", Some(2)).await?;
    sqlx::query("UPDATE job_step SET status = 'completed' WHERE job_id = $1 AND step_name = 's'")
        .bind(job_id)
        .execute(&pool)
        .await?;
    let before = JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap();

    let outcome = JobStepRepo::fail_or_retry(
        &pool,
        job_id,
        "s",
        "rejected",
        &[StepStatus::Suspended],
        |_| 7,
        None,
    )
    .await?;
    assert_eq!(outcome, FailOutcome::NotApplied);

    let after = JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap();
    assert_eq!(after.status, "completed");
    assert_eq!(after.retry_attempt, before.retry_attempt);
    assert_eq!(after.retry_history, before.retry_history);
    assert_eq!(after.error_message, before.error_message);
    assert_eq!(after.output, before.output);
    assert_eq!(after.worker_id, before.worker_id);
    assert!(after.retry_at.is_none(), "no retry was scheduled");
    Ok(())
}

// ─── fail_placeholder_tx tests (loop output on a failed rollup) ──────────

/// `fail_placeholder_tx` persists the caller-supplied output column, not
/// just status/error_message — cascade.rs's R6 now builds the loop's output
/// array even on a failed rollup, and that array must survive the write
/// (spec §4/§12).
#[tokio::test]
async fn test_fail_placeholder_tx_persists_the_output_column() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "fail-placeholder").await?;
    let mut placeholder = make_step(job_id, "p", "running");
    placeholder.for_each_expr = Some("[1,2]".to_string());
    JobStepRepo::create_steps(&pool, &[placeholder]).await?;

    let output = serde_json::json!([{"n": 1}, null]);
    let mut tx = pool.begin().await?;
    let n = JobStepRepo::fail_placeholder_tx(&mut *tx, job_id, "p", "boom", &output).await?;
    assert_eq!(n, 1);
    tx.commit().await?;

    let row = JobStepRepo::get_step(&pool, job_id, "p").await?.unwrap();
    assert_eq!(row.status, "failed");
    assert_eq!(row.error_message.as_deref(), Some("boom"));
    assert_eq!(row.output, Some(output));

    Ok(())
}

/// `fail_placeholder_tx` only matches a `running` placeholder, same guard as
/// `complete_placeholder_tx`/`start_placeholder_tx` — a non-running row is
/// left untouched and the caller's cascade guard-miss retry kicks in.
#[tokio::test]
async fn test_fail_placeholder_tx_is_a_noop_outside_running_status() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = make_job(&pool, "fail-placeholder-noop").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "p", "pending")]).await?;

    let output = serde_json::json!([null]);
    let n = JobStepRepo::fail_placeholder_tx(&pool, job_id, "p", "boom", &output).await?;
    assert_eq!(n, 0);

    let row = JobStepRepo::get_step(&pool, job_id, "p").await?.unwrap();
    assert_eq!(row.status, "pending");
    assert!(row.output.is_none());

    Ok(())
}

/// Spec § 7.2: recovery fails a running step only while it is still the
/// claim it selected, so the selection must carry `started_at` next to
/// `worker_id`.
#[tokio::test]
async fn test_stale_step_info_carries_claim_started_at() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    JobStepRepo::create_steps(&pool, &[make_step(job_id, "s", "running")]).await?;
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "worker-stale-info",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;
    sqlx::query(
        "UPDATE job_step SET worker_id = $2, started_at = NOW() - INTERVAL '1 hour', \
         timeout_secs = 1 WHERE job_id = $1 AND step_name = 's'",
    )
    .bind(job_id)
    .bind(worker_id)
    .execute(&pool)
    .await?;
    let row = JobStepRepo::get_step(&pool, job_id, "s").await?.unwrap();
    assert!(row.started_at.is_some());

    let by_worker = JobStepRepo::get_running_steps_for_workers(&pool, &[worker_id]).await?;
    assert_eq!(by_worker.len(), 1);
    assert_eq!(by_worker[0].started_at, row.started_at);
    // F27: the claim identity recovery passes to `fail_or_retry`.
    assert_eq!(
        by_worker[0].claim(),
        Some(stroem_db::ClaimIdentity {
            worker_id,
            started_at: row.started_at.unwrap(),
        })
    );

    let timed_out = JobStepRepo::get_timed_out_steps(&pool).await?;
    let mine = timed_out.iter().find(|s| s.job_id == job_id).unwrap();
    assert_eq!(mine.started_at, row.started_at);
    assert_eq!(mine.claim(), by_worker[0].claim());
    Ok(())
}

/// A `for_each` step's `timeout` applies to each instance: the placeholder
/// row carries `timeout_secs` and runs for the whole loop, but it never times
/// out itself. An instance does.
#[tokio::test]
async fn test_timed_out_steps_skip_for_each_placeholders() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            make_step(job_id, "fan", "running"),
            make_step(job_id, "fan[0]", "running"),
        ],
    )
    .await?;
    sqlx::query(
        "UPDATE job_step SET timeout_secs = 60, started_at = NOW() - INTERVAL '1 hour' \
         WHERE job_id = $1",
    )
    .bind(job_id)
    .execute(&pool)
    .await?;
    sqlx::query(
        "UPDATE job_step SET for_each_expr = '[1]' WHERE job_id = $1 AND step_name = 'fan'",
    )
    .bind(job_id)
    .execute(&pool)
    .await?;
    sqlx::query(
        "UPDATE job_step SET loop_source = 'fan', loop_index = 0, loop_total = 1 \
         WHERE job_id = $1 AND step_name = 'fan[0]'",
    )
    .bind(job_id)
    .execute(&pool)
    .await?;

    let names: Vec<String> = JobStepRepo::get_timed_out_steps(&pool)
        .await?
        .into_iter()
        .filter(|s| s.job_id == job_id)
        .map(|s| s.step_name)
        .collect();
    assert_eq!(names, vec!["fan[0]".to_string()]);
    Ok(())
}

/// The recovery cleanup's selection: live `type: task` children whose parent
/// step is no longer `running`. Not selected: a child under a running step,
/// a terminal child, an `agent_tool` child.
#[tokio::test]
async fn test_orphaned_task_children() -> Result<()> {
    let pool = setup_db().await?;
    let parent = make_job(&pool, "parent").await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            make_step(parent, "timed-out", "failed"),
            make_step(parent, "live", "running"),
            make_step(parent, "agent", "failed"),
        ],
    )
    .await?;

    async fn child(
        pool: &PgPool,
        parent: Uuid,
        step: &str,
        source_type: &str,
        status: &str,
    ) -> Result<Uuid> {
        let id = make_job(pool, "child").await?;
        sqlx::query(
            "UPDATE job SET parent_job_id = $2, parent_step_name = $3, source_type = $4, \
             status = $5 WHERE job_id = $1",
        )
        .bind(id)
        .bind(parent)
        .bind(step)
        .bind(source_type)
        .bind(status)
        .execute(pool)
        .await?;
        Ok(id)
    }
    let orphan_pending = child(&pool, parent, "timed-out", "task", "pending").await?;
    let orphan_running = child(&pool, parent, "timed-out", "task", "running").await?;
    child(&pool, parent, "timed-out", "task", "completed").await?;
    child(&pool, parent, "live", "task", "running").await?;
    child(&pool, parent, "agent", "agent_tool", "running").await?;

    let mut found = JobRepo::list_orphaned_task_children(&pool, 100).await?;
    found.sort_by_key(|o| o.child_job_id);
    let mut expected = vec![orphan_pending, orphan_running];
    expected.sort();
    assert_eq!(
        found.iter().map(|o| o.child_job_id).collect::<Vec<_>>(),
        expected
    );
    for o in &found {
        assert_eq!(o.parent_job_id, parent);
        assert_eq!(o.parent_step_name, "timed-out");
        assert_eq!(o.parent_step_status, "failed");
    }
    assert_eq!(
        JobRepo::list_orphaned_task_children(&pool, 1).await?.len(),
        1,
        "bounded by the limit"
    );
    Ok(())
}

/// The selections for rows that are not running carry no claim: phase 2.5
/// (suspended) and phase 4 (ready) never pass an `expected_claim`.
#[tokio::test]
async fn test_stale_step_info_without_a_claim_for_suspended_and_ready_rows() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = make_job(&pool, "t").await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            make_step(job_id, "susp", "suspended"),
            make_step(job_id, "rdy", "ready"),
        ],
    )
    .await?;
    sqlx::query(
        "UPDATE job_step SET suspended_at = NOW() - INTERVAL '1 hour', timeout_secs = 1 \
         WHERE job_id = $1 AND step_name = 'susp'",
    )
    .bind(job_id)
    .execute(&pool)
    .await?;
    sqlx::query(
        "UPDATE job_step SET ready_at = NOW() - INTERVAL '1 hour' \
         WHERE job_id = $1 AND step_name = 'rdy'",
    )
    .bind(job_id)
    .execute(&pool)
    .await?;

    let suspended = JobStepRepo::get_timed_out_suspended_steps(&pool).await?;
    let susp = suspended.iter().find(|s| s.job_id == job_id).unwrap();
    assert_eq!((susp.worker_id, susp.started_at), (None, None));
    assert_eq!(susp.claim(), None);

    // No worker is registered, so the ready step is unmatched.
    let unmatched = JobStepRepo::get_unmatched_ready_steps(&pool, 1.0).await?;
    let rdy = unmatched.iter().find(|s| s.job_id == job_id).unwrap();
    assert_eq!(rdy.step_name, "rdy");
    assert_eq!(rdy.claim(), None);
    Ok(())
}
