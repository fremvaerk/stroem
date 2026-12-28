use crate::pod_replace::{
    create_pod, delete_only, stamp_identity, Created, ReplaceTiming, JOB_ID_LABEL,
};
use crate::script_exec;
use crate::traits::{
    parse_output_line, LogCallback, LogLine, LogStream, RunConfig, RunInputs, RunResult, Runner,
    RunnerMode,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use futures_util::io::AsyncBufReadExt;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, LogParams};
use kube::Client;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use stroem_common::language::ScriptLanguage;
use tokio_util::sync::CancellationToken;

use stroem_common::constants::{DEFAULT_INIT_IMAGE, DEFAULT_RUNNER_IMAGE};
use stroem_common::file_field::CANONICAL_INPUTS_ROOT;

/// Kubernetes caps label values at 63 characters. Pod names may be longer DNS
/// subdomains, but Strøm keeps them to a 63-char DNS-1123 label for compatibility.
const K8S_NAME_MAX: usize = 63;

/// Where the `workspace-init` container saves the tarball before extracting it.
const INIT_ARCHIVE_PATH: &str = "/tmp/workspace.tar.gz";

/// Download attempts of the `workspace-init` container, `INIT_DOWNLOAD_RETRY_DELAY_SECS`
/// apart — the budget of the worker's own pinned download (`PINNED_503_ATTEMPTS`): a
/// replica still loading a pinned revision answers 503 + `Retry-After: 5`.
const INIT_DOWNLOAD_ATTEMPTS: u32 = 12;
const INIT_DOWNLOAD_RETRY_DELAY_SECS: u32 = 5;

/// Shell script of the `workspace-init` container: download `url` to the file
/// `archive`, then extract it into `dest`.
///
/// A file, not a pipe into `tar`: `tar` reads only a download curl finished
/// (`&&` — a pipe's status is `tar`'s, which can be 0 on empty input), and a
/// retry starts the file over instead of appending to a stream `tar` is
/// already reading. curl retries timeouts and HTTP 408/429/5xx only; any
/// other failure (a 404, a reset mid-body) fails the container.
fn workspace_init_script(url: &str, archive: &str, dest: &str) -> String {
    format!(
        "curl -sSf --retry {retries} --retry-delay {delay} \
         -H \"Authorization: Bearer $STROEM_WORKER_TOKEN\" -o {archive} {url} \
         && tar xzf {archive} -C {dest}",
        retries = INIT_DOWNLOAD_ATTEMPTS - 1,
        delay = INIT_DOWNLOAD_RETRY_DELAY_SECS,
        archive = shell_escape(archive),
        url = shell_escape(url),
        dest = shell_escape(dest),
    )
}

/// Init container that downloads the step's input files into [`INPUTS_VOLUME`].
pub(crate) const INPUTS_INIT_CONTAINER: &str = "stroem-inputs-init";
/// `emptyDir` volume holding the input files: read-write in the init
/// container, read-only at `/inputs` in the `step` container.
pub(crate) const INPUTS_VOLUME: &str = "stroem-inputs";

/// Shell script of the `stroem-inputs-init` container. A constant: every value
/// comes from the environment (`inputs_init_env`), and `eval` splices in only
/// the loop counter, so no file ID, name or URL is ever parsed as code.
///
/// Per file: create `$STROEM_INPUTS_ROOT/<id>` (curl creates no parent
/// directories), download to a file with the `workspace-init` retry policy
/// (`--retry 11 --retry-delay 5` = `INIT_DOWNLOAD_ATTEMPTS - 1` and
/// `INIT_DOWNLOAD_RETRY_DELAY_SECS`), then check the byte count and SHA-256 —
/// the only integrity check of the pod's copy, which the worker cannot see.
/// Each failure prints one line naming the file ID and exits 1.
pub(crate) const INPUTS_INIT_SCRIPT: &str = r#"set -eu
i=0
while [ "$i" -lt "$STROEM_INPUT_COUNT" ]; do
  eval "id=\${STROEM_INPUT_${i}_ID}"
  eval "name=\${STROEM_INPUT_${i}_NAME}"
  eval "url=\${STROEM_INPUT_${i}_URL}"
  eval "size=\${STROEM_INPUT_${i}_SIZE}"
  eval "sha=\${STROEM_INPUT_${i}_SHA256}"
  dir="$STROEM_INPUTS_ROOT/$id"
  f="$dir/$name"
  mkdir -p "$dir" || { echo "stroem-inputs-init: input file $id: cannot create its directory" >&2; exit 1; }
  curl -sSf --retry 11 --retry-delay 5 -H "Authorization: Bearer $STROEM_WORKER_TOKEN" -o "$f" "$url" || { echo "stroem-inputs-init: input file $id: download failed" >&2; exit 1; }
  [ "$(wc -c < "$f" | tr -d ' ')" = "$size" ] || { echo "stroem-inputs-init: input file $id: size does not match" >&2; exit 1; }
  [ "$(sha256sum "$f" | cut -d ' ' -f 1)" = "$sha" ] || { echo "stroem-inputs-init: input file $id: SHA-256 does not match" >&2; exit 1; }
  i=$((i + 1))
done"#;

/// FNV-1a (32-bit): a tiny hash that is stable across processes and Rust versions,
/// which `DefaultHasher` does not promise.
fn fnv1a_32(bytes: impl IntoIterator<Item = u8>) -> u32 {
    bytes.into_iter().fold(0x811c_9dc5, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

/// Kubernetes runner that executes commands inside Kubernetes pods
pub struct KubeRunner {
    namespace: String,
    server_url: String,
    worker_token: String,
    init_image: String,
    startup_configmap: Option<String>,
}

impl KubeRunner {
    /// Create a new KubeRunner
    ///
    /// - `namespace`: Kubernetes namespace to create pods in
    /// - `server_url`: Strøm server URL for workspace tarball downloads
    /// - `worker_token`: Bearer token for authenticating with the server
    pub fn new(namespace: String, server_url: String, worker_token: String) -> Self {
        Self {
            namespace,
            server_url,
            worker_token,
            init_image: DEFAULT_INIT_IMAGE.to_string(),
            startup_configmap: None,
        }
    }

    /// Set custom init container image (default: curlimages/curl:latest)
    pub fn with_init_image(mut self, image: String) -> Self {
        self.init_image = image;
        self
    }

    /// Set a ConfigMap containing startup scripts to mount at /etc/stroem/startup.d/
    pub fn with_startup_configmap(mut self, configmap: String) -> Self {
        self.startup_configmap = Some(configmap);
        self
    }

    /// URL of the workspace tarball the init container fetches: the step's own
    /// revision (the claim's), else — a server that predates revision pinning
    /// sends none — the server's live workspace.
    fn workspace_tarball_url(&self, workspace_name: &str, revision: Option<&str>) -> String {
        let url = format!(
            "{}/worker/workspace/{}.tar.gz",
            self.server_url, workspace_name
        );
        match revision {
            Some(rev) => format!(
                "{url}?revision={}",
                url::form_urlencoded::byte_serialize(rev.as_bytes()).collect::<String>()
            ),
            None => url,
        }
    }

    /// URL the `stroem-inputs-init` container downloads one input file from.
    fn input_file_url(&self, job_id: &str, file_id: &str) -> String {
        format!(
            "{}/worker/jobs/{job_id}/input-files/{file_id}",
            self.server_url.trim_end_matches('/')
        )
    }

    /// Environment of the `stroem-inputs-init` container, the only input of
    /// [`INPUTS_INIT_SCRIPT`]. The worker token reaches it as a plain env
    /// value, like `workspace-init`'s.
    fn inputs_init_env(&self, inputs: &RunInputs) -> Vec<Value> {
        let var = |name: String, value: String| serde_json::json!({"name": name, "value": value});
        let mut env = vec![
            var("STROEM_WORKER_TOKEN".into(), self.worker_token.clone()),
            var("STROEM_INPUTS_ROOT".into(), CANONICAL_INPUTS_ROOT.into()),
            var("STROEM_INPUT_COUNT".into(), inputs.files.len().to_string()),
        ];
        for (i, file) in inputs.files.iter().enumerate() {
            let url = self.input_file_url(&inputs.job_id, &file.file_id);
            env.extend([
                var(format!("STROEM_INPUT_{i}_ID"), file.file_id.clone()),
                var(format!("STROEM_INPUT_{i}_NAME"), file.safe_name.clone()),
                var(format!("STROEM_INPUT_{i}_URL"), url),
                var(
                    format!("STROEM_INPUT_{i}_SIZE"),
                    file.size_bytes.to_string(),
                ),
                var(format!("STROEM_INPUT_{i}_SHA256"), file.sha256.clone()),
            ]);
        }
        env
    }

    /// Add the `stroem-inputs-init` container (after `workspace-init`, if
    /// any), the `stroem-inputs` volume and its read-only `/inputs` mount in
    /// the `step` container — only when the step has input files. Runs before
    /// the manifest overrides, so a user can rewrite both by name (F9).
    fn inject_inputs_init(&self, pod_json: &mut Value, config: &RunConfig) {
        let Some(inputs) = config.inputs.as_ref().filter(|i| !i.files.is_empty()) else {
            return;
        };
        let init = serde_json::json!({
            "name": INPUTS_INIT_CONTAINER,
            "image": self.init_image,
            "command": ["sh", "-c", INPUTS_INIT_SCRIPT],
            "env": self.inputs_init_env(inputs),
            "volumeMounts": [{"name": INPUTS_VOLUME, "mountPath": CANONICAL_INPUTS_ROOT}],
        });
        push_or_create(&mut pod_json["spec"]["initContainers"], init);
        push_or_create(
            &mut pod_json["spec"]["volumes"],
            serde_json::json!({"name": INPUTS_VOLUME, "emptyDir": {}}),
        );
        if let Some(step) = pod_json["spec"]["containers"]
            .as_array_mut()
            .and_then(|cs| cs.iter_mut().find(|c| c["name"] == "step"))
        {
            push_or_create(
                &mut step["volumeMounts"],
                serde_json::json!({
                    "name": INPUTS_VOLUME,
                    "mountPath": CANONICAL_INPUTS_ROOT,
                    "readOnly": true,
                }),
            );
        }
    }

    /// Build the pod JSON for `RunnerMode::WithWorkspace` (script action: shell in pod with workspace).
    ///
    /// Returns raw `serde_json::Value` so the caller can apply the common tail logic
    /// (startup configmap injection, manifest overrides) before deserialising.
    fn build_pod_json_with_workspace(
        &self,
        pod_name: &str,
        config: &RunConfig,
        workspace_name: &str,
        labels: &HashMap<String, String>,
        image: &str,
        env: &[serde_json::Value],
    ) -> serde_json::Value {
        let lang = ScriptLanguage::from_str_opt(config.language.as_deref());
        let cmd = if let Some(ref command) = config.cmd {
            if lang.is_shell()
                && config.dependencies.is_empty()
                && config.interpreter.is_none()
                && config.args.is_empty()
            {
                vec!["sh".to_string(), "-c".to_string(), command.clone()]
            } else {
                script_exec::build_container_script_cmd(
                    command,
                    lang,
                    &config.dependencies,
                    config.interpreter.as_deref(),
                    &config.args,
                )
            }
        } else if let Some(ref script) = config.script {
            // `script` is already an absolute path resolved by the executor
            // (e.g. "/workspace/actions/hello.py").
            if lang.is_shell()
                && config.dependencies.is_empty()
                && config.interpreter.is_none()
                && config.args.is_empty()
            {
                vec!["sh".to_string(), "-c".to_string(), script.clone()]
            } else {
                // Non-shell language, deps/interpreter specified, or args present:
                // invoke the correct interpreter on the file.
                script_exec::build_container_file_cmd(
                    script,
                    lang,
                    &config.dependencies,
                    config.interpreter.as_deref(),
                    &config.args,
                )
            }
        } else {
            vec!["echo".to_string(), "No command specified".to_string()]
        };

        let tarball_url =
            self.workspace_tarball_url(workspace_name, config.workspace_revision.as_deref());

        // Build volume mounts for the step container.
        let mut volume_mounts =
            vec![serde_json::json!({"name": "workspace", "mountPath": "/workspace"})];
        if config.state_dir.is_some() {
            volume_mounts.push(
                serde_json::json!({"name": "state-vol", "mountPath": "/state", "readOnly": true}),
            );
            volume_mounts
                .push(serde_json::json!({"name": "state-out-vol", "mountPath": "/state-out"}));
        }
        if config.global_state_dir.is_some() {
            volume_mounts.push(
                serde_json::json!({"name": "global-state-vol", "mountPath": "/global-state", "readOnly": true}),
            );
            volume_mounts.push(
                serde_json::json!({"name": "global-state-out-vol", "mountPath": "/global-state-out"}),
            );
        }

        // NOTE: State volumes are mounted as emptyDir. For Kubernetes runners, the worker
        // cannot populate /state with the previous snapshot because pods run on remote nodes.
        // Structured state via the STATE: stdout protocol works (carried in logs), but
        // file-based /state content requires a future init container implementation.
        // The same limitation applies to global state (/global-state).
        let mut volumes = vec![serde_json::json!({"name": "workspace", "emptyDir": {}})];
        if config.state_dir.is_some() {
            volumes.push(serde_json::json!({"name": "state-vol", "emptyDir": {}}));
            volumes.push(serde_json::json!({"name": "state-out-vol", "emptyDir": {}}));
        }
        if config.global_state_dir.is_some() {
            volumes.push(serde_json::json!({"name": "global-state-vol", "emptyDir": {}}));
            volumes.push(serde_json::json!({"name": "global-state-out-vol", "emptyDir": {}}));
        }

        serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": pod_name,
                "labels": labels,
            },
            "spec": {
                "restartPolicy": "Never",
                "initContainers": [{
                    "name": "workspace-init",
                    "image": self.init_image,
                    "command": ["sh", "-c", workspace_init_script(
                        &tarball_url,
                        INIT_ARCHIVE_PATH,
                        "/workspace",
                    )],
                    "env": [{
                        "name": "STROEM_WORKER_TOKEN",
                        "value": self.worker_token,
                    }],
                    "volumeMounts": [{
                        "name": "workspace",
                        "mountPath": "/workspace",
                    }],
                }],
                "containers": [{
                    "name": "step",
                    "image": image,
                    "command": cmd,
                    "env": env,
                    "workingDir": "/workspace",
                    "volumeMounts": volume_mounts,
                }],
                "volumes": volumes,
            },
        })
    }

    /// Build the pod JSON for `RunnerMode::NoWorkspace` (container action: user's prepared image, no init
    /// container, no workspace volume).
    ///
    /// Returns raw `serde_json::Value` so the caller can apply the common tail logic
    /// (startup configmap injection, manifest overrides) before deserialising.
    fn build_pod_json_no_workspace(
        pod_name: &str,
        config: &RunConfig,
        labels: &HashMap<String, String>,
        image: &str,
        env: &[serde_json::Value],
    ) -> serde_json::Value {
        let mut container = serde_json::json!({
            "name": "step",
            "image": image,
            "env": env,
        });

        // Set entrypoint if provided
        if let Some(ref ep) = config.entrypoint {
            container["command"] = serde_json::json!(ep);
        }

        // Set cmd/command args
        let lang = ScriptLanguage::from_str_opt(config.language.as_deref());
        if let Some(ref command) = config.command {
            container["args"] = serde_json::json!(command);
        } else if let Some(ref cmd) = config.cmd {
            // If entrypoint is set, pass cmd as args
            if config.entrypoint.is_some() {
                container["args"] = serde_json::json!([cmd]);
            } else if lang.is_shell()
                && config.dependencies.is_empty()
                && config.interpreter.is_none()
            {
                container["command"] = serde_json::json!(["sh", "-c", cmd]);
            } else {
                let script_cmd = script_exec::build_container_script_cmd(
                    cmd,
                    lang,
                    &config.dependencies,
                    config.interpreter.as_deref(),
                    &[], // args forbidden on pod type, always empty
                );
                container["command"] = serde_json::json!(script_cmd);
            }
        }
        // If nothing is set, image default entrypoint/cmd runs

        serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": pod_name,
                "labels": labels,
            },
            "spec": {
                "restartPolicy": "Never",
                "containers": [container],
            },
        })
    }

    /// Convert the env map from `RunConfig` into the JSON array format expected by Kubernetes.
    fn build_env_array(env: &HashMap<String, String>) -> Vec<serde_json::Value> {
        env.iter()
            .map(|(k, v)| {
                serde_json::json!({
                    "name": k,
                    "value": v,
                })
            })
            .collect()
    }

    /// Inject the startup-scripts ConfigMap as a volume and mount it into the step container.
    /// Also wraps the step container's command to source the startup scripts before
    /// running the original command (since setting `command` in K8s overrides the image's
    /// ENTRYPOINT, bypassing `entrypoint.sh`).
    ///
    /// Called only when `self.startup_configmap` is `Some`. Mutates `pod_json` in-place.
    fn inject_startup_configmap(pod_json: &mut serde_json::Value, cm_name: &str) {
        let startup_volume = serde_json::json!({
            "name": "startup-scripts",
            "configMap": {
                "name": cm_name,
                "defaultMode": 493  // 0755
            }
        });
        let startup_mount = serde_json::json!({
            "name": "startup-scripts",
            "mountPath": "/etc/stroem/startup.d",
            "readOnly": true
        });

        // Ensure volumes array exists and append
        if let Some(volumes) = pod_json["spec"]["volumes"].as_array_mut() {
            volumes.push(startup_volume);
        } else {
            pod_json["spec"]["volumes"] = serde_json::json!([startup_volume]);
        }

        // Add mount to step container and wrap command to source startup scripts
        if let Some(containers) = pod_json["spec"]["containers"].as_array_mut() {
            if let Some(step_container) = containers
                .iter_mut()
                .find(|c| c.get("name").and_then(|n| n.as_str()) == Some("step"))
            {
                if let Some(mounts) = step_container["volumeMounts"].as_array_mut() {
                    mounts.push(startup_mount);
                } else {
                    step_container["volumeMounts"] = serde_json::json!([startup_mount]);
                }

                // Wrap the command to source startup scripts first.
                // K8s `command` overrides the image ENTRYPOINT, so entrypoint.sh
                // (which normally sources /etc/stroem/startup.d/*.sh) never runs.
                // We inline the same sourcing logic here.
                Self::wrap_command_with_startup(step_container);
            }
        }
    }

    /// Rewrite a container's `command` array to source startup scripts before
    /// running the original command. Handles both `["sh", "-c", "..."]` style
    /// commands and direct invocations like `["python3", "script.py"]`.
    fn wrap_command_with_startup(container: &mut serde_json::Value) {
        const STARTUP_PREAMBLE: &str =
            "for s in /etc/stroem/startup.d/*.sh; do [ -f \"$s\" ] && . \"$s\"; done; ";

        let original_cmd = match container.get("command").and_then(|c| c.as_array()) {
            Some(arr) => arr.clone(),
            None => return,
        };

        if original_cmd.is_empty() {
            return;
        }

        // If the command is already ["sh", "-c", "..."], prepend sourcing to the script
        let is_sh_c = original_cmd.len() >= 3
            && matches!(original_cmd[0].as_str(), Some("sh" | "bash"))
            && original_cmd[1].as_str() == Some("-c");

        let wrapped = if is_sh_c {
            // ["sh", "-c", "echo hello"] → ["sh", "-c", "<preamble>echo hello"]
            let mut new_cmd = original_cmd.clone();
            if let Some(script) = new_cmd[2].as_str() {
                new_cmd[2] = serde_json::Value::String(format!("{STARTUP_PREAMBLE}{script}"));
            }
            new_cmd
        } else {
            // ["python3", "script.py"] → ["sh", "-c", "<preamble>exec python3 script.py"]
            let parts: Vec<String> = original_cmd
                .iter()
                .filter_map(|v| v.as_str().map(shell_escape))
                .collect();
            vec![
                serde_json::Value::String("sh".to_string()),
                serde_json::Value::String("-c".to_string()),
                serde_json::Value::String(format!("{STARTUP_PREAMBLE}exec {}", parts.join(" "))),
            ]
        };

        container["command"] = serde_json::Value::Array(wrapped);
    }

    /// Build a pod spec for executing a step.
    ///
    /// Dispatches to [`build_pod_json_with_workspace`] or [`build_pod_json_no_workspace`]
    /// depending on `config.runner_mode`, then applies startup-script injection and
    /// pod manifest overrides as shared tail logic.
    fn build_pod_spec(
        &self,
        pod_name: &str,
        config: &RunConfig,
        workspace_name: &str,
        labels: HashMap<String, String>,
    ) -> Result<Pod> {
        let image = config
            .image
            .as_deref()
            .unwrap_or(DEFAULT_RUNNER_IMAGE)
            .to_string();

        let env = Self::build_env_array(&config.env);

        let mut pod_json = match config.runner_mode {
            RunnerMode::WithWorkspace => self.build_pod_json_with_workspace(
                pod_name,
                config,
                workspace_name,
                &labels,
                &image,
                &env,
            ),
            RunnerMode::NoWorkspace => {
                Self::build_pod_json_no_workspace(pod_name, config, &labels, &image, &env)
            }
        };

        self.inject_inputs_init(&mut pod_json, config);

        // Inject startup scripts volume + mount if configured (script actions only —
        // container action pods run the user's image as-is without the startup entrypoint)
        if config.runner_mode == RunnerMode::WithWorkspace {
            if let Some(ref cm_name) = self.startup_configmap {
                Self::inject_startup_configmap(&mut pod_json, cm_name);
            }
        }

        if config.artifacts_out_dir.is_some() {
            tracing::warn!(
                "kubernetes runner does not support /artifacts mount yet; \
                 files written by the step will be discarded"
            );
        }

        // Validate overrides for dangerous fields before applying them
        if let Some(ref overrides) = config.pod_manifest_overrides {
            validate_pod_overrides(overrides).context("Pod manifest override validation failed")?;
            merge_json(&mut pod_json, overrides);
        }

        serde_json::from_value(pod_json)
            .context("Failed to build pod spec (manifest overrides may contain invalid fields)")
    }

    /// Sanitize a string for use in a Kubernetes DNS-1123 label:
    /// lowercase, replace non-ASCII-alphanumeric with dash, collapse consecutive dashes,
    /// trim leading/trailing dashes.
    fn sanitize_k8s_name(s: &str) -> String {
        let sanitized: String = s
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        // Collapse consecutive dashes (e.g. "my--task" → "my-task")
        let mut collapsed = String::with_capacity(sanitized.len());
        for c in sanitized.chars() {
            if c == '-' && collapsed.ends_with('-') {
                continue;
            }
            collapsed.push(c);
        }
        collapsed.trim_matches('-').to_string()
    }

    /// Generate a pod name from job_id, step_name, and task_name.
    /// Format: `stroem-{job_id_8chars}-{task}-{step}`, at most 63 chars. The job_id
    /// prefix comes first so truncation never drops it; a truncated name ends in a
    /// hash of the untruncated inputs.
    ///
    /// A retry (attempt n ≥ 1) appends `-r{n}-{hash}` after the cut, so the attempt is
    /// never lost. The hash covers the attempt too: `x` at attempt 1 and the first attempt
    /// of a step named `x-r1` stay apart.
    fn pod_name(job_id: &str, step_name: &str, task_name: &str, attempt: Option<u32>) -> String {
        let job_short: String = job_id.chars().take(8).collect();
        let task_sanitized = Self::sanitize_k8s_name(task_name);
        let step_sanitized = Self::sanitize_k8s_name(step_name);

        // Kept to a DNS-1123 label of at most K8S_NAME_MAX chars (see the constant)
        let name = if task_sanitized.is_empty() {
            format!("stroem-{}-{}", job_short, step_sanitized)
        } else {
            format!("stroem-{}-{}-{}", job_short, task_sanitized, step_sanitized)
        };
        if let Some(n) = attempt.filter(|n| *n > 0) {
            let inputs = [job_id, task_name, step_name, &n.to_string()].join("\0");
            let suffix = format!("-r{n}-{:08x}", fnv1a_32(inputs.into_bytes()));
            return Self::with_suffix(&name, &suffix);
        }
        if name.len() <= K8S_NAME_MAX {
            // A step that sanitizes to empty leaves a trailing dash.
            return name.trim_end_matches('-').to_string();
        }
        // Truncation cuts the end of the name, which is where a for_each instance index
        // lives: a hash of the untruncated inputs keeps `step[10]` and `step[11]` apart.
        let hash = fnv1a_32([job_id, task_name, step_name].join("\0").into_bytes());
        Self::with_suffix(&name, &format!("-{hash:08x}"))
    }

    /// `name` cut so that it and `suffix` fit in K8S_NAME_MAX chars.
    fn with_suffix(name: &str, suffix: &str) -> String {
        let head: String = name.chars().take(K8S_NAME_MAX - suffix.len()).collect();
        format!("{}{}", head.trim_end_matches('-'), suffix)
    }

    /// Sanitize a string for use as a Kubernetes label value: characters outside
    /// `[-A-Za-z0-9_.]` become dashes, then the result is capped at 63 chars and trimmed
    /// to start and end with an alphanumeric. A value that was already valid comes back
    /// unchanged, so existing label selectors keep matching.
    fn sanitize_label_value(s: &str) -> String {
        let not_alnum = |c: char| !c.is_ascii_alphanumeric();
        let mapped: String = s
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let capped: String = mapped
            .trim_start_matches(not_alnum)
            .chars()
            .take(K8S_NAME_MAX)
            .collect();
        capped.trim_end_matches(not_alnum).to_string()
    }

    /// Labels identifying the job, task and step a pod runs. Strøm selects pods by the job
    /// id only (`pod_replace`). Every value must pass the API server's label-value
    /// validation or the pod is rejected before it exists (a for_each instance is named
    /// `step[i]`).
    fn step_labels(job_id: &str, task_name: &str, step_name: &str) -> HashMap<String, String> {
        let mut labels = HashMap::new();
        labels.insert("app".to_string(), "stroem-step".to_string());
        labels.insert(JOB_ID_LABEL.to_string(), Self::sanitize_label_value(job_id));
        labels.insert(
            "stroem.io/step".to_string(),
            Self::sanitize_label_value(step_name),
        );
        // The task label has always used the DNS-1123 form; keep it, capped in length.
        let task_label = Self::sanitize_label_value(&Self::sanitize_k8s_name(task_name));
        if !task_label.is_empty() {
            labels.insert("stroem.io/task".to_string(), task_label);
        }
        labels
    }

    /// Extract workspace name from the workdir or env
    fn workspace_from_config(config: &RunConfig) -> String {
        // The workspace name is passed via env by the executor
        config
            .env
            .get("STROEM_WORKSPACE")
            .cloned()
            .unwrap_or_else(|| "default".to_string())
    }
}

/// Escape a string for safe use as a shell argument.
/// Wraps in single quotes and escapes any embedded single quotes.
fn shell_escape(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./=:@".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Append `item` to the array at `slot`, creating the array when the key is
/// missing (or not an array).
fn push_or_create(slot: &mut Value, item: Value) {
    if let Some(items) = slot.as_array_mut() {
        items.push(item);
    } else {
        *slot = Value::Array(vec![item]);
    }
}

/// Deep-merge two JSON values. For objects, keys are merged recursively.
/// For arrays of objects with "name" fields, elements are matched by name
/// and merged; unmatched entries are appended. Everything else is replaced.
fn merge_json(base: &mut Value, overrides: &Value) {
    match (base, overrides) {
        (Value::Object(base_map), Value::Object(over_map)) => {
            for (key, val) in over_map {
                let entry = base_map.entry(key.clone()).or_insert(Value::Null);
                merge_json(entry, val);
            }
        }
        (Value::Array(base_arr), Value::Array(over_arr))
            if is_named_array(base_arr) && is_named_array(over_arr) =>
        {
            for over_item in over_arr {
                if let Some(over_name) = over_item.get("name").and_then(|n| n.as_str()) {
                    if let Some(base_item) = base_arr
                        .iter_mut()
                        .find(|b| b.get("name").and_then(|n| n.as_str()) == Some(over_name))
                    {
                        merge_json(base_item, over_item);
                    } else {
                        base_arr.push(over_item.clone());
                    }
                }
            }
        }
        (base, overrides) => {
            *base = overrides.clone();
        }
    }
}

/// Returns true if every element in the array has a string "name" field.
fn is_named_array(arr: &[Value]) -> bool {
    !arr.is_empty()
        && arr
            .iter()
            .all(|item| item.get("name").and_then(|n| n.as_str()).is_some())
}

/// Validate pod manifest overrides for dangerous security fields before they are applied.
///
/// Rejects overrides that attempt to set:
/// - `spec.containers[*].securityContext.privileged: true`
/// - `spec.containers[*].securityContext.allowPrivilegeEscalation: true`
/// - `spec.initContainers[*].securityContext.privileged: true`
/// - `spec.initContainers[*].securityContext.allowPrivilegeEscalation: true`
/// - `spec.hostNetwork: true`
/// - `spec.hostPID: true`
/// - `spec.hostIPC: true`
/// - `spec.volumes[*].hostPath` (any value)
/// - `spec.containers[*].volumeMounts[*].mountPath: "/var/run/docker.sock"`
///
/// # Errors
///
/// Returns an error with a descriptive message for each rejected field.
///
/// # Examples
///
/// ```rust
/// # use serde_json::json;
/// # use stroem_runner::kubernetes::validate_pod_overrides;
/// // Safe override passes
/// let safe = json!({"spec": {"serviceAccountName": "my-sa"}});
/// assert!(validate_pod_overrides(&safe).is_ok());
///
/// // Privileged container is rejected
/// let dangerous = json!({"spec": {"containers": [{"name": "step", "securityContext": {"privileged": true}}]}});
/// assert!(validate_pod_overrides(&dangerous).is_err());
/// ```
pub fn validate_pod_overrides(overrides: &Value) -> Result<()> {
    // Null / non-object overrides are harmless
    let Some(spec) = overrides.get("spec") else {
        return Ok(());
    };

    // spec.hostNetwork
    if spec.get("hostNetwork").and_then(Value::as_bool) == Some(true) {
        bail!("Pod manifest override rejected: hostNetwork is not allowed");
    }

    // spec.hostPID
    if spec.get("hostPID").and_then(Value::as_bool) == Some(true) {
        bail!("Pod manifest override rejected: hostPID is not allowed");
    }

    // spec.hostIPC
    if spec.get("hostIPC").and_then(Value::as_bool) == Some(true) {
        bail!("Pod manifest override rejected: hostIPC is not allowed");
    }

    // spec.volumes[*].hostPath
    if let Some(volumes) = spec.get("volumes").and_then(Value::as_array) {
        for volume in volumes {
            if volume.get("hostPath").is_some() {
                bail!("Pod manifest override rejected: hostPath volumes are not allowed");
            }
        }
    }

    // Validate container security context and volume mounts for a named container list.
    let check_containers = |containers: &[Value], label: &str| -> Result<()> {
        for container in containers {
            // securityContext.privileged
            if container
                .get("securityContext")
                .and_then(|sc| sc.get("privileged"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                bail!(
                    "Pod manifest override rejected: privileged containers are not allowed ({})",
                    label
                );
            }

            // securityContext.allowPrivilegeEscalation
            if container
                .get("securityContext")
                .and_then(|sc| sc.get("allowPrivilegeEscalation"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                bail!(
                    "Pod manifest override rejected: allowPrivilegeEscalation is not allowed ({})",
                    label
                );
            }

            // volumeMounts[*].mountPath == "/var/run/docker.sock"
            if let Some(mounts) = container.get("volumeMounts").and_then(Value::as_array) {
                for mount in mounts {
                    if mount.get("mountPath").and_then(Value::as_str)
                        == Some("/var/run/docker.sock")
                    {
                        bail!(
                            "Pod manifest override rejected: mounting /var/run/docker.sock is not allowed ({})",
                            label
                        );
                    }
                }
            }
        }
        Ok(())
    };

    // spec.containers[*]
    if let Some(containers) = spec.get("containers").and_then(Value::as_array) {
        check_containers(containers, "containers")?;
    }

    // spec.initContainers[*]
    if let Some(init_containers) = spec.get("initContainers").and_then(Value::as_array) {
        check_containers(init_containers, "initContainers")?;
    }

    Ok(())
}

/// Result of classifying a Kubernetes pod phase.
enum PodPhaseStatus {
    /// Pod completed successfully (exit code 0).
    Succeeded,
    /// Pod failed. `exit_code` is extracted from container status, or defaults to 1.
    /// `reason` is the Kubernetes termination reason (e.g. "OOMKilled", "Error").
    Failed {
        exit_code: i32,
        reason: Option<String>,
    },
    /// The step container is running — ready for live log streaming.
    Running,
    /// Pod is still being scheduled / init containers running.
    Pending,
    /// A container is stuck in a waiting state with a terminal error (e.g. InvalidImageName).
    WaitingError { reason: String, message: String },
    /// An unrecognised phase string from the Kubernetes API.
    Unknown(String),
}

/// Waiting reasons that indicate a permanent failure (will never recover).
const TERMINAL_WAITING_REASONS: &[&str] = &[
    "InvalidImageName",
    "ErrImageNeverPull",
    "CreateContainerConfigError",
    "CreateContainerError",
];

/// Waiting reasons that indicate a transient failure. After enough retries
/// Kubernetes gives up and the pod stays Pending — treat as terminal.
const BACKOFF_WAITING_REASONS: &[&str] = &[
    "ImagePullBackOff",
    "ErrImagePull",
    "CrashLoopBackOff",
    "RegistryUnavailable",
];

/// Maximum time (seconds) to wait for a Pending pod with a backoff reason
/// before treating it as a permanent failure.
const BACKOFF_TIMEOUT_SECS: u64 = 300;

/// Maximum time (seconds) to wait for a Pending pod (e.g. ContainerCreating)
/// before treating it as stuck. Covers issues like missing ConfigMaps,
/// unschedulable pods, or slow image pulls that never surface as WaitingError.
const PENDING_TIMEOUT_SECS: u64 = 600;

/// Classify a pod's phase and extract exit code from the step container status.
///
/// In addition to checking the pod phase, this inspects container waiting states
/// to detect image pull errors and other permanent failures that keep the pod in
/// `Pending` without ever transitioning to `Failed`.
fn classify_pod_status(pod: &Pod) -> Option<PodPhaseStatus> {
    let status = pod.status.as_ref()?;
    let phase = status.phase.as_deref()?;

    Some(match phase {
        "Succeeded" => PodPhaseStatus::Succeeded,
        "Failed" => {
            let mut exit_code = 1i32; // default for unresolvable failures
            let mut termination_reason = None;
            if let Some(container_statuses) = &status.container_statuses {
                for cs in container_statuses {
                    if cs.name == "step" {
                        if let Some(terminated) =
                            cs.state.as_ref().and_then(|s| s.terminated.as_ref())
                        {
                            exit_code = terminated.exit_code;
                            if let Some(ref reason) = terminated.reason {
                                tracing::warn!("Step container terminated: reason={}", reason);
                                termination_reason = Some(reason.clone());
                            }
                        }
                    }
                }
            }
            PodPhaseStatus::Failed {
                exit_code,
                reason: termination_reason,
            }
        }
        "Running" => PodPhaseStatus::Running,
        "Pending" => {
            // Check both init_container_statuses and container_statuses for waiting errors.
            // Init containers are checked first since they run before the main containers.
            let all_statuses = status
                .init_container_statuses
                .iter()
                .flatten()
                .chain(status.container_statuses.iter().flatten());

            for cs in all_statuses {
                if let Some(waiting) = cs.state.as_ref().and_then(|s| s.waiting.as_ref()) {
                    let reason = waiting.reason.as_deref().unwrap_or("");
                    if TERMINAL_WAITING_REASONS.contains(&reason)
                        || BACKOFF_WAITING_REASONS.contains(&reason)
                    {
                        let message = waiting.message.clone().unwrap_or_else(|| {
                            format!("Container {} waiting: {}", cs.name, reason)
                        });
                        return Some(PodPhaseStatus::WaitingError {
                            reason: reason.to_string(),
                            message,
                        });
                    }
                }
            }
            PodPhaseStatus::Pending
        }
        other => PodPhaseStatus::Unknown(other.to_string()),
    })
}

/// Read log lines from an async stream, parse OUTPUT lines, and invoke the callback.
///
/// Note: The Kubernetes log API merges stdout and stderr into a single stream with no
/// per-line stream indicator. All lines are reported as Stdout — unlike DockerRunner
/// which can distinguish stderr via bollard's LogOutput type.
async fn drain_log_stream(
    stream: impl futures_util::io::AsyncRead + Unpin,
    log_callback: &Option<Arc<LogCallback>>,
) -> (Vec<String>, Vec<String>, Option<serde_json::Value>) {
    let mut stdout_lines = Vec::new();
    let stderr_lines = Vec::new();
    let mut parsed_output = None;

    let reader = futures_util::io::BufReader::new(stream);
    let mut lines_stream = reader.lines();
    while let Some(line_result) = futures_util::StreamExt::next(&mut lines_stream).await {
        let line = match line_result {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("Error reading log line: {:#}", e);
                break;
            }
        };

        if let Some(parsed) = parse_output_line(&line) {
            parsed_output = Some(parsed);
        }

        stdout_lines.push(line.clone());

        if let Some(ref cb) = log_callback {
            cb(LogLine {
                stream: LogStream::Stdout,
                line,
                timestamp: chrono::Utc::now(),
            });
        }
    }

    (stdout_lines, stderr_lines, parsed_output)
}

/// Maximum number of consecutive reconnect attempts when the log stream cannot
/// deliver any data.  This guards against infinite retries when the pod has
/// exited without the stop-token being cancelled (orphan safety net).
/// While the stop-token is live the counter resets after every successful
/// connection (even if that connection produced no new lines), so long-running
/// pods with quiet periods will not exhaust this budget.
const MAX_LOG_RECONNECTS: usize = 10;

/// Stream pod logs with automatic reconnection on stream errors.
///
/// Always requests timestamps so we can track per-second dedup state across reconnects.
/// On reconnect, uses `since_time` (truncated to second precision by the Kubernetes API)
/// and skips any content lines that were already seen in the final second of the previous
/// stream, avoiding the duplicates that `since_time`'s inclusive boundary produces.
///
/// This handles transient failures like network hiccups, API server restarts, and
/// node-level log rotation that can disconnect the `follow` stream while the container
/// is still running.
async fn stream_logs_with_reconnect(
    pods: &Api<Pod>,
    pod_name: &str,
    log_callback: &Option<Arc<LogCallback>>,
    stop_token: CancellationToken,
) -> (Vec<String>, Vec<String>, Option<serde_json::Value>) {
    let mut all_stdout = Vec::new();
    let mut all_stderr = Vec::new();
    let mut parsed_output = None;

    // Full nanosecond timestamp of the last received line; used as `since_time` on reconnect.
    let mut last_timestamp: Option<String> = None;

    // Content lines (without timestamp prefix) seen in the last observed second.
    // On reconnect the Kubernetes API returns ALL lines from that second again
    // (since_time is second-precision and inclusive), so we need to skip any line
    // whose content appears in this set AND whose truncated timestamp matches
    // `dedup_second`.
    let mut dedup_set: HashSet<String> = HashSet::new();
    let mut dedup_second: Option<String> = None;

    let mut attempt: usize = 0;
    loop {
        // Always request timestamps so we can parse them for dedup and reconnect anchoring.
        let log_params = if let Some(ref ts) = last_timestamp {
            let since_time = parse_k8s_timestamp(ts);
            if since_time.is_none() {
                tracing::warn!(
                    "Failed to parse timestamp '{}' for reconnect, falling back to since_seconds=5",
                    ts
                );
            }
            LogParams {
                follow: true,
                container: Some("step".to_string()),
                since_time,
                since_seconds: if since_time.is_none() { Some(5) } else { None },
                timestamps: true,
                ..Default::default()
            }
        } else {
            // First connection: no since_time, but still request timestamps for consistent tracking.
            LogParams {
                follow: true,
                container: Some("step".to_string()),
                timestamps: true,
                ..Default::default()
            }
        };

        let is_reconnect = last_timestamp.is_some();
        let mut stream_broken = false;

        // Use select! so we abort the API call if the pod exits while we're connecting.
        let stream_result = tokio::select! {
            result = pods.log_stream(pod_name, &log_params) => result,
            _ = stop_token.cancelled() => {
                tracing::info!("Pod {} exited while connecting log stream, stopping", pod_name);
                break;
            }
        };
        match stream_result {
            Ok(stream) => {
                let reader = futures_util::io::BufReader::new(stream);
                let mut lines_stream =
                    <futures_util::io::BufReader<_> as futures_util::AsyncBufReadExt>::lines(
                        reader,
                    );

                while let Some(line_result) = futures_util::StreamExt::next(&mut lines_stream).await
                {
                    let raw_line = match line_result {
                        Ok(l) => l,
                        Err(e) => {
                            tracing::warn!(
                                "Log stream error for pod {} (attempt {}): {:#}",
                                pod_name,
                                attempt,
                                e
                            );
                            stream_broken = true;
                            break;
                        }
                    };

                    // All streams use timestamps. Strip the prefix and track for dedup.
                    // Format: "2006-01-02T15:04:05.999999999Z <content>"
                    let (ts, content) = split_timestamp_line(&raw_line);

                    if is_reconnect && !ts.is_empty() {
                        // Skip lines already seen in the last second of the previous stream.
                        let truncated = truncate_to_second(ts);
                        if dedup_second.as_deref() == Some(truncated.as_str())
                            && dedup_set.contains(content)
                        {
                            // Already forwarded this line; update dedup state and move on.
                            last_timestamp = Some(ts.to_string());
                            continue;
                        }
                    }

                    let line = content.to_string();

                    // Update dedup tracking for the current second.
                    if !ts.is_empty() {
                        let truncated = truncate_to_second(ts);
                        if dedup_second.as_deref() != Some(truncated.as_str()) {
                            // Crossed a second boundary — start a fresh dedup set.
                            dedup_set.clear();
                            dedup_second = Some(truncated);
                        }
                        dedup_set.insert(line.clone());
                        last_timestamp = Some(ts.to_string());
                    }

                    if let Some(parsed) = parse_output_line(&line) {
                        parsed_output = Some(parsed);
                    }

                    all_stdout.push(line.clone());

                    if let Some(ref cb) = log_callback {
                        cb(LogLine {
                            stream: LogStream::Stdout,
                            line,
                            timestamp: chrono::Utc::now(),
                        });
                    }
                }

                if !stream_broken {
                    // Clean EOF — container exited, stream ended naturally.
                    break;
                }

                // Stream broke — if the stop token is cancelled (pod exited), no point reconnecting.
                if stop_token.is_cancelled() {
                    break;
                }

                // We successfully opened a follow stream (Ok path) but it broke.
                // This includes both data-producing streams and idle-timeout disconnects
                // during quiet computation periods. Always reset the failure counter:
                // only actual connection failures (Err path below) should count toward
                // the reconnect limit.
                attempt = 0;
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to start log stream for pod {} (attempt {}): {:#}",
                    pod_name,
                    attempt,
                    e
                );
                if attempt == 0 {
                    all_stderr.push(format!("Failed to retrieve logs: {:#}", e));
                }
            }
        }

        // Stop reconnecting if the pod has exited or we've hit too many consecutive failures
        if stop_token.is_cancelled() || attempt >= MAX_LOG_RECONNECTS {
            break;
        }

        attempt += 1;
        let backoff_secs = std::cmp::min(1u64 << attempt.min(5), 30);
        tracing::info!(
            "Reconnecting log stream for pod {} (attempt {}, backoff {}s)",
            pod_name,
            attempt + 1,
            backoff_secs
        );
        // Sleep with cancellation awareness — stop waiting if the pod exits
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)) => {}
            _ = stop_token.cancelled() => {
                tracing::info!("Pod {} exited during reconnect backoff, stopping log stream", pod_name);
                break;
            }
        }
    }

    (all_stdout, all_stderr, parsed_output)
}

/// Split a timestamped log line into `(timestamp, content)`.
///
/// Kubernetes log lines with `timestamps: true` are formatted as:
/// `"2006-01-02T15:04:05.999999999Z <content>"`.
///
/// Returns `("", line)` when no space separator is found (malformed line).
fn split_timestamp_line(line: &str) -> (&str, &str) {
    if let Some(space_pos) = line.find(' ') {
        (&line[..space_pos], &line[space_pos + 1..])
    } else {
        ("", line)
    }
}

/// Truncate an RFC 3339 timestamp to second precision for dedup grouping.
///
/// `"2026-03-18T18:16:07.740962643Z"` → `"2026-03-18T18:16:07"`
///
/// The kube-core library uses second precision for `since_time`, so all lines
/// within the same second may be replayed on reconnect.
fn truncate_to_second(ts: &str) -> String {
    if let Some(dot_pos) = ts.find('.') {
        ts[..dot_pos].to_string()
    } else if let Some(stripped) = ts.strip_suffix('Z') {
        stripped.to_string()
    } else {
        ts.to_string()
    }
}

/// Parse a Kubernetes log timestamp string into a `k8s_openapi::jiff::Timestamp` for `LogParams::since_time`.
fn parse_k8s_timestamp(ts: &str) -> Option<k8s_openapi::jiff::Timestamp> {
    ts.parse::<k8s_openapi::jiff::Timestamp>().ok()
}

/// kube 3's per-read timeout on API responses, which kube 4 no longer sets.
const KUBE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(295);

/// `Client::try_default()` with the client defaults of kube 3, which this runner
/// was written against. kube 4 dropped the 295 s read timeout (without it a
/// stalled `pods.get` in the status poll hangs the step instead of failing it,
/// and a follow log stream quiet for 295 s is no longer dropped and reconnected)
/// and retries every request, the pod `create` included, up to 15 times with
/// exponential backoff on 429/503/504.
async fn kube_client() -> Result<Client, kube::Error> {
    let mut config = kube::Config::infer()
        .await
        .map_err(kube::Error::InferConfig)?;
    config.read_timeout = Some(KUBE_READ_TIMEOUT);
    config.default_retry = false;
    Client::try_from(config)
}

/// The pod this worker created. Another UID under its name is the pod of another
/// attempt (an older server gives both the same name): never read its status as ours.
pub(crate) async fn get_own_pod(pods: &Api<Pod>, name: &str, uid: Option<&str>) -> Result<Pod> {
    let pod = pods.get(name).await.context("Failed to get pod status")?;
    if uid.is_some() && pod.metadata.uid.as_deref() != uid {
        bail!("Pod {name} was replaced by the pod of another attempt");
    }
    Ok(pod)
}

#[async_trait]
impl Runner for KubeRunner {
    async fn execute(
        &self,
        config: RunConfig,
        log_callback: Option<LogCallback>,
        cancel_token: CancellationToken,
    ) -> Result<RunResult> {
        let client = kube_client()
            .await
            .context("Failed to create Kubernetes client")?;

        let workspace_name = Self::workspace_from_config(&config);
        let task_name = config
            .env
            .get("STROEM_TASK_NAME")
            .cloned()
            .unwrap_or_default();
        let (job_id, step_name, attempt) = match &config.claim {
            Some(c) => (c.job_id.clone(), c.step_name.clone(), c.attempt),
            None => ("unknown".to_string(), "step".to_string(), None),
        };

        let pod_name = Self::pod_name(&job_id, &step_name, &task_name, attempt);
        let labels = Self::step_labels(&job_id, &task_name, &step_name);

        let mut pod_spec = self
            .build_pod_spec(&pod_name, &config, &workspace_name, labels)
            .context("Failed to build pod spec")?;
        if let Some(claim) = &config.claim {
            stamp_identity(&mut pod_spec, claim);
        }

        // Use namespace from pod spec (set via manifest override) or fall back to configured default
        let ns = pod_spec
            .metadata
            .namespace
            .as_deref()
            .unwrap_or(&self.namespace);
        let pods: Api<Pod> = Api::namespaced(client, ns);

        // Create the pod
        tracing::info!("Creating pod: {} in namespace: {}", pod_name, ns);
        let log = |line: String| {
            tracing::info!("{line}");
            if let Some(cb) = &log_callback {
                cb(LogLine {
                    stream: LogStream::Stderr,
                    line,
                    timestamp: chrono::Utc::now(),
                });
            }
        };
        let created = create_pod(
            &pods,
            &pod_spec,
            config.claim.as_ref(),
            ReplaceTiming::default(),
            &cancel_token,
            &log,
        )
        .await?;
        // The name as created: a manifest's `metadata.name` replaces the generated one.
        let (pod_name, own_uid, delete_own) = match created {
            Created::Pod(pod) => {
                let delete_own = delete_only(pod.metadata.uid.as_deref(), pod.spec.as_ref());
                let name = pod.metadata.name.unwrap_or(pod_name);
                (name, pod.metadata.uid, delete_own)
            }
            Created::Cancelled => {
                return Ok(RunResult {
                    exit_code: -1,
                    stdout: String::new(),
                    stderr: "Job cancelled".to_string(),
                    output: None,
                })
            }
        };

        // Phase 1: Wait for step container to start or pod to reach terminal state.
        // We need the container to be Running before we can start a follow log stream.
        let mut exit_code = -1i32;
        let mut pod_terminal = false;
        let mut backoff_first_seen: Option<std::time::Instant> = None;
        let mut pending_first_seen: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    tracing::info!("Cancellation requested, deleting pod {}", pod_name);
                    if let Err(e) = pods.delete(&pod_name, &delete_own).await {
                        tracing::warn!("Failed to delete pod {} on cancel: {:#}", pod_name, e);
                    }
                    return Ok(RunResult {
                        exit_code: -1,
                        stdout: String::new(),
                        stderr: "Job cancelled".to_string(),
                        output: None,
                    });
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
            }

            let pod = get_own_pod(&pods, &pod_name, own_uid.as_deref()).await?;

            match classify_pod_status(&pod) {
                Some(PodPhaseStatus::Succeeded) => {
                    exit_code = 0;
                    pod_terminal = true;
                    break;
                }
                Some(PodPhaseStatus::Failed {
                    exit_code: code,
                    reason,
                }) => {
                    exit_code = code;
                    if let Some(ref reason) = reason {
                        if let Some(ref cb) = log_callback {
                            let _ = cb(LogLine {
                                stream: LogStream::Stderr,
                                line: format!(
                                    "Container terminated: {} (exit code {})",
                                    reason, code
                                ),
                                timestamp: chrono::Utc::now(),
                            });
                        }
                    }
                    pod_terminal = true;
                    break;
                }
                Some(PodPhaseStatus::Running) => {
                    tracing::debug!("Pod {} is Running, starting live log stream", pod_name);
                    break;
                }
                Some(PodPhaseStatus::WaitingError { reason, message }) => {
                    pending_first_seen = None;
                    if TERMINAL_WAITING_REASONS.contains(&reason.as_str()) {
                        // Immediate terminal errors — no point waiting
                        tracing::error!(
                            "Pod {} has terminal container error: {} — {}",
                            pod_name,
                            reason,
                            message
                        );
                        if let Some(ref cb) = log_callback {
                            let _ = cb(LogLine {
                                stream: LogStream::Stderr,
                                line: format!("Container error: {} — {}", reason, message),
                                timestamp: chrono::Utc::now(),
                            });
                        }
                        exit_code = 1;
                        pod_terminal = true;
                        break;
                    }
                    // Backoff errors — wait up to BACKOFF_TIMEOUT_SECS
                    let first_seen = backoff_first_seen.get_or_insert_with(std::time::Instant::now);
                    let elapsed = first_seen.elapsed().as_secs();
                    if elapsed >= BACKOFF_TIMEOUT_SECS {
                        tracing::error!(
                            "Pod {} stuck in {} for {}s, giving up: {}",
                            pod_name,
                            reason,
                            elapsed,
                            message
                        );
                        if let Some(ref cb) = log_callback {
                            let _ = cb(LogLine {
                                stream: LogStream::Stderr,
                                line: format!(
                                    "Container error: {} after {}s — {}",
                                    reason, elapsed, message
                                ),
                                timestamp: chrono::Utc::now(),
                            });
                        }
                        exit_code = 1;
                        pod_terminal = true;
                        break;
                    }
                    tracing::warn!(
                        "Pod {} waiting: {} ({}s elapsed) — {}",
                        pod_name,
                        reason,
                        elapsed,
                        message
                    );
                }
                Some(PodPhaseStatus::Pending) => {
                    backoff_first_seen = None; // Reset if no longer in error state
                    let first_seen = pending_first_seen.get_or_insert_with(std::time::Instant::now);
                    let elapsed = first_seen.elapsed().as_secs();
                    if elapsed >= PENDING_TIMEOUT_SECS {
                        tracing::error!(
                            "Pod {} stuck in Pending for {}s, giving up",
                            pod_name,
                            elapsed,
                        );
                        if let Some(ref cb) = log_callback {
                            let _ = cb(LogLine {
                                stream: LogStream::Stderr,
                                line: format!(
                                    "Pod stuck in Pending state for {}s (check events for details: \
                                     missing volumes, unschedulable, etc.)",
                                    elapsed
                                ),
                                timestamp: chrono::Utc::now(),
                            });
                        }
                        exit_code = 1;
                        pod_terminal = true;
                        break;
                    }
                    tracing::debug!("Pod {} is Pending ({}s)", pod_name, elapsed);
                }
                Some(PodPhaseStatus::Unknown(ref phase)) => {
                    tracing::warn!("Pod {} in unexpected phase: {}", pod_name, phase);
                }
                None => {
                    tracing::debug!("Pod {} has no phase yet", pod_name);
                }
            }
        }

        // Phase 2: Stream logs — live (follow) if container is running, or post-mortem if already terminal.
        let log_callback = log_callback.map(Arc::new);
        let mut stdout_lines = Vec::new();
        let mut stderr_lines = Vec::new();
        let mut parsed_output = None;

        if pod_terminal {
            // Pod reached terminal state before Running (e.g. init container failure).
            // Fetch logs without follow — same as previous behavior for this edge case.
            let log_params = LogParams {
                container: Some("step".to_string()),
                ..Default::default()
            };
            match pods.log_stream(&pod_name, &log_params).await {
                Ok(stream) => {
                    let (stdout, stderr, output) = drain_log_stream(stream, &log_callback).await;
                    stdout_lines = stdout;
                    stderr_lines = stderr;
                    parsed_output = output;
                }
                Err(e) => {
                    tracing::warn!("Failed to stream pod logs: {:#}", e);
                    stderr_lines.push(format!("Failed to retrieve logs: {:#}", e));
                }
            }
        } else {
            // Container is running — stream logs live while polling for terminal state.
            // The follow stream ends naturally when the container exits.
            // On stream errors (network hiccups, API server timeouts), reconnect
            // using `since_time` to resume from the last received log timestamp.
            let pods_log = pods.clone();
            let pod_name_log = pod_name.clone();
            let log_cb = log_callback.clone();
            // The log_stop token is cancelled when the poll loop detects pod termination,
            // telling the reconnect loop to stop retrying and exit.
            let log_stop = CancellationToken::new();
            let log_stop_clone = log_stop.clone();
            let log_task = tokio::spawn(async move {
                stream_logs_with_reconnect(&pods_log, &pod_name_log, &log_cb, log_stop_clone).await
            });
            let log_abort = log_task.abort_handle();

            // Poll for terminal state concurrently while logs stream.
            // Use explicit match instead of ? to ensure cleanup on error.
            let poll_error: Option<anyhow::Error> = loop {
                tokio::select! {
                    _ = cancel_token.cancelled() => {
                        tracing::info!("Cancellation requested, deleting pod {}", pod_name);
                        log_abort.abort();
                        if let Err(e) = pods.delete(&pod_name, &delete_own).await {
                            tracing::warn!("Failed to delete pod {} on cancel: {:#}", pod_name, e);
                        }
                        return Ok(RunResult {
                            exit_code: -1,
                            stdout: String::new(),
                            stderr: "Job cancelled".to_string(),
                            output: None,
                        });
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                }

                let pod = match get_own_pod(&pods, &pod_name, own_uid.as_deref()).await {
                    Ok(p) => p,
                    Err(e) => {
                        log_abort.abort();
                        break Some(e);
                    }
                };

                match classify_pod_status(&pod) {
                    Some(PodPhaseStatus::Succeeded) => {
                        exit_code = 0;
                        break None;
                    }
                    Some(PodPhaseStatus::Failed {
                        exit_code: code,
                        reason,
                    }) => {
                        exit_code = code;
                        if let Some(ref reason) = reason {
                            stderr_lines.push(format!(
                                "Container terminated: {} (exit code {})",
                                reason, code
                            ));
                        }
                        break None;
                    }
                    Some(PodPhaseStatus::WaitingError { reason, message }) => {
                        tracing::error!(
                            "Pod {} has container error during log streaming: {} — {}",
                            pod_name,
                            reason,
                            message
                        );
                        exit_code = 1;
                        break None;
                    }
                    Some(PodPhaseStatus::Unknown(ref phase)) => {
                        tracing::warn!("Pod {} in unexpected phase: {}", pod_name, phase);
                    }
                    _ => {
                        tracing::debug!("Pod {} still running", pod_name);
                    }
                }
            };

            // Signal the log reconnect loop that the pod has exited — it should stop
            // retrying and drain any remaining buffered lines.
            log_stop.cancel();

            // Wait for log stream to finish draining (with timeout as safety net).
            match tokio::time::timeout(std::time::Duration::from_secs(10), log_task).await {
                Ok(Ok((stdout, stderr, output))) => {
                    stdout_lines = stdout;
                    // Extend rather than overwrite: preserve any "Container terminated: ..."
                    // messages pushed by the poll loop before the log task finished.
                    stderr_lines.extend(stderr);
                    parsed_output = output;
                }
                Ok(Err(e)) => {
                    tracing::warn!("Log streaming task failed: {:#}", e);
                }
                Err(_) => {
                    log_abort.abort();
                    tracing::warn!(
                        "Timed out waiting for log stream to drain for pod {}",
                        pod_name
                    );
                }
            }

            // Always clean up the pod before propagating any poll error.
            if let Err(e) = pods.delete(&pod_name, &delete_own).await {
                tracing::warn!("Failed to delete pod {}: {:#}", pod_name, e);
            }

            if let Some(err) = poll_error {
                return Err(err);
            }

            return Ok(RunResult {
                exit_code,
                stdout: stdout_lines.join("\n"),
                stderr: stderr_lines.join("\n"),
                output: parsed_output,
            });
        }

        // Phase 3: Cleanup — delete pod and return result (post-mortem path only).
        if let Err(e) = pods.delete(&pod_name, &delete_own).await {
            tracing::warn!("Failed to delete pod {}: {:#}", pod_name, e);
        }

        Ok(RunResult {
            exit_code,
            stdout: stdout_lines.join("\n"),
            stderr: stderr_lines.join("\n"),
            output: parsed_output,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pod_replace::{ATTEMPT_ANNOTATION, STEP_NAME_ANNOTATION};
    use crate::traits::StepClaim;

    /// Kubernetes label-value rule: empty, or at most 63 chars of `[-A-Za-z0-9_.]`
    /// starting and ending with an alphanumeric.
    fn is_valid_label_value(v: &str) -> bool {
        v.is_empty()
            || (v.len() <= 63
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                && v.starts_with(|c: char| c.is_ascii_alphanumeric())
                && v.ends_with(|c: char| c.is_ascii_alphanumeric()))
    }

    /// DNS-1123 label rule for pod names: 1-63 chars of `[a-z0-9-]`,
    /// starting and ending with an alphanumeric.
    fn is_valid_dns1123_label(v: &str) -> bool {
        !v.is_empty()
            && v.len() <= 63
            && v.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && !v.starts_with('-')
            && !v.ends_with('-')
    }

    #[test]
    fn test_step_labels_for_each_instance_are_valid() {
        // Regression: prod job 64cbab91 — the raw instance name "ml-impressions[0]"
        // went into the `stroem.io/step` label and the API server rejected the pod (422).
        let labels = KubeRunner::step_labels(
            "64cbab91-b444-4690-9b2c-9832263971bc",
            "backfill",
            "ml-impressions[0]",
        );
        for (key, value) in &labels {
            assert!(
                is_valid_label_value(value),
                "label {key}={value:?} is not a valid Kubernetes label value"
            );
        }
        assert_eq!(labels["stroem.io/step"], "ml-impressions-0");
        assert_eq!(
            labels["stroem.io/job-id"],
            "64cbab91-b444-4690-9b2c-9832263971bc"
        );
        assert_eq!(labels["stroem.io/task"], "backfill");
        assert_eq!(labels["app"], "stroem-step");
    }

    #[test]
    fn test_step_labels_long_names_are_capped() {
        let long = "x".repeat(100);
        let labels = KubeRunner::step_labels("12345678", &long, &format!("{long}[12]"));
        for (key, value) in &labels {
            assert!(
                is_valid_label_value(value),
                "label {key}={value:?} is not a valid Kubernetes label value"
            );
        }
    }

    #[test]
    fn test_step_labels_task_sanitizing_to_empty_is_omitted() {
        let labels = KubeRunner::step_labels("12345678", "!@#$", "deploy");
        assert!(!labels.contains_key("stroem.io/task"));
    }

    #[test]
    fn test_sanitize_label_value_keeps_valid_values_unchanged() {
        // A value that was already valid must not change — existing selectors keep working.
        for v in ["deploy", "Deploy_API.v2-step", "a", "123"] {
            assert_eq!(KubeRunner::sanitize_label_value(v), v);
        }
    }

    #[test]
    fn test_sanitize_label_value_edge_cases() {
        assert_eq!(KubeRunner::sanitize_label_value("step[0]"), "step-0");
        assert_eq!(KubeRunner::sanitize_label_value("[0]"), "0");
        assert_eq!(KubeRunner::sanitize_label_value("_.-step-._"), "step");
        assert_eq!(KubeRunner::sanitize_label_value("dëploy"), "d-ploy");
        assert_eq!(KubeRunner::sanitize_label_value("!@#$"), "");
        assert_eq!(KubeRunner::sanitize_label_value(""), "");
        // Truncation must not leave a trailing non-alphanumeric.
        let v = KubeRunner::sanitize_label_value(&format!("{}-{}", "a".repeat(62), "b"));
        assert_eq!(v, "a".repeat(62));
        assert!(is_valid_label_value(&v));
    }

    fn claim(step: &str, attempt: Option<u32>) -> StepClaim {
        StepClaim {
            job_id: "64cbab91-b444".to_string(),
            step_name: step.to_string(),
            attempt,
        }
    }

    #[test]
    fn test_pod_name_first_attempt_keeps_its_name() {
        for step in ["deploy", &"s".repeat(80)] {
            assert_eq!(
                KubeRunner::pod_name("64cbab91-b444", step, "task", Some(0)),
                KubeRunner::pod_name("64cbab91-b444", step, "task", None),
            );
        }
    }

    #[test]
    fn test_pod_name_carries_the_attempt() {
        let name = KubeRunner::pod_name("64cbab91-b444", "deploy", "task", Some(2));
        assert!(
            name.starts_with("stroem-64cbab91-task-deploy-r2-"),
            "{name}"
        );
    }

    #[test]
    fn test_pod_name_attempts_and_instances_stay_distinct_and_short() {
        let mut seen = HashSet::new();
        for step in ["x[0]".to_string(), "x-0".to_string(), "x-0-r1".to_string()]
            .into_iter()
            .chain((10..13).map(|i| format!("{}[{i}]", "long-step-".repeat(8))))
        {
            for attempt in [1, 2, 11, u32::MAX] {
                let name = KubeRunner::pod_name("64cbab91-b444", &step, "task", Some(attempt));
                assert!(is_valid_dns1123_label(&name), "{name}");
                assert!(name.contains(&format!("-r{attempt}-")), "{name}");
                assert!(seen.insert(name.clone()), "duplicate {name}");
            }
        }
    }

    #[test]
    fn test_pod_name_retry_differs_from_a_step_named_like_it() {
        assert_ne!(
            KubeRunner::pod_name("64cbab91-b444", "x", "task", Some(1)),
            KubeRunner::pod_name("64cbab91-b444", "x-r1", "task", Some(0)),
        );
    }

    #[test]
    fn test_annotate_step_name_keeps_raw_name_and_manifest_annotations() {
        let mut pod = Pod::default();
        pod.metadata.annotations = Some(
            [("team".to_string(), "data".to_string())]
                .into_iter()
                .collect(),
        );
        stamp_identity(&mut pod, &claim("ml-impressions[0]", None));
        let annotations = pod.metadata.annotations.unwrap();
        assert_eq!(annotations[STEP_NAME_ANNOTATION], "ml-impressions[0]");
        assert_eq!(annotations["team"], "data");
    }

    #[test]
    fn test_pod_name_for_each_instances_with_long_names_stay_distinct() {
        // Truncation cuts the END of the name, which is where the instance index lives:
        // without a disambiguating suffix `[10]` and `[11]` became the same pod name.
        let task = "ai-traffic-model-historical-backfill";
        let a = KubeRunner::pod_name("64cbab91-b444", "ml-traffic-impressions[10]", task, None);
        let b = KubeRunner::pod_name("64cbab91-b444", "ml-traffic-impressions[11]", task, None);
        assert_ne!(a, b);
        for name in [&a, &b] {
            assert!(is_valid_dns1123_label(name), "invalid pod name {name:?}");
            assert!(name.starts_with("stroem-64cbab91-"));
        }
        // Deterministic for the same inputs.
        assert_eq!(
            a,
            KubeRunner::pod_name("64cbab91-b444", "ml-traffic-impressions[10]", task, None)
        );
    }

    #[test]
    fn test_pod_name_step_sanitizing_to_empty_has_no_trailing_dash() {
        for step in ["", "[]", "!@#$"] {
            let name = KubeRunner::pod_name("12345678", step, "task", None);
            assert_eq!(name, "stroem-12345678-task", "step {step:?}");
        }
    }

    #[test]
    fn test_pod_name_63_64_char_boundary() {
        // "stroem-12345678-" is 16 chars and "t-" another 2: a 45-char step makes 63.
        let at_limit = KubeRunner::pod_name("12345678", &"s".repeat(45), "t", None);
        assert_eq!(at_limit.len(), 63);
        assert_eq!(at_limit, format!("stroem-12345678-t-{}", "s".repeat(45)));

        let over = KubeRunner::pod_name("12345678", &"s".repeat(46), "t", None);
        assert!(is_valid_dns1123_label(&over), "invalid pod name {over:?}");
        assert!(over.len() <= 63);
        assert_ne!(over, at_limit);
    }

    #[test]
    fn test_pod_name_hash_head_cut_on_dash_stays_valid() {
        // "stroem-12345678-" (16) + a 37-char task puts the task/step '-' at the
        // 54th char, exactly where the head is cut before the 9-char hash suffix.
        let task = "a".repeat(37);
        let name = KubeRunner::pod_name("12345678", &"b".repeat(20), &task, None);
        assert!(is_valid_dns1123_label(&name), "invalid pod name {name:?}");
        assert!(!name.contains("--"), "double dash in {name:?}");
    }

    #[test]
    fn test_sanitize_label_value_keeps_63_char_value() {
        let v63 = format!("A{}Z9", "b_c.-".repeat(12));
        assert_eq!(v63.len(), 63);
        assert_eq!(KubeRunner::sanitize_label_value(&v63), v63);
    }

    #[test]
    fn test_step_name_annotation_survives_manifest_merge() {
        // The annotation is added after manifest overrides are merged: a manifest's own
        // annotations are kept, and Strøm's key wins over a manifest value for it.
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({
            "metadata": {
                "annotations": {
                    "team": "data",
                    STEP_NAME_ANNOTATION: "spoofed",
                    ATTEMPT_ANNOTATION: "7",
                },
                "labels": { JOB_ID_LABEL: "spoofed", "team": "data" }
            }
        })));
        let labels = KubeRunner::step_labels("12345678", "task", "ml-impressions[0]");
        let mut pod = runner
            .build_pod_spec("test-pod", &config, "default", labels)
            .unwrap();
        stamp_identity(&mut pod, &claim("ml-impressions[0]", None));

        let annotations = pod.metadata.annotations.clone().unwrap();
        assert_eq!(annotations[STEP_NAME_ANNOTATION], "ml-impressions[0]");
        assert_eq!(annotations["team"], "data");
        assert!(!annotations.contains_key(ATTEMPT_ANNOTATION));
        let labels = pod.metadata.labels.clone().unwrap();
        assert_eq!(labels["stroem.io/step"], "ml-impressions-0");
        assert_eq!(labels[JOB_ID_LABEL], "64cbab91-b444");
        assert_eq!(labels["team"], "data");

        stamp_identity(&mut pod, &claim("ml-impressions[0]", Some(1)));
        assert_eq!(pod.metadata.annotations.unwrap()[ATTEMPT_ANNOTATION], "1");
    }

    #[test]
    fn test_pod_name_for_each_instance_short_name_unchanged() {
        let name = KubeRunner::pod_name("64cbab91-b444", "ml-impressions[0]", "backfill", None);
        assert_eq!(name, "stroem-64cbab91-backfill-ml-impressions-0");
    }

    #[test]
    fn test_pod_name_with_task() {
        // Format: stroem-{job_short}-{task}-{step}
        let name = KubeRunner::pod_name("abcdef12-3456-7890", "my-step-name", "deploy-api", None);
        assert_eq!(name, "stroem-abcdef12-deploy-api-my-step-name");
        assert!(name.len() <= 63);
    }

    #[test]
    fn test_pod_name_without_task() {
        // Format falls back to: stroem-{job_short}-{step}
        let name = KubeRunner::pod_name("abcdef12-3456-7890", "my-step-name", "", None);
        assert_eq!(name, "stroem-abcdef12-my-step-name");
        assert!(name.len() <= 63);
    }

    #[test]
    fn test_pod_name_sanitization() {
        let name = KubeRunner::pod_name("12345678", "Step With Spaces!", "My Task", None);
        assert_eq!(name, "stroem-12345678-my-task-step-with-spaces");
    }

    #[test]
    fn test_pod_name_truncation() {
        let long_step = "a".repeat(100);
        let name = KubeRunner::pod_name("12345678", &long_step, "my-task", None);
        assert!(name.len() <= 63);
        // job_short is placed early so it's never truncated
        assert!(name.starts_with("stroem-12345678-"));
    }

    #[test]
    fn test_pod_name_truncation_no_trailing_dash() {
        let step = format!("{}-x", "a".repeat(50));
        let name = KubeRunner::pod_name("12345678", &step, "task", None);
        assert!(name.len() <= 63);
        assert!(!name.ends_with('-'));
    }

    #[test]
    fn test_pod_name_truncation_preserves_job_short() {
        // Even with very long task + step, job_short is always present
        let long_task = "a".repeat(40);
        let long_step = "b".repeat(40);
        let name = KubeRunner::pod_name("abcd1234", &long_step, &long_task, None);
        assert!(name.len() <= 63);
        assert!(name.starts_with("stroem-abcd1234-"));
        assert!(!name.ends_with('-'));
    }

    #[test]
    fn test_pod_name_unicode_replaced_with_dash() {
        // Unicode chars like ë, â are not ASCII alphanumeric → replaced with dash
        let name = KubeRunner::pod_name("12345678", "step", "dëploy-tâsk", None);
        assert!(
            name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "Pod name contains non-ASCII characters: {}",
            name
        );
        // d-ploy-t-sk after sanitization (ë→-, â→-), then dash collapse
        assert_eq!(name, "stroem-12345678-d-ploy-t-sk-step");
    }

    #[test]
    fn test_pod_name_task_all_special_chars() {
        // Task that sanitizes entirely to empty → falls back to no-task format
        let name = KubeRunner::pod_name("12345678", "deploy", "!@#$", None);
        assert_eq!(name, "stroem-12345678-deploy");
    }

    #[test]
    fn test_pod_name_task_only_dashes() {
        // "---" → sanitize → trim → "" → no-task format
        let name = KubeRunner::pod_name("12345678", "build", "---", None);
        assert_eq!(name, "stroem-12345678-build");
    }

    #[test]
    fn test_pod_name_consecutive_dashes_collapsed() {
        // "my--task" after sanitization has consecutive dashes → collapsed
        let name = KubeRunner::pod_name("12345678", "step", "my--task", None);
        assert_eq!(name, "stroem-12345678-my-task-step");
    }

    #[test]
    fn test_pod_name_dot_separator_in_library_task() {
        // Library tasks use dot separator: "common.slack-notify" → "common-slack-notify"
        let name = KubeRunner::pod_name("12345678", "notify", "common.slack-notify", None);
        assert_eq!(name, "stroem-12345678-common-slack-notify-notify");
    }

    #[test]
    fn test_sanitize_k8s_name_basic() {
        assert_eq!(KubeRunner::sanitize_k8s_name("deploy-api"), "deploy-api");
        assert_eq!(KubeRunner::sanitize_k8s_name("My Task"), "my-task");
        assert_eq!(KubeRunner::sanitize_k8s_name(""), "");
    }

    #[test]
    fn test_sanitize_k8s_name_unicode() {
        // Non-ASCII alphanumeric chars are replaced with dash then trimmed
        assert_eq!(KubeRunner::sanitize_k8s_name("café"), "caf");
        assert_eq!(KubeRunner::sanitize_k8s_name("dëploy"), "d-ploy");
        assert_eq!(KubeRunner::sanitize_k8s_name("über-task"), "ber-task");
    }

    #[test]
    fn test_sanitize_k8s_name_collapses_dashes() {
        assert_eq!(KubeRunner::sanitize_k8s_name("a--b"), "a-b");
        assert_eq!(KubeRunner::sanitize_k8s_name("a!!!b"), "a-b");
        assert_eq!(KubeRunner::sanitize_k8s_name("---"), "");
    }

    #[test]
    fn test_sanitize_k8s_name_all_special() {
        assert_eq!(KubeRunner::sanitize_k8s_name("!@#$%"), "");
    }

    #[test]
    fn test_build_pod_spec() {
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());

        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env,
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("python:3.12".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let mut labels = HashMap::new();
        labels.insert("app".to_string(), "stroem-step".to_string());
        labels.insert("stroem.io/job-id".to_string(), "test-job".to_string());
        labels.insert("stroem.io/step".to_string(), "test-step".to_string());
        labels.insert("stroem.io/task".to_string(), "test-task".to_string());

        let pod = runner
            .build_pod_spec("test-pod", &config, "default", labels)
            .unwrap();

        // Verify metadata
        let metadata = pod.metadata;
        assert_eq!(metadata.name, Some("test-pod".to_string()));
        let labels = metadata.labels.unwrap();
        assert_eq!(labels.get("app"), Some(&"stroem-step".to_string()));
        assert_eq!(
            labels.get("stroem.io/job-id"),
            Some(&"test-job".to_string())
        );
        assert_eq!(labels.get("stroem.io/task"), Some(&"test-task".to_string()));

        // Verify spec
        let spec = pod.spec.unwrap();
        assert_eq!(spec.restart_policy, Some("Never".to_string()));

        // Verify init container
        let init_containers = spec.init_containers.unwrap();
        assert_eq!(init_containers.len(), 1);
        assert_eq!(init_containers[0].name, "workspace-init");
        assert_eq!(
            init_containers[0].image,
            Some("curlimages/curl:latest".to_string())
        );

        // Verify main container
        let containers = spec.containers;
        assert_eq!(containers.len(), 1);
        assert_eq!(containers[0].name, "step");
        assert_eq!(containers[0].image, Some("python:3.12".to_string()));
        assert_eq!(containers[0].working_dir, Some("/workspace".to_string()));

        // Verify volumes
        let volumes = spec.volumes.unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].name, "workspace");
    }

    #[test]
    fn test_build_pod_spec_no_workspace() {
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: Some("deploy --env production".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("company/deploy:v3".to_string()),
            runner_mode: RunnerMode::NoWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let mut labels = HashMap::new();
        labels.insert("app".to_string(), "stroem-step".to_string());

        let pod = runner
            .build_pod_spec("test-pod-nows", &config, "default", labels)
            .unwrap();

        let spec = pod.spec.unwrap();

        // No init containers in NoWorkspace mode
        assert!(
            spec.init_containers.is_none() || spec.init_containers.as_ref().unwrap().is_empty()
        );

        // No volumes
        assert!(spec.volumes.is_none() || spec.volumes.as_ref().unwrap().is_empty());

        // Main container uses the action image
        assert_eq!(containers_image(&spec.containers), "company/deploy:v3");

        // No workspace workdir
        assert!(spec.containers[0].working_dir.is_none());
    }

    #[test]
    fn test_build_pod_spec_no_workspace_with_entrypoint() {
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: None,
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("company/tool:latest".to_string()),
            runner_mode: RunnerMode::NoWorkspace,
            runner_image: None,
            entrypoint: Some(vec!["/app/run".to_string()]),
            command: Some(vec!["--verbose".to_string()]),
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let mut labels = HashMap::new();
        labels.insert("app".to_string(), "stroem-step".to_string());

        let pod = runner
            .build_pod_spec("test-pod-ep", &config, "default", labels)
            .unwrap();

        let spec = pod.spec.unwrap();
        let container = &spec.containers[0];

        // Entrypoint maps to command, command maps to args
        assert_eq!(container.command, Some(vec!["/app/run".to_string()]));
        assert_eq!(container.args, Some(vec!["--verbose".to_string()]));
    }

    fn containers_image(containers: &[k8s_openapi::api::core::v1::Container]) -> &str {
        containers[0].image.as_deref().unwrap_or("")
    }

    #[test]
    fn test_build_pod_spec_with_python_cmd() {
        // WithWorkspace mode: language=python, cmd set → the step container command
        // must use the interpreter detection chain, not a plain `sh -c <cmd>`.
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: Some("print('hello')".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "shell".to_string(),
            image: Some("python:3.12".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: Some("python".to_string()),
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let mut labels = HashMap::new();
        labels.insert("app".to_string(), "stroem-step".to_string());

        let pod = runner
            .build_pod_spec("test-pod-py-cmd", &config, "default", labels)
            .unwrap();

        let spec = pod.spec.unwrap();
        let step_container = &spec.containers[0];
        assert_eq!(step_container.name, "step");

        // The command must be the sh -c <heredoc> wrapper.
        let container_cmd = step_container
            .command
            .as_ref()
            .expect("command must be set");
        assert_eq!(container_cmd[0], "sh");
        assert_eq!(container_cmd[1], "-c");
        // Must use heredoc path, not plain `sh -c <cmd>`.
        assert!(
            container_cmd[2].contains("STROEM_EOF_"),
            "python cmd must use heredoc; got: {}",
            container_cmd[2]
        );
        assert!(
            container_cmd[2].contains("print('hello')"),
            "heredoc must embed the cmd content; got: {}",
            container_cmd[2]
        );
        // Must include interpreter detection
        assert!(
            container_cmd[2].contains("command -v uv")
                || container_cmd[2].contains("command -v python"),
            "must include interpreter detection; got: {}",
            container_cmd[2]
        );
    }

    #[test]
    fn test_build_pod_spec_no_workspace_with_python_cmd() {
        // NoWorkspace mode: language=python, cmd set → must also use
        // build_container_script_cmd (interpreter detection chain).
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: Some("print('hello from nows')".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("python:3.12".to_string()),
            runner_mode: RunnerMode::NoWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: Some("python".to_string()),
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let mut labels = HashMap::new();
        labels.insert("app".to_string(), "stroem-step".to_string());

        let pod = runner
            .build_pod_spec("test-pod-nows-py", &config, "default", labels)
            .unwrap();

        let spec = pod.spec.unwrap();

        // No init container in NoWorkspace mode
        assert!(
            spec.init_containers.is_none() || spec.init_containers.as_ref().unwrap().is_empty(),
            "NoWorkspace must have no init containers"
        );

        let step_container = &spec.containers[0];
        let container_cmd = step_container
            .command
            .as_ref()
            .expect("command must be set");
        assert_eq!(container_cmd[0], "sh");
        assert_eq!(container_cmd[1], "-c");
        // Must use heredoc (build_container_script_cmd path), not plain `sh -c <cmd>`.
        assert!(
            container_cmd[2].contains("STROEM_EOF_"),
            "python cmd in NoWorkspace must use heredoc; got: {}",
            container_cmd[2]
        );
        assert!(
            container_cmd[2].contains("print('hello from nows')"),
            "heredoc must embed the cmd content; got: {}",
            container_cmd[2]
        );
        // Must include interpreter detection
        assert!(
            container_cmd[2].contains("command -v uv")
                || container_cmd[2].contains("command -v python"),
            "must include interpreter detection; got: {}",
            container_cmd[2]
        );
    }

    #[test]
    fn test_state_volumes_present_when_state_dir_set() {
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: Some("/tmp/state".to_string()),
            state_out_dir: Some("/tmp/state-out".to_string()),
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let labels = HashMap::new();
        let pod = runner
            .build_pod_spec("test-state-pod", &config, "default", labels)
            .unwrap();

        let spec = pod.spec.unwrap();

        // Must have state-vol and state-out-vol in volumes
        let volumes = spec.volumes.unwrap();
        let vol_names: Vec<&str> = volumes.iter().map(|v| v.name.as_str()).collect();
        assert!(
            vol_names.contains(&"state-vol"),
            "state-vol must be in volumes, got: {:?}",
            vol_names
        );
        assert!(
            vol_names.contains(&"state-out-vol"),
            "state-out-vol must be in volumes, got: {:?}",
            vol_names
        );

        // Step container must have /state (readOnly) and /state-out mounts
        let step_container = spec
            .containers
            .iter()
            .find(|c| c.name == "step")
            .expect("step container must exist");
        let mounts = step_container
            .volume_mounts
            .as_ref()
            .expect("step container must have volume mounts");
        let mount_paths: Vec<(&str, bool)> = mounts
            .iter()
            .map(|m| (m.mount_path.as_str(), m.read_only.unwrap_or(false)))
            .collect();
        assert!(
            mount_paths.iter().any(|(p, ro)| *p == "/state" && *ro),
            "/state must be mounted read-only, mounts: {:?}",
            mount_paths
        );
        assert!(
            mount_paths.iter().any(|(p, ro)| *p == "/state-out" && !*ro),
            "/state-out must be mounted read-write, mounts: {:?}",
            mount_paths
        );
    }

    #[test]
    fn test_no_state_volumes_when_state_dir_none() {
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let labels = HashMap::new();
        let pod = runner
            .build_pod_spec("test-nostate-pod", &config, "default", labels)
            .unwrap();

        let spec = pod.spec.unwrap();

        // Only the workspace volume should be present — no state volumes
        let volumes = spec.volumes.unwrap_or_default();
        let vol_names: Vec<&str> = volumes.iter().map(|v| v.name.as_str()).collect();
        assert!(
            !vol_names.contains(&"state-vol"),
            "state-vol must NOT be present when state_dir is None, got: {:?}",
            vol_names
        );
        assert!(
            !vol_names.contains(&"state-out-vol"),
            "state-out-vol must NOT be present when state_dir is None, got: {:?}",
            vol_names
        );

        // Step container mounts must not include /state or /state-out
        let step_container = spec
            .containers
            .iter()
            .find(|c| c.name == "step")
            .expect("step container must exist");
        let mounts = step_container
            .volume_mounts
            .as_ref()
            .cloned()
            .unwrap_or_default();
        let mount_paths: Vec<&str> = mounts.iter().map(|m| m.mount_path.as_str()).collect();
        assert!(
            !mount_paths
                .iter()
                .any(|p| *p == "/state" || *p == "/state-out"),
            "No state mounts expected when state_dir is None, got: {:?}",
            mount_paths
        );
    }

    #[test]
    fn test_global_state_volumes_present_when_global_state_dir_set() {
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: Some("/tmp/global-state".to_string()),
            global_state_out_dir: Some("/tmp/global-state-out".to_string()),
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let labels = HashMap::new();
        let pod = runner
            .build_pod_spec("test-global-state-pod", &config, "default", labels)
            .unwrap();

        let spec = pod.spec.unwrap();

        // Must have global-state-vol and global-state-out-vol in volumes
        let volumes = spec.volumes.unwrap();
        let vol_names: Vec<&str> = volumes.iter().map(|v| v.name.as_str()).collect();
        assert!(
            vol_names.contains(&"global-state-vol"),
            "global-state-vol must be in volumes, got: {:?}",
            vol_names
        );
        assert!(
            vol_names.contains(&"global-state-out-vol"),
            "global-state-out-vol must be in volumes, got: {:?}",
            vol_names
        );

        // Step container must have /global-state (readOnly) and /global-state-out mounts
        let step_container = spec
            .containers
            .iter()
            .find(|c| c.name == "step")
            .expect("step container must exist");
        let mounts = step_container
            .volume_mounts
            .as_ref()
            .expect("step container must have volume mounts");
        let mount_paths: Vec<(&str, bool)> = mounts
            .iter()
            .map(|m| (m.mount_path.as_str(), m.read_only.unwrap_or(false)))
            .collect();
        assert!(
            mount_paths
                .iter()
                .any(|(p, ro)| *p == "/global-state" && *ro),
            "/global-state must be mounted read-only, mounts: {:?}",
            mount_paths
        );
        assert!(
            mount_paths
                .iter()
                .any(|(p, ro)| *p == "/global-state-out" && !*ro),
            "/global-state-out must be mounted read-write, mounts: {:?}",
            mount_paths
        );
    }

    #[test]
    fn test_no_global_state_volumes_when_global_state_dir_none() {
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let labels = HashMap::new();
        let pod = runner
            .build_pod_spec("test-no-global-state-pod", &config, "default", labels)
            .unwrap();

        let spec = pod.spec.unwrap();

        let volumes = spec.volumes.unwrap_or_default();
        let vol_names: Vec<&str> = volumes.iter().map(|v| v.name.as_str()).collect();
        assert!(
            !vol_names.contains(&"global-state-vol"),
            "global-state-vol must NOT be present when global_state_dir is None, got: {:?}",
            vol_names
        );
        assert!(
            !vol_names.contains(&"global-state-out-vol"),
            "global-state-out-vol must NOT be present when global_state_dir is None, got: {:?}",
            vol_names
        );
    }

    /// Integration test: requires a Kubernetes cluster.
    /// Run with: cargo test -p stroem-runner --features kubernetes -- --ignored test_kube_echo
    #[tokio::test]
    #[ignore]
    async fn test_kube_echo() {
        let runner = KubeRunner::new(
            "default".to_string(),
            "http://localhost:8080".to_string(),
            "test-token".to_string(),
        );

        let mut env = HashMap::new();
        env.insert("STROEM_JOB_ID".to_string(), "test12345678".to_string());
        env.insert("STROEM_STEP_NAME".to_string(), "echo-test".to_string());
        env.insert("STROEM_WORKSPACE".to_string(), "default".to_string());

        let config = RunConfig {
            cmd: Some("echo hello-from-kube".to_string()),
            script: None,
            env,
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let result = runner
            .execute(config, None, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("hello-from-kube"));
    }

    #[test]
    fn test_worker_token_in_env_not_command() {
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "super-secret-token".to_string(),
        );

        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let pod_json = runner.build_pod_json_with_workspace(
            "test-pod",
            &config,
            "default",
            &HashMap::new(),
            "alpine:latest",
            &[],
        );

        let init_container = &pod_json["spec"]["initContainers"][0];

        // Token must NOT appear in the command string
        let command = init_container["command"].to_string();
        assert!(
            !command.contains("super-secret-token"),
            "Worker token should not be embedded in command string, got: {}",
            command
        );
        // Command should reference the env var
        assert!(
            command.contains("$STROEM_WORKER_TOKEN"),
            "Command should reference $STROEM_WORKER_TOKEN env var"
        );

        // Token must be in the env array
        let env = init_container["env"]
            .as_array()
            .expect("env should be an array");
        let token_env = env
            .iter()
            .find(|e| e["name"] == "STROEM_WORKER_TOKEN")
            .expect("STROEM_WORKER_TOKEN env var should exist");
        assert_eq!(token_env["value"], "super-secret-token");
    }

    // --- workspace revision tests ---

    fn workspace_pod_config(revision: Option<&str>) -> RunConfig {
        RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "script".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: revision.map(str::to_string),
            claim: None,
            inputs: None,
        }
    }

    fn init_script(pod_json: &serde_json::Value) -> String {
        let command = pod_json["spec"]["initContainers"][0]["command"]
            .as_array()
            .expect("init container command should be an array");
        assert_eq!(command.len(), 3, "expected [sh, -c, script]: {command:?}");
        command[2].as_str().unwrap().to_string()
    }

    fn test_runner(server_url: &str) -> KubeRunner {
        KubeRunner::new(
            "stroem".to_string(),
            server_url.to_string(),
            "test-token".to_string(),
        )
    }

    #[test]
    fn test_init_container_fetches_the_steps_revision() {
        // prod 2026-10-12: `ref: beta` steps ran the workspace's live files
        // because the init container asked for the tarball without a revision.
        let runner = test_runner("http://stroem-server:8080");
        let config = workspace_pod_config(Some("aa285b06dd0276a9d4449d22c868ba7eaf63cc61"));

        let pod_json = runner.build_pod_json_with_workspace(
            "test-pod",
            &config,
            "jobs",
            &HashMap::new(),
            "alpine:latest",
            &[],
        );

        let script = init_script(&pod_json);
        assert!(
            script.contains(
                "http://stroem-server:8080/worker/workspace/jobs.tar.gz\
                 ?revision=aa285b06dd0276a9d4449d22c868ba7eaf63cc61"
            ),
            "init container must request the step's revision, got: {script}"
        );
    }

    #[test]
    fn test_init_container_without_revision_fetches_live_workspace() {
        // A server that predates revision pinning sends no revision: the pod
        // keeps fetching the live workspace, as before.
        let runner = test_runner("http://stroem-server:8080");
        let config = workspace_pod_config(None);

        let pod_json = runner.build_pod_json_with_workspace(
            "test-pod",
            &config,
            "jobs",
            &HashMap::new(),
            "alpine:latest",
            &[],
        );

        let script = init_script(&pod_json);
        assert!(
            script.contains("http://stroem-server:8080/worker/workspace/jobs.tar.gz"),
            "got: {script}"
        );
        assert!(!script.contains("revision="), "got: {script}");
    }

    #[test]
    fn test_workspace_tarball_url_encodes_revision() {
        let runner = test_runner("http://stroem-server:8080");
        assert_eq!(
            runner.workspace_tarball_url("jobs", Some("a b&c=d")),
            "http://stroem-server:8080/worker/workspace/jobs.tar.gz?revision=a+b%26c%3Dd"
        );
    }

    /// Builds a gzipped tarball holding `hello.txt`, the way the server
    /// serves a workspace.
    fn tiny_workspace_tarball(dir: &std::path::Path) -> Vec<u8> {
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("hello.txt"), "hi from the pinned revision").unwrap();
        let archive = dir.join("served.tar.gz");
        let status = std::process::Command::new("tar")
            .arg("czf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::read(&archive).unwrap()
    }

    /// Runs the init container's script on this host against `server_url`,
    /// with the archive and destination moved into `dir`.
    async fn run_init_script(
        server_url: &str,
        revision: &str,
        dir: &std::path::Path,
    ) -> std::process::ExitStatus {
        let runner = test_runner(server_url);
        let url = runner.workspace_tarball_url("jobs", Some(revision));
        let dest = dir.join("workspace");
        std::fs::create_dir_all(&dest).unwrap();
        let script = workspace_init_script(
            &url,
            dir.join("download.tar.gz").to_str().unwrap(),
            dest.to_str().unwrap(),
        );
        tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .env("STROEM_WORKER_TOKEN", "test-token")
            .status()
            .await
            .unwrap()
    }

    fn have_curl_and_tar() -> bool {
        which::which("curl").is_ok() && which::which("tar").is_ok()
    }

    #[tokio::test]
    async fn test_workspace_init_script_retries_unavailable_pin_then_extracts() {
        // A replica answers 503 + Retry-After while it loads a pinned
        // revision it has not cached yet (`serve_pinned_revision`).
        // Takes INIT_DOWNLOAD_RETRY_DELAY_SECS (5 s): curl really waits
        // before its retry. Do not drop the retry to make it faster.
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        if !have_curl_and_tar() {
            eprintln!("skipping: curl or tar not on PATH");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let body = tiny_workspace_tarball(tmp.path());
        let server = MockServer::start().await;
        let tarball = || {
            Mock::given(method("GET"))
                .and(path("/worker/workspace/jobs.tar.gz"))
                .and(query_param("revision", "abc123"))
                .and(header("Authorization", "Bearer test-token"))
        };
        tarball()
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "1"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        tarball()
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .expect(1)
            .mount(&server)
            .await;

        let status = run_init_script(&server.uri(), "abc123", tmp.path()).await;

        assert!(status.success(), "init script failed: {status}");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("workspace/hello.txt")).unwrap(),
            "hi from the pinned revision"
        );
    }

    #[tokio::test]
    async fn test_workspace_init_script_fails_when_revision_is_gone() {
        // A 404 (commit no longer on the remote) must fail the pod, never
        // fall back to other files.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        if !have_curl_and_tar() {
            eprintln!("skipping: curl or tar not on PATH");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/worker/workspace/jobs.tar.gz"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let status = run_init_script(&server.uri(), "abc123", tmp.path()).await;

        assert!(!status.success());
        assert_eq!(
            std::fs::read_dir(tmp.path().join("workspace"))
                .unwrap()
                .count(),
            0
        );
    }

    // --- input files: the `stroem-inputs-init` container ---

    use stroem_common::file_field::ClaimedInputFile;

    const INPUTS_JOB_ID: &str = "0b5f9d7e-3c1a-4a52-9e0f-6d2b8c4a1e77";
    const BODY_A: &str = "alpha,1\nalpha,2\n";
    const SHA_A: &str = "e28cbb28b8c963ca00251a1d80d9f2582b01a8423e251ffc2e4f364b41dc7e15";
    const BODY_B: &str = "beta report\n";
    const SHA_B: &str = "c1aaee0265db334affbea605e51d32f3b6ae55a679eab294a679c0d8725982e9";

    /// A plausible file ID (`file_` + 32 hex); IDs sort by `c`, so a glob over
    /// the inputs root lists them in a known order.
    fn file_id(c: char) -> String {
        let id = format!("file_{}", c.to_string().repeat(32));
        assert!(stroem_common::file_field::is_file_id(&id), "{id}");
        id
    }

    fn claimed(id: &str, name: &str, body: &str, sha256: &str) -> ClaimedInputFile {
        ClaimedInputFile {
            file_id: id.to_string(),
            safe_name: name.to_string(),
            size_bytes: body.len() as u64,
            sha256: sha256.to_string(),
        }
    }

    fn run_inputs_with(files: Vec<ClaimedInputFile>) -> RunInputs {
        RunInputs {
            job_id: INPUTS_JOB_ID.to_string(),
            host_dir: None,
            files,
        }
    }

    /// `data.csv` (file `a`) and `report.txt` (file `b`).
    fn two_inputs() -> RunInputs {
        run_inputs_with(vec![
            claimed(&file_id('a'), "data.csv", BODY_A, SHA_A),
            claimed(&file_id('b'), "report.txt", BODY_B, SHA_B),
        ])
    }

    fn inputs_pod_config(
        mode: RunnerMode,
        inputs: Option<RunInputs>,
        overrides: Option<serde_json::Value>,
    ) -> RunConfig {
        RunConfig {
            runner_mode: mode,
            inputs,
            ..make_pod_config(overrides)
        }
    }

    fn input_file_path(id: &str) -> String {
        format!("/worker/jobs/{INPUTS_JOB_ID}/input-files/{id}")
    }

    fn names<T>(items: &[T], name: impl Fn(&T) -> &str) -> Vec<String> {
        items.iter().map(|i| name(i).to_string()).collect()
    }

    fn assert_inputs_init_container(c: &k8s_openapi::api::core::v1::Container) {
        assert_eq!(c.name, INPUTS_INIT_CONTAINER);
        assert_eq!(c.image.as_deref(), Some(DEFAULT_INIT_IMAGE));
        assert_eq!(
            c.command.as_deref(),
            Some(
                &[
                    "sh".to_string(),
                    "-c".to_string(),
                    INPUTS_INIT_SCRIPT.to_string()
                ][..]
            )
        );
        let mounts = c.volume_mounts.as_ref().expect("init container mounts");
        assert_eq!(mounts.len(), 1, "{mounts:?}");
        assert_eq!(mounts[0].name, INPUTS_VOLUME);
        assert_eq!(mounts[0].mount_path, "/inputs");
        assert_ne!(
            mounts[0].read_only,
            Some(true),
            "init container writes the files"
        );
        let env_names = names(c.env.as_deref().unwrap_or_default(), |e| &e.name);
        assert_eq!(
            env_names,
            [
                "STROEM_WORKER_TOKEN",
                "STROEM_INPUTS_ROOT",
                "STROEM_INPUT_COUNT",
                "STROEM_INPUT_0_ID",
                "STROEM_INPUT_0_NAME",
                "STROEM_INPUT_0_URL",
                "STROEM_INPUT_0_SIZE",
                "STROEM_INPUT_0_SHA256",
                "STROEM_INPUT_1_ID",
                "STROEM_INPUT_1_NAME",
                "STROEM_INPUT_1_URL",
                "STROEM_INPUT_1_SIZE",
                "STROEM_INPUT_1_SHA256",
            ]
        );
    }

    fn step_container(
        containers: &[k8s_openapi::api::core::v1::Container],
    ) -> &k8s_openapi::api::core::v1::Container {
        containers
            .iter()
            .find(|c| c.name == "step")
            .expect("step container")
    }

    fn assert_step_mounts_inputs_read_only(containers: &[k8s_openapi::api::core::v1::Container]) {
        let mounts = step_container(containers)
            .volume_mounts
            .as_ref()
            .expect("step mounts");
        let inputs: Vec<_> = mounts.iter().filter(|m| m.name == INPUTS_VOLUME).collect();
        assert_eq!(inputs.len(), 1, "{mounts:?}");
        assert_eq!(inputs[0].mount_path, "/inputs");
        assert_eq!(inputs[0].read_only, Some(true));
    }

    #[test]
    fn inputs_init_added_with_workspace() {
        let config = inputs_pod_config(RunnerMode::WithWorkspace, Some(two_inputs()), None);
        let pod = make_runner()
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();

        let init = spec.init_containers.unwrap();
        assert_eq!(
            names(&init, |c| &c.name),
            ["workspace-init", INPUTS_INIT_CONTAINER]
        );
        assert_inputs_init_container(&init[1]);

        let volumes = spec.volumes.unwrap();
        assert_eq!(names(&volumes, |v| &v.name), ["workspace", INPUTS_VOLUME]);
        assert!(volumes[1].empty_dir.is_some(), "{:?}", volumes[1]);

        assert_step_mounts_inputs_read_only(&spec.containers);
        // The workspace mount is untouched.
        assert!(step_container(&spec.containers)
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .any(|m| m.name == "workspace" && m.mount_path == "/workspace"));
    }

    #[test]
    fn inputs_init_added_no_workspace() {
        let config = inputs_pod_config(RunnerMode::NoWorkspace, Some(two_inputs()), None);
        let pod = make_runner()
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();

        let init = spec.init_containers.unwrap();
        assert_eq!(names(&init, |c| &c.name), [INPUTS_INIT_CONTAINER]);
        assert_inputs_init_container(&init[0]);

        let volumes = spec.volumes.unwrap();
        assert_eq!(names(&volumes, |v| &v.name), [INPUTS_VOLUME]);
        assert!(volumes[0].empty_dir.is_some(), "{:?}", volumes[0]);

        assert_step_mounts_inputs_read_only(&spec.containers);
        assert_eq!(
            step_container(&spec.containers)
                .volume_mounts
                .as_ref()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn no_inputs_no_init_container() {
        for inputs in [None, Some(run_inputs_with(vec![]))] {
            let with_ws = inputs_pod_config(RunnerMode::WithWorkspace, inputs.clone(), None);
            let spec = make_runner()
                .build_pod_spec("test-pod", &with_ws, "default", make_labels())
                .unwrap()
                .spec
                .unwrap();
            assert_eq!(
                names(&spec.init_containers.unwrap(), |c| &c.name),
                ["workspace-init"],
                "{inputs:?}"
            );
            assert_eq!(names(&spec.volumes.unwrap(), |v| &v.name), ["workspace"]);
            assert!(!step_container(&spec.containers)
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|m| m.name == INPUTS_VOLUME));

            let no_ws = inputs_pod_config(RunnerMode::NoWorkspace, inputs.clone(), None);
            let spec = make_runner()
                .build_pod_spec("test-pod", &no_ws, "default", make_labels())
                .unwrap()
                .spec
                .unwrap();
            assert!(
                spec.init_containers.as_ref().is_none_or(|c| c.is_empty()),
                "{inputs:?}"
            );
            assert!(spec.volumes.as_ref().is_none_or(|v| v.is_empty()));
            assert!(step_container(&spec.containers).volume_mounts.is_none());
        }
    }

    #[test]
    fn manifest_override_can_rewrite_inputs_init() {
        // F9: overrides merge named arrays by name, so a user can rewrite the
        // Strøm-added init container and volume (not validated, documented).
        let overrides = serde_json::json!({
            "spec": {
                "initContainers": [{
                    "name": INPUTS_INIT_CONTAINER,
                    "image": "registry.example/curl:8",
                }],
                "volumes": [{
                    "name": INPUTS_VOLUME,
                    "emptyDir": {"medium": "Memory"},
                }],
            }
        });
        let config = inputs_pod_config(
            RunnerMode::WithWorkspace,
            Some(two_inputs()),
            Some(overrides),
        );
        let spec = make_runner()
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap()
            .spec
            .unwrap();

        let init = spec.init_containers.unwrap();
        assert_eq!(
            names(&init, |c| &c.name),
            ["workspace-init", INPUTS_INIT_CONTAINER]
        );
        assert_eq!(init[0].image.as_deref(), Some(DEFAULT_INIT_IMAGE));
        assert_eq!(init[1].image.as_deref(), Some("registry.example/curl:8"));
        // Merged, not replaced: the script, env and mount stay.
        assert_eq!(init[1].command.as_ref().unwrap()[2], INPUTS_INIT_SCRIPT);
        assert_eq!(init[1].env.as_ref().unwrap().len(), 13);
        assert_eq!(
            init[1].volume_mounts.as_ref().unwrap()[0].name,
            INPUTS_VOLUME
        );

        let volumes = spec.volumes.unwrap();
        assert_eq!(names(&volumes, |v| &v.name), ["workspace", INPUTS_VOLUME]);
        assert_eq!(
            volumes[1].empty_dir.as_ref().unwrap().medium.as_deref(),
            Some("Memory")
        );
    }

    #[test]
    fn inputs_init_env_is_safe() {
        let runner = make_runner();
        let env = runner.inputs_init_env(&two_inputs());
        let pairs: Vec<(String, String)> = env
            .iter()
            .map(|e| {
                (
                    e["name"].as_str().unwrap().to_string(),
                    e["value"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let (a, b) = (file_id('a'), file_id('b'));
        let url = |id: &str| format!("http://stroem-server:8080{}", input_file_path(id));
        let expected: Vec<(String, String)> = [
            ("STROEM_WORKER_TOKEN", "test-token".to_string()),
            ("STROEM_INPUTS_ROOT", "/inputs".to_string()),
            ("STROEM_INPUT_COUNT", "2".to_string()),
            ("STROEM_INPUT_0_ID", a.clone()),
            ("STROEM_INPUT_0_NAME", "data.csv".to_string()),
            ("STROEM_INPUT_0_URL", url(&a)),
            ("STROEM_INPUT_0_SIZE", "16".to_string()),
            ("STROEM_INPUT_0_SHA256", SHA_A.to_string()),
            ("STROEM_INPUT_1_ID", b.clone()),
            ("STROEM_INPUT_1_NAME", "report.txt".to_string()),
            ("STROEM_INPUT_1_URL", url(&b)),
            ("STROEM_INPUT_1_SIZE", "12".to_string()),
            ("STROEM_INPUT_1_SHA256", SHA_B.to_string()),
        ]
        .into_iter()
        .map(|(n, v)| (n.to_string(), v))
        .collect();
        assert_eq!(pairs, expected);

        // Every value is plain text the script only ever quotes: `^[A-Za-z0-9._:/=?&%-]*$`.
        for (name, value) in &pairs {
            assert!(
                value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._:/=?&%-".contains(c)),
                "{name}={value}"
            );
        }

        // The pod runs the constant script: nothing of the files is in its text.
        let config = inputs_pod_config(RunnerMode::NoWorkspace, Some(two_inputs()), None);
        let pod_json = serde_json::to_value(
            runner
                .build_pod_spec("test-pod", &config, "default", make_labels())
                .unwrap(),
        )
        .unwrap();
        let script = pod_json["spec"]["initContainers"][0]["command"][2]
            .as_str()
            .unwrap();
        assert_eq!(script, INPUTS_INIT_SCRIPT);
        assert!(!script.contains(&a) && !script.contains("data.csv"));
    }

    #[test]
    fn input_file_url_trims_trailing_slash() {
        assert_eq!(
            test_runner("http://srv:8080/").input_file_url("job-1", "file_x"),
            "http://srv:8080/worker/jobs/job-1/input-files/file_x"
        );
        assert_eq!(
            test_runner("http://srv:8080").input_file_url("job-1", "file_x"),
            "http://srv:8080/worker/jobs/job-1/input-files/file_x"
        );
    }

    #[test]
    fn inputs_init_retry_policy_matches_workspace_init() {
        assert_eq!(INIT_DOWNLOAD_ATTEMPTS - 1, 11);
        assert_eq!(INIT_DOWNLOAD_RETRY_DELAY_SECS, 5);
        assert!(INPUTS_INIT_SCRIPT.contains("curl -sSf --retry 11 --retry-delay 5 "));
        assert!(INPUTS_INIT_SCRIPT.starts_with("set -eu\n"));
    }

    /// The bodies of the `$(…)` references in `text` that the kubelet would
    /// try to expand in a container `command` (`$((` arithmetic excluded):
    /// everything from `$(` to the first `)`.
    fn kubelet_refs(text: &str) -> Vec<&str> {
        let mut refs = Vec::new();
        let mut rest = text;
        while let Some(at) = rest.find("$(") {
            let after = &rest[at + 2..];
            if let Some(arith) = after.strip_prefix('(') {
                rest = arith;
                continue;
            }
            let end = after.find(')').unwrap_or(after.len());
            refs.push(&after[..end]);
            rest = &after[end..];
        }
        refs
    }

    fn is_env_name(s: &str) -> bool {
        let mut chars = s.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    }

    #[test]
    fn kubelet_refs_finds_command_substitutions_only() {
        assert_eq!(
            kubelet_refs("a $(FOO) b $((i + 1)) c $(wc -c < \"$f\") ${BAR}"),
            vec!["FOO", "wc -c < \"$f\""]
        );
        assert!(is_env_name("STROEM_INPUT_0_ID") && is_env_name("_x"));
        assert!(!is_env_name("wc -c") && !is_env_name("0A") && !is_env_name(""));
    }

    /// The kubelet expands `$(NAME)` in a container `command` when `NAME` is
    /// an env var of the container, and turns `$$` into `$`. The init
    /// script is the first `command` with `$(…)` and `$((…))`, so neither may
    /// appear in a form the kubelet would rewrite.
    #[test]
    fn inputs_init_script_survives_kubelet_expansion() {
        assert!(!INPUTS_INIT_SCRIPT.contains("$$"));
        let refs = kubelet_refs(INPUTS_INIT_SCRIPT);
        assert!(!refs.is_empty(), "the script has command substitutions");
        for body in refs {
            assert!(
                !is_env_name(body),
                "`$({body})` would be expanded by the kubelet"
            );
        }
    }

    // Executed: the script runs on this host against wiremock, and once in
    // the real init image (host tools differ from BusyBox).

    fn have_sh_curl_and_sha256sum() -> bool {
        ["sh", "curl", "sha256sum"]
            .iter()
            .all(|tool| which::which(tool).is_ok())
    }

    /// Runs `INPUTS_INIT_SCRIPT` on this host with `env` (from
    /// `inputs_init_env`), `STROEM_INPUTS_ROOT` moved to `root`. Returns the
    /// whole output so a test can tell WHICH check failed.
    async fn run_inputs_script(
        root: &std::path::Path,
        env: &[serde_json::Value],
    ) -> std::process::Output {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(INPUTS_INIT_SCRIPT);
        for e in env {
            let name = e["name"].as_str().unwrap();
            let value = if name == "STROEM_INPUTS_ROOT" {
                root.to_str().unwrap()
            } else {
                e["value"].as_str().unwrap()
            };
            cmd.env(name, value);
        }
        cmd.output().await.unwrap()
    }

    /// Serves `id` once, only with the worker token.
    async fn serve_input(
        server: &wiremock::MockServer,
        id: &str,
        response: wiremock::ResponseTemplate,
    ) {
        use wiremock::matchers::{header, method, path};
        wiremock::Mock::given(method("GET"))
            .and(path(input_file_path(id)))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    fn ok_body(body: &str) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_bytes(body.as_bytes().to_vec())
    }

    fn assert_failed_with(out: &std::process::Output, line: &str) {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "must fail; stderr: {stderr}");
        assert!(
            stderr.contains(line),
            "expected {line:?} in stderr: {stderr}"
        );
    }

    #[tokio::test]
    async fn inputs_script_downloads_and_verifies_from_empty_root() {
        if !have_sh_curl_and_sha256sum() {
            eprintln!("skipping: sh, curl or sha256sum not on PATH");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        let server = wiremock::MockServer::start().await;
        serve_input(&server, &file_id('a'), ok_body(BODY_A)).await;
        serve_input(&server, &file_id('b'), ok_body(BODY_B)).await;
        let env = test_runner(&server.uri()).inputs_init_env(&two_inputs());

        let out = run_inputs_script(root.path(), &env).await;

        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let read = |id: &str, name: &str| {
            std::fs::read_to_string(root.path().join(id).join(name)).unwrap()
        };
        assert_eq!(read(&file_id('a'), "data.csv"), BODY_A);
        assert_eq!(read(&file_id('b'), "report.txt"), BODY_B);
    }

    #[tokio::test]
    async fn inputs_script_size_mismatch_fails() {
        if !have_sh_curl_and_sha256sum() {
            eprintln!("skipping: sh, curl or sha256sum not on PATH");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let server = wiremock::MockServer::start().await;
        // One byte more than the claimed 16.
        serve_input(&server, &file_id('a'), ok_body("alpha,1\nalpha,22\n")).await;
        let inputs = run_inputs_with(vec![claimed(&file_id('a'), "data.csv", BODY_A, SHA_A)]);
        let env = test_runner(&server.uri()).inputs_init_env(&inputs);

        let out = run_inputs_script(root.path(), &env).await;

        assert_failed_with(
            &out,
            &format!("input file {}: size does not match", file_id('a')),
        );
    }

    #[tokio::test]
    async fn inputs_script_digest_mismatch_fails() {
        if !have_sh_curl_and_sha256sum() {
            eprintln!("skipping: sh, curl or sha256sum not on PATH");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let server = wiremock::MockServer::start().await;
        // Same 16 bytes long as BODY_A, other content.
        serve_input(&server, &file_id('a'), ok_body("alpha,1\nalpha,3\n")).await;
        let inputs = run_inputs_with(vec![claimed(&file_id('a'), "data.csv", BODY_A, SHA_A)]);
        let env = test_runner(&server.uri()).inputs_init_env(&inputs);

        let out = run_inputs_script(root.path(), &env).await;

        assert_failed_with(
            &out,
            &format!("input file {}: SHA-256 does not match", file_id('a')),
        );
    }

    #[tokio::test]
    async fn inputs_script_404_fails() {
        if !have_sh_curl_and_sha256sum() {
            eprintln!("skipping: sh, curl or sha256sum not on PATH");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let server = wiremock::MockServer::start().await;
        serve_input(&server, &file_id('a'), wiremock::ResponseTemplate::new(404)).await;
        let inputs = run_inputs_with(vec![claimed(&file_id('a'), "data.csv", BODY_A, SHA_A)]);
        let env = test_runner(&server.uri()).inputs_init_env(&inputs);

        let out = run_inputs_script(root.path(), &env).await;

        assert_failed_with(
            &out,
            &format!("input file {}: download failed", file_id('a')),
        );
    }

    #[tokio::test]
    async fn inputs_script_retries_503_then_succeeds() {
        // Takes INIT_DOWNLOAD_RETRY_DELAY_SECS (5 s): curl really waits
        // before its retry. Do not drop the retry to make it faster.
        use wiremock::matchers::{header, method, path};
        if !have_sh_curl_and_sha256sum() {
            eprintln!("skipping: sh, curl or sha256sum not on PATH");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path(input_file_path(&file_id('a'))))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(wiremock::ResponseTemplate::new(503).insert_header("Retry-After", "1"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        serve_input(&server, &file_id('a'), ok_body(BODY_A)).await;
        let inputs = run_inputs_with(vec![claimed(&file_id('a'), "data.csv", BODY_A, SHA_A)]);
        let env = test_runner(&server.uri()).inputs_init_env(&inputs);

        let out = run_inputs_script(root.path(), &env).await;

        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join(file_id('a')).join("data.csv")).unwrap(),
            BODY_A
        );
    }

    /// Runs the script in the real init image (`DEFAULT_INIT_IMAGE`, BusyBox
    /// `wc`/`sha256sum`), as its default non-root user, from a missing
    /// `/tmp/inputs`; on success it prints every downloaded file.
    async fn run_inputs_script_in_image(env: &[serde_json::Value]) -> std::process::Output {
        let mut cmd = tokio::process::Command::new("docker");
        cmd.args([
            "run",
            "--rm",
            "--add-host",
            "host.docker.internal:host-gateway",
        ]);
        for e in env {
            let name = e["name"].as_str().unwrap();
            let value = if name == "STROEM_INPUTS_ROOT" {
                "/tmp/inputs"
            } else {
                e["value"].as_str().unwrap()
            };
            cmd.arg("-e").arg(format!("{name}={value}"));
        }
        // A newline, not `&&`: `cat` runs only if the script did not exit,
        // and the script keeps its `set -e` (ignored left of `&&`).
        cmd.args(["--entrypoint", "sh", DEFAULT_INIT_IMAGE, "-c"])
            .arg(format!("{INPUTS_INIT_SCRIPT}\ncat /tmp/inputs/*/*"));
        cmd.output().await.unwrap()
    }

    fn docker_available() -> bool {
        std::process::Command::new("docker")
            .arg("info")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[tokio::test]
    async fn inputs_script_in_real_curl_image() {
        if !docker_available() {
            eprintln!("skipping: `docker info` failed (no Docker daemon)");
            return;
        }
        let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let server = wiremock::MockServer::builder()
            .listener(listener)
            .start()
            .await;
        let runner = test_runner(&format!(
            "http://host.docker.internal:{}",
            server.address().port()
        ));

        // Success: both files, each checked, then printed in ID order.
        serve_input(&server, &file_id('a'), ok_body(BODY_A)).await;
        serve_input(&server, &file_id('b'), ok_body(BODY_B)).await;
        let out = run_inputs_script_in_image(&runner.inputs_init_env(&two_inputs())).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "stderr: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{BODY_A}{BODY_B}")
        );
        eprintln!(
            "real image {DEFAULT_INIT_IMAGE}: success variant printed {:?}",
            String::from_utf8_lossy(&out.stdout)
        );

        // Size mismatch (one byte more), digest mismatch (same 16 bytes,
        // other content), 404: each exits non-zero with its own line, and
        // `cat` never runs.
        let failures = [
            ('c', ok_body("alpha,1\nalpha,22\n"), "size does not match"),
            ('d', ok_body("alpha,1\nalpha,3\n"), "SHA-256 does not match"),
            ('e', wiremock::ResponseTemplate::new(404), "download failed"),
        ];
        for (c, response, reason) in failures {
            let id = file_id(c);
            serve_input(&server, &id, response).await;
            let inputs = run_inputs_with(vec![claimed(&id, "data.csv", BODY_A, SHA_A)]);
            let out = run_inputs_script_in_image(&runner.inputs_init_env(&inputs)).await;
            assert_failed_with(&out, &format!("input file {id}: {reason}"));
            assert!(out.stdout.is_empty(), "{reason}");
            eprintln!(
                "real image {DEFAULT_INIT_IMAGE}, {reason}: {} / {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }

    // --- script file handling tests ---

    #[test]
    fn test_build_pod_json_with_workspace_python_script() {
        // Non-shell script files must invoke the correct interpreter, not sh -c <path>.
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: None,
            script: Some("/workspace/actions/hello.py".to_string()),
            env: HashMap::new(),
            workdir: "/workspace".to_string(),
            action_type: "pod".to_string(),
            image: Some("python:3.12".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: Some("python".to_string()),
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let pod_json = runner.build_pod_json_with_workspace(
            "test-pod",
            &config,
            "default",
            &HashMap::new(),
            "python:3.12",
            &[],
        );

        let cmd = &pod_json["spec"]["containers"][0]["command"];
        let cmd_str = cmd.to_string();
        // The command array should be ["sh", "-c", "<script>"]
        assert_eq!(cmd[0], "sh");
        assert_eq!(cmd[1], "-c");
        // Must contain interpreter detection chain, not a bare path
        assert!(
            cmd_str.contains("command -v uv") || cmd_str.contains("command -v python"),
            "expected interpreter detection chain, got: {}",
            cmd_str
        );
        assert!(
            cmd_str.contains("/workspace/actions/hello.py"),
            "must reference the script file, got: {}",
            cmd_str
        );
        // Must NOT be the heredoc form (no STROEM_EOF delimiter)
        assert!(
            !cmd_str.contains("STROEM_EOF"),
            "must not use heredoc for file scripts, got: {}",
            cmd_str
        );
    }

    #[test]
    fn test_build_pod_json_with_workspace_shell_script_unchanged() {
        // Shell scripts should still use the simple sh -c path form.
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: None,
            script: Some("/workspace/deploy.sh".to_string()),
            env: HashMap::new(),
            workdir: "/workspace".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None, // default shell
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let pod_json = runner.build_pod_json_with_workspace(
            "test-pod",
            &config,
            "default",
            &HashMap::new(),
            "alpine:latest",
            &[],
        );

        let cmd = &pod_json["spec"]["containers"][0]["command"];
        assert_eq!(cmd[0], "sh");
        assert_eq!(cmd[1], "-c");
        assert_eq!(cmd[2], "/workspace/deploy.sh");
    }

    #[test]
    fn test_build_pod_json_with_workspace_python_script_with_deps() {
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );

        let config = RunConfig {
            cmd: None,
            script: Some("/workspace/actions/fetch.py".to_string()),
            env: HashMap::new(),
            workdir: "/workspace".to_string(),
            action_type: "pod".to_string(),
            image: Some("python:3.12".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: Some("python".to_string()),
            dependencies: vec!["requests".to_string()],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let pod_json = runner.build_pod_json_with_workspace(
            "test-pod",
            &config,
            "default",
            &HashMap::new(),
            "python:3.12",
            &[],
        );

        let cmd = &pod_json["spec"]["containers"][0]["command"];
        let cmd_str = cmd.to_string();
        assert!(
            cmd_str.contains("/workspace/actions/fetch.py"),
            "must reference the script file"
        );
        assert!(cmd_str.contains("requests"), "must include the dependency");
    }

    // --- merge_json tests ---

    #[test]
    fn test_merge_json_objects() {
        let mut base = serde_json::json!({"a": 1, "b": {"x": 10}});
        let over = serde_json::json!({"b": {"y": 20}, "c": 3});
        merge_json(&mut base, &over);
        assert_eq!(
            base,
            serde_json::json!({"a": 1, "b": {"x": 10, "y": 20}, "c": 3})
        );
    }

    #[test]
    fn test_merge_json_named_arrays() {
        let mut base = serde_json::json!([
            {"name": "a", "value": 1},
            {"name": "b", "value": 2}
        ]);
        let over = serde_json::json!([
            {"name": "b", "value": 99, "extra": true},
            {"name": "c", "value": 3}
        ]);
        merge_json(&mut base, &over);
        let arr = base.as_array().unwrap();
        assert_eq!(arr.len(), 3); // a, b (merged), c (appended)
        assert_eq!(arr[1]["value"], 99);
        assert_eq!(arr[1]["extra"], true);
        assert_eq!(arr[2]["name"], "c");
    }

    #[test]
    fn test_merge_json_replaces_non_named_arrays() {
        let mut base = serde_json::json!([1, 2, 3]);
        let over = serde_json::json!([4, 5]);
        merge_json(&mut base, &over);
        assert_eq!(base, serde_json::json!([4, 5]));
    }

    #[test]
    fn test_merge_json_scalars_replaced() {
        let mut base = serde_json::json!("old");
        let over = serde_json::json!("new");
        merge_json(&mut base, &over);
        assert_eq!(base, serde_json::json!("new"));
    }

    // --- build_pod_spec with overrides tests ---

    fn make_runner() -> KubeRunner {
        KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        )
    }

    fn make_pod_config(overrides: Option<serde_json::Value>) -> RunConfig {
        RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::NoWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: overrides,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        }
    }

    fn make_labels() -> HashMap<String, String> {
        let mut labels = HashMap::new();
        labels.insert("app".to_string(), "stroem-step".to_string());
        labels
    }

    #[test]
    fn test_build_pod_spec_with_service_account() {
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({
            "spec": {
                "serviceAccountName": "my-sa"
            }
        })));
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        assert_eq!(spec.service_account_name, Some("my-sa".to_string()));
        // Base fields preserved
        assert_eq!(spec.restart_policy, Some("Never".to_string()));
    }

    #[test]
    fn test_build_pod_spec_with_annotations() {
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({
            "metadata": {
                "annotations": {
                    "iam.amazonaws.com/role": "my-role"
                }
            }
        })));
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let annotations = pod.metadata.annotations.unwrap();
        assert_eq!(
            annotations.get("iam.amazonaws.com/role"),
            Some(&"my-role".to_string())
        );
        // Labels preserved
        assert_eq!(
            pod.metadata.labels.unwrap().get("app"),
            Some(&"stroem-step".to_string())
        );
    }

    #[test]
    fn test_build_pod_spec_with_node_selector() {
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({
            "spec": {
                "nodeSelector": {
                    "gpu": "true"
                }
            }
        })));
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        let node_selector = spec.node_selector.unwrap();
        assert_eq!(node_selector.get("gpu"), Some(&"true".to_string()));
    }

    #[test]
    fn test_build_pod_spec_with_resource_limits() {
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({
            "spec": {
                "containers": [{
                    "name": "step",
                    "resources": {
                        "requests": {"memory": "256Mi", "cpu": "500m"},
                        "limits": {"memory": "512Mi"}
                    }
                }]
            }
        })));
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        let container = &spec.containers[0];
        assert_eq!(container.name, "step");
        // Image should still be set from base
        assert_eq!(container.image, Some("alpine:latest".to_string()));
        // Resources should be merged
        let resources = container.resources.as_ref().unwrap();
        let requests = resources.requests.as_ref().unwrap();
        assert!(requests.contains_key("memory"));
        assert!(requests.contains_key("cpu"));
    }

    #[test]
    fn test_build_pod_spec_with_sidecar() {
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({
            "spec": {
                "containers": [{
                    "name": "sidecar",
                    "image": "envoyproxy/envoy:v1.28"
                }]
            }
        })));
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        // Should have both step and sidecar containers
        assert_eq!(spec.containers.len(), 2);
        let names: Vec<&str> = spec.containers.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"step"));
        assert!(names.contains(&"sidecar"));
    }

    #[test]
    fn test_build_pod_spec_overrides_preserve_base() {
        let runner = make_runner();
        // WithWorkspace mode to test init container preservation
        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: Some(serde_json::json!({
                "spec": {
                    "serviceAccountName": "my-sa"
                }
            })),
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        // Init container still exists
        let init_containers = spec.init_containers.unwrap();
        assert_eq!(init_containers.len(), 1);
        assert_eq!(init_containers[0].name, "workspace-init");
        // Labels still present
        assert!(pod.metadata.labels.unwrap().contains_key("app"));
        // Override applied
        assert_eq!(spec.service_account_name, Some("my-sa".to_string()));
        // restartPolicy preserved
        assert_eq!(spec.restart_policy, Some("Never".to_string()));
    }

    #[test]
    fn test_build_pod_spec_invalid_overrides_returns_error() {
        let runner = make_runner();
        // restartPolicy expects a string, not a number — Pod deserialization should fail
        let config = make_pod_config(Some(serde_json::json!({
            "spec": {
                "restartPolicy": 42
            }
        })));
        let result = runner.build_pod_spec("test-pod", &config, "default", make_labels());
        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(err_msg.contains("manifest overrides"));
    }

    #[test]
    fn test_build_pod_spec_empty_overrides_noop() {
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({})));
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        assert_eq!(spec.restart_policy, Some("Never".to_string()));
        assert_eq!(spec.containers[0].name, "step");
    }

    #[test]
    fn test_build_pod_spec_with_tolerations() {
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({
            "spec": {
                "tolerations": [{
                    "key": "gpu",
                    "operator": "Exists",
                    "effect": "NoSchedule"
                }]
            }
        })));
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        let tolerations = spec.tolerations.unwrap();
        assert_eq!(tolerations.len(), 1);
        assert_eq!(tolerations[0].key, Some("gpu".to_string()));
        assert_eq!(tolerations[0].operator, Some("Exists".to_string()));
        assert_eq!(tolerations[0].effect, Some("NoSchedule".to_string()));
    }

    #[test]
    fn test_build_pod_spec_none_overrides_noop() {
        let runner = make_runner();
        let config = make_pod_config(None);
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        assert_eq!(spec.restart_policy, Some("Never".to_string()));
    }

    // --- startup configmap tests ---

    #[test]
    fn test_build_pod_spec_with_startup_configmap_no_workspace() {
        // Container action (NoWorkspace) pods should NOT get startup scripts —
        // they run the user's image as-is without the startup entrypoint.
        let runner = make_runner().with_startup_configmap("stroem-runner-startup".to_string());
        let config = make_pod_config(None);
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();

        // Should NOT have startup-scripts volume
        let has_startup_vol = spec
            .volumes
            .as_ref()
            .is_some_and(|vols| vols.iter().any(|v| v.name == "startup-scripts"));
        assert!(
            !has_startup_vol,
            "NoWorkspace pods should not have startup-scripts volume"
        );

        // Step container should NOT have the mount
        let container = &spec.containers[0];
        let has_startup_mount = container
            .volume_mounts
            .as_ref()
            .is_some_and(|mounts| mounts.iter().any(|m| m.name == "startup-scripts"));
        assert!(
            !has_startup_mount,
            "NoWorkspace pods should not have startup-scripts mount"
        );
    }

    #[test]
    fn test_build_pod_spec_with_startup_configmap_with_workspace() {
        let runner = make_runner().with_startup_configmap("stroem-runner-startup".to_string());
        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();

        // Should have both workspace and startup-scripts volumes
        let volumes = spec.volumes.unwrap();
        assert!(volumes.iter().any(|v| v.name == "workspace"));
        assert!(volumes.iter().any(|v| v.name == "startup-scripts"));

        // Step container should have both mounts
        let container = &spec.containers[0];
        let mounts = container.volume_mounts.as_ref().unwrap();
        assert!(mounts.iter().any(|m| m.name == "workspace"));
        assert!(mounts.iter().any(|m| m.name == "startup-scripts"));
    }

    #[test]
    fn test_build_pod_spec_startup_configmap_with_manifest_overrides() {
        // Verify that a manifest override with its own volumes and volumeMounts
        // does not displace the startup-scripts volume/mount injected before the merge.
        // Uses WithWorkspace because startup scripts are only injected for script action pods.
        let runner = make_runner().with_startup_configmap("stroem-runner-startup".to_string());
        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "script".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: Some(serde_json::json!({
                "spec": {
                    "serviceAccountName": "my-sa",
                    "volumes": [{
                        "name": "extra-secret",
                        "secret": { "secretName": "my-secret" }
                    }],
                    "containers": [{
                        "name": "step",
                        "volumeMounts": [{
                            "name": "extra-secret",
                            "mountPath": "/run/secrets"
                        }]
                    }]
                }
            })),
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();

        // Both volumes must be present
        let volumes = spec.volumes.unwrap();
        assert!(
            volumes.iter().any(|v| v.name == "startup-scripts"),
            "startup-scripts volume was lost after manifest override merge"
        );
        assert!(
            volumes.iter().any(|v| v.name == "extra-secret"),
            "extra-secret volume from manifest override is missing"
        );

        // Both mounts must be on the step container
        let container = &spec.containers[0];
        let mounts = container.volume_mounts.as_ref().unwrap();
        assert!(
            mounts.iter().any(|m| m.name == "startup-scripts"),
            "startup-scripts mount was lost after manifest override merge"
        );
        assert!(
            mounts.iter().any(|m| m.name == "extra-secret"),
            "extra-secret mount from manifest override is missing"
        );

        // Non-volume overrides still applied
        assert_eq!(spec.service_account_name, Some("my-sa".to_string()));
    }

    #[test]
    fn test_build_pod_spec_without_startup_configmap() {
        let runner = make_runner(); // no startup configmap
        let config = make_pod_config(None);
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();

        // No volumes in NoWorkspace mode without startup configmap
        assert!(spec.volumes.is_none() || spec.volumes.as_ref().unwrap().is_empty());
    }

    #[test]
    fn test_startup_configmap_wraps_sh_c_command() {
        // When startup scripts are injected, "sh -c <script>" commands should
        // be rewritten to source the scripts before executing the original command.
        let runner = make_runner().with_startup_configmap("stroem-runner-startup".to_string());
        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "script".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        let container = &spec.containers[0];
        let cmd = container.command.as_ref().unwrap();

        assert_eq!(cmd[0], "sh");
        assert_eq!(cmd[1], "-c");
        assert!(
            cmd[2].starts_with("for s in /etc/stroem/startup.d/*.sh;"),
            "Command should start with startup preamble, got: {}",
            cmd[2]
        );
        assert!(
            cmd[2].ends_with("echo hello"),
            "Command should end with original script, got: {}",
            cmd[2]
        );
    }

    #[test]
    fn test_startup_configmap_wraps_python_command() {
        // Python commands go through build_container_script_cmd which produces
        // ["sh", "-c", "...heredoc..."], so the startup preamble should be prepended.
        let runner = make_runner().with_startup_configmap("stroem-runner-startup".to_string());
        let config = RunConfig {
            cmd: Some("print('hi')".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "script".to_string(),
            image: Some("python:3".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: Some("python".to_string()),
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        let container = &spec.containers[0];
        let cmd = container.command.as_ref().unwrap();

        assert_eq!(cmd[0], "sh");
        assert_eq!(cmd[1], "-c");
        assert!(
            cmd[2].starts_with("for s in /etc/stroem/startup.d/*.sh;"),
            "Python command should start with startup preamble, got: {}",
            cmd[2]
        );
        assert!(
            cmd[2].contains("print('hi')"),
            "Python command should contain the original script, got: {}",
            cmd[2]
        );
    }

    #[test]
    fn test_no_startup_configmap_command_unchanged() {
        // Without startup configmap, command should be the original unwrapped.
        let runner = make_runner(); // no startup configmap
        let config = RunConfig {
            cmd: Some("echo hello".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp".to_string(),
            action_type: "script".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        let spec = pod.spec.unwrap();
        let container = &spec.containers[0];
        let cmd = container.command.as_ref().unwrap();

        // Should be the original sh -c command, not wrapped
        assert_eq!(cmd, &["sh", "-c", "echo hello"]);
    }

    #[test]
    fn test_merge_json_nested_named_arrays() {
        // Merging volumeMounts within a container matched by name
        let mut base = serde_json::json!([{
            "name": "step",
            "volumeMounts": [
                {"name": "workspace", "mountPath": "/workspace"}
            ]
        }]);
        let over = serde_json::json!([{
            "name": "step",
            "volumeMounts": [
                {"name": "workspace", "readOnly": true},
                {"name": "secrets", "mountPath": "/secrets"}
            ]
        }]);
        merge_json(&mut base, &over);
        let container = &base.as_array().unwrap()[0];
        let mounts = container["volumeMounts"].as_array().unwrap();
        assert_eq!(mounts.len(), 2);
        // workspace mount merged — has both mountPath and readOnly
        assert_eq!(mounts[0]["mountPath"], "/workspace");
        assert_eq!(mounts[0]["readOnly"], true);
        // secrets mount appended
        assert_eq!(mounts[1]["name"], "secrets");
    }

    #[test]
    fn test_merge_json_mixed_array_types() {
        // Base is named array, override is not — should replace entirely
        let mut base = serde_json::json!([{"name": "a", "value": 1}]);
        let over = serde_json::json!([1, 2, 3]);
        merge_json(&mut base, &over);
        assert_eq!(base, serde_json::json!([1, 2, 3]));
    }

    #[test]
    fn test_build_pod_spec_namespace_override() {
        let runner = make_runner(); // configured with "stroem" namespace
        let config = make_pod_config(Some(serde_json::json!({
            "metadata": {
                "namespace": "production"
            }
        })));
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        // Manifest override should set namespace on the pod metadata
        assert_eq!(pod.metadata.namespace.as_deref(), Some("production"),);
    }

    #[test]
    fn test_build_pod_spec_no_namespace_override() {
        let runner = make_runner();
        let config = make_pod_config(None);
        let pod = runner
            .build_pod_spec("test-pod", &config, "default", make_labels())
            .unwrap();
        // Without manifest override, namespace is not set on the pod
        // (Kubernetes API sets it from the URL namespace)
        assert!(pod.metadata.namespace.is_none());
    }

    // --- validate_pod_overrides tests ---

    #[test]
    fn test_validate_pod_overrides_empty_passes() {
        assert!(validate_pod_overrides(&serde_json::json!({})).is_ok());
    }

    #[test]
    fn test_validate_pod_overrides_null_passes() {
        assert!(validate_pod_overrides(&serde_json::Value::Null).is_ok());
    }

    #[test]
    fn test_validate_pod_overrides_no_spec_passes() {
        let v = serde_json::json!({"metadata": {"annotations": {"x": "y"}}});
        assert!(validate_pod_overrides(&v).is_ok());
    }

    #[test]
    fn test_validate_pod_overrides_safe_overrides_pass() {
        // resources, labels, annotations, service account, node selector, tolerations
        let v = serde_json::json!({
            "metadata": {
                "annotations": {"iam.amazonaws.com/role": "my-role"}
            },
            "spec": {
                "serviceAccountName": "my-sa",
                "nodeSelector": {"gpu": "true"},
                "tolerations": [{"key": "gpu", "operator": "Exists"}],
                "containers": [{
                    "name": "step",
                    "resources": {
                        "limits": {"memory": "512Mi"},
                        "requests": {"cpu": "250m"}
                    }
                }]
            }
        });
        assert!(validate_pod_overrides(&v).is_ok());
    }

    #[test]
    fn test_validate_pod_overrides_host_network_rejected() {
        let v = serde_json::json!({"spec": {"hostNetwork": true}});
        let err = validate_pod_overrides(&v).unwrap_err();
        assert!(
            err.to_string().contains("hostNetwork"),
            "Error should mention hostNetwork: {}",
            err
        );
    }

    #[test]
    fn test_validate_pod_overrides_host_network_false_passes() {
        let v = serde_json::json!({"spec": {"hostNetwork": false}});
        assert!(validate_pod_overrides(&v).is_ok());
    }

    #[test]
    fn test_validate_pod_overrides_host_pid_rejected() {
        let v = serde_json::json!({"spec": {"hostPID": true}});
        let err = validate_pod_overrides(&v).unwrap_err();
        assert!(
            err.to_string().contains("hostPID"),
            "Error should mention hostPID: {}",
            err
        );
    }

    #[test]
    fn test_validate_pod_overrides_host_ipc_rejected() {
        let v = serde_json::json!({"spec": {"hostIPC": true}});
        let err = validate_pod_overrides(&v).unwrap_err();
        assert!(
            err.to_string().contains("hostIPC"),
            "Error should mention hostIPC: {}",
            err
        );
    }

    #[test]
    fn test_validate_pod_overrides_host_path_volume_rejected() {
        let v = serde_json::json!({
            "spec": {
                "volumes": [{"name": "host-vol", "hostPath": {"path": "/tmp"}}]
            }
        });
        let err = validate_pod_overrides(&v).unwrap_err();
        assert!(
            err.to_string().contains("hostPath"),
            "Error should mention hostPath: {}",
            err
        );
    }

    #[test]
    fn test_validate_pod_overrides_empty_dir_volume_passes() {
        let v = serde_json::json!({
            "spec": {
                "volumes": [{"name": "tmp", "emptyDir": {}}]
            }
        });
        assert!(validate_pod_overrides(&v).is_ok());
    }

    #[test]
    fn test_validate_pod_overrides_secret_volume_passes() {
        let v = serde_json::json!({
            "spec": {
                "volumes": [{"name": "my-secret", "secret": {"secretName": "db-creds"}}]
            }
        });
        assert!(validate_pod_overrides(&v).is_ok());
    }

    #[test]
    fn test_validate_pod_overrides_privileged_container_rejected() {
        let v = serde_json::json!({
            "spec": {
                "containers": [{
                    "name": "step",
                    "securityContext": {"privileged": true}
                }]
            }
        });
        let err = validate_pod_overrides(&v).unwrap_err();
        assert!(
            err.to_string().contains("privileged"),
            "Error should mention privileged: {}",
            err
        );
    }

    #[test]
    fn test_validate_pod_overrides_privileged_false_passes() {
        let v = serde_json::json!({
            "spec": {
                "containers": [{
                    "name": "step",
                    "securityContext": {"privileged": false}
                }]
            }
        });
        assert!(validate_pod_overrides(&v).is_ok());
    }

    #[test]
    fn test_validate_pod_overrides_allow_privilege_escalation_container_rejected() {
        let v = serde_json::json!({
            "spec": {
                "containers": [{
                    "name": "step",
                    "securityContext": {"allowPrivilegeEscalation": true}
                }]
            }
        });
        let err = validate_pod_overrides(&v).unwrap_err();
        assert!(
            err.to_string().contains("allowPrivilegeEscalation"),
            "Error should mention allowPrivilegeEscalation: {}",
            err
        );
    }

    #[test]
    fn test_validate_pod_overrides_privileged_init_container_rejected() {
        let v = serde_json::json!({
            "spec": {
                "initContainers": [{
                    "name": "setup",
                    "securityContext": {"privileged": true}
                }]
            }
        });
        let err = validate_pod_overrides(&v).unwrap_err();
        assert!(
            err.to_string().contains("privileged"),
            "Error should mention privileged: {}",
            err
        );
        assert!(
            err.to_string().contains("initContainers"),
            "Error should mention initContainers: {}",
            err
        );
    }

    #[test]
    fn test_validate_pod_overrides_allow_privilege_escalation_init_container_rejected() {
        let v = serde_json::json!({
            "spec": {
                "initContainers": [{
                    "name": "setup",
                    "securityContext": {"allowPrivilegeEscalation": true}
                }]
            }
        });
        let err = validate_pod_overrides(&v).unwrap_err();
        assert!(
            err.to_string().contains("allowPrivilegeEscalation"),
            "Error should mention allowPrivilegeEscalation: {}",
            err
        );
    }

    #[test]
    fn test_validate_pod_overrides_docker_sock_mount_rejected() {
        let v = serde_json::json!({
            "spec": {
                "containers": [{
                    "name": "step",
                    "volumeMounts": [{
                        "name": "docker-sock",
                        "mountPath": "/var/run/docker.sock"
                    }]
                }]
            }
        });
        let err = validate_pod_overrides(&v).unwrap_err();
        assert!(
            err.to_string().contains("/var/run/docker.sock"),
            "Error should mention the socket path: {}",
            err
        );
    }

    #[test]
    fn test_validate_pod_overrides_other_mount_path_passes() {
        let v = serde_json::json!({
            "spec": {
                "containers": [{
                    "name": "step",
                    "volumeMounts": [{
                        "name": "secrets",
                        "mountPath": "/run/secrets"
                    }]
                }]
            }
        });
        assert!(validate_pod_overrides(&v).is_ok());
    }

    #[test]
    fn test_validate_pod_overrides_multiple_containers_all_checked() {
        // Second container (sidecar) has privileged: true — should be caught
        let v = serde_json::json!({
            "spec": {
                "containers": [
                    {"name": "step", "securityContext": {"privileged": false}},
                    {"name": "sidecar", "securityContext": {"privileged": true}}
                ]
            }
        });
        let err = validate_pod_overrides(&v).unwrap_err();
        assert!(err.to_string().contains("privileged"));
    }

    #[test]
    fn test_build_pod_spec_privileged_override_rejected() {
        // Verify validate_pod_overrides is called inside build_pod_spec
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({
            "spec": {
                "containers": [{"name": "step", "securityContext": {"privileged": true}}]
            }
        })));
        let result = runner.build_pod_spec("test-pod", &config, "default", make_labels());
        assert!(result.is_err());
        let msg = format!("{:#}", result.unwrap_err());
        assert!(
            msg.contains("privileged"),
            "Expected 'privileged' in: {}",
            msg
        );
    }

    #[test]
    fn test_build_pod_spec_host_network_override_rejected() {
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({
            "spec": {"hostNetwork": true}
        })));
        let result = runner.build_pod_spec("test-pod", &config, "default", make_labels());
        assert!(result.is_err());
        let msg = format!("{:#}", result.unwrap_err());
        assert!(
            msg.contains("hostNetwork"),
            "Expected 'hostNetwork' in: {}",
            msg
        );
    }

    #[test]
    fn test_build_pod_spec_host_path_override_rejected() {
        let runner = make_runner();
        let config = make_pod_config(Some(serde_json::json!({
            "spec": {
                "volumes": [{"name": "host", "hostPath": {"path": "/etc"}}]
            }
        })));
        let result = runner.build_pod_spec("test-pod", &config, "default", make_labels());
        assert!(result.is_err());
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("hostPath"), "Expected 'hostPath' in: {}", msg);
    }

    // --- classify_pod_status tests ---

    fn make_pod_with_phase(phase: &str) -> Pod {
        serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "test" },
            "spec": { "containers": [{ "name": "step", "image": "alpine" }] },
            "status": { "phase": phase }
        }))
        .unwrap()
    }

    fn make_pod_failed_with_exit(exit_code: i32, reason: Option<&str>) -> Pod {
        let mut terminated = serde_json::json!({ "exitCode": exit_code });
        if let Some(r) = reason {
            terminated["reason"] = serde_json::json!(r);
        }
        serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "test" },
            "spec": { "containers": [{ "name": "step", "image": "alpine" }] },
            "status": {
                "phase": "Failed",
                "containerStatuses": [{
                    "name": "step",
                    "image": "alpine",
                    "imageID": "",
                    "ready": false,
                    "restartCount": 0,
                    "state": { "terminated": terminated }
                }]
            }
        }))
        .unwrap()
    }

    #[test]
    fn test_classify_succeeded() {
        let pod = make_pod_with_phase("Succeeded");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::Succeeded)
        ));
    }

    #[test]
    fn test_classify_running() {
        let pod = make_pod_with_phase("Running");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::Running)
        ));
    }

    #[test]
    fn test_classify_pending() {
        let pod = make_pod_with_phase("Pending");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::Pending)
        ));
    }

    #[test]
    fn test_classify_unknown_phase() {
        let pod = make_pod_with_phase("Unknown");
        match classify_pod_status(&pod) {
            Some(PodPhaseStatus::Unknown(phase)) => assert_eq!(phase, "Unknown"),
            other => panic!("Expected Unknown, got {:?}", other.is_some()),
        }
    }

    #[test]
    fn test_classify_novel_phase() {
        let pod = make_pod_with_phase("Terminating");
        match classify_pod_status(&pod) {
            Some(PodPhaseStatus::Unknown(phase)) => assert_eq!(phase, "Terminating"),
            other => panic!("Expected Unknown, got {:?}", other.is_some()),
        }
    }

    #[test]
    fn test_classify_failed_with_exit_code() {
        let pod = make_pod_failed_with_exit(137, Some("OOMKilled"));
        match classify_pod_status(&pod) {
            Some(PodPhaseStatus::Failed { exit_code, reason }) => {
                assert_eq!(exit_code, 137);
                assert_eq!(reason.as_deref(), Some("OOMKilled"));
            }
            other => panic!("Expected Failed, got {:?}", other.is_some()),
        }
    }

    #[test]
    fn test_classify_failed_no_container_status_defaults_to_1() {
        // Pod failed but no container statuses — e.g. scheduling failure
        let pod = make_pod_with_phase("Failed");
        match classify_pod_status(&pod) {
            Some(PodPhaseStatus::Failed { exit_code, reason }) => {
                assert_eq!(exit_code, 1);
                assert!(reason.is_none());
            }
            other => panic!("Expected Failed, got {:?}", other.is_some()),
        }
    }

    #[test]
    fn test_classify_failed_exit_code_zero() {
        // Unusual: pod "Failed" but container exit code 0 (init container failure)
        let pod = make_pod_failed_with_exit(0, None);
        match classify_pod_status(&pod) {
            Some(PodPhaseStatus::Failed { exit_code, .. }) => assert_eq!(exit_code, 0),
            other => panic!("Expected Failed, got {:?}", other.is_some()),
        }
    }

    #[test]
    fn test_classify_no_status() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "test" },
            "spec": { "containers": [{ "name": "step", "image": "alpine" }] }
        }))
        .unwrap();
        assert!(classify_pod_status(&pod).is_none());
    }

    // --- drain_log_stream tests ---

    #[tokio::test]
    async fn test_drain_log_stream_normal_lines() {
        let data = b"line one\nline two\nline three\n";
        let cursor = futures_util::io::Cursor::new(data.to_vec());
        let (stdout, stderr, output) = drain_log_stream(cursor, &None).await;
        assert_eq!(stdout, vec!["line one", "line two", "line three"]);
        assert!(stderr.is_empty());
        assert!(output.is_none());
    }

    #[tokio::test]
    async fn test_drain_log_stream_output_parsing() {
        let data = b"hello\nOUTPUT: {\"key\": \"value\"}\ndone\n";
        let cursor = futures_util::io::Cursor::new(data.to_vec());
        let (stdout, _stderr, output) = drain_log_stream(cursor, &None).await;
        assert_eq!(stdout.len(), 3);
        assert_eq!(output, Some(serde_json::json!({"key": "value"})));
    }

    #[tokio::test]
    async fn test_drain_log_stream_last_output_wins() {
        let data = b"OUTPUT: {\"a\": 1}\nOUTPUT: {\"b\": 2}\n";
        let cursor = futures_util::io::Cursor::new(data.to_vec());
        let (_stdout, _stderr, output) = drain_log_stream(cursor, &None).await;
        assert_eq!(output, Some(serde_json::json!({"b": 2})));
    }

    #[tokio::test]
    async fn test_drain_log_stream_empty() {
        let cursor = futures_util::io::Cursor::new(Vec::<u8>::new());
        let (stdout, stderr, output) = drain_log_stream(cursor, &None).await;
        assert!(stdout.is_empty());
        assert!(stderr.is_empty());
        assert!(output.is_none());
    }

    #[tokio::test]
    async fn test_drain_log_stream_callback_invoked() {
        let data = b"first\nsecond\n";
        let cursor = futures_util::io::Cursor::new(data.to_vec());

        let lines_received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let lines_clone = lines_received.clone();
        let callback: Arc<LogCallback> = Arc::new(Box::new(move |log_line: LogLine| {
            lines_clone.lock().unwrap().push(log_line.line);
        }));
        let cb = Some(callback);

        let (stdout, _stderr, _output) = drain_log_stream(cursor, &cb).await;
        assert_eq!(stdout, vec!["first", "second"]);

        let received = lines_received.lock().unwrap();
        assert_eq!(*received, vec!["first", "second"]);
    }

    #[tokio::test]
    async fn test_drain_log_stream_callback_gets_stdout_stream() {
        let data = b"hello\n";
        let cursor = futures_util::io::Cursor::new(data.to_vec());

        let streams = Arc::new(std::sync::Mutex::new(Vec::new()));
        let streams_clone = streams.clone();
        let callback: Arc<LogCallback> = Arc::new(Box::new(move |log_line: LogLine| {
            streams_clone.lock().unwrap().push(log_line.stream);
        }));
        let cb = Some(callback);

        drain_log_stream(cursor, &cb).await;

        let received = streams.lock().unwrap();
        assert_eq!(*received, vec![LogStream::Stdout]);
    }

    #[tokio::test]
    async fn test_drain_log_stream_invalid_output_json_ignored() {
        let data = b"OUTPUT: not-json\nreal line\n";
        let cursor = futures_util::io::Cursor::new(data.to_vec());
        let (stdout, _stderr, output) = drain_log_stream(cursor, &None).await;
        assert_eq!(stdout.len(), 2);
        assert!(output.is_none()); // invalid JSON is silently ignored
    }

    // --- log reconnect helper tests ---

    #[test]
    fn test_split_timestamp_line_normal() {
        let (ts, content) = split_timestamp_line("2026-03-18T18:16:07.123Z hello world");
        assert_eq!(ts, "2026-03-18T18:16:07.123Z");
        assert_eq!(content, "hello world");
    }

    #[test]
    fn test_split_timestamp_line_no_space() {
        let (ts, content) = split_timestamp_line("no-space-here");
        assert_eq!(ts, "");
        assert_eq!(content, "no-space-here");
    }

    #[test]
    fn test_split_timestamp_line_empty() {
        let (ts, content) = split_timestamp_line("");
        assert_eq!(ts, "");
        assert_eq!(content, "");
    }

    #[test]
    fn test_truncate_to_second_with_nanos() {
        assert_eq!(
            truncate_to_second("2026-03-18T18:16:07.740962643Z"),
            "2026-03-18T18:16:07"
        );
    }

    #[test]
    fn test_truncate_to_second_no_fraction() {
        assert_eq!(
            truncate_to_second("2026-03-18T18:16:07Z"),
            "2026-03-18T18:16:07"
        );
    }

    #[test]
    fn test_truncate_to_second_with_millis() {
        assert_eq!(
            truncate_to_second("2026-03-18T18:16:07.123Z"),
            "2026-03-18T18:16:07"
        );
    }

    #[test]
    fn test_truncate_to_second_no_z_suffix() {
        // Timestamps without Z or sub-second portion pass through unchanged.
        assert_eq!(
            truncate_to_second("2026-03-18T18:16:07"),
            "2026-03-18T18:16:07"
        );
    }

    // --- parse_k8s_timestamp tests ---

    #[test]
    fn test_parse_k8s_timestamp_valid_rfc3339() {
        let ts = parse_k8s_timestamp("2026-03-18T18:16:07.740962643Z");
        assert!(ts.is_some());
    }

    #[test]
    fn test_parse_k8s_timestamp_valid_no_nanos() {
        let ts = parse_k8s_timestamp("2026-03-18T18:16:07Z");
        assert!(ts.is_some());
    }

    #[test]
    fn test_parse_k8s_timestamp_invalid() {
        let ts = parse_k8s_timestamp("not-a-timestamp");
        assert!(ts.is_none());
    }

    // --- classify_pod_status tests ---

    fn make_pod(phase: &str) -> Pod {
        use k8s_openapi::api::core::v1::PodStatus;
        Pod {
            metadata: Default::default(),
            spec: None,
            status: Some(PodStatus {
                phase: Some(phase.to_string()),
                ..Default::default()
            }),
        }
    }

    fn make_pod_with_waiting(phase: &str, container_name: &str, reason: &str) -> Pod {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateWaiting, ContainerStatus, PodStatus,
        };
        Pod {
            metadata: Default::default(),
            spec: None,
            status: Some(PodStatus {
                phase: Some(phase.to_string()),
                container_statuses: Some(vec![ContainerStatus {
                    name: container_name.to_string(),
                    state: Some(ContainerState {
                        waiting: Some(ContainerStateWaiting {
                            reason: Some(reason.to_string()),
                            message: Some(format!("Error: {}", reason)),
                        }),
                        ..Default::default()
                    }),
                    image: String::new(),
                    image_id: String::new(),
                    ready: false,
                    restart_count: 0,
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn test_classify_pod_status_succeeded() {
        let pod = make_pod("Succeeded");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::Succeeded)
        ));
    }

    #[test]
    fn test_classify_pod_status_failed() {
        let pod = make_pod("Failed");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::Failed { exit_code: 1, .. })
        ));
    }

    #[test]
    fn test_classify_pod_status_running() {
        let pod = make_pod("Running");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::Running)
        ));
    }

    #[test]
    fn test_classify_pod_status_pending_no_waiting() {
        let pod = make_pod("Pending");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::Pending)
        ));
    }

    #[test]
    fn test_classify_pod_status_pending_with_invalid_image_name() {
        let pod = make_pod_with_waiting("Pending", "step", "InvalidImageName");
        match classify_pod_status(&pod) {
            Some(PodPhaseStatus::WaitingError { reason, message }) => {
                assert_eq!(reason, "InvalidImageName");
                assert!(message.contains("InvalidImageName"));
            }
            other => panic!(
                "Expected WaitingError, got {:?}",
                other.map(|_| "something else")
            ),
        }
    }

    #[test]
    fn test_classify_pod_status_pending_with_image_pull_backoff() {
        let pod = make_pod_with_waiting("Pending", "step", "ImagePullBackOff");
        match classify_pod_status(&pod) {
            Some(PodPhaseStatus::WaitingError { reason, .. }) => {
                assert_eq!(reason, "ImagePullBackOff");
            }
            other => panic!(
                "Expected WaitingError, got {:?}",
                other.map(|_| "something else")
            ),
        }
    }

    #[test]
    fn test_classify_pod_status_pending_with_err_image_never_pull() {
        let pod = make_pod_with_waiting("Pending", "step", "ErrImageNeverPull");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::WaitingError { .. })
        ));
    }

    #[test]
    fn test_classify_pod_status_pending_with_create_container_error() {
        let pod = make_pod_with_waiting("Pending", "step", "CreateContainerConfigError");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::WaitingError { .. })
        ));
    }

    #[test]
    fn test_classify_pod_status_pending_with_normal_waiting() {
        // ContainerCreating is a normal waiting reason — should still be Pending
        let pod = make_pod_with_waiting("Pending", "step", "ContainerCreating");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::Pending)
        ));
    }

    #[test]
    fn test_classify_pod_status_no_status() {
        let pod = Pod {
            metadata: Default::default(),
            spec: None,
            status: None,
        };
        assert!(classify_pod_status(&pod).is_none());
    }

    #[test]
    fn test_classify_pod_status_unknown_phase() {
        let pod = make_pod("SomeWeirdPhase");
        assert!(matches!(
            classify_pod_status(&pod),
            Some(PodPhaseStatus::Unknown(ref s)) if s == "SomeWeirdPhase"
        ));
    }

    #[test]
    fn test_build_pod_json_with_workspace_shell_args() {
        let runner = KubeRunner::new(
            "stroem".to_string(),
            "http://stroem-server:8080".to_string(),
            "test-token".to_string(),
        );
        let config = RunConfig {
            cmd: Some("echo $1".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "/tmp/ws".to_string(),
            action_type: "script".to_string(),
            image: Some("debian:bookworm-slim".to_string()),
            runner_mode: RunnerMode::WithWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec!["hello".to_string()],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let pod = runner.build_pod_json_with_workspace(
            "test-pod",
            &config,
            "default",
            &HashMap::new(),
            "debian:bookworm-slim",
            &[],
        );

        let cmd = pod["spec"]["containers"][0]["command"].as_array().unwrap();
        // With args, falls through to build_container_script_cmd
        assert_eq!(cmd[0], "sh");
        assert_eq!(cmd[1], "-c");
        assert_eq!(cmd[2], "echo $1");
        assert_eq!(cmd[3], "sh");
        assert_eq!(cmd[4], "hello");
    }

    /// Integration test: Kubernetes cancellation deletes the pod.
    /// Run with: cargo test -p stroem-runner --features kubernetes -- --ignored test_kube_cancellation
    #[tokio::test]
    #[ignore]
    async fn test_kube_cancellation() {
        let runner = KubeRunner::new(
            "default".to_string(),
            "http://localhost:8080".to_string(),
            "test-token".to_string(),
        );
        let config = RunConfig {
            cmd: Some("sleep 60".to_string()),
            script: None,
            env: HashMap::new(),
            workdir: "".to_string(),
            action_type: "pod".to_string(),
            image: Some("alpine:latest".to_string()),
            runner_mode: RunnerMode::NoWorkspace,
            runner_image: None,
            entrypoint: None,
            command: None,
            pod_manifest_overrides: None,
            language: None,
            dependencies: vec![],
            interpreter: None,
            args: vec![],
            state_dir: None,
            state_out_dir: None,
            global_state_dir: None,
            global_state_out_dir: None,
            artifacts_out_dir: None,
            workspace_revision: None,
            claim: None,
            inputs: None,
        };

        let token = CancellationToken::new();
        let token_clone = token.clone();

        // Cancel after 2s (K8s pods take longer to start)
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            token_clone.cancel();
        });

        let result = runner.execute(config, None, token).await.unwrap();
        assert_eq!(result.exit_code, -1);
        assert!(result.stderr.contains("Job cancelled"));
    }

    #[test]
    fn test_classify_pod_status_init_container_waiting_error() {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateWaiting, ContainerStatus, PodStatus,
        };
        let pod = Pod {
            metadata: Default::default(),
            spec: None,
            status: Some(PodStatus {
                phase: Some("Pending".to_string()),
                init_container_statuses: Some(vec![ContainerStatus {
                    name: "workspace-init".to_string(),
                    state: Some(ContainerState {
                        waiting: Some(ContainerStateWaiting {
                            reason: Some("InvalidImageName".to_string()),
                            message: Some("bad init image".to_string()),
                        }),
                        ..Default::default()
                    }),
                    image: String::new(),
                    image_id: String::new(),
                    ready: false,
                    restart_count: 0,
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        };
        match classify_pod_status(&pod) {
            Some(PodPhaseStatus::WaitingError { reason, message }) => {
                assert_eq!(reason, "InvalidImageName");
                assert_eq!(message, "bad init image");
            }
            other => panic!(
                "Expected WaitingError, got {:?}",
                other.map(|_| "something else")
            ),
        }
    }
}
