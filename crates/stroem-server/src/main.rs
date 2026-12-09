use anyhow::{Context, Result};
use clap::Parser;
use std::net::SocketAddr;
use std::sync::Arc;
use stroem_db::{create_pool, run_migrations, UserRepo};
use stroem_server::auth::hash_password;
use stroem_server::config::ServerConfig;
use stroem_server::log_storage::LogStorage;
use stroem_server::state::AppState;
use stroem_server::workspace::WorkspaceManager;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(name = "stroem-server", about = "Strøm workflow orchestration server")]
struct Cli {
    /// Path to server configuration file
    #[arg(
        short,
        long,
        env = "STROEM_CONFIG",
        default_value = "server-config.yaml"
    )]
    config: String,
}

fn main() -> Result<()> {
    let worker_threads = stroem_server::runtime::worker_threads(
        std::thread::available_parallelism().map(|n| n.get()).ok(),
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()
        .context("Failed to build tokio runtime")?;
    runtime.block_on(async_main(worker_threads))
}

async fn async_main(worker_threads: usize) -> Result<()> {
    // Initialize tracing
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tracing::info!("Starting Strøm server v{}", env!("CARGO_PKG_VERSION"));
    tracing::info!("Tokio runtime: {} worker threads", worker_threads);

    // Load configuration
    let cli = Cli::parse();
    let config_path = cli.config;

    tracing::info!("Loading config from: {}", config_path);

    let config: ServerConfig = stroem_server::config::load_config(&config_path)?;

    tracing::info!("Config loaded successfully");
    stroem_server::config::log_ha_diagnostics(&config);

    // Create database pool
    tracing::info!("Connecting to database...");
    let pool = create_pool(&config.db.url)
        .await
        .context("Failed to create database pool")?;

    // Run migrations
    tracing::info!("Running database migrations...");
    run_migrations(&pool)
        .await
        .context("Failed to run migrations")?;

    // Seed initial user if configured (always promoted to admin)
    if let Some(auth_config) = &config.auth {
        if let Some(initial_user) = &auth_config.initial_user {
            match UserRepo::get_by_email(&pool, &initial_user.email).await {
                Ok(Some(user)) => {
                    tracing::info!(
                        "Initial user '{}' already exists, ensuring admin",
                        initial_user.email
                    );
                    if let Err(e) = UserRepo::set_admin(&pool, user.user_id, true).await {
                        tracing::warn!("Failed to promote initial user to admin: {:#}", e);
                    }
                }
                Ok(None) => {
                    let user_id = uuid::Uuid::new_v4();
                    let password_hash = hash_password(&initial_user.password)
                        .context("Failed to hash initial user password")?;
                    UserRepo::create(
                        &pool,
                        user_id,
                        &initial_user.email,
                        Some(&password_hash),
                        None,
                    )
                    .await
                    .context("Failed to create initial user")?;
                    UserRepo::set_admin(&pool, user_id, true)
                        .await
                        .context("Failed to set initial user as admin")?;
                    tracing::info!("Created initial admin user: {}", initial_user.email);
                }
                Err(e) => {
                    tracing::warn!("Failed to check for initial user: {:#}", e);
                }
            }
        }
    }

    // Load workspaces (individual failures are logged but don't crash the server)
    tracing::info!("Loading {} workspace(s)...", config.workspaces.len());
    stroem_server::workspace::git::configure_global_timeouts(
        config.workspace_reload.git_connect_timeout_ms,
        config.workspace_reload.git_read_timeout_ms,
    )?;
    let workspace_manager = WorkspaceManager::new_with_reload(
        config.workspaces.clone(),
        config.libraries.clone(),
        config.git_auth.clone(),
        stroem_server::workspace::availability::ReloadSettings::from(&config.workspace_reload),
    )
    .await;
    // A server with no git workspace has nothing to pin: do not create or
    // lock the pin dir. `open` removes leftover checkouts synchronously, so
    // it runs on the blocking pool.
    let pin_sources = stroem_server::workspace::pins::pin_sources(&config.workspaces);
    let pin_store = if pin_sources.is_empty() {
        stroem_server::workspace::pins::PinStore::disabled()
    } else {
        let pin_cfg =
            stroem_server::workspace::pins::PinStoreConfig::from_section(config.pin_store.as_ref());
        let libraries = workspace_manager.resolved_libraries();
        let settings =
            stroem_server::workspace::availability::ReloadSettings::from(&config.workspace_reload);
        tokio::task::spawn_blocking(move || {
            stroem_server::workspace::pins::PinStore::open(
                pin_cfg,
                pin_sources,
                libraries,
                settings,
            )
        })
        .await
        .context("pin store open task")?
        .context("open pin store")?
    };
    let workspace_manager = workspace_manager.with_pin_store(pin_store);

    for info in workspace_manager.list_workspace_info().await {
        if let Some(ref error) = info.error {
            tracing::error!("Workspace '{}': failed to load: {}", info.name, error);
        } else {
            tracing::info!(
                "Workspace '{}': {} actions, {} tasks, {} triggers{}",
                info.name,
                info.actions_count,
                info.tasks_count,
                info.triggers_count,
                if info.triggers_enabled {
                    ""
                } else {
                    " (triggers disabled on this server)"
                }
            );
        }
    }

    // Initialize OIDC providers
    let oidc_providers = if let Some(auth) = &config.auth {
        if auth.providers.values().any(|p| p.provider_type == "oidc") {
            let base_url = auth
                .base_url
                .as_ref()
                .context("base_url required when OIDC providers are configured")?;
            stroem_server::oidc::init_providers(&auth.providers, base_url).await?
        } else {
            std::collections::HashMap::new()
        }
    } else {
        std::collections::HashMap::new()
    };

    // Construct an Arc<dyn BlobArchive> from an ArchiveConfig, with consistent
    // error contexts. Used for both the log archive and any per-subsystem
    // override (e.g. state_storage.archive).
    async fn build_blob_archive(
        archive_config: &stroem_server::config::ArchiveConfig,
    ) -> Result<Arc<dyn stroem_server::blob_storage::BlobArchive>> {
        match archive_config.archive_type.as_str() {
            #[cfg(feature = "s3")]
            "s3" => {
                let archive =
                    stroem_server::blob_storage::S3BlobArchive::from_config(archive_config)
                        .await
                        .context("Failed to initialize S3 archive backend")?;
                Ok(Arc::new(archive))
            }
            #[cfg(not(feature = "s3"))]
            "s3" => {
                anyhow::bail!("Archive type 's3' requires the 's3' cargo feature to be enabled");
            }
            "local" => {
                let path = archive_config
                    .path
                    .as_deref()
                    .context("Local archive requires 'path' field")?;
                tracing::info!("Local archive enabled: path={}", path);
                Ok(Arc::new(
                    stroem_server::blob_storage::LocalBlobArchive::new(std::path::PathBuf::from(
                        path,
                    )),
                ))
            }
            other => {
                anyhow::bail!(
                    "Unknown archive type: '{}' (expected 's3' or 'local')",
                    other
                );
            }
        }
    }

    // Build the shared log-archive Arc<dyn BlobArchive>. This same Arc is
    // cloned into LogStorage, StateStorage (when it doesn't override with its
    // own archive block), and AppState.blob_archive so the artifacts code can
    // reuse the same backend.
    let log_archive: Option<(Arc<dyn stroem_server::blob_storage::BlobArchive>, String)> =
        if let Some(archive_config) = config.log_storage.effective_archive() {
            let prefix = archive_config.prefix.clone();
            let archive = build_blob_archive(&archive_config).await?;
            Some((archive, prefix))
        } else {
            None
        };

    // Initialize log storage with optional archive backend.
    let log_storage = {
        let base = LogStorage::new(&config.log_storage.local_dir)
            .with_read_config(config.log_storage.read);
        if let Some((archive, prefix)) = log_archive.clone() {
            base.with_archive(archive, prefix)
        } else {
            base
        }
    };

    // Initialize optional state storage (task + global workspace state snapshots).
    // Prefers the dedicated `state_storage.archive` config if present, falling back
    // to the log-storage archive backend (per Phase 6a design).
    let state_storage = if let Some(ref ss_config) = config.state_storage {
        let archive: Arc<dyn stroem_server::blob_storage::BlobArchive> =
            if let Some(ref archive_config) = ss_config.archive {
                // Subsystem-specific override: construct a separate Arc.
                build_blob_archive(archive_config).await?
            } else if let Some((archive, _)) = log_archive.as_ref() {
                // No override -- reuse the same Arc as LogStorage.
                archive.clone()
            } else {
                anyhow::bail!(
                    "state_storage requires an `archive` section or a log_storage.archive backend"
                );
            };
        Some(stroem_server::state_storage::StateStorage::new(
            archive,
            ss_config.prefix.clone(),
            ss_config.max_snapshots,
            ss_config.global_max_snapshots,
        ))
    } else {
        None
    };

    // The shared blob archive surfaced on AppState for artifact-specific
    // operations. Reuses the log archive when configured.
    let blob_archive = log_archive.as_ref().map(|(arc, _)| arc.clone());

    // Resolve the artifact-specific blob backend. Prefers a dedicated
    // `artifact_storage.archive` block when present; otherwise reuses the
    // shared log archive so operators get "single S3 bucket, multiple
    // prefixes" by default. When neither is configured, `None` propagates and
    // artifact uploads will be rejected at the handler.
    let artifact_blob: Option<Arc<dyn stroem_server::blob_storage::BlobArchive>> =
        if let Some(ref ac) = config.artifact_storage {
            if let Some(ref archive_config) = ac.archive {
                Some(build_blob_archive(archive_config).await?)
            } else {
                blob_archive.clone()
            }
        } else {
            blob_archive.clone()
        };

    // Input-file blob backend: `input_files.archive`, else the artifact
    // backend, else the log archive.
    let input_blob: Option<Arc<dyn stroem_server::blob_storage::BlobArchive>> =
        match config.input_files.as_ref().and_then(|f| f.archive.as_ref()) {
            Some(archive_config) => Some(build_blob_archive(archive_config).await?),
            None => artifact_blob.clone().or_else(|| blob_archive.clone()),
        };
    if input_blob.is_none() {
        tracing::warn!("input_files: no archive configured; file uploads answer 503");
    }

    // Build application state. The HA primitives (LeaderElection and
    // EventBus) are created next; AppState starts with no-op defaults so we
    // can spawn the leader/listener tasks below, then swap them in.
    let cancel_token = CancellationToken::new();
    let replica_id = uuid::Uuid::new_v4();
    tracing::info!("Server replica id: {}", replica_id);

    let metrics_handle = stroem_server::metrics::install_recorder(replica_id)
        .context("installing prometheus metrics recorder")?;

    let (leader, _leader_handle) = stroem_server::leader::LeaderElection::start_with(
        config.db.url.clone(),
        config.leader.timing(),
        cancel_token.clone(),
    );
    let event_bus = stroem_server::events::EventBus::new(pool.clone(), replica_id);

    let state = AppState::new(
        pool,
        workspace_manager,
        config.clone(),
        log_storage,
        oidc_providers,
        state_storage,
    )
    .with_blob_archive(blob_archive)
    .with_artifact_blob(artifact_blob)
    .with_input_blob(input_blob)
    .with_leader(leader)
    .with_event_bus(event_bus);

    // A leader whose scheduler, recovery or event-source loop is stalled or
    // stopped releases the lock (spec 2026-10-20 § 4.4); with
    // `leader.self_release_after_secs: 0` the election never calls the probe.
    state
        .leader
        .set_fitness_probe(stroem_server::web::health::leader_fitness_probe(&state));

    // Spawn the cross-replica NOTIFY listener now that AppState carries the
    // EventBus (the listener filters its own messages by replica_id).
    let _event_listener = stroem_server::events::start_listener(
        config.db.url.clone(),
        state.clone(),
        cancel_token.clone(),
    );

    // Start background tasks
    state
        .workspaces
        .start_watchers(cancel_token.clone(), Some(state.event_bus.clone()));
    let _scheduler = stroem_server::scheduler::start(state.clone(), cancel_token.clone());
    let _recovery = stroem_server::recovery::start(state.clone(), cancel_token.clone());
    let _event_source = stroem_server::event_source::start(state.clone(), cancel_token.clone());
    let _retry_wake = stroem_server::retry_wake::start(state.clone(), cancel_token.clone());

    // Build router
    let app = stroem_server::web::build_router(state, cancel_token.clone())
        .layer(axum::Extension(metrics_handle));

    // Start server with graceful shutdown
    let listener = tokio::net::TcpListener::bind(&config.listen)
        .await
        .with_context(|| format!("Failed to bind to {}", config.listen))?;

    tracing::info!("Server listening on {}", config.listen);

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(cancel_token))
    .await
    .context("Server error")?;

    Ok(())
}

async fn shutdown_signal(cancel_token: CancellationToken) {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("Shutdown signal received, stopping...");
    cancel_token.cancel();
}
