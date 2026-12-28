use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::client::ServerClient;
use crate::config::WorkerConfig;
use crate::executor::StepExecutor;
use crate::state_lines::{SharedStateLines, StateLines};
use crate::workspace_cache::WorkspaceCache;

/// How long to wait for in-flight steps to finish on shutdown before giving up.
const DRAIN_TIMEOUT_SECS: u64 = 30;

/// Push a single error log line to the server (best-effort).
/// Uses stream "stderr" so the UI renders it in red.
async fn push_error_log(client: &ServerClient, job_id: Uuid, step_name: &str, message: &str) {
    let line = serde_json::json!({
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "stream": "stderr",
        "line": message,
    });
    if let Err(e) = client.push_logs(job_id, step_name, vec![line]).await {
        tracing::warn!("Failed to push error log: {:#}", e);
    }
}

/// Extract a human-readable message from a JoinError (panic or cancellation).
fn extract_panic_message(join_err: tokio::task::JoinError) -> String {
    if join_err.is_panic() {
        let panic = join_err.into_panic();
        if let Some(msg) = panic.downcast_ref::<&str>() {
            format!("Runner panicked: {}", msg)
        } else if let Some(msg) = panic.downcast_ref::<String>() {
            format!("Runner panicked: {}", msg)
        } else {
            "Runner panicked (unknown payload)".to_string()
        }
    } else {
        "Step task was cancelled".to_string()
    }
}

/// Drain a mutex buffer, recovering from poisoning if needed.
fn drain_log_buffer(buffer: &Mutex<Vec<serde_json::Value>>) -> Vec<serde_json::Value> {
    let mut buf = match buffer.lock() {
        Ok(b) => b,
        Err(poisoned) => poisoned.into_inner(),
    };
    buf.drain(..).collect()
}

/// Extract a gzipped tarball into a destination directory.
fn extract_state_tarball(data: &[u8], dest: &std::path::Path) -> anyhow::Result<()> {
    use flate2::read::GzDecoder;
    use std::io::Cursor;
    let decoder = GzDecoder::new(Cursor::new(data));
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(dest)
        .context("Failed to unpack state tarball")?;
    Ok(())
}

/// Build a gzipped tarball from a directory's contents.
fn build_state_tarball(dir: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut archive = tar::Builder::new(&mut encoder);
        archive
            .append_dir_all(".", dir)
            .context("Failed to create state tarball")?;
        archive.finish().context("Failed to finish state tarball")?;
    }
    encoder
        .finish()
        .context("Failed to finish gzip compression")
}

/// Returns true if the directory contains at least one entry (file or subdirectory).
///
/// I/O errors propagate to the caller so a stuck filesystem doesn't silently
/// suppress a state-snapshot upload. Async — the caller is already on the
/// tokio runtime, so blocking on `std::fs::read_dir` here would stall other
/// step pollers waiting on the same worker thread.
async fn dir_has_content(dir: &std::path::Path) -> anyhow::Result<bool> {
    let mut rd = tokio::fs::read_dir(dir)
        .await
        .with_context(|| format!("read_dir {}", dir.display()))?;
    let has = rd
        .next_entry()
        .await
        .with_context(|| format!("next_entry in {}", dir.display()))?
        .is_some();
    Ok(has)
}

/// Scan `dir` for files written by the step, sniff each one's MIME type, and
/// upload to the server with bounded retries. Returns the first
/// non-recoverable error encountered, or `Ok(())` if every file uploaded.
async fn upload_artifacts_for_step(
    client: &ServerClient,
    step: &crate::client::ClaimedStep,
    dir: &std::path::Path,
) -> anyhow::Result<()> {
    let scan = crate::artifacts::scan_artifacts(dir)?;
    for warning in &scan.warnings {
        tracing::warn!(step = %step.step_name, "{warning}");
    }
    for file in scan.files {
        let bytes = tokio::fs::read(&file.abs_path)
            .await
            .with_context(|| format!("read artifact {}", file.abs_path.display()))?;
        let ct = crate::artifacts::sniff_with_name(&bytes, &file.name);
        // Hand the body to retry as `Bytes` so attempt 2/3 clone the
        // refcount, not the whole file payload.
        let body = bytes::Bytes::from(bytes);
        upload_with_retry(client, step.job_id, &step.step_name, &file.name, &ct, body).await?;
    }
    Ok(())
}

/// Per-file upload with three attempts and exponential backoff. The server's
/// own size/validation rejections come back as `4xx` and are non-retryable in
/// practice — the upstream caller surfaces whatever error we return here and
/// kicks off `delete_step_artifacts` to roll back the partial upload.
async fn upload_with_retry(
    client: &ServerClient,
    job_id: Uuid,
    step: &str,
    name: &str,
    content_type: &str,
    body: bytes::Bytes,
) -> anyhow::Result<()> {
    let mut delay_ms = 250u64;
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 1..=3 {
        match client
            .upload_artifact(job_id, step, name, content_type, body.clone())
            .await
        {
            Ok(()) => return Ok(()),
            Err(e) => {
                if attempt == 3 {
                    last_err = Some(e);
                    break;
                }
                tracing::warn!("artifact upload attempt {attempt} failed: {e:#}");
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                delay_ms = (delay_ms * 2).min(4_000);
            }
        }
    }
    Err(last_err.expect("loop exited without success and without recording an error"))
}

/// The step's private inputs wrapper (spec 2026-10-29-file-inputs § 6.2),
/// the parent of the announced `{wrapper}/in`. Dropping it removes the whole
/// tree. The read-only modes are lifted first, because a `0555` dir refuses
/// to unlink its entries; they become owner-only (dirs `0700`, files `0600`),
/// so the tree is never reachable by other host users while it is removed.
/// Best effort: a failure is logged, never a panic.
pub(crate) struct InputsDirGuard(PathBuf);

impl InputsDirGuard {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self(dir)
    }
}

impl Drop for InputsDirGuard {
    fn drop(&mut self) {
        let dir = &self.0;
        if std::fs::symlink_metadata(dir).is_err() {
            return; // already gone
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Symlinks (the root included) are never followed or chmod-ed:
            // `set_permissions` would act on their targets.
            let walk = walkdir::WalkDir::new(dir).follow_root_links(false);
            for entry in walk.into_iter().flatten() {
                let ft = entry.file_type();
                let mode = if ft.is_dir() {
                    0o700
                } else if ft.is_file() {
                    0o600
                } else {
                    continue;
                };
                let _ =
                    std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(mode));
            }
        }
        if let Err(e) = std::fs::remove_dir_all(dir) {
            tracing::warn!(
                dir = %dir.display(),
                "Failed to remove the step's inputs directory: {e}"
            );
        }
    }
}

/// True when the worker itself must place the step's input files: the step
/// has some and runs locally or in Docker. A pod's init container fetches
/// its own copy (spec § 6.4); agent steps have no runner.
pub(crate) fn needs_worker_download(step: &crate::client::ClaimedStep) -> bool {
    use crate::executor::{runner_kind, RunnerKind};
    !step.input_files.is_empty()
        && matches!(
            runner_kind(step),
            Some(RunnerKind::Shell | RunnerKind::Docker)
        )
}

/// Create `path` (never an existing one, never its parents) with mode `0700`
/// in one step, so it is private from the moment it exists.
async fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path).await
}

/// Download every claimed input file to `{inputs_dir}/{file_id}/{safe_name}`
/// (spec § 6.1, § 6.2). `inputs_dir` is `{wrapper}/in`: the wrapper is
/// created `0700` (other host users cannot reach the files), the visible
/// tree is read-only for every user — files `0444`, then each `{file_id}`
/// dir and `in` itself `0555` — so a Docker step running as another uid can
/// still read its bind mount. The returned guard owns the wrapper; on an
/// error the partial tree is already removed. Errors name a file id, never a
/// file name.
pub(crate) async fn place_input_files(
    client: &ServerClient,
    step: &crate::client::ClaimedStep,
    attempts: u32,
    delay: Duration,
) -> Result<InputsDirGuard> {
    use stroem_common::file_field::{is_file_id, safe_name};

    let dir = step.inputs_dir.as_deref().context(
        "the claim lists input files, but its claim request announced no inputs directory",
    )?;
    let dir = PathBuf::from(dir);
    anyhow::ensure!(
        dir.is_absolute(),
        "the inputs directory is not an absolute path"
    );
    let wrapper = match (dir.file_name(), dir.parent()) {
        (Some(name), Some(parent)) if name == crate::client::INPUTS_SUBDIR => parent.to_path_buf(),
        _ => anyhow::bail!("the inputs directory is not inside a private wrapper"),
    };
    create_private_dir(&wrapper)
        .await
        .context("cannot create the private inputs directory")?;
    let guard = InputsDirGuard::new(wrapper);
    tokio::fs::create_dir(&dir)
        .await
        .context("cannot create the inputs directory")?;

    let mut placed: Vec<&str> = Vec::new();
    for file in &step.input_files {
        let id = file.file_id.as_str();
        // The server sends safe values; never join anything else into a path.
        anyhow::ensure!(is_file_id(id), "the claim lists an invalid input file id");
        anyhow::ensure!(
            safe_name(&file.safe_name).as_deref() == Some(file.safe_name.as_str()),
            "input file {id}: the claimed name is not a safe name"
        );
        if placed.contains(&id) {
            continue; // one file is one entry and one path (spec § 5.4)
        }
        let file_dir = dir.join(id);
        tokio::fs::create_dir(&file_dir)
            .await
            .with_context(|| format!("input file {id}: cannot create its directory"))?;
        crate::client::download_input_file_with_retry(
            client,
            step.job_id,
            file,
            &file_dir.join(&file.safe_name),
            attempts,
            delay,
        )
        .await?;
        placed.push(id);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for id in &placed {
            tokio::fs::set_permissions(dir.join(id), std::fs::Permissions::from_mode(0o555))
                .await
                .with_context(|| format!("input file {id}: cannot make its directory read-only"))?;
        }
        tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .await
            .context("cannot make the inputs directory read-only")?;
    }
    Ok(guard)
}

/// The server refused the start: the step was retried, failed or cancelled
/// since the claim. There is nothing to run and nothing to report.
fn log_superseded(step: &crate::client::ClaimedStep) {
    tracing::warn!(
        job_id = %step.job_id,
        step = %step.step_name,
        attempt = ?step.retry_attempt,
        "The step no longer runs this attempt; not executing it"
    );
}

/// Execute a claimed step: download workspace, report start, run with log buffering, report result.
///
/// This function owns the claimed step and drives the full execution lifecycle. It is spawned as
/// a `tokio::spawn` task by [`run_worker`] so each step runs concurrently.
pub(crate) async fn execute_claimed_step(
    client: Arc<ServerClient>,
    executor: Arc<StepExecutor>,
    ws_cache: Arc<WorkspaceCache>,
    step: crate::client::ClaimedStep,
    worker_id: Uuid,
    #[cfg(feature = "agent")] agents_config: Option<Arc<stroem_agent::config::AgentsConfig>>,
) {
    // ── Agent step routing ────────────────────────────────────────────────────
    // Agent steps are dispatched entirely on the worker without a workspace.
    // They make LLM API calls directly using the local provider config.
    #[cfg(feature = "agent")]
    if step.action_type == "agent" {
        // Report step start so the job transitions from pending to running
        match client
            .report_step_start(step.job_id, &step.step_name, worker_id, step.retry_attempt)
            .await
        {
            Ok(true) => {}
            Ok(false) => return log_superseded(&step),
            Err(e) => tracing::error!("Failed to report agent step start: {:#}", e),
        }

        // Create a per-step cancellation token (used by the dispatch loop)
        let step_cancel = CancellationToken::new();

        let result = crate::agent_executor::execute_agent_step(
            &client,
            &step,
            agents_config.as_deref(),
            step_cancel,
        )
        .await;

        match result {
            crate::agent_executor::AgentResult::Completed { output } => {
                if let Err(e) = client
                    .report_step_complete(
                        step.job_id,
                        &step.step_name,
                        step.retry_attempt,
                        0,
                        Some(output),
                        None,
                    )
                    .await
                {
                    tracing::error!("Failed to report agent step complete: {:#}", e);
                }
            }
            crate::agent_executor::AgentResult::WaitingForTools
            | crate::agent_executor::AgentResult::Suspended => {
                // Worker's work is done — step stays running/suspended on server.
                // It will be re-claimed once child jobs finish or user approves.
            }
            crate::agent_executor::AgentResult::Failed { error } => {
                push_error_log(&client, step.job_id, &step.step_name, &error).await;
                if let Err(e) = client
                    .report_step_complete(
                        step.job_id,
                        &step.step_name,
                        step.retry_attempt,
                        1,
                        None,
                        Some(error),
                    )
                    .await
                {
                    tracing::error!("Failed to report agent step failure: {:#}", e);
                }
            }
        }
        return;
    }

    // Ensure workspace is downloaded and up-to-date (or pinned to a specific
    // revision). The guard keeps the revision directory alive (ref-counted) for
    // the duration of step execution, preventing cleanup from deleting it.
    let ws_result = if let Some(ref rev) = step.revision {
        ws_cache
            .ensure_revision(&client, &step.workspace, rev)
            .await
    } else {
        ws_cache.ensure_up_to_date(&client, &step.workspace).await
    };
    let ws_guard = match ws_result {
        Ok(guard) => guard,
        Err(e) => {
            let err_msg = format!("Failed to download workspace: {:#}", e);
            tracing::error!("Failed to download workspace '{}': {:#}", step.workspace, e);
            push_error_log(&client, step.job_id, &step.step_name, &err_msg).await;
            let _ = client
                .report_step_complete(
                    step.job_id,
                    &step.step_name,
                    step.retry_attempt,
                    -1,
                    None,
                    Some(err_msg),
                )
                .await;
            return;
        }
    };
    let ws_dir_str = ws_guard.path().to_string_lossy().to_string();

    // File inputs: placed before the step is reported started, like the
    // workspace (spec § 6.1–6.3). The guard removes the dir when this
    // function returns, i.e. after the step has finished.
    let _inputs_guard = if needs_worker_download(&step) {
        match place_input_files(
            &client,
            &step,
            crate::client::INPUT_503_ATTEMPTS,
            crate::client::INPUT_503_DELAY,
        )
        .await
        {
            Ok(guard) => Some(guard),
            Err(e) => {
                let err_msg = format!("Failed to download input files: {:#}", e);
                tracing::error!(job_id = %step.job_id, step = %step.step_name, "{}", err_msg);
                push_error_log(&client, step.job_id, &step.step_name, &err_msg).await;
                let _ = client
                    .report_step_complete(
                        step.job_id,
                        &step.step_name,
                        step.retry_attempt,
                        -1,
                        None,
                        Some(err_msg),
                    )
                    .await;
                return;
            }
        }
    } else {
        None
    };

    // Report step start
    match client
        .report_step_start(step.job_id, &step.step_name, worker_id, step.retry_attempt)
        .await
    {
        Ok(true) => {}
        Ok(false) => return log_superseded(&step),
        Err(e) => {
            let err_msg = format!("Failed to report step start: {:#}", e);
            tracing::error!("{}", err_msg);
            push_error_log(&client, step.job_id, &step.step_name, &err_msg).await;
            let _ = client
                .report_step_complete(
                    step.job_id,
                    &step.step_name,
                    step.retry_attempt,
                    -1,
                    None,
                    Some(err_msg),
                )
                .await;
            return;
        }
    }

    // Execute step with log buffering. The log pusher below drains
    // `log_buffer`, so `STATE:` / `GLOBAL_STATE:` lines are collected apart,
    // as the runner produces them (`state_lines`).
    let log_buffer = Arc::new(Mutex::new(Vec::new()));
    let state_lines: SharedStateLines = Arc::default();

    // Spawn log pusher (flushes buffer every 1s)
    let log_cancel = CancellationToken::new();
    let buffer_clone = log_buffer.clone();
    let log_client = client.clone();
    let log_job_id = step.job_id;
    let log_step_name = step.step_name.clone();
    let log_cancel_clone = log_cancel.clone();
    let log_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                () = log_cancel_clone.cancelled() => break,
            }
            let lines = drain_log_buffer(&buffer_clone);
            if !lines.is_empty() {
                if let Err(e) = log_client
                    .push_logs(log_job_id, &log_step_name, lines)
                    .await
                {
                    tracing::warn!("Failed to push logs: {:#}", e);
                }
            }
        }
    });

    // Create a cancellation token for this step and spawn a cancel-checker
    let step_cancel = CancellationToken::new();
    let cancel_client = client.clone();
    let cancel_job_id = step.job_id;
    let cancel_token_clone = step_cancel.clone();
    let cancel_checker = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        loop {
            interval.tick().await;
            match cancel_client.check_job_cancelled(cancel_job_id).await {
                Ok(true) => {
                    tracing::info!(
                        "Job {} cancelled by server, signalling runner",
                        cancel_job_id
                    );
                    cancel_token_clone.cancel();
                    break;
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(
                        "Failed to check cancellation for job {}: {:#}",
                        cancel_job_id,
                        e
                    );
                }
            }
        }
    });

    // ── Task state snapshot: create temp dirs and download previous state ────
    let state_temp = match tempfile::TempDir::new() {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::warn!(
                "Failed to create state temp dir, state will be unavailable: {:#}",
                e
            );
            None
        }
    };
    let (state_dir_path, state_out_dir_path) = if let Some(ref temp) = state_temp {
        let sd = temp.path().join("state");
        let sod = temp.path().join("state-out");
        let _ = std::fs::create_dir_all(&sd);
        let _ = std::fs::create_dir_all(&sod);
        (Some(sd), Some(sod))
    } else {
        (None, None)
    };

    // Download previous state snapshot if the server indicates one exists
    if step.state_storage_key.is_some() {
        if let Some(ref sd) = state_dir_path {
            match client
                .download_state_tarball(&step.workspace, &step.task_name, Some(step.job_id))
                .await
            {
                Ok(Some(bytes)) => {
                    if let Err(e) = extract_state_tarball(&bytes, sd) {
                        tracing::warn!("Failed to extract state tarball: {:#}", e);
                    } else {
                        tracing::debug!(
                            "Extracted state snapshot for {}/{}",
                            step.workspace,
                            step.task_name
                        );
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        "Failed to download state for {}/{}, continuing with empty: {:#}",
                        step.workspace,
                        step.task_name,
                        e
                    );
                }
            }
        }
    }

    let state_dir_str = state_dir_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());
    let state_out_dir_str = state_out_dir_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());

    // ── Global workspace state: create temp dirs and download ─────────────────
    let global_state_temp = match tempfile::TempDir::new() {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::warn!(
                "Failed to create global state temp dir, global state will be unavailable: {:#}",
                e
            );
            None
        }
    };
    let (global_state_dir_path, global_state_out_dir_path) =
        if let Some(ref temp) = global_state_temp {
            let gsd = temp.path().join("global-state");
            let gsod = temp.path().join("global-state-out");
            let _ = std::fs::create_dir_all(&gsd);
            let _ = std::fs::create_dir_all(&gsod);
            (Some(gsd), Some(gsod))
        } else {
            (None, None)
        };

    // Download previous global state snapshot if the server indicates one exists
    if step.global_state_storage_key.is_some() {
        if let Some(ref gsd) = global_state_dir_path {
            match client
                .download_global_state_tarball(&step.workspace, Some(step.job_id))
                .await
            {
                Ok(Some(bytes)) => {
                    if let Err(e) = extract_state_tarball(&bytes, gsd) {
                        tracing::warn!("Failed to extract global state tarball: {:#}", e);
                    } else {
                        tracing::debug!("Extracted global state snapshot for {}", step.workspace);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        "Failed to download global state for {}, continuing with empty: {:#}",
                        step.workspace,
                        e
                    );
                }
            }
        }
    }

    let global_state_dir_str = global_state_dir_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());
    let global_state_out_dir_str = global_state_out_dir_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());

    // ── Artifacts: create a host-side tempdir the runner writes into ─────────
    // The directory lives until this function returns, so it's still readable
    // when the post-step scan/upload phase runs below.
    let artifacts_temp = if crate::executor::step_supports_artifacts(&step) {
        match tempfile::TempDir::new() {
            Ok(t) => Some(t),
            Err(e) => {
                tracing::warn!(
                    "Failed to create artifacts temp dir, artifact upload will be skipped: {:#}",
                    e
                );
                None
            }
        }
    } else {
        None
    };
    let artifacts_out_dir_path = artifacts_temp.as_ref().map(|t| t.path().to_path_buf());
    let artifacts_out_dir_str = artifacts_out_dir_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());

    // Execute the step inside an inner spawn to catch panics
    let inner_executor = executor.clone();
    let inner_step = step.clone();
    let inner_ws = ws_dir_str.clone();
    let inner_buffer = log_buffer.clone();
    let inner_state_lines = state_lines.clone();
    let inner_cancel = step_cancel.clone();
    let inner_client = client.clone();
    let inner_state_dir = state_dir_str.clone();
    let inner_state_out_dir = state_out_dir_str.clone();
    let inner_global_state_dir = global_state_dir_str.clone();
    let inner_global_state_out_dir = global_state_out_dir_str.clone();
    let inner_artifacts_out_dir = artifacts_out_dir_str.clone();
    let exec_handle = tokio::spawn(async move {
        inner_executor
            .execute_step(
                &inner_step,
                &inner_ws,
                inner_state_dir.as_deref(),
                inner_state_out_dir.as_deref(),
                inner_global_state_dir.as_deref(),
                inner_global_state_out_dir.as_deref(),
                inner_artifacts_out_dir.as_deref(),
                inner_buffer,
                inner_state_lines,
                inner_cancel,
                &inner_client,
            )
            .await
    });

    let result = if let Some(timeout_secs) = step
        .timeout_secs
        .and_then(|t| u64::try_from(t).ok())
        .filter(|&t| t > 0)
    {
        // Save an abort handle before consuming exec_handle with the timeout future.
        // If the timeout fires the JoinHandle is dropped (detached, not cancelled), so we
        // interact with the still-running task via abort_handle only.
        let abort_handle = exec_handle.abort_handle();
        match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), exec_handle).await
        {
            Ok(join_result) => match join_result {
                Ok(r) => r,
                Err(join_err) => {
                    let msg = extract_panic_message(join_err);
                    Err(anyhow::anyhow!(msg))
                }
            },
            Err(_elapsed) => {
                tracing::warn!(
                    step = %step.step_name,
                    timeout_secs,
                    "Step timed out, cancelling"
                );
                step_cancel.cancel(); // signal runner to stop gracefully
                                      // Give runner up to 10s to clean up (stop containers, delete pods) before
                                      // hard-aborting the task.
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                if !abort_handle.is_finished() {
                    tracing::warn!(
                        step = %step.step_name,
                        "Runner did not stop within grace period, aborting"
                    );
                    abort_handle.abort();
                }
                Err(anyhow::anyhow!("Step timed out after {}s", timeout_secs))
            }
        }
    } else {
        match exec_handle.await {
            Ok(inner_result) => inner_result,
            Err(join_err) => {
                let msg = extract_panic_message(join_err);
                Err(anyhow::anyhow!(msg))
            }
        }
    };

    // Stop the cancel-checker task
    cancel_checker.abort();

    // Signal the log pusher to stop after its current flush completes
    log_cancel.cancel();
    // Wait for log pusher to finish (timeout prevents hanging if something goes wrong)
    let _ = tokio::time::timeout(Duration::from_secs(5), log_handle).await;

    // Push any lines that accumulated between the last flush and shutdown
    let remaining = drain_log_buffer(&log_buffer);
    if !remaining.is_empty() {
        if let Err(e) = client
            .push_logs(step.job_id, &step.step_name, remaining)
            .await
        {
            tracing::warn!("Failed to push final logs: {:#}", e);
        }
    }

    // ── Upload new state if /state-out has content ───────────────────────────
    if result.is_ok() {
        // The runners join their log readers before they return, with two
        // bounded waits (kube: a 10 s log drain; shell: 500 ms after a cancel).
        // A line delivered later is lost from the job log and from state alike.
        let collected: StateLines =
            std::mem::take(&mut *state_lines.lock().unwrap_or_else(PoisonError::into_inner));
        if let Some(ref sod) = state_out_dir_path {
            if let Some(merged) = collected.state() {
                let state_json_path = sod.join("state.json");
                match serde_json::to_vec_pretty(merged) {
                    Ok(json_bytes) => {
                        if let Err(e) = std::fs::write(&state_json_path, json_bytes) {
                            tracing::warn!("Failed to write state.json: {:#}", e);
                        }
                    }
                    Err(e) => tracing::warn!("Failed to serialize state.json: {:#}", e),
                }
            }

            match dir_has_content(sod).await {
                Ok(true) => match build_state_tarball(sod) {
                    Ok(tarball_bytes) => {
                        let has_json = sod.join("state.json").exists();
                        if let Err(e) = client
                            .upload_state_tarball(
                                &step.workspace,
                                &step.task_name,
                                step.job_id,
                                tarball_bytes,
                                has_json,
                            )
                            .await
                        {
                            tracing::warn!("Failed to upload state snapshot: {:#}", e);
                        } else {
                            tracing::info!(
                                "Uploaded state snapshot for {}/{} (job {})",
                                step.workspace,
                                step.task_name,
                                step.job_id
                            );
                        }
                    }
                    Err(e) => tracing::warn!("Failed to build state tarball: {:#}", e),
                },
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!("Failed to inspect state-out dir, skipping upload: {:#}", e)
                }
            }
        }

        // ── Upload global state if /global-state-out has content ─────────────
        if let Some(ref gsod) = global_state_out_dir_path {
            if let Some(merged) = collected.global_state() {
                let state_json_path = gsod.join("state.json");
                match serde_json::to_vec_pretty(merged) {
                    Ok(json_bytes) => {
                        if let Err(e) = std::fs::write(&state_json_path, json_bytes) {
                            tracing::warn!("Failed to write global state.json: {:#}", e);
                        }
                    }
                    Err(e) => tracing::warn!("Failed to serialize global state.json: {:#}", e),
                }
            }

            match dir_has_content(gsod).await {
                Ok(true) => match build_state_tarball(gsod) {
                    Ok(tarball_bytes) => {
                        let has_json = gsod.join("state.json").exists();
                        if let Err(e) = client
                            .upload_global_state_tarball(
                                &step.workspace,
                                step.job_id,
                                tarball_bytes,
                                has_json,
                            )
                            .await
                        {
                            tracing::warn!("Failed to upload global state snapshot: {:#}", e);
                        } else {
                            tracing::info!(
                                "Uploaded global state snapshot for {} (job {})",
                                step.workspace,
                                step.job_id
                            );
                        }
                    }
                    Err(e) => tracing::warn!("Failed to build global state tarball: {:#}", e),
                },
                Ok(false) => {}
                Err(e) => tracing::warn!(
                    "Failed to inspect global state-out dir, skipping upload: {:#}",
                    e
                ),
            }
        }
    }

    // ── Upload artifacts if the step succeeded ───────────────────────────────
    //
    // A step is "succeeded" when the runner returned cleanly AND the user code
    // exited zero. Otherwise we leave any files in `/artifacts/` on disk and
    // skip the upload phase entirely — failed steps shouldn't pollute artifact
    // storage and re-runs shouldn't see partial outputs.
    //
    // On upload failure we roll back the rows + blobs we already wrote for this
    // step (best-effort) and demote the step to failed by overriding the error
    // message reported in the next block. The plan calls this "retry with
    // cleanup" — the upload is the implicit retry loop in `upload_with_retry`,
    // and the cleanup is `delete_step_artifacts`.
    let artifact_upload_error: Option<String> = match (&result, artifacts_out_dir_path.as_ref()) {
        (Ok(run_result), Some(dir)) if run_result.exit_code == 0 => {
            match upload_artifacts_for_step(&client, &step, dir).await {
                Ok(()) => None,
                Err(e) => {
                    let msg = format!("artifact upload failed: {e:#}");
                    tracing::error!("{}", msg);
                    if let Err(ce) = client
                        .delete_step_artifacts(step.job_id, &step.step_name)
                        .await
                    {
                        tracing::warn!("artifact cleanup also failed: {ce:#}");
                    }
                    push_error_log(&client, step.job_id, &step.step_name, &msg).await;
                    Some(msg)
                }
            }
        }
        _ => None,
    };

    // Tempdir cleanup is automatic when `artifacts_temp` drops at end of scope.
    drop(artifacts_temp);

    // Report result
    match result {
        Ok(run_result) => {
            let (exit_code, error) = if let Some(msg) = artifact_upload_error {
                (
                    if run_result.exit_code == 0 {
                        1
                    } else {
                        run_result.exit_code
                    },
                    Some(msg),
                )
            } else if run_result.exit_code != 0 {
                (
                    run_result.exit_code,
                    Some(format!(
                        "Exit code: {}\nStderr: {}",
                        run_result.exit_code, run_result.stderr
                    )),
                )
            } else {
                (run_result.exit_code, None)
            };
            if let Err(e) = client
                .report_step_complete(
                    step.job_id,
                    &step.step_name,
                    step.retry_attempt,
                    exit_code,
                    run_result.output,
                    error,
                )
                .await
            {
                tracing::error!("Failed to report step complete: {:#}", e);
            } else {
                tracing::info!(
                    "Successfully completed step '{}' for job {}",
                    step.step_name,
                    step.job_id
                );
            }
        }
        Err(e) => {
            let err_msg = format!("{:#}", e);
            tracing::error!("Step execution failed: {}", err_msg);
            push_error_log(&client, step.job_id, &step.step_name, &err_msg).await;
            if let Err(e) = client
                .report_step_complete(
                    step.job_id,
                    &step.step_name,
                    step.retry_attempt,
                    -1,
                    None,
                    Some(err_msg),
                )
                .await
            {
                tracing::error!("Failed to report step error: {:#}", e);
            }
        }
    }
}

/// Compute the poll interval with exponential backoff.
///
/// Returns `base * 2^(min(consecutive_idle - 1, 2))`, capped at 4× base.
/// When `consecutive_idle` is 0 (work was just found), returns `base`.
fn compute_poll_backoff(base: Duration, consecutive_idle: u32) -> Duration {
    if consecutive_idle <= 1 {
        return base;
    }
    let exp = (consecutive_idle - 1).min(2);
    base * 2u32.pow(exp)
}

/// Main worker loop: register, heartbeat, and poll for jobs.
///
/// The `cancel_token` is used for graceful shutdown. When cancelled, the loop stops
/// accepting new work and waits up to `DRAIN_TIMEOUT_SECS` for in-flight steps to finish.
#[tracing::instrument(skip(config, executor, cancel_token))]
pub async fn run_worker(
    config: WorkerConfig,
    executor: StepExecutor,
    cancel_token: CancellationToken,
) -> Result<()> {
    tracing::info!("Starting worker '{}'", config.worker_name);

    // Create shared clients, executor, and workspace cache
    let client = Arc::new(ServerClient::new(
        &config.server_url,
        &config.worker_token,
        config.connect_timeout_secs,
        config.request_timeout_secs,
    ));
    let executor = Arc::new(executor);
    let workspace_cache = Arc::new(WorkspaceCache::new(
        &config.workspace_cache_dir,
        config.max_retained_revisions,
    ));
    #[cfg(feature = "agent")]
    let agents_config: Option<Arc<stroem_agent::config::AgentsConfig>> =
        config.agents.map(Arc::new);

    // Ensure workspace cache base directory exists
    std::fs::create_dir_all(&config.workspace_cache_dir)
        .context("Failed to create workspace cache directory")?;

    // Register with server (retry with exponential backoff, but stop if cancelled)
    let worker_id = {
        let mut attempt = 0u32;
        loop {
            tokio::select! {
                result = client.register(&config.worker_name, &config.capabilities, &config.tags, config.exclusive, Some(env!("CARGO_PKG_VERSION"))) => {
                    match result {
                        Ok(id) => break id,
                        Err(e) => {
                            attempt += 1;
                            let delay = Duration::from_secs(2u64.saturating_pow(attempt).min(60));
                            tracing::warn!(
                                "Failed to register worker (attempt {attempt}), retrying in {}s: {:#}",
                                delay.as_secs(),
                                e
                            );
                            tokio::select! {
                                () = tokio::time::sleep(delay) => {},
                                () = cancel_token.cancelled() => {
                                    tracing::info!("Shutdown requested during registration, exiting");
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
                () = cancel_token.cancelled() => {
                    tracing::info!("Shutdown requested during registration, exiting");
                    return Ok(());
                }
            }
        }
    };
    tracing::info!("Registered as worker {}", worker_id);

    // Spawn heartbeat task (every 30s), stops when cancel_token is cancelled
    let heartbeat_client = client.clone();
    let heartbeat_worker_id = worker_id;
    let heartbeat_cancel = cancel_token.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    if let Err(e) = heartbeat_client.heartbeat(heartbeat_worker_id).await {
                        tracing::warn!("Heartbeat failed: {:#}", e);
                    } else {
                        tracing::debug!("Heartbeat sent successfully");
                    }
                }
                () = heartbeat_cancel.cancelled() => {
                    tracing::debug!("Heartbeat task stopping (shutdown)");
                    break;
                }
            }
        }
    });

    // Main poll loop with semaphore for max_concurrent
    let semaphore = Arc::new(Semaphore::new(config.max_concurrent));
    let poll_interval = Duration::from_secs(config.poll_interval_secs);

    tracing::info!(
        "Polling for jobs every {}s with max {} concurrent executions",
        config.poll_interval_secs,
        config.max_concurrent,
    );

    let mut consecutive_idle: u32 = 0;
    loop {
        // Acquire semaphore permit, or stop if cancelled
        let permit = tokio::select! {
            result = semaphore.clone().acquire_owned() => {
                result.context("Failed to acquire semaphore permit")?
            }
            () = cancel_token.cancelled() => {
                tracing::info!("Shutdown requested, stopping poll loop");
                break;
            }
        };

        // Try to claim a step, or stop if cancelled
        let claim_result = tokio::select! {
            result = client.claim_step(worker_id, &config.capabilities, &config.tags, config.exclusive) => result,
            () = cancel_token.cancelled() => {
                tracing::info!("Shutdown requested, stopping poll loop");
                drop(permit);
                break;
            }
        };

        match claim_result {
            Ok(Some(step)) => {
                consecutive_idle = 0;
                tracing::info!(
                    "Claimed step '{}' for job {} (workspace: {}, action: {})",
                    step.step_name,
                    step.job_id,
                    step.workspace,
                    step.action_name
                );

                let client_clone = client.clone();
                let executor_clone = executor.clone();
                let ws_cache_clone = workspace_cache.clone();
                #[cfg(feature = "agent")]
                let agents_config_clone = agents_config.clone();

                // Spawn a task to execute the step, releasing the permit when done
                tokio::spawn(async move {
                    let _permit = permit; // Hold permit until done
                    execute_claimed_step(
                        client_clone,
                        executor_clone,
                        ws_cache_clone,
                        step,
                        worker_id,
                        #[cfg(feature = "agent")]
                        agents_config_clone,
                    )
                    .await;
                });
            }
            Ok(None) => {
                // No work available, drop permit and sleep with backoff (or exit if cancelled)
                drop(permit);
                consecutive_idle = consecutive_idle.saturating_add(1);
                let backoff = compute_poll_backoff(poll_interval, consecutive_idle);
                tracing::debug!("No work available, sleeping {}ms", backoff.as_millis());
                tokio::select! {
                    () = tokio::time::sleep(backoff) => {},
                    () = cancel_token.cancelled() => {
                        tracing::info!("Shutdown requested, stopping poll loop");
                        break;
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Failed to claim step: {:#}", e);
                drop(permit);
                consecutive_idle = consecutive_idle.saturating_add(1);
                let backoff = compute_poll_backoff(poll_interval, consecutive_idle);
                tokio::select! {
                    () = tokio::time::sleep(backoff) => {},
                    () = cancel_token.cancelled() => {
                        tracing::info!("Shutdown requested, stopping poll loop");
                        break;
                    }
                }
            }
        }
    }

    // Drain: wait for all in-flight steps to complete
    tracing::info!(
        "Waiting up to {}s for in-flight steps to complete...",
        DRAIN_TIMEOUT_SECS
    );

    // Acquiring all permits means all spawned step tasks have released theirs (i.e., finished).
    let drain_result = tokio::time::timeout(
        Duration::from_secs(DRAIN_TIMEOUT_SECS),
        semaphore
            .acquire_many(u32::try_from(config.max_concurrent).expect("validated at config load")),
    )
    .await;

    match drain_result {
        Ok(Ok(_)) => {
            tracing::info!("All in-flight steps completed, worker shutting down cleanly");
        }
        Ok(Err(e)) => {
            tracing::warn!("Semaphore error during drain: {:#}", e);
        }
        Err(_) => {
            tracing::warn!(
                "Drain timeout ({}s) exceeded — some steps may not have finished",
                DRAIN_TIMEOUT_SECS
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic;
    use std::panic::panic_any;
    use std::sync::Mutex;

    // --- extract_panic_message tests ---

    #[tokio::test]
    async fn test_extract_panic_message_str() {
        let handle = tokio::spawn(async {
            panic!("boom");
            #[allow(unreachable_code)]
            ()
        });
        let err = handle.await.unwrap_err();
        let msg = extract_panic_message(err);
        assert_eq!(msg, "Runner panicked: boom");
    }

    #[tokio::test]
    async fn test_extract_panic_message_string() {
        let handle = tokio::spawn(async {
            panic!("{}", String::from("kaboom"));
            #[allow(unreachable_code)]
            ()
        });
        let err = handle.await.unwrap_err();
        let msg = extract_panic_message(err);
        assert_eq!(msg, "Runner panicked: kaboom");
    }

    #[tokio::test]
    async fn test_extract_panic_message_format_args() {
        // panic! with format args is common in Rust code (e.g. `panic!("error: {}", val)`)
        // This produces a String payload via format!()
        let handle = tokio::spawn(async {
            let code = 42;
            panic!("crypto provider missing: error code {}", code);
            #[allow(unreachable_code)]
            ()
        });
        let err = handle.await.unwrap_err();
        let msg = extract_panic_message(err);
        assert_eq!(
            msg,
            "Runner panicked: crypto provider missing: error code 42"
        );
    }

    #[tokio::test]
    async fn test_extract_panic_message_unknown() {
        let handle = tokio::spawn(async {
            panic_any(42i32);
            #[allow(unreachable_code)]
            ()
        });
        let err = handle.await.unwrap_err();
        let msg = extract_panic_message(err);
        assert_eq!(msg, "Runner panicked (unknown payload)");
    }

    #[tokio::test]
    async fn test_extract_panic_message_cancelled() {
        // Simulate a cancelled task by aborting it
        let handle = tokio::spawn(async {
            // Sleep long enough to be aborted
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        handle.abort();
        let err = handle.await.unwrap_err();
        assert!(err.is_cancelled());
        let msg = extract_panic_message(err);
        assert_eq!(msg, "Step task was cancelled");
    }

    // --- Full panic-catching flow (mirrors the actual spawn+await pattern in run_worker) ---

    #[tokio::test]
    async fn test_inner_spawn_panic_yields_anyhow_err() {
        // This tests the exact pattern from the main code:
        // spawn inner → panic → JoinError → extract_panic_message → Err(anyhow)
        let exec_handle = tokio::spawn(async {
            panic!("rustls crypto provider not set");
            #[allow(unreachable_code)]
            Ok::<String, anyhow::Error>("done".to_string())
        });

        let result: anyhow::Result<String> = match exec_handle.await {
            Ok(inner_result) => inner_result,
            Err(join_err) => {
                let msg = extract_panic_message(join_err);
                Err(anyhow::anyhow!(msg))
            }
        };

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert_eq!(err_msg, "Runner panicked: rustls crypto provider not set");
    }

    #[tokio::test]
    async fn test_inner_spawn_success_passes_through() {
        // Verify normal (non-panic) results pass through correctly
        let exec_handle = tokio::spawn(async { Ok::<i32, anyhow::Error>(42) });

        let result: anyhow::Result<i32> = match exec_handle.await {
            Ok(inner_result) => inner_result,
            Err(join_err) => {
                let msg = extract_panic_message(join_err);
                Err(anyhow::anyhow!(msg))
            }
        };

        assert_eq!(result.unwrap(), 42);
    }

    #[tokio::test]
    async fn test_inner_spawn_error_passes_through() {
        // Verify normal errors (not panics) pass through correctly
        let exec_handle = tokio::spawn(async {
            Err::<i32, anyhow::Error>(anyhow::anyhow!("connection refused"))
        });

        let result: anyhow::Result<i32> = match exec_handle.await {
            Ok(inner_result) => inner_result,
            Err(join_err) => {
                let msg = extract_panic_message(join_err);
                Err(anyhow::anyhow!(msg))
            }
        };

        assert!(result.is_err());
        // Should be the original error, not a panic message
        assert_eq!(result.unwrap_err().to_string(), "connection refused");
    }

    // ─── State tarball tests ──────────────────────────────────────────

    #[tokio::test]
    async fn test_dir_has_content_empty() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(!super::dir_has_content(dir.path()).await.unwrap());
    }

    #[tokio::test]
    async fn test_dir_has_content_with_file() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("file.txt"), "hello").unwrap();
        assert!(super::dir_has_content(dir.path()).await.unwrap());
    }

    /// Regression: `dir_has_content` must surface I/O errors (e.g. missing
    /// directory) instead of silently returning `false`. The previous
    /// implementation used `unwrap_or(false)` which swallowed read failures,
    /// suppressing state-snapshot uploads when the dir vanished mid-step.
    #[tokio::test]
    async fn test_dir_has_content_missing_dir_errors() {
        let dir = tempfile::TempDir::new().unwrap();
        let nonexistent = dir.path().join("does-not-exist");
        let result = super::dir_has_content(&nonexistent).await;
        assert!(
            result.is_err(),
            "missing dir must error, got {:?}",
            result.ok()
        );
    }

    // --- upload_with_retry tests (mocked HTTP) ---

    /// Regression: retry attempts must clone the body refcount, not the
    /// payload. We assert behavior via a mock server that flakes once then
    /// succeeds; the test verifies that the second attempt sends the same
    /// bytes (so the `Bytes::clone()` round-trip is intact). Before the
    /// fix the same path was `Vec<u8>::clone()` — semantically correct but
    /// O(n) per attempt, which the test cannot directly observe but is the
    /// reason for the type change.
    #[tokio::test]
    async fn test_upload_with_retry_succeeds_after_one_failure() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        // First call → 503, second → 200. wiremock evaluates mocks in
        // registration order with priorities; we use `up_to_n_times(1)`
        // for the failing mock so the success mock takes over on attempt 2.
        Mock::given(method("POST"))
            .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts/.+"))
            .respond_with(ResponseTemplate::new(503).set_body_string("transient"))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts/.+"))
            .respond_with(ResponseTemplate::new(200))
            .with_priority(2)
            .expect(1)
            .mount(&mock)
            .await;

        let client = crate::client::ServerClient::new(&mock.uri(), "t", Some(5), Some(30));
        let body = bytes::Bytes::from_static(b"hello-bytes-clone");
        let res = super::upload_with_retry(
            &client,
            Uuid::new_v4(),
            "step",
            "out.txt",
            "text/plain",
            body,
        )
        .await;
        assert!(res.is_ok(), "upload_with_retry should succeed: {res:?}");
    }

    /// Regression: the final attempt's failure must propagate. Three 503s in
    /// a row → Err. Locks in the "exhausted attempts" branch so a future
    /// refactor that turns 5xx into Ok by accident gets caught.
    #[tokio::test]
    async fn test_upload_with_retry_exhausts_and_errors() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts/.+"))
            .respond_with(ResponseTemplate::new(503).set_body_string("still down"))
            .expect(3)
            .mount(&mock)
            .await;

        let client = crate::client::ServerClient::new(&mock.uri(), "t", Some(5), Some(30));
        let body = bytes::Bytes::from_static(b"payload");
        let res = super::upload_with_retry(
            &client,
            Uuid::new_v4(),
            "step",
            "out.txt",
            "text/plain",
            body,
        )
        .await;
        assert!(res.is_err());
    }

    #[test]
    fn test_state_tarball_roundtrip() {
        let src = tempfile::TempDir::new().unwrap();
        std::fs::write(src.path().join("state.json"), r#"{"key":"val"}"#).unwrap();
        std::fs::write(src.path().join("cert.pem"), "cert-data").unwrap();

        let tarball = super::build_state_tarball(src.path()).unwrap();

        let dst = tempfile::TempDir::new().unwrap();
        super::extract_state_tarball(&tarball, dst.path()).unwrap();

        let json = std::fs::read_to_string(dst.path().join("state.json")).unwrap();
        assert_eq!(json, r#"{"key":"val"}"#);
        let cert = std::fs::read_to_string(dst.path().join("cert.pem")).unwrap();
        assert_eq!(cert, "cert-data");
    }

    #[test]
    fn test_extract_state_tarball_malformed() {
        let dir = tempfile::TempDir::new().unwrap();
        let result = super::extract_state_tarball(&[0x00, 0x01, 0x02], dir.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_build_state_tarball_empty_dir() {
        // An empty directory should still produce a valid (empty) tarball.
        let src = tempfile::TempDir::new().unwrap();
        let tarball = super::build_state_tarball(src.path()).unwrap();
        // A valid gzip stream starts with the magic bytes 0x1f 0x8b.
        assert!(tarball.len() >= 2);
        assert_eq!(tarball[0], 0x1f);
        assert_eq!(tarball[1], 0x8b);
    }

    // --- compute_poll_backoff tests ---

    #[test]
    fn test_poll_backoff_zero_returns_base() {
        let base = Duration::from_secs(2);
        assert_eq!(compute_poll_backoff(base, 0), base);
    }

    #[test]
    fn test_poll_backoff_one_returns_base() {
        let base = Duration::from_secs(2);
        assert_eq!(compute_poll_backoff(base, 1), base);
    }

    #[test]
    fn test_poll_backoff_two_doubles() {
        let base = Duration::from_secs(2);
        assert_eq!(compute_poll_backoff(base, 2), Duration::from_secs(4));
    }

    #[test]
    fn test_poll_backoff_three_quadruples() {
        let base = Duration::from_secs(2);
        assert_eq!(compute_poll_backoff(base, 3), Duration::from_secs(8));
    }

    #[test]
    fn test_poll_backoff_capped_at_4x() {
        let base = Duration::from_secs(2);
        assert_eq!(compute_poll_backoff(base, 100), Duration::from_secs(8));
        assert_eq!(compute_poll_backoff(base, 4), Duration::from_secs(8));
        assert_eq!(compute_poll_backoff(base, u32::MAX), Duration::from_secs(8));
    }

    // --- drain_log_buffer tests ---

    #[test]
    fn test_drain_log_buffer_normal() {
        let buffer = Mutex::new(vec![
            serde_json::json!({"stream": "stdout", "line": "hello"}),
            serde_json::json!({"stream": "stderr", "line": "warning"}),
        ]);
        let lines = drain_log_buffer(&buffer);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["line"], "hello");
        assert_eq!(lines[1]["line"], "warning");

        // Buffer should be empty after drain
        let lines = drain_log_buffer(&buffer);
        assert!(lines.is_empty());
    }

    #[test]
    fn test_drain_log_buffer_empty() {
        let buffer = Mutex::new(Vec::<serde_json::Value>::new());
        let lines = drain_log_buffer(&buffer);
        assert!(lines.is_empty());
    }

    #[test]
    fn test_drain_log_buffer_many_entries() {
        let entries: Vec<serde_json::Value> = (0..100)
            .map(|i| serde_json::json!({"line": format!("line-{}", i)}))
            .collect();
        let buffer = Mutex::new(entries);
        let lines = drain_log_buffer(&buffer);
        assert_eq!(lines.len(), 100);
        assert_eq!(lines[0]["line"], "line-0");
        assert_eq!(lines[99]["line"], "line-99");
    }

    #[test]
    fn test_poisoned_mutex_recovery() {
        let mutex = Arc::new(Mutex::new(vec![serde_json::json!({"line": "before"})]));

        // Poison the mutex by panicking while holding the lock
        let mutex_clone = mutex.clone();
        let _ = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let _guard = mutex_clone.lock().unwrap();
            panic!("poisoning the mutex");
        }));

        // Verify the mutex is poisoned
        assert!(mutex.lock().is_err());

        // drain_log_buffer should recover from the poisoned mutex
        let lines = drain_log_buffer(&mutex);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["line"], "before");

        // Buffer should now be empty (and still poisoned, but drain handles it)
        let lines = drain_log_buffer(&mutex);
        assert!(lines.is_empty());
    }

    #[test]
    fn test_poisoned_mutex_repeated_drain_after_push() {
        let mutex = Arc::new(Mutex::new(vec![serde_json::json!({"line": "initial"})]));

        // Poison the mutex
        let mutex_clone = mutex.clone();
        let _ = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let _guard = mutex_clone.lock().unwrap();
            panic!("poison");
        }));

        // Drain the initial data
        let lines = drain_log_buffer(&mutex);
        assert_eq!(lines.len(), 1);

        // After poisoning, we can still push via into_inner and drain again
        // This simulates what happens when the log callback writes after a panic
        match mutex.lock() {
            Ok(mut buf) => buf.push(serde_json::json!({"line": "after"})),
            Err(poisoned) => poisoned
                .into_inner()
                .push(serde_json::json!({"line": "after"})),
        }

        let lines = drain_log_buffer(&mutex);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["line"], "after");
    }

    // --- execute_claimed_step integration tests (using wiremock) ---

    #[cfg(test)]
    mod execute_step_tests {
        use super::super::*;
        use crate::client::{ClaimedStep, ServerClient};
        use crate::executor::StepExecutor;
        use crate::workspace_cache::WorkspaceCache;
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use uuid::Uuid;
        use wiremock::matchers::{method, path, path_regex, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        /// Build a minimal valid gzipped tarball containing a single shell script.
        fn create_test_tarball() -> Vec<u8> {
            let buf = Vec::new();
            let encoder = GzEncoder::new(buf, Compression::default());
            let mut archive = tar::Builder::new(encoder);

            let data = b"#!/bin/sh\necho hello-from-workspace\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            archive
                .append_data(&mut header, "run.sh", &data[..])
                .unwrap();

            let encoder = archive.into_inner().unwrap();
            encoder.finish().unwrap()
        }

        /// Mount common server mocks (start, logs, complete, cancel check).
        async fn mount_common_mocks(mock_server: &MockServer) {
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/start"))
                .respond_with(ResponseTemplate::new(200))
                .mount(mock_server)
                .await;

            Mock::given(method("POST"))
                .and(path("/worker/jobs"))
                .respond_with(ResponseTemplate::new(200))
                .mount(mock_server)
                .await;

            // Catch-all for log push (path: /worker/jobs/{id}/logs)
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/logs"))
                .respond_with(ResponseTemplate::new(200))
                .mount(mock_server)
                .await;

            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/complete"))
                .respond_with(ResponseTemplate::new(200))
                .mount(mock_server)
                .await;

            Mock::given(method("GET"))
                .and(path_regex(r"/worker/jobs/.+/cancelled"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"cancelled": false})),
                )
                .mount(mock_server)
                .await;
        }

        fn make_step(job_id: Uuid, cmd: &str) -> ClaimedStep {
            ClaimedStep {
                job_id,
                workspace: "default".to_string(),
                task_name: "test-task".to_string(),
                step_name: "test-step".to_string(),
                action_name: "test-action".to_string(),
                action_type: "script".to_string(),
                action_image: None,
                action_spec: Some(stroem_common::secret::Secret::new(
                    serde_json::json!({"script": cmd}),
                )),
                input: None,
                runner: Some("local".to_string()),
                timeout_secs: None,
                revision: None,
                retry_attempt: None,
                agent_provider_name: None,
                agent_prompt: None,
                agent_system_prompt: None,
                mcp_servers: None,
                agent_state: None,
                agent_tool_tasks: None,
                event_source_config: None,
                state_storage_key: None,
                state_has_json: None,
                global_state_storage_key: None,
                global_state_has_json: None,
                input_files: Vec::new(),
                inputs_dir: None,
            }
        }

        /// A 409 on start: another attempt runs. Neither kind of step may run.
        #[tokio::test]
        async fn test_refused_start_runs_nothing() {
            for action_type in ["script", "agent"] {
                let mock_server = MockServer::start().await;
                Mock::given(path_regex(r"/worker/jobs/.+/steps/.+/start"))
                    .respond_with(ResponseTemplate::new(409))
                    .expect(1)
                    .mount(&mock_server)
                    .await;
                Mock::given(path("/worker/workspace/default.tar.gz"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_bytes(create_test_tarball())
                            .insert_header("X-Revision", "test-rev-1"),
                    )
                    .mount(&mock_server)
                    .await;
                mount_common_mocks(&mock_server).await;

                let cache = tempfile::tempdir().unwrap();
                let marker = cache.path().join("ran");
                let mut step = make_step(Uuid::new_v4(), &format!("touch {}", marker.display()));
                step.action_type = action_type.to_string();
                step.retry_attempt = Some(0);
                execute_claimed_step(
                    Arc::new(ServerClient::new(&mock_server.uri(), "t", None, None)),
                    Arc::new(StepExecutor::new()),
                    Arc::new(WorkspaceCache::new(cache.path().to_str().unwrap(), None)),
                    step,
                    Uuid::new_v4(),
                    #[cfg(feature = "agent")]
                    None,
                )
                .await;

                assert!(!marker.exists(), "{action_type}: the script ran");
                let requests = mock_server.received_requests().await.unwrap();
                assert!(
                    !requests.iter().any(|r| r.url.path().ends_with("/complete")),
                    "{action_type}: reported a result"
                );
            }
        }

        /// The claim's attempt comes back in the start and complete reports; an
        /// older server sends none and gets none.
        #[tokio::test]
        async fn test_attempt_is_claimed_and_echoed() {
            for attempt in [None, Some(2)] {
                let mock_server = MockServer::start().await;
                let mut claim = serde_json::json!({
                    "workspace": "default", "job_id": Uuid::new_v4(), "step_name": "s",
                    "action_name": "a", "action_type": "script", "runner": "local",
                    "action_spec": {"script": "true"}
                });
                if let Some(n) = attempt {
                    claim["retry_attempt"] = n.into();
                }
                Mock::given(path("/worker/jobs/claim"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(claim))
                    .mount(&mock_server)
                    .await;
                Mock::given(path("/worker/workspace/default.tar.gz"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_bytes(create_test_tarball())
                            .insert_header("X-Revision", "test-rev-1"),
                    )
                    .mount(&mock_server)
                    .await;
                mount_common_mocks(&mock_server).await;

                let client = Arc::new(ServerClient::new(&mock_server.uri(), "t", None, None));
                let step = client
                    .claim_step(Uuid::new_v4(), &["script".to_string()], &[], false)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(step.retry_attempt, attempt);
                let cache = tempfile::tempdir().unwrap();
                execute_claimed_step(
                    client,
                    Arc::new(StepExecutor::new()),
                    Arc::new(WorkspaceCache::new(cache.path().to_str().unwrap(), None)),
                    step,
                    Uuid::new_v4(),
                    #[cfg(feature = "agent")]
                    None,
                )
                .await;

                for report in ["/start", "/complete"] {
                    let requests = mock_server.received_requests().await.unwrap();
                    let request = requests
                        .iter()
                        .find(|r| r.url.path().ends_with(report))
                        .unwrap_or_else(|| panic!("no {report} report"));
                    let body: serde_json::Value = request.body_json().unwrap();
                    let sent = body.get("retry_attempt").and_then(|v| v.as_i64());
                    assert_eq!(sent, attempt.map(i64::from), "{report}: {body}");
                }
            }
        }

        #[tokio::test]
        async fn test_execute_claimed_step_happy_path() {
            let mock_server = MockServer::start().await;

            // Workspace tarball endpoint
            Mock::given(method("GET"))
                .and(path("/worker/workspace/default.tar.gz"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(create_test_tarball())
                        .insert_header("X-Revision", "test-rev-1"),
                )
                .mount(&mock_server)
                .await;

            mount_common_mocks(&mock_server).await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            // Create the cache base dir so workspace extraction works
            std::fs::create_dir_all(temp_dir.path()).unwrap();
            let executor = Arc::new(StepExecutor::new());
            let ws_cache = Arc::new(WorkspaceCache::new(temp_dir.path().to_str().unwrap(), None));

            let job_id = Uuid::new_v4();
            let step = make_step(job_id, "echo hello");

            // Should complete without panicking
            execute_claimed_step(
                client,
                executor,
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;

            // Verify the complete endpoint was called (mock will fail test if not matched
            // when verify_received_requests is configured; here we rely on no panic)
        }

        #[tokio::test]
        async fn test_execute_claimed_step_workspace_download_failure() {
            let mock_server = MockServer::start().await;

            // Workspace endpoint returns 500
            Mock::given(method("GET"))
                .and(path("/worker/workspace/default.tar.gz"))
                .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
                .mount(&mock_server)
                .await;

            // Log push (error message pushed before complete)
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/logs"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&mock_server)
                .await;

            // Complete endpoint must be called with error
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/complete"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&mock_server)
                .await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            let executor = Arc::new(StepExecutor::new());
            let ws_cache = Arc::new(WorkspaceCache::new(temp_dir.path().to_str().unwrap(), None));

            let job_id = Uuid::new_v4();
            let step = make_step(job_id, "echo hello");

            execute_claimed_step(
                client,
                executor,
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;

            // wiremock asserts `expect(1)` is satisfied on drop
        }

        #[tokio::test]
        async fn test_execute_claimed_step_command_failure() {
            let mock_server = MockServer::start().await;

            // Workspace tarball
            Mock::given(method("GET"))
                .and(path("/worker/workspace/default.tar.gz"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(create_test_tarball())
                        .insert_header("X-Revision", "test-rev-2"),
                )
                .mount(&mock_server)
                .await;

            mount_common_mocks(&mock_server).await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            let executor = Arc::new(StepExecutor::new());
            let ws_cache = Arc::new(WorkspaceCache::new(temp_dir.path().to_str().unwrap(), None));

            let job_id = Uuid::new_v4();
            // "exit 1" causes non-zero exit code
            let step = make_step(job_id, "exit 1");

            // Should complete without panicking even on command failure
            execute_claimed_step(
                client,
                executor,
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;
        }

        /// Regression: when artifact upload fails after all retries, the worker
        /// MUST roll back the partial upload by calling `delete_step_artifacts`,
        /// and the step MUST be reported with a non-zero exit code carrying the
        /// upload error. Three 500s in a row on the per-file POST exhausts
        /// `upload_with_retry`; we then assert (a) the DELETE cleanup route is
        /// called exactly once, and (b) `complete` is invoked with `exit_code != 0`.
        #[tokio::test]
        async fn test_execute_claimed_step_artifact_upload_retry_then_cleanup() {
            let mock_server = MockServer::start().await;

            // Workspace tarball
            Mock::given(method("GET"))
                .and(path("/worker/workspace/default.tar.gz"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(create_test_tarball())
                        .insert_header("X-Revision", "test-rev-upload-fail"),
                )
                .mount(&mock_server)
                .await;

            mount_common_mocks(&mock_server).await;

            // Per-file artifact upload always returns 500 — exhausts the three
            // in-loop retries inside `upload_with_retry` and surfaces an error
            // to the caller. expect(3) locks in the retry-attempt count.
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts/.+"))
                .respond_with(ResponseTemplate::new(500).set_body_string("blob backend down"))
                .with_priority(1)
                .expect(3)
                .mount(&mock_server)
                .await;

            // Step-scoped cleanup endpoint MUST be hit exactly once after the
            // retries exhaust. Distinct from the per-file upload route — this
            // matches the DELETE without a trailing filename segment.
            Mock::given(method("DELETE"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts$"))
                .respond_with(ResponseTemplate::new(200))
                .with_priority(1)
                .expect(1)
                .mount(&mock_server)
                .await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(temp_dir.path()).unwrap();
            let executor = Arc::new(StepExecutor::new());
            let ws_cache = Arc::new(WorkspaceCache::new(temp_dir.path().to_str().unwrap(), None));

            let job_id = Uuid::new_v4();
            // Script writes a single artifact then exits 0, forcing the upload
            // path to run. `$ARTIFACTS_DIR` is the host-side tempdir for the
            // ("script", "local") dispatch.
            let step = make_step(
                job_id,
                r#"mkdir -p "$ARTIFACTS_DIR" && echo data > "$ARTIFACTS_DIR/out.txt""#,
            );

            execute_claimed_step(
                client,
                executor,
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;

            // Assert: complete was called with a non-zero exit_code carrying
            // the upload failure. We pull recorded requests and find the
            // complete call — the body is JSON `{exit_code, output, error}`.
            let received = mock_server.received_requests().await.unwrap();
            let completes: Vec<_> = received
                .iter()
                .filter(|r| {
                    r.method.as_str() == "POST"
                        && r.url.path().ends_with("/complete")
                        && r.url.path().contains("/steps/")
                })
                .collect();
            assert_eq!(
                completes.len(),
                1,
                "expected exactly one complete call, got {}",
                completes.len()
            );
            let body: serde_json::Value =
                serde_json::from_slice(&completes[0].body).expect("complete body should be JSON");
            let exit_code = body
                .get("exit_code")
                .and_then(|v| v.as_i64())
                .expect("complete body should have exit_code");
            assert_ne!(
                exit_code, 0,
                "step must report non-zero exit on artifact upload failure, got {exit_code}"
            );
            let error = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            assert!(
                error.contains("artifact upload failed"),
                "complete error must mention artifact upload failure, got: {error}"
            );
            // wiremock verifies expect(3) on upload + expect(1) on cleanup on drop.
        }

        /// Regression: a failed step (non-zero exit) MUST NOT upload artifacts
        /// even if files were written to `$ARTIFACTS_DIR` before the failure.
        /// The condition is in poller.rs around line 709:
        /// `(Ok(run_result), Some(dir)) if run_result.exit_code == 0`. If the
        /// guard regresses to e.g. always-upload, this test catches it because
        /// the `expect(0)` mock on the upload route panics on drop.
        #[tokio::test]
        async fn test_execute_claimed_step_failed_step_skips_artifact_upload() {
            let mock_server = MockServer::start().await;

            Mock::given(method("GET"))
                .and(path("/worker/workspace/default.tar.gz"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(create_test_tarball())
                        .insert_header("X-Revision", "test-rev-fail-skip"),
                )
                .mount(&mock_server)
                .await;

            mount_common_mocks(&mock_server).await;

            // Asserts ZERO upload calls. The mock returns 500 so that if the
            // skip-on-failure guard regresses, the upload error path would
            // amplify the failure — but we never expect to get here.
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts/.+"))
                .respond_with(ResponseTemplate::new(500))
                .with_priority(1)
                .expect(0)
                .mount(&mock_server)
                .await;

            // Cleanup must NOT be invoked either — there was no upload to clean up.
            Mock::given(method("DELETE"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts$"))
                .respond_with(ResponseTemplate::new(200))
                .with_priority(1)
                .expect(0)
                .mount(&mock_server)
                .await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(temp_dir.path()).unwrap();
            let executor = Arc::new(StepExecutor::new());
            let ws_cache = Arc::new(WorkspaceCache::new(temp_dir.path().to_str().unwrap(), None));

            let job_id = Uuid::new_v4();
            // Plant a file in $ARTIFACTS_DIR, then exit non-zero. The guard
            // should suppress the upload despite the file being present.
            let step = make_step(
                job_id,
                r#"mkdir -p "$ARTIFACTS_DIR" && echo planted > "$ARTIFACTS_DIR/out.txt" && exit 1"#,
            );

            execute_claimed_step(
                client,
                executor,
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;

            // wiremock verifies both expect(0) mocks on drop.
        }

        /// Regression: a step cancelled mid-execution MUST NOT upload artifacts
        /// even if files were already written to `$ARTIFACTS_DIR`. Cancellation
        /// surfaces as `exit_code = -1` from the runner (see ShellRunner Outcome::Cancelled),
        /// which the upload guard treats as "not exit 0" → skip. Driven by the
        /// `/worker/jobs/{id}/cancelled` endpoint returning `cancelled: true`,
        /// the same path the cancel-checker polls every 5s (first tick fires
        /// immediately on `tokio::time::interval`).
        #[tokio::test]
        async fn test_execute_claimed_step_cancelled_skips_artifact_upload() {
            let mock_server = MockServer::start().await;

            Mock::given(method("GET"))
                .and(path("/worker/workspace/default.tar.gz"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(create_test_tarball())
                        .insert_header("X-Revision", "test-rev-cancel-skip"),
                )
                .mount(&mock_server)
                .await;

            // Manually mount everything except the cancellation endpoint so we
            // can override it with `cancelled: true`. Mirrors `mount_common_mocks`
            // for the rest.
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/start"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&mock_server)
                .await;
            Mock::given(method("POST"))
                .and(path("/worker/jobs"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&mock_server)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/logs"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&mock_server)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/complete"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&mock_server)
                .await;

            // Cancellation poll returns true from the first tick — the runner
            // gets killed almost immediately, the step result becomes
            // exit_code = -1, and the upload guard skips.
            Mock::given(method("GET"))
                .and(path_regex(r"/worker/jobs/.+/cancelled"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"cancelled": true})),
                )
                .mount(&mock_server)
                .await;

            // No upload calls expected.
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts/.+"))
                .respond_with(ResponseTemplate::new(500))
                .with_priority(1)
                .expect(0)
                .mount(&mock_server)
                .await;
            // No cleanup either — no partial upload occurred.
            Mock::given(method("DELETE"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts$"))
                .respond_with(ResponseTemplate::new(200))
                .with_priority(1)
                .expect(0)
                .mount(&mock_server)
                .await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(temp_dir.path()).unwrap();
            let executor = Arc::new(StepExecutor::new());
            let ws_cache = Arc::new(WorkspaceCache::new(temp_dir.path().to_str().unwrap(), None));

            let job_id = Uuid::new_v4();
            // Plant the artifact first, then sleep long enough that the
            // cancel-checker's first tick (immediate) wins the race against
            // the sleep finishing. The shell runner kills the child on cancel.
            let step = make_step(
                job_id,
                r#"mkdir -p "$ARTIFACTS_DIR" && echo planted > "$ARTIFACTS_DIR/out.txt" && sleep 30"#,
            );

            execute_claimed_step(
                client,
                executor,
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;

            // wiremock verifies both expect(0) mocks on drop.
        }

        /// Regression: a successful step with an empty `$ARTIFACTS_DIR` MUST NOT
        /// hit the upload endpoint at all (scan returns zero files → no per-file
        /// POSTs) and the step still reports `exit_code = 0`. Locks in the
        /// "nothing to do" branch of `upload_artifacts_for_step`.
        #[tokio::test]
        async fn test_execute_claimed_step_empty_artifacts_dir_no_upload() {
            let mock_server = MockServer::start().await;

            Mock::given(method("GET"))
                .and(path("/worker/workspace/default.tar.gz"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(create_test_tarball())
                        .insert_header("X-Revision", "test-rev-empty-dir"),
                )
                .mount(&mock_server)
                .await;

            mount_common_mocks(&mock_server).await;

            // Asserts ZERO upload calls — the runner exits 0 but the tempdir
            // is empty, so the scan finds nothing and the loop is a no-op.
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts/.+"))
                .respond_with(ResponseTemplate::new(500))
                .with_priority(1)
                .expect(0)
                .mount(&mock_server)
                .await;
            // Cleanup likewise must NOT be invoked — upload succeeded vacuously.
            Mock::given(method("DELETE"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/artifacts$"))
                .respond_with(ResponseTemplate::new(200))
                .with_priority(1)
                .expect(0)
                .mount(&mock_server)
                .await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(temp_dir.path()).unwrap();
            let executor = Arc::new(StepExecutor::new());
            let ws_cache = Arc::new(WorkspaceCache::new(temp_dir.path().to_str().unwrap(), None));

            let job_id = Uuid::new_v4();
            // Don't touch $ARTIFACTS_DIR. Exit 0 cleanly.
            let step = make_step(job_id, "echo done");

            execute_claimed_step(
                client,
                executor,
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;

            // Step still reports exit_code = 0.
            let received = mock_server.received_requests().await.unwrap();
            let completes: Vec<_> = received
                .iter()
                .filter(|r| {
                    r.method.as_str() == "POST"
                        && r.url.path().ends_with("/complete")
                        && r.url.path().contains("/steps/")
                })
                .collect();
            assert_eq!(
                completes.len(),
                1,
                "expected exactly one complete call, got {}",
                completes.len()
            );
            let body: serde_json::Value =
                serde_json::from_slice(&completes[0].body).expect("complete body should be JSON");
            assert_eq!(
                body.get("exit_code").and_then(|v| v.as_i64()),
                Some(0),
                "successful empty-artifacts step should report exit_code = 0"
            );
        }

        #[tokio::test]
        async fn test_execute_claimed_step_with_pinned_revision() {
            let mock_server = MockServer::start().await;

            // Workspace tarball endpoint — must accept ?revision= query param
            Mock::given(method("GET"))
                .and(path("/worker/workspace/default.tar.gz"))
                .and(query_param("revision", "pinned-rev-123"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(create_test_tarball())
                        .insert_header("X-Revision", "pinned-rev-123"),
                )
                .expect(1)
                .mount(&mock_server)
                .await;

            mount_common_mocks(&mock_server).await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(temp_dir.path()).unwrap();
            let executor = Arc::new(StepExecutor::new());
            let ws_cache = Arc::new(WorkspaceCache::new(temp_dir.path().to_str().unwrap(), None));

            let job_id = Uuid::new_v4();
            let mut step = make_step(job_id, "echo hello");
            step.revision = Some("pinned-rev-123".to_string());

            // Should complete successfully, using the pinned revision endpoint
            execute_claimed_step(
                client,
                executor,
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;

            // wiremock verifies the ?revision= query param was sent (via expect(1))
        }

        // --- file inputs (spec 2026-10-29-file-inputs § 5.4, § 6.1, § 6.2) ---

        use stroem_common::file_field::ClaimedInputFile;

        fn input_file(name: &str, body: &[u8]) -> ClaimedInputFile {
            use sha2::{Digest, Sha256};
            ClaimedInputFile {
                file_id: stroem_common::file_field::new_file_id(),
                safe_name: name.to_string(),
                size_bytes: body.len() as u64,
                sha256: hex::encode(Sha256::digest(body)),
            }
        }

        async fn mount_input_file(
            mock_server: &MockServer,
            job_id: Uuid,
            file: &ClaimedInputFile,
            response: ResponseTemplate,
        ) {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/worker/jobs/{job_id}/input-files/{}",
                    file.file_id
                )))
                .respond_with(response)
                .mount(mock_server)
                .await;
        }

        async fn mount_workspace(mock_server: &MockServer) {
            Mock::given(method("GET"))
                .and(path("/worker/workspace/default.tar.gz"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(create_test_tarball())
                        .insert_header("X-Revision", "test-rev-1"),
                )
                .mount(mock_server)
                .await;
        }

        /// Bodies of every `/steps/{step}/complete` request.
        async fn complete_bodies(mock_server: &MockServer) -> Vec<serde_json::Value> {
            mock_server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/complete"))
                .map(|r| serde_json::from_slice(&r.body).unwrap())
                .collect()
        }

        /// Every pushed log line, in order.
        async fn pushed_lines(mock_server: &MockServer) -> Vec<String> {
            let mut lines = Vec::new();
            for r in mock_server.received_requests().await.unwrap() {
                if r.method.as_str() == "POST" && r.url.path().ends_with("/logs") {
                    let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                    for l in body["lines"].as_array().unwrap() {
                        lines.push(l["line"].as_str().unwrap().to_string());
                    }
                }
            }
            lines
        }

        fn step_kind(action_type: &str, runner: Option<&str>, files: bool) -> ClaimedStep {
            let mut step = make_step(Uuid::new_v4(), "true");
            step.action_type = action_type.to_string();
            step.runner = runner.map(str::to_string);
            if files {
                step.input_files = vec![input_file("a.txt", b"a")];
            }
            step
        }

        #[test]
        fn needs_worker_download_cases() {
            for (action_type, runner) in [
                ("script", Some("local")),
                ("script", None),
                ("script", Some("docker")),
                ("docker", None),
                ("docker", Some("docker")),
            ] {
                assert!(
                    needs_worker_download(&step_kind(action_type, runner, true)),
                    "{action_type}/{runner:?} downloads on the worker"
                );
                assert!(
                    !needs_worker_download(&step_kind(action_type, runner, false)),
                    "{action_type}/{runner:?} without files downloads nothing"
                );
            }
            for (action_type, runner) in [
                ("script", Some("pod")),
                ("pod", None),
                ("pod", Some("pod")),
                ("agent", None),
            ] {
                assert!(
                    !needs_worker_download(&step_kind(action_type, runner, true)),
                    "{action_type}/{runner:?} never downloads on the worker"
                );
            }
        }

        #[test]
        fn inputs_dir_guard_removes_read_only_tree() {
            let tmp = tempfile::tempdir().unwrap();
            // The layout `place_input_files` makes: {wrapper 0700}/in 0555/{file_id} 0555/file 0444.
            let root = tmp.path().join("stroem-inputs-test");
            let in_dir = root.join("in");
            let file_dir = in_dir.join(stroem_common::file_field::new_file_id());
            std::fs::create_dir_all(&file_dir).unwrap();
            let file = file_dir.join("data.csv");
            std::fs::write(&file, b"x").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
                std::fs::set_permissions(&file_dir, std::fs::Permissions::from_mode(0o555))
                    .unwrap();
                std::fs::set_permissions(&in_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
                // Precondition: a plain removal cannot unlink a file in a 0555 dir
                // (unless the test runs as root, which ignores permissions).
                let is_root = std::process::Command::new("id")
                    .arg("-u")
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
                    .unwrap_or(false);
                if !is_root {
                    assert!(std::fs::remove_file(&file).is_err());
                }
            }

            drop(InputsDirGuard::new(root.clone()));
            assert!(!root.exists(), "the guard removes the whole read-only tree");
            // A second drop on a missing dir must not panic.
            drop(InputsDirGuard::new(root.clone()));
        }

        #[tokio::test]
        async fn place_input_files_makes_a_read_only_tree() {
            let mock_server = MockServer::start().await;
            let job_id = Uuid::new_v4();
            let a = input_file("a.csv", b"first");
            let b = input_file("b.json", b"{\"second\":true}");
            for (f, body) in [(&a, &b"first"[..]), (&b, &b"{\"second\":true}"[..])] {
                mount_input_file(
                    &mock_server,
                    job_id,
                    f,
                    ResponseTemplate::new(200).set_body_bytes(body.to_vec()),
                )
                .await;
            }
            let client = ServerClient::new(&mock_server.uri(), "t", Some(5), Some(30));
            let tmp = tempfile::tempdir().unwrap();
            let wrapper = tmp.path().join("stroem-inputs-place");
            let root = wrapper.join("in");
            let mut step = make_step(job_id, "true");
            step.input_files = vec![a.clone(), b.clone()];
            step.inputs_dir = Some(root.to_string_lossy().into_owned());

            let guard = place_input_files(&client, &step, 3, Duration::from_millis(1))
                .await
                .expect("files are placed");
            assert_eq!(
                std::fs::read(root.join(&a.file_id).join(&a.safe_name)).unwrap(),
                b"first"
            );
            assert_eq!(
                std::fs::read(root.join(&b.file_id).join(&b.safe_name)).unwrap(),
                b"{\"second\":true}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = |p: &std::path::Path| {
                    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
                };
                assert_eq!(
                    mode(&wrapper),
                    0o700,
                    "other host users cannot traverse the wrapper"
                );
                assert_eq!(mode(&root), 0o555);
                for f in [&a, &b] {
                    assert_eq!(mode(&root.join(&f.file_id)), 0o555);
                    assert_eq!(mode(&root.join(&f.file_id).join(&f.safe_name)), 0o444);
                }
            }
            drop(guard);
            assert!(!wrapper.exists(), "the guard removes the whole wrapper");
        }

        #[tokio::test]
        async fn place_input_files_rejects_a_bad_or_existing_dir() {
            let client = ServerClient::new("http://127.0.0.1:9", "t", Some(5), Some(30));
            let mut step = make_step(Uuid::new_v4(), "true");
            step.input_files = vec![input_file("a.txt", b"a")];
            let place = |step: ClaimedStep| {
                let client = client.clone();
                async move { place_input_files(&client, &step, 1, Duration::from_millis(1)).await }
            };

            step.inputs_dir = None;
            assert!(place(step.clone()).await.is_err());

            step.inputs_dir = Some("relative/stroem-inputs-x/in".to_string());
            assert!(place(step.clone()).await.is_err());
            assert!(!std::path::Path::new("relative").exists());

            // Not `{wrapper}/in`: refused before anything is created.
            let tmp = tempfile::tempdir().unwrap();
            let odd = tmp.path().join("stroem-inputs-odd").join("other");
            step.inputs_dir = Some(odd.to_string_lossy().into_owned());
            assert!(place(step.clone()).await.is_err());
            assert!(!tmp.path().join("stroem-inputs-odd").exists());

            // An existing wrapper is never adopted, and never removed.
            let existing = tmp.path().join("stroem-inputs-existing");
            std::fs::create_dir(&existing).unwrap();
            std::fs::write(existing.join("keep"), b"k").unwrap();
            step.inputs_dir = Some(existing.join("in").to_string_lossy().into_owned());
            assert!(place(step.clone()).await.is_err());
            assert!(existing.join("keep").exists());
            assert!(!existing.join("in").exists());
        }

        /// The claim's ID and name are joined into a path: a bad file ID or a
        /// name that is not its own safe name is refused before any directory
        /// for it or any download, and the partial tree is removed.
        #[tokio::test]
        async fn place_input_files_refuses_a_bad_id_or_unsafe_name_before_any_download() {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b"x".to_vec()))
                .expect(0)
                .mount(&mock_server)
                .await;
            let client = ServerClient::new(&mock_server.uri(), "t", Some(5), Some(30));
            let tmp = tempfile::tempdir().unwrap();

            let mut bad_ids = Vec::new();
            for id in ["../../escape", "file_XYZ", "", "file_0123"] {
                let mut f = input_file("a.txt", b"x");
                f.file_id = id.to_string();
                bad_ids.push(f);
            }
            let mut bad_names = Vec::new();
            for name in [
                "../../../escape.txt",
                "a/b.txt",
                ".env",
                "-x",
                "a b.txt",
                "",
            ] {
                let mut f = input_file("a.txt", b"x");
                f.safe_name = name.to_string();
                bad_names.push(f);
            }

            for (n, file) in bad_ids.iter().chain(&bad_names).enumerate() {
                let wrapper = tmp.path().join(format!("stroem-inputs-{n}"));
                let mut step = make_step(Uuid::new_v4(), "true");
                step.input_files = vec![file.clone()];
                step.inputs_dir = Some(wrapper.join("in").to_string_lossy().into_owned());
                let Err(err) = place_input_files(&client, &step, 1, Duration::from_millis(1)).await
                else {
                    panic!("an unsafe claim entry is refused: {file:?}");
                };
                let msg = format!("{err:#}");
                if n < bad_ids.len() {
                    assert_eq!(msg, "the claim lists an invalid input file id", "{file:?}");
                } else {
                    assert_eq!(
                        msg,
                        format!(
                            "input file {}: the claimed name is not a safe name",
                            file.file_id
                        ),
                        "{file:?}"
                    );
                }
                assert!(!wrapper.exists(), "the partial tree is removed: {file:?}");
            }
            assert!(!tmp.path().join("escape").exists());
            assert!(!tmp.path().join("escape.txt").exists());
            mock_server.verify().await;
        }

        /// One file listed twice (two fields holding one upload) is one
        /// entry and one path: downloaded once, the second entry skipped.
        #[tokio::test]
        async fn place_input_files_downloads_a_repeated_file_once() {
            let mock_server = MockServer::start().await;
            let job_id = Uuid::new_v4();
            let a = input_file("a.csv", b"first");
            Mock::given(method("GET"))
                .and(path(format!(
                    "/worker/jobs/{job_id}/input-files/{}",
                    a.file_id
                )))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b"first".to_vec()))
                .expect(1)
                .mount(&mock_server)
                .await;
            let client = ServerClient::new(&mock_server.uri(), "t", Some(5), Some(30));
            let tmp = tempfile::tempdir().unwrap();
            let wrapper = tmp.path().join("stroem-inputs-dup");
            let root = wrapper.join("in");
            let mut step = make_step(job_id, "true");
            step.input_files = vec![a.clone(), a.clone()];
            step.inputs_dir = Some(root.to_string_lossy().into_owned());

            let guard = place_input_files(&client, &step, 1, Duration::from_millis(1))
                .await
                .expect("a repeated file is placed once");
            assert_eq!(
                std::fs::read(root.join(&a.file_id).join(&a.safe_name)).unwrap(),
                b"first"
            );
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
            mock_server.verify().await;
            drop(guard);
            assert!(!wrapper.exists());
        }

        /// A failed input download fails the step with exit -1 BEFORE it is
        /// reported started, never names the file, and leaves no dir behind.
        #[tokio::test]
        async fn poller_input_download_failure_fails_step_before_start() {
            let mock_server = MockServer::start().await;
            mount_workspace(&mock_server).await;
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/start"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&mock_server)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/logs"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&mock_server)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/complete"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&mock_server)
                .await;

            let job_id = Uuid::new_v4();
            let ok = input_file("good.csv", b"fine");
            let missing = input_file("secret-plan.csv", b"gone");
            mount_input_file(
                &mock_server,
                job_id,
                &ok,
                ResponseTemplate::new(200).set_body_bytes(b"fine".to_vec()),
            )
            .await;
            mount_input_file(&mock_server, job_id, &missing, ResponseTemplate::new(404)).await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));
            let temp_dir = tempfile::tempdir().unwrap();
            let ws_cache = Arc::new(WorkspaceCache::new(
                temp_dir.path().join("ws").to_str().unwrap(),
                None,
            ));
            let wrapper = temp_dir.path().join("stroem-inputs-fail");
            let inputs_dir = wrapper.join("in");
            let mut step = make_step(job_id, "echo must-not-run");
            step.input_files = vec![ok, missing.clone()];
            step.inputs_dir = Some(inputs_dir.to_string_lossy().into_owned());

            execute_claimed_step(
                client,
                Arc::new(StepExecutor::new()),
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;

            assert!(!wrapper.exists(), "the partial inputs tree is removed");
            let completes = complete_bodies(&mock_server).await;
            assert_eq!(completes.len(), 1);
            assert_eq!(completes[0]["exit_code"], -1);
            let error = completes[0]["error"].as_str().unwrap();
            assert!(
                error.starts_with("Failed to download input files: "),
                "{error}"
            );
            assert!(error.contains(&missing.file_id), "names the id: {error}");
            assert!(!error.contains("secret-plan"), "never the name: {error}");
            assert!(!pushed_lines(&mock_server)
                .await
                .iter()
                .any(|l| l.contains("must-not-run")));
            // wiremock verifies start was never called (expect(0)).
        }

        #[tokio::test]
        async fn poller_missing_inputs_dir_fails_step_before_start() {
            let mock_server = MockServer::start().await;
            mount_workspace(&mock_server).await;
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/start"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&mock_server)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/logs"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&mock_server)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/steps/.+/complete"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&mock_server)
                .await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));
            let temp_dir = tempfile::tempdir().unwrap();
            let ws_cache = Arc::new(WorkspaceCache::new(temp_dir.path().to_str().unwrap(), None));
            let mut step = make_step(Uuid::new_v4(), "echo must-not-run");
            step.input_files = vec![input_file("a.txt", b"a")];
            step.inputs_dir = None;

            execute_claimed_step(
                client,
                Arc::new(StepExecutor::new()),
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;

            let completes = complete_bodies(&mock_server).await;
            assert_eq!(completes[0]["exit_code"], -1);
            assert!(completes[0]["error"]
                .as_str()
                .unwrap()
                .starts_with("Failed to download input files: "));
        }

        /// A local step reads its file at `{inputs_dir}/{file_id}/{safe_name}`;
        /// the dir is gone once the step has finished.
        #[tokio::test]
        async fn poller_places_input_files_for_a_local_step() {
            let mock_server = MockServer::start().await;
            mount_workspace(&mock_server).await;
            mount_common_mocks(&mock_server).await;

            let job_id = Uuid::new_v4();
            let body = b"input-file-content-42";
            let file = input_file("data.txt", body);
            mount_input_file(
                &mock_server,
                job_id,
                &file,
                ResponseTemplate::new(200).set_body_bytes(body.to_vec()),
            )
            .await;

            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));
            let temp_dir = tempfile::tempdir().unwrap();
            let ws_cache = Arc::new(WorkspaceCache::new(
                temp_dir.path().join("ws").to_str().unwrap(),
                None,
            ));
            let wrapper = temp_dir.path().join("stroem-inputs-ok");
            let inputs_dir = wrapper.join("in");
            let placed = inputs_dir.join(&file.file_id).join(&file.safe_name);
            let mut step = make_step(job_id, &format!("cat '{}'", placed.display()));
            step.input_files = vec![file];
            step.inputs_dir = Some(inputs_dir.to_string_lossy().into_owned());

            execute_claimed_step(
                client,
                Arc::new(StepExecutor::new()),
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;

            let completes = complete_bodies(&mock_server).await;
            assert_eq!(completes.len(), 1);
            assert_eq!(completes[0]["exit_code"], 0, "{:?}", completes[0]);
            assert!(pushed_lines(&mock_server)
                .await
                .iter()
                .any(|l| l.contains("input-file-content-42")));
            assert!(
                !wrapper.exists(),
                "the private wrapper is removed after the step"
            );
        }

        // --- STATE: / GLOBAL_STATE: lines across log-pusher flushes ---

        async fn mount_state_uploads(mock_server: &MockServer) {
            for prefix in ["state", "global-state"] {
                Mock::given(method("POST"))
                    .and(path_regex(format!(r"^/worker/{prefix}/.+")))
                    .respond_with(ResponseTemplate::new(200))
                    .mount(mock_server)
                    .await;
            }
        }

        /// The parsed `state.json` of the one upload under `/worker/{kind}/`,
        /// or `None` when the worker uploaded nothing there.
        async fn uploaded_state_json(
            mock_server: &MockServer,
            kind: &str,
        ) -> Option<serde_json::Value> {
            let prefix = format!("/worker/{kind}/");
            let uploads: Vec<_> = mock_server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|r| r.method.as_str() == "POST" && r.url.path().starts_with(&prefix))
                .collect();
            assert!(uploads.len() <= 1, "one {kind} upload at most");
            let upload = uploads.into_iter().next()?;
            assert_eq!(
                upload.url.query(),
                Some("has_json=true"),
                "{kind} upload flags its state.json"
            );
            let dir = tempfile::tempdir().unwrap();
            extract_state_tarball(&upload.body, dir.path()).unwrap();
            let bytes = std::fs::read(dir.path().join("state.json")).unwrap();
            Some(serde_json::from_slice(&bytes).unwrap())
        }

        /// The index of the `/logs` push that carried `line`.
        async fn log_batch_of(mock_server: &MockServer, line: &str) -> usize {
            let pushes: Vec<_> = mock_server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/logs"))
                .collect();
            pushes
                .iter()
                .position(|r| {
                    let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                    body["lines"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|l| l["line"] == line)
                })
                .unwrap_or_else(|| panic!("no log push carried {line:?}"))
        }

        /// Printed after the early lines; the late lines wait until a log
        /// push has carried it.
        const EARLY_LINES_SENT: &str = "early-lines-sent";

        /// Answers a log push with 200, and creates `gate` once a push
        /// carries [`EARLY_LINES_SENT`].
        struct OpenGateOnPush {
            gate: std::path::PathBuf,
        }

        impl wiremock::Respond for OpenGateOnPush {
            fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).unwrap_or_default();
                let carries_marker = body["lines"]
                    .as_array()
                    .is_some_and(|lines| lines.iter().any(|l| l["line"] == EARLY_LINES_SENT));
                if carries_marker {
                    std::fs::write(&self.gate, b"").unwrap();
                }
                ResponseTemplate::new(200)
            }
        }

        /// Run a step that prints `early`, waits until the worker has pushed
        /// those lines to the server (a log flush in between, no sleep), then
        /// prints `late` and exits 0.
        async fn run_state_step(mock_server: &MockServer, early: &str, late: &str) {
            let gate_dir = tempfile::tempdir().unwrap();
            let gate = gate_dir.path().join("flushed");
            // Higher priority than the catch-all log mock of `mount_common_mocks`.
            Mock::given(method("POST"))
                .and(path_regex(r"/worker/jobs/.+/logs"))
                .respond_with(OpenGateOnPush { gate: gate.clone() })
                .with_priority(1)
                .mount(mock_server)
                .await;
            mount_workspace(mock_server).await;
            mount_common_mocks(mock_server).await;
            mount_state_uploads(mock_server).await;
            // At most 10 s; without a flush the precondition asserts fail.
            let script = format!(
                "{early}echo '{EARLY_LINES_SENT}'\n\
                 i=0; while [ ! -e \"$GATE\" ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done\n\
                 {late}"
            );
            let mut step = make_step(Uuid::new_v4(), &script);
            step.action_spec = Some(stroem_common::secret::Secret::new(serde_json::json!({
                "script": script,
                "env": {"GATE": gate.to_string_lossy()},
            })));
            let client = Arc::new(ServerClient::new(
                &mock_server.uri(),
                "test-token",
                Some(5),
                Some(30),
            ));
            let temp_dir = tempfile::tempdir().unwrap();
            let ws_cache = Arc::new(WorkspaceCache::new(temp_dir.path().to_str().unwrap(), None));
            execute_claimed_step(
                client,
                Arc::new(StepExecutor::new()),
                ws_cache,
                step,
                Uuid::new_v4(),
                #[cfg(feature = "agent")]
                None,
            )
            .await;
            let completes = complete_bodies(mock_server).await;
            assert_eq!(completes.len(), 1);
            assert_eq!(completes[0]["exit_code"], 0, "{:?}", completes[0]);
        }

        /// Regression: the log pusher drains the shared buffer every second, so
        /// a state line printed before the last flush used to be gone when the
        /// worker scanned the buffer after the step.
        #[tokio::test]
        async fn state_lines_printed_before_a_log_flush_are_kept() {
            let mock_server = MockServer::start().await;
            run_state_step(
                &mock_server,
                "echo 'STATE: {\"early\": 1}'\n\
                 echo 'GLOBAL_STATE: {\"g_early\": 1}'\n",
                "echo 'state-step-done'\n",
            )
            .await;

            // Precondition: a flush happened between the state lines and the end.
            assert!(
                log_batch_of(&mock_server, r#"STATE: {"early": 1}"#).await
                    < log_batch_of(&mock_server, "state-step-done").await,
                "the state line and the last line went out in different pushes"
            );
            assert_eq!(
                uploaded_state_json(&mock_server, "state").await,
                Some(serde_json::json!({"early": 1})),
                "task state keeps the early STATE: line"
            );
            assert_eq!(
                uploaded_state_json(&mock_server, "global-state").await,
                Some(serde_json::json!({"g_early": 1})),
                "global state keeps the early GLOBAL_STATE: line"
            );
        }

        /// Early and late lines merge in arrival order (last writer wins on a
        /// shared key), stderr lines are not state, and every line still goes
        /// to the job log.
        #[tokio::test]
        async fn state_lines_merge_in_order_across_log_flushes() {
            let mock_server = MockServer::start().await;
            run_state_step(
                &mock_server,
                "echo 'STATE: {\"shared\": \"early\", \"a\": 1}'\n\
                 echo 'GLOBAL_STATE: {\"g_shared\": \"early\", \"ga\": 1}'\n\
                 echo 'STATE: {\"from_stderr\": 1}' >&2\n\
                 echo 'GLOBAL_STATE: {\"g_from_stderr\": 1}' >&2\n",
                "echo 'STATE: {\"shared\": \"late\", \"b\": 2}'\n\
                 echo 'GLOBAL_STATE: {\"g_shared\": \"late\", \"gb\": 2}'\n",
            )
            .await;

            assert!(
                log_batch_of(&mock_server, r#"STATE: {"shared": "early", "a": 1}"#).await
                    < log_batch_of(&mock_server, r#"STATE: {"shared": "late", "b": 2}"#).await,
                "the early and the late state lines went out in different pushes"
            );
            assert_eq!(
                uploaded_state_json(&mock_server, "state").await,
                Some(serde_json::json!({"shared": "late", "a": 1, "b": 2}))
            );
            assert_eq!(
                uploaded_state_json(&mock_server, "global-state").await,
                Some(serde_json::json!({"g_shared": "late", "ga": 1, "gb": 2}))
            );
            let lines = pushed_lines(&mock_server).await;
            for line in [
                r#"STATE: {"shared": "early", "a": 1}"#,
                r#"GLOBAL_STATE: {"g_shared": "early", "ga": 1}"#,
                r#"STATE: {"from_stderr": 1}"#,
                r#"STATE: {"shared": "late", "b": 2}"#,
                r#"GLOBAL_STATE: {"g_shared": "late", "gb": 2}"#,
            ] {
                assert!(
                    lines.iter().any(|l| l == line),
                    "{line:?} is in the job log"
                );
            }
        }
    }
}
