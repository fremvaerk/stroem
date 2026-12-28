use super::rendering;
use crate::state::AppState;
use crate::web::error::AppError;
use crate::workspace::pins::{PinError, PinRef};
use crate::workspace::ConfigHandle;
use anyhow::Context;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use stroem_common::secret::{into_exposed, Secret};
use stroem_db::{
    ClaimIdentity, FailOutcome, JobRepo, JobRow, JobStepRepo, JobStepRow, ReleaseOutcome,
    WorkerRepo,
};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub name: String,
    /// Runner types this worker supports (any of `"script"`, `"docker"`,
    /// `"kubernetes"`, `"agent"`). Matched against a step's derived
    /// `required_ability`. Required — a worker with no capabilities can't
    /// claim any step.
    pub capabilities: Vec<String>,
    /// Free-form affinity labels. A step's `required_tags` must be a
    /// subset of these for the worker to claim it. Empty = no affinity
    /// axis; the worker matches steps that request no tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Reserve this worker for steps that request all of its tags. When
    /// `false` (default), a tagged worker still claims untagged steps
    /// opportunistically. When `true`, the worker refuses any step whose
    /// `required_tags` don't cover its own `tags`.
    #[serde(default)]
    pub exclusive: bool,
    pub version: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RegisterResponse {
    pub worker_id: String,
}

#[derive(Debug, Deserialize)]
pub struct HeartbeatRequest {
    pub worker_id: String,
}

#[derive(Debug, Deserialize)]
pub struct ClaimRequest {
    pub worker_id: String,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Mirror of the worker's exclusive flag. Sent on every claim so the
    /// claim SQL can enforce the reservation clause without a per-claim
    /// worker-row lookup.
    #[serde(default)]
    pub exclusive: bool,
    /// Absolute directory where this worker places a local step's input
    /// files (spec 2026-10-29 § 5.2). Its presence means the worker supports
    /// file inputs (§ 6.5); a relative path is a 400.
    #[serde(default)]
    pub inputs_dir: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ClaimResponse {
    pub workspace: Option<String>,
    pub job_id: Option<String>,
    pub task_name: Option<String>,
    pub step_name: Option<String>,
    pub action_name: Option<String>,
    pub action_type: Option<String>,
    pub action_image: Option<String>,
    #[serde(
        default,
        serialize_with = "stroem_common::secret::serialize_opt_secret"
    )]
    pub action_spec: Option<Secret<serde_json::Value>>,
    #[serde(
        default,
        serialize_with = "stroem_common::secret::serialize_opt_secret"
    )]
    pub input: Option<Secret<serde_json::Value>>,
    pub runner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<i32>,
    /// Workspace revision (git SHA or folder hash) at the time this step was
    /// created. Workers use this to request the exact tarball that matches the
    /// job, avoiding workspace-update races. Absent when there is no work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Attempt of this step (0 = first run). The worker puts it in the pod
    /// name and echoes it in its start and complete reports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_attempt: Option<i32>,

    // ── Agent step fields ──────────────────────────────────────────
    /// Provider name for agent steps (worker looks up full config locally).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_provider_name: Option<String>,
    /// Rendered prompt for agent steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(
        default,
        serialize_with = "stroem_common::secret::serialize_opt_secret"
    )]
    pub agent_prompt: Option<Secret<String>>,
    /// Rendered system prompt for agent steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(
        default,
        serialize_with = "stroem_common::secret::serialize_opt_secret"
    )]
    pub agent_system_prompt: Option<Secret<String>>,
    /// MCP server definitions from workspace config (for agent steps).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(
        default,
        serialize_with = "stroem_common::secret::serialize_opt_secret"
    )]
    pub mcp_servers: Option<
        Secret<std::collections::HashMap<String, stroem_common::models::workflow::McpServerDef>>,
    >,
    /// Saved conversation state for resuming multi-turn agents.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(
        default,
        serialize_with = "stroem_common::secret::serialize_opt_secret"
    )]
    pub agent_state: Option<Secret<serde_json::Value>>,
    /// Task tool schemas — task name → {description, input schema}.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(
        default,
        serialize_with = "stroem_common::secret::serialize_opt_secret"
    )]
    pub agent_tool_tasks: Option<Secret<serde_json::Value>>,

    // ── Event source step fields ───────────────────────────────────
    /// Present when this step belongs to an event source consumer job.
    /// Contains `target_task`, `source_id`, `input_defaults`, `max_in_flight`,
    /// and `env`. The worker uses this to activate stdout JSON-line interception
    /// and reads env directly from `event_source_config.env`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(
        default,
        serialize_with = "stroem_common::secret::serialize_opt_secret"
    )]
    pub event_source_config: Option<Secret<serde_json::Value>>,

    // ── Task state fields ──────────────────────────────────────────
    /// Storage key for the most recent task state snapshot (if any).
    /// Workers download this via `GET /worker/state/{ws}/{task}` to restore
    /// the `/state` directory before running the step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_storage_key: Option<String>,
    /// Whether the previous state snapshot contains a structured `state.json`
    /// sidecar. When `true`, the contents are also available as `{{ state.* }}`
    /// in Tera templates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_has_json: Option<bool>,

    // ── Global workspace state fields ──────────────────────────────
    /// Storage key for the most recent global workspace state snapshot (if any).
    /// Workers download this via `GET /worker/global-state/{ws}` to restore
    /// the `/global-state` directory before running the step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_state_storage_key: Option<String>,
    /// Whether the previous global state snapshot contains a structured `state.json`
    /// sidecar. When `true`, the contents are also available as `{{ global_state.* }}`
    /// in Tera templates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_state_has_json: Option<bool>,

    // ── Input files ────────────────────────────────────────────────
    /// Every distinct file of the job (spec 2026-10-29 § 5.4), which the
    /// worker places at `{root}/{file_id}/{safe_name}` before the step
    /// runs. Empty for agent steps and jobs without files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_files: Vec<stroem_common::file_field::ClaimedInputFile>,
}

impl ClaimResponse {
    /// "No work for you": every field `None`. Also the answer to a released
    /// claim (spec § 7.2) — the worker simply polls again.
    fn no_work() -> Self {
        Self {
            workspace: None,
            job_id: None,
            task_name: None,
            step_name: None,
            action_name: None,
            action_type: None,
            action_image: None,
            action_spec: None,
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
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct StartStepRequest {
    pub worker_id: String,
    /// The claim's `retry_attempt`; absent from an older worker (not fenced).
    #[serde(default)]
    pub retry_attempt: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct CompleteStepRequest {
    pub output: Option<Secret<serde_json::Value>>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    /// The claim's `retry_attempt`; absent from an older worker (not fenced).
    #[serde(default)]
    pub retry_attempt: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct LogLineEntry {
    pub ts: String,
    pub stream: String,
    pub line: String,
}

#[derive(Debug, Deserialize)]
pub struct AppendLogRequest {
    pub lines: Secret<Vec<LogLineEntry>>,
    pub step_name: Option<String>,
}

#[derive(Serialize)]
struct LogEntry<'a> {
    ts: &'a str,
    stream: &'a str,
    step: &'a str,
    line: &'a str,
}

#[derive(Debug, Deserialize)]
pub struct CompleteJobRequest {
    pub output: Option<Secret<serde_json::Value>>,
}

/// POST /worker/jobs/:id/steps/:step/task-tool — Worker requests child job creation
#[derive(Debug, Deserialize)]
pub struct TaskToolRequest {
    pub task_name: String,
    pub input: Secret<serde_json::Value>,
}

#[derive(Debug, Serialize)]
pub struct TaskToolResponse {
    pub child_job_id: String,
}

/// POST /worker/jobs/:id/steps/:step/suspend — Worker suspends step for ask_user
#[derive(Debug, Deserialize)]
pub struct SuspendStepRequest {
    pub agent_state: Secret<serde_json::Value>,
    pub message: String,
}

/// POST /worker/jobs/:id/steps/:step/agent-state — Worker saves intermediate agent state
#[derive(Debug, Deserialize)]
pub struct SaveAgentStateRequest {
    pub agent_state: Secret<serde_json::Value>,
}

/// The four ability tokens we recognise, in agreement with
/// `compute_required_ability` in `stroem-common::validation`. Kept in
/// sync with the worker-side `WorkerConfig::validate` list.
const KNOWN_ABILITIES: &[&str] = &["script", "docker", "kubernetes", "agent"];

/// Shared implementation of the legacy `tags`-only compat split, used by
/// both `register_worker` and `claim_job`.
fn split_legacy_tags(capabilities: &[String], tags: &[String]) -> (Vec<String>, Vec<String>, bool) {
    if !capabilities.is_empty() {
        return (capabilities.to_vec(), tags.to_vec(), false);
    }
    let has_ability_in_tags = tags.iter().any(|t| KNOWN_ABILITIES.contains(&t.as_str()));
    if !has_ability_in_tags {
        return (capabilities.to_vec(), tags.to_vec(), false);
    }
    let mut caps: Vec<String> = Vec::new();
    let mut new_tags: Vec<String> = Vec::new();
    for t in tags {
        if KNOWN_ABILITIES.contains(&t.as_str()) {
            if !caps.iter().any(|c| c == t) {
                caps.push(t.clone());
            }
        } else {
            new_tags.push(t.clone());
        }
    }
    (caps, new_tags, true)
}

/// If a legacy worker (pre-041 binary) POSTs `tags: ["script","docker"]`
/// and no `capabilities:` field, split ability tokens out into
/// capabilities and demote the rest to taints. This is the rolling-upgrade
/// compat shim — without it, every old worker fails to register against a
/// new server and its in-flight steps get failed by the recovery sweep.
///
/// Returns `(capabilities, tags, migrated)`. `migrated=true` indicates
/// legacy input so callers can log a deprecation warning.
fn migrate_legacy_register(req: &RegisterRequest) -> (Vec<String>, Vec<String>, bool) {
    split_legacy_tags(&req.capabilities, &req.tags)
}

fn migrate_legacy_claim(req: &ClaimRequest) -> (Vec<String>, Vec<String>, bool) {
    split_legacy_tags(&req.capabilities, &req.tags)
}

/// POST /worker/register - Register a worker
#[tracing::instrument(skip(state))]
pub async fn register_worker(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RegisterRequest>,
) -> Result<impl IntoResponse, AppError> {
    let worker_id = Uuid::new_v4();

    let (capabilities, tags, migrated) = migrate_legacy_register(&req);
    if migrated {
        tracing::warn!(
            worker_name = %req.name,
            "Registered a pre-041 worker via the legacy `tags` payload. \
             Update this worker's config to declare `capabilities:` \
             explicitly — the compat shim will be removed in a future release."
        );
    }

    if capabilities.is_empty() {
        return Err(AppError::BadRequest(
            "worker registration requires at least one capability \
             (script, docker, kubernetes, agent)"
                .to_string(),
        ));
    }
    // Reject unknown capability tokens — otherwise a typo like
    // `"scipt"` silently persists into `worker.capabilities` and the
    // worker heartbeats healthy while claiming zero steps (`@>` never
    // matches). Same posture as the worker-side validate().
    for c in &capabilities {
        if !KNOWN_ABILITIES.contains(&c.as_str()) {
            return Err(AppError::BadRequest(format!(
                "unknown capability '{c}'. Known: {KNOWN_ABILITIES:?}"
            )));
        }
    }
    // Reject ability tokens accidentally left in tags — same rationale
    // as the worker-side check: they'd silently starve the worker.
    for t in &tags {
        if KNOWN_ABILITIES.contains(&t.as_str()) {
            return Err(AppError::BadRequest(format!(
                "`tags` entry '{t}' is an ability token, not a taint label. \
                 Move it into `capabilities`."
            )));
        }
    }
    WorkerRepo::register(
        &state.pool,
        worker_id,
        &req.name,
        &capabilities,
        &tags,
        req.exclusive,
        req.version.as_deref(),
    )
    .await
    .context("register worker")?;

    match &req.version {
        Some(v) => tracing::info!("Registered worker: {} ({}) v{}", req.name, worker_id, v),
        None => tracing::info!("Registered worker: {} ({})", req.name, worker_id),
    }

    Ok(Json(RegisterResponse {
        worker_id: worker_id.to_string(),
    }))
}

/// POST /worker/heartbeat - Update worker heartbeat
#[tracing::instrument(skip(state))]
pub async fn heartbeat(
    State(state): State<Arc<AppState>>,
    Json(req): Json<HeartbeatRequest>,
) -> Result<impl IntoResponse, AppError> {
    let worker_id = Uuid::parse_str(&req.worker_id)
        .map_err(|_| AppError::BadRequest("Invalid worker ID".into()))?;

    WorkerRepo::heartbeat(&state.pool, worker_id)
        .await
        .context("update heartbeat")?;

    Ok(Json(json!({"status": "ok"})))
}

/// Spec § 7.2: a step whose pin is unavailable on this replica is released
/// back to `ready` at most this many times, then fails (a job with no
/// timeout would otherwise loop forever on a dead remote).
pub(crate) const MAX_PIN_RELEASES: i32 = 30;
/// Delay before a released step may be claimed again.
pub(crate) const PIN_RELEASE_RETRY_SECS: i64 = 10;

/// Fixed text when the job's `job_input_file` rows cannot be read (spec
/// 2026-10-29 § 5.4): rendering without them would show a `file` value as its
/// id, so the claim is released (`release_or_fail_claim`) and fails with this
/// text only at the release cap. The cause goes to the server log only.
const INPUT_FILES_UNREADABLE: &str = "could not load the job's input files";

/// What `fail_claimed_step` needs besides the message (spec § 7.2, § 7.4).
struct ClaimFailure<'a> {
    /// The claim this request holds: the failure applies only while the row
    /// is still this claim (`fail_or_retry`'s `expected_claim`).
    claim: ClaimIdentity,
    /// Redaction values of every pin this claim loaded (job pin, step owner
    /// pin) — the live set alone misses a value that exists only at a ref.
    pin_secrets: &'a [String],
    /// Value-free sentence (`rendering::withheld_owner_error`) persisted,
    /// logged and returned INSTEAD of the error: an owner-side render error
    /// across a workspace boundary (spec § 7.2).
    withheld: Option<String>,
}

/// The live redaction values (`ws_set`) plus every loaded pin's: the
/// per-job set a claim-time message is scrubbed with (spec § 7.4, § 9).
fn claim_redaction_values(
    ws_set: &crate::workspace_set::WorkspaceSet<'_>,
    pin_secrets: &[String],
) -> Vec<String> {
    let mut values = crate::workspace_set::collect_redaction_values(ws_set);
    values.extend_from_slice(pin_secrets);
    values
}

/// Fail a step that was claimed but couldn't be rendered.
/// Marks the step as failed, logs the error, and triggers orchestration.
async fn fail_claimed_step(
    state: &Arc<AppState>,
    job_id: Uuid,
    step_name: &str,
    error_msg: &str,
    ws_set: &crate::workspace_set::WorkspaceSet<'_>,
    failure: &ClaimFailure<'_>,
) -> Response {
    // Tera's own text quotes the offending value in filter errors; the template
    // error is value-free since Tera 2 (spec 2026-10-06 § 3.2), and any other
    // value that reaches a message is scrubbed here, at the single choke point
    // every claim-time render failure passes through:
    // everything below persists or returns this string (job log,
    // `job_step.error_message`, `retry_history`, the 422 body), and only
    // `error_message` is masked again on read. The pins' own values join the
    // live set (spec § 7.4): a secret that exists only at a ref is not in it.
    let secret_values = claim_redaction_values(ws_set, failure.pin_secrets);
    let scrubbed = crate::workspace_set::redact_secrets_in_str(error_msg, &secret_values);

    tracing::error!(
        job_id = %job_id,
        step_name = %step_name,
        "Template rendering failed at claim time: {}",
        scrubbed
    );
    let shown: &str = failure.withheld.as_deref().unwrap_or(&scrubbed);
    state.append_server_log(job_id, shown).await;

    // Failure, retry decision and orchestration in one call: a retried step is
    // `ready` again and needs no orchestration. Applies only while the row is
    // still this running claim (a sweep may have moved it on meanwhile).
    if let Err(e) = state
        .settlement()
        .claimed_step_failed(job_id, step_name, shown, Some(failure.claim))
        .await
    {
        let orch_msg = format!("Failed to orchestrate after render failure: {:#}", e);
        tracing::error!("{}", orch_msg);
        state.append_server_log(job_id, &orch_msg).await;
    }

    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"error": shown})),
    )
        .into_response()
}

/// Append the collision diagnostics gathered so far, then fail the step.
/// A step named like a framework key is a plausible cause of the very render
/// error being reported, so the lines must not be lost on the failure path.
async fn fail_claimed_step_with_collisions(
    state: &Arc<AppState>,
    job_id: Uuid,
    step_name: &str,
    error_msg: &str,
    ws_set: &crate::workspace_set::WorkspaceSet<'_>,
    failure: &ClaimFailure<'_>,
    mut collision_lines: Vec<String>,
) -> Response {
    collision_lines.sort();
    collision_lines.dedup();
    for line in &collision_lines {
        state.append_server_log(job_id, line).await;
        tracing::warn!(job_id = %job_id, "{line}");
    }
    fail_claimed_step(state, job_id, step_name, error_msg, ws_set, failure).await
}

/// Spec § 7.2: a pin this claim needs could not be loaded on this replica.
/// Transient (`PinError::is_transient`) → release the claim back to `ready`
/// instead of failing the job; permanent → fail the step like any claim-time
/// failure. `ws` / `pin` name the config that failed (job pin or step pin);
/// `err` comes from `config_for_user`, so a `PinLoadFailed` is already its
/// fixed, value-free sentence. `failure.pin_secrets` holds the redaction
/// values of the pins this claim DID load (F37: the job pin when a step pin
/// fails); the message is scrubbed with them and the live set.
async fn pin_failure(
    state: &Arc<AppState>,
    job: &JobRow,
    step: &JobStepRow,
    ws: &str,
    pin: Option<&PinRef>,
    failure: &ClaimFailure<'_>,
    err: anyhow::Error,
) -> Result<Response, AppError> {
    let label = match pin {
        Some(p) => crate::workspace::pins::pin_label(ws, p),
        None => ws.to_string(),
    };
    let ws_set =
        crate::workspace_set::WorkspaceSet::load(&state.workspaces, &job.workspace, None).await;
    let transient = err
        .downcast_ref::<PinError>()
        .is_some_and(PinError::is_transient);

    if !transient {
        let msg = match pin {
            Some(p) => crate::workspace::pins::cannot_be_loaded(ws, p, &err),
            None => format!("[pin] {label} cannot be loaded: {err:#}"),
        };
        return Ok(
            fail_claimed_step(state, job.job_id, &step.step_name, &msg, &ws_set, failure).await,
        );
    }
    let secrets = claim_redaction_values(&ws_set, failure.pin_secrets);
    let detail = crate::workspace_set::redact_secrets_in_str(&format!("{err:#}"), &secrets);

    release_or_fail_claim(
        state,
        job.job_id,
        &step.step_name,
        &ws_set,
        failure,
        ReleaseTexts {
            what: "pin failure",
            retrying: format!("[pin] {label} not available yet on this server, retrying: {detail}"),
            cancelled: format!(
                "[pin] {label} not available and the job was cancelled; step '{}' cancelled",
                step.step_name
            ),
            cap_reached: format!(
                "[pin] {label} still unavailable after {MAX_PIN_RELEASES} attempts: {detail}"
            ),
        },
    )
    .await
}

/// The job-log lines of a released claim (`release_or_fail_claim`).
struct ReleaseTexts {
    /// What failed, for the release's own DB-error context.
    what: &'static str,
    /// Logged when the step is back in `ready`.
    retrying: String,
    /// Logged when the job was cancelled meanwhile.
    cancelled: String,
    /// The step's failure message once `MAX_PIN_RELEASES` is reached.
    cap_reached: String,
}

/// A TRANSIENT claim-time failure (spec 2026-10-02 § 7.2; spec 2026-10-29
/// § 5.4): release the claim back to `ready` after `PIN_RELEASE_RETRY_SECS`
/// without consuming a retry attempt (`JobStepRepo::release_claim`). A job
/// cancelled meanwhile cancels the step; past `MAX_PIN_RELEASES` the step
/// fails like any claim-time failure. Every text must already be
/// value-free or scrubbed.
async fn release_or_fail_claim(
    state: &Arc<AppState>,
    job_id: Uuid,
    step_name: &str,
    ws_set: &crate::workspace_set::WorkspaceSet<'_>,
    failure: &ClaimFailure<'_>,
    texts: ReleaseTexts,
) -> Result<Response, AppError> {
    let outcome = JobStepRepo::release_claim(
        &state.pool,
        job_id,
        step_name,
        failure.claim,
        chrono::Duration::seconds(PIN_RELEASE_RETRY_SECS),
        MAX_PIN_RELEASES,
    )
    .await
    .with_context(|| format!("release claim after {}", texts.what))?;

    match outcome {
        ReleaseOutcome::Released => {
            tracing::warn!(job_id = %job_id, step_name = %step_name, "{}", texts.retrying);
            state.append_server_log(job_id, &texts.retrying).await;
            Ok(Json(ClaimResponse::no_work()).into_response())
        }
        ReleaseOutcome::Cancelled => {
            state.append_server_log(job_id, &texts.cancelled).await;
            // The step (and its unclaimed siblings) are terminal now: let the
            // drain gate see it and run terminal handling.
            if let Err(e) = state.settlement().step_settled(job_id, step_name).await {
                tracing::error!(job_id = %job_id, "settle after cancelled release: {:#}", e);
            }
            Ok(Json(ClaimResponse::no_work()).into_response())
        }
        ReleaseOutcome::CapReached => Ok(fail_claimed_step(
            state,
            job_id,
            step_name,
            &texts.cap_reached,
            ws_set,
            failure,
        )
        .await),
        ReleaseOutcome::NotApplied => Ok(Json(ClaimResponse::no_work()).into_response()),
    }
}

/// A claim of a step whose job is no longer `pending`/`running`: the step is
/// not run. `release_claim` takes the job row `FOR SHARE` and, for a terminal
/// job, cancels this step and every pending/ready/suspended sibling; then
/// terminal handling runs (the drain gate sees no claimed step any more).
///
/// Its own task, like [`select_pinned_claim_configs`]: terminal handling can
/// wait on the job's pin, and a worker that hangs up must not drop it half
/// way — every step is terminal by then, so no later claim comes back to the
/// job. The diagnostic goes to tracing only, never to the job log: terminal
/// handling (this task's, or a concurrent one) closes and archives that log,
/// and a late line would reopen it.
async fn cancel_claim_of_terminal_job(
    state: &Arc<AppState>,
    step: &JobStepRow,
    claim: ClaimIdentity,
) -> Result<Response, AppError> {
    let (state, job_id, step_name) = (Arc::clone(state), step.job_id, step.step_name.clone());
    tokio::spawn(async move {
        let outcome = JobStepRepo::release_claim(
            &state.pool,
            job_id,
            &step_name,
            claim,
            chrono::Duration::zero(),
            MAX_PIN_RELEASES,
        )
        .await
        .context("cancel claim of a terminal job")?;
        if outcome != ReleaseOutcome::Cancelled {
            return anyhow::Ok(());
        }
        tracing::info!(
            job_id = %job_id,
            step = %step_name,
            "step claimed after its job ended; step cancelled"
        );
        if let Err(e) = state.settlement().step_settled(job_id, &step_name).await {
            tracing::error!(job_id = %job_id, "settle after cancelled claim: {:#}", e);
        }
        anyhow::Ok(())
    })
    .await
    .context("cancel claim of a terminal job: task")??;
    Ok(Json(ClaimResponse::no_work()).into_response())
}

/// The configs a claim renders with (spec § 7.2 table), plus the redaction
/// values of every pin among them.
struct ClaimConfigs {
    ws_handle: Option<ConfigHandle>,
    owner_handle: Option<ConfigHandle>,
    /// The owner config IS the job's: a local step, or the job's own
    /// workspace at the job's own pin (live, or a self-qualified name that
    /// inherits the job pin — `action_ref` set does not mean "explicitly
    /// ref'd", F36).
    owner_is_job_config: bool,
    /// R5: the complete redaction values of every pin loaded — secrets plus
    /// `secret: true` connection properties, whichever workspace types the
    /// connection — not a pin's own secret map alone.
    pin_secrets: Vec<String>,
}

/// How a claim's config selection ends: the configs to render with, or the
/// answer `pin_failure` already decided (a released claim, a failed step).
enum ClaimSelection {
    Configs(ClaimConfigs),
    Answered(Result<Response, AppError>),
}

/// `config_for_user`, bounded by the claim's `deadline` (spec § 7.2). A
/// pinned load runs in its own task, so a claim that stops waiting does not
/// abandon it: it finishes and warms the cache for the next claim. Running
/// out of time is transient (`PinUnavailable`): the claim is released.
async fn config_by_deadline(
    state: &Arc<AppState>,
    ws: &str,
    pin: Option<&PinRef>,
    deadline: tokio::time::Instant,
) -> anyhow::Result<Option<ConfigHandle>> {
    let Some(pin) = pin else {
        // Live: an in-memory snapshot read, nothing to bound.
        return state.workspaces.config_for_user(ws, None).await;
    };
    let load = {
        let (state, ws, pin) = (Arc::clone(state), ws.to_string(), pin.clone());
        tokio::spawn(async move { state.workspaces.config_for_user(&ws, Some(&pin)).await })
    };
    let unavailable = |message: String| -> anyhow::Error {
        PinError::PinUnavailable {
            workspace: ws.to_string(),
            message,
        }
        .into()
    };
    match tokio::time::timeout_at(deadline, load).await {
        Ok(Ok(loaded)) => loaded,
        Ok(Err(join)) => Err(unavailable(format!("the pin load task failed: {join}"))),
        Err(_elapsed) => Err(unavailable(
            "its load did not finish within the claim budget \
             (`pin_store.claim_load_budget_secs`) and goes on in the background"
                .to_string(),
        )),
    }
}

/// Spec § 7.2 table: the job's own config (its pin when the job is pinned)
/// and the step's owner config (its action pin, else the owner's live
/// config), each pin loaded by `deadline`. A pin that cannot be loaded ends
/// the claim here through `pin_failure`; `Answered` carries that answer.
async fn select_claim_configs(
    state: &Arc<AppState>,
    job: &JobRow,
    step: &JobStepRow,
    claim: ClaimIdentity,
    deadline: tokio::time::Instant,
) -> ClaimSelection {
    let job_pin = PinRef::of_job(job);
    let ws_handle =
        match config_by_deadline(state, &job.workspace, job_pin.as_ref(), deadline).await {
            Ok(handle) => handle,
            Err(e) => {
                let failure = ClaimFailure {
                    claim,
                    pin_secrets: &[],
                    withheld: None,
                };
                return ClaimSelection::Answered(
                    pin_failure(
                        state,
                        job,
                        step,
                        &job.workspace,
                        job_pin.as_ref(),
                        &failure,
                        e,
                    )
                    .await,
                );
            }
        };
    let mut pin_secrets: Vec<String> = Vec::new();
    if let Some(ConfigHandle::Pinned(pinned)) = &ws_handle {
        pin_secrets.extend(
            state
                .workspaces
                .pin_redaction_values(&job.workspace, pinned)
                .await,
        );
    }

    // The workspace whose config + tarball this step's action belongs to. For
    // a cross-workspace or ref'd step (action `owner.name`, or `ref:`) that's
    // the OWNER; for a local step `action_workspace` is NULL so it is the
    // job's own (possibly pinned) config.
    let owner_ws_name = step.action_workspace.as_deref().unwrap_or(&job.workspace);
    let step_pin = PinRef::of_step_action(step);
    let owner_is_job_config =
        step.action_workspace.is_none() || (owner_ws_name == job.workspace && step_pin == job_pin);
    let owner_handle = if owner_is_job_config {
        ws_handle.clone()
    } else {
        match config_by_deadline(state, owner_ws_name, step_pin.as_ref(), deadline).await {
            Ok(handle) => handle,
            Err(e) => {
                let failure = ClaimFailure {
                    claim,
                    pin_secrets: &pin_secrets,
                    withheld: None,
                };
                return ClaimSelection::Answered(
                    pin_failure(
                        state,
                        job,
                        step,
                        owner_ws_name,
                        step_pin.as_ref(),
                        &failure,
                        e,
                    )
                    .await,
                );
            }
        }
    };
    // F46: the owner's own pass only for a config other than the job's, so
    // the job pin's set is never built twice.
    if !owner_is_job_config {
        if let Some(ConfigHandle::Pinned(pinned)) = &owner_handle {
            pin_secrets.extend(
                state
                    .workspaces
                    .pin_redaction_values(owner_ws_name, pinned)
                    .await,
            );
        }
    }
    ClaimSelection::Configs(ClaimConfigs {
        ws_handle,
        owner_handle,
        owner_is_job_config,
        pin_secrets,
    })
}

/// [`select_claim_configs`] for a claim that loads a pin, run as its own
/// task so a dropped handler cannot strand the step `running` under a live,
/// heartbeating worker that never got it (the worker hung up mid-load).
/// The task still releases or fails the step itself; and when the configs
/// did load but nobody is left to receive them, it releases the claim.
async fn select_pinned_claim_configs(
    state: &Arc<AppState>,
    job: &JobRow,
    step: &JobStepRow,
    claim: ClaimIdentity,
    deadline: tokio::time::Instant,
) -> Result<ClaimSelection, AppError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (state_t, job_t, step_t) = (Arc::clone(state), job.clone(), step.clone());
    tokio::spawn(async move {
        let selected = select_claim_configs(&state_t, &job_t, &step_t, claim, deadline).await;
        let Err(ClaimSelection::Configs(configs)) = tx.send(selected) else {
            return;
        };
        // The handler is gone, so is the worker's request: give the step
        // back. Named after the step's pin when it has one, else the job's.
        let (ws, pin) = match PinRef::of_step_action(&step_t) {
            Some(pin) => (
                step_t
                    .action_workspace
                    .clone()
                    .unwrap_or_else(|| job_t.workspace.clone()),
                Some(pin),
            ),
            None => (job_t.workspace.clone(), PinRef::of_job(&job_t)),
        };
        let lost = PinError::PinUnavailable {
            workspace: ws.clone(),
            message: "the claiming worker stopped waiting before its configuration loaded"
                .to_string(),
        };
        let failure = ClaimFailure {
            claim,
            pin_secrets: &configs.pin_secrets,
            withheld: None,
        };
        if let Err(e) = pin_failure(
            &state_t,
            &job_t,
            &step_t,
            &ws,
            pin.as_ref(),
            &failure,
            lost.into(),
        )
        .await
        {
            tracing::error!(
                job_id = %job_t.job_id,
                step_name = %step_t.step_name,
                "release of an unanswered claim failed: {:?}",
                e
            );
        }
    });
    rx.await.map_err(|_| {
        AppError::Internal(anyhow::anyhow!(
            "claim config selection for step '{}' of job {} ended without an answer",
            step.step_name,
            job.job_id
        ))
    })
}

/// POST /worker/jobs/claim - Claim next ready step
#[tracing::instrument(skip(state))]
pub async fn claim_job(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ClaimRequest>,
) -> Result<Response, AppError> {
    let worker_id = Uuid::parse_str(&req.worker_id)
        .map_err(|_| AppError::BadRequest("Invalid worker ID".into()))?;

    // Same compat shim as /worker/register: legacy `tags: ["script",...]`
    // payloads (pre-041 worker binaries) get split into capabilities +
    // tags on the fly. This is essential during rolling upgrades — old
    // workers keep claiming until they're rolled.
    let (capabilities, tags, migrated) = migrate_legacy_claim(&req);
    if migrated {
        tracing::warn!(
            worker_id = %worker_id,
            "Claim from a pre-041 worker via the legacy `tags` payload; migrating on the fly."
        );
    }

    // Match /worker/register's guardrails: empty capabilities can never
    // match (SQL `@>` fails), so a request that would silently spin the
    // poll loop is rejected up front with a clear 400.
    if capabilities.is_empty() {
        return Err(AppError::BadRequest(
            "claim requires at least one capability (script, docker, kubernetes, agent)"
                .to_string(),
        ));
    }

    // The claim SQL matches the capabilities this REQUEST carries, so an
    // unknown token could claim rows no worker should — a deferred step
    // carries `required_ability = 'deferred'` (spec 2026-10-15 D9). Same
    // check and message as /worker/register; a real worker always sends its
    // registered (validated) capabilities.
    if let Some(c) = capabilities
        .iter()
        .find(|c| !KNOWN_ABILITIES.contains(&c.as_str()))
    {
        return Err(AppError::BadRequest(format!(
            "unknown capability '{c}'. Known: {KNOWN_ABILITIES:?}"
        )));
    }

    // Spec 2026-10-29 § 5.2: where the worker places a local step's input
    // files. Rejected before any step is claimed, so none is left running.
    if req
        .inputs_dir
        .as_deref()
        .is_some_and(|dir| !std::path::Path::new(dir).is_absolute())
    {
        return Err(AppError::BadRequest(
            "inputs_dir must be an absolute path".to_string(),
        ));
    }

    let step = match JobStepRepo::claim_ready_step(
        &state.pool,
        &capabilities,
        &tags,
        req.exclusive,
        worker_id,
    )
    .await
    .context("claim ready step")?
    {
        Some(step) => step,
        None => return Ok(Json(ClaimResponse::no_work()).into_response()),
    };

    tracing::info!(
        "Worker {} claimed step {} from job {}",
        worker_id,
        step.step_name,
        step.job_id
    );

    // The claim this request holds (spec § 7.2): every later write that acts
    // on this step — release, failure — applies only while the row is still it.
    let claim = ClaimIdentity {
        worker_id,
        started_at: step.started_at.context("claimed step has no started_at")?,
    };

    // Get the job to access task_name, workspace, and job input
    let job = match JobRepo::get(&state.pool, step.job_id)
        .await
        .context("get job for claimed step")?
    {
        Some(j) => j,
        None => {
            tracing::error!("Job {} not found", step.job_id);
            return Err(AppError::Internal(anyhow::anyhow!(
                "Job {} not found after claim",
                step.job_id
            )));
        }
    };

    // A `ready` row of a job that is no longer live: a retry that committed
    // just before a cancel, a cancel interrupted between its job write and its
    // step writes, or an agent step that a late tool result put back to
    // `ready`. Never run it: cancel it and its siblings under the job lock
    // (`release_claim`'s terminal-job branch) and finish the job.
    if !matches!(job.status.as_str(), "pending" | "running") {
        return cancel_claim_of_terminal_job(&state, &step, claim).await;
    }

    // Spec § 7.2: the job's own config (its pin when the job is pinned) and
    // the step's owner config (its action pin, else the owner's live config).
    // Pin loads are bounded by the claim budget, below the worker's request
    // timeout; a pin that cannot be loaded releases the claim (transient) or
    // fails the step (permanent) — `pin_failure`.
    let deadline = tokio::time::Instant::now() + state.config.claim_pin_load_budget();
    let selected = if PinRef::of_job(&job).is_none() && PinRef::of_step_action(&step).is_none() {
        // No pin: live snapshot reads only, nothing that can outlast the worker.
        select_claim_configs(&state, &job, &step, claim, deadline).await
    } else {
        select_pinned_claim_configs(&state, &job, &step, claim, deadline).await?
    };
    let ClaimConfigs {
        ws_handle,
        owner_handle,
        owner_is_job_config,
        pin_secrets,
    } = match selected {
        ClaimSelection::Configs(configs) => configs,
        ClaimSelection::Answered(answer) => return answer,
    };
    let owner_ws_name = step
        .action_workspace
        .clone()
        .unwrap_or_else(|| job.workspace.clone());
    // Spec § 7.2: an error raised rendering the action OWNER's templates is
    // withheld once that owner is another workspace (pinned or live). The
    // boundary is the workspace NAME — an own-workspace ref crosses none.
    let owner_side_withheld = || {
        (owner_ws_name != job.workspace)
            .then(|| rendering::withheld_owner_error(&step.action_name, &owner_ws_name))
    };
    let ws_config = ws_handle.as_ref().map(ConfigHandle::arc);
    let owner_config = owner_handle.as_ref().map(ConfigHandle::arc);

    // Snapshot of every workspace config: cross-workspace connection references
    // in this step's input resolve against it (gated by `shared`).
    let ws_set = crate::workspace_set::WorkspaceSet::load(
        &state.workspaces,
        &job.workspace,
        ws_config.as_deref(),
    )
    .await;

    // F47: an owner whose config is not available (a live owner that failed
    // to load) fails here, before ANY action lookup — never a fall-through to
    // the caller's config by the step's full name. A pinned owner that cannot
    // load was handled above.
    if !owner_is_job_config && owner_config.is_none() {
        let msg = format!(
            "Failed to prepare action input: action owner: workspace '{}' is not available",
            owner_ws_name
        );
        return Ok(fail_claimed_step(
            &state,
            step.job_id,
            &step.step_name,
            &msg,
            &ws_set,
            &ClaimFailure {
                claim,
                pin_secrets: &pin_secrets,
                withheld: None,
            },
        )
        .await);
    }

    // ── Input files (spec 2026-10-29 § 5.2 – § 5.4, § 6.5) ──────────────────
    // Loaded before any rendering: without them a `file` value would render
    // as its id. Every runner step gets every file of its job (U9) under its
    // runner's root; an agent step gets none and renders under `/inputs`.
    let is_agent = step.action_type == "agent";
    // A read error is transient (a DB blip) and hits every job, file fields
    // or not (spec § 12): release the claim like an unavailable pin, never
    // fail the step on the first error.
    let attachments = match crate::input_files::load_attachments(&state.pool, step.job_id).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(
                job_id = %step.job_id,
                step_name = %step.step_name,
                "Failed to load the job's input files at claim: {:#}",
                e
            );
            return release_or_fail_claim(
                &state,
                step.job_id,
                &step.step_name,
                &ws_set,
                &ClaimFailure {
                    claim,
                    pin_secrets: &pin_secrets,
                    withheld: None,
                },
                ReleaseTexts {
                    what: "an input-file read failure",
                    retrying: format!("[files] {INPUT_FILES_UNREADABLE}, retrying"),
                    cancelled: format!(
                        "[files] {INPUT_FILES_UNREADABLE} and the job was cancelled; step '{}' cancelled",
                        step.step_name
                    ),
                    cap_reached: format!(
                        "{INPUT_FILES_UNREADABLE} after {MAX_PIN_RELEASES} attempts"
                    ),
                },
            )
            .await;
        }
    };
    // Safety net behind the creation check (spec § 4.3): a job with files on
    // a server without file storage (e.g. restarted without its archive
    // config) can never deliver them — every download would answer 503 until
    // the worker gives up. Fail here, with the real cause.
    if !is_agent && !attachments.is_empty() && state.input_blob.is_none() {
        return Ok(fail_claimed_step(
            &state,
            step.job_id,
            &step.step_name,
            crate::input_files::STORAGE_NOT_CONFIGURED,
            &ws_set,
            &ClaimFailure {
                claim,
                pin_secrets: &pin_secrets,
                withheld: None,
            },
        )
        .await);
    }
    // `inputs_dir` in the request is the worker's "I place input files"
    // signal, whatever the step's root: an older worker would run the step
    // without them. An ordinary claim failure — no release, which would loop
    // on a fleet of old workers.
    if !is_agent && !attachments.is_empty() && req.inputs_dir.is_none() {
        return Ok(fail_claimed_step(
            &state,
            step.job_id,
            &step.step_name,
            rendering::OLD_WORKER_INPUTS,
            &ws_set,
            &ClaimFailure {
                claim,
                pin_secrets: &pin_secrets,
                withheld: None,
            },
        )
        .await);
    }
    let inputs_root = if is_agent {
        None
    } else {
        rendering::inputs_root(
            &step.action_type,
            Some(step.runner.as_str()),
            req.inputs_dir.as_deref(),
        )
    }
    .unwrap_or_else(|| stroem_common::file_field::CANONICAL_INPUTS_ROOT.to_string());
    let input_files = if is_agent {
        Vec::new()
    } else {
        crate::input_files::claimed_files(&attachments)
    };

    // Fetch all steps once — reused for both the template context and agent rendering.
    let all_steps_for_job = JobStepRepo::get_steps_for_job(&state.pool, step.job_id)
        .await
        .unwrap_or_default();

    // ── Snapshot resolution (spec §3.4) ─────────────────────────────────────
    // Pool-only. The archive is consulted ONLY for a row that predates
    // migration 047 (has_json without a persisted sidecar), for rendering,
    // and never written back — see spec §4.6 for why a backfill is unsafe.
    let mut snapshots = crate::render_context::latest_snapshots(
        &state.pool,
        &job.workspace,
        &job.task_name,
        job.git_ref.as_deref(),
        "claim",
    )
    .await;
    if let Some(ref storage) = state.state_storage {
        for snap in [snapshots.task.as_mut(), snapshots.global.as_mut()]
            .into_iter()
            .flatten()
        {
            if snap.has_json && snap.json.is_none() {
                match storage.retrieve(&snap.storage_key).await {
                    Ok(Some(data)) => snap.json = super::state::extract_state_json(&data),
                    Ok(None) => {}
                    Err(e) => tracing::warn!(
                        "Failed to retrieve legacy state snapshot for Tera context: {:#}",
                        e
                    ),
                }
            }
        }
    }
    snapshots.files = crate::input_files::job_files(&attachments, &inputs_root);
    // The worker only needs these to download the archive blob, which is
    // impossible without configured storage; rendering from the persisted
    // sidecar (above) is correct either way, so resolution stays unconditional.
    let (state_storage_key, state_has_json, global_state_storage_key, global_state_has_json) =
        if state.state_storage.is_some() {
            (
                snapshots.task.as_ref().map(|s| s.storage_key.clone()),
                snapshots.task.as_ref().map(|s| s.has_json),
                snapshots.global.as_ref().map(|s| s.storage_key.clone()),
                snapshots.global.as_ref().map(|s| s.has_json),
            )
        } else {
            (None, None, None, None)
        };

    // One JobContext per claim; one build per scope (spec §3.2).
    let empty_secrets: std::collections::HashMap<String, serde_json::Value> = Default::default();
    let job_ctx = crate::render_context::JobContext {
        job_id: step.job_id,
        job_input: job.input.as_ref(),
        caller_secrets: ws_config
            .as_ref()
            .map(|w| &w.secrets)
            .unwrap_or(&empty_secrets),
        owner_secrets: owner_config
            .as_ref()
            .map(|w| &w.secrets)
            .unwrap_or(&empty_secrets),
        snapshots: &snapshots,
        job_revision: job.revision.as_deref(),
        job_ref: job.git_ref.as_deref(),
    };
    let step_views = crate::render_context::views(&all_steps_for_job);
    let loop_slot = crate::render_context::LoopSlot::of(&step);
    let mut collision_lines: Vec<String> = Vec::new();

    // Spec 2026-10-06-json-input-type D10: one schema, read once, from the
    // persisted action definition. An unreadable one fails the claim.
    let input_schema = match rendering::step_input_schema(&step) {
        Ok(s) => s,
        Err(e) => {
            return Ok(fail_claimed_step_with_collisions(
                &state,
                step.job_id,
                &step.step_name,
                &e.to_string(),
                &ws_set,
                &ClaimFailure {
                    claim,
                    pin_secrets: &pin_secrets,
                    withheld: None,
                },
                std::mem::take(&mut collision_lines),
            )
            .await);
        }
    };

    // Render step input and apply action defaults
    let rendered_input = if let Some(ref workspace) = ws_config {
        let prep = rendering::PrepareContext {
            workspace,
            task_name: &job.task_name,
            step: &step,
            job_input: job.input.as_ref(),
            // Gate on the DB column (the TRUE cross-workspace signal), NOT on
            // whether `owner_config` is populated: for a LOCAL step the column
            // is NULL but `owner_config == Some(caller)`. `None` keeps
            // `action_owner` unset for local steps (role scoping); nothing is
            // looked up by action name any more (the schema is persisted).
            action_workspace: if step.action_workspace.is_some() {
                owner_config.as_deref()
            } else {
                None
            },
            action_workspace_name: if step.action_workspace.is_some() {
                step.action_workspace.as_deref()
            } else {
                None
            },
            lookup: &ws_set,
            input_schema: input_schema.as_ref(),
            files: &snapshots.files,
        };

        let input_ctx = crate::render_context::build(
            &job_ctx,
            &step_views,
            loop_slot,
            crate::render_context::Scope::StepInput,
        );
        collision_lines.extend(input_ctx.log_lines());

        let raw_input = match rendering::render_step_input(&input_ctx, &prep) {
            Ok(input) => input,
            Err(e) => {
                let msg = format!("Failed to render step input template: {:#}", e);
                return Ok(fail_claimed_step_with_collisions(
                    &state,
                    step.job_id,
                    &step.step_name,
                    &msg,
                    &ws_set,
                    &ClaimFailure {
                        claim,
                        pin_secrets: &pin_secrets,
                        withheld: None,
                    },
                    std::mem::take(&mut collision_lines),
                )
                .await);
            }
        };

        match rendering::prepare_step_action_input(raw_input, &prep) {
            Ok(input) => input,
            Err(e) => {
                let msg = format!("{:#}", e);
                // By origin: only the owner's defaults merge / owner
                // connection pass is owner-side; a bad caller-supplied value
                // is the caller's own.
                let withheld = if rendering::is_owner_side_prepare_error(&e) {
                    owner_side_withheld()
                } else {
                    None
                };
                return Ok(fail_claimed_step_with_collisions(
                    &state,
                    step.job_id,
                    &step.step_name,
                    &msg,
                    &ws_set,
                    &ClaimFailure {
                        claim,
                        pin_secrets: &pin_secrets,
                        withheld,
                    },
                    std::mem::take(&mut collision_lines),
                )
                .await);
            }
        }
    } else {
        step.input.clone()
    };

    // Action body: prepared input, OWNER secrets (spec §3.2).
    let body_ctx = crate::render_context::build(
        &job_ctx,
        &step_views,
        loop_slot,
        crate::render_context::Scope::ActionBody {
            prepared_input: rendered_input.as_ref(),
            action_schema: input_schema.as_ref(),
        },
    );
    collision_lines.extend(body_ctx.log_lines());

    // Render action_spec env/cmd/script/manifest templates. The action body
    // and image are the owner's templates rendered with the owner's secrets:
    // the call site is the origin.
    let rendered_action_spec =
        match rendering::render_action_spec(step.action_spec.as_ref(), &body_ctx) {
            Ok(spec) => spec,
            Err(e) => {
                let msg = format!("{:#}", e);
                return Ok(fail_claimed_step_with_collisions(
                    &state,
                    step.job_id,
                    &step.step_name,
                    &msg,
                    &ws_set,
                    &ClaimFailure {
                        claim,
                        pin_secrets: &pin_secrets,
                        withheld: owner_side_withheld(),
                    },
                    std::mem::take(&mut collision_lines),
                )
                .await);
            }
        };

    // Render action_image templates (e.g. {{ input.image_tag }})
    let rendered_image = match rendering::render_image(step.action_image.as_deref(), &body_ctx) {
        Ok(img) => img,
        Err(e) => {
            let msg = format!("{:#}", e);
            return Ok(fail_claimed_step_with_collisions(
                &state,
                step.job_id,
                &step.step_name,
                &msg,
                &ws_set,
                &ClaimFailure {
                    claim,
                    pin_secrets: &pin_secrets,
                    withheld: owner_side_withheld(),
                },
                std::mem::take(&mut collision_lines),
            )
            .await);
        }
    };

    // Persist rendered input to DB so the job detail API can return it.
    // Done after all rendering succeeds — avoids writing rendered input for steps that fail.
    if let Err(e) = JobStepRepo::update_input(
        &state.pool,
        step.job_id,
        &step.step_name,
        rendered_input.clone(),
    )
    .await
    {
        tracing::warn!("Failed to persist rendered input: {:#}", e);
    }

    // ── Agent step rendering ─────────────────────────────────────────
    // For agent steps, resolve templates server-side and populate extra fields.
    let (
        agent_provider_name,
        agent_prompt,
        agent_system_prompt,
        mcp_servers_val,
        agent_state_val,
        agent_tool_tasks,
    ) = if step.action_type == "agent" {
        // Deserialize action spec to get agent fields
        let action_def: Option<stroem_common::models::workflow::ActionDef> = rendered_action_spec
            .as_ref()
            .and_then(|s| serde_json::from_value(s.clone()).ok());

        let provider_name = action_def.as_ref().and_then(|a| a.provider.clone());

        let prompt_ctx = crate::render_context::build(
            &job_ctx,
            &step_views,
            loop_slot,
            crate::render_context::Scope::AgentPrompt,
        );
        collision_lines.extend(prompt_ctx.log_lines());
        let render_ctx = prompt_ctx.as_value();

        // Render prompt and system_prompt templates. A render failure is an
        // author error: fail the step with the real cause instead of swallowing
        // it into `None` (see `render_agent_prompts`).
        let (prompt, system) = match render_agent_prompts(action_def.as_ref(), render_ctx) {
            Ok(pair) => pair,
            Err(e) => {
                let msg = format!("{:#}", e);
                return Ok(fail_claimed_step_with_collisions(
                    &state,
                    step.job_id,
                    &step.step_name,
                    &msg,
                    &ws_set,
                    &ClaimFailure {
                        claim,
                        pin_secrets: &pin_secrets,
                        // Prompts render in the CALLER's context (job input,
                        // caller secrets — `Scope::AgentPrompt`): not
                        // owner-side, so visible, scrubbed.
                        withheld: None,
                    },
                    std::mem::take(&mut collision_lines),
                )
                .await);
            }
        };

        // MCP servers: only send servers referenced by the step's tools
        let mcp = if let (Some(ref action), Some(ref ws)) = (&action_def, &ws_config) {
            let referenced: std::collections::HashSet<&str> = action
                .tools
                .iter()
                .filter_map(|t| match t {
                    stroem_common::models::workflow::AgentToolRef::Mcp { mcp } => {
                        Some(mcp.as_str())
                    }
                    _ => None,
                })
                .collect();
            if referenced.is_empty() {
                None
            } else {
                let filtered: std::collections::HashMap<_, _> = ws
                    .mcp_servers
                    .iter()
                    .filter(|(name, _)| referenced.contains(name.as_str()))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if filtered.is_empty() {
                    None
                } else {
                    Some(filtered)
                }
            }
        } else {
            None
        };

        // Agent state for resume (from DB)
        let agent_st = step.agent_state.clone();

        // Build task tool infos for LLM tool definitions
        let task_tools = if let (Some(ref action), Some(ref workspace)) = (&action_def, &ws_config)
        {
            let mut tools_map = serde_json::Map::new();
            for tool_ref in &action.tools {
                if let stroem_common::models::workflow::AgentToolRef::Task { git_ref: _, task } =
                    tool_ref
                {
                    if let Some(task_def) = workspace.tasks.get(task) {
                        tools_map.insert(task.clone(), serde_json::json!({
                                "description": task_def.description,
                                "input": stroem_agent::tools::input_schema_to_json_schema(&task_def.input),
                            }));
                    }
                }
            }
            if tools_map.is_empty() {
                None
            } else {
                Some(serde_json::Value::Object(tools_map))
            }
        } else {
            None
        };

        (provider_name, prompt, system, mcp, agent_st, task_tools)
    } else {
        (None, None, None, None, None, None)
    };

    // ── Event source metadata ────────────────────────────────────────────────
    // When this step belongs to an event source consumer job, surface the
    // `_event_source` metadata from the job input so the worker can activate
    // stdout JSON-line interception. The worker reads `event_source_config.env`
    // directly — no separate `env_overrides` field is needed.
    let event_source_config = if job.source_type == "event_source" {
        job.input
            .as_ref()
            .and_then(|v| v.get("_event_source"))
            .cloned()
    } else {
        None
    };

    // A step whose name shadows a template variable is reported once per claim,
    // not once per scope (the same step collides in every build). The claim
    // path is the one entry with job-log access, so it re-emits warn-level
    // visibility here even though `render_context::build` itself only debug!s
    // (spec §3.3 rule 1) — a cascade pass would otherwise warn on every pass.
    collision_lines.sort();
    collision_lines.dedup();
    for line in &collision_lines {
        state.append_server_log(step.job_id, line).await;
        tracing::warn!(job_id = %step.job_id, "{line}");
    }

    Ok(Json(ClaimResponse {
        // Tell the worker which workspace tarball to fetch: the action's OWNER
        // (== caller for local steps) at the pinned revision recorded on the step.
        workspace: Some(owner_ws_name),
        job_id: Some(step.job_id.to_string()),
        task_name: Some(job.task_name),
        step_name: Some(step.step_name),
        action_name: Some(step.action_name),
        action_type: Some(step.action_type),
        action_image: rendered_image,
        action_spec: rendered_action_spec.map(Secret::new),
        input: rendered_input.map(Secret::new),
        runner: Some(step.runner),
        timeout_secs: step.timeout_secs,
        revision: step
            .action_revision
            .clone()
            .or_else(|| job.revision.clone()),
        retry_attempt: Some(step.retry_attempt),
        agent_provider_name,
        agent_prompt: agent_prompt.map(Secret::new),
        agent_system_prompt: agent_system_prompt.map(Secret::new),
        mcp_servers: mcp_servers_val.map(Secret::new),
        agent_state: agent_state_val.map(Secret::new),
        agent_tool_tasks: agent_tool_tasks.map(Secret::new),
        event_source_config: event_source_config.map(Secret::new),
        state_storage_key,
        state_has_json,
        global_state_storage_key,
        global_state_has_json,
        input_files,
    })
    .into_response())
}

/// POST /worker/jobs/:id/steps/:step/start - Mark step as running
#[tracing::instrument(skip(state))]
pub async fn start_step(
    State(state): State<Arc<AppState>>,
    Path((job_id, step_name)): Path<(Uuid, String)>,
    Json(req): Json<StartStepRequest>,
) -> Result<impl IntoResponse, AppError> {
    let worker_id = Uuid::parse_str(&req.worker_id)
        .map_err(|_| AppError::BadRequest("Invalid worker ID".into()))?;

    let current = JobStepRepo::mark_running_attempt(
        &state.pool,
        job_id,
        &step_name,
        worker_id,
        req.retry_attempt,
    )
    .await
    .context("mark step running")?;
    if !current && req.retry_attempt.is_some() {
        // A worker that was cut off while the step was retried. It must not
        // run: its pod would write beside the current attempt's. It sends no
        // result either, so the job is advanced here (see `stale_report`).
        // An error here must not hide the 409: an agent runs after any other
        // failed start.
        if let Err(e) = state.settlement().step_settled(job_id, &step_name).await {
            tracing::error!(%job_id, step_name, "Orchestration after a refused step start failed: {:#}", e);
        }
        return Err(AppError::Conflict(format!(
            "Step '{step_name}' is no longer at this worker's attempt"
        )));
    }

    // Also transition the job itself to running (idempotent — no-op if already running)
    if let Err(e) = JobRepo::mark_running_if_pending(&state.pool, job_id, worker_id).await {
        tracing::warn!("Failed to transition job to running: {:#}", e);
    }

    Ok(Json(json!({"status": "ok"})))
}

/// Answer to a result of an attempt that no longer runs: the step row is not
/// written. The job is still advanced from what the row holds: when the server
/// that settled the row died before it moved the job forward, this report may
/// be the only event that does.
async fn stale_report(
    state: &AppState,
    job_id: Uuid,
    step_name: &str,
    attempt: Option<i32>,
) -> Result<Json<serde_json::Value>, AppError> {
    tracing::warn!(
        %job_id,
        step_name,
        ?attempt,
        "Ignored the result of a step attempt that no longer runs"
    );
    state
        .settlement()
        .step_settled(job_id, step_name)
        .await
        .context("orchestration after a stale step report")?;
    Ok(Json(json!({"status": "stale"})))
}

/// POST /worker/jobs/:id/steps/:step/complete - Mark step as completed
#[tracing::instrument(skip(state, req))]
pub async fn complete_step(
    State(state): State<Arc<AppState>>,
    Path((job_id, step_name)): Path<(Uuid, String)>,
    Json(req): Json<CompleteStepRequest>,
) -> Result<impl IntoResponse, AppError> {
    // Determine if this step failed based on exit_code or error
    let step_failed = req.exit_code.unwrap_or(0) != 0 || req.error.is_some();

    if step_failed {
        let error_msg = req
            .error
            .unwrap_or_else(|| format!("Process exited with code {}", req.exit_code.unwrap_or(1)));
        // Failure and retry decision in one transaction: a retried step is
        // `ready` again and needs no orchestration. `step_failed` orchestrates
        // itself when the outcome is `Failed`.
        let outcome = state
            .settlement()
            .worker_step_failed(job_id, &step_name, &error_msg, req.retry_attempt)
            .await
            .context("mark step failed")?;
        if outcome == FailOutcome::NotApplied {
            return stale_report(&state, job_id, &step_name, req.retry_attempt).await;
        }
        return Ok(Json(json!({"status": "ok"})));
    }

    let current = JobStepRepo::mark_completed_attempt(
        &state.pool,
        job_id,
        &step_name,
        req.output.map(into_exposed),
        req.retry_attempt,
    )
    .await
    .context("mark step completed")?;
    if !current && req.retry_attempt.is_some() {
        return stale_report(&state, job_id, &step_name, req.retry_attempt).await;
    }

    // Orchestrate: promote steps, skip unreachable, propagate to parent, fire hooks
    state
        .settlement()
        .step_settled(job_id, &step_name)
        .await
        .context("orchestration after step completion")?;

    Ok(Json(json!({"status": "ok"})))
}

/// POST /worker/jobs/:id/logs - Append log chunk
#[tracing::instrument(skip(state, req))]
pub async fn append_log(
    State(state): State<Arc<AppState>>,
    Path(job_id): Path<Uuid>,
    Json(req): Json<AppendLogRequest>,
) -> Result<impl IntoResponse, AppError> {
    // Convert structured log lines to JSONL with step field
    let step = req.step_name.as_deref().unwrap_or("");
    let jsonl_chunk: String = req
        .lines
        .expose_secret()
        .iter()
        .map(|entry| {
            serde_json::to_string(&LogEntry {
                ts: &entry.ts,
                stream: &entry.stream,
                step,
                line: &entry.line,
            })
            .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";

    state
        .log_storage
        .append_log(job_id, &jsonl_chunk)
        .await
        .context("append log")?;

    // Update log path in database (idempotent)
    let log_path = state.log_storage.get_log_path(job_id);
    if let Err(e) = JobRepo::set_log_path(&state.pool, job_id, &log_path).await {
        tracing::warn!("Failed to update log path: {:#}", e);
    }

    // Broadcast to WebSocket subscribers on this replica.
    state
        .log_broadcast
        .broadcast(job_id, jsonl_chunk.clone())
        .await;

    // Forward to peer replicas so WS viewers connected elsewhere see the
    // live tail. Payloads above NOTIFY_MAX_BYTES degrade to a signal-only
    // event (peers know new content exists but can't render it live).
    let publish_result = state
        .event_bus
        .publish_log_chunk(job_id, &jsonl_chunk)
        .await;

    // Surface cross-replica mirror failures into the job's own log so
    // operators see the gap in the UI. Without this, dropped segments
    // (e.g. Postgres NOTIFY 8 KB overflow on JSON-escaped chunks) silently
    // leave peers with partial files until the post-terminal archive
    // upload reconciles them.
    if publish_result.failed_segments > 0 {
        let msg = format_ha_mirror_failure_message(
            publish_result.failed_segments,
            publish_result.last_error.as_deref(),
        );
        state.append_server_log(job_id, &msg).await;
    }

    Ok(Json(json!({"status": "ok"})))
}

/// GET /worker/jobs/:id/cancelled - Check if a job has been cancelled
#[tracing::instrument(skip(state))]
pub async fn check_cancelled(
    State(state): State<Arc<AppState>>,
    Path(job_id): Path<Uuid>,
) -> impl IntoResponse {
    let cancelled = crate::cancellation::is_cancelled(&state, job_id);
    Json(json!({"cancelled": cancelled}))
}

/// POST /worker/jobs/:id/complete - Mark job as completed (for local mode)
#[tracing::instrument(skip(state, req))]
pub async fn complete_job(
    State(state): State<Arc<AppState>>,
    Path(job_id): Path<Uuid>,
    Json(req): Json<CompleteJobRequest>,
) -> Result<impl IntoResponse, AppError> {
    // Mark completed, then handle terminal state: S3 upload, parent
    // propagation, hooks
    state
        .settlement()
        .worker_completed_job(job_id, req.output.map(into_exposed))
        .await?;

    Ok(Json(json!({"status": "ok"})))
}

/// POST /worker/jobs/:id/steps/:step/task-tool
/// Worker requests child job creation for a task tool call.
#[tracing::instrument(skip(state, req))]
pub async fn agent_task_tool(
    State(state): State<Arc<AppState>>,
    Path((job_id, step_name)): Path<(Uuid, String)>,
    Json(req): Json<TaskToolRequest>,
) -> Result<impl IntoResponse, AppError> {
    let job = JobRepo::get(&state.pool, job_id)
        .await
        .context("get job")?
        .ok_or_else(|| AppError::not_found("Job"))?;

    // Validate task_name is in the agent step's allowed tools list
    let step = stroem_db::JobStepRepo::get_steps_for_job(&state.pool, job_id)
        .await
        .context("get job steps")?
        .into_iter()
        .find(|s| s.step_name == step_name)
        .ok_or_else(|| AppError::not_found("Step"))?;

    if let Some(ref spec) = step.action_spec {
        if let Some(tools) = spec.get("tools").and_then(|v| v.as_array()) {
            let entry = tools
                .iter()
                .find(|t| t.get("task").and_then(|v| v.as_str()) == Some(&req.task_name));
            match entry {
                None => {
                    return Err(AppError::BadRequest(format!(
                        "Task '{}' is not in the agent step's allowed tools list",
                        req.task_name
                    )));
                }
                // `ref` on agent task tools is out of v1 (git-refs spec § 4.6):
                // serde would otherwise drop it and run the default branch.
                // The persisted action_spec serialises `AgentToolRef::Task.git_ref`
                // as `ref`.
                Some(t) if t.get("ref").is_some_and(|r| !r.is_null()) => {
                    return Err(AppError::BadRequest(format!(
                        "`ref` is not supported on agent task tools yet (task tool '{}')",
                        req.task_name
                    )));
                }
                Some(_) => {}
            }
        }
    }

    // The job's OWN config (git-refs spec § 7.3): a pinned job's tool tasks
    // come from its commit, and the child inherits the pin. A `PinLoadFailed`
    // is withheld by `config_for_user`; the body of an `Internal` is generic.
    let pin = crate::workspace::pins::PinRef::of_job(&job);
    let handle = state
        .workspaces
        .config_for_user(&job.workspace, pin.as_ref())
        .await
        .map_err(AppError::Internal)?
        .ok_or_else(|| AppError::not_found("Workspace"))?;

    let source_id = format!("{}/{}", job_id, step_name);

    let created = crate::job_creator::create_child_job_for_task_detailed(
        &state.workspaces,
        &state.pool,
        handle.config(),
        &job.workspace,
        &req.task_name,
        into_exposed(req.input),
        "agent_tool",
        Some(&source_id),
        job_id,
        &step_name,
        job.revision.as_deref(),
        state.job_defaults(),
        job.git_ref.as_deref(),
    )
    .await
    .map_err(|e| {
        // A file value the tool call may not use (A2 is not granted to an
        // agent tool child) is a value-free author mistake: 400.
        if let Some(f) = e.downcast_ref::<stroem_common::file_field::FileInputError>() {
            return AppError::BadRequest(f.to_string());
        }
        AppError::Internal(e.context("create child job for task tool"))
    })?;

    // A child that is already terminal the moment it is created (every root step
    // skipped by `when`, a server-dispatched root step that failed, or a nested
    // descendant that settled) can never deliver a tool result: propagation into
    // the agent step happens only when a step of the child completes, and
    // finalizing it here is not an option either — the worker has not yet
    // recorded this child id in `agent_state`, so the registration barrier in
    // `Settlement::propagate` defers it indefinitely. Fail loudly instead of
    // returning an id the agent would wait on forever.
    let child_job_id = match state.settlement().agent_child_created(created).await {
        Ok(id) => id,
        Err(crate::settlement::BornTerminal { job_id, status }) => {
            return Err(AppError::Internal(anyhow::anyhow!(
                "child job {} for task tool '{}' settled immediately at creation (status {}); \
                 the agent step cannot receive a tool result from it",
                job_id,
                req.task_name,
                status
            )));
        }
    };

    tracing::info!(
        job_id = %job_id,
        step = %step_name,
        child_job_id = %child_job_id,
        task = %req.task_name,
        "Created child job for agent task tool"
    );

    Ok(Json(TaskToolResponse {
        child_job_id: child_job_id.to_string(),
    }))
}

/// POST /worker/jobs/:id/steps/:step/suspend
/// Worker suspends step for ask_user.
#[tracing::instrument(skip(state, req))]
pub async fn agent_suspend_step(
    State(state): State<Arc<AppState>>,
    Path((job_id, step_name)): Path<(Uuid, String)>,
    Json(req): Json<SuspendStepRequest>,
) -> Result<impl IntoResponse, AppError> {
    // Save agent state
    stroem_db::JobStepRepo::update_agent_state(
        &state.pool,
        job_id,
        &step_name,
        into_exposed(req.agent_state),
    )
    .await
    .context("save agent state")?;

    state
        .settlement()
        .agent_children_registered(job_id, &step_name)
        .await;

    // Atomically set output and transition from running to suspended
    let output = serde_json::json!({ "approval_message": req.message });
    sqlx::query(
        "UPDATE job_step SET status = 'suspended', suspended_at = NOW(), \
         output = $3 WHERE job_id = $1 AND step_name = $2 AND status = 'running'",
    )
    .bind(job_id)
    .bind(&step_name)
    .bind(output)
    .execute(&state.pool)
    .await
    .context("suspend agent step")?;

    state
        .append_server_log(
            job_id,
            &format!(
                "[agent] Step '{}': waiting for user input (ask_user)",
                step_name
            ),
        )
        .await;

    // Fire on_suspended hooks from the job's OWN config (git-refs spec § 7.3):
    // a pinned job's hooks come from its commit, like the hook job they create.
    let job = JobRepo::get(&state.pool, job_id).await.context("get job")?;
    if let Some(ref job) = job {
        if let Some((handle, task)) =
            crate::settlement::dispatch::job_config_and_task(&state, job).await
        {
            crate::settlement::hooks::fire_suspended_hooks(
                &state.settlement(),
                handle.config(),
                job,
                &task,
                &step_name,
                &req.message,
            )
            .await;
        }
    }

    Ok(Json(serde_json::json!({"status": "suspended"})))
}

/// POST /worker/jobs/:id/steps/:step/agent-state
/// Worker saves intermediate agent state before releasing step.
#[tracing::instrument(skip(state, req))]
pub async fn agent_save_state(
    State(state): State<Arc<AppState>>,
    Path((job_id, step_name)): Path<(Uuid, String)>,
    Json(req): Json<SaveAgentStateRequest>,
) -> Result<impl IntoResponse, AppError> {
    stroem_db::JobStepRepo::update_agent_state(
        &state.pool,
        job_id,
        &step_name,
        into_exposed(req.agent_state),
    )
    .await
    .context("save agent state")?;

    state
        .settlement()
        .agent_children_registered(job_id, &step_name)
        .await;

    Ok(Json(serde_json::json!({"status": "ok"})))
}

/// Render the `_server` log line used to surface cross-replica NOTIFY
/// failures into the job's UI log. Extracted from `append_log` so the
/// formatting + truncation contract is independently testable. The
/// truncation keeps the message well under [`NOTIFY_MAX_BYTES`] (3500)
/// after JSON escape inflation so the surfacing message itself doesn't
/// risk being dropped on its own publish.
fn format_ha_mirror_failure_message(failed_segments: usize, last_error: Option<&str>) -> String {
    const MAX_ERROR_LEN: usize = 500;
    let last_truncated = last_error
        .map(|s| {
            if s.len() > MAX_ERROR_LEN {
                // Snap to the nearest preceding char boundary so the
                // truncation never splits a multi-byte UTF-8 sequence.
                let mut cut = MAX_ERROR_LEN;
                while cut > 0 && !s.is_char_boundary(cut) {
                    cut -= 1;
                }
                format!("{}… (truncated)", &s[..cut])
            } else {
                s.to_string()
            }
        })
        .unwrap_or_else(|| "unknown error".to_string());
    format!(
        "[ha] cross-replica log mirror failed for {failed_segments} segment(s); \
         peer replicas may serve partial logs until archive upload at job terminal. \
         Last error: {last_truncated}"
    )
}

/// Render an agent step's `prompt` and `system_prompt` templates.
///
/// A render failure is an author error (an unresolvable variable, a malformed
/// expression) and is returned as `Err` so the caller can fail the step with the
/// real cause. It must never be swallowed into `None`: the worker cannot tell
/// "the template failed" from "no prompt was configured", so a failed `prompt`
/// surfaces as the misleading "Agent step has no rendered prompt", and a failed
/// `system_prompt` is not checked at all — the agent would run without one.
fn render_agent_prompts(
    action: Option<&stroem_common::models::workflow::ActionDef>,
    ctx: &serde_json::Value,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    let Some(action) = action else {
        return Ok((None, None));
    };
    let render = |tmpl: &str, field: &str| -> anyhow::Result<String> {
        stroem_common::template::render_template(tmpl, ctx)
            .with_context(|| format!("Failed to render agent {field} template"))
    };
    let prompt = action
        .prompt
        .as_deref()
        .map(|t| render(t, "prompt"))
        .transpose()?;
    let system = action
        .system_prompt
        .as_deref()
        .map(|t| render(t, "system_prompt"))
        .transpose()?;
    Ok((prompt, system))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Security regression (prod 2026-09-02): worker-API request/response structs
    /// are recorded in `#[instrument]` spans. Anything their `Debug` prints lands in
    /// server logs, so rendered specs, inputs, outputs, agent state and log lines
    /// must be redacted — while the wire format (Serialize) stays unchanged.
    #[test]
    fn test_worker_api_structs_debug_redacts_sensitive_fields() {
        const SENTINEL: &str = "SUPER-SECRET-VALUE-7f3a";
        let resp = ClaimResponse {
            workspace: Some("default".to_string()),
            job_id: Some("abc-123".to_string()),
            task_name: Some("deploy".to_string()),
            step_name: Some("publish".to_string()),
            action_name: Some("publish".to_string()),
            action_type: Some("script".to_string()),
            action_image: None,
            action_spec: Some(Secret::new(
                serde_json::json!({"env": {"DB_PASSWORD": SENTINEL}}),
            )),
            input: Some(Secret::new(
                serde_json::json!({"conn": {"password": SENTINEL}}),
            )),
            runner: Some("local".to_string()),
            timeout_secs: None,
            revision: None,
            retry_attempt: None,
            agent_provider_name: None,
            agent_prompt: Some(Secret::new(format!("use {SENTINEL}"))),
            agent_system_prompt: Some(Secret::new(format!("key={SENTINEL}"))),
            mcp_servers: None,
            agent_state: Some(Secret::new(serde_json::json!({"tool_result": SENTINEL}))),
            agent_tool_tasks: Some(Secret::new(serde_json::json!({"t": SENTINEL}))),
            event_source_config: Some(Secret::new(serde_json::json!({"env": {"K": SENTINEL}}))),
            state_storage_key: None,
            state_has_json: None,
            global_state_storage_key: None,
            global_state_has_json: None,
            input_files: Vec::new(),
        };
        let dbg = format!("{resp:?}");
        assert!(!dbg.contains(SENTINEL), "ClaimResponse Debug leaked: {dbg}");
        assert!(dbg.contains("publish"), "identity missing: {dbg}");

        // Wire format must still carry the real values to the worker.
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["action_spec"]["env"]["DB_PASSWORD"], SENTINEL);
        assert_eq!(json["agent_prompt"], format!("use {SENTINEL}"));
        assert_eq!(json["agent_state"]["tool_result"], SENTINEL);

        let complete: CompleteStepRequest = serde_json::from_value(serde_json::json!({
            "output": {"token": SENTINEL}, "exit_code": 0
        }))
        .unwrap();
        assert!(
            !format!("{complete:?}").contains(SENTINEL),
            "CompleteStepRequest leaked"
        );

        let complete_job: CompleteJobRequest =
            serde_json::from_value(serde_json::json!({"output": {"token": SENTINEL}})).unwrap();
        assert!(
            !format!("{complete_job:?}").contains(SENTINEL),
            "CompleteJobRequest leaked"
        );

        let logs: AppendLogRequest = serde_json::from_value(serde_json::json!({
            "lines": [{"ts": "t", "stream": "stdout", "line": SENTINEL}], "step_name": "publish"
        }))
        .unwrap();
        assert!(
            !format!("{logs:?}").contains(SENTINEL),
            "AppendLogRequest leaked"
        );

        let tool: TaskToolRequest = serde_json::from_value(serde_json::json!({
            "task_name": "t", "input": {"k": SENTINEL}
        }))
        .unwrap();
        assert!(
            !format!("{tool:?}").contains(SENTINEL),
            "TaskToolRequest leaked"
        );

        let suspend: SuspendStepRequest = serde_json::from_value(serde_json::json!({
            "agent_state": {"k": SENTINEL}, "message": "need input"
        }))
        .unwrap();
        assert!(
            !format!("{suspend:?}").contains(SENTINEL),
            "SuspendStepRequest leaked"
        );

        let save: SaveAgentStateRequest =
            serde_json::from_value(serde_json::json!({"agent_state": {"k": SENTINEL}})).unwrap();
        assert!(
            !format!("{save:?}").contains(SENTINEL),
            "SaveAgentStateRequest leaked"
        );
    }

    #[test]
    fn test_claim_response_serializes_task_name() {
        let resp = ClaimResponse {
            workspace: Some("default".to_string()),
            job_id: Some("abc-123".to_string()),
            task_name: Some("deploy-api".to_string()),
            step_name: Some("build".to_string()),
            action_name: Some("deploy".to_string()),
            action_type: Some("script".to_string()),
            action_image: None,
            action_spec: None,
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
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["task_name"], "deploy-api");
    }

    #[test]
    fn test_register_request_deserializes_version() {
        let json = serde_json::json!({
            "name": "worker-1",
            "capabilities": ["script"],
            "version": "0.5.9"
        });
        let req: RegisterRequest = serde_json::from_value(json).unwrap();
        assert_eq!(req.version.as_deref(), Some("0.5.9"));
        assert!(req.tags.is_empty(), "tags defaults to empty");
    }

    #[test]
    fn test_register_request_version_absent_is_none() {
        let json = serde_json::json!({
            "name": "worker-1",
            "capabilities": ["script"]
        });
        let req: RegisterRequest = serde_json::from_value(json).unwrap();
        assert!(req.version.is_none());
    }

    #[test]
    fn test_register_request_version_null_is_none() {
        let json = serde_json::json!({
            "name": "worker-1",
            "capabilities": ["script"],
            "version": null
        });
        let req: RegisterRequest = serde_json::from_value(json).unwrap();
        assert!(req.version.is_none());
    }

    #[test]
    fn test_register_request_missing_capabilities_fails_deserialization() {
        let json = serde_json::json!({"name": "worker-1"});
        let result = serde_json::from_value::<RegisterRequest>(json);
        assert!(
            result.is_err(),
            "missing capabilities must fail deserialization"
        );
    }

    #[test]
    fn test_claim_request_missing_capabilities_fails_deserialization() {
        let json = serde_json::json!({"worker_id": "abc"});
        let result = serde_json::from_value::<ClaimRequest>(json);
        assert!(
            result.is_err(),
            "missing capabilities must fail deserialization"
        );
    }

    #[test]
    fn test_register_request_capabilities_only_is_valid() {
        // With capabilities-only payload, tags defaults to empty — the
        // permissive baseline. Post-041 this is the *normal* config for a
        // worker with no reservation requirements.
        let json = serde_json::json!({"name": "w", "capabilities": ["script"]});
        let req: RegisterRequest =
            serde_json::from_value(json).expect("capabilities is enough; tags optional");
        assert_eq!(req.capabilities, vec!["script"]);
        assert!(req.tags.is_empty());
    }

    /// A deferred step carries `required_ability = 'deferred'` (spec
    /// 2026-10-15 D9). It must never become a known ability, or a worker
    /// could claim a step whose action is not resolved yet.
    #[test]
    fn known_abilities_never_contain_deferred() {
        assert!(!KNOWN_ABILITIES.contains(&"deferred"));
        assert!(!KNOWN_ABILITIES.contains(&stroem_common::models::job::DEFERRED_ACTION_TYPE));
    }

    /// Regression for review finding #3: pre-041 worker binaries send only
    /// `tags: ["script", "docker"]` on register. The compat shim splits
    /// ability tokens out into `capabilities` so those workers keep
    /// registering during a rolling upgrade.
    #[test]
    fn test_migrate_legacy_register_splits_tags_into_capabilities() {
        let req = RegisterRequest {
            name: "old-worker".into(),
            capabilities: vec![],
            tags: vec!["script".into(), "docker".into(), "gpu".into()],
            exclusive: false,
            version: Some("0.15.19".into()),
        };
        let (caps, tags, migrated) = migrate_legacy_register(&req);
        assert!(migrated);
        assert_eq!(caps, vec!["script".to_string(), "docker".to_string()]);
        assert_eq!(tags, vec!["gpu".to_string()]);
    }

    /// The compat shim is a no-op when `capabilities` is already set —
    /// new worker binaries take the direct path.
    #[test]
    fn test_migrate_legacy_register_noop_when_capabilities_present() {
        let req = RegisterRequest {
            name: "new-worker".into(),
            capabilities: vec!["script".into()],
            tags: vec!["gpu".into()],
            exclusive: false,
            version: None,
        };
        let (caps, tags, migrated) = migrate_legacy_register(&req);
        assert!(!migrated);
        assert_eq!(caps, vec!["script".to_string()]);
        assert_eq!(tags, vec!["gpu".to_string()]);
    }

    /// The shim doesn't trip on legitimate free-form tags on a legacy
    /// binary — if none of the tags are ability tokens, nothing to
    /// migrate (worker will fail the `capabilities.is_empty()` guard
    /// in the handler, surfacing a clear error).
    #[test]
    fn test_migrate_legacy_register_no_ability_tokens_leaves_alone() {
        let req = RegisterRequest {
            name: "weird".into(),
            capabilities: vec![],
            tags: vec!["gpu".into(), "batch".into()],
            exclusive: false,
            version: None,
        };
        let (caps, tags, migrated) = migrate_legacy_register(&req);
        assert!(!migrated);
        assert!(caps.is_empty());
        assert_eq!(tags, vec!["gpu".to_string(), "batch".to_string()]);
    }

    #[test]
    fn test_claim_response_empty_serializes_null_task_name() {
        let resp = ClaimResponse {
            workspace: None,
            job_id: None,
            task_name: None,
            step_name: None,
            action_name: None,
            action_type: None,
            action_image: None,
            action_spec: None,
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
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert!(json["task_name"].is_null());
    }

    #[test]
    fn test_claim_response_serializes_revision() {
        // When revision is Some it appears in the JSON output.
        let resp = ClaimResponse {
            workspace: Some("default".to_string()),
            job_id: Some("abc-123".to_string()),
            task_name: Some("deploy".to_string()),
            step_name: Some("build".to_string()),
            action_name: Some("build".to_string()),
            action_type: Some("script".to_string()),
            action_image: None,
            action_spec: None,
            input: None,
            runner: Some("local".to_string()),
            timeout_secs: None,
            revision: Some("abc123".to_string()),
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
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["revision"], "abc123");
    }

    #[test]
    fn test_claim_response_revision_none_is_omitted() {
        // When revision is None, skip_serializing_if must suppress the key entirely.
        let resp = ClaimResponse {
            workspace: None,
            job_id: None,
            task_name: None,
            step_name: None,
            action_name: None,
            action_type: None,
            action_image: None,
            action_spec: None,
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
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert!(
            json.get("revision").is_none(),
            "revision: None must not appear in serialized JSON, got: {}",
            json
        );
    }

    #[test]
    fn test_claim_response_event_source_config_omitted_when_none() {
        let resp = ClaimResponse {
            workspace: None,
            job_id: None,
            task_name: None,
            step_name: None,
            action_name: None,
            action_type: None,
            action_image: None,
            action_spec: None,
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
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert!(
            json.get("event_source_config").is_none(),
            "event_source_config: None must be omitted from JSON, got: {json}"
        );
        // env_overrides no longer exists as a separate field; env is nested
        // inside event_source_config.
        assert!(
            json.get("env_overrides").is_none(),
            "env_overrides must not appear in serialized JSON (field removed), got: {json}"
        );
    }

    #[test]
    fn test_claim_response_event_source_config_serialized_when_present() {
        let config = serde_json::json!({
            "target_task": "process-event",
            "source_id": "default/my-queue",
            "input_defaults": {},
            "max_in_flight": 5,
            "env": {"QUEUE_URL": "https://example.com"},
        });

        let resp = ClaimResponse {
            workspace: Some("default".to_string()),
            job_id: Some("abc-123".to_string()),
            task_name: Some("my-consumer".to_string()),
            step_name: Some("run".to_string()),
            action_name: Some("consume".to_string()),
            action_type: Some("script".to_string()),
            action_image: None,
            action_spec: None,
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
            event_source_config: Some(Secret::new(config)),
            state_storage_key: None,
            state_has_json: None,
            global_state_storage_key: None,
            global_state_has_json: None,
            input_files: Vec::new(),
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["event_source_config"]["target_task"], "process-event");
        // env is now nested inside event_source_config, not a top-level field.
        assert_eq!(
            json["event_source_config"]["env"]["QUEUE_URL"],
            "https://example.com"
        );
        assert!(
            json.get("env_overrides").is_none(),
            "env_overrides must not be present as a top-level field"
        );
    }

    // ─── HA mirror failure surfacing ─────────────────────────────────────

    #[test]
    fn format_ha_mirror_failure_includes_count_and_error() {
        let msg = format_ha_mirror_failure_message(3, Some("pg_notify: payload too long"));
        assert!(msg.contains("3 segment(s)"));
        assert!(msg.contains("pg_notify: payload too long"));
        assert!(msg.starts_with("[ha]"));
    }

    #[test]
    fn format_ha_mirror_failure_handles_missing_error() {
        let msg = format_ha_mirror_failure_message(1, None);
        assert!(msg.contains("1 segment(s)"));
        assert!(msg.contains("unknown error"));
    }

    #[test]
    fn format_ha_mirror_failure_truncates_long_error() {
        let huge = "x".repeat(2000);
        let msg = format_ha_mirror_failure_message(1, Some(&huge));
        assert!(msg.contains("(truncated)"));
        // Bounded length: the static template (~190 chars) + the 500-char
        // truncated error + the truncation marker — total well under 1 KB.
        assert!(
            msg.len() < 800,
            "message must stay short enough to fit in NOTIFY_MAX_BYTES even after JSON escape inflation, got {}",
            msg.len()
        );
    }

    #[test]
    fn format_ha_mirror_failure_truncates_on_utf8_boundary() {
        // Multibyte char near the 500-byte truncation point — the cut must
        // snap backward to the preceding char boundary to avoid a panic on
        // String slicing of a partial UTF-8 sequence.
        let mut s = "a".repeat(498);
        s.push_str("∞∞∞∞∞"); // each ∞ is 3 bytes
        let msg = format_ha_mirror_failure_message(1, Some(&s));
        // Must not panic, and the message must contain the truncation marker.
        assert!(msg.contains("(truncated)"));
    }

    // ── Agent prompt rendering ────────────────────────────────────────
    //
    // Regression (2026-09-11): a `prompt` / `system_prompt` template that failed
    // to render was caught in `claim_job`, logged at `warn`, and turned into
    // `None`. Two bad outcomes followed, neither of which reached the job log the
    // user actually reads:
    //   * `prompt`        → the worker failed the step with the misleading
    //                       "Agent step has no rendered prompt"
    //                       (`agent_executor.rs`), hiding the real cause.
    //   * `system_prompt` → no guard at all on the worker, so the agent silently
    //                       ran WITHOUT its system prompt.
    // A render failure is an author error and must surface as one.

    fn agent_action(yaml: &str) -> stroem_common::models::workflow::ActionDef {
        serde_yaml::from_str(yaml).expect("valid action yaml")
    }

    #[test]
    fn test_agent_prompt_render_failure_is_an_error() {
        let action = agent_action("type: agent\nprompt: \"run {{ each.item }}\"\n");
        let err = render_agent_prompts(Some(&action), &serde_json::json!({}))
            .expect_err("an unresolvable prompt template must be an error, not None");
        let msg = format!("{err:#}");
        // Value-free since Tera 2 (spec 2026-10-06 § 3.2.1): the category and
        // position, never the variable's name.
        assert!(
            msg.contains("Failed to render agent prompt template")
                && msg.contains("undefined variable or field"),
            "error must carry the real cause, got: {msg}"
        );
        assert!(!msg.contains("each"), "the name is not echoed: {msg}");
    }

    #[test]
    fn test_agent_system_prompt_render_failure_is_an_error() {
        let action =
            agent_action("type: agent\nprompt: hi\nsystem_prompt: \"be {{ missing_var }}\"\n");
        let err = render_agent_prompts(Some(&action), &serde_json::json!({}))
            .expect_err("an unresolvable system_prompt template must be an error, not None");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Failed to render agent system_prompt template")
                && msg.contains("undefined variable or field"),
            "error must carry the real cause, got: {msg}"
        );
        assert!(
            !msg.contains("missing_var"),
            "the name is not echoed: {msg}"
        );
    }

    #[test]
    fn test_agent_prompts_render_against_context() {
        let action = agent_action(
            "type: agent\nprompt: \"run {{ each.item }}\"\nsystem_prompt: \"rev {{ job.revision }}\"\n",
        );
        let ctx =
            serde_json::json!({ "each": { "item": "alpha" }, "job": { "revision": "abc123" } });
        let (prompt, system) = render_agent_prompts(Some(&action), &ctx).expect("renders");
        assert_eq!(prompt.as_deref(), Some("run alpha"));
        assert_eq!(system.as_deref(), Some("rev abc123"));
    }

    #[test]
    fn test_agent_prompts_absent_action_is_not_an_error() {
        let (prompt, system) = render_agent_prompts(None, &serde_json::json!({})).expect("ok");
        assert!(prompt.is_none() && system.is_none());
    }
}
