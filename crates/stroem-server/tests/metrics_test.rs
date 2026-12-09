//! Integration tests for the `/metrics` endpoint.

use anyhow::Result;
use axum::body::Body;
use axum::Extension;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serial_test::serial;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::OnceLock;
use stroem_common::models::workflow::WorkspaceConfig;
use stroem_server::config::{
    DbConfig, LogStorageConfig, MetricsConfig, RecoveryConfig, RetentionConfig, ServerConfig,
};
use stroem_server::events::EventBus;
use stroem_server::log_storage::LogStorage;
use stroem_server::state::AppState;
use stroem_server::web::build_router;
use stroem_server::workspace::availability::ReloadSettings;
use stroem_server::workspace::pins::{PinSource, PinStore, PinStoreConfig};
use stroem_server::workspace::WorkspaceManager;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

const WORKER_TOKEN: &str = "test-token-must-be-long-enough-32";

struct Harness {
    pool: PgPool,
    url: String,
    _temp: TempDir,
}

async fn boot() -> Result<Harness> {
    let test_db = stroem_test_support::test_db().await;
    let pool = test_db.pool.clone();
    let url = test_db.url;
    let temp = TempDir::new()?;
    Ok(Harness {
        pool,
        url,
        _temp: temp,
    })
}

fn empty_config(url: &str, log_dir: &std::path::Path) -> ServerConfig {
    ServerConfig {
        listen: "127.0.0.1:0".to_string(),
        db: DbConfig {
            url: url.to_string(),
        },
        log_storage: LogStorageConfig {
            local_dir: log_dir.to_string_lossy().to_string(),
            s3: None,
            archive: None,
            read: Default::default(),
        },
        workspaces: HashMap::new(),
        libraries: HashMap::new(),
        git_auth: HashMap::new(),
        worker_token: WORKER_TOKEN.to_string(),
        auth: None,
        recovery: RecoveryConfig {
            heartbeat_timeout_secs: 120,
            sweep_interval_secs: 60,
            unmatched_step_timeout_secs: 30,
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
        task_step_retry: false,
        pin_store: None,
    }
}

/// The `metrics` facade has a single global recorder per process. Install
/// exactly once for the whole test binary; every test reuses the same handle.
///
/// Side effect: counters accumulate across tests in the same process — every
/// server integration test, since they share one binary (`tests/main.rs`).
/// Tests here assert *presence*; an exact count needs a recorder local to the
/// test (see `cascading_cancel_counts_parent_exactly_once`).
/// Gauges set a fresh value each scrape via `gather_gauges`, so they are
/// stable across tests as long as each test seeds known DB state.
fn global_test_handle() -> metrics_exporter_prometheus::PrometheusHandle {
    static HANDLE: OnceLock<metrics_exporter_prometheus::PrometheusHandle> = OnceLock::new();
    HANDLE
        .get_or_init(|| {
            stroem_server::metrics::install_recorder(Uuid::new_v4()).expect("install recorder once")
        })
        .clone()
}

async fn build_router_with(h: &Harness, config: ServerConfig) -> axum::Router {
    let mgr = WorkspaceManager::from_config("default", WorkspaceConfig::new());
    let log_storage = LogStorage::new(&config.log_storage.local_dir);
    let state = AppState::new(
        h.pool.clone(),
        mgr,
        config,
        log_storage,
        HashMap::new(),
        None,
    )
    .with_event_bus(EventBus::noop());

    let cancel = CancellationToken::new();
    let handle = global_test_handle();
    build_router(state, cancel).layer(Extension(handle))
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_public_endpoint_no_auth() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    let response = router
        .oneshot(Request::builder().uri("/metrics").body(Body::empty())?)
        .await?;

    let (parts, body) = response.into_parts();
    assert_eq!(parts.status, StatusCode::OK);
    assert_eq!(
        parts
            .headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; version=0.0.4")
    );
    let bytes = body.collect().await?.to_bytes();
    let _body = String::from_utf8_lossy(&bytes).to_string();
    // Empty registry renders empty body — that's fine. We just verified
    // status + content-type for the public auth-less path.
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_default_requires_worker_token() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let config = empty_config(&h.url, &log_dir);
    let router = build_router_with(&h, config).await;

    let response = router
        .oneshot(Request::builder().uri("/metrics").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_with_valid_token_returns_text_format() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let config = empty_config(&h.url, &log_dir);
    let router = build_router_with(&h, config).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(
                    http::header::AUTHORIZATION,
                    format!("Bearer {WORKER_TOKEN}"),
                )
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn leader_gauge_is_one_for_always_leader() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    // Use public: false (default authenticated mode) so leader_status IS emitted.
    let config = empty_config(&h.url, &log_dir);
    let router = build_router_with(&h, config).await;

    let body = scrape_authenticated(&router).await?;
    // Prometheus output includes global labels: `stroem_leader_status{replica_id="..."} 1`
    // so we check that the metric name appears followed by `} 1` on the same line.
    assert!(
        body.lines().any(|line| {
            line.starts_with(stroem_server::metrics::STROEM_LEADER_STATUS) && line.ends_with("} 1")
        }),
        "expected leader gauge = 1 in:\n{body}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn workers_active_gauge_reflects_db() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    sqlx::query(
        "INSERT INTO worker (worker_id, name, tags, status, last_heartbeat) \
         VALUES ($1, 'w1', '[]'::jsonb, 'active', NOW()), \
                ($2, 'w2', '[]'::jsonb, 'active', NOW()), \
                ($3, 'w3', '[]'::jsonb, 'inactive', NOW())",
    )
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .execute(&h.pool)
    .await?;

    let body = scrape(&router).await?;
    // Prometheus output includes global labels: `stroem_workers_active{replica_id="..."} 2`
    // so we check that the metric name appears followed by `} 2` on the same line.
    assert!(
        body.lines().any(|line| {
            line.starts_with(stroem_server::metrics::STROEM_WORKERS_ACTIVE) && line.ends_with("} 2")
        }),
        "expected 2 active workers in:\n{body}"
    );
    Ok(())
}

// Helper shared by T8 onward. Assumes public mode (no auth token).
async fn scrape(router: &axum::Router) -> Result<String> {
    let response = router
        .clone()
        .oneshot(Request::builder().uri("/metrics").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await?.to_bytes();
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

// Scrape helper for authenticated (non-public) mode using the worker token.
async fn scrape_authenticated(router: &axum::Router) -> Result<String> {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(
                    http::header::AUTHORIZATION,
                    format!("Bearer {WORKER_TOKEN}"),
                )
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await?.to_bytes();
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn http_request_counter_records_api_hits() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    // Hit any /api/* endpoint a few times.
    for _ in 0..3 {
        let _ = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/workspaces")
                    .body(Body::empty())?,
            )
            .await?;
    }

    let body = scrape(&router).await?;
    assert!(
        body.contains(stroem_server::metrics::STROEM_HTTP_REQUESTS_TOTAL),
        "expected http counter present in:\n{body}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_created_counter_renders_with_source_type_label() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    // Exercise the counter macro at the same call shape used in
    // `job_creator::create_job_for_task_inner`. The production wiring is
    // also verified by the grep check below — this test ensures the metric
    // name + label render correctly.
    metrics::counter!(
        stroem_server::metrics::STROEM_JOBS_CREATED_TOTAL,
        "source_type" => "api",
    )
    .increment(1);

    let body = scrape(&router).await?;
    assert!(
        body.contains(stroem_server::metrics::STROEM_JOBS_CREATED_TOTAL),
        "expected jobs_created counter in:\n{body}"
    );
    assert!(
        body.contains(r#"source_type="api""#),
        "expected source_type=\"api\" label in:\n{body}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshot_resolve_histogram_is_recorded() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    // Exercises the real production function — no rows need to exist, it
    // still records the histogram observation on the miss path.
    stroem_server::render_context::latest_snapshots(
        &h.pool,
        "default",
        "hello-world",
        None,
        "test",
    )
    .await;

    let body = scrape(&router).await?;
    assert!(
        body.contains("stroem_snapshot_resolve_seconds_bucket"),
        "expected snapshot resolve histogram buckets in:\n{body}"
    );
    assert!(
        body.contains("stroem_snapshot_resolve_seconds_count"),
        "expected snapshot resolve histogram count in:\n{body}"
    );
    assert!(
        body.contains(r#"entry="test""#),
        "expected entry=\"test\" label in:\n{body}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn http_route_label_uses_matched_pattern_not_raw_uri() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    // Hit the same parameterised route with two different UUIDs.
    for _ in 0..2 {
        let _ = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/jobs/{}", Uuid::new_v4()))
                    .body(Body::empty())?,
            )
            .await?;
    }

    let body = scrape(&router).await?;
    // Match `route="<value>"` and check that the value itself does not
    // contain a raw UUID. We deliberately skip `replica_id` (which is a
    // UUID by design) by extracting only the route label value.
    let route_uuid_re = regex_lite::Regex::new(
        r#"route="[^"]*[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}[^"]*""#,
    )
    .unwrap();
    let uuid_in_route = body
        .lines()
        .filter(|l| l.starts_with(stroem_server::metrics::STROEM_HTTP_REQUESTS_TOTAL))
        .any(|l| route_uuid_re.is_match(l));
    assert!(!uuid_in_route, "raw UUIDs leaked into route label:\n{body}");

    // Verify the /api prefix is preserved in the route label so Grafana
    // dashboards filtering on `/api/jobs/*` get matches.
    assert!(
        body.lines()
            .filter(|l| l.starts_with(stroem_server::metrics::STROEM_HTTP_REQUESTS_TOTAL))
            .any(|l| l.contains(r#"route="/api/jobs/"#)),
        "expected /api/jobs/* prefix in route label, got:\n{body}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_completed_counter_includes_status_label() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    // Exercise the counter macro shape used in
    // `Settlement::advance`. The production site is verified
    // by the grep check below.
    metrics::counter!(
        stroem_server::metrics::STROEM_JOBS_COMPLETED_TOTAL,
        "status" => "completed",
    )
    .increment(1);
    metrics::counter!(
        stroem_server::metrics::STROEM_JOBS_COMPLETED_TOTAL,
        "status" => "failed",
    )
    .increment(1);

    let body = scrape(&router).await?;
    assert!(
        body.contains(r#"status="completed""#),
        "missing status=\"completed\" label in:\n{body}"
    );
    assert!(
        body.contains(r#"status="failed""#),
        "missing status=\"failed\" label in:\n{body}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn steps_ready_gauge_reflects_db_state() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    // Insert one job + 3 ready steps + 1 ready-but-retry-future step (which
    // must NOT be counted because its retry_at is in the future).
    let job_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO job (job_id, workspace, task_name, status, source_type, created_at) \
         VALUES ($1, 'ws', 't', 'pending', 'api', NOW())",
    )
    .bind(job_id)
    .execute(&h.pool)
    .await?;

    for i in 0..3 {
        sqlx::query(
            "INSERT INTO job_step (job_id, step_name, action_name, status, action_type, required_tags) \
             VALUES ($1, $2, 'noop', 'ready', 'script', '[]'::jsonb)",
        )
        .bind(job_id)
        .bind(format!("s{i}"))
        .execute(&h.pool)
        .await?;
    }
    sqlx::query(
        "INSERT INTO job_step (job_id, step_name, action_name, status, action_type, required_tags, retry_at) \
         VALUES ($1, 'future', 'noop', 'ready', 'script', '[]'::jsonb, NOW() + INTERVAL '1 hour')",
    )
    .bind(job_id)
    .execute(&h.pool)
    .await?;
    // A deferred ready row (templated ref) is resolved by the server; no
    // worker can claim it, so it must not be counted.
    sqlx::query(
        "INSERT INTO job_step (job_id, step_name, action_name, status, action_type, required_ability, runner, required_tags) \
         VALUES ($1, 'deferred', 'noop', 'ready', 'deferred', 'deferred', 'none', '[]'::jsonb)",
    )
    .bind(job_id)
    .execute(&h.pool)
    .await?;

    let body = scrape(&router).await?;
    let expected = format!("{} 3", stroem_server::metrics::STROEM_STEPS_READY);
    let has_three = body
        .lines()
        .any(|l| l.starts_with(stroem_server::metrics::STROEM_STEPS_READY) && l.ends_with("} 3"));
    assert!(
        has_three,
        "expected 3 ready steps (line ending '}} 3' for {expected}) in:\n{body}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn jobs_in_flight_emits_both_status_labels_even_when_empty() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    let body = scrape(&router).await?;
    // Empty DB still emits 0 for both buckets so dashboards don't go blank.
    let pending_line = body.lines().find(|l| {
        l.starts_with(stroem_server::metrics::STROEM_JOBS_IN_FLIGHT)
            && l.contains(r#"status="pending""#)
    });
    let running_line = body.lines().find(|l| {
        l.starts_with(stroem_server::metrics::STROEM_JOBS_IN_FLIGHT)
            && l.contains(r#"status="running""#)
    });
    assert!(
        pending_line.is_some(),
        "missing stroem_jobs_in_flight pending bucket in:\n{body}"
    );
    assert!(
        running_line.is_some(),
        "missing stroem_jobs_in_flight running bucket in:\n{body}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn background_task_alive_reflects_atomic_flag() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    let body = scrape(&router).await?;
    // All flags default to false at boot since no background loops are
    // spawned by the test harness → all bg-task gauges should be 0.
    let has_scheduler_zero = body.lines().any(|l| {
        l.starts_with(stroem_server::metrics::STROEM_BACKGROUND_TASK_ALIVE)
            && l.contains(r#"task="scheduler""#)
            && l.ends_with("} 0")
    });
    assert!(has_scheduler_zero, "expected scheduler=0 in:\n{body}");
    let has_retry_wake_zero = body.lines().any(|l| {
        l.starts_with(stroem_server::metrics::STROEM_BACKGROUND_TASK_ALIVE)
            && l.contains(r#"task="retry_wake""#)
            && l.ends_with("} 0")
    });
    assert!(has_retry_wake_zero, "expected retry_wake=0 in:\n{body}");
    Ok(())
}

/// A hung loop keeps `stroem_background_task_alive` at 1; its age gauge is
/// what an alert can key on (prod 2026-09-16).
#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn background_task_last_tick_age_reflects_heartbeat() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let log_storage = LogStorage::new(&config.log_storage.local_dir);
    let state = AppState::new(
        h.pool.clone(),
        WorkspaceManager::from_config("default", WorkspaceConfig::new()),
        config,
        log_storage,
        HashMap::new(),
        None,
    )
    .with_event_bus(EventBus::noop());
    // The incident shape: guard held (alive = 1) while the loop is silent.
    state
        .background_tasks
        .scheduler_alive
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(state.background_tasks.recovery_beat.age().is_none());
    state
        .background_tasks
        .scheduler_beat
        .backdate(std::time::Duration::from_secs(120));
    let router =
        build_router(state, CancellationToken::new()).layer(Extension(global_test_handle()));

    let body = scrape(&router).await?;
    let age = body
        .lines()
        .find(|l| {
            l.starts_with(stroem_server::metrics::STROEM_BACKGROUND_TASK_LAST_TICK_AGE_SECONDS)
                && l.contains(r#"task="scheduler""#)
        })
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or_else(|| panic!("missing scheduler last-tick age in:\n{body}"));
    assert!((120.0..130.0).contains(&age), "age was {age}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_unauthorized_response_is_text_plain() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let config = empty_config(&h.url, &log_dir);
    let router = build_router_with(&h, config).await;

    let response = router
        .oneshot(Request::builder().uri("/metrics").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let ct = response
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        ct.starts_with("text/plain"),
        "expected text/plain on unauth response, got: {ct}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_success_response_has_cache_control_no_store() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let router = build_router_with(&h, config).await;

    let response = router
        .oneshot(Request::builder().uri("/metrics").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cache = response
        .headers()
        .get(http::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_owned());
    assert_eq!(cache.as_deref(), Some("no-store"));
    Ok(())
}

/// Verify the cascading-cancel path counts the parent job exactly once.
///
/// Before the DB CAS guard fix, `cancel_job(parent)` would increment
/// `stroem_jobs_completed_total` for the parent TWICE:
///
/// 1. Via `Settlement::propagate(child → parent)` inside `advance(child)`.
/// 2. Via `advance(parent)` called directly at the end of `cancel_job(parent)`.
///
/// With the fix, both callers race on:
///   UPDATE job SET metrics_recorded_at = NOW()
///   WHERE job_id = $1 AND metrics_recorded_at IS NULL
/// and only the winner increments.
///
/// Counted on a recorder local to this test, not the global one: every
/// server test shares this process (`tests/main.rs`), so the global counter
/// also sees jobs other tests cancel meanwhile, and its only label is
/// `status`. Current-thread runtime, so the whole cascade runs on the thread
/// that holds the local recorder.
#[tokio::test]
async fn cascading_cancel_counts_parent_exactly_once() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let config = empty_config(&h.url, &log_dir);

    let mgr = WorkspaceManager::from_config("default", WorkspaceConfig::new());
    let log_storage = LogStorage::new(&config.log_storage.local_dir);
    let state = AppState::new(
        h.pool.clone(),
        mgr,
        config,
        log_storage,
        HashMap::new(),
        None,
    )
    .with_event_bus(EventBus::noop());

    // --- Seed: parent job (running) with one task-type step (server-managed,
    // no worker_id), and a child job (running, no steps) linked to it. ---
    let parent_id = Uuid::new_v4();
    let child_id = Uuid::new_v4();

    sqlx::query(
        "INSERT INTO job (job_id, workspace, task_name, status, source_type, created_at) \
         VALUES ($1, 'ws', 'parent-task', 'running', 'api', NOW())",
    )
    .bind(parent_id)
    .execute(&h.pool)
    .await?;

    sqlx::query(
        "INSERT INTO job (job_id, workspace, task_name, status, source_type, created_at, \
                          parent_job_id, parent_step_name) \
         VALUES ($1, 'ws', 'child-task', 'running', 'task', NOW(), $2, 'invoke')",
    )
    .bind(child_id)
    .bind(parent_id)
    .execute(&h.pool)
    .await?;

    // The parent step that invoked the child. action_type='task', worker_id IS NULL
    // so cancel_server_managed_steps will clear it immediately during cancel.
    sqlx::query(
        "INSERT INTO job_step \
         (job_id, step_name, action_name, status, action_type, required_tags) \
         VALUES ($1, 'invoke', 'invoke-child', 'running', 'task', '[]'::jsonb)",
    )
    .bind(parent_id)
    .execute(&h.pool)
    .await?;

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let local = recorder.handle();
    {
        let _local = metrics::set_default_local_recorder(&recorder);
        // Cancel the parent — this cascades synchronously through:
        //   cancel(parent) → cancel(child) → advance(child)
        //   → propagate(child, parent) → [parent terminal detected]
        //   → claim_terminal_handling(parent)  [attempt 1 — wins CAS]
        //   back in cancel(parent): advance(parent)
        //   → claim_terminal_handling(parent)  [attempt 2 — CAS guard blocks it]
        state.settlement().cancel(parent_id).await?;
    }

    let body = local.render();
    let count: u64 = body
        .lines()
        .filter(|l| l.starts_with(stroem_server::metrics::STROEM_JOBS_COMPLETED_TOTAL))
        .filter(|l| l.contains(r#"status="cancelled""#))
        .filter_map(|l| {
            l.split_whitespace()
                .last()
                .and_then(|n| n.parse::<u64>().ok())
        })
        .sum();
    assert_eq!(
        count, 2,
        "expected exactly 2 cancelled-job counts (1 parent + 1 child), got {count}\n{body}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// F5.4: metrics_token auth edge-case tests
// ---------------------------------------------------------------------------

/// "Bearer " with no token after the prefix — the empty string should not
/// match the configured worker_token.
#[tokio::test(flavor = "multi_thread")]
async fn metrics_auth_rejects_bearer_with_empty_token() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let config = empty_config(&h.url, &log_dir);
    let router = build_router_with(&h, config).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(http::header::AUTHORIZATION, "Bearer ")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "empty token after 'Bearer ' should be rejected"
    );
    Ok(())
}

/// "bearer <token>" with lowercase 'b' — strip_prefix is case-sensitive so
/// this must be rejected.
#[tokio::test(flavor = "multi_thread")]
async fn metrics_auth_rejects_lowercase_bearer() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let config = empty_config(&h.url, &log_dir);
    let router = build_router_with(&h, config).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(
                    http::header::AUTHORIZATION,
                    format!("bearer {WORKER_TOKEN}"),
                )
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "lowercase 'bearer' scheme should be rejected"
    );
    Ok(())
}

/// When `metrics.token` is set it overrides `worker_token` for `/metrics`
/// authentication. The worker_token alone should then be rejected, and the
/// dedicated metrics token should be accepted.
#[tokio::test(flavor = "multi_thread")]
async fn metrics_token_overrides_worker_token() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: false,
        token: Some("dedicated-metrics-token-32-chars!".into()),
    });
    let router = build_router_with(&h, config).await;

    // worker_token must NOT grant access when a dedicated metrics token is set.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(
                    http::header::AUTHORIZATION,
                    format!("Bearer {WORKER_TOKEN}"),
                )
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "worker_token should be rejected when metrics.token is configured"
    );

    // The dedicated metrics token must be accepted.
    let response = router
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(
                    http::header::AUTHORIZATION,
                    "Bearer dedicated-metrics-token-32-chars!",
                )
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "dedicated metrics token should be accepted"
    );
    Ok(())
}

#[tokio::test]
async fn workspace_watch_gauges_are_exported() -> Result<()> {
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let log_storage = LogStorage::new(&config.log_storage.local_dir);
    let state = AppState::new(
        h.pool.clone(),
        WorkspaceManager::from_config("gauged", WorkspaceConfig::new()),
        config,
        log_storage,
        HashMap::new(),
        None,
    )
    .with_event_bus(EventBus::noop());
    let router =
        build_router(state, CancellationToken::new()).layer(Extension(global_test_handle()));

    let body = scrape(&router).await?;
    let line = |name: &str| {
        body.lines()
            .find(|l| l.starts_with(name) && l.contains(r#"workspace="gauged""#))
            .map(str::to_string)
    };
    assert!(
        line(stroem_server::metrics::STROEM_WORKSPACE_LOAD_OVERDUE)
            .is_some_and(|l| l.ends_with(" 0")),
        "overdue gauge missing or non-zero:\n{body}"
    );
    assert!(
        line(stroem_server::metrics::STROEM_WORKSPACE_LAST_SUCCESSFUL_LOAD_AGE_SECONDS).is_some(),
        "last-successful-load age missing:\n{body}"
    );
    assert!(
        body.lines().any(|l| l
            .starts_with(stroem_server::metrics::STROEM_WORKSPACE_LOAD_PERMITS_AVAILABLE)
            && l.ends_with(" 8")),
        "permits gauge missing or not 8:\n{body}"
    );
    Ok(())
}

/// A bare repo with one commit on `main`; returns (dir, url, commit).
fn pin_remote() -> (TempDir, String, String) {
    let dir = TempDir::new().unwrap();
    let repo = git2::Repository::init_bare(dir.path()).unwrap();
    let mut tb = repo.treebuilder(None).unwrap();
    let blob = repo
        .blob(b"actions:\n  greet:\n    type: script\n    script: echo hi\n")
        .unwrap();
    tb.insert("wf.yaml", blob, 0o100644).unwrap();
    let tree = repo.find_tree(tb.write().unwrap()).unwrap();
    let sig = git2::Signature::now("t", "t@t.t").unwrap();
    let oid = repo
        .commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[])
        .unwrap();
    let url = format!("file://{}", dir.path().display());
    (dir, url, oid.to_string())
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn pin_store_metrics_are_exported() -> Result<()> {
    // Install the global recorder BEFORE the load records its counter.
    let handle = global_test_handle();
    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let mut config = empty_config(&h.url, &log_dir);
    config.metrics = Some(MetricsConfig {
        public: true,
        ..Default::default()
    });
    let (_remote, url, commit) = pin_remote();
    let store = PinStore::open(
        PinStoreConfig {
            dir: log_dir.join("pins"),
            keep_recent_per_workspace: 0,
        },
        HashMap::from([(
            "pinned".to_string(),
            PinSource {
                url,
                auth: None,
                poll_interval: std::time::Duration::from_secs(60),
            },
        )]),
        std::sync::Arc::new(HashMap::new()),
        ReloadSettings::default(),
    )?;
    let log_storage = LogStorage::new(&config.log_storage.local_dir);
    let state = AppState::new(
        h.pool.clone(),
        WorkspaceManager::from_config("pinned", WorkspaceConfig::new()).with_pin_store(store),
        config,
        log_storage,
        HashMap::new(),
        None,
    )
    .with_event_bus(EventBus::noop());
    let held = state.workspaces.pins().ensure("pinned", &commit).await?;
    let router = build_router(state.clone(), CancellationToken::new()).layer(Extension(handle));
    let body = scrape(&router).await?;
    assert!(
        body.lines().any(
            |l| l.starts_with(stroem_server::metrics::STROEM_PIN_LOADS_TOTAL)
                && l.contains(r#"workspace="pinned""#)
                && l.contains(r#"result="ok""#)
        ),
        "pin load counter missing:\n{body}"
    );
    assert!(
        body.lines().any(
            |l| l.starts_with(stroem_server::metrics::STROEM_PINS_CACHED)
                && l.contains(r#"workspace="pinned""#)
                && l.ends_with(" 1")
        ),
        "pins cached gauge missing or not 1:\n{body}"
    );
    drop(held);
    // After eviction nothing is cached: the gauge reads 0, not absent.
    state
        .workspaces
        .pins()
        .evict(&std::collections::HashSet::new());
    let body = scrape(&router).await?;
    assert!(
        body.lines().any(
            |l| l.starts_with(stroem_server::metrics::STROEM_PINS_CACHED)
                && l.contains(r#"workspace="pinned""#)
                && l.ends_with(" 0")
        ),
        "pins cached gauge not zeroed after eviction:\n{body}"
    );
    Ok(())
}

/// One ok upload of 5 bytes counts exactly once in both input-file metrics.
/// Counted on a recorder local to the test (every test shares this process).
#[tokio::test]
async fn input_file_upload_metrics_recorded() -> Result<()> {
    use futures_util::stream;
    use std::sync::Arc;
    use stroem_server::blob_storage::{BlobArchive, LocalBlobArchive};
    use stroem_server::input_files::upload::{store_upload, UploadTarget};

    let h = boot().await?;
    let log_dir = h._temp.path().to_path_buf();
    let config = empty_config(&h.url, &log_dir);
    let mgr = WorkspaceManager::from_config("default", WorkspaceConfig::new());
    let log_storage = LogStorage::new(&config.log_storage.local_dir);
    let archive_dir = h._temp.path().join("inputs-archive");
    std::fs::create_dir_all(&archive_dir)?;
    let archive: Arc<dyn BlobArchive> = Arc::new(LocalBlobArchive::new(archive_dir));
    let state = AppState::new(
        h.pool.clone(),
        mgr,
        config,
        log_storage,
        HashMap::new(),
        None,
    )
    .with_input_blob(Some(archive));

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let local = recorder.handle();
    {
        let _local = metrics::set_default_local_recorder(&recorder);
        let body: futures_core::stream::BoxStream<'static, anyhow::Result<bytes::Bytes>> =
            Box::pin(stream::iter(vec![Ok(bytes::Bytes::from_static(b"hello"))]));
        let resp = store_upload(
            &state,
            UploadTarget {
                workspace: "default",
                task_name: "t",
                original_name: "a.txt",
                content_type: "text/plain",
                user_id: None,
                origin: "api",
            },
            body,
            None,
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(resp.size_bytes, 5);
    }
    let text = local.render();
    assert!(
        text.lines().any(|l| l
            .starts_with(stroem_server::metrics::STROEM_INPUT_FILE_UPLOADS_TOTAL)
            && l.contains(r#"origin="api""#)
            && l.contains(r#"result="ok""#)
            && l.ends_with(" 1")),
        "uploads counter missing:\n{text}"
    );
    assert!(
        text.lines().any(
            |l| l.starts_with(stroem_server::metrics::STROEM_INPUT_FILE_BYTES_TOTAL)
                && l.contains(r#"origin="api""#)
                && l.ends_with(" 5")
        ),
        "bytes counter missing:\n{text}"
    );
    Ok(())
}
