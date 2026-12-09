use anyhow::Result;
use chrono::{Duration, Utc};
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use stroem_common::models::job::JobStatus;
use stroem_db::{
    JobRepo, JobStepRepo, NewJobStep, RefreshTokenRepo, Seed, TaskStateRepo, UserAuthLinkRepo,
    UserRepo, WorkerRepo, WorkspaceStateRepo,
};
use uuid::Uuid;

async fn setup_db() -> Result<PgPool> {
    Ok(stroem_test_support::test_pool().await)
}

#[tokio::test]
async fn test_create_and_get_job() -> Result<()> {
    let pool = setup_db().await?;

    // Create a job
    let job_id = JobRepo::create(
        &pool,
        "default",
        "test-task",
        "distributed",
        Some(serde_json::json!({"name": "test"})),
        "user",
        None,
        None,
        None,
    )
    .await?;

    // Retrieve it
    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("Job should exist");

    // Check fields
    assert_eq!(job.workspace, "default");
    assert_eq!(job.task_name, "test-task");
    assert_eq!(job.mode, "distributed");
    assert_eq!(job.status, "pending");
    assert_eq!(job.source_type, "user");
    assert_eq!(job.input, Some(serde_json::json!({"name": "test"})));

    Ok(())
}

#[tokio::test]
async fn test_list_jobs() -> Result<()> {
    let pool = setup_db().await?;

    // Create multiple jobs
    for i in 0..5 {
        JobRepo::create(
            &pool,
            "default",
            &format!("task-{}", i),
            "distributed",
            None,
            "api",
            None,
            None,
            None,
        )
        .await?;
    }

    // List with pagination
    let jobs = JobRepo::list(&pool, None, None, None, None, 3, 0).await?;
    assert_eq!(jobs.len(), 3);

    // List with offset
    let jobs = JobRepo::list(&pool, None, None, None, None, 3, 3).await?;
    assert_eq!(jobs.len(), 2);

    // List with workspace filter
    let jobs = JobRepo::list(&pool, Some("default"), None, None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 5);

    // List by task name — single match
    let jobs = JobRepo::list_by_task(&pool, "default", "task-0", None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].task_name, "task-0");

    // List by task name — nonexistent task
    let jobs = JobRepo::list_by_task(&pool, "default", "nope", None, None, 10, 0).await?;
    assert!(jobs.is_empty());

    // List by task name — wrong workspace
    let jobs = JobRepo::list_by_task(&pool, "other", "task-0", None, None, 10, 0).await?;
    assert!(jobs.is_empty());

    // List by task name — multiple jobs for same task, newest first
    for _ in 0..3 {
        JobRepo::create(
            &pool,
            "default",
            "task-0",
            "distributed",
            None,
            "api",
            None,
            None,
            None,
        )
        .await?;
    }
    let jobs = JobRepo::list_by_task(&pool, "default", "task-0", None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 4); // 1 original + 3 new
                               // Verify newest-first ordering
    for pair in jobs.windows(2) {
        assert!(pair[0].created_at >= pair[1].created_at);
    }

    // Pagination on list_by_task
    let page1 = JobRepo::list_by_task(&pool, "default", "task-0", None, None, 2, 0).await?;
    assert_eq!(page1.len(), 2);
    let page2 = JobRepo::list_by_task(&pool, "default", "task-0", None, None, 2, 2).await?;
    assert_eq!(page2.len(), 2);
    let page3 = JobRepo::list_by_task(&pool, "default", "task-0", None, None, 2, 4).await?;
    assert!(page3.is_empty());

    Ok(())
}

/// `JobRepo::list_children` orders `created_at DESC, job_id DESC` — the
/// child-history feed a `type: task` step's `child_jobs` DTO is built from
/// (`web/api/jobs.rs::get_job`). Covers both legs of the ordering: distinct
/// timestamps (the common case, one child per retry attempt over time) and a
/// tie on `created_at` (the id tiebreak, forced here by updating both rows to
/// the same timestamp — two real inserts a microsecond apart would never
/// exercise it).
#[tokio::test]
async fn test_list_children_orders_newest_first_with_id_tiebreak() -> Result<()> {
    let pool = setup_db().await?;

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

    // Distinct-timestamp leg: two real inserts, newest first.
    let child1 = JobRepo::create_with_parent(
        &pool,
        "default",
        "child-task",
        "distributed",
        None,
        "task",
        None,
        Some(parent_id),
        Some("run"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    let child2 = JobRepo::create_with_parent(
        &pool,
        "default",
        "child-task",
        "distributed",
        None,
        "task",
        None,
        Some(parent_id),
        Some("run"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    let children = JobRepo::list_children(&pool, parent_id).await?;
    assert_eq!(children.len(), 2);
    assert!(
        children[0].created_at >= children[1].created_at,
        "{children:?}"
    );
    // With no forced tie, `created_at` alone already orders them; the second
    // insert (child2) must come first.
    assert_eq!(children[0].job_id, child2);
    assert_eq!(children[1].job_id, child1);

    // Id-tiebreak leg: force both rows to the exact same `created_at` and
    // confirm the order flips to `job_id DESC`.
    let tied_at = chrono::Utc::now();
    sqlx::query("UPDATE job SET created_at = $1 WHERE job_id IN ($2, $3)")
        .bind(tied_at)
        .bind(child1)
        .bind(child2)
        .execute(&pool)
        .await?;

    let expected_first = child1.max(child2);
    let expected_second = child1.min(child2);
    let children = JobRepo::list_children(&pool, parent_id).await?;
    assert_eq!(children.len(), 2);
    assert_eq!(
        children[0].created_at, children[1].created_at,
        "{children:?}"
    );
    assert_eq!(
        children[0].job_id, expected_first,
        "on a tied created_at, job_id DESC must break the tie: {children:?}"
    );
    assert_eq!(children[1].job_id, expected_second, "{children:?}");

    Ok(())
}

#[tokio::test]
async fn test_create_steps_and_claim() -> Result<()> {
    let pool = setup_db().await?;

    // Register a worker
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "test-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    // Create a job
    let job_id = JobRepo::create(
        &pool,
        "default",
        "test-task",
        "distributed",
        None,
        "user",
        None,
        None,
        None,
    )
    .await?;

    // Create steps
    let steps = vec![
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "step1".to_string(),
            action_name: "action1".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: Some(serde_json::json!({"script": "echo hello"})),
            input: None,
            status: "ready".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "step2".to_string(),
            action_name: "action2".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: Some(serde_json::json!({"script": "echo world"})),
            input: None,
            status: "pending".to_string(),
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
        },
    ];

    JobStepRepo::create_steps(&pool, &steps).await?;

    // Verify ready_at is set for ready steps and NULL for pending steps
    let ready_at_rows: Vec<(String, Option<chrono::DateTime<chrono::Utc>>)> = sqlx::query_as(
        "SELECT step_name, ready_at FROM job_step WHERE job_id = $1 ORDER BY step_name",
    )
    .bind(job_id)
    .fetch_all(&pool)
    .await?;

    for (name, ready_at) in &ready_at_rows {
        let step = steps.iter().find(|s| s.step_name == *name).unwrap();
        if step.status == "ready" {
            assert!(
                ready_at.is_some(),
                "ready_at should be set for ready step '{}'",
                name
            );
        } else {
            assert!(
                ready_at.is_none(),
                "ready_at should be NULL for pending step '{}'",
                name
            );
        }
    }

    // Claim a ready step
    let claimed =
        JobStepRepo::claim_ready_step(&pool, &["script".to_string()], &[], false, worker_id)
            .await?
            .expect("Should claim a step");

    assert_eq!(claimed.step_name, "step1");
    assert_eq!(claimed.status, "running");
    assert_eq!(claimed.worker_id, Some(worker_id));

    // Try to claim again - should get None (no more ready steps)
    let claimed_again =
        JobStepRepo::claim_ready_step(&pool, &["script".to_string()], &[], false, worker_id)
            .await?;
    assert!(claimed_again.is_none());

    Ok(())
}

#[tokio::test]
async fn test_claim_concurrency() -> Result<()> {
    let pool = setup_db().await?;

    // Create a job with multiple ready steps
    let job_id = JobRepo::create(
        &pool,
        "default",
        "concurrent-test",
        "distributed",
        None,
        "user",
        None,
        None,
        None,
    )
    .await?;

    let mut steps = Vec::new();
    for i in 0..10 {
        steps.push(NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: format!("step{}", i),
            action_name: "test-action".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: Some(serde_json::json!({"script": "echo test"})),
            input: None,
            status: "ready".to_string(),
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
        });
    }

    JobStepRepo::create_steps(&pool, &steps).await?;

    // Spawn multiple concurrent claims
    let mut handles = Vec::new();
    for i in 0..10 {
        let pool_clone = pool.clone();
        let worker_id = Uuid::new_v4();
        let handle = tokio::spawn(async move {
            // Register worker first
            WorkerRepo::register(
                &pool_clone,
                worker_id,
                &format!("worker-{}", i),
                &["script".to_string()],
                &[],
                false,
                None,
            )
            .await
            .unwrap();

            // Try to claim
            JobStepRepo::claim_ready_step(
                &pool_clone,
                &["script".to_string()],
                &[],
                false,
                worker_id,
            )
            .await
        });
        handles.push(handle);
    }

    // Wait for all claims
    let mut claimed_count = 0;
    let mut claimed_steps = Vec::new();
    for handle in handles {
        if let Ok(Ok(Some(step))) = handle.await {
            claimed_count += 1;
            claimed_steps.push(step.step_name.clone());
        }
    }

    // Verify exactly 10 steps were claimed (no double claims)
    assert_eq!(claimed_count, 10);

    // Verify no duplicates
    claimed_steps.sort();
    claimed_steps.dedup();
    assert_eq!(claimed_steps.len(), 10);

    Ok(())
}

#[tokio::test]
async fn test_step_lifecycle() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "lifecycle-test",
        "distributed",
        None,
        "user",
        None,
        None,
        None,
    )
    .await?;

    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "test-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    // Create a ready step
    let steps = vec![NewJobStep {
        action_ref: None,
        task_workspace: None,
        task_ref: None,
        task_revision: None,
        ref_template: None,
        job_id,
        step_name: "test-step".to_string(),
        action_name: "test-action".to_string(),
        action_type: "script".to_string(),
        action_image: None,
        action_spec: Some(serde_json::json!({"script": "echo test"})),
        input: None,
        status: "ready".to_string(),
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
    }];

    JobStepRepo::create_steps(&pool, &steps).await?;

    // Mark running
    JobStepRepo::mark_running(&pool, job_id, "test-step", worker_id).await?;

    let step = JobStepRepo::get_steps_for_job(&pool, job_id)
        .await?
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(step.status, "running");
    assert!(step.started_at.is_some());

    // Mark completed
    JobStepRepo::mark_completed(
        &pool,
        job_id,
        "test-step",
        Some(serde_json::json!({"result": "success"})),
    )
    .await?;

    let step = JobStepRepo::get_steps_for_job(&pool, job_id)
        .await?
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(step.status, "completed");
    assert!(step.completed_at.is_some());
    assert_eq!(step.output, Some(serde_json::json!({"result": "success"})));

    Ok(())
}

#[tokio::test]
async fn test_update_input() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "input-test",
        "distributed",
        None,
        "user",
        None,
        None,
        None,
    )
    .await?;

    let steps = vec![NewJobStep {
        action_ref: None,
        task_workspace: None,
        task_ref: None,
        task_revision: None,
        ref_template: None,
        job_id,
        step_name: "render-step".to_string(),
        action_name: "action1".to_string(),
        action_type: "script".to_string(),
        action_image: None,
        action_spec: None,
        input: None,
        status: "ready".to_string(),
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
    }];
    JobStepRepo::create_steps(&pool, &steps).await?;

    // Input should be null initially
    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert!(steps[0].input.is_none());

    // Update input
    let rendered = serde_json::json!({"greeting": "hello world"});
    JobStepRepo::update_input(&pool, job_id, "render-step", Some(rendered.clone())).await?;

    // Verify input was persisted
    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert_eq!(steps[0].input, Some(rendered));

    Ok(())
}

#[tokio::test]
async fn test_worker_register_and_heartbeat() -> Result<()> {
    let pool = setup_db().await?;

    let worker_id = Uuid::new_v4();
    let tags = vec!["script".to_string(), "docker".to_string()];

    // Register
    WorkerRepo::register(&pool, worker_id, "test-worker", &tags, &[], false, None).await?;

    // Get
    let worker = WorkerRepo::get(&pool, worker_id)
        .await?
        .expect("Worker should exist");
    assert_eq!(worker.name, "test-worker");
    assert_eq!(worker.status, "active");

    let first_heartbeat = worker.last_heartbeat;

    // Wait a bit
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    // Heartbeat
    WorkerRepo::heartbeat(&pool, worker_id).await?;

    // Verify heartbeat updated
    let worker_after = WorkerRepo::get(&pool, worker_id)
        .await?
        .expect("Worker should exist");
    assert!(worker_after.last_heartbeat > first_heartbeat);

    Ok(())
}

#[tokio::test]
async fn test_all_steps_terminal() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "terminal-test",
        "distributed",
        None,
        "user",
        None,
        None,
        None,
    )
    .await?;

    let steps = vec![
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "step1".to_string(),
            action_name: "action1".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "step2".to_string(),
            action_name: "action2".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "pending".to_string(),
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
        },
    ];

    JobStepRepo::create_steps(&pool, &steps).await?;

    // Not all terminal yet
    let all_terminal = JobStepRepo::all_steps_terminal(&pool, job_id).await?;
    assert!(!all_terminal);

    // Complete both
    JobStepRepo::mark_completed(&pool, job_id, "step1", None).await?;
    JobStepRepo::mark_completed(&pool, job_id, "step2", None).await?;

    // Now all terminal
    let all_terminal = JobStepRepo::all_steps_terminal(&pool, job_id).await?;
    assert!(all_terminal);

    Ok(())
}

#[tokio::test]
async fn test_any_step_failed() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "failure-test",
        "distributed",
        None,
        "user",
        None,
        None,
        None,
    )
    .await?;

    let steps = vec![
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "step1".to_string(),
            action_name: "action1".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "step2".to_string(),
            action_name: "action2".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
    ];

    JobStepRepo::create_steps(&pool, &steps).await?;

    // No failures yet
    let any_failed = JobStepRepo::any_step_failed(&pool, job_id).await?;
    assert!(!any_failed);

    // Fail one step
    JobStepRepo::mark_failed(&pool, job_id, "step1", "Something went wrong").await?;

    // Now there's a failure
    let any_failed = JobStepRepo::any_step_failed(&pool, job_id).await?;
    assert!(any_failed);

    Ok(())
}

#[tokio::test]
async fn test_mark_failed_stores_error() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "error-test",
        "distributed",
        None,
        "user",
        None,
        None,
        None,
    )
    .await?;

    let steps = vec![NewJobStep {
        action_ref: None,
        task_workspace: None,
        task_ref: None,
        task_revision: None,
        ref_template: None,
        job_id,
        step_name: "fail-step".to_string(),
        action_name: "action1".to_string(),
        action_type: "script".to_string(),
        action_image: None,
        action_spec: None,
        input: None,
        status: "ready".to_string(),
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
    }];
    JobStepRepo::create_steps(&pool, &steps).await?;

    // Mark as failed with error message
    JobStepRepo::mark_failed(&pool, job_id, "fail-step", "Process exited with code 127").await?;

    // Verify error_message and status
    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    let step = &steps[0];
    assert_eq!(step.status, "failed");
    assert_eq!(
        step.error_message.as_deref(),
        Some("Process exited with code 127")
    );
    assert!(step.completed_at.is_some());

    Ok(())
}

#[tokio::test]
async fn test_job_status_transitions() -> Result<()> {
    let pool = setup_db().await?;

    // Create job -> pending
    let job_id = JobRepo::create(
        &pool,
        "default",
        "transition-test",
        "distributed",
        Some(serde_json::json!({"key": "value"})),
        "user",
        None,
        None,
        None,
    )
    .await?;

    let job = JobRepo::get(&pool, job_id).await?.unwrap();
    assert_eq!(job.status, "pending");
    assert!(job.started_at.is_none());
    assert!(job.completed_at.is_none());

    // Mark running
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "test-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;
    JobRepo::mark_running(&pool, job_id, worker_id).await?;

    let job = JobRepo::get(&pool, job_id).await?.unwrap();
    assert_eq!(job.status, "running");
    assert!(job.started_at.is_some());
    assert_eq!(job.worker_id, Some(worker_id));

    // Mark completed
    JobRepo::mark_completed(&pool, job_id, Some(serde_json::json!({"result": "ok"}))).await?;

    let job = JobRepo::get(&pool, job_id).await?.unwrap();
    assert_eq!(job.status, "completed");
    assert!(job.completed_at.is_some());
    assert_eq!(job.output, Some(serde_json::json!({"result": "ok"})));

    // Test failed path
    let job_id2 = JobRepo::create(
        &pool,
        "default",
        "transition-test-2",
        "distributed",
        None,
        "user",
        None,
        None,
        None,
    )
    .await?;

    JobRepo::mark_failed(&pool, job_id2).await?;

    let job = JobRepo::get(&pool, job_id2).await?.unwrap();
    assert_eq!(job.status, "failed");
    assert!(job.completed_at.is_some());

    Ok(())
}

#[tokio::test]
async fn test_claim_with_capability_filter() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "cap-test",
        "distributed",
        None,
        "user",
        None,
        None,
        None,
    )
    .await?;

    // Create steps with different action_types
    let steps = vec![
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "script-step".to_string(),
            action_name: "script-action".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "docker-step".to_string(),
            action_name: "docker-action".to_string(),
            action_type: "docker".to_string(),
            action_image: Some("alpine:latest".to_string()),
            action_spec: None,
            input: None,
            status: "ready".to_string(),
            required_ability: "docker".to_string(),
            required_tags: vec![],
            runner: "none".to_string(),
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
        },
    ];
    JobStepRepo::create_steps(&pool, &steps).await?;

    // Worker with only "script" capability
    let script_worker = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        script_worker,
        "script-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let claimed =
        JobStepRepo::claim_ready_step(&pool, &["script".to_string()], &[], false, script_worker)
            .await?;
    let claimed = claimed.unwrap();
    assert_eq!(claimed.step_name, "script-step");
    assert_eq!(claimed.action_type, "script");

    // Worker with only "docker" capability
    let docker_worker = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        docker_worker,
        "docker-worker",
        &["docker".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let claimed =
        JobStepRepo::claim_ready_step(&pool, &["docker".to_string()], &[], false, docker_worker)
            .await?;
    let claimed = claimed.unwrap();
    assert_eq!(claimed.step_name, "docker-step");
    assert_eq!(claimed.action_type, "docker");

    // No more steps for either type
    let nothing =
        JobStepRepo::claim_ready_step(&pool, &["script".to_string()], &[], false, script_worker)
            .await?;
    assert!(nothing.is_none());

    Ok(())
}

// ─── Tag containment edge-case claim tests ────────────────────────────

#[tokio::test]
async fn test_claim_superset_worker_tags_can_claim_subset_step() -> Result<()> {
    let pool = setup_db().await?;

    // Worker has a superset of tags: ["script", "docker", "gpu"]
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "gpu-worker",
        &[
            "script".to_string(),
            "docker".to_string(),
            "gpu".to_string(),
        ],
        &[],
        false,
        None,
    )
    .await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "superset-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Step only requires "docker" — a strict subset of the worker's tags
    JobStepRepo::create_steps(
        &pool,
        &[NewJobStep {
            job_id,
            step_name: "docker-only".to_string(),
            action_name: "build".to_string(),
            action_type: "docker".to_string(),
            action_image: Some("alpine:latest".to_string()),
            status: "ready".to_string(),
            required_ability: "docker".to_string(),
            runner: "none".to_string(),
            ..Default::default()
        }],
    )
    .await?;

    // A superset worker must be able to claim a subset-tagged step
    let claimed = JobStepRepo::claim_ready_step(
        &pool,
        &[
            "script".to_string(),
            "docker".to_string(),
            "gpu".to_string(),
        ],
        &[],
        false,
        worker_id,
    )
    .await?;

    let claimed = claimed.expect("Superset worker should claim subset-tagged step");
    assert_eq!(claimed.step_name, "docker-only");
    assert_eq!(claimed.status, "running");
    assert_eq!(claimed.worker_id, Some(worker_id));

    Ok(())
}

#[tokio::test]
async fn test_claim_empty_worker_tags_cannot_claim_tagged_step() -> Result<()> {
    let pool = setup_db().await?;

    // Post-042 affinity: a worker with tags=[] fails the subset check
    // for any step that requests a tag, so it can't accidentally pick
    // up work reserved for tagged workers.
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "tagless-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "empty-tags-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    JobStepRepo::create_steps(
        &pool,
        &[NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "needs-gpu".to_string(),
            action_name: "run".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: Some(serde_json::json!({"script": "echo hi"})),
            input: None,
            status: "ready".to_string(),
            required_ability: "script".to_string(),
            required_tags: vec!["gpu".to_string()],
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
        }],
    )
    .await?;

    let claimed =
        JobStepRepo::claim_ready_step(&pool, &["script".to_string()], &[], false, worker_id)
            .await?;
    assert!(
        claimed.is_none(),
        "Empty-tag worker must not claim a step that requires a tag"
    );

    Ok(())
}

#[tokio::test]
async fn test_claim_empty_required_tags_claimable_by_any_worker() -> Result<()> {
    let pool = setup_db().await?;

    // Worker has only "script"
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "script-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "no-tags-step-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Step has no required tags — the empty set is a subset of every set
    JobStepRepo::create_steps(
        &pool,
        &[NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "untagged-step".to_string(),
            action_name: "anything".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: Some(serde_json::json!({"script": "echo ok"})),
            input: None,
            status: "ready".to_string(),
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
        }],
    )
    .await?;

    // Any worker (regardless of its tags) should be able to claim a step with no required tags
    let claimed =
        JobStepRepo::claim_ready_step(&pool, &["script".to_string()], &[], false, worker_id)
            .await?;
    let claimed = claimed.expect("Any worker should claim a step with empty required_tags");
    assert_eq!(claimed.step_name, "untagged-step");
    assert_eq!(claimed.status, "running");

    Ok(())
}

/// Post-migration-042 semantics: capabilities and tags are two axes.
/// A step needing ability=docker + tag=gpu is claimed only by a docker-
/// capable worker whose tags are a SUPERSET of the step's tags (affinity).
/// A gpu-tagged worker matches a gpu-requesting step; an untagged worker
/// does NOT (this is the 042 flip — under 041 an untagged worker also
/// matched).
#[tokio::test]
async fn test_claim_multi_tag_step_requires_all_tags() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "multi-tag-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Step: docker action explicitly requesting the "gpu" tag.
    JobStepRepo::create_steps(
        &pool,
        &[NewJobStep {
            job_id,
            step_name: "gpu-docker-step".to_string(),
            action_name: "train".to_string(),
            action_type: "docker".to_string(),
            action_image: Some("pytorch/pytorch:latest".to_string()),
            input: None,
            status: "ready".to_string(),
            required_ability: "docker".to_string(),
            required_tags: vec!["gpu".to_string()],
            runner: "none".to_string(),
            ..Default::default()
        }],
    )
    .await?;

    // Worker A: docker-capable but has no `docker` capability. Should not
    // reach the step because ability check fails.
    let worker_a = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_a,
        "script-only-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;
    let claimed_a =
        JobStepRepo::claim_ready_step(&pool, &["script".to_string()], &[], false, worker_a).await?;
    assert!(
        claimed_a.is_none(),
        "Worker without docker capability must not claim a docker step"
    );

    // Worker B: docker-capable, tagged with "gpu". Should reach the step
    // (affinity holds: step's ["gpu"] ⊆ worker's ["gpu"]).
    let worker_b = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_b,
        "gpu-docker-worker",
        &["docker".to_string()],
        &["gpu".to_string()],
        false,
        None,
    )
    .await?;
    let claimed_b = JobStepRepo::claim_ready_step(
        &pool,
        &["docker".to_string()],
        &["gpu".to_string()],
        false,
        worker_b,
    )
    .await?;
    let claimed_b = claimed_b.expect("gpu-tagged worker should claim the gpu-requesting step");
    assert_eq!(claimed_b.step_name, "gpu-docker-step");
    assert_eq!(claimed_b.status, "running");
    assert_eq!(claimed_b.worker_id, Some(worker_b));

    Ok(())
}

#[tokio::test]
async fn test_claim_skips_non_matching_step_claims_matching() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "skip-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Two steps in the same job: one needs "kubernetes", one needs "script"
    JobStepRepo::create_steps(
        &pool,
        &[
            NewJobStep {
                job_id,
                step_name: "k8s-step".to_string(),
                action_name: "deploy".to_string(),
                action_type: "script".to_string(),
                action_spec: Some(serde_json::json!({"script": "kubectl apply -f ."})),
                status: "ready".to_string(),
                // Under the post-041 model this is now the correct axis:
                // the k8s step needs the "kubernetes" ability, which a
                // script-only worker doesn't have.
                required_ability: "kubernetes".to_string(),
                runner: "local".to_string(),
                ..Default::default()
            },
            NewJobStep {
                job_id,
                step_name: "script-step".to_string(),
                action_name: "greet".to_string(),
                action_type: "script".to_string(),
                action_spec: Some(serde_json::json!({"script": "echo hello"})),
                status: "ready".to_string(),
                required_ability: "script".to_string(),
                runner: "local".to_string(),
                ..Default::default()
            },
        ],
    )
    .await?;

    // Worker only has "script" — must skip "k8s-step" and claim "script-step"
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "script-only-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let claimed =
        JobStepRepo::claim_ready_step(&pool, &["script".to_string()], &[], false, worker_id)
            .await?;
    let claimed = claimed.expect("Worker should claim the matching step");
    assert_eq!(
        claimed.step_name, "script-step",
        "Worker with 'script' tag should skip 'k8s-step' and claim 'script-step'"
    );
    assert_eq!(claimed.status, "running");

    Ok(())
}

#[tokio::test]
async fn test_claim_task_type_never_claimed() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "task-type-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Step is action_type "task" with no required tags and status "ready"
    JobStepRepo::create_steps(
        &pool,
        &[NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "sub-task".to_string(),
            action_name: "child-task".to_string(),
            action_type: "task".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
            required_ability: "script".to_string(),
            required_tags: vec![],
            runner: "none".to_string(),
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
        }],
    )
    .await?;

    // Worker has the most permissive tags possible — still must not claim a "task" step
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "omnipotent-worker",
        &[
            "script".to_string(),
            "docker".to_string(),
            "kubernetes".to_string(),
        ],
        &[],
        false,
        None,
    )
    .await?;

    let claimed = JobStepRepo::claim_ready_step(
        &pool,
        &[
            "script".to_string(),
            "docker".to_string(),
            "kubernetes".to_string(),
        ],
        &[],
        false,
        worker_id,
    )
    .await?;

    assert!(
        claimed.is_none(),
        "Steps with action_type 'task' must never be claimed by workers (server-dispatched only)"
    );

    Ok(())
}

// ─── Worker list tests ────────────────────────────────────────────────

#[tokio::test]
async fn test_worker_list() -> Result<()> {
    let pool = setup_db().await?;

    // Register two workers with different tags
    let w1 = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        w1,
        "worker-alpha",
        &["script".to_string(), "docker".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let w2 = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        w2,
        "worker-beta",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    // List all workers
    let workers = WorkerRepo::list(&pool, 50, 0).await?;
    assert_eq!(workers.len(), 2);

    // Verify both workers present with correct capabilities. Under the
    // post-042 model, the ability tokens (script/docker/...) live on
    // `capabilities`, and `tags` is the affinity axis (empty when no
    // routing preference is desired; pair with `exclusive: true` for
    // reserved workers).
    let alpha = workers.iter().find(|w| w.name == "worker-alpha").unwrap();
    assert_eq!(alpha.status, "active");
    let alpha_caps: Vec<String> = serde_json::from_value(alpha.capabilities.clone())?;
    assert!(alpha_caps.contains(&"script".to_string()));
    assert!(alpha_caps.contains(&"docker".to_string()));

    let beta = workers.iter().find(|w| w.name == "worker-beta").unwrap();
    assert_eq!(beta.status, "active");
    let beta_caps: Vec<String> = serde_json::from_value(beta.capabilities.clone())?;
    assert_eq!(beta_caps, vec!["script".to_string()]);

    // Test pagination
    let page1 = WorkerRepo::list(&pool, 1, 0).await?;
    assert_eq!(page1.len(), 1);

    let page2 = WorkerRepo::list(&pool, 1, 1).await?;
    assert_eq!(page2.len(), 1);

    let page3 = WorkerRepo::list(&pool, 1, 2).await?;
    assert_eq!(page3.len(), 0);

    Ok(())
}

// ─── User repo tests ──────────────────────────────────────────────────

#[tokio::test]
async fn test_create_user_and_get_by_email() -> Result<()> {
    let pool = setup_db().await?;

    let user_id = Uuid::new_v4();
    UserRepo::create(
        &pool,
        user_id,
        "alice@example.com",
        Some("$argon2id$hashed"),
        Some("Alice"),
    )
    .await?;

    let user = UserRepo::get_by_email(&pool, "alice@example.com")
        .await?
        .expect("User should exist");
    assert_eq!(user.user_id, user_id);
    assert_eq!(user.email, "alice@example.com");
    assert_eq!(user.name.as_deref(), Some("Alice"));
    assert_eq!(user.password_hash.as_deref(), Some("$argon2id$hashed"));

    Ok(())
}

#[tokio::test]
async fn test_get_user_by_id() -> Result<()> {
    let pool = setup_db().await?;

    let user_id = Uuid::new_v4();
    UserRepo::create(&pool, user_id, "bob@example.com", None, None).await?;

    let user = UserRepo::get_by_id(&pool, user_id)
        .await?
        .expect("User should exist");
    assert_eq!(user.email, "bob@example.com");
    assert!(user.password_hash.is_none());

    Ok(())
}

#[tokio::test]
async fn test_get_nonexistent_user() -> Result<()> {
    let pool = setup_db().await?;

    let result = UserRepo::get_by_email(&pool, "nobody@example.com").await?;
    assert!(result.is_none());

    let result = UserRepo::get_by_id(&pool, Uuid::new_v4()).await?;
    assert!(result.is_none());

    Ok(())
}

#[tokio::test]
async fn test_duplicate_email_fails() -> Result<()> {
    let pool = setup_db().await?;

    UserRepo::create(&pool, Uuid::new_v4(), "dup@example.com", None, None).await?;
    let result = UserRepo::create(&pool, Uuid::new_v4(), "dup@example.com", None, None).await;
    assert!(result.is_err());

    Ok(())
}

// ─── Refresh token repo tests ─────────────────────────────────────────

#[tokio::test]
async fn test_create_and_get_refresh_token() -> Result<()> {
    let pool = setup_db().await?;

    let user_id = Uuid::new_v4();
    UserRepo::create(&pool, user_id, "token@example.com", None, None).await?;

    let expires_at = Utc::now() + Duration::days(30);
    RefreshTokenRepo::create(&pool, "hash123", user_id, expires_at).await?;

    let row = RefreshTokenRepo::get_by_hash(&pool, "hash123")
        .await?
        .expect("Token should exist");
    assert_eq!(row.user_id, user_id);
    assert_eq!(row.token_hash, "hash123");

    Ok(())
}

#[tokio::test]
async fn test_delete_refresh_token() -> Result<()> {
    let pool = setup_db().await?;

    let user_id = Uuid::new_v4();
    UserRepo::create(&pool, user_id, "del@example.com", None, None).await?;

    let expires_at = Utc::now() + Duration::days(30);
    RefreshTokenRepo::create(&pool, "delhash", user_id, expires_at).await?;

    RefreshTokenRepo::delete(&pool, "delhash").await?;
    let result = RefreshTokenRepo::get_by_hash(&pool, "delhash").await?;
    assert!(result.is_none());

    Ok(())
}

#[tokio::test]
async fn test_delete_all_tokens_for_user() -> Result<()> {
    let pool = setup_db().await?;

    let user_id = Uuid::new_v4();
    UserRepo::create(&pool, user_id, "alltoken@example.com", None, None).await?;

    let expires_at = Utc::now() + Duration::days(30);
    RefreshTokenRepo::create(&pool, "tok1", user_id, expires_at).await?;
    RefreshTokenRepo::create(&pool, "tok2", user_id, expires_at).await?;

    RefreshTokenRepo::delete_all_for_user(&pool, user_id).await?;

    assert!(RefreshTokenRepo::get_by_hash(&pool, "tok1")
        .await?
        .is_none());
    assert!(RefreshTokenRepo::get_by_hash(&pool, "tok2")
        .await?
        .is_none());

    Ok(())
}

// ─── User list tests ─────────────────────────────────────────────────

#[tokio::test]
async fn test_user_list() -> Result<()> {
    let pool = setup_db().await?;

    // Empty list on fresh DB
    let empty = UserRepo::list(&pool, 50, 0).await?;
    assert!(empty.is_empty());

    // Insert in a deliberately-mixed order (alphabetically neither the
    // insert order nor its reverse) with mixed casing so we can verify
    // the case-insensitive alphabetical sort — `Charlie` should sort
    // between `bob` and `dan`, not after all of them.
    let inserts = [
        ("dan@example.com", true),
        ("alice@example.com", false),
        ("Charlie@example.com", true),
        ("bob@example.com", false),
        ("eve@example.com", true),
    ];
    for (email, has_password) in inserts {
        UserRepo::create(
            &pool,
            Uuid::new_v4(),
            email,
            if has_password {
                Some("$argon2id$hashed")
            } else {
                None
            },
            Some(email.split('@').next().unwrap()),
        )
        .await?;
    }

    // List all: alphabetical by email, case-insensitive.
    let users = UserRepo::list(&pool, 50, 0).await?;
    assert_eq!(users.len(), 5);
    let emails: Vec<_> = users.iter().map(|u| u.email.as_str()).collect();
    assert_eq!(
        emails,
        vec![
            "alice@example.com",
            "bob@example.com",
            "Charlie@example.com",
            "dan@example.com",
            "eve@example.com",
        ]
    );

    // Pagination
    let page1 = UserRepo::list(&pool, 2, 0).await?;
    assert_eq!(page1.len(), 2);
    assert_eq!(page1[0].email, "alice@example.com");

    let page2 = UserRepo::list(&pool, 2, 2).await?;
    assert_eq!(page2.len(), 2);
    assert_eq!(page2[0].email, "Charlie@example.com");

    let page3 = UserRepo::list(&pool, 2, 4).await?;
    assert_eq!(page3.len(), 1);
    assert_eq!(page3[0].email, "eve@example.com");

    let empty = UserRepo::list(&pool, 2, 6).await?;
    assert!(empty.is_empty());

    Ok(())
}

// ─── User last login tests ──────────────────────────────────────────

#[tokio::test]
async fn test_user_touch_last_login() -> Result<()> {
    let pool = setup_db().await?;

    let uid = Uuid::new_v4();
    UserRepo::create(
        &pool,
        uid,
        "login@example.com",
        Some("$argon2id$hashed"),
        None,
    )
    .await?;

    // Initially null
    let user = UserRepo::get_by_id(&pool, uid).await?.unwrap();
    assert!(user.last_login_at.is_none());

    // Touch
    UserRepo::touch_last_login(&pool, uid).await?;
    let user = UserRepo::get_by_id(&pool, uid).await?.unwrap();
    assert!(user.last_login_at.is_some());
    let first_login = user.last_login_at.unwrap();

    // Touch again — timestamp should advance
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    UserRepo::touch_last_login(&pool, uid).await?;
    let user = UserRepo::get_by_id(&pool, uid).await?.unwrap();
    assert!(user.last_login_at.unwrap() > first_login);

    Ok(())
}

// ─── User auth link batch tests ──────────────────────────────────────

#[tokio::test]
async fn test_auth_link_list_by_user_ids() -> Result<()> {
    let pool = setup_db().await?;

    let u1 = Uuid::new_v4();
    let u2 = Uuid::new_v4();
    let u3 = Uuid::new_v4();
    UserRepo::create(&pool, u1, "a@example.com", None, None).await?;
    UserRepo::create(&pool, u2, "b@example.com", None, None).await?;
    UserRepo::create(&pool, u3, "c@example.com", None, None).await?;

    // u1 has two auth links, u2 has one, u3 has none
    UserAuthLinkRepo::create(&pool, u1, "google", "ext1").await?;
    UserAuthLinkRepo::create(&pool, u1, "github", "ext2").await?;
    UserAuthLinkRepo::create(&pool, u2, "google", "ext3").await?;

    // Batch query for u1 and u2
    let links = UserAuthLinkRepo::list_by_user_ids(&pool, &[u1, u2]).await?;
    assert_eq!(links.len(), 3);

    // Only u1
    let links = UserAuthLinkRepo::list_by_user_ids(&pool, &[u1]).await?;
    assert_eq!(links.len(), 2);

    // u3 has no links
    let links = UserAuthLinkRepo::list_by_user_ids(&pool, &[u3]).await?;
    assert!(links.is_empty());

    // Empty input
    let links = UserAuthLinkRepo::list_by_user_ids(&pool, &[]).await?;
    assert!(links.is_empty());

    Ok(())
}

#[tokio::test]
async fn test_user_list_with_auth_links() -> Result<()> {
    let pool = setup_db().await?;

    // User with password + OIDC
    let u1 = Uuid::new_v4();
    UserRepo::create(
        &pool,
        u1,
        "both@example.com",
        Some("$argon2id$hash"),
        Some("Both"),
    )
    .await?;
    UserAuthLinkRepo::create(&pool, u1, "google", "g1").await?;

    // User with OIDC only (no password)
    let u2 = Uuid::new_v4();
    UserRepo::create(&pool, u2, "oidc@example.com", None, Some("OIDC Only")).await?;
    UserAuthLinkRepo::create(&pool, u2, "github", "gh1").await?;

    // User with password only (no OIDC)
    let u3 = Uuid::new_v4();
    UserRepo::create(
        &pool,
        u3,
        "pass@example.com",
        Some("$argon2id$hash"),
        Some("Password Only"),
    )
    .await?;

    // List users and their auth links together (simulates what the API handler does)
    let users = UserRepo::list(&pool, 50, 0).await?;
    let user_ids: Vec<Uuid> = users.iter().map(|u| u.user_id).collect();
    let links = UserAuthLinkRepo::list_by_user_ids(&pool, &user_ids).await?;

    assert_eq!(users.len(), 3);
    assert_eq!(links.len(), 2); // u1 has 1 link, u2 has 1 link, u3 has 0

    // Verify u1 (both) has password and an auth link
    let u1_row = users.iter().find(|u| u.user_id == u1).unwrap();
    assert!(u1_row.password_hash.is_some());
    let u1_links: Vec<&str> = links
        .iter()
        .filter(|l| l.user_id == u1)
        .map(|l| l.provider_id.as_str())
        .collect();
    assert_eq!(u1_links, vec!["google"]);

    // Verify u2 (OIDC only) has no password but has auth link
    let u2_row = users.iter().find(|u| u.user_id == u2).unwrap();
    assert!(u2_row.password_hash.is_none());
    let u2_links: Vec<&str> = links
        .iter()
        .filter(|l| l.user_id == u2)
        .map(|l| l.provider_id.as_str())
        .collect();
    assert_eq!(u2_links, vec!["github"]);

    // Verify u3 (password only) has password but no auth link
    let u3_row = users.iter().find(|u| u.user_id == u3).unwrap();
    assert!(u3_row.password_hash.is_some());
    let u3_links: Vec<&str> = links
        .iter()
        .filter(|l| l.user_id == u3)
        .map(|l| l.provider_id.as_str())
        .collect();
    assert!(u3_links.is_empty());

    Ok(())
}

#[tokio::test]
async fn test_expired_token_still_retrievable() -> Result<()> {
    let pool = setup_db().await?;

    let user_id = Uuid::new_v4();
    UserRepo::create(&pool, user_id, "expired@example.com", None, None).await?;

    // Create a token that's already expired
    let expires_at = Utc::now() - Duration::hours(1);
    RefreshTokenRepo::create(&pool, "exphash", user_id, expires_at).await?;

    // Token exists in DB (app logic checks expiry)
    let row = RefreshTokenRepo::get_by_hash(&pool, "exphash")
        .await?
        .expect("Expired token should still be retrievable");
    assert!(row.expires_at < Utc::now());

    Ok(())
}

// ─── Status filter tests ─────────────────────────────────────────────

#[tokio::test]
async fn test_list_jobs_with_status_filter() -> Result<()> {
    let pool = setup_db().await?;

    // Create 3 jobs, transition them to different statuses
    let job1 = JobRepo::create(
        &pool,
        "default",
        "task-a",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    let job2 = JobRepo::create(
        &pool,
        "default",
        "task-b",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    let _job3 = JobRepo::create(
        &pool,
        "default",
        "task-c",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // job1 → completed, job2 → failed, job3 stays pending
    JobRepo::mark_completed(&pool, job1, None).await?;
    JobRepo::mark_failed(&pool, job2).await?;

    // Filter by completed
    let jobs = JobRepo::list(&pool, None, Some("completed"), None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, "completed");

    // Filter by failed
    let jobs = JobRepo::list(&pool, None, Some("failed"), None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, "failed");

    // Filter by pending
    let jobs = JobRepo::list(&pool, None, Some("pending"), None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, "pending");

    // No filter — all 3
    let jobs = JobRepo::list(&pool, None, None, None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 3);

    // Count with status filter
    assert_eq!(
        JobRepo::count(&pool, None, Some("completed"), None, None).await?,
        1
    );
    assert_eq!(
        JobRepo::count(&pool, None, Some("failed"), None, None).await?,
        1
    );
    assert_eq!(
        JobRepo::count(&pool, None, Some("pending"), None, None).await?,
        1
    );
    assert_eq!(JobRepo::count(&pool, None, None, None, None).await?, 3);

    Ok(())
}

#[tokio::test]
async fn test_list_jobs_with_workspace_and_status_filter() -> Result<()> {
    let pool = setup_db().await?;

    // Create jobs in two workspaces
    let j1 = JobRepo::create(
        &pool,
        "ws-a",
        "task",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    let _j2 = JobRepo::create(
        &pool,
        "ws-a",
        "task",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    let j3 = JobRepo::create(
        &pool,
        "ws-b",
        "task",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // j1 → completed, j2 stays pending, j3 → completed
    JobRepo::mark_completed(&pool, j1, None).await?;
    JobRepo::mark_completed(&pool, j3, None).await?;

    // ws-a + completed = 1
    let jobs = JobRepo::list(&pool, Some("ws-a"), Some("completed"), None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].workspace, "ws-a");
    assert_eq!(jobs[0].status, "completed");

    // ws-a + pending = 1
    let jobs = JobRepo::list(&pool, Some("ws-a"), Some("pending"), None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 1);

    // ws-b + completed = 1
    let jobs = JobRepo::list(&pool, Some("ws-b"), Some("completed"), None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 1);

    // Count matches
    assert_eq!(
        JobRepo::count(&pool, Some("ws-a"), Some("completed"), None, None).await?,
        1
    );
    assert_eq!(
        JobRepo::count(&pool, Some("ws-a"), None, None, None).await?,
        2
    );

    Ok(())
}

#[tokio::test]
async fn test_list_by_task_with_status_filter() -> Result<()> {
    let pool = setup_db().await?;

    let j1 = JobRepo::create(
        &pool,
        "default",
        "deploy",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    let _j2 = JobRepo::create(
        &pool,
        "default",
        "deploy",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    let _j3 = JobRepo::create(
        &pool,
        "default",
        "deploy",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // j1 → completed, j2/j3 stay pending
    JobRepo::mark_completed(&pool, j1, None).await?;

    // list_by_task with status filter
    let jobs =
        JobRepo::list_by_task(&pool, "default", "deploy", Some("completed"), None, 10, 0).await?;
    assert_eq!(jobs.len(), 1);

    let jobs =
        JobRepo::list_by_task(&pool, "default", "deploy", Some("pending"), None, 10, 0).await?;
    assert_eq!(jobs.len(), 2);

    let jobs = JobRepo::list_by_task(&pool, "default", "deploy", None, None, 10, 0).await?;
    assert_eq!(jobs.len(), 3);

    // count_by_task with status filter
    assert_eq!(
        JobRepo::count_by_task(&pool, "default", "deploy", Some("completed"), None).await?,
        1
    );
    assert_eq!(
        JobRepo::count_by_task(&pool, "default", "deploy", Some("pending"), None).await?,
        2
    );
    assert_eq!(
        JobRepo::count_by_task(&pool, "default", "deploy", None, None).await?,
        3
    );

    Ok(())
}

#[tokio::test]
async fn test_status_filter_returns_empty_for_nonexistent_status() -> Result<()> {
    let pool = setup_db().await?;

    JobRepo::create(
        &pool,
        "default",
        "task",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // No jobs with "running" status
    let jobs = JobRepo::list(&pool, None, Some("running"), None, None, 10, 0).await?;
    assert!(jobs.is_empty());
    assert_eq!(
        JobRepo::count(&pool, None, Some("running"), None, None).await?,
        0
    );

    Ok(())
}

// ─── Transaction rollback test ───────────────────────────────────────

#[tokio::test]
async fn test_transaction_rollback_on_step_failure() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = Uuid::new_v4();

    // Start a transaction, create job, then force step creation to fail
    let mut tx = pool.begin().await?;

    JobRepo::create_with_parent_tx_id(
        &mut *tx,
        job_id,
        "default",
        "test-task",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    // Verify job exists within the transaction
    let row = sqlx::query_as::<_, (i64,)>("SELECT COUNT(*) FROM job WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(row.0, 1, "Job should exist within transaction");

    // Now explicitly roll back (simulating a step creation failure)
    tx.rollback().await?;

    // Verify job does NOT exist after rollback
    let row = sqlx::query_as::<_, (i64,)>("SELECT COUNT(*) FROM job WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(row.0, 0, "Job should not exist after rollback");

    Ok(())
}

#[tokio::test]
async fn test_transaction_commit_persists_job_and_steps() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = Uuid::new_v4();

    let mut tx = pool.begin().await?;

    JobRepo::create_with_parent_tx_id(
        &mut *tx,
        job_id,
        "default",
        "test-task",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    let steps = vec![NewJobStep {
        action_ref: None,
        task_workspace: None,
        task_ref: None,
        task_revision: None,
        ref_template: None,
        job_id,
        step_name: "build".to_string(),
        action_name: "greet".to_string(),
        action_type: "script".to_string(),
        action_image: None,
        action_spec: None,
        input: None,
        status: "ready".to_string(),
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
    }];

    JobStepRepo::create_steps_tx(&mut *tx, &steps).await?;

    tx.commit().await?;

    // Both job and step should exist after commit
    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("Job should exist after commit");
    assert_eq!(job.task_name, "test-task");

    let job_steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert_eq!(job_steps.len(), 1);
    assert_eq!(job_steps[0].step_name, "build");

    Ok(())
}

// ─── Cancellation tests ───────────────────────────────────────────────

#[tokio::test]
async fn test_cancel_job() -> Result<()> {
    let pool = setup_db().await?;

    // Create a job with default pending status
    let job_id = JobRepo::create(
        &pool,
        "default",
        "cancel-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Verify initial state is pending
    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("Job should exist");
    assert_eq!(job.status, "pending");
    assert!(job.completed_at.is_none());

    // Cancel the pending job — should succeed
    let cancelled = JobRepo::cancel(&pool, job_id).await?;
    assert!(cancelled, "cancel() should return true for a pending job");

    // Verify status and completed_at are set
    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("Job should exist");
    assert_eq!(job.status, "cancelled");
    assert!(
        job.completed_at.is_some(),
        "completed_at should be set after cancel"
    );

    // Attempt to cancel again — already terminal, should return false
    let cancelled_again = JobRepo::cancel(&pool, job_id).await?;
    assert!(
        !cancelled_again,
        "cancel() should return false when job is already terminal"
    );

    Ok(())
}

#[tokio::test]
async fn test_cancel_job_running() -> Result<()> {
    let pool = setup_db().await?;

    // Create a worker and a job, then transition to running
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "cancel-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "cancel-running-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Transition to running via mark_running_if_pending
    JobRepo::mark_running_if_pending(&pool, job_id, worker_id).await?;

    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("Job should exist");
    assert_eq!(job.status, "running");

    // Cancel the running job — should succeed
    let cancelled = JobRepo::cancel(&pool, job_id).await?;
    assert!(cancelled, "cancel() should return true for a running job");

    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("Job should exist");
    assert_eq!(job.status, "cancelled");
    assert!(job.completed_at.is_some());

    Ok(())
}

#[tokio::test]
async fn settle_writes_once_and_never_overwrites_a_terminal_row() -> Result<()> {
    let pool = setup_db().await?;

    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "settle-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "settle-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // pending -> running -> completed with output
    JobRepo::mark_running_if_pending(&pool, job_id, worker_id).await?;
    let wrote = JobRepo::settle(
        &pool,
        job_id,
        JobStatus::Completed,
        Some(serde_json::json!({"k": 1})),
    )
    .await?;
    assert!(wrote);
    let j = JobRepo::get(&pool, job_id).await?.unwrap();
    assert_eq!(j.status, "completed");
    assert_eq!(j.output, Some(serde_json::json!({"k": 1})));
    let first_completed_at = j.completed_at.unwrap();

    // a second settle is a no-op
    let wrote_again = JobRepo::settle(&pool, job_id, JobStatus::Failed, None).await?;
    assert!(!wrote_again);
    let j = JobRepo::get(&pool, job_id).await?.unwrap();
    assert_eq!(j.status, "completed");
    assert_eq!(j.completed_at.unwrap(), first_completed_at);

    // cancelled rows are never overwritten (spec §7 regression)
    let job2 = JobRepo::create(
        &pool,
        "default",
        "settle-test-2",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    assert!(JobRepo::cancel(&pool, job2).await?);
    let wrote2 = JobRepo::settle(&pool, job2, JobStatus::Completed, None).await?;
    assert!(!wrote2);
    assert_eq!(
        JobRepo::get(&pool, job2).await?.unwrap().status,
        "cancelled"
    );

    Ok(())
}

#[tokio::test]
async fn test_cancel_job_already_completed() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "cancel-completed-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Mark completed before attempting cancel
    JobRepo::mark_completed(&pool, job_id, Some(serde_json::json!({"result": "ok"}))).await?;

    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("Job should exist");
    assert_eq!(job.status, "completed");

    // Cancel on an already-completed job — should return false
    let cancelled = JobRepo::cancel(&pool, job_id).await?;
    assert!(
        !cancelled,
        "cancel() should return false for a completed job"
    );

    // Status must remain completed
    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("Job should exist");
    assert_eq!(job.status, "completed");

    Ok(())
}

#[tokio::test]
async fn test_get_child_jobs() -> Result<()> {
    let pool = setup_db().await?;

    // Create a parent job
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

    // Create two active child jobs linked to the parent
    let child1_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "child-task",
        "distributed",
        None,
        "task",
        Some(&parent_id.to_string()),
        Some(parent_id),
        Some("step-a"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    let child2_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "child-task",
        "distributed",
        None,
        "task",
        Some(&parent_id.to_string()),
        Some(parent_id),
        Some("step-b"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    // Both children are pending — get_child_jobs returns pending + running
    let children = JobRepo::get_child_jobs(&pool, parent_id).await?;
    assert_eq!(
        children.len(),
        2,
        "Both pending children should be returned"
    );

    let child_ids: Vec<Uuid> = children.iter().map(|j| j.job_id).collect();
    assert!(child_ids.contains(&child1_id));
    assert!(child_ids.contains(&child2_id));

    // Complete one child — it should no longer appear in get_child_jobs
    JobRepo::mark_completed(&pool, child1_id, None).await?;

    let children = JobRepo::get_child_jobs(&pool, parent_id).await?;
    assert_eq!(children.len(), 1, "Completed child should not be returned");
    assert_eq!(children[0].job_id, child2_id);

    // Complete the second child — result should be empty
    JobRepo::mark_completed(&pool, child2_id, None).await?;

    let children = JobRepo::get_child_jobs(&pool, parent_id).await?;
    assert!(children.is_empty(), "No active children should remain");

    Ok(())
}

#[tokio::test]
async fn test_cancel_pending_steps() -> Result<()> {
    let pool = setup_db().await?;

    // Need a worker to mark a step as running
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "cancel-steps-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "cancel-steps-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Create three steps: one pending, one ready, one running
    let steps = vec![
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "pending-step".to_string(),
            action_name: "action1".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "pending".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "ready-step".to_string(),
            action_name: "action2".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "running-step".to_string(),
            action_name: "action3".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
    ];
    JobStepRepo::create_steps(&pool, &steps).await?;

    // Transition the third step to running
    JobStepRepo::mark_running(&pool, job_id, "running-step", worker_id).await?;

    // cancel_pending_steps should cancel pending + ready (2 steps), leaving running untouched
    let count = JobStepRepo::cancel_pending_steps(&pool, job_id).await?;
    assert_eq!(count, 2, "Two steps (pending + ready) should be cancelled");

    // Verify individual step statuses
    let all_steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    let status_map: HashMap<String, String> = all_steps
        .iter()
        .map(|s| (s.step_name.clone(), s.status.clone()))
        .collect();

    assert_eq!(status_map["pending-step"], "cancelled");
    assert_eq!(status_map["ready-step"], "cancelled");
    assert_eq!(
        status_map["running-step"], "running",
        "Running step must not be cancelled by cancel_pending_steps"
    );

    Ok(())
}

#[tokio::test]
async fn test_get_running_steps() -> Result<()> {
    let pool = setup_db().await?;

    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "running-steps-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "running-steps-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Create steps in mixed statuses
    let steps = vec![
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "pending-step".to_string(),
            action_name: "action1".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "pending".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "ready-step".to_string(),
            action_name: "action2".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "running-step-a".to_string(),
            action_name: "action3".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "running-step-b".to_string(),
            action_name: "action4".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "completed-step".to_string(),
            action_name: "action5".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
    ];
    JobStepRepo::create_steps(&pool, &steps).await?;

    // Before any running steps, result should be empty
    let running = JobStepRepo::get_running_steps(&pool, job_id).await?;
    assert!(running.is_empty(), "No running steps initially");

    // Transition two steps to running and one to completed
    JobStepRepo::mark_running(&pool, job_id, "running-step-a", worker_id).await?;
    JobStepRepo::mark_running(&pool, job_id, "running-step-b", worker_id).await?;
    JobStepRepo::mark_running(&pool, job_id, "completed-step", worker_id).await?;
    JobStepRepo::mark_completed(&pool, job_id, "completed-step", None).await?;

    // Only the two actively running steps should be returned
    let running = JobStepRepo::get_running_steps(&pool, job_id).await?;
    assert_eq!(running.len(), 2, "Exactly two steps should be running");

    let running_names: Vec<&str> = running.iter().map(|s| s.step_name.as_str()).collect();
    assert!(running_names.contains(&"running-step-a"));
    assert!(running_names.contains(&"running-step-b"));

    // Pending, ready, and completed steps must not appear
    assert!(!running_names.contains(&"pending-step"));
    assert!(!running_names.contains(&"ready-step"));
    assert!(!running_names.contains(&"completed-step"));

    Ok(())
}

#[tokio::test]
async fn test_mark_cancelled_only_running() -> Result<()> {
    let pool = setup_db().await?;

    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "mark-cancelled-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "mark-cancelled-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Create a completed step and a running step
    let steps = vec![
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "completed-step".to_string(),
            action_name: "action1".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "running-step".to_string(),
            action_name: "action2".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
    ];
    JobStepRepo::create_steps(&pool, &steps).await?;

    // Put both through running, then complete one
    JobStepRepo::mark_running(&pool, job_id, "completed-step", worker_id).await?;
    JobStepRepo::mark_completed(
        &pool,
        job_id,
        "completed-step",
        Some(serde_json::json!({"ok": true})),
    )
    .await?;
    JobStepRepo::mark_running(&pool, job_id, "running-step", worker_id).await?;

    // Call mark_cancelled on the completed step — the WHERE status = 'running' guard must protect it
    JobStepRepo::mark_cancelled(&pool, job_id, "completed-step").await?;

    let all_steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    let status_map: HashMap<String, String> = all_steps
        .iter()
        .map(|s| (s.step_name.clone(), s.status.clone()))
        .collect();

    assert_eq!(
        status_map["completed-step"], "completed",
        "Completed step must remain completed after mark_cancelled"
    );

    // Call mark_cancelled on the running step — it should transition to cancelled
    JobStepRepo::mark_cancelled(&pool, job_id, "running-step").await?;

    let all_steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    let status_map: HashMap<String, String> = all_steps
        .iter()
        .map(|s| (s.step_name.clone(), s.status.clone()))
        .collect();

    assert_eq!(
        status_map["running-step"], "cancelled",
        "Running step should be cancelled by mark_cancelled"
    );

    Ok(())
}

#[tokio::test]
async fn test_cancel_pending_steps_empty() -> Result<()> {
    let pool = setup_db().await?;

    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "empty-cancel-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "empty-cancel-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Create steps, then complete them all so none are pending or ready
    let steps = vec![
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "step-a".to_string(),
            action_name: "action1".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
        NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: "step-b".to_string(),
            action_name: "action2".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: None,
            input: None,
            status: "ready".to_string(),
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
        },
    ];
    JobStepRepo::create_steps(&pool, &steps).await?;

    // Transition both to completed via running
    JobStepRepo::mark_running(&pool, job_id, "step-a", worker_id).await?;
    JobStepRepo::mark_completed(&pool, job_id, "step-a", None).await?;
    JobStepRepo::mark_running(&pool, job_id, "step-b", worker_id).await?;
    JobStepRepo::mark_completed(&pool, job_id, "step-b", None).await?;

    // No pending/ready steps remain — cancel_pending_steps should return 0
    let count = JobStepRepo::cancel_pending_steps(&pool, job_id).await?;
    assert_eq!(
        count, 0,
        "No steps should be cancelled when all are already completed"
    );

    // Verify statuses are unchanged
    let all_steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    for step in &all_steps {
        assert_eq!(
            step.status, "completed",
            "Step {} should remain completed",
            step.step_name
        );
    }

    Ok(())
}

#[tokio::test]
async fn test_get_status_counts() -> Result<()> {
    let pool = setup_db().await?;

    // Empty database — all counts should be zero (or absent from the map)
    let counts = JobRepo::get_status_counts(&pool).await?;
    assert_eq!(*counts.get("pending").unwrap_or(&0), 0);
    assert_eq!(*counts.get("running").unwrap_or(&0), 0);
    assert_eq!(*counts.get("completed").unwrap_or(&0), 0);
    assert_eq!(*counts.get("failed").unwrap_or(&0), 0);
    assert_eq!(*counts.get("cancelled").unwrap_or(&0), 0);

    // Create 3 pending jobs
    for i in 0..3 {
        JobRepo::create(
            &pool,
            "default",
            &format!("task-{i}"),
            "distributed",
            None,
            "api",
            None,
            None,
            None,
        )
        .await?;
    }

    // Mark one job as completed and one as failed
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "w1",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let job_ids: Vec<Uuid> = JobRepo::list(&pool, None, None, None, None, 10, 0)
        .await?
        .into_iter()
        .map(|j| j.job_id)
        .collect();

    JobRepo::mark_running(&pool, job_ids[0], worker_id).await?;
    JobRepo::mark_completed(&pool, job_ids[0], None).await?;

    JobRepo::mark_running(&pool, job_ids[1], worker_id).await?;
    JobRepo::mark_failed(&pool, job_ids[1]).await?;

    // Recount — expect 1 pending, 0 running, 1 completed, 1 failed
    let counts = JobRepo::get_status_counts(&pool).await?;
    assert_eq!(*counts.get("pending").unwrap_or(&0), 1);
    assert_eq!(*counts.get("running").unwrap_or(&0), 0);
    assert_eq!(*counts.get("completed").unwrap_or(&0), 1);
    assert_eq!(*counts.get("failed").unwrap_or(&0), 1);
    assert_eq!(*counts.get("cancelled").unwrap_or(&0), 0);

    // Cancel the remaining pending job
    JobRepo::cancel(&pool, job_ids[2]).await?;

    let counts = JobRepo::get_status_counts(&pool).await?;
    assert_eq!(*counts.get("pending").unwrap_or(&0), 0);
    assert_eq!(*counts.get("cancelled").unwrap_or(&0), 1);

    Ok(())
}

#[tokio::test]
async fn test_worker_register_stores_version() -> Result<()> {
    let pool = setup_db().await?;

    // Register WITH a version string
    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "versioned-worker",
        &["script".to_string()],
        &[],
        false,
        Some("0.5.9"),
    )
    .await?;

    let worker = WorkerRepo::get(&pool, worker_id)
        .await?
        .expect("Worker should exist");
    assert_eq!(worker.version.as_deref(), Some("0.5.9"));

    // Register WITHOUT a version string (legacy worker)
    let legacy_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        legacy_id,
        "legacy-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;

    let legacy = WorkerRepo::get(&pool, legacy_id)
        .await?
        .expect("Legacy worker should exist");
    assert!(legacy.version.is_none());

    Ok(())
}

#[tokio::test]
async fn test_worker_list_includes_version() -> Result<()> {
    let pool = setup_db().await?;

    let worker_id = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker_id,
        "versioned-worker",
        &["script".to_string()],
        &[],
        false,
        Some("1.2.3"),
    )
    .await?;

    let workers = WorkerRepo::list(&pool, 10, 0).await?;
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].version.as_deref(), Some("1.2.3"));

    Ok(())
}

#[tokio::test]
async fn test_claim_random_order_no_duplicates() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "random-claim-test",
        "distributed",
        None,
        "user",
        None,
        None,
        None,
    )
    .await?;

    let steps: Vec<NewJobStep> = (0..3)
        .map(|i| NewJobStep {
            action_ref: None,
            task_workspace: None,
            task_ref: None,
            task_revision: None,
            ref_template: None,
            job_id,
            step_name: format!("step-{}", i),
            action_name: "test-action".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: Some(serde_json::json!({"script": "echo test"})),
            input: None,
            status: "ready".to_string(),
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
        })
        .collect();
    JobStepRepo::create_steps(&pool, &steps).await?;

    // 3 workers claim concurrently
    let mut handles = Vec::new();
    for i in 0..3 {
        let pool_clone = pool.clone();
        let worker_id = Uuid::new_v4();
        handles.push(tokio::spawn(async move {
            WorkerRepo::register(
                &pool_clone,
                worker_id,
                &format!("worker-{}", i),
                &["script".to_string()],
                &[],
                false,
                None,
            )
            .await
            .unwrap();
            JobStepRepo::claim_ready_step(
                &pool_clone,
                &["script".to_string()],
                &[],
                false,
                worker_id,
            )
            .await
        }));
    }

    let mut claimed_names: Vec<String> = Vec::new();
    for handle in handles {
        if let Ok(Ok(Some(step))) = handle.await {
            claimed_names.push(step.step_name.clone());
        }
    }

    assert_eq!(claimed_names.len(), 3, "All 3 workers should claim a step");
    claimed_names.sort();
    claimed_names.dedup();
    assert_eq!(claimed_names.len(), 3, "No duplicate step claims");

    Ok(())
}

/// `create_skipped()` inserts a job with status=skipped, completed_at set,
/// started_at NULL, and no steps. It must not be counted as active.
#[tokio::test]
async fn test_create_skipped_job() -> Result<()> {
    let pool = setup_db().await?;

    let input = serde_json::json!({"env": "prod"});
    let job_id = JobRepo::create_skipped(
        &pool,
        "default",
        "deploy",
        Some(input.clone()),
        "trigger",
        Some("default/nightly"),
        None,
        None,
    )
    .await?;

    // Retrieve and verify fields
    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("Skipped job should exist");
    assert_eq!(job.status, "skipped");
    assert_eq!(job.workspace, "default");
    assert_eq!(job.task_name, "deploy");
    assert_eq!(job.mode, "distributed");
    assert_eq!(job.source_type, "trigger");
    assert_eq!(job.source_id.as_deref(), Some("default/nightly"));
    assert_eq!(job.input, Some(input));
    assert!(job.started_at.is_none(), "started_at must be NULL");
    assert!(job.completed_at.is_some(), "completed_at must be set");
    assert!(job.parent_job_id.is_none());

    // No steps should exist
    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert!(steps.is_empty(), "Skipped job must have no steps");

    // Must NOT count as active
    let active = JobRepo::count_active_by_source(&pool, "trigger", "default/nightly").await?;
    assert_eq!(active, 0, "Skipped job must not count as active");

    // Must appear in terminal job retention sweep
    // (created_at is NOW(), so use retention_days=0 to catch it)
    let old_jobs = JobRepo::get_old_terminal_jobs(&pool, 0.0, 100).await?;
    assert!(
        old_jobs.iter().any(|j| j.job_id == job_id),
        "Skipped job must be included in retention sweep"
    );

    // Status counts should include skipped
    let counts = JobRepo::get_status_counts(&pool).await?;
    assert_eq!(*counts.get("skipped").unwrap_or(&0), 1);

    Ok(())
}

/// Retention counts `job_days` from when a job FINISHED, not when it was
/// created: a job created long ago that has only just turned terminal is still
/// running its terminal handling (hooks, log archive, task retry), and deleting
/// it there makes the hook/retry insert fail its `source_job_id` /
/// `retry_of_job_id` FK. A terminal row without `completed_at` falls back to
/// `created_at`.
#[tokio::test]
async fn test_retention_counts_from_completion_not_creation() -> Result<()> {
    let pool = setup_db().await?;

    async fn insert(
        pool: &PgPool,
        status: &str,
        created_days_ago: i32,
        completed_days_ago: Option<i32>,
    ) -> Result<Uuid> {
        let job_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO job (job_id, workspace, task_name, mode, status, source_type, created_at, completed_at) \
             VALUES ($1, 'default', 't', 'distributed', $2, 'api', \
                     NOW() - make_interval(days => $3), NOW() - make_interval(days => $4))",
        )
        .bind(job_id)
        .bind(status)
        .bind(created_days_ago)
        .bind(completed_days_ago)
        .execute(pool)
        .await?;
        Ok(job_id)
    }

    let long_run_just_finished = insert(&pool, "completed", 40, Some(0)).await?;
    let finished_long_ago = insert(&pool, "completed", 40, Some(35)).await?;
    let terminal_without_completed_at = insert(&pool, "cancelled", 40, None).await?;
    let recent = insert(&pool, "failed", 5, Some(5)).await?;
    let still_running = insert(&pool, "running", 40, None).await?;

    let swept: Vec<Uuid> = JobRepo::get_old_terminal_jobs(&pool, 30.0, 100)
        .await?
        .into_iter()
        .map(|j| j.job_id)
        .collect();

    assert!(swept.contains(&finished_long_ago));
    assert!(swept.contains(&terminal_without_completed_at));
    assert!(!swept.contains(&long_run_just_finished), "{swept:?}");
    assert!(!swept.contains(&recent));
    assert!(!swept.contains(&still_running));

    Ok(())
}

/// Retention keeps a terminal job while it has a live child: deleting it
/// would detach the child (`parent_job_id` → NULL), and recovery could no
/// longer find the child as an orphaned `type: task` child.
#[tokio::test]
async fn test_retention_keeps_terminal_parent_with_live_child() -> Result<()> {
    let pool = setup_db().await?;
    let mut parents = Vec::new();
    for child_status in [None, Some("completed"), Some("pending"), Some("running")] {
        let parent = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO job (job_id, workspace, task_name, mode, status, source_type, created_at, completed_at) \
             VALUES ($1, 'default', 't', 'distributed', 'failed', 'api', \
                     NOW() - make_interval(days => 40), NOW() - make_interval(days => 35))",
        )
        .bind(parent)
        .execute(&pool)
        .await?;
        if let Some(status) = child_status {
            sqlx::query(
                "INSERT INTO job (job_id, workspace, task_name, mode, status, source_type, \
                                  parent_job_id, parent_step_name) \
                 VALUES ($1, 'default', 'c', 'distributed', $2, 'task', $3, 'run')",
            )
            .bind(Uuid::new_v4())
            .bind(status)
            .bind(parent)
            .execute(&pool)
            .await?;
        }
        parents.push((child_status, parent));
    }

    let swept: Vec<Uuid> = JobRepo::get_old_terminal_jobs(&pool, 30.0, 1000)
        .await?
        .into_iter()
        .map(|j| j.job_id)
        .collect();
    for (child_status, parent) in parents {
        let live_child = matches!(child_status, Some("pending" | "running"));
        assert_eq!(
            swept.contains(&parent),
            !live_child,
            "child {child_status:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn test_job_stores_revision() -> Result<()> {
    let pool = setup_db().await?;

    // Create a job with a revision
    let job_id = JobRepo::create(
        &pool,
        "default",
        "rev-test",
        "distributed",
        None,
        "api",
        None,
        Some("abc123def456"),
        None,
    )
    .await?;

    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("job should exist");
    assert_eq!(job.revision.as_deref(), Some("abc123def456"));

    // Create a job without a revision
    let job_id_none = JobRepo::create(
        &pool,
        "default",
        "rev-test-none",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    let job_none = JobRepo::get(&pool, job_id_none)
        .await?
        .expect("job should exist");
    assert!(job_none.revision.is_none());

    Ok(())
}

#[tokio::test]
async fn test_skipped_job_stores_revision() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create_skipped(
        &pool,
        "default",
        "skip-rev-test",
        None,
        "trigger",
        Some("default/nightly"),
        Some("deadbeef"),
        None,
    )
    .await?;

    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("job should exist");
    assert_eq!(job.status, "skipped");
    assert_eq!(job.revision.as_deref(), Some("deadbeef"));

    Ok(())
}

#[tokio::test]
async fn test_sub_job_inherits_revision() -> Result<()> {
    let pool = setup_db().await?;

    // Create parent with revision
    let parent_id = JobRepo::create(
        &pool,
        "default",
        "parent-task",
        "distributed",
        None,
        "api",
        None,
        Some("parent-rev-abc"),
        None,
    )
    .await?;

    // Create child with same revision (simulating inheritance)
    let child_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "child-task",
        "distributed",
        None,
        "task",
        Some(&format!("{}/step-a", parent_id)),
        Some(parent_id),
        Some("step-a"),
        None,
        Some("parent-rev-abc"),
        None,
        None,
        None,
    )
    .await?;

    let parent = JobRepo::get(&pool, parent_id)
        .await?
        .expect("parent should exist");
    let child = JobRepo::get(&pool, child_id)
        .await?
        .expect("child should exist");

    assert_eq!(parent.revision.as_deref(), Some("parent-rev-abc"));
    assert_eq!(child.revision.as_deref(), Some("parent-rev-abc"));
    assert_eq!(parent.revision, child.revision);

    Ok(())
}

// ─── Migration 026: event_source constraints ───────────────────────────────

/// Verify that migration 026_event_source.sql added 'event_source' to the
/// job.source_type CHECK constraint so that event-source-triggered jobs can
/// be inserted without a constraint violation.
#[tokio::test]
async fn test_event_source_job_source_type() -> Result<()> {
    let pool = setup_db().await?;

    // Insert a job with source_type = 'event_source'.
    // If migration 026 is not applied (or the constraint wasn't updated) this
    // will fail with a CheckViolation error, making the test a reliable
    // regression guard.
    let job_id = JobRepo::create(
        &pool,
        "default",
        "_event_source:my-trigger",
        "distributed",
        Some(serde_json::json!({"_fingerprint": "abc123"})),
        "event_source",
        None,
        None,
        None,
    )
    .await?;

    let job = JobRepo::get(&pool, job_id)
        .await?
        .expect("job must exist after insert");

    assert_eq!(job.source_type, "event_source");
    assert_eq!(job.task_name, "_event_source:my-trigger");
    assert_eq!(job.status, "pending");

    Ok(())
}

// ─── TaskStateRepo tests ──────────────────────────────────────────────

/// Helper: create a minimal job for FK purposes.
async fn create_test_job(pool: &PgPool, workspace: &str, task_name: &str) -> Result<uuid::Uuid> {
    let id = JobRepo::create(
        pool,
        workspace,
        task_name,
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    Ok(id)
}

#[tokio::test]
async fn test_task_state_insert_and_get_latest() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = create_test_job(&pool, "prod", "deploy").await?;

    // No snapshot yet
    let none = TaskStateRepo::get_latest(&pool, "prod", "deploy").await?;
    assert!(none.is_none());

    // Insert first snapshot
    let key1 = "state/prod/deploy/snap1.tar.gz";
    let _id1 =
        TaskStateRepo::insert(&pool, "prod", "deploy", job_id, key1, 100, false, None).await?;

    let latest = TaskStateRepo::get_latest(&pool, "prod", "deploy")
        .await?
        .expect("should find latest");
    assert_eq!(latest.storage_key, key1);
    assert_eq!(latest.workspace, "prod");
    assert_eq!(latest.task_name, "deploy");
    assert_eq!(latest.job_id, Some(job_id));
    assert_eq!(latest.size_bytes, 100);
    assert!(!latest.has_json);

    // Insert second snapshot — must become the latest
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    let key2 = "state/prod/deploy/snap2.tar.gz";
    let _id2 =
        TaskStateRepo::insert(&pool, "prod", "deploy", job_id, key2, 200, true, None).await?;

    let latest = TaskStateRepo::get_latest(&pool, "prod", "deploy")
        .await?
        .expect("should find latest after second insert");
    assert_eq!(latest.storage_key, key2);
    assert_eq!(latest.size_bytes, 200);
    assert!(latest.has_json);

    // Different workspace/task returns None
    let none = TaskStateRepo::get_latest(&pool, "staging", "deploy").await?;
    assert!(none.is_none());
    let none = TaskStateRepo::get_latest(&pool, "prod", "other-task").await?;
    assert!(none.is_none());

    Ok(())
}

#[tokio::test]
async fn test_task_state_get_by_id() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = create_test_job(&pool, "ws", "my-task").await?;
    let key = "state/ws/my-task/abc.tar.gz";
    let snap_id =
        TaskStateRepo::insert(&pool, "ws", "my-task", job_id, key, 512, true, None).await?;

    // Get by known ID
    let row = TaskStateRepo::get(&pool, snap_id)
        .await?
        .expect("snapshot should exist");
    assert_eq!(row.id, snap_id);
    assert_eq!(row.workspace, "ws");
    assert_eq!(row.task_name, "my-task");
    assert_eq!(row.storage_key, key);
    assert_eq!(row.size_bytes, 512);
    assert!(row.has_json);
    assert_eq!(row.job_id, Some(job_id));

    // Get by random UUID returns None
    let missing = TaskStateRepo::get(&pool, Uuid::new_v4()).await?;
    assert!(missing.is_none());

    Ok(())
}

#[tokio::test]
async fn test_task_state_list() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = create_test_job(&pool, "ws", "batch").await?;

    // Insert 3 snapshots with distinct timestamps
    for i in 0..3 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let key = format!("state/ws/batch/snap{}.tar.gz", i);
        TaskStateRepo::insert(
            &pool,
            "ws",
            "batch",
            job_id,
            &key,
            i as i64 * 10,
            false,
            None,
        )
        .await?;
    }

    // List returns all 3 ordered newest-first
    let rows = TaskStateRepo::list(&pool, "ws", "batch").await?;
    assert_eq!(rows.len(), 3);
    // Verify descending created_at ordering
    for pair in rows.windows(2) {
        assert!(pair[0].created_at >= pair[1].created_at);
    }

    // Listing a different workspace returns empty
    let other = TaskStateRepo::list(&pool, "other-ws", "batch").await?;
    assert!(other.is_empty());

    Ok(())
}

#[tokio::test]
async fn test_task_state_prune() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = create_test_job(&pool, "ws", "prune-task").await?;

    // Insert 5 snapshots
    let mut keys = Vec::new();
    for i in 0..5 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let key = format!("state/ws/prune-task/snap{}.tar.gz", i);
        TaskStateRepo::insert(&pool, "ws", "prune-task", job_id, &key, 10, false, None).await?;
        keys.push(key);
    }

    // Prune keeping 2 — should delete 3 oldest
    let deleted = TaskStateRepo::prune(&pool, "ws", "prune-task", 2).await?;
    assert_eq!(deleted.len(), 3, "prune(keep=2) should delete 3 of 5");

    // Only 2 rows remain
    let remaining = TaskStateRepo::list(&pool, "ws", "prune-task").await?;
    assert_eq!(remaining.len(), 2);

    // The 2 newest must remain; the 3 oldest must be in deleted keys
    let remaining_keys: std::collections::HashSet<&str> =
        remaining.iter().map(|r| r.storage_key.as_str()).collect();
    for key in &deleted {
        assert!(!remaining_keys.contains(key.as_str()));
    }

    // Prune with keep > total returns empty vec (nothing to delete)
    let deleted2 = TaskStateRepo::prune(&pool, "ws", "prune-task", 10).await?;
    assert!(deleted2.is_empty());

    // Still 2 rows
    let remaining2 = TaskStateRepo::list(&pool, "ws", "prune-task").await?;
    assert_eq!(remaining2.len(), 2);

    Ok(())
}

#[tokio::test]
async fn test_task_state_delete_all() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = create_test_job(&pool, "ws", "task-a").await?;
    let job_id_b = create_test_job(&pool, "ws", "task-b").await?;

    // Insert 3 snapshots for task-a
    for i in 0..3 {
        let key = format!("state/ws/task-a/snap{}.tar.gz", i);
        TaskStateRepo::insert(&pool, "ws", "task-a", job_id, &key, 10, false, None).await?;
    }

    // Insert 2 snapshots for task-b
    for i in 0..2 {
        let key = format!("state/ws/task-b/snap{}.tar.gz", i);
        TaskStateRepo::insert(&pool, "ws", "task-b", job_id_b, &key, 10, false, None).await?;
    }

    // delete_all for task-a returns 3 keys
    let deleted = TaskStateRepo::delete_all(&pool, "ws", "task-a").await?;
    assert_eq!(deleted.len(), 3);

    // task-a is gone
    let task_a_rows = TaskStateRepo::list(&pool, "ws", "task-a").await?;
    assert!(task_a_rows.is_empty());

    // task-b still has 2 rows
    let task_b_rows = TaskStateRepo::list(&pool, "ws", "task-b").await?;
    assert_eq!(task_b_rows.len(), 2);

    Ok(())
}

#[tokio::test]
async fn test_task_state_job_fk_on_delete_set_null() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = create_test_job(&pool, "ws", "fk-task").await?;
    let key = "state/ws/fk-task/snap.tar.gz";
    let snap_id =
        TaskStateRepo::insert(&pool, "ws", "fk-task", job_id, key, 100, false, None).await?;

    // Verify FK is set
    let row = TaskStateRepo::get(&pool, snap_id)
        .await?
        .expect("snapshot must exist before deletion");
    assert_eq!(row.job_id, Some(job_id));

    // Delete the job — cascade behavior is ON DELETE SET NULL
    sqlx::query("DELETE FROM job WHERE job_id = $1")
        .bind(job_id)
        .execute(&pool)
        .await?;

    // Snapshot must still exist with job_id = NULL
    let row = TaskStateRepo::get(&pool, snap_id)
        .await?
        .expect("snapshot must survive job deletion");
    assert!(
        row.job_id.is_none(),
        "job_id must be NULL after referenced job is deleted"
    );
    assert_eq!(row.storage_key, key);

    Ok(())
}

// ─── WorkspaceStateRepo tests ─────────────────────────────────────────────────

#[tokio::test]
async fn test_workspace_state_insert_and_get_latest() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = create_test_job(&pool, "default", "task-a").await?;

    // Nothing yet for this workspace
    assert!(
        WorkspaceStateRepo::get_latest(&pool, "default")
            .await?
            .is_none(),
        "no snapshot should exist before insert"
    );

    // Insert first snapshot
    let id1 =
        WorkspaceStateRepo::insert(&pool, "default", "task-a", job_id, "key1", 100, false, None)
            .await?;

    let latest = WorkspaceStateRepo::get_latest(&pool, "default")
        .await?
        .expect("latest must return the inserted snapshot");
    assert_eq!(latest.id, id1);
    assert_eq!(latest.workspace, "default");
    assert_eq!(latest.written_by_task, "task-a");

    // Insert a newer snapshot from a different task
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    let id2 =
        WorkspaceStateRepo::insert(&pool, "default", "task-b", job_id, "key2", 200, true, None)
            .await?;

    let latest = WorkspaceStateRepo::get_latest(&pool, "default")
        .await?
        .expect("latest must return the newer snapshot");
    assert_eq!(latest.id, id2, "get_latest must return the most recent row");

    // A different workspace returns None
    assert!(
        WorkspaceStateRepo::get_latest(&pool, "other")
            .await?
            .is_none(),
        "different workspace must have no snapshots"
    );

    Ok(())
}

#[tokio::test]
async fn test_workspace_state_insert_and_prune() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = create_test_job(&pool, "default", "task-x").await?;

    // Insert 5 snapshots
    for i in 0..5 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        WorkspaceStateRepo::insert(
            &pool,
            "default",
            &format!("task-{}", i),
            job_id,
            &format!("key{}", i),
            100,
            false,
            None,
        )
        .await?;
    }

    // insert_and_prune with keep=2: 5 existing + 1 new = 6 total, 4 pruned
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    let mut tx = pool.begin().await?;
    let (new_id, deleted) = WorkspaceStateRepo::insert_and_prune(
        &mut tx,
        "default",
        "task-final",
        job_id,
        "key-final",
        100,
        false,
        None,
        2,
        None,
    )
    .await?;
    tx.commit().await?;

    assert_eq!(
        deleted.len(),
        4,
        "6 total - 2 kept = 4 deleted, got: {:?}",
        deleted
    );

    let remaining = WorkspaceStateRepo::list(&pool, "default").await?;
    assert_eq!(remaining.len(), 2, "only 2 snapshots must remain");
    assert_eq!(
        remaining[0].id, new_id,
        "newest snapshot must be listed first"
    );

    Ok(())
}

#[tokio::test]
async fn test_workspace_state_delete_all() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = create_test_job(&pool, "ws-a", "task").await?;

    // Insert snapshots for workspace A
    WorkspaceStateRepo::insert(&pool, "ws-a", "task", job_id, "key-a1", 100, false, None).await?;
    WorkspaceStateRepo::insert(&pool, "ws-a", "task", job_id, "key-a2", 100, false, None).await?;

    // Insert a snapshot for workspace B (different job to avoid FK conflicts)
    let job_id_b = create_test_job(&pool, "ws-b", "task").await?;
    WorkspaceStateRepo::insert(&pool, "ws-b", "task", job_id_b, "key-b1", 100, false, None).await?;

    // Delete all for workspace A
    let deleted = WorkspaceStateRepo::delete_all(&pool, "ws-a").await?;
    assert_eq!(deleted.len(), 2, "both ws-a snapshots must be deleted");
    assert!(
        deleted.contains(&"key-a1".to_string()),
        "key-a1 must be returned"
    );
    assert!(
        deleted.contains(&"key-a2".to_string()),
        "key-a2 must be returned"
    );

    // Workspace A is now empty
    assert!(
        WorkspaceStateRepo::list(&pool, "ws-a").await?.is_empty(),
        "ws-a must have no snapshots after delete_all"
    );

    // Workspace B must be unaffected
    let remaining = WorkspaceStateRepo::list(&pool, "ws-b").await?;
    assert_eq!(remaining.len(), 1, "ws-b snapshot must be unaffected");
    assert_eq!(remaining[0].storage_key, "key-b1");

    Ok(())
}

/// Verify that migration 026_event_source.sql also added 'event_source' to
/// the job_step.action_type CHECK constraint, allowing event-source steps to
/// be persisted.  This guards against the constraint gap that prevented
/// `create_event_source_job` from completing.
#[tokio::test]
async fn test_event_source_step_action_type() -> Result<()> {
    let pool = setup_db().await?;

    // Create parent job first (with allowed source_type)
    let job_id = JobRepo::create(
        &pool,
        "default",
        "_event_source:my-trigger",
        "distributed",
        Some(serde_json::json!({"_fingerprint": "test"})),
        "event_source",
        None,
        None,
        None,
    )
    .await?;

    // Insert a step with action_type = 'event_source'.
    // Migration 026 must add 'event_source' to job_step_action_type_check;
    // otherwise this insert fails with a constraint violation.
    let steps = vec![NewJobStep {
        action_ref: None,
        task_workspace: None,
        task_ref: None,
        task_revision: None,
        ref_template: None,
        job_id,
        step_name: "event_source".to_string(),
        action_name: "my-trigger".to_string(),
        action_type: "event_source".to_string(),
        action_image: None,
        action_spec: Some(serde_json::json!({"script": "echo test", "runner": "local"})),
        input: None,
        status: "ready".to_string(),
        required_ability: "script".to_string(),
        required_tags: vec!["event_source".to_string()],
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
    }];

    JobStepRepo::create_steps(&pool, &steps)
        .await
        .expect("inserting an event_source step must succeed after migration 026");

    let created = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    assert_eq!(created.len(), 1, "one step must have been created");
    assert_eq!(created[0].action_type, "event_source");
    assert_eq!(created[0].step_name, "event_source");

    Ok(())
}

// ---------------------------------------------------------------------------
// Duration stats (TODO #142)
// ---------------------------------------------------------------------------

/// Helper: create a completed job whose total duration is `duration_secs`.
/// Backdates `started_at`/`completed_at` directly via SQL so percentile math
/// has deterministic inputs.
async fn create_completed_job(
    pool: &PgPool,
    workspace: &str,
    task: &str,
    duration_secs: i64,
) -> Result<Uuid> {
    let job_id = JobRepo::create(
        pool,
        workspace,
        task,
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    let completed_at = Utc::now();
    let started_at = completed_at - Duration::seconds(duration_secs);
    sqlx::query(
        "UPDATE job SET status='completed', started_at=$1, completed_at=$2 WHERE job_id=$3",
    )
    .bind(started_at)
    .bind(completed_at)
    .bind(job_id)
    .execute(pool)
    .await?;
    Ok(job_id)
}

#[tokio::test]
async fn test_task_duration_stats_basic_percentiles() -> Result<()> {
    let pool = setup_db().await?;

    // Five completed runs: 1s, 2s, 3s, 4s, 5s. p50 = 3s, p95 ≈ 4.8s.
    for secs in [1, 2, 3, 4, 5] {
        create_completed_job(&pool, "default", "build", secs).await?;
    }

    let stats = JobRepo::get_task_duration_stats(&pool, "default", "build", 50).await?;
    assert_eq!(stats.sample_size, 5);

    // p50 should be ~3000ms (median of 1..5 = 3s). Allow small float slack.
    let p50 = stats.p50_ms.expect("p50 should be present");
    assert!(
        (p50 - 3000.0).abs() < 1.0,
        "p50 expected ~3000ms, got {}",
        p50
    );

    let avg = stats.avg_ms.expect("avg should be present");
    assert!(
        (avg - 3000.0).abs() < 1.0,
        "avg expected ~3000ms, got {}",
        avg
    );

    let p95 = stats.p95_ms.expect("p95 should be present");
    assert!(
        (4500.0..=5000.0).contains(&p95),
        "p95 expected ~4800ms, got {}",
        p95
    );

    Ok(())
}

#[tokio::test]
async fn test_task_duration_stats_empty_returns_zero_sample() -> Result<()> {
    let pool = setup_db().await?;
    let stats = JobRepo::get_task_duration_stats(&pool, "default", "nope", 50).await?;
    assert_eq!(stats.sample_size, 0);
    assert!(stats.p50_ms.is_none());
    assert!(stats.avg_ms.is_none());
    Ok(())
}

#[tokio::test]
async fn test_task_duration_stats_excludes_non_completed() -> Result<()> {
    let pool = setup_db().await?;

    // One completed job — should be the only thing counted.
    create_completed_job(&pool, "default", "build", 10).await?;

    // Failed job with timestamps — should NOT be counted.
    let failed_id = JobRepo::create(
        &pool,
        "default",
        "build",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    sqlx::query("UPDATE job SET status='failed', started_at=$1, completed_at=$2 WHERE job_id=$3")
        .bind(Utc::now() - Duration::seconds(100))
        .bind(Utc::now())
        .bind(failed_id)
        .execute(&pool)
        .await?;

    // Pending job — also ignored.
    JobRepo::create(
        &pool,
        "default",
        "build",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    let stats = JobRepo::get_task_duration_stats(&pool, "default", "build", 50).await?;
    assert_eq!(stats.sample_size, 1);

    Ok(())
}

#[tokio::test]
async fn test_task_duration_stats_respects_limit() -> Result<()> {
    let pool = setup_db().await?;

    // 10 runs of 1s each.
    for _ in 0..10 {
        create_completed_job(&pool, "default", "build", 1).await?;
    }
    // 1 outlier 100s run, most recent. With limit=5 the outlier is included; with limit=15 still included.
    create_completed_job(&pool, "default", "build", 100).await?;

    // limit=5 → recent jobs are: the outlier + 4 of the 1s ones. max should be ~100s
    let stats5 = JobRepo::get_task_duration_stats(&pool, "default", "build", 5).await?;
    assert_eq!(stats5.sample_size, 5);
    let max5 = stats5.max_ms.unwrap();
    assert!(
        max5 >= 99_000.0,
        "max with limit=5 should include outlier, got {}",
        max5
    );

    // limit=3 → 3 most recent: outlier + 2 of the 1s ones, max still ~100s
    let stats3 = JobRepo::get_task_duration_stats(&pool, "default", "build", 3).await?;
    assert_eq!(stats3.sample_size, 3);
    assert!(stats3.max_ms.unwrap() >= 99_000.0);

    Ok(())
}

#[tokio::test]
async fn test_recent_durations_ordered_newest_first() -> Result<()> {
    let pool = setup_db().await?;

    // Insert in an order such that the oldest is the longest.
    create_completed_job(&pool, "default", "build", 30).await?;
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    create_completed_job(&pool, "default", "build", 10).await?;
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    create_completed_job(&pool, "default", "build", 20).await?;

    let recent = JobRepo::get_recent_durations(&pool, "default", "build", 10).await?;
    assert_eq!(recent.len(), 3);
    // Newest-first: 20s, 10s, 30s
    assert!((recent[0].duration_ms - 20_000.0).abs() < 1.0);
    assert!((recent[1].duration_ms - 10_000.0).abs() < 1.0);
    assert!((recent[2].duration_ms - 30_000.0).abs() < 1.0);

    Ok(())
}

#[tokio::test]
async fn test_step_duration_stats_aggregates_per_step() -> Result<()> {
    let pool = setup_db().await?;

    // Create three completed jobs with two steps each: "build" and "test".
    // "build" varies between runs; "test" is constant.
    let cases = [(2, 5), (4, 5), (6, 5)];
    for (build_secs, test_secs) in cases {
        let job_id = create_completed_job(&pool, "default", "ci", 100).await?;

        // Insert step rows directly to control timestamps.
        sqlx::query(
            "INSERT INTO job_step \
             (job_id, step_name, action_name, action_type, status, required_tags, runner, \
              started_at, completed_at) \
             VALUES \
             ($1, 'build', 'build-action', 'script', 'completed', '[]'::jsonb, 'local', $2, $3), \
             ($1, 'test',  'test-action',  'script', 'completed', '[]'::jsonb, 'local', $4, $5)",
        )
        .bind(job_id)
        .bind(Utc::now() - Duration::seconds(build_secs))
        .bind(Utc::now())
        .bind(Utc::now() - Duration::seconds(test_secs))
        .bind(Utc::now())
        .execute(&pool)
        .await?;
    }

    let step_stats =
        JobStepRepo::get_step_duration_stats_for_task(&pool, "default", "ci", 50).await?;
    assert_eq!(step_stats.len(), 2);

    let build = step_stats.iter().find(|s| s.step_name == "build").unwrap();
    let test = step_stats.iter().find(|s| s.step_name == "test").unwrap();
    assert_eq!(build.sample_size, 3);
    assert_eq!(test.sample_size, 3);

    // build p50 should be ~4s (median of 2,4,6); test p50 should be ~5s.
    let build_p50 = build.p50_ms.unwrap();
    let test_p50 = test.p50_ms.unwrap();
    assert!(
        (build_p50 - 4000.0).abs() < 100.0,
        "build p50 got {}",
        build_p50
    );
    assert!(
        (test_p50 - 5000.0).abs() < 100.0,
        "test p50 got {}",
        test_p50
    );

    Ok(())
}

#[tokio::test]
async fn test_step_duration_stats_excludes_for_each_instances() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = create_completed_job(&pool, "default", "fanout", 30).await?;

    // Insert placeholder + two instances. Only the placeholder should appear in stats.
    sqlx::query(
        "INSERT INTO job_step \
         (job_id, step_name, action_name, action_type, status, required_tags, runner, \
          started_at, completed_at, loop_source, loop_index) \
         VALUES \
         ($1, 'fanout',    'a', 'script', 'completed', '[]'::jsonb, 'local', $2, $3, NULL, NULL), \
         ($1, 'fanout[0]', 'a', 'script', 'completed', '[]'::jsonb, 'local', $2, $3, 'fanout', 0), \
         ($1, 'fanout[1]', 'a', 'script', 'completed', '[]'::jsonb, 'local', $2, $3, 'fanout', 1)",
    )
    .bind(job_id)
    .bind(Utc::now() - Duration::seconds(10))
    .bind(Utc::now())
    .execute(&pool)
    .await?;

    let stats =
        JobStepRepo::get_step_duration_stats_for_task(&pool, "default", "fanout", 50).await?;
    assert_eq!(stats.len(), 1, "instance rows must be excluded");
    assert_eq!(stats[0].step_name, "fanout");

    Ok(())
}

// ---------------------------------------------------------------------------
// Additional duration-stats tests (findings #1, #5, #6, #10)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_task_duration_stats_single_sample() -> Result<()> {
    let pool = setup_db().await?;

    create_completed_job(&pool, "ws1", "solo", 7).await?;

    let stats = JobRepo::get_task_duration_stats(&pool, "ws1", "solo", 50).await?;
    assert_eq!(stats.sample_size, 1);

    let avg = stats.avg_ms.expect("avg present");
    let p50 = stats.p50_ms.expect("p50 present");
    let p95 = stats.p95_ms.expect("p95 present");
    let min = stats.min_ms.expect("min present");
    let max = stats.max_ms.expect("max present");
    // All aggregates must equal the single observation (7 s = 7000 ms).
    let expected_ms = 7000.0_f64;
    for (label, val) in [
        ("avg", avg),
        ("p50", p50),
        ("p95", p95),
        ("min", min),
        ("max", max),
    ] {
        assert!(
            (val - expected_ms).abs() < 1.0,
            "{label} expected ~{expected_ms} ms, got {val}"
        );
    }

    Ok(())
}

#[tokio::test]
async fn test_task_duration_stats_zero_ms_duration() -> Result<()> {
    let pool = setup_db().await?;

    // Force started_at == completed_at (zero-duration run).
    let job_id = JobRepo::create(
        &pool,
        "ws2",
        "instant",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    let now = Utc::now();
    sqlx::query(
        "UPDATE job SET status='completed', started_at=$1, completed_at=$1 WHERE job_id=$2",
    )
    .bind(now)
    .bind(job_id)
    .execute(&pool)
    .await?;

    let stats = JobRepo::get_task_duration_stats(&pool, "ws2", "instant", 50).await?;
    assert_eq!(stats.sample_size, 1, "zero-duration row must be counted");

    let p50 = stats.p50_ms.expect("p50 present for single sample");
    assert!(
        p50.abs() < 1.0,
        "p50 of a zero-duration run should be ~0 ms, got {p50}"
    );

    Ok(())
}

#[tokio::test]
async fn test_task_duration_stats_excludes_negative_duration() -> Result<()> {
    let pool = setup_db().await?;

    // Force completed_at < started_at (clock skew anomaly).
    let job_id = JobRepo::create(
        &pool,
        "ws3",
        "skewed",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    let now = Utc::now();
    sqlx::query(
        "UPDATE job SET status='completed', started_at=$1, completed_at=$2 WHERE job_id=$3",
    )
    .bind(now) // started_at = now
    .bind(now - Duration::seconds(10)) // completed_at = 10s BEFORE started_at
    .bind(job_id)
    .execute(&pool)
    .await?;

    let stats = JobRepo::get_task_duration_stats(&pool, "ws3", "skewed", 50).await?;
    assert_eq!(
        stats.sample_size, 0,
        "negative-duration row must be excluded; sample_size should be 0"
    );
    assert!(
        stats.avg_ms.is_none(),
        "avg should be None with zero samples"
    );

    Ok(())
}

#[tokio::test]
async fn test_recent_durations_tie_breaker_deterministic() -> Result<()> {
    let pool = setup_db().await?;

    // Create three jobs and then force them all to the same completed_at
    // timestamp so that only job_id ordering distinguishes them.
    let mut ids = Vec::new();
    for secs in [1, 2, 3] {
        let id = create_completed_job(&pool, "ws4", "tied", secs).await?;
        ids.push(id);
    }
    let fixed_ts = Utc::now();
    sqlx::query("UPDATE job SET completed_at=$1 WHERE workspace='ws4' AND task_name='tied'")
        .bind(fixed_ts)
        .execute(&pool)
        .await?;

    let first = JobRepo::get_recent_durations(&pool, "ws4", "tied", 10).await?;
    let second = JobRepo::get_recent_durations(&pool, "ws4", "tied", 10).await?;

    assert_eq!(first.len(), 3);
    assert_eq!(second.len(), 3);

    // Both calls must return identical job_id order.
    let first_ids: Vec<_> = first.iter().map(|r| r.job_id).collect();
    let second_ids: Vec<_> = second.iter().map(|r| r.job_id).collect();
    assert_eq!(
        first_ids, second_ids,
        "order must be deterministic across calls when completed_at is identical"
    );

    Ok(())
}

#[tokio::test]
async fn test_step_duration_stats_includes_for_each_placeholder() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = create_completed_job(&pool, "ws5", "fanned", 60).await?;

    // Placeholder step (loop_source IS NULL) — should appear in stats.
    // Two for-each instances (loop_source = 'fanout') — must NOT appear.
    sqlx::query(
        "INSERT INTO job_step \
         (job_id, step_name, action_name, action_type, status, required_tags, runner, \
          started_at, completed_at, loop_source, loop_index, for_each_expr) \
         VALUES \
         ($1, 'fanout',    'a', 'script', 'completed', '[]'::jsonb, 'local', $2, $3, NULL,     NULL, '[1,2]'), \
         ($1, 'fanout[0]', 'a', 'script', 'completed', '[]'::jsonb, 'local', $2, $3, 'fanout', 0,    NULL  ), \
         ($1, 'fanout[1]', 'a', 'script', 'completed', '[]'::jsonb, 'local', $2, $3, 'fanout', 1,    NULL  )",
    )
    .bind(job_id)
    .bind(Utc::now() - Duration::seconds(30))
    .bind(Utc::now())
    .execute(&pool)
    .await?;

    let stats = JobStepRepo::get_step_duration_stats_for_task(&pool, "ws5", "fanned", 50).await?;
    assert_eq!(
        stats.len(),
        1,
        "only the placeholder should appear, not instances"
    );
    assert_eq!(stats[0].step_name, "fanout");
    assert_eq!(stats[0].sample_size, 1);
    // Placeholder duration spans 30 s.
    let p50 = stats[0].p50_ms.expect("p50 present");
    assert!(
        (p50 - 30_000.0).abs() < 100.0,
        "placeholder p50 should be ~30 000 ms, got {p50}"
    );

    Ok(())
}

#[tokio::test]
async fn test_step_duration_stats_handles_partial_coverage() -> Result<()> {
    let pool = setup_db().await?;

    // 3 jobs: only the most recent has a "cleanup" step.
    // All jobs have a "build" step.
    for i in 0..3_i64 {
        let job_id = create_completed_job(&pool, "ws6", "partial", 10).await?;
        let started = Utc::now() - Duration::seconds(5);
        let completed = Utc::now();

        // build step present in every job
        sqlx::query(
            "INSERT INTO job_step \
             (job_id, step_name, action_name, action_type, status, required_tags, runner, \
              started_at, completed_at) \
             VALUES ($1, 'build', 'b', 'script', 'completed', '[]'::jsonb, 'local', $2, $3)",
        )
        .bind(job_id)
        .bind(started)
        .bind(completed)
        .execute(&pool)
        .await?;

        // cleanup step only in the most-recently created job (i == 2)
        if i == 2 {
            sqlx::query(
                "INSERT INTO job_step \
                 (job_id, step_name, action_name, action_type, status, required_tags, runner, \
                  started_at, completed_at) \
                 VALUES ($1, 'cleanup', 'c', 'script', 'completed', '[]'::jsonb, 'local', $2, $3)",
            )
            .bind(job_id)
            .bind(started)
            .bind(completed)
            .execute(&pool)
            .await?;
        }
    }

    let stats = JobStepRepo::get_step_duration_stats_for_task(&pool, "ws6", "partial", 50).await?;

    // Both "build" and "cleanup" should appear.
    assert!(
        stats.iter().any(|s| s.step_name == "build"),
        "build missing"
    );
    let cleanup = stats
        .iter()
        .find(|s| s.step_name == "cleanup")
        .expect("cleanup missing");
    assert_eq!(
        cleanup.sample_size, 1,
        "cleanup should have exactly 1 sample"
    );

    Ok(())
}

// ─── Worker reservation via affinity + exclusive (post-042) ─────────────
//
// The user-facing guarantee of migration 042: a worker configured with
// `tags: ["batch-runner"], exclusive: true` accepts ONLY steps that
// explicitly request the tag AND refuses any step that doesn't. This is
// the "how do I preserve a worker for a specific job" answer post-042.

#[tokio::test]
async fn test_exclusive_worker_reserves_worker_for_matching_steps_only() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "reservation-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Two steps, both script actions:
    //   - "generic-step": no tags, an ordinary script step
    //   - "batch-step":   tags=["batch-runner"], explicitly asking for the reserved worker
    JobStepRepo::create_steps(
        &pool,
        &[
            NewJobStep {
                job_id,
                step_name: "generic-step".to_string(),
                action_name: "hello".to_string(),
                action_type: "script".to_string(),
                status: "ready".to_string(),
                required_ability: "script".to_string(),
                required_tags: vec![],
                runner: "local".to_string(),
                ..Default::default()
            },
            NewJobStep {
                job_id,
                step_name: "batch-step".to_string(),
                action_name: "batch".to_string(),
                action_type: "script".to_string(),
                status: "ready".to_string(),
                required_ability: "script".to_string(),
                required_tags: vec!["batch-runner".to_string()],
                runner: "local".to_string(),
                ..Default::default()
            },
        ],
    )
    .await?;

    // Special worker: script-capable, tagged with "batch-runner", exclusive.
    // Under 042 affinity+exclusive semantics: only steps requesting the
    // "batch-runner" tag can reach it, AND any step it takes must have
    // asked for "batch-runner" explicitly.
    let special = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        special,
        "special-worker",
        &["script".to_string()],
        &["batch-runner".to_string()],
        true,
        None,
    )
    .await?;

    // Special worker claims → gets the batch-step, NOT the generic one.
    let first = JobStepRepo::claim_ready_step(
        &pool,
        &["script".to_string()],
        &["batch-runner".to_string()],
        true,
        special,
    )
    .await?
    .expect("special worker should claim the batch step");
    assert_eq!(
        first.step_name, "batch-step",
        "special worker must never touch the generic step"
    );

    // Claim again → nothing left for the exclusive worker (the generic
    // step doesn't have the batch-runner tag, so the reservation clause
    // blocks it).
    let none = JobStepRepo::claim_ready_step(
        &pool,
        &["script".to_string()],
        &["batch-runner".to_string()],
        true,
        special,
    )
    .await?;
    assert!(
        none.is_none(),
        "generic step must not leak onto the exclusive worker"
    );

    // A generic worker (no tags, not exclusive) picks up the generic step.
    let generic = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        generic,
        "generic-worker",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;
    let claimed =
        JobStepRepo::claim_ready_step(&pool, &["script".to_string()], &[], false, generic)
            .await?
            .expect("generic worker should claim the generic step");
    assert_eq!(claimed.step_name, "generic-step");

    Ok(())
}

// A non-exclusive tagged worker (the default) still claims untagged
// steps opportunistically. This is the 042 flip: pre-042, a `tags: ["x"]`
// worker would reject any step that didn't tolerate "x". Post-042, only
// `exclusive: true` restores that behaviour.
#[tokio::test]
async fn test_non_exclusive_tagged_worker_claims_untagged_step() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "opportunistic-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    JobStepRepo::create_steps(
        &pool,
        &[NewJobStep {
            job_id,
            step_name: "no-tag-step".to_string(),
            action_name: "run".to_string(),
            action_type: "script".to_string(),
            status: "ready".to_string(),
            required_ability: "script".to_string(),
            required_tags: vec![],
            runner: "local".to_string(),
            action_spec: Some(serde_json::json!({"script": "echo ok"})),
            ..Default::default()
        }],
    )
    .await?;

    // Tagged, non-exclusive worker.
    let worker = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        worker,
        "gpu-worker-not-exclusive",
        &["script".to_string()],
        &["gpu".to_string()],
        false,
        None,
    )
    .await?;

    let claimed = JobStepRepo::claim_ready_step(
        &pool,
        &["script".to_string()],
        &["gpu".to_string()],
        false,
        worker,
    )
    .await?
    .expect("non-exclusive tagged worker still picks up untagged work");
    assert_eq!(claimed.step_name, "no-tag-step");

    Ok(())
}

// Sweep must count an exclusive worker as unavailable for steps that
// don't request all of its tags — mirrors the claim SQL exactly.
#[tokio::test]
async fn test_sweep_treats_exclusive_worker_as_unmatched_for_untagged_steps() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "sweep-exclusive-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;

    // Untagged step, ready and old enough to be picked up by the sweep.
    JobStepRepo::create_steps(
        &pool,
        &[NewJobStep {
            job_id,
            step_name: "orphan".to_string(),
            action_name: "run".to_string(),
            action_type: "script".to_string(),
            status: "ready".to_string(),
            required_ability: "script".to_string(),
            required_tags: vec![],
            runner: "local".to_string(),
            action_spec: Some(serde_json::json!({"script": "echo ok"})),
            ..Default::default()
        }],
    )
    .await?;
    sqlx::query("UPDATE job_step SET ready_at = NOW() - INTERVAL '5 minutes' WHERE job_id = $1")
        .bind(job_id)
        .execute(&pool)
        .await?;

    // Only active worker is exclusive with tags=["gpu"] — refuses this
    // untagged step, so the sweep should surface it as unmatched.
    let excl = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        excl,
        "exclusive-gpu-worker",
        &["script".to_string()],
        &["gpu".to_string()],
        true,
        None,
    )
    .await?;
    let unmatched = JobStepRepo::get_unmatched_ready_steps(&pool, 60.0).await?;
    assert_eq!(unmatched.len(), 1);
    assert_eq!(unmatched[0].step_name, "orphan");

    Ok(())
}

// ─── Regression: agent steps must be claimable by agent-capable workers ───────

fn agent_step(job_id: Uuid, name: &str) -> NewJobStep {
    NewJobStep {
        action_ref: None,
        task_workspace: None,
        task_ref: None,
        task_revision: None,
        ref_template: None,
        job_id,
        step_name: name.to_string(),
        action_name: "summarise".to_string(),
        action_type: "agent".to_string(),
        action_image: None,
        action_spec: None,
        input: None,
        status: "ready".to_string(),
        required_ability: "agent".to_string(),
        required_tags: vec![],
        runner: "none".to_string(),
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

/// Agent dispatch moved worker-side in a8aa1c6 (2026-03-23); the retry commit
/// ed67c76 (2026-04-08) re-added `'agent'` to the claim query's `NOT IN` list,
/// making agent steps unclaimable by anyone. A worker advertising the `agent`
/// capability must be able to claim an `action_type = 'agent'` step.
#[tokio::test]
async fn test_claim_agent_step_claimable_by_agent_capable_worker() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = JobRepo::create(
        &pool,
        "default",
        "agent-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    JobStepRepo::create_steps(&pool, &[agent_step(job_id, "think")]).await?;

    // A script-only worker must NOT get it (capability mismatch, unchanged).
    let script_worker = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        script_worker,
        "script-w",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;
    let claimed =
        JobStepRepo::claim_ready_step(&pool, &["script".to_string()], &[], false, script_worker)
            .await?;
    assert!(
        claimed.is_none(),
        "script-only worker must not claim an agent step"
    );

    // An agent-capable worker MUST get it.
    let agent_worker = Uuid::new_v4();
    WorkerRepo::register(
        &pool,
        agent_worker,
        "agent-w",
        &["agent".to_string()],
        &[],
        false,
        None,
    )
    .await?;
    let claimed =
        JobStepRepo::claim_ready_step(&pool, &["agent".to_string()], &[], false, agent_worker)
            .await?
            .expect("agent-capable worker must claim the agent step");
    assert_eq!(claimed.step_name, "think");
    assert_eq!(claimed.status, "running");
    assert_eq!(claimed.worker_id, Some(agent_worker));
    Ok(())
}

/// The unmatched-step sweep must mirror the claim exclusion set: a ready agent
/// step with no agent-capable worker online is "unmatched" and must be reported
/// so recovery can fail it instead of leaving it ready forever.
#[tokio::test]
async fn test_unmatched_sweep_reports_agent_step_without_agent_worker() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = JobRepo::create(
        &pool,
        "default",
        "agent-test",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    JobStepRepo::create_steps(&pool, &[agent_step(job_id, "think")]).await?;
    // Only a script worker is active.
    WorkerRepo::register(
        &pool,
        Uuid::new_v4(),
        "script-w",
        &["script".to_string()],
        &[],
        false,
        None,
    )
    .await?;
    // Age the ready_at past the timeout.
    sqlx::query("UPDATE job_step SET ready_at = NOW() - interval '10 minutes' WHERE job_id = $1")
        .bind(job_id)
        .execute(&pool)
        .await?;

    let unmatched = JobStepRepo::get_unmatched_ready_steps(&pool, 60.0).await?;
    assert!(
        unmatched
            .iter()
            .any(|s| s.job_id == job_id && s.step_name == "think"),
        "agent step with no agent worker must be reported as unmatched: {unmatched:?}"
    );
    Ok(())
}

// ─── Plan A / Task 1: settlement helpers ─────────────────────────────────────

fn plain_step(job_id: Uuid, name: &str, status: &str) -> NewJobStep {
    NewJobStep {
        action_ref: None,
        task_workspace: None,
        task_ref: None,
        task_revision: None,
        ref_template: None,
        job_id,
        step_name: name.to_string(),
        action_name: "noop".to_string(),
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

#[tokio::test]
async fn test_job_mark_cancelled_sets_completed_at() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = JobRepo::create(
        &pool,
        "default",
        "t",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    JobRepo::mark_cancelled(&pool, job_id).await?;
    let job = JobRepo::get(&pool, job_id).await?.unwrap();
    assert_eq!(job.status, "cancelled");
    assert!(
        job.completed_at.is_some(),
        "mark_cancelled must stamp completed_at"
    );
    Ok(())
}

#[tokio::test]
async fn test_fail_non_terminal_steps_only_touches_live_rows() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = JobRepo::create(
        &pool,
        "default",
        "t",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            plain_step(job_id, "done", "completed"),
            plain_step(job_id, "waiting", "pending"),
            plain_step(job_id, "queued", "ready"),
        ],
    )
    .await?;
    let n = JobStepRepo::fail_non_terminal_steps(&pool, job_id, "init exploded").await?;
    assert_eq!(n, 2);
    let steps = JobStepRepo::get_steps_for_job(&pool, job_id).await?;
    let by: std::collections::HashMap<_, _> =
        steps.iter().map(|s| (s.step_name.as_str(), s)).collect();
    assert_eq!(by["done"].status, "completed", "terminal rows untouched");
    assert_eq!(by["waiting"].status, "failed");
    assert_eq!(
        by["waiting"].error_message.as_deref(),
        Some("init exploded")
    );
    assert_eq!(by["queued"].status, "failed");
    assert!(by["queued"].completed_at.is_some());
    Ok(())
}

/// Creation-time compensation writes the failed steps and the failed job in
/// one transaction, so the two can never be half-applied. Rolling the
/// transaction back must leave both untouched.
#[tokio::test]
async fn test_compensation_writes_are_atomic() -> Result<()> {
    let pool = setup_db().await?;

    let job_id = JobRepo::create(
        &pool,
        "default",
        "t",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    JobStepRepo::create_steps(&pool, &[plain_step(job_id, "s", "ready")]).await?;

    // Both writes inside a rolled-back transaction: neither may survive.
    let mut tx = pool.begin().await?;
    JobStepRepo::fail_non_terminal_steps_tx(&mut *tx, job_id, "boom").await?;
    JobRepo::mark_failed_tx(&mut *tx, job_id).await?;
    tx.rollback().await?;

    assert_eq!(
        JobRepo::get(&pool, job_id).await?.unwrap().status,
        "pending"
    );
    assert_eq!(
        JobStepRepo::get_steps_for_job(&pool, job_id).await?[0].status,
        "ready"
    );

    // Committing applies both together.
    let mut tx = pool.begin().await?;
    JobStepRepo::fail_non_terminal_steps_tx(&mut *tx, job_id, "boom").await?;
    JobRepo::mark_failed_tx(&mut *tx, job_id).await?;
    tx.commit().await?;

    assert_eq!(JobRepo::get(&pool, job_id).await?.unwrap().status, "failed");
    let step = &JobStepRepo::get_steps_for_job(&pool, job_id).await?[0];
    assert_eq!(step.status, "failed");
    assert_eq!(step.error_message.as_deref(), Some("boom"));
    Ok(())
}

/// `get_settled_descendants_with_running_parent_step` must be scoped to
/// `source_type = 'task'` descendants only. `agent_tool` children are
/// propagated only by normal step completion (`propagate_to_parent`'s
/// dedicated `agent_tool` branch), and an agent-tool child that would be born
/// terminal is rejected outright at creation by `agent_task_tool` — so an
/// `agent_tool` child is never this predicate's business, and including one
/// would match permanently (the parent agent step stays `running` across tool
/// calls) and re-fire its hooks on every unrelated sibling-step completion.
#[tokio::test]
async fn test_get_settled_descendants_with_running_parent_step_excludes_agent_tool() -> Result<()> {
    let pool = setup_db().await?;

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

    // The parent step that "spawned" both children is still running.
    JobStepRepo::create_steps(&pool, &[plain_step(parent_id, "step-a", "running")]).await?;

    // An agent_tool child settled (completed) while the parent agent step is
    // running — this must NOT be treated as a synchronously-settled type:task
    // child; agent-tool results reach the agent step only through normal step
    // completion, and a terminal-at-creation one is rejected at creation.
    let agent_tool_child_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "child-task",
        "distributed",
        None,
        "agent_tool",
        Some(&parent_id.to_string()),
        Some(parent_id),
        Some("step-a"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    JobRepo::mark_completed(&pool, agent_tool_child_id, None).await?;

    let settled =
        JobRepo::get_settled_descendants_with_running_parent_step(&pool, parent_id).await?;
    assert!(
        settled.is_empty(),
        "agent_tool child must not match the settled-child predicate: {settled:?}"
    );

    // A type:task child settled (completed) while the parent step is
    // running — this IS the synchronous-settle-at-creation case the
    // predicate exists to find.
    let task_child_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "child-task",
        "distributed",
        None,
        "task",
        Some(&parent_id.to_string()),
        Some(parent_id),
        Some("step-a"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    JobRepo::mark_completed(&pool, task_child_id, None).await?;

    let settled =
        JobRepo::get_settled_descendants_with_running_parent_step(&pool, parent_id).await?;
    assert_eq!(
        settled.len(),
        1,
        "exactly the task-sourced child should be returned: {settled:?}"
    );
    assert_eq!(settled[0].job_id, task_child_id);

    Ok(())
}

/// `get_settled_descendants_with_running_parent_step` must walk the WHOLE
/// descendant chain, not just direct children. P → C → G, where G settled at
/// creation while C's spawning step is still `running` and C itself is not
/// terminal: nothing else will ever reach G (no step of C completes, so C's
/// orchestration never runs), so reconciliation rooted at P must find it.
#[tokio::test]
async fn test_get_settled_descendants_walks_grandchildren() -> Result<()> {
    let pool = setup_db().await?;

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
    JobStepRepo::create_steps(&pool, &[plain_step(parent_id, "p-step", "running")]).await?;

    // C: a type:task child of P, still running, with its own running task step.
    let child_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "child-task",
        "distributed",
        None,
        "task",
        Some(&parent_id.to_string()),
        Some(parent_id),
        Some("p-step"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    JobStepRepo::create_steps(&pool, &[plain_step(child_id, "c-step", "running")]).await?;

    // G: a type:task grandchild that settled at creation under C's running step.
    let grandchild_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "grandchild-task",
        "distributed",
        None,
        "task",
        Some(&child_id.to_string()),
        Some(child_id),
        Some("c-step"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    JobRepo::mark_completed(&pool, grandchild_id, None).await?;

    let settled =
        JobRepo::get_settled_descendants_with_running_parent_step(&pool, parent_id).await?;
    assert_eq!(
        settled.len(),
        1,
        "the settled grandchild must be found from the root: {settled:?}"
    );
    assert_eq!(settled[0].job_id, grandchild_id);

    // Simulate G's terminal handling: its parent step completes, C settles.
    // G no longer matches (its parent step is no longer running) and C now
    // does (P's step is still running and C has no live step of its own).
    JobStepRepo::mark_completed(&pool, child_id, "c-step", None).await?;
    JobRepo::mark_completed(&pool, child_id, None).await?;
    let settled =
        JobRepo::get_settled_descendants_with_running_parent_step(&pool, parent_id).await?;
    assert_eq!(
        settled.len(),
        1,
        "after G propagates into C, only C matches: {settled:?}"
    );
    assert_eq!(settled[0].job_id, child_id);

    Ok(())
}

/// Rows must come back deepest-first so that handling a deep descendant
/// propagates into its own parent before a shallower sibling branch is
/// handled. Two independent branches under P: a settled direct child, and a
/// running child whose own grandchild settled.
#[tokio::test]
async fn test_get_settled_descendants_orders_deepest_first() -> Result<()> {
    let pool = setup_db().await?;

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
    JobStepRepo::create_steps(
        &pool,
        &[
            plain_step(parent_id, "shallow", "running"),
            plain_step(parent_id, "deep", "running"),
        ],
    )
    .await?;

    // Branch 1: a settled direct child (depth 1).
    let shallow_child = JobRepo::create_with_parent(
        &pool,
        "default",
        "shallow-child",
        "distributed",
        None,
        "task",
        Some(&parent_id.to_string()),
        Some(parent_id),
        Some("shallow"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    JobRepo::mark_completed(&pool, shallow_child, None).await?;

    // Branch 2: a running child whose own grandchild settled (depth 2).
    let mid_child = JobRepo::create_with_parent(
        &pool,
        "default",
        "mid-child",
        "distributed",
        None,
        "task",
        Some(&parent_id.to_string()),
        Some(parent_id),
        Some("deep"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    JobStepRepo::create_steps(&pool, &[plain_step(mid_child, "m-step", "running")]).await?;
    let deep_grandchild = JobRepo::create_with_parent(
        &pool,
        "default",
        "deep-grandchild",
        "distributed",
        None,
        "task",
        Some(&mid_child.to_string()),
        Some(mid_child),
        Some("m-step"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    JobRepo::mark_completed(&pool, deep_grandchild, None).await?;

    let settled =
        JobRepo::get_settled_descendants_with_running_parent_step(&pool, parent_id).await?;
    assert_eq!(settled.len(), 2, "both branches must be found: {settled:?}");
    assert_eq!(
        settled[0].job_id, deep_grandchild,
        "deepest descendant must come first: {settled:?}"
    );
    assert_eq!(settled[1].job_id, shallow_child);

    Ok(())
}

/// A terminal descendant whose own worker is still executing a step must NOT
/// be reconciled: a cancelled child keeps its cancellation signal (and its
/// final log lines) until the worker acknowledges. Only once every step of
/// the child is settled may reconciliation consume its terminal handling.
#[tokio::test]
async fn test_get_settled_descendants_excludes_jobs_with_live_steps() -> Result<()> {
    let pool = setup_db().await?;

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
    JobStepRepo::create_steps(&pool, &[plain_step(parent_id, "p-step", "running")]).await?;

    // A cancelled type:task child whose own step is still running on a worker.
    let child_id = JobRepo::create_with_parent(
        &pool,
        "default",
        "child-task",
        "distributed",
        None,
        "task",
        Some(&parent_id.to_string()),
        Some(parent_id),
        Some("p-step"),
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    JobStepRepo::create_steps(&pool, &[plain_step(child_id, "live", "running")]).await?;
    JobRepo::mark_cancelled(&pool, child_id).await?;

    let settled =
        JobRepo::get_settled_descendants_with_running_parent_step(&pool, parent_id).await?;
    assert!(
        settled.is_empty(),
        "a cancelled child with a live step must not be reconciled yet: {settled:?}"
    );

    // A `claimed` step is equally live — the worker owns it.
    sqlx::query("UPDATE job_step SET status = 'claimed' WHERE job_id = $1 AND step_name = $2")
        .bind(child_id)
        .bind("live")
        .execute(&pool)
        .await?;
    let settled =
        JobRepo::get_settled_descendants_with_running_parent_step(&pool, parent_id).await?;
    assert!(
        settled.is_empty(),
        "a claimed step is still live: {settled:?}"
    );

    // Once the worker acknowledges the cancellation, the child is quiescent
    // and reconciliation may consume its terminal handling.
    sqlx::query("UPDATE job_step SET status = 'cancelled', completed_at = NOW() WHERE job_id = $1 AND step_name = $2")
        .bind(child_id)
        .bind("live")
        .execute(&pool)
        .await?;
    let settled =
        JobRepo::get_settled_descendants_with_running_parent_step(&pool, parent_id).await?;
    assert_eq!(
        settled.len(),
        1,
        "a quiescent cancelled child must be reconciled: {settled:?}"
    );
    assert_eq!(settled[0].job_id, child_id);

    Ok(())
}

// ─── Plan B / Task 1: seeding carried-over rows ──────────────────────────────

#[tokio::test]
async fn test_seed_steps_tx_overwrites_status_output_and_flags_row() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = JobRepo::create(
        &pool,
        "default",
        "t",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    JobStepRepo::create_steps(
        &pool,
        &[
            plain_step(job_id, "a", "ready"),
            plain_step(job_id, "b", "pending"),
            plain_step(job_id, "c", "pending"),
        ],
    )
    .await?;

    let mut tx = pool.begin().await?;
    JobStepRepo::seed_steps_tx(
        &mut tx,
        job_id,
        &[
            Seed {
                step_name: "a".into(),
                status: "completed".into(),
                output: Some(json!({"k": 1})),
                error_message: None,
                skip_reason: None,
            },
            Seed {
                step_name: "b".into(),
                status: "failed".into(),
                output: None,
                error_message: Some("old boom".into()),
                skip_reason: None,
            },
            Seed {
                step_name: "c".into(),
                status: "skipped".into(),
                output: None,
                error_message: None,
                skip_reason: Some("condition".into()),
            },
        ],
    )
    .await?;
    tx.commit().await?;

    let by: std::collections::HashMap<_, _> = JobStepRepo::get_steps_for_job(&pool, job_id)
        .await?
        .into_iter()
        .map(|s| (s.step_name.clone(), s))
        .collect();
    assert_eq!(by["a"].status, "completed");
    assert_eq!(by["a"].output.as_ref().unwrap()["k"], 1);
    assert!(by["a"].carried_over);
    assert!(
        sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
            "SELECT ready_at FROM job_step WHERE job_id=$1 AND step_name='a'"
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await?
        .is_none(),
        "ready_at cleared on a seeded root row"
    );
    assert!(by["a"].completed_at.is_some());
    assert_eq!(by["b"].status, "failed");
    assert_eq!(by["b"].error_message.as_deref(), Some("old boom"));
    assert!(by["b"].carried_over);
    assert_eq!(by["c"].status, "skipped");
    assert_eq!(by["c"].skip_reason.as_deref(), Some("condition"));
    Ok(())
}

#[tokio::test]
async fn test_seed_steps_tx_unknown_step_aborts() -> Result<()> {
    let pool = setup_db().await?;
    let job_id = JobRepo::create(
        &pool,
        "default",
        "t",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
    )
    .await?;
    JobStepRepo::create_steps(&pool, &[plain_step(job_id, "a", "ready")]).await?;
    let mut tx = pool.begin().await?;
    let err = JobStepRepo::seed_steps_tx(
        &mut tx,
        job_id,
        &[Seed {
            step_name: "ghost".into(),
            status: "completed".into(),
            output: None,
            error_message: None,
            skip_reason: None,
        }],
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("ghost"), "{err:#}");
    Ok(())
}

/// The forward side of `source_job_id` lineage: a source's Restarts and
/// Re-runs, newest first. A hook job also carries `source_job_id` (migration
/// 048) but is not a new run; another source's restart is not listed.
#[tokio::test]
async fn test_list_derived_runs_lists_restarts_and_reruns_newest_first() -> Result<()> {
    let pool = setup_db().await?;

    async fn insert(
        pool: &PgPool,
        source_type: &str,
        source_job_id: Option<Uuid>,
        restart_from_step: Option<&str>,
        minutes_ago: i32,
    ) -> Result<Uuid> {
        let job_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO job (job_id, workspace, task_name, mode, status, source_type, \
                              source_job_id, restart_from_step, created_at) \
             VALUES ($1, 'default', 't', 'distributed', 'failed', $2, $3, $4, \
                     NOW() - make_interval(mins => $5))",
        )
        .bind(job_id)
        .bind(source_type)
        .bind(source_job_id)
        .bind(restart_from_step)
        .bind(minutes_ago)
        .execute(pool)
        .await?;
        Ok(job_id)
    }

    let source = insert(&pool, "api", None, None, 60).await?;
    let other = insert(&pool, "api", None, None, 60).await?;
    let restart = insert(&pool, "restart", Some(source), Some("b"), 30).await?;
    let _hook = insert(&pool, "hook", Some(source), None, 20).await?;
    let rerun = insert(&pool, "rerun", Some(source), None, 10).await?;
    let _other_restart = insert(&pool, "restart", Some(other), Some("a"), 5).await?;

    let rows = JobRepo::list_derived_runs(&pool, source).await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.job_id).collect();
    assert_eq!(ids, vec![rerun, restart], "newest first, hook excluded");
    assert_eq!(rows[0].source_type, "rerun");
    assert_eq!(rows[0].restart_from_step, None);
    assert_eq!(rows[1].source_type, "restart");
    assert_eq!(rows[1].restart_from_step.as_deref(), Some("b"));
    assert_eq!(rows[1].workspace, "default");
    assert_eq!(rows[1].task_name, "t");
    assert_eq!(rows[1].status, "failed");

    // A run with nothing derived from it, and a derived run itself.
    assert!(JobRepo::list_derived_runs(&pool, rerun).await?.is_empty());
    Ok(())
}

/// Restart failed steps (spec 2026-11-02 § 4.4): `RestartLineage` writes
/// exactly one of `restart_from_step` / `restart_from_steps`, and both
/// `JobRepo::get` and `list_derived_runs` read it back.
#[tokio::test]
async fn test_restart_lineage_round_trips_through_job_and_derived_runs() -> Result<()> {
    use stroem_db::RestartLineage;
    let pool = setup_db().await?;
    let source = JobRepo::create_with_parent(
        &pool,
        "default",
        "t",
        "distributed",
        None,
        "api",
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    let starts = vec!["a".to_string(), "b".to_string()];
    let all_failed = JobRepo::create_with_parent(
        &pool,
        "default",
        "t",
        "distributed",
        None,
        "restart",
        None,
        None,
        None,
        None,
        None,
        None,
        Some(source),
        Some(RestartLineage::FromSteps(&starts)),
    )
    .await?;
    let one_step = JobRepo::create_with_parent(
        &pool,
        "default",
        "t",
        "distributed",
        None,
        "restart",
        None,
        None,
        None,
        None,
        None,
        None,
        Some(source),
        Some(RestartLineage::FromStep("c")),
    )
    .await?;

    let row = JobRepo::get(&pool, all_failed).await?.unwrap();
    assert_eq!(row.restart_from_step, None);
    assert_eq!(row.restart_from_steps, Some(starts.clone()));
    let row = JobRepo::get(&pool, one_step).await?.unwrap();
    assert_eq!(row.restart_from_step.as_deref(), Some("c"));
    assert_eq!(row.restart_from_steps, None);
    let row = JobRepo::get(&pool, source).await?.unwrap();
    assert_eq!(
        (row.restart_from_step, row.restart_from_steps),
        (None, None)
    );

    let derived = JobRepo::list_derived_runs(&pool, source).await?;
    let by_id = |id: Uuid| derived.iter().find(|r| r.job_id == id).unwrap();
    assert_eq!(by_id(all_failed).restart_from_steps, Some(starts));
    assert_eq!(by_id(all_failed).restart_from_step, None);
    assert_eq!(by_id(one_step).restart_from_steps, None);
    assert_eq!(by_id(one_step).restart_from_step.as_deref(), Some("c"));
    Ok(())
}
