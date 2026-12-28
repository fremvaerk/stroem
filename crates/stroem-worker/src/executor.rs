use anyhow::{Context, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use stroem_common::models::job::ActionType;
use stroem_runner::traits::RunInputs;
use stroem_runner::{
    LogCallback, LogLine, RunConfig, RunResult, Runner, RunnerMode, ShellRunner, StepClaim,
};
use tokio_util::sync::CancellationToken;

use crate::client::{ClaimedStep, ServerClient};
use crate::state_lines::SharedStateLines;

/// Returns true if this step's action type runs user code that may write to
/// `/artifacts`. False for `agent`, `approval`, and `task` — those don't shell
/// out to user-provided scripts and therefore have no artifacts to collect.
pub(crate) fn step_supports_artifacts(step: &ClaimedStep) -> bool {
    !matches!(step.action_type.as_str(), "agent" | "approval" | "task")
}

/// The runner that executes a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunnerKind {
    Shell,
    Docker,
    Kube,
}

/// The one `(action_type, runner)` dispatch rule; `None` for a step no
/// runner executes (e.g. `agent`) or an unknown combination.
pub(crate) fn runner_kind(step: &ClaimedStep) -> Option<RunnerKind> {
    let runner_field = step.runner.as_deref().unwrap_or("local");
    match (step.action_type.as_str(), runner_field) {
        ("script", "local") => Some(RunnerKind::Shell),
        ("script", "docker") | ("docker", _) => Some(RunnerKind::Docker),
        ("script", "pod") | ("pod", _) => Some(RunnerKind::Kube),
        _ => None,
    }
}

/// Executes workflow steps using the appropriate runner
pub struct StepExecutor {
    shell_runner: ShellRunner,
    #[cfg(feature = "docker")]
    docker_runner: Option<stroem_runner::DockerRunner>,
    #[cfg(feature = "kubernetes")]
    kube_runner: Option<stroem_runner::KubeRunner>,
    /// Default runner image for script-in-container execution
    runner_image: Option<String>,
}

impl Default for StepExecutor {
    fn default() -> Self {
        Self {
            shell_runner: ShellRunner::new(),
            #[cfg(feature = "docker")]
            docker_runner: None,
            #[cfg(feature = "kubernetes")]
            kube_runner: None,
            runner_image: None,
        }
    }
}

impl StepExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the default runner image for script-in-container execution
    pub fn with_runner_image(mut self, image: String) -> Self {
        self.runner_image = Some(image);
        self
    }

    /// Set the Docker runner (requires `docker` feature)
    #[cfg(feature = "docker")]
    pub fn with_docker_runner(mut self, runner: stroem_runner::DockerRunner) -> Self {
        self.docker_runner = Some(runner);
        self
    }

    /// Set the Kubernetes runner (requires `kubernetes` feature)
    #[cfg(feature = "kubernetes")]
    pub fn with_kube_runner(mut self, runner: stroem_runner::KubeRunner) -> Self {
        self.kube_runner = Some(runner);
        self
    }

    /// Select the appropriate runner for a step based on (action_type, runner) dispatch
    fn select_runner(&self, step: &ClaimedStep) -> Result<&dyn Runner> {
        match runner_kind(step) {
            Some(RunnerKind::Shell) => Ok(&self.shell_runner),
            Some(RunnerKind::Docker) => {
                #[cfg(feature = "docker")]
                {
                    self.docker_runner
                        .as_ref()
                        .map(|r| r as &dyn Runner)
                        .context("Docker runner not configured. Enable the 'docker' feature and configure docker settings in worker config.")
                }
                #[cfg(not(feature = "docker"))]
                {
                    anyhow::bail!("Docker runner not available. Build the worker with the 'docker' feature enabled.")
                }
            }
            Some(RunnerKind::Kube) => {
                #[cfg(feature = "kubernetes")]
                {
                    self.kube_runner
                        .as_ref()
                        .map(|r| r as &dyn Runner)
                        .context("Kubernetes runner not configured. Enable the 'kubernetes' feature and configure kubernetes settings in worker config.")
                }
                #[cfg(not(feature = "kubernetes"))]
                {
                    anyhow::bail!("Kubernetes runner not available. Build the worker with the 'kubernetes' feature enabled.")
                }
            }
            None => anyhow::bail!(
                "Unknown action type / runner combination: {}/{}",
                step.action_type,
                step.runner.as_deref().unwrap_or("local")
            ),
        }
    }

    /// Execute a claimed step and return the result.
    /// `workspace_dir` is the path to the extracted workspace for this step's workspace.
    /// `state_dir` is the path to the previous state snapshot directory (mounted read-only at /state).
    /// `state_out_dir` is the path to the new state output directory (mounted read-write at /state-out).
    /// `global_state_dir` is the path to the global workspace state directory (mounted read-only at /global-state).
    /// `global_state_out_dir` is the path to the global state output directory (mounted read-write at /global-state-out).
    /// `artifacts_out_dir` is the path to the artifact output directory (mounted read-write at /artifacts).
    /// When `None` (e.g. agent/approval/task steps), no `ARTIFACTS_DIR` env var is exported and no
    /// artifact mount is configured. The caller owns the tempdir's lifetime so it survives the
    /// post-execution scan/upload phase.
    /// `state_lines` receives every log line when it arrives, so the caller gets the step's
    /// `STATE:` / `GLOBAL_STATE:` stdout lines even after the log pusher drained `log_buffer`.
    #[allow(clippy::too_many_arguments)]
    // `skip_all`: the full `ClaimedStep` must never be a span field — its spec/input
    // carry rendered secrets (they are `Secret`-wrapped, but keep logs lean too).
    #[tracing::instrument(
        skip_all,
        fields(job_id = %step.job_id, step_name = %step.step_name, action = %step.action_name)
    )]
    pub async fn execute_step(
        &self,
        step: &ClaimedStep,
        workspace_dir: &str,
        state_dir: Option<&str>,
        state_out_dir: Option<&str>,
        global_state_dir: Option<&str>,
        global_state_out_dir: Option<&str>,
        artifacts_out_dir: Option<&str>,
        log_buffer: Arc<Mutex<Vec<serde_json::Value>>>,
        state_lines: SharedStateLines,
        cancel_token: CancellationToken,
        client: &ServerClient,
    ) -> Result<RunResult> {
        tracing::info!(
            "Executing step '{}' for job {}",
            step.step_name,
            step.job_id
        );

        // Build RunConfig from the action spec
        let mut config = self
            .build_run_config(step, workspace_dir)
            .context("Failed to build run config")?;

        // Populate state paths in the config for runners that support them
        config.state_dir = state_dir.map(|s| s.to_string());
        config.state_out_dir = state_out_dir.map(|s| s.to_string());
        config.global_state_dir = global_state_dir.map(|s| s.to_string());
        config.global_state_out_dir = global_state_out_dir.map(|s| s.to_string());

        // Only set state env vars for WithWorkspace mode — NoWorkspace (container actions)
        // don't have the state directories bind-mounted.
        if config.runner_mode == stroem_runner::RunnerMode::WithWorkspace {
            if let Some(ref sd) = config.state_dir {
                config.env.insert("STATE_DIR".to_string(), sd.clone());
            }
            if let Some(ref sod) = config.state_out_dir {
                config.env.insert("STATE_OUT_DIR".to_string(), sod.clone());
            }
            if let Some(ref gsd) = config.global_state_dir {
                config
                    .env
                    .insert("GLOBAL_STATE_DIR".to_string(), gsd.clone());
            }
            if let Some(ref gsod) = config.global_state_out_dir {
                config
                    .env
                    .insert("GLOBAL_STATE_OUT_DIR".to_string(), gsod.clone());
            }
        }

        // Set up /artifacts output directory for runners that support it.
        // Shell runner writes directly to the host path; docker bind-mounts host
        // path → /artifacts. Kube modes don't mount (deferred); agent/approval/task
        // actions don't run user code so no artifacts.
        if step_supports_artifacts(step) {
            if let Some(path) = artifacts_out_dir {
                let path = path.to_string();
                config.artifacts_out_dir = Some(path.clone());

                let runner_field = step.runner.as_deref().unwrap_or("local");
                let env_value = match (step.action_type.as_str(), runner_field) {
                    ("script", "local") => path,
                    ("script", "docker") | ("docker", _) => "/artifacts".to_string(),
                    // Kube modes: do not set env var. Author can detect unset.
                    _ => String::new(),
                };
                if !env_value.is_empty() {
                    config.env.insert("ARTIFACTS_DIR".into(), env_value);
                }
            }
        }

        // Resolve ref+ secret references in env vars via vals CLI
        crate::secrets::resolve_secrets(&mut config.env)
            .await
            .context("Failed to resolve secrets in env vars")?;

        // Set up event source OUTPUT interception when configured
        let (emit_tx_opt, emit_handle_opt) = 'emit_setup: {
            let es = match step.event_source_config.as_ref() {
                Some(es) => es.expose_secret(),
                None => break 'emit_setup (None, None),
            };

            // Merge env overrides from event_source_config into the step's env
            if let Some(env_overrides) = es.get("env").and_then(|v| v.as_object()) {
                for (k, v) in env_overrides {
                    if let Some(val) = v.as_str() {
                        config.env.insert(k.clone(), val.to_string());
                    }
                }
            }

            let target_task = match es.get("target_task").and_then(|v| v.as_str()) {
                Some(t) => t.to_string(),
                None => {
                    tracing::warn!(
                        "event_source_config missing target_task, skipping OUTPUT interception"
                    );
                    break 'emit_setup (None, None);
                }
            };
            let es_workspace = step.workspace.clone();
            let source_id = match es.get("source_id").and_then(|v| v.as_str()) {
                Some(s) => s.to_string(),
                None => {
                    tracing::warn!(
                        "event_source_config missing source_id, skipping OUTPUT interception"
                    );
                    break 'emit_setup (None, None);
                }
            };
            let input_defaults: HashMap<String, serde_json::Value> = es
                .get("input_defaults")
                .and_then(|v| v.as_object())
                .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            let max_in_flight = es
                .get("max_in_flight")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);

            let (emit_tx, mut emit_rx) = tokio::sync::mpsc::channel::<serde_json::Value>(100);
            let in_flight_sem =
                max_in_flight.map(|n| std::sync::Arc::new(tokio::sync::Semaphore::new(n as usize)));
            let emit_client = client.clone();
            let handle = tokio::spawn(async move {
                while let Some(payload) = emit_rx.recv().await {
                    let _permit = match &in_flight_sem {
                        Some(sem) => sem.acquire().await.ok(),
                        None => None,
                    };
                    let mut merged = serde_json::Map::new();
                    for (k, v) in &input_defaults {
                        merged.insert(k.clone(), v.clone());
                    }
                    if let Some(obj) = payload.as_object() {
                        for (k, v) in obj {
                            merged.insert(k.clone(), v.clone());
                        }
                    } else {
                        tracing::warn!(
                            "event source OUTPUT payload is not a JSON object (expected {{...}}), ignoring payload"
                        );
                    }
                    if let Err(e) = emit_client
                        .emit_event_source(
                            &es_workspace,
                            &target_task,
                            serde_json::Value::Object(merged),
                            &source_id,
                        )
                        .await
                    {
                        tracing::error!("event source emit failed: {:#}", e);
                    }
                }
            });

            (Some(emit_tx), Some(handle))
        };

        // Create log callback that records state lines, pushes to log buffer and
        // intercepts OUTPUT lines for event source steps.
        let log_callback: LogCallback = Box::new(move |line: LogLine| {
            state_lines
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .observe(&line.stream, &line.line);
            // Recover a poisoned buffer, as the drain does: a recorded state
            // line must also reach the job log.
            log_buffer
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(serde_json::json!({
                    "stream": line.stream,
                    "line": line.line,
                    "timestamp": line.timestamp,
                }));
            if let Some(ref tx) = emit_tx_opt {
                if matches!(line.stream, stroem_runner::LogStream::Stdout) {
                    let trimmed = line.line.trim();
                    if let Some(json_str) = trimmed
                        .strip_prefix("OUTPUT: ")
                        .or_else(|| trimmed.strip_prefix("OUTPUT:"))
                    {
                        match serde_json::from_str::<serde_json::Value>(json_str) {
                            Ok(payload) => {
                                if let Err(e) = tx.try_send(payload) {
                                    tracing::warn!(
                                        "event source OUTPUT dropped (channel full): {}",
                                        e
                                    );
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "event source malformed OUTPUT JSON (skipped): {}: {}",
                                    e,
                                    json_str
                                );
                            }
                        }
                    }
                }
            }
        });

        // Select and execute via appropriate runner
        let runner = self
            .select_runner(step)
            .context("Failed to select runner")?;
        let result = runner
            .execute(config, Some(log_callback), cancel_token)
            .await
            .context("Failed to execute step")?;

        // Flush remaining emit events before returning
        if let Some(handle) = emit_handle_opt {
            // Dropping emit_tx_opt signals the channel is closed; the callback closure
            // already moved it, so the sender is dropped when the closure is dropped
            // (which happens when the runner returns and log_callback is freed).
            // We just await the handle to ensure all queued events are sent.
            let _ = handle.await;
        }

        tracing::info!(
            "Step '{}' completed with exit code {}",
            step.step_name,
            result.exit_code
        );

        Ok(result)
    }

    /// Build a RunConfig from a ClaimedStep
    fn build_run_config(&self, step: &ClaimedStep, workspace_dir: &str) -> Result<RunConfig> {
        let action_spec = step
            .action_spec
            .as_ref()
            .map(|s| s.expose_secret())
            .context("Missing action_spec in claimed step")?;

        let runner_field = step.runner.as_deref().unwrap_or("local");
        let is_type2 = step.action_type == ActionType::Script.as_ref(); // script action: runs with workspace
        let runner_mode = if is_type2 {
            RunnerMode::WithWorkspace
        } else {
            RunnerMode::NoWorkspace
        };

        // Extract inline code: script actions use "script" key, container actions (docker/pod) use "cmd"
        let cmd = if is_type2 {
            action_spec.get("script")
        } else {
            action_spec.get("cmd")
        }
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

        // Extract file path: "source" key (renamed from old "script" key)
        // For container-based runners (docker/pod), the workspace is mounted at /workspace
        // inside the container, not at the worker's local workspace_dir.
        let source_base = if is_type2 && (runner_field == "docker" || runner_field == "pod") {
            "/workspace"
        } else {
            workspace_dir
        };
        let script = action_spec.get("source").and_then(|v| v.as_str()).map(|s| {
            let p = std::path::Path::new(s);
            if p.is_relative() {
                // For library actions (name contains '.'), resolve scripts against
                // _libraries/{lib_name}/ instead of the workspace root.
                // Library names cannot contain dots, so split_once('.') cleanly
                // separates "lib_name.action_name".
                let base = if let Some((lib_name, _action)) = step.action_name.split_once('.') {
                    std::path::Path::new(source_base)
                        .join("_libraries")
                        .join(lib_name)
                } else {
                    std::path::Path::new(source_base).to_path_buf()
                };
                base.join(s).to_string_lossy().to_string()
            } else {
                s.to_string()
            }
        });

        // Extract entrypoint and command from action_spec
        let entrypoint = action_spec.get("entrypoint").and_then(|v| {
            v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(|s| s.to_string()))
                    .collect()
            })
        });

        let command = action_spec.get("command").and_then(|v| {
            v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(|s| s.to_string()))
                    .collect()
            })
        });

        // Script actions require inline code or source file; container actions (docker/pod) allow empty (image defaults)
        if is_type2 && cmd.is_none() && script.is_none() {
            if action_spec.get("cmd").is_some() {
                anyhow::bail!(
                    "Action spec has 'cmd' but type is 'script' — 'cmd' is no longer valid for script actions, use 'script' or 'source' instead"
                );
            }
            anyhow::bail!("Action spec must contain 'script' or 'source'");
        }

        // Determine image: script actions use runner_image, container actions use action image
        let image = if is_type2 && runner_field != "local" {
            self.runner_image
                .clone()
                .or_else(|| step.action_image.clone())
        } else {
            step.action_image.clone()
        };

        // Extract env from action_spec
        let mut env = HashMap::new();
        if let Some(env_obj) = action_spec.get("env") {
            if let Some(env_map) = env_obj.as_object() {
                for (key, value) in env_map {
                    if let Some(val_str) = value.as_str() {
                        env.insert(key.clone(), val_str.to_string());
                    }
                }
            }
        }

        // Inject Strøm metadata env vars (used by KubeRunner for pod naming/workspace)
        env.insert("STROEM_JOB_ID".to_string(), step.job_id.to_string());
        env.insert("STROEM_TASK_NAME".to_string(), step.task_name.clone());
        env.insert("STROEM_STEP_NAME".to_string(), step.step_name.clone());
        env.insert("STROEM_WORKSPACE".to_string(), step.workspace.clone());

        // Extract pod manifest overrides (raw JSON for deep-merge into pod spec)
        let pod_manifest_overrides = action_spec.get("manifest").cloned();

        // Extract script language fields from action_spec
        let language = action_spec
            .get("language")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let dependencies = action_spec
            .get("dependencies")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let interpreter = action_spec
            .get("interpreter")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let args = action_spec
            .get("args")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        // File inputs (spec § 6.2–6.4): only Docker bind-mounts the worker's
        // dir at `/inputs`; a pod's init container fetches its own copy; a
        // local step reads the absolute paths the server already rendered.
        let inputs = (!step.input_files.is_empty()).then(|| RunInputs {
            job_id: step.job_id.to_string(),
            host_dir: match runner_kind(step) {
                Some(RunnerKind::Docker) => step.inputs_dir.clone(),
                _ => None,
            },
            files: step.input_files.clone(),
        });

        Ok(RunConfig {
            cmd,
            script,
            env,
            workdir: workspace_dir.to_string(),
            action_type: step.action_type.clone(),
            image,
            runner_mode,
            runner_image: self.runner_image.clone(),
            entrypoint,
            command,
            pod_manifest_overrides,
            language,
            dependencies,
            interpreter,
            args,
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: step.revision.clone(),
            claim: Some(StepClaim {
                job_id: step.job_id.to_string(),
                step_name: step.step_name.clone(),
                attempt: step.retry_attempt.and_then(|n| u32::try_from(n).ok()),
            }),
            inputs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn test_step(action_spec: Option<serde_json::Value>) -> ClaimedStep {
        use stroem_common::secret::Secret;
        ClaimedStep {
            job_id: Uuid::new_v4(),
            workspace: "default".to_string(),
            task_name: "test-task".to_string(),
            step_name: "test-step".to_string(),
            action_name: "test-action".to_string(),
            action_type: "script".to_string(),
            action_image: None,
            action_spec: action_spec.map(Secret::new),
            input: None,
            runner: None,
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

    /// Only a Docker step bind-mounts the worker's inputs dir; a pod gets the
    /// file list for its init container, a local step already has absolute
    /// paths rendered by the server (spec § 6.2–6.4).
    #[test]
    fn run_config_carries_host_dir_for_docker_only() {
        use stroem_common::file_field::ClaimedInputFile;

        let executor = StepExecutor::new();
        let files = vec![ClaimedInputFile {
            file_id: "file_0123456789abcdef0123456789abcdef".to_string(),
            safe_name: "data.csv".to_string(),
            size_bytes: 4,
            sha256: "ab".repeat(32),
        }];
        let dir = "/tmp/stroem-inputs-0123";
        let step_with = |action_type: &str, runner: Option<&str>| {
            let spec = if action_type == "script" {
                serde_json::json!({"script": "cat /inputs/x"})
            } else {
                serde_json::json!({"cmd": "cat /inputs/x"})
            };
            let mut step = test_step(Some(spec));
            step.action_type = action_type.to_string();
            step.action_image = Some("alpine:3".to_string());
            step.runner = runner.map(str::to_string);
            step.input_files = files.clone();
            step.inputs_dir = Some(dir.to_string());
            step
        };

        for (action_type, runner, host_dir) in [
            ("script", Some("local"), None),
            ("script", None, None),
            ("script", Some("docker"), Some(dir)),
            ("docker", None, Some(dir)),
            ("script", Some("pod"), None),
            ("pod", None, None),
        ] {
            let step = step_with(action_type, runner);
            let config = executor.build_run_config(&step, "/ws").unwrap();
            assert_eq!(
                config.inputs,
                Some(RunInputs {
                    job_id: step.job_id.to_string(),
                    host_dir: host_dir.map(str::to_string),
                    files: files.clone(),
                }),
                "{action_type}/{runner:?}"
            );
        }

        let mut no_files = step_with("script", Some("docker"));
        no_files.input_files.clear();
        let config = executor.build_run_config(&no_files, "/ws").unwrap();
        assert!(config.inputs.is_none(), "no files, no inputs");
    }

    #[test]
    fn test_build_run_config_with_script() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "script": "echo hello",
            "env": {
                "FOO": "bar",
                "BAZ": "qux"
            }
        })));

        let config = executor.build_run_config(&step, "/tmp/test").unwrap();
        assert_eq!(config.cmd, Some("echo hello".to_string()));
        assert_eq!(config.script, None);
        assert_eq!(config.env.get("FOO"), Some(&"bar".to_string()));
        assert_eq!(config.env.get("BAZ"), Some(&"qux".to_string()));
        assert_eq!(config.workdir, "/tmp/test");
    }

    #[test]
    fn test_build_run_config_with_source() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "source": "/path/to/script.sh"
        })));

        let config = executor.build_run_config(&step, "/tmp/test").unwrap();
        assert_eq!(config.cmd, None);
        // Absolute paths are kept as-is
        assert_eq!(config.script, Some("/path/to/script.sh".to_string()));
        assert_eq!(config.workdir, "/tmp/test");
    }

    #[test]
    fn test_build_run_config_with_relative_source() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "source": "actions/deploy.sh"
        })));

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.cmd, None);
        // Relative paths are resolved against workspace_dir
        assert_eq!(
            config.script,
            Some("/workspace/actions/deploy.sh".to_string())
        );
    }

    #[test]
    fn test_build_run_config_with_script_inline() {
        let executor = StepExecutor::new();

        // "script" key now means inline code, maps to RunConfig.cmd
        let step = test_step(Some(serde_json::json!({
            "script": "echo hello world"
        })));

        let config = executor.build_run_config(&step, "/tmp/test").unwrap();
        assert_eq!(config.cmd, Some("echo hello world".to_string()));
        assert_eq!(config.script, None);
    }

    #[test]
    fn test_build_run_config_without_cmd_or_script() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "env": {
                "FOO": "bar"
            }
        })));

        let result = executor.build_run_config(&step, "/tmp/test");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("must contain 'script' or 'source'"));
    }

    #[test]
    fn test_build_run_config_missing_action_spec() {
        let executor = StepExecutor::new();

        let step = test_step(None);

        let result = executor.build_run_config(&step, "/tmp/test");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Missing action_spec"));
    }

    #[test]
    fn test_build_run_config_both_inline_and_source() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "script": "echo hello",
            "source": "run.sh"
        })));

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        // Both should be present — the runner decides which to use
        assert_eq!(config.cmd, Some("echo hello".to_string()));
        assert_eq!(config.script, Some("/workspace/run.sh".to_string()));
    }

    #[test]
    fn test_build_run_config_carries_claimed_revision() {
        // The pod runner fetches the workspace itself; without the claim's
        // revision it got the server's live files (prod 2026-10-12).
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({ "script": "echo test" })));
        step.runner = Some("pod".to_string());
        step.revision = Some("aa285b06dd0276a9d4449d22c868ba7eaf63cc61".to_string());

        let config = executor.build_run_config(&step, "/tmp/test").unwrap();

        assert_eq!(
            config.workspace_revision.as_deref(),
            Some("aa285b06dd0276a9d4449d22c868ba7eaf63cc61")
        );
    }

    #[test]
    fn test_build_run_config_without_claimed_revision() {
        let executor = StepExecutor::new();
        let step = test_step(Some(serde_json::json!({ "script": "echo test" })));

        let config = executor.build_run_config(&step, "/tmp/test").unwrap();

        assert_eq!(config.workspace_revision, None);
    }

    #[test]
    fn test_build_run_config_no_env_field() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "script": "echo test"
        })));

        let config = executor.build_run_config(&step, "/tmp/test").unwrap();
        // Only the 4 STROEM_* metadata env vars should be present
        assert_eq!(config.env.len(), 4);
        let claim = config.claim.as_ref().unwrap();
        assert_eq!(claim.job_id, step.job_id.to_string());
        assert_eq!(claim.step_name, step.step_name);
        assert_eq!(claim.attempt, None, "an older server sends no attempt");
        assert!(config.env.contains_key("STROEM_JOB_ID"));
        assert!(config.env.contains_key("STROEM_TASK_NAME"));
        assert!(config.env.contains_key("STROEM_STEP_NAME"));
        assert!(config.env.contains_key("STROEM_WORKSPACE"));
    }

    #[test]
    fn test_build_run_config_empty_env() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "script": "echo test",
            "env": {}
        })));

        let config = executor.build_run_config(&step, "/tmp/test").unwrap();
        // Only the 4 STROEM_* metadata env vars
        assert_eq!(config.env.len(), 4);
    }

    #[test]
    fn test_build_run_config_env_skips_non_string_values() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "script": "echo test",
            "env": {
                "STR_VAL": "hello",
                "NUM_VAL": 42,
                "BOOL_VAL": true,
                "NULL_VAL": null,
                "ANOTHER_STR": "world"
            }
        })));

        let config = executor.build_run_config(&step, "/tmp/test").unwrap();
        // 2 string values + 4 STROEM_* metadata env vars
        assert_eq!(config.env.len(), 6);
        assert_eq!(config.env.get("STR_VAL"), Some(&"hello".to_string()));
        assert_eq!(config.env.get("ANOTHER_STR"), Some(&"world".to_string()));
    }

    #[test]
    fn test_build_run_config_empty_action_spec_object() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({})));

        let result = executor.build_run_config(&step, "/tmp/test");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("must contain 'script' or 'source'"));
    }

    #[test]
    fn test_build_run_config_workdir_set_correctly() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "script": "ls"
        })));

        // Different workspace dirs
        for dir in &["/workspace/default", "/tmp/stroem/ws1", "/var/data"] {
            let config = executor.build_run_config(&step, dir).unwrap();
            assert_eq!(config.workdir, *dir);
        }
    }

    #[test]
    fn test_build_run_config_relative_source_nested() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "source": "actions/deploy/run.sh"
        })));

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(
            config.script,
            Some("/workspace/actions/deploy/run.sh".to_string())
        );
    }

    #[test]
    fn test_build_run_config_source_resolved_to_container_path_for_pod_runner() {
        let executor = StepExecutor::new();

        let mut step = test_step(Some(serde_json::json!({
            "source": "ml_traffic/main.py"
        })));
        step.runner = Some("pod".to_string());

        // Worker's local workspace dir is irrelevant — source should resolve to /workspace
        let config = executor
            .build_run_config(&step, "/var/stroem/workspace-cache/jobs/abc123")
            .unwrap();
        assert_eq!(
            config.script,
            Some("/workspace/ml_traffic/main.py".to_string())
        );
    }

    #[test]
    fn test_build_run_config_source_resolved_to_container_path_for_docker_runner() {
        let executor = StepExecutor::new();

        let mut step = test_step(Some(serde_json::json!({
            "source": "actions/deploy.sh"
        })));
        step.runner = Some("docker".to_string());

        let config = executor
            .build_run_config(&step, "/var/stroem/workspace-cache/jobs/abc123")
            .unwrap();
        assert_eq!(
            config.script,
            Some("/workspace/actions/deploy.sh".to_string())
        );
    }

    #[test]
    fn test_build_run_config_source_uses_local_path_for_local_runner() {
        let executor = StepExecutor::new();

        let step = test_step(Some(serde_json::json!({
            "source": "actions/deploy.sh"
        })));
        // runner defaults to "local"

        let config = executor
            .build_run_config(&step, "/var/stroem/workspace-cache/jobs/abc123")
            .unwrap();
        assert_eq!(
            config.script,
            Some("/var/stroem/workspace-cache/jobs/abc123/actions/deploy.sh".to_string())
        );
    }

    #[tokio::test]
    async fn test_execute_step_simple_echo() {
        let executor = StepExecutor::new();
        let log_buffer = Arc::new(Mutex::new(Vec::new()));
        let client = ServerClient::new("http://localhost:8080", "token", None, None);

        let step = test_step(Some(serde_json::json!({
            "script": "echo hello-from-test"
        })));

        let result = executor
            .execute_step(
                &step,
                "/tmp",
                None,
                None,
                None,
                None,
                None,
                log_buffer.clone(),
                Default::default(),
                CancellationToken::new(),
                &client,
            )
            .await
            .unwrap();

        assert_eq!(result.exit_code, 0);

        // Verify log buffer captured output
        let logs = log_buffer.lock().unwrap();
        let has_output = logs.iter().any(|l: &serde_json::Value| {
            l.get("line")
                .and_then(|v| v.as_str())
                .map(|s| s.contains("hello-from-test"))
                .unwrap_or(false)
        });
        assert!(has_output, "Log buffer should contain the echo output");
    }

    /// A poisoned log buffer still takes the step's lines, so a recorded
    /// `STATE:` line never persists without its job-log entry.
    #[tokio::test]
    async fn test_execute_step_poisoned_log_buffer_keeps_lines() {
        let executor = StepExecutor::new();
        let log_buffer: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let poison = log_buffer.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison.lock().unwrap();
            panic!("poison the log buffer");
        })
        .join();
        assert!(log_buffer.is_poisoned());
        let state_lines: crate::state_lines::SharedStateLines = Default::default();
        let client = ServerClient::new("http://localhost:8080", "token", None, None);
        let step = test_step(Some(serde_json::json!({
            "script": "echo 'STATE: {\"k\": 1}'"
        })));

        let result = executor
            .execute_step(
                &step,
                "/tmp",
                None,
                None,
                None,
                None,
                None,
                log_buffer.clone(),
                state_lines.clone(),
                CancellationToken::new(),
                &client,
            )
            .await
            .unwrap();

        assert_eq!(result.exit_code, 0);
        let logs = log_buffer.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            logs.iter().any(|l| l["line"] == r#"STATE: {"k": 1}"#),
            "the state line is in the job log: {logs:?}"
        );
        assert!(state_lines.lock().unwrap().state().is_some());
    }

    #[tokio::test]
    async fn test_execute_step_nonzero_exit() {
        let executor = StepExecutor::new();
        let log_buffer = Arc::new(Mutex::new(Vec::new()));
        let client = ServerClient::new("http://localhost:8080", "token", None, None);

        let step = test_step(Some(serde_json::json!({
            "script": "exit 42"
        })));

        let result = executor
            .execute_step(
                &step,
                "/tmp",
                None,
                None,
                None,
                None,
                None,
                log_buffer,
                Default::default(),
                CancellationToken::new(),
                &client,
            )
            .await
            .unwrap();

        assert_eq!(result.exit_code, 42);
    }

    #[tokio::test]
    async fn test_execute_step_env_vars_passed() {
        let executor = StepExecutor::new();
        let log_buffer = Arc::new(Mutex::new(Vec::new()));
        let client = ServerClient::new("http://localhost:8080", "token", None, None);

        let step = test_step(Some(serde_json::json!({
            "script": "echo $TEST_VAR_XYZ",
            "env": {
                "TEST_VAR_XYZ": "test-value-123"
            }
        })));

        let result = executor
            .execute_step(
                &step,
                "/tmp",
                None,
                None,
                None,
                None,
                None,
                log_buffer.clone(),
                Default::default(),
                CancellationToken::new(),
                &client,
            )
            .await
            .unwrap();

        assert_eq!(result.exit_code, 0);

        let logs = log_buffer.lock().unwrap();
        let has_env_output = logs.iter().any(|l: &serde_json::Value| {
            l.get("line")
                .and_then(|v| v.as_str())
                .map(|s| s.contains("test-value-123"))
                .unwrap_or(false)
        });
        assert!(has_env_output, "Output should contain the env var value");
    }

    #[tokio::test]
    async fn test_execute_step_stderr_captured() {
        let executor = StepExecutor::new();
        let log_buffer = Arc::new(Mutex::new(Vec::new()));
        let client = ServerClient::new("http://localhost:8080", "token", None, None);

        let step = test_step(Some(serde_json::json!({
            "script": "echo error-output >&2"
        })));

        let result = executor
            .execute_step(
                &step,
                "/tmp",
                None,
                None,
                None,
                None,
                None,
                log_buffer.clone(),
                Default::default(),
                CancellationToken::new(),
                &client,
            )
            .await
            .unwrap();

        assert_eq!(result.exit_code, 0);

        let logs = log_buffer.lock().unwrap();
        let has_stderr = logs.iter().any(|l: &serde_json::Value| {
            l.get("stream")
                .and_then(|v: &serde_json::Value| v.as_str())
                .map(|s: &str| s == "stderr")
                .unwrap_or(false)
                && l.get("line")
                    .and_then(|v: &serde_json::Value| v.as_str())
                    .map(|s: &str| s.contains("error-output"))
                    .unwrap_or(false)
        });
        assert!(
            has_stderr,
            "Should capture stderr output with correct stream tag"
        );
    }

    #[test]
    fn test_dispatch_shell_no_image() {
        let executor = StepExecutor::new();
        let step = test_step(Some(serde_json::json!({"script": "echo hi"})));
        // Shell without image should resolve to shell runner
        let runner = executor.select_runner(&step);
        assert!(runner.is_ok());
    }

    #[test]
    fn test_dispatch_shell_with_docker_runner() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({"script": "echo hi"})));
        step.runner = Some("docker".to_string());
        // Without docker feature/config, should fail gracefully
        let runner = executor.select_runner(&step);
        assert!(runner.is_err());
    }

    #[test]
    fn test_dispatch_docker_type() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({"cmd": "echo hi"})));
        step.action_type = "docker".to_string();
        step.action_image = Some("alpine:latest".to_string());
        let runner = executor.select_runner(&step);
        assert!(runner.is_err());
    }

    #[test]
    fn test_dispatch_pod_type() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({"cmd": "echo hi"})));
        step.action_type = "pod".to_string();
        step.action_image = Some("alpine:latest".to_string());
        let runner = executor.select_runner(&step);
        assert!(runner.is_err());
    }

    #[test]
    fn test_dispatch_unknown_type() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({"cmd": "echo hi"})));
        step.action_type = "unknown".to_string();
        match executor.select_runner(&step) {
            Err(e) => assert!(
                e.to_string().contains("Unknown action type"),
                "Expected 'Unknown action type' error, got: {e}"
            ),
            Ok(_) => panic!("Expected error for unknown action type"),
        }
    }

    #[test]
    fn test_build_run_config_populates_action_type_and_image() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({"cmd": "echo hi"})));
        step.action_type = "docker".to_string();
        step.action_image = Some("python:3.12".to_string());

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.action_type, "docker");
        assert_eq!(config.image, Some("python:3.12".to_string()));
    }

    #[test]
    fn test_build_run_config_type1_no_cmd_allowed() {
        // Container actions (docker/pod) don't require cmd/script — image defaults run
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({})));
        step.action_type = "docker".to_string();
        step.action_image = Some("company/migrations:v3".to_string());

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.runner_mode, RunnerMode::NoWorkspace);
        assert!(config.cmd.is_none());
        assert!(config.script.is_none());
        assert_eq!(config.image, Some("company/migrations:v3".to_string()));
    }

    #[test]
    fn test_build_run_config_type2_with_runner_image() {
        let executor =
            StepExecutor::new().with_runner_image("ghcr.io/org/runner:latest".to_string());

        let mut step = test_step(Some(serde_json::json!({"script": "npm test"})));
        step.runner = Some("docker".to_string());

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.runner_mode, RunnerMode::WithWorkspace);
        // Script actions use runner_image, not action_image
        assert_eq!(config.image, Some("ghcr.io/org/runner:latest".to_string()));
    }

    #[test]
    fn test_build_run_config_type1_entrypoint() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({
            "entrypoint": ["/app/run"],
            "command": ["--env", "prod"]
        })));
        step.action_type = "docker".to_string();
        step.action_image = Some("company/deploy:v3".to_string());

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.entrypoint, Some(vec!["/app/run".to_string()]));
        assert_eq!(
            config.command,
            Some(vec!["--env".to_string(), "prod".to_string()])
        );
    }

    #[test]
    fn test_build_run_config_type2_fallback_to_action_image() {
        // When runner_image is not set, script actions should fall back to action_image
        let executor = StepExecutor::new(); // no runner_image
        let mut step = test_step(Some(serde_json::json!({"script": "npm test"})));
        step.runner = Some("docker".to_string());
        step.action_image = Some("node:20-alpine".to_string());

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.runner_mode, RunnerMode::WithWorkspace);
        // Falls back to action_image when runner_image is not configured
        assert_eq!(config.image, Some("node:20-alpine".to_string()));
    }

    #[test]
    fn test_build_run_config_type2_runner_image_overrides_action_image() {
        // When runner_image IS set, it takes precedence over action_image for script actions
        let executor =
            StepExecutor::new().with_runner_image("ghcr.io/org/runner:latest".to_string());
        let mut step = test_step(Some(serde_json::json!({"script": "npm test"})));
        step.runner = Some("docker".to_string());
        step.action_image = Some("node:20-alpine".to_string());

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.image, Some("ghcr.io/org/runner:latest".to_string()));
    }

    #[test]
    fn test_build_run_config_type1_ignores_runner_image() {
        // Container actions (docker) should use action_image, not runner_image
        let executor =
            StepExecutor::new().with_runner_image("ghcr.io/org/runner:latest".to_string());
        let mut step = test_step(Some(serde_json::json!({})));
        step.action_type = "docker".to_string();
        step.action_image = Some("company/app:v3".to_string());

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.runner_mode, RunnerMode::NoWorkspace);
        assert_eq!(config.image, Some("company/app:v3".to_string()));
    }

    #[test]
    fn test_dispatch_shell_pod_runner() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({"script": "echo hi"})));
        step.runner = Some("pod".to_string());
        // Without kubernetes feature/config, should fail gracefully
        let runner = executor.select_runner(&step);
        assert!(runner.is_err());
    }

    #[test]
    fn test_build_run_config_type2_local_no_image() {
        // Script action with runner: local should not set image even if action_image is present
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({"script": "echo hi"})));
        step.runner = None; // defaults to "local"
        step.action_image = Some("node:20".to_string());

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.runner_mode, RunnerMode::WithWorkspace);
        // For shell+local, image comes from action_image directly (not runner_image logic)
        assert_eq!(config.image, Some("node:20".to_string()));
    }

    #[test]
    fn test_build_run_config_stroem_env_vars() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({"script": "echo hi"})));
        step.workspace = "my-workspace".to_string();
        step.task_name = "deploy-task".to_string();
        step.step_name = "deploy-step".to_string();

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(
            config.env.get("STROEM_TASK_NAME"),
            Some(&"deploy-task".to_string())
        );
        assert_eq!(
            config.env.get("STROEM_STEP_NAME"),
            Some(&"deploy-step".to_string())
        );
        assert_eq!(
            config.env.get("STROEM_WORKSPACE"),
            Some(&"my-workspace".to_string())
        );
        assert!(config.env.contains_key("STROEM_JOB_ID"));
    }

    #[test]
    fn test_build_run_config_shell_local_mode() {
        let executor = StepExecutor::new();
        let step = test_step(Some(serde_json::json!({"script": "echo hi"})));

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.runner_mode, RunnerMode::WithWorkspace);
        assert_eq!(config.action_type, "script");
    }

    #[test]
    fn test_build_run_config_with_manifest_overrides() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({
            "cmd": "echo hi",
            "manifest": {
                "spec": {
                    "serviceAccountName": "my-sa",
                    "nodeSelector": {"gpu": "true"}
                }
            }
        })));
        step.action_type = "pod".to_string();
        step.action_image = Some("alpine:latest".to_string());

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert!(config.pod_manifest_overrides.is_some());
        let overrides = config.pod_manifest_overrides.unwrap();
        assert_eq!(
            overrides["spec"]["serviceAccountName"],
            serde_json::json!("my-sa")
        );
        assert_eq!(
            overrides["spec"]["nodeSelector"]["gpu"],
            serde_json::json!("true")
        );
    }

    #[test]
    fn test_build_run_config_without_manifest() {
        let executor = StepExecutor::new();
        let step = test_step(Some(serde_json::json!({"script": "echo hi"})));

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert!(config.pod_manifest_overrides.is_none());
    }

    #[test]
    fn test_build_run_config_library_action_source_path() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({
            "source": "scripts/notify.sh"
        })));
        step.action_name = "common.slack-notify".to_string();

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        // Library action source files resolve against _libraries/{lib_name}/
        assert_eq!(
            config.script,
            Some("/workspace/_libraries/common/scripts/notify.sh".to_string())
        );
    }

    #[test]
    fn test_build_run_config_library_action_absolute_source() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({
            "source": "/absolute/path/script.sh"
        })));
        step.action_name = "common.slack-notify".to_string();

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        // Absolute paths are kept as-is regardless of library prefix
        assert_eq!(config.script, Some("/absolute/path/script.sh".to_string()));
    }

    #[test]
    fn test_build_run_config_local_action_source_unchanged() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({
            "source": "scripts/deploy.sh"
        })));
        step.action_name = "local-action".to_string();

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        // Local actions resolve source against workspace root (no _libraries/)
        assert_eq!(
            config.script,
            Some("/workspace/scripts/deploy.sh".to_string())
        );
    }

    #[test]
    fn test_build_run_config_type2_ignores_cmd_key() {
        // Script actions read only the "script" key; "cmd" is ignored entirely.
        let executor = StepExecutor::new();
        let step = test_step(Some(serde_json::json!({
            "script": "from-script",
            "cmd": "from-cmd"
        })));

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.cmd, Some("from-script".to_string()));
    }

    #[test]
    fn test_build_run_config_type2_cmd_key_gives_actionable_error() {
        // Script actions with only a "cmd" key should give a clear migration error.
        let executor = StepExecutor::new();
        let step = test_step(Some(serde_json::json!({
            "cmd": "echo hi"
        })));

        let result = executor.build_run_config(&step, "/workspace");
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("'cmd' is no longer valid for script actions"),
            "Expected migration hint in error, got: {msg}"
        );
    }

    #[test]
    fn test_build_run_config_type1_docker_cmd_flows_through() {
        let executor = StepExecutor::new();
        let mut step = test_step(Some(serde_json::json!({"cmd": "echo hi"})));
        step.action_type = "docker".to_string();
        step.action_image = Some("alpine:latest".to_string());

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.cmd, Some("echo hi".to_string()));
        assert_eq!(config.runner_mode, RunnerMode::NoWorkspace);
        assert_eq!(config.image, Some("alpine:latest".to_string()));
    }

    #[test]
    fn test_build_run_config_empty_source_path() {
        // An empty string source is relative, so it joins against workspace_dir producing
        // "{workspace_dir}/".  This is an edge case — document the resulting behavior.
        let executor = StepExecutor::new();
        let step = test_step(Some(serde_json::json!({
            "source": ""
        })));

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.script, Some("/workspace/".to_string()));
    }

    #[test]
    fn test_build_run_config_empty_script_value() {
        // An empty inline script string is still accepted; the runner receives an empty cmd.
        let executor = StepExecutor::new();
        let step = test_step(Some(serde_json::json!({
            "script": ""
        })));

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.cmd, Some("".to_string()));
        assert!(config.script.is_none());
    }

    #[test]
    fn test_build_run_config_round_trip_from_action_def() {
        use stroem_common::models::workflow::ActionDef;

        // Simulate what the server does: serialize ActionDef to JSON then hand it to the executor.
        let action = ActionDef {
            git_ref: None,
            action_type: "script".to_string(),
            name: None,
            description: None,
            task: None,
            cmd: None,
            script: Some("echo round-trip".to_string()),
            source: None,
            runner: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            tags: vec![],
            image: None,
            command: None,
            entrypoint: None,
            env: None,
            workdir: None,
            resources: None,
            input: Default::default(),
            output: None,
            manifest: None,
            provider: None,
            model: None,
            system_prompt: None,
            prompt: None,
            temperature: None,
            max_tokens: None,
            tools: vec![],
            max_turns: None,
            interactive: false,
            message: None,
            retry: None,
        };
        let action_spec = serde_json::to_value(&action).unwrap();

        let executor = StepExecutor::new();
        let step = test_step(Some(action_spec));

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        // Inline "script" field maps to RunConfig.cmd (executor uses the "script" key)
        assert_eq!(config.cmd, Some("echo round-trip".to_string()));
        assert!(config.script.is_none());
    }

    #[test]
    fn test_build_run_config_round_trip_source_from_action_def() {
        use stroem_common::models::workflow::ActionDef;

        // ActionDef with source field serialized to JSON → executor resolves path correctly.
        let action = ActionDef {
            git_ref: None,
            action_type: "script".to_string(),
            name: None,
            description: None,
            task: None,
            cmd: None,
            script: None,
            source: Some("scripts/deploy.sh".to_string()),
            runner: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            tags: vec![],
            image: None,
            command: None,
            entrypoint: None,
            env: None,
            workdir: None,
            resources: None,
            input: Default::default(),
            output: None,
            manifest: None,
            provider: None,
            model: None,
            system_prompt: None,
            prompt: None,
            temperature: None,
            max_tokens: None,
            tools: vec![],
            max_turns: None,
            interactive: false,
            message: None,
            retry: None,
        };
        let action_spec = serde_json::to_value(&action).unwrap();

        let executor = StepExecutor::new();
        let step = test_step(Some(action_spec));

        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert!(config.cmd.is_none());
        // Relative "source" path is resolved against workspace_dir
        assert_eq!(
            config.script,
            Some("/workspace/scripts/deploy.sh".to_string())
        );
    }

    #[test]
    fn test_build_run_config_with_args() {
        let spec = serde_json::json!({
            "script": "echo hello",
            "args": ["--env", "prod", "--verbose"]
        });
        let executor = StepExecutor::new();
        let step = test_step(Some(spec));
        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.args, vec!["--env", "prod", "--verbose"]);
    }

    #[test]
    fn test_build_run_config_no_args_defaults_to_empty() {
        let spec = serde_json::json!({
            "script": "echo hello"
        });
        let executor = StepExecutor::new();
        let step = test_step(Some(spec));
        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert!(config.args.is_empty());
    }

    #[test]
    fn test_build_run_config_args_skips_non_string_values() {
        let spec = serde_json::json!({
            "script": "echo hello",
            "args": ["valid", 42, null, true, "also-valid"]
        });
        let executor = StepExecutor::new();
        let step = test_step(Some(spec));
        let config = executor.build_run_config(&step, "/workspace").unwrap();
        assert_eq!(config.args, vec!["valid", "also-valid"]);
    }

    /// `step_supports_artifacts` gates the entire artifact-mounting + post-step
    /// scan pipeline. Regressing it to true for `agent`/`approval`/`task` would
    /// silently start scanning empty directories on every server-dispatched
    /// step (wasted I/O, log spam, possible false-positive scan warnings).
    /// Regressing it to false for `script`/`docker`/`pod` would silently drop
    /// every user-emitted artifact on the floor.
    #[test]
    fn step_supports_artifacts_excludes_server_dispatched_actions() {
        let mut step = test_step(None);

        // Server-dispatched / non-user-code action types: no artifacts.
        for ty in ["agent", "approval", "task"] {
            step.action_type = ty.to_string();
            assert!(
                !step_supports_artifacts(&step),
                "{ty} steps must not support artifacts"
            );
        }

        // User-code action types: artifacts supported.
        for ty in ["script", "docker", "pod"] {
            step.action_type = ty.to_string();
            assert!(
                step_supports_artifacts(&step),
                "{ty} steps must support artifacts"
            );
        }
    }
}
