use crate::acl::AclEvaluator;
use crate::config::ServerConfig;
use crate::events::EventBus;
use crate::job_completion::JobCompletionNotifier;
use crate::leader::LeaderElection;
use crate::log_broadcast::LogBroadcast;
use crate::log_storage::LogStorage;
use crate::oidc::OidcProvider;
use crate::state_storage::StateStorage;
use crate::tarball_cache::TarballCache;
use crate::workspace::WorkspaceManager;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use stroem_common::models::workflow::WorkspaceConfig;
use uuid::Uuid;

/// Drop guard that sets the alive flag to `true` on creation and `false` on drop.
/// Handles both clean exit and panics.
pub(crate) struct AliveGuard(Arc<AtomicBool>);

impl AliveGuard {
    pub(crate) fn new(flag: Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::Relaxed);
        Self(flag)
    }
}

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// When a background loop last made progress.
///
/// [`AliveGuard`] only notices a task that EXITED. A task that is alive but
/// never polled again (prod 2026-09-16: the scheduler went silent for nine
/// hours with its guard held) is caught by its heartbeat going stale.
///
/// Stored as milliseconds on a process-local MONOTONIC clock, so a wall-clock
/// correction can neither fake a stall nor hide one.
pub struct Heartbeat {
    last: AtomicI64,
    /// Beats since creation; only tests read it ([`Heartbeat::beats`]).
    count: AtomicU64,
}

const NEVER: i64 = i64::MIN;

pub(crate) fn monotonic_ms() -> i64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let epoch = *EPOCH.get_or_init(std::time::Instant::now);
    i64::try_from(epoch.elapsed().as_millis()).unwrap_or(i64::MAX)
}

impl Default for Heartbeat {
    fn default() -> Self {
        Self {
            last: AtomicI64::new(NEVER),
            count: AtomicU64::new(0),
        }
    }
}

impl Heartbeat {
    /// Call at the top of every loop iteration AND after each unit of work
    /// inside a long one, so a slow-but-progressing iteration is not a stall.
    pub fn beat(&self) {
        self.last.store(monotonic_ms(), Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    /// How many times [`beat`](Self::beat) was called. For tests.
    #[doc(hidden)]
    pub fn beats(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// Time since the last beat, `None` before the first one.
    pub fn age(&self) -> Option<std::time::Duration> {
        match self.last.load(Ordering::Relaxed) {
            NEVER => None,
            last => Some(std::time::Duration::from_millis(
                u64::try_from(monotonic_ms().saturating_sub(last)).unwrap_or(0),
            )),
        }
    }

    /// Pretend the last beat happened `by` ago. For tests.
    #[doc(hidden)]
    pub fn backdate(&self, by: std::time::Duration) {
        let by = i64::try_from(by.as_millis()).unwrap_or(i64::MAX);
        self.last.store(
            monotonic_ms().saturating_sub(by).max(NEVER + 1),
            Ordering::Relaxed,
        );
    }
}

/// Tracks liveness of background tasks (scheduler, recovery sweeper, event
/// source manager, task step retry loop).
/// Each `*_alive` flag is `true` while the task is running, `false` after it
/// exits; each `*_beat` is stamped once per loop iteration.
#[derive(Clone)]
pub struct BackgroundTasks {
    pub scheduler_alive: Arc<AtomicBool>,
    pub recovery_alive: Arc<AtomicBool>,
    pub event_source_alive: Arc<AtomicBool>,
    /// The retry loop of `type: task` steps (`retry_wake`).
    pub retry_wake_alive: Arc<AtomicBool>,
    pub scheduler_beat: Arc<Heartbeat>,
    pub recovery_beat: Arc<Heartbeat>,
    pub event_source_beat: Arc<Heartbeat>,
    pub retry_wake_beat: Arc<Heartbeat>,
}

impl BackgroundTasks {
    pub fn new() -> Self {
        Self {
            scheduler_alive: Arc::new(AtomicBool::new(false)),
            recovery_alive: Arc::new(AtomicBool::new(false)),
            event_source_alive: Arc::new(AtomicBool::new(false)),
            retry_wake_alive: Arc::new(AtomicBool::new(false)),
            scheduler_beat: Arc::default(),
            recovery_beat: Arc::default(),
            event_source_beat: Arc::default(),
            retry_wake_beat: Arc::default(),
        }
    }
}

impl Default for BackgroundTasks {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared application state
#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub workspaces: Arc<WorkspaceManager>,
    pub config: Arc<ServerConfig>,
    pub acl: Arc<AclEvaluator>,
    pub log_broadcast: Arc<LogBroadcast>,
    pub log_storage: Arc<LogStorage>,
    pub tarball_cache: Arc<TarballCache>,
    pub oidc_providers: Arc<HashMap<String, OidcProvider>>,
    pub job_completion: Arc<JobCompletionNotifier>,
    /// Set of job IDs that have been cancelled. Workers poll this to detect
    /// cancellation and kill running processes.
    pub cancelled_jobs: Arc<std::sync::RwLock<HashSet<Uuid>>>,
    /// Liveness flags for background tasks (scheduler, recovery sweeper).
    pub background_tasks: BackgroundTasks,
    /// Unix timestamp (seconds) of the last retention cleanup run.
    /// Initialized to 0 so the first sweep always triggers a cleanup.
    pub last_retention_run: Arc<AtomicI64>,
    /// Recovery Phase 4.5 cursor: the last stalled pinned job a bounded sweep
    /// visited, so the next sweep resumes after it (git-refs spec § 7.3).
    pub stalled_pinned_cursor: Arc<std::sync::Mutex<Option<Uuid>>>,
    /// Recovery Phase 4.6 cursor: the last job with a stranded deferred step
    /// a bounded sweep advanced (spec 2026-10-15 § 5.8).
    pub deferred_steps_cursor: Arc<std::sync::Mutex<Option<Uuid>>>,
    /// Optional task state snapshot storage (None when feature is not configured).
    pub state_storage: Option<Arc<StateStorage>>,
    /// Shared blob archive backend used by logs, state, and artifacts.
    /// `None` when no archive backend is configured.
    pub blob_archive: Option<Arc<dyn crate::blob_storage::BlobArchive>>,
    /// Dedicated blob archive backend for artifacts. Falls back to the shared
    /// `blob_archive` when no `artifact_storage.archive` override is set. `None`
    /// when no backend is configured at all.
    pub artifact_blob: Option<Arc<dyn crate::blob_storage::BlobArchive>>,
    /// Artifact storage config (size limits, prefix). Defaults are populated
    /// from `ArtifactStorageConfig::default()` when the operator omits the
    /// `artifact_storage` section entirely.
    pub artifact_config: crate::config::ArtifactStorageConfig,
    /// Blob backend for uploaded input files (`input_files.archive`, else the
    /// artifact backend, else the log archive). `None` answers uploads with 503.
    pub input_blob: Option<Arc<dyn crate::blob_storage::BlobArchive>>,
    pub input_files_config: crate::config::InputFilesConfig,
    /// Leader-election handle. Background tasks gate themselves on
    /// `leader.is_leader()`. Defaults to an always-leader for tests and
    /// single-replica deployments; real HA wiring happens in `main.rs`.
    pub leader: Arc<LeaderElection>,
    /// Cross-replica event publisher (NOTIFY). Tests get a no-op bus that
    /// silently discards publishes.
    pub event_bus: EventBus,
}

impl AppState {
    /// Create a new app state
    pub fn new(
        pool: PgPool,
        workspaces: WorkspaceManager,
        config: ServerConfig,
        log_storage: LogStorage,
        oidc_providers: HashMap<String, OidcProvider>,
        state_storage: Option<StateStorage>,
    ) -> Self {
        let acl = AclEvaluator::new(config.acl.clone());
        // Place tarball cache alongside log storage directory
        let tarball_cache_dir = PathBuf::from(&config.log_storage.local_dir)
            .parent()
            .map(|p| p.join("tarball_cache"))
            .unwrap_or_else(|| PathBuf::from("tarball_cache"));
        let tarball_cache = TarballCache::new(tarball_cache_dir);
        let artifact_config = config.artifact_storage.clone().unwrap_or_default();
        let input_files_config = config.input_files.clone().unwrap_or_default();
        Self {
            pool,
            workspaces: Arc::new(workspaces),
            config: Arc::new(config),
            acl: Arc::new(acl),
            log_broadcast: Arc::new(LogBroadcast::new()),
            log_storage: Arc::new(log_storage),
            tarball_cache: Arc::new(tarball_cache),
            oidc_providers: Arc::new(oidc_providers),
            job_completion: Arc::new(JobCompletionNotifier::new()),
            cancelled_jobs: Arc::new(std::sync::RwLock::new(HashSet::new())),
            background_tasks: BackgroundTasks::new(),
            last_retention_run: Arc::new(AtomicI64::new(0)),
            stalled_pinned_cursor: Arc::new(std::sync::Mutex::new(None)),
            deferred_steps_cursor: Arc::new(std::sync::Mutex::new(None)),
            state_storage: state_storage.map(Arc::new),
            blob_archive: None,
            artifact_blob: None,
            artifact_config,
            input_blob: None,
            input_files_config,
            leader: LeaderElection::always(),
            event_bus: EventBus::noop(),
        }
    }

    /// Replace the artifact blob backend. Used by `main.rs` after constructing
    /// either a dedicated backend from `artifact_storage.archive` or reusing
    /// the shared log archive. Tests/single-replica builds default to `None`.
    pub fn with_artifact_blob(
        mut self,
        archive: Option<Arc<dyn crate::blob_storage::BlobArchive>>,
    ) -> Self {
        self.artifact_blob = archive;
        self
    }

    /// Replace the input-file blob backend (see `input_blob`).
    pub fn with_input_blob(
        mut self,
        archive: Option<Arc<dyn crate::blob_storage::BlobArchive>>,
    ) -> Self {
        self.input_blob = archive;
        self
    }

    /// The job-creation defaults of this server: the config's timeouts, and
    /// `input_storage` from the configured input-file backend. Every
    /// production creation path uses this, never `JobDefaults::from(config)`
    /// alone, which cannot see the backend (file inputs spec § 4.3).
    pub fn job_defaults(&self) -> crate::config::JobDefaults {
        crate::config::JobDefaults {
            input_storage: self.input_blob.is_some(),
            ..crate::config::JobDefaults::from(self.config.as_ref())
        }
    }

    /// Storage key for an uploaded input file: `{prefix}{workspace}/{file_id}`.
    pub fn input_file_storage_key(&self, workspace: &str, file_id: &str) -> String {
        format!(
            "{}{}/{}",
            self.input_files_config.prefix, workspace, file_id
        )
    }

    /// Compose the storage key for an artifact:
    /// `{prefix}{workspace}/{job_id}/{step}/{name}`.
    pub fn artifact_storage_key(
        &self,
        workspace: &str,
        job_id: Uuid,
        step: &str,
        name: &str,
    ) -> String {
        format!(
            "{}{}/{}/{}/{}",
            self.artifact_config.prefix, workspace, job_id, step, name
        )
    }

    /// Replace the shared blob archive. Used by `main.rs` after constructing
    /// the backend from `log_storage.archive`. Tests/single-replica builds
    /// default to `None`.
    pub fn with_blob_archive(
        mut self,
        archive: Option<Arc<dyn crate::blob_storage::BlobArchive>>,
    ) -> Self {
        self.blob_archive = archive;
        self
    }

    /// Replace the leader handle. Used by `main.rs` after spawning the HA
    /// election loop. Test/single-replica builds use the default always-leader.
    pub fn with_leader(mut self, leader: Arc<LeaderElection>) -> Self {
        self.leader = leader;
        self
    }

    /// Replace the event bus. Used by `main.rs` after constructing the
    /// publisher with the shared `PgPool`. Tests use the default no-op bus.
    pub fn with_event_bus(mut self, bus: EventBus) -> Self {
        self.event_bus = bus;
        self
    }

    /// Get the workspace config for a given workspace name
    pub async fn get_workspace(&self, name: &str) -> Option<Arc<WorkspaceConfig>> {
        self.workspaces.get_config(name).await
    }

    /// Append a server-side log entry to a job's log stream.
    ///
    /// Writes a JSONL line with `step: "_server"` and `stream: "stderr"`,
    /// then broadcasts it via WebSocket so live viewers see it immediately.
    /// Failures are logged but never propagated (best-effort).
    pub async fn append_server_log(&self, job_id: Uuid, message: &str) {
        let line = serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339(),
            "stream": "stderr",
            "step": "_server",
            "line": message,
        });
        let chunk = format!("{}\n", line);
        if let Err(e) = self.log_storage.append_log(job_id, &chunk).await {
            tracing::warn!("Failed to write server log for job {}: {:#}", job_id, e);
            return;
        }
        self.log_broadcast.broadcast(job_id, chunk.clone()).await;
        // Forward to peer replicas so WS viewers on followers see server-side
        // errors (recovery, hooks, orchestration) live, not just on this replica.
        // Discard the publish result here: we're already inside an _server log
        // path, and emitting another _server log on failure would recurse.
        // The `tracing::warn!` inside `publish_log_segment` is sufficient.
        let _ = self.event_bus.publish_log_chunk(job_id, &chunk).await;
    }
}

/// Build an `AppState` around an arbitrary `WorkspaceManager` with a lazy,
/// never-connected DB pool. For unit tests in other modules that need to
/// exercise workspace-iterating code paths (scheduler, event sources, webhook
/// lookup) without a database.
#[cfg(test)]
pub(crate) fn test_app_state_with_workspaces(
    mgr: WorkspaceManager,
    log_dir: &std::path::Path,
) -> AppState {
    let pool = PgPool::connect_lazy("postgres://invalid:5432/db").unwrap();
    test_app_state_with_pool(pool, mgr, log_dir)
}

/// [`test_app_state_with_workspaces`] around a caller-supplied pool (e.g. a
/// `stroem_test_support::test_pool()`), for unit tests whose path reads the DB.
#[cfg(test)]
pub(crate) fn test_app_state_with_pool(
    pool: PgPool,
    mgr: WorkspaceManager,
    log_dir: &std::path::Path,
) -> AppState {
    use crate::config::{DbConfig, LogStorageConfig, RecoveryConfig, RetentionConfig};
    let config = ServerConfig {
        listen: "127.0.0.1:0".to_string(),
        db: DbConfig {
            url: "postgres://invalid:5432/db".to_string(),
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
        worker_token: "test".to_string(),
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
    };
    let log_storage = LogStorage::new(log_dir);
    AppState::new(pool, mgr, config, log_storage, HashMap::new(), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DbConfig, LogStorageConfig, RecoveryConfig, RetentionConfig};
    use crate::log_read::StepFilter;
    use crate::workspace::WorkspaceManager;
    use tempfile::TempDir;

    /// The whole log in one read — test helper standing in for the removed
    /// `get_log` / `get_step_log`.
    async fn read_all(
        storage: &LogStorage,
        job: Uuid,
        meta: &crate::log_storage::JobLogMeta,
        terminal: bool,
        filter: StepFilter<'_>,
    ) -> String {
        const ALL: u64 = 16 * 1024 * 1024;
        storage
            .read_tail(job, meta, terminal, filter, ALL)
            .await
            .unwrap()
            .logs
    }

    fn test_state(log_dir: &std::path::Path) -> AppState {
        let config = ServerConfig {
            listen: "127.0.0.1:0".to_string(),
            db: DbConfig {
                url: "postgres://invalid:5432/db".to_string(),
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
            worker_token: "test".to_string(),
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
        };
        let mgr = WorkspaceManager::from_config("default", WorkspaceConfig::new());
        let log_storage = LogStorage::new(log_dir);
        let pool = PgPool::connect_lazy("postgres://invalid:5432/db").unwrap();
        AppState::new(pool, mgr, config, log_storage, HashMap::new(), None)
    }

    #[tokio::test]
    async fn test_cancelled_jobs_set_operations() {
        let temp_dir = TempDir::new().unwrap();
        let state = test_state(temp_dir.path());
        let job_id = Uuid::new_v4();

        // Initially empty
        assert!(!state.cancelled_jobs.read().unwrap().contains(&job_id));

        // Insert
        state.cancelled_jobs.write().unwrap().insert(job_id);
        assert!(state.cancelled_jobs.read().unwrap().contains(&job_id));

        // Remove
        state.cancelled_jobs.write().unwrap().remove(&job_id);
        assert!(!state.cancelled_jobs.read().unwrap().contains(&job_id));
    }

    #[tokio::test]
    async fn test_append_server_log_writes_jsonl() {
        let temp_dir = TempDir::new().unwrap();
        let state = test_state(temp_dir.path());
        let job_id = Uuid::new_v4();

        state
            .append_server_log(job_id, "Hook template rendering failed")
            .await;

        let meta = crate::log_storage::JobLogMeta {
            workspace: "default".to_string(),
            task_name: "test".to_string(),
            created_at: chrono::Utc::now(),
        };
        let log = read_all(&state.log_storage, job_id, &meta, false, StepFilter::All).await;
        let parsed: serde_json::Value = serde_json::from_str(log.trim()).unwrap();
        assert_eq!(parsed["step"], "_server");
        assert_eq!(parsed["stream"], "stderr");
        assert_eq!(parsed["line"], "Hook template rendering failed");
        assert!(parsed["ts"].as_str().is_some());
    }

    #[tokio::test]
    async fn append_server_log_writes_exactly_one_entry_no_recursion() {
        // Lock in the contract that append_server_log produces exactly one
        // JSONL entry per call. The internal publish_log_chunk discards its
        // PublishLogResult via `let _ = ...` precisely to break the cycle
        // that would otherwise form if a publish failure surfaced via
        // another append_server_log call. If a future refactor reintroduces
        // that cycle (e.g. by calling append_server_log from inside the
        // publish failure path), this test catches it via line count.
        let temp_dir = TempDir::new().unwrap();
        let state = test_state(temp_dir.path());
        let job_id = Uuid::new_v4();

        state.append_server_log(job_id, "first failure").await;
        state.append_server_log(job_id, "second failure").await;

        let meta = crate::log_storage::JobLogMeta {
            workspace: "default".to_string(),
            task_name: "test".to_string(),
            created_at: chrono::Utc::now(),
        };
        let log = read_all(&state.log_storage, job_id, &meta, false, StepFilter::All).await;
        let line_count = log.lines().filter(|l| !l.is_empty()).count();
        assert_eq!(
            line_count, 2,
            "two append_server_log calls must produce exactly two JSONL entries (got {line_count})"
        );
    }

    #[tokio::test]
    async fn test_append_server_log_broadcasts() {
        let temp_dir = TempDir::new().unwrap();
        let state = test_state(temp_dir.path());
        let job_id = Uuid::new_v4();

        let mut rx = state.log_broadcast.subscribe(job_id).await;

        state.append_server_log(job_id, "Recovery timeout").await;

        let msg = rx.recv().await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(msg.trim()).unwrap();
        assert_eq!(parsed["step"], "_server");
        assert_eq!(parsed["line"], "Recovery timeout");
    }

    #[tokio::test]
    async fn test_server_logs_filtered_from_step_logs() {
        let temp_dir = TempDir::new().unwrap();
        let state = test_state(temp_dir.path());
        let job_id = Uuid::new_v4();

        // Write a regular step log
        let regular_line = serde_json::json!({
            "ts": "2025-01-01T00:00:00Z",
            "stream": "stdout",
            "step": "build",
            "line": "compiling...",
        });
        state
            .log_storage
            .append_log(job_id, &format!("{}\n", regular_line))
            .await
            .unwrap();

        // Write a server log
        state.append_server_log(job_id, "Hook failed").await;

        let meta = crate::log_storage::JobLogMeta {
            workspace: "default".to_string(),
            task_name: "test".to_string(),
            created_at: chrono::Utc::now(),
        };

        // Regular step logs should not include _server entries
        let build_logs = read_all(
            &state.log_storage,
            job_id,
            &meta,
            false,
            StepFilter::Step("build"),
        )
        .await;
        assert!(build_logs.contains("compiling..."));
        assert!(!build_logs.contains("Hook failed"));

        // _server logs should be retrievable separately
        let server_logs = read_all(
            &state.log_storage,
            job_id,
            &meta,
            false,
            StepFilter::Step("_server"),
        )
        .await;
        assert!(server_logs.contains("Hook failed"));
        assert!(!server_logs.contains("compiling..."));
    }

    #[tokio::test]
    async fn test_append_server_log_multiple_entries() {
        let temp_dir = TempDir::new().unwrap();
        let state = test_state(temp_dir.path());
        let job_id = Uuid::new_v4();

        state
            .append_server_log(job_id, "[hooks] Failed to fire hook on_success[0]")
            .await;
        state
            .append_server_log(job_id, "[recovery] Worker abc unresponsive")
            .await;

        let meta = crate::log_storage::JobLogMeta {
            workspace: "default".to_string(),
            task_name: "test".to_string(),
            created_at: chrono::Utc::now(),
        };
        let server_logs = read_all(
            &state.log_storage,
            job_id,
            &meta,
            false,
            StepFilter::Step("_server"),
        )
        .await;
        let lines: Vec<&str> = server_logs.trim().lines().collect();
        assert_eq!(lines.len(), 2);

        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert!(first["line"].as_str().unwrap().contains("hook on_success"));
        assert!(second["line"].as_str().unwrap().contains("Worker abc"));
    }

    #[tokio::test]
    async fn test_append_server_log_no_interference_between_jobs() {
        let temp_dir = TempDir::new().unwrap();
        let state = test_state(temp_dir.path());
        let job1 = Uuid::new_v4();
        let job2 = Uuid::new_v4();

        state.append_server_log(job1, "error for job1").await;
        state.append_server_log(job2, "error for job2").await;

        let meta = crate::log_storage::JobLogMeta {
            workspace: "default".to_string(),
            task_name: "test".to_string(),
            created_at: chrono::Utc::now(),
        };
        let logs1 = read_all(
            &state.log_storage,
            job1,
            &meta,
            false,
            StepFilter::Step("_server"),
        )
        .await;
        let logs2 = read_all(
            &state.log_storage,
            job2,
            &meta,
            false,
            StepFilter::Step("_server"),
        )
        .await;

        assert!(logs1.contains("error for job1"));
        assert!(!logs1.contains("error for job2"));
        assert!(logs2.contains("error for job2"));
        assert!(!logs2.contains("error for job1"));
    }

    #[tokio::test]
    async fn job_defaults_input_storage_follows_the_input_blob() {
        let dir = TempDir::new().unwrap();
        let state = test_state(dir.path());
        assert!(!state.job_defaults().input_storage);
        let archive: Arc<dyn crate::blob_storage::BlobArchive> = Arc::new(
            crate::blob_storage::LocalBlobArchive::new(dir.path().join("inputs")),
        );
        let state = state.with_input_blob(Some(archive));
        assert!(state.job_defaults().input_storage);
    }

    #[tokio::test]
    async fn input_storage_key_shape() {
        let dir = TempDir::new().unwrap();
        let state = test_state(dir.path());
        assert!(state.input_blob.is_none());
        assert_eq!(
            state.input_file_storage_key("ws", "file_0123"),
            "inputs/ws/file_0123"
        );
    }
}
