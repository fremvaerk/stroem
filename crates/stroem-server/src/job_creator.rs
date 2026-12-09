use anyhow::{bail, Context, Result};
use sqlx::{self, PgPool};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use stroem_common::git_ref::{classify_ref, RefKind};
use stroem_common::models::job::{StepStatus, DEFERRED_ACTION_TYPE};
use stroem_common::models::workflow::resolve_step_retry_config;
use stroem_common::models::workflow::{
    ActionDef, BackoffStrategy, FlowStep, InputFieldDef, RetryConfig, TaskDef, WorkspaceConfig,
};
use stroem_common::template::{
    check_ref_template_syntax, merge_defaults, parse_qualified_ref, resolve_connection_inputs,
    RoleConfig, RoleScope,
};
use stroem_common::validation::{compute_required_ability, compute_required_tags, derive_runner};
use stroem_db::{JobPinCols, JobRefPinRepo, JobRepo, JobRow, JobStepRepo, NewJobStep};
use uuid::Uuid;

use crate::config::{AgentsConfig, JobDefaults};
use crate::input_files::{attach_all_tx, task_file_values, FileGrant, InputStorageUnavailable};
use crate::refs::{inherited_pin, plan_reference, RefPlan, RefResolveError, RefWorld};
use crate::settlement::CreatedJob;
use crate::workspace::pins::{PinRef, Pinned};
use crate::workspace::WorkspaceManager;
use crate::workspace_set::WorkspaceSet;

/// Maximum nesting depth for type: task sub-jobs (prevents infinite recursion)
///
/// `pub(crate)` so `hooks::hook_chain_depth` can size its ancestry-walk hop
/// budget off the same constant — up to this many plain `type: task` levels
/// can sit between two `hook` links in a job's ancestry.
pub(crate) const MAX_TASK_DEPTH: u32 = 10;

/// How a job comes into being. Replaces the positional `source_job_id`, which
/// used to mean both "resolve Re-run sentinels against this job" and "persist
/// this lineage pointer".
pub enum CreationMode<'a> {
    /// Plain creation: API, scheduler, webhook, `type: task` child.
    Normal,
    /// A `type: task` hook fired by `source_job_id`: input is handled exactly
    /// like `Normal`; only the lineage pointer is persisted. Never
    /// `parent_job_id` — a hook is not a sub-job (it keeps task-level retry and
    /// is not cancelled with the job that fired it).
    Hook { source_job_id: Uuid },
    /// User clicked Re-run: `••••••` sentinels in secret/connection fields
    /// and the fields named in `replay_fields` (spec 2026-10-06 D12) take the
    /// source's stored `raw_input` values; `source_job_id` is persisted.
    Rerun {
        source_job_id: Uuid,
        replay_fields: &'a [String],
    },
    /// Restart From Step (spec 2026-09-07) and Restart Failed Steps (spec
    /// 2026-11-02): `input` is the source's `raw_input` replayed through the
    /// normal pipeline; carried rows are seeded in the creation transaction;
    /// lineage + `restart_from_step` / `restart_from_steps` (from
    /// `plan.from`) are persisted.
    Restart {
        source: &'a JobRow,
        plan: &'a crate::restart::RestartPlan,
    },
    /// A task-level retry of `failed_job_id`: input is handled exactly like
    /// `Normal`; the retry chain (`retry_of_job_id` = `root_job_id`,
    /// `retry_attempt`, and the failed job's `retry_job_id`) is written in the
    /// creation transaction, so the row is never visible without the lineage
    /// the redaction closure follows (`JobRepo::link_retry_tx`).
    Retry {
        failed_job_id: Uuid,
        root_job_id: Uuid,
        retry_attempt: i32,
    },
    /// A `type: task` step's child (task step retry spec § 4.2): input is
    /// handled exactly like `Normal`. The creation transaction first claims
    /// the parent row ([`TaskClaim`]), then inserts the child stamped with
    /// the claimed attempt. A lost claim is [`TaskClaimLost`]: nothing written.
    TaskChild { claim: &'a TaskClaim },
}

/// The parent row a `type: task` child is created for, as the dispatcher
/// observed it (task step retry spec § 4.2). The claim moves the row
/// `ready` → `running` only while it still has this attempt, this task
/// stamp and is due, and while the parent job is live.
#[derive(Debug, Clone)]
pub struct TaskClaim {
    pub job_id: Uuid,
    pub step_name: String,
    pub observed_attempt: i32,
    /// `(task_workspace, task_ref, task_revision)`, `None` when unstamped.
    pub task_pin: Option<(String, String, String)>,
    /// What the parent step shows as its input (bucket C when the action
    /// owner differs from the caller), written by the claim.
    pub display_input: serde_json::Value,
}

/// The [`TaskClaim`] was lost: another dispatcher claimed or failed the row,
/// it moved to another attempt or is not due, or the parent job is no longer
/// `pending`/`running`. Nothing was written; classify by `downcast_ref`.
#[derive(Debug)]
pub(crate) struct TaskClaimLost;

impl std::fmt::Display for TaskClaimLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the task step's dispatch claim was lost")
    }
}

impl std::error::Error for TaskClaimLost {}

/// An error after the creation transaction committed (the compensation of a
/// failed initialisation): the child exists, and a [`TaskClaim`] holds.
#[derive(Debug)]
pub(crate) struct ChildCommitted;

impl std::fmt::Display for ChildCommitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "after the child job was committed")
    }
}

impl std::error::Error for ChildCommitted {}

/// Create a job and its steps for a task in a workspace, reporting
/// `terminal_at_creation`.
///
/// Shared by the API handler (`execute_task`) and the scheduler.
/// Pass `agents_config` to enable initial dispatch of ready `type: agent` steps
/// without waiting for the orchestrator to trigger them.
///
/// `source_job_id` — when set, the new job is treated as a Re-run of that job.
/// Sentinel values in `input` are resolved against the source job's `raw_input`,
/// and both `raw_input` and `source_job_id` are persisted on the new job row.
///
/// HTTP/MCP/scheduler entry points use this and call
/// `Settlement::job_created` afterwards.
#[allow(clippy::too_many_arguments)]
pub async fn create_job_for_task_detailed(
    workspaces: &WorkspaceManager,
    pool: &PgPool,
    workspace_config: &WorkspaceConfig,
    workspace_name: &str,
    task_name: &str,
    input: serde_json::Value,
    source_type: &str,
    source_id: Option<&str>,
    revision: Option<&str>,
    source_job_id: Option<Uuid>,
    agents_config: Option<&AgentsConfig>,
    defaults: JobDefaults,
    files: FileGrant,
) -> Result<CreatedJob> {
    create_job_for_task_inner(
        workspaces,
        pool,
        workspace_config,
        workspace_name,
        task_name,
        input,
        source_type,
        source_id,
        None,
        None,
        revision,
        match source_job_id {
            Some(id) => CreationMode::Rerun {
                source_job_id: id,
                replay_fields: &[],
            },
            None => CreationMode::Normal,
        },
        agents_config,
        defaults,
        None,
        files,
    )
    .await
}

/// A `replay_fields` request that cannot be honoured (spec
/// 2026-10-06-json-input-type § 7). `classify_execute_error` maps it to 400.
/// `UnknownField` carries no name: it is request text, not a schema key.
#[derive(Debug)]
pub enum ReplayFieldsError {
    UnknownField,
    AlsoInInput { field: String },
    MissingRequired { field: String },
}

impl std::fmt::Display for ReplayFieldsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownField => {
                f.write_str("replay_fields names a field the task does not declare")
            }
            Self::AlsoInInput { field } => {
                write!(f, "field '{field}' is both in input and in replay_fields")
            }
            Self::MissingRequired { field } => {
                write!(
                    f,
                    "the source job has no value for required field '{field}'"
                )
            }
        }
    }
}

impl std::error::Error for ReplayFieldsError {}

/// Each field named in `replay_fields` takes the source's stored value, or
/// stays absent (its default then applies) when the source had none.
pub(crate) fn apply_replay_fields(
    input: &mut serde_json::Value,
    replay_fields: &[String],
    source_raw: &serde_json::Value,
    schema: &HashMap<String, InputFieldDef>,
) -> std::result::Result<(), ReplayFieldsError> {
    if replay_fields.is_empty() {
        return Ok(());
    }
    if !input.is_object() {
        *input = serde_json::json!({});
    }
    let map = input.as_object_mut().expect("just made an object");
    for name in replay_fields {
        let Some((key, def)) = schema.get_key_value(name.as_str()) else {
            return Err(ReplayFieldsError::UnknownField);
        };
        if map.contains_key(key) {
            return Err(ReplayFieldsError::AlsoInInput { field: key.clone() });
        }
        match source_raw.get(key) {
            Some(v) => {
                map.insert(key.clone(), v.clone());
            }
            None if def.required && def.default.is_none() => {
                return Err(ReplayFieldsError::MissingRequired { field: key.clone() });
            }
            None => {}
        }
    }
    Ok(())
}

/// Re-run of `source_job_id` (spec D12): sentinels and `replay_fields` are
/// resolved against the source's stored `raw_input`.
#[allow(clippy::too_many_arguments)]
pub async fn create_job_for_rerun(
    workspaces: &WorkspaceManager,
    pool: &PgPool,
    workspace_config: &WorkspaceConfig,
    workspace_name: &str,
    task_name: &str,
    input: serde_json::Value,
    source_type: &str,
    source_id: Option<&str>,
    revision: Option<&str>,
    source_job_id: Uuid,
    replay_fields: &[String],
    agents_config: Option<&AgentsConfig>,
    defaults: JobDefaults,
    files: FileGrant,
) -> Result<CreatedJob> {
    create_job_for_task_inner(
        workspaces,
        pool,
        workspace_config,
        workspace_name,
        task_name,
        input,
        source_type,
        source_id,
        None,
        None,
        revision,
        CreationMode::Rerun {
            source_job_id,
            replay_fields,
        },
        agents_config,
        defaults,
        None,
        files,
    )
    .await
}

/// Restart From Step. `plan` comes from [`crate::restart::compute_restart_set`]
/// (also used by the dry-run endpoint). Input is the source's `raw_input`
/// replayed through `merge_defaults` + `resolve_connection_inputs` (spec §4.4),
/// so a restart re-resolves connections and secrets against today's workspace
/// rather than reusing the source's frozen `input`. Legacy sources without
/// `raw_input` are rejected exactly like Re-run.
///
/// Reports `terminal_at_creation` like every other creation entry point — the
/// caller must run `Settlement::job_created` when it is true (a
/// restart whose whole restart set cascades to skipped settles immediately).
///
/// `git_ref` is the source's ref when it is a pinned job (spec § 7.3): the
/// caller re-resolved it, `workspace_config` is that commit's config and
/// `revision` its SHA; the new job is stamped with the same ref.
#[allow(clippy::too_many_arguments)]
pub async fn create_restart_job(
    workspaces: &WorkspaceManager,
    pool: &PgPool,
    workspace_config: &WorkspaceConfig,
    workspace_name: &str,
    source: &JobRow,
    plan: &crate::restart::RestartPlan,
    source_id: Option<&str>,
    revision: Option<&str>,
    defaults: JobDefaults,
    git_ref: Option<&str>,
    files: FileGrant,
) -> Result<CreatedJob> {
    debug_assert!(
        plan.start_steps
            .iter()
            .all(|s| plan.restart_steps.contains(s)),
        "restart plan does not rerun its start steps {:?}: {:?}",
        plan.start_steps,
        plan.restart_steps
    );
    let raw = source.raw_input.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "Source job {} predates Re-run prefill (no raw_input)",
            source.job_id
        )
    })?;
    create_job_for_task_inner(
        workspaces,
        pool,
        workspace_config,
        workspace_name,
        &source.task_name,
        raw,
        "restart",
        source_id,
        None,
        None,
        revision,
        CreationMode::Restart { source, plan },
        None,
        defaults,
        git_ref,
        files,
    )
    .await
}

/// Create a child job with parent tracking (for `type: task` sub-jobs),
/// reporting `terminal_at_creation` so the caller can finalize (or reject) a
/// child that settled synchronously.
///
/// Used by `agent_task_tool` to create tool children that propagate back to
/// the parent step on completion. `git_ref` set ⇒ the child is pinned like
/// its parent (git-refs spec § 7.3): `workspace_config` is the parent's pinned
/// config and `revision` its commit.
#[allow(clippy::too_many_arguments)]
pub async fn create_child_job_for_task_detailed(
    workspaces: &WorkspaceManager,
    pool: &PgPool,
    workspace_config: &WorkspaceConfig,
    workspace_name: &str,
    task_name: &str,
    input: serde_json::Value,
    source_type: &str,
    source_id: Option<&str>,
    parent_job_id: Uuid,
    parent_step_name: &str,
    revision: Option<&str>,
    defaults: JobDefaults,
    git_ref: Option<&str>,
) -> Result<CreatedJob> {
    create_job_for_task_inner(
        workspaces,
        pool,
        workspace_config,
        workspace_name,
        task_name,
        input,
        source_type,
        source_id,
        Some(parent_job_id),
        Some(parent_step_name),
        revision,
        CreationMode::Normal, // child paths never carry re-run/restart lineage
        None,
        defaults,
        git_ref,
        // Agent tool children carry no file (spec 2026-10-29 § 7.6).
        FileGrant::Indirect,
    )
    .await
}

/// Create a top-level job pinned to `git_ref` @ `commit` (spec § 7.1, § 7.3,
/// § 7.5). `workspace_config` MUST be `workspace_name`'s pinned config at
/// `commit` (`PinStore::ensure`). Used by triggers with `ref:`, task-level
/// retry of a pinned job, and Re-run / Restart of a pinned source.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, fields(workspace = %workspace_name, task = %task_name, git_ref = %git_ref, commit = %commit))]
pub async fn create_job_for_task_pinned(
    workspaces: &WorkspaceManager,
    pool: &PgPool,
    workspace_config: &WorkspaceConfig,
    workspace_name: &str,
    task_name: &str,
    input: serde_json::Value,
    source_type: &str,
    source_id: Option<&str>,
    commit: &str,
    git_ref: &str,
    mode: CreationMode<'_>,
    agents_config: Option<&AgentsConfig>,
    defaults: JobDefaults,
    files: FileGrant,
) -> Result<CreatedJob> {
    create_job_for_task_inner(
        workspaces,
        pool,
        workspace_config,
        workspace_name,
        task_name,
        input,
        source_type,
        source_id,
        None,
        None,
        Some(commit),
        mode,
        agents_config,
        defaults,
        Some(git_ref),
        files,
    )
    .await
}

/// Error-chain marker recording that a `create_job_for_task_inner` failure
/// occurred while rendering the TASK OWNER's own config (input defaults or
/// connection resolution) — as opposed to a structural error (task not
/// found, a DB failure, a missing required field) or a value the CALLER
/// supplied. After `resolve_task_input_by_provenance` runs upstream in
/// `settlement/dispatch.rs`, every caller-supplied connection-typed value
/// arriving here is already a resolved object; any string this function
/// still tries to resolve as a connection name came from a TASK schema
/// default the task owner itself declared. `handle_task_steps_pass` uses
/// this to decide whether to withhold the error from a caller in a
/// different workspace (spec § 3.3) — find it with
/// `err.downcast_ref::<OwnerSideRender>().is_some()` (called on the
/// `anyhow::Error` itself; see `template::ProvenanceError`'s doc comment
/// for why this, not a `.chain()` walk, is the form that actually finds a
/// `.context(...)` value).
#[derive(Debug)]
pub(crate) struct OwnerSideRender;

impl std::fmt::Display for OwnerSideRender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rendering the task's own defaults")
    }
}

// `downcast_ref::<OwnerSideRender>()` on a chain link requires this — a bare
// `Display + Debug` is not enough for `std::error::Error`'s blanket downcast.
impl std::error::Error for OwnerSideRender {}

/// A name missing from a pinned config. `Display` is the text `action_at` /
/// `task_named_at` always produced, so `classify_execute_error`'s
/// "has no action" / "has no task" phrases still answer 400; the templated-ref
/// paths classify it by TYPE (spec 2026-10-15, `templated_ref::RenderedRefKind::NoAction`).
#[derive(Debug)]
pub(crate) struct MissingAtRef {
    kind: &'static str,
    written: String,
    owner: String,
    local: String,
    git_ref: String,
}

impl std::fmt::Display for MissingAtRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} '{}': workspace '{}' has no {} '{}' at ref '{}'",
            self.kind, self.written, self.owner, self.kind, self.local, self.git_ref
        )
    }
}

impl std::error::Error for MissingAtRef {}

#[cfg(test)]
impl MissingAtRef {
    pub(crate) fn new_for_test() -> Self {
        Self {
            kind: "action",
            written: "hello".into(),
            owner: "etl".into(),
            local: "hello".into(),
            git_ref: "main".into(),
        }
    }
}

/// Create a job with parent tracking (for type: task sub-jobs).
///
/// `git_ref` set ⇒ a pinned job: `workspace_config` is the pinned config at
/// `revision` (the commit), and `git_ref` + the task's folder are persisted
/// (spec § 6). Every name the flow resolves without `ref:` inherits that pin
/// when it lands in `workspace_name` (§ 4.3).
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_job_for_task_inner<'a>(
    workspaces: &'a WorkspaceManager,
    pool: &'a PgPool,
    workspace_config: &'a WorkspaceConfig,
    workspace_name: &'a str,
    task_name: &'a str,
    input: serde_json::Value,
    source_type: &'a str,
    source_id: Option<&'a str>,
    parent_job_id: Option<Uuid>,
    parent_step_name: Option<&'a str>,
    revision: Option<&'a str>,
    mode: CreationMode<'a>,
    _agents_config: Option<&'a AgentsConfig>,
    defaults: JobDefaults,
    git_ref: Option<&'a str>,
    files: FileGrant,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<CreatedJob>> + Send + 'a>> {
    Box::pin(async move {
        // A pin needs both halves (spec § 6): never persist `git_ref` without
        // its commit. Before any lookup, so nothing is written.
        if let (Some(r), None) = (git_ref, revision) {
            bail!(
                "job of task '{}' in workspace '{}' would carry ref '{}' without its commit",
                task_name,
                workspace_name,
                r
            );
        }

        // Look up task
        let task = workspace_config.tasks.get(task_name).with_context(|| {
            format!(
                "Task '{}' not found in workspace '{}'",
                task_name, workspace_name
            )
        })?;

        // Reject a leftover legacy `continue_when_skipped` flag or a
        // malformed `depends_on` tree shape on the TRIGGERED task's own flow
        // before any step is built — the one path (besides `stroem validate`
        // and `stroem run`, see run.rs) that actually enforces this, since
        // nothing on the job-creation path previously called
        // `validate_workflow_config`. Scoped to this task only, matching the
        // other prechecks below (no recursion into `type: task` children).
        stroem_common::validation::validate_task_dependency_shape(task_name, task)?;

        // Lineage resolution.
        //
        // Re-run flow: resolve any "reuse from source" sentinels in the incoming
        // input by looking up the source's raw_input. Done BEFORE merge_defaults
        // so a sentinel that the source did not override falls through to the
        // schema default (supports secret rotation).
        //
        // Restart flow: `create_restart_job` already passed the source's
        // `raw_input` as `input`, so there is nothing to resolve — only the
        // lineage pointers to persist.
        let mut effective_input = input;
        let (lineage_source_job_id, restart_lineage): (
            Option<Uuid>,
            Option<stroem_db::RestartLineage<'_>>,
        ) = match &mode {
            CreationMode::Normal | CreationMode::Retry { .. } | CreationMode::TaskChild { .. } => {
                (None, None)
            }
            CreationMode::Hook { source_job_id } => (Some(*source_job_id), None),
            CreationMode::Rerun {
                source_job_id,
                replay_fields,
            } => {
                let src_id = *source_job_id;
                let source_job = stroem_db::JobRepo::get(pool, src_id)
                    .await
                    .context("fetch source job for re-run")?
                    .ok_or_else(|| anyhow::anyhow!("Source job {} not found", src_id))?;
                if source_job.workspace != workspace_name {
                    bail!(
                        "Source job {} belongs to workspace '{}', cannot Re-run into '{}'",
                        src_id,
                        source_job.workspace,
                        workspace_name
                    );
                }
                let source_raw = match source_job.raw_input {
                    Some(v) => v,
                    None => bail!(
                        "Source job {} predates Re-run prefill (no raw_input)",
                        src_id
                    ),
                };
                apply_replay_fields(
                    &mut effective_input,
                    replay_fields,
                    &source_raw,
                    &task.input,
                )
                .map_err(anyhow::Error::new)?;
                effective_input = stroem_common::template::resolve_rerun_sentinels(
                    &effective_input,
                    &source_raw,
                    &task.input,
                )
                .context("resolve re-run sentinels")?;
                (Some(src_id), None)
            }
            CreationMode::Restart { source, plan } => {
                if source.workspace != workspace_name {
                    bail!(
                        "Source job {} belongs to workspace '{}', cannot restart into '{}'",
                        source.job_id,
                        source.workspace,
                        workspace_name
                    );
                }
                let lineage = match &plan.from {
                    crate::restart::RestartFrom::Step(step) => {
                        stroem_db::RestartLineage::FromStep(step.as_str())
                    }
                    crate::restart::RestartFrom::AllFailed => {
                        stroem_db::RestartLineage::FromSteps(&plan.start_steps)
                    }
                };
                (Some(source.job_id), Some(lineage))
            }
        };

        // File inputs (spec 2026-10-29 § 4.4 – § 4.6): shape and required
        // check on the input as submitted, before defaults. The job a value
        // may come from (A2) is the one this creation names: the Re-run /
        // Restart source, the retry's FAILED job (not the chain's root), or
        // a `type: task` child's parent.
        let file_lineage: Option<Uuid> = match (&mode, files) {
            (CreationMode::Rerun { source_job_id, .. }, _) => Some(*source_job_id),
            (CreationMode::Restart { source, .. }, _) => Some(source.job_id),
            (CreationMode::Retry { failed_job_id, .. }, _) => Some(*failed_job_id),
            (_, FileGrant::TaskChild) => Some(parent_job_id.with_context(|| {
                format!(
                    "child job of task '{}' in workspace '{}' has no parent job",
                    task_name, workspace_name
                )
            })?),
            _ => None,
        };
        let file_values = task_file_values(task, &effective_input).map_err(anyhow::Error::new)?;
        // § 4.3: without storage no job may carry a file — also an existing
        // attachment a Re-run, Restart, retry or child replays — or the step
        // would fail later at delivery. Before the transaction: no job row.
        if !file_values.is_empty() && !defaults.input_storage {
            return Err(anyhow::Error::new(InputStorageUnavailable));
        }

        // Capture the user's submission verbatim before defaults/connections are merged.
        let raw_input_to_persist = Some(effective_input.clone());

        // Merge input defaults from the task schema
        let secrets_ctx = serde_json::json!({ "secret": workspace_config.secrets });
        let merged_input = merge_defaults(&effective_input, &task.input, &secrets_ctx)
            .context(OwnerSideRender)
            .context("Failed to merge input defaults")?;

        // Restart replays the source job's `raw_input` with no form in front of
        // it, so a schema that gained a required field without a default since
        // the source ran would otherwise create a job with incomplete input.
        // `merge_defaults` deliberately skips required-field validation (webhook
        // and trigger inputs do not match the task schema), so restart checks it
        // here. The message must contain "required": `classify_execute_error`
        // keys off that word in the OUTERMOST message to return 400, not 500.
        if matches!(mode, CreationMode::Restart { .. }) {
            let present = merged_input.as_object();
            let mut missing: Vec<&str> = task
                .input
                .iter()
                .filter(|(name, field)| {
                    field.required
                        && field.default.is_none()
                        && !present.map(|m| m.contains_key(*name)).unwrap_or(false)
                })
                .map(|(name, _)| name.as_str())
                .collect();
            missing.sort_unstable();
            if !missing.is_empty() {
                bail!(
                    "Restart input is missing required field(s) with no default: {}",
                    missing.join(", ")
                );
            }
        }

        // Resolve connection inputs (replace connection names with full objects).
        // Qualified names (`ws.conn`) resolve against other workspaces, gated by `shared`.
        let ws_set = WorkspaceSet::load(workspaces, workspace_name, Some(workspace_config)).await;
        let resolved_input = resolve_connection_inputs(&merged_input, &task.input, &ws_set)
            .context(OwnerSideRender)
            .context("Failed to resolve connection inputs")?;

        // § 4.3: the world a `ref:` resolves in, and this job's own pin — the
        // base pin of every un-ref'd name written in `workspace_config`.
        let (library_names, configured, git) = ref_world_sets(workspaces);
        let world = RefWorld {
            library_names: &library_names,
            configured: &configured,
            git: &git,
        };
        let job_pin: Option<PinRef> = git_ref.zip(revision).map(|(r, c)| PinRef {
            git_ref: r.to_string(),
            commit: c.to_string(),
        });

        let memo = RefMemo::seeded(workspace_name, job_pin.as_ref());

        // Build job steps from the task flow. Every pin is resolved and
        // ensured here, before the creation transaction opens: a pin failure
        // returns before any row is written.
        let mut new_steps = Vec::new();
        // Generate job_id upfront so steps can reference it
        let job_id = Uuid::new_v4();

        let ctx = StepRowCtx {
            workspaces,
            job_id,
            workspace_name,
            workspace_config,
            task_name,
            job_pin: job_pin.as_ref(),
            world: &world,
            memo: &memo,
            ws_set: &ws_set,
            defaults,
        };
        for (step_name, flow_step) in &task.flow {
            // One unit of progress of the retry loop (task step retry spec
            // § 4.6): pin resolution can be slow.
            crate::retry_wake::beat();
            let status = initial_status(flow_step);
            let step = match flow_step.git_ref.as_deref().map(classify_ref) {
                // Spec 2026-10-15 § 5.1: resolved when the step becomes ready.
                Some(RefKind::Template) => deferred_row(&ctx, step_name, flow_step, status)?,
                _ => resolve_step_row(&ctx, step_name, flow_step, status, None).await?,
            };
            new_steps.push(step);
        }

        // Create job and steps atomically in a transaction
        let mut tx = pool.begin().await.context("Failed to begin transaction")?;

        // Task step retry spec § 4.2: the parent row's claim comes first (lock
        // order parent job, parent step, child job), in this transaction, so
        // a stop can never leave the row `running` without a child, or a
        // child whose row was not claimed.
        if let CreationMode::TaskChild { claim } = &mode {
            let pin = claim
                .task_pin
                .as_ref()
                .map(|(w, r, c)| (w.as_str(), r.as_str(), c.as_str()));
            if !JobStepRepo::claim_task_dispatch_tx(
                &mut tx,
                claim.job_id,
                &claim.step_name,
                pin,
                claim.observed_attempt,
                &claim.display_input,
            )
            .await?
            {
                tx.rollback().await.ok();
                return Err(anyhow::Error::new(TaskClaimLost));
            }
        }

        let pin_cols = git_ref.map(|r| JobPinCols {
            git_ref: r.to_string(),
            task_folder: task.folder.clone(),
        });
        JobRepo::create_with_parent_tx_id(
            &mut *tx,
            job_id,
            workspace_name,
            task_name,
            &task.mode,
            Some(resolved_input),
            source_type,
            source_id,
            parent_job_id,
            parent_step_name,
            task.timeout
                .map(|d| i32::try_from(d.as_secs()).expect("timeout validated to fit i32"))
                .or(defaults.job_timeout_secs),
            revision,
            raw_input_to_persist,
            lineage_source_job_id,
            restart_lineage,
            // `max_attempts` counts total executions; the DB column counts
            // retries only, so it's stored as `max_attempts - 1` (same
            // convention as the step-level `max_retries` above). Validation
            // guarantees `max_attempts >= 1`, so this subtraction never
            // underflows. Child (`type: task`) jobs carry this too, but
            // `terminal::plan` gates the retry decision on top-level, so
            // they never actually retry.
            task.retry
                .as_ref()
                .map(|r| i32::try_from(r.max_attempts - 1).expect("max_attempts fits i32")),
            pin_cols.as_ref(),
        )
        .await
        .context("Failed to create job")?;
        if let CreationMode::TaskChild { claim } = &mode {
            JobRepo::set_parent_step_attempt_tx(&mut tx, job_id, claim.observed_attempt).await?;
        }

        // In the creation transaction: a refused value rolls the job back.
        if !file_values.is_empty() {
            attach_all_tx(
                &mut tx,
                job_id,
                workspace_name,
                task_name,
                &file_values,
                files,
                file_lineage,
            )
            .await?;
        }

        // A beat per insert statement (task step retry spec § 4.6).
        JobStepRepo::create_steps_tx_with(&mut tx, &new_steps, &mut crate::retry_wake::beat)
            .await
            .context("Failed to create job steps")?;

        // The job's ref memo (spec 2026-10-15 § 5.2): its own pin and every
        // static ref this creation resolved. Deferred steps resolve against it.
        JobRefPinRepo::insert_many_tx(&mut *tx, job_id, &memo.entries())
            .await
            .context("persist the job's ref memo")?;

        // Restart: overwrite the freshly created rows outside the restart set
        // with the source job's terminal state, inside the SAME transaction —
        // a job must never be visible with carried rows still `ready`, or a
        // worker could claim a step that is meant to be skipped entirely.
        if let CreationMode::Restart { plan, .. } = &mode {
            JobStepRepo::seed_steps_tx(&mut tx, job_id, &plan.carried)
                .await
                .context("seed carried-over steps")?;
        }
        if let CreationMode::Retry {
            failed_job_id,
            root_job_id,
            retry_attempt,
        } = &mode
        {
            JobRepo::link_retry_tx(
                &mut tx,
                *failed_job_id,
                job_id,
                *root_job_id,
                *retry_attempt,
            )
            .await
            .context("link the retry job to its chain")?;
        }

        tx.commit().await.context("Failed to commit job creation")?;

        // Task step retry spec § 4.2: the parent job `pending` → `running`
        // (with its start) AFTER the commit — an `UPDATE` of the job row
        // after the claim's `FOR SHARE` in one transaction could deadlock two
        // dispatchers of one parent — and BEFORE the child's initialisation,
        // so a child that finishes during it settles a `running` parent, not
        // a `pending` one without `started_at`. A lost claim returned above:
        // it never starts the parent. An error here is logged, not returned:
        // the child is committed and must still be initialised.
        if let CreationMode::TaskChild { claim } = &mode {
            if let Err(e) = JobRepo::mark_running_if_pending_server(pool, claim.job_id).await {
                tracing::warn!(
                    parent_job_id = %claim.job_id,
                    child_job_id = %job_id,
                    "failed to mark the parent job running: {:#}",
                    e
                );
            }
        }

        metrics::counter!(
            crate::metrics::STROEM_JOBS_CREATED_TOTAL,
            "source_type" => source_type.to_owned(),
        )
        .increment(1);

        tracing::info!("Created job {} with {} steps", job_id, new_steps.len());

        // ── Post-commit initialisation ────────────────────────────────────
        // The job row is committed; anything that fails from here on must be
        // made visible on the job instead of surfacing as a 500 with a
        // committed `pending` job left behind (spec §6.2 / P8).
        //
        // Everything a freshly committed job owes before it can be handed back
        // lives inside this block: root-step promotion/expansion, `type: task`
        // dispatch, `type: approval` dispatch, and final settlement. Approval
        // dispatch in particular MUST be covered — a transient failure before
        // `mark_suspended` leaves an approval step `ready` forever, since
        // neither workers nor the unmatched-step sweep ever touch approvals.
        // Settlement is covered for the same reason: an error there would
        // otherwise return a 500 over a committed, non-terminal job.
        //
        // The block's value is the settled status, if the job reached a
        // terminal state during initialisation.
        let init = crate::settlement::dispatch::init(
            pool,
            workspaces,
            workspace_config,
            workspace_name,
            job_id,
            task_name,
            task,
            defaults,
        )
        .await;

        let settled = match init {
            Ok(settled) => settled,
            Err(e) => {
                let msg = format!("[creation] initialisation failed: {:#}", e);
                tracing::error!(job_id = %job_id, "{}", msg);
                compensate_failed_init(pool, job_id, &msg)
                    .await
                    .context(ChildCommitted)?;
                return Ok(CreatedJob::new(job_id, true));
            }
        };

        Ok(CreatedJob::new(job_id, settled.is_some()))
    })
}

/// Fail a committed job whose initialisation errored (spec §6.2 / P8). One
/// transaction: a half-applied compensation would leave failed steps under a
/// non-terminal job with no live step to trigger another sweep. The steps
/// are failed only if the job was still live: a job that a user cancelled
/// during its initialisation stays `cancelled` (task step retry spec § 4.2,
/// D1: its step is not retried).
async fn compensate_failed_init(pool: &PgPool, job_id: Uuid, msg: &str) -> Result<()> {
    let mut tx = pool
        .begin()
        .await
        .context("begin compensation transaction after initialisation error")?;
    // Job row before steps: the lock order of `release_claim` (job → step), so
    // the two never deadlock (40P01).
    let applied = JobRepo::mark_failed_tx(&mut *tx, job_id)
        .await
        .context("mark job failed after initialisation error")?;
    if applied {
        JobStepRepo::fail_non_terminal_steps_tx(&mut *tx, job_id, msg)
            .await
            .context("fail steps after initialisation error")?;
    }
    tx.commit()
        .await
        .context("commit compensation after initialisation error")?;
    Ok(())
}

/// The task pin a `type: task` step carries (spec § 6 `task_*` columns): the
/// task owner `T` and the commit its task runs at. Stamped at parent creation;
/// dispatch reads it and never infers a pin from the parent job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskPinStamp {
    pub workspace: String,
    pub git_ref: String,
    pub commit: String,
}

/// The one place a `NewJobStep` is built from a flow step and its resolved
/// action. Used by job creation and by hook-job creation (spec §8.2).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_step(
    job_id: Uuid,
    step_name: &str,
    action_name: String,
    flow_step: &FlowStep,
    action: &ActionDef,
    input: Option<serde_json::Value>,
    status: StepStatus,
    defaults: JobDefaults,
    action_workspace: Option<String>,
    action_revision: Option<String>,
    action_ref: Option<String>,
    task_pin: Option<TaskPinStamp>,
) -> NewJobStep {
    let action_spec = serde_json::to_value(action).ok();
    let required_ability = compute_required_ability(action);
    let required_tags = compute_required_tags(action);
    let runner = derive_runner(action);
    // A `type: task` row is eligible for retry (task step retry spec § 4.3,
    // § 4.10) only when it is created with the switch on: it then keeps its
    // input template and a budget clamped to the validated range (D9). With
    // the switch off it carries neither, and never retries (Phase A).
    let is_task = action.action_type == "task";
    let (retry, input_template) = if is_task && defaults.task_step_retry {
        (
            clamp_task_retry(retry_cols(
                resolve_step_retry_config(flow_step, action).as_ref(),
            )),
            Some(input.clone().unwrap_or_else(|| serde_json::json!({}))),
        )
    } else if is_task {
        (retry_cols(None), None)
    } else {
        (
            retry_cols(resolve_step_retry_config(flow_step, action).as_ref()),
            None,
        )
    };

    NewJobStep {
        job_id,
        step_name: step_name.to_string(),
        action_name,
        action_type: action.action_type.clone(),
        action_image: action.image.clone(),
        action_spec,
        input,
        status: status.to_string(), // NewJobStep.status is String for DB compatibility
        required_ability,
        required_tags,
        runner,
        timeout_secs: step_timeout(flow_step, defaults),
        when_condition: flow_step.when.clone(),
        for_each_expr: for_each_text(flow_step),
        loop_source: None,
        loop_index: None,
        loop_total: None,
        loop_item: None,
        max_retries: retry.max_retries,
        retry_backoff_secs: retry.backoff_secs,
        retry_strategy: retry.strategy,
        retry_jitter: retry.jitter,
        action_workspace,
        action_revision,
        action_ref,
        task_workspace: task_pin.as_ref().map(|p| p.workspace.clone()),
        task_ref: task_pin.as_ref().map(|p| p.git_ref.clone()),
        task_revision: task_pin.map(|p| p.commit),
        ref_template: None,
        input_template,
    }
}

/// `timeout_secs` of a step: its own timeout, else the server default.
fn step_timeout(flow_step: &FlowStep, defaults: JobDefaults) -> Option<i32> {
    flow_step
        .timeout
        .map(|d| i32::try_from(d.as_secs()).expect("timeout validated to fit i32"))
        .or(defaults.step_timeout_secs)
}

/// `for_each_expr`: the raw string of a template, compact JSON of a literal array.
fn for_each_text(flow_step: &FlowStep) -> Option<String> {
    flow_step.for_each.as_ref().map(|v| match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

/// The four retry columns. `max_attempts` counts executions; the column counts
/// retries, so it stores `max_attempts - 1`. Validation range-checks step- and
/// task-level `retry:` but not an action's, so both values saturate instead of
/// panicking (`max_attempts: 0` → no retry).
struct RetryCols {
    max_retries: Option<i32>,
    backoff_secs: Option<i32>,
    strategy: Option<String>,
    jitter: bool,
}

/// Task step retry spec D9: a `type: task` row's budget stays in the range
/// validation enforces on a step's `retry:` (at most 10 executions, `delay`
/// at most 1 h), because an action-level `retry:` is never range-checked.
fn clamp_task_retry(cols: RetryCols) -> RetryCols {
    RetryCols {
        max_retries: cols.max_retries.map(|m| m.min(TASK_RETRY_MAX_RETRIES)),
        backoff_secs: cols.backoff_secs.map(|d| d.min(TASK_RETRY_MAX_DELAY_SECS)),
        ..cols
    }
}

/// D9 limits: `max_retries` = `max_attempts - 1`, so 9 is 10 executions.
const TASK_RETRY_MAX_RETRIES: i32 = 9;
const TASK_RETRY_MAX_DELAY_SECS: i32 = 3600;

fn retry_cols(retry: Option<&RetryConfig>) -> RetryCols {
    RetryCols {
        max_retries: retry
            .map(|r| i32::try_from(r.max_attempts.saturating_sub(1)).unwrap_or(i32::MAX)),
        backoff_secs: retry.map(|r| i32::try_from(r.delay.as_secs()).unwrap_or(i32::MAX)),
        strategy: retry.map(|r| {
            if r.backoff == BackoffStrategy::Exponential {
                "exponential".to_string()
            } else {
                "fixed".to_string()
            }
        }),
        jitter: retry.is_some_and(|r| r.jitter),
    }
}

/// What every flow step of one job resolves against (spec 2026-10-15 § 5.3
/// step 5): the job's own config and pin, the ref world, the memo and the
/// job's connection set. Built once per creation and once per deferred-step
/// resolution.
pub(crate) struct StepRowCtx<'a> {
    pub workspaces: &'a WorkspaceManager,
    pub job_id: Uuid,
    pub workspace_name: &'a str,
    pub workspace_config: &'a WorkspaceConfig,
    pub task_name: &'a str,
    pub job_pin: Option<&'a PinRef>,
    pub world: &'a RefWorld<'a>,
    pub memo: &'a RefMemo,
    pub ws_set: &'a WorkspaceSet<'a>,
    pub defaults: JobDefaults,
}

/// The status a flow step is created with: a root step with no `when` and no
/// `for_each` is `ready`; every other step waits for the cascade.
fn initial_status(flow_step: &FlowStep) -> StepStatus {
    if flow_step.for_each.is_some() {
        // For-each steps always start pending — expanded at promotion time
        StepStatus::Pending
    } else if flow_step.depends_on.is_empty() && flow_step.when.is_none() {
        StepStatus::Ready
    } else {
        // Steps with `when` conditions start as pending even if they
        // have no deps — the post-creation promote loop evaluates them.
        StepStatus::Pending
    }
}

/// One flow step's row (spec 2026-10-15 § 5.3 step 5): its action resolved
/// (git-refs § 4.3), the creation checks run, the columns built — the SAME
/// code for job creation (static refs) and for the deferred-step pass
/// (`git_ref_override` = the rendered, checked value).
pub(crate) async fn resolve_step_row(
    ctx: &StepRowCtx<'_>,
    step_name: &str,
    flow_step: &FlowStep,
    status: StepStatus,
    git_ref_override: Option<&str>,
) -> Result<NewJobStep> {
    let StepAction {
        action,
        workspace: action_workspace,
        revision: action_revision,
        name: action_name,
        owner_cfg,
        pin: action_pin,
    } = resolve_step_action(
        ctx.workspaces,
        ctx.workspace_name,
        ctx.workspace_config,
        ctx.job_pin,
        step_name,
        flow_step,
        git_ref_override.or(flow_step.git_ref.as_deref()),
        ctx.world,
        ctx.memo,
    )
    .await?;

    // Fail fast (400) on literal connection references the worker would
    // otherwise reject at claim time. Templated values cannot be checked here.
    let mut task_pin: Option<TaskPinStamp> = None;
    if action.action_type == "task" {
        let task_ref = action
            .task
            .as_deref()
            .context("type: task action missing task field")?;
        match action.git_ref.as_deref() {
            // Spec 2026-10-15 § 5.6: a templated task ref resolves at
            // dispatch. Only its syntax is checked now; no task pin.
            Some(r) if classify_ref(r) == RefKind::Template => {
                check_ref_template_syntax(r)
                    .map_err(anyhow::Error::new)
                    .with_context(|| {
                        format!(
                            "step '{step_name}': action '{action_name}' has an invalid `ref` template"
                        )
                    })?;
            }
            task_git_ref => {
                let base_ws: &str = action_workspace.as_deref().unwrap_or(ctx.workspace_name);
                let base_cfg: &WorkspaceConfig =
                    owner_cfg.as_deref().unwrap_or(ctx.workspace_config);
                // The pin of the config this action is written in (§ 4.3 base
                // pin): the step's action pin, else — for an action of the
                // job's own config — the job's. A live foreign action has none.
                let base_pin: Option<PinRef> = match (&action_pin, &action_workspace) {
                    (Some(p), _) => Some(p.clone()),
                    (None, None) => ctx.job_pin.cloned(),
                    (None, Some(_)) => None,
                };
                let (resolved, pin) = resolve_task_for_step(
                    ctx.workspaces,
                    base_ws,
                    base_cfg,
                    base_pin.as_ref(),
                    task_ref,
                    task_git_ref,
                    ctx.world,
                    ctx.memo,
                )
                .await?;
                // A self-reference is the same task at the same pin; the same
                // task at another commit is a different version (bounded by
                // MAX_TASK_DEPTH like any nesting).
                if resolved.workspace == ctx.workspace_name
                    && resolved.task_name == ctx.task_name
                    && pin.as_ref() == ctx.job_pin
                {
                    bail!(
                        "task '{}' is a self-reference to '{}/{}' (invalid)",
                        task_ref,
                        ctx.workspace_name,
                        ctx.task_name
                    );
                }
                precheck_task_step_literals(
                    step_name,
                    flow_step,
                    &resolved,
                    ctx.workspaces,
                    RoleConfig {
                        workspace: ctx.workspace_name,
                        config: ctx.workspace_config,
                    },
                    base_cfg,
                )
                .await?;
                task_pin = pin.map(|p| TaskPinStamp {
                    workspace: resolved.workspace.clone(),
                    git_ref: p.git_ref,
                    commit: p.commit,
                });
            }
        }
    } else {
        // Role-scoped (spec § 7.4): the job's own config is the caller, the
        // action's owner config (pinned or live) its owner — the same roles
        // the claim path resolves with.
        let roles = RoleScope {
            caller: RoleConfig {
                workspace: ctx.workspace_name,
                config: ctx.workspace_config,
            },
            action_owner: action_workspace.as_deref().map(|ws| RoleConfig {
                workspace: ws,
                config: owner_cfg.as_deref().unwrap_or(ctx.workspace_config),
            }),
            task_owner: None,
            others: ctx.ws_set,
        };
        precheck_literal_connection_inputs(step_name, flow_step, &action, &roles)?;
    }

    Ok(build_step(
        ctx.job_id,
        step_name,
        action_name,
        flow_step,
        &action,
        Some(serde_json::to_value(&flow_step.input).unwrap_or_default()),
        status,
        ctx.defaults,
        action_workspace,
        action_revision,
        action_pin.map(|p| p.git_ref),
        task_pin,
    ))
}

/// A flow step whose `ref:` is a template (spec 2026-10-15 § 5.1): the owner
/// is decided now from the action name (D11, § 4.2 rule 4 — an unknown, a
/// library or a non-git owner is a 400 here), the template is checked for
/// syntax (§ 7), and everything derived from the action is left for the
/// resolution pass. Retry columns come from the flow step's own `retry:`
/// when present; the action's are filled at resolution.
fn deferred_row(
    ctx: &StepRowCtx<'_>,
    step_name: &str,
    flow_step: &FlowStep,
    status: StepStatus,
) -> Result<NewJobStep> {
    let template = flow_step
        .git_ref
        .as_deref()
        .expect("deferred_row is called only for a templated ref");
    check_ref_template_syntax(template)
        .map_err(anyhow::Error::new)
        .with_context(|| format!("step '{step_name}': invalid `ref` template"))?;
    let RefPlan::AtRef { target, .. } = plan_reference(
        ctx.workspace_name,
        None,
        &flow_step.action,
        Some(template),
        ctx.world,
    )?
    else {
        unreachable!("plan_reference returns AtRef whenever a ref is given")
    };
    let retry = retry_cols(flow_step.retry.as_ref());
    Ok(NewJobStep {
        job_id: ctx.job_id,
        step_name: step_name.to_string(),
        action_name: target.local_name,
        action_type: DEFERRED_ACTION_TYPE.to_string(),
        action_image: None,
        action_spec: None,
        input: Some(serde_json::to_value(&flow_step.input).unwrap_or_default()),
        status: status.to_string(),
        required_ability: DEFERRED_ACTION_TYPE.to_string(),
        required_tags: Vec::new(),
        runner: "none".to_string(),
        timeout_secs: step_timeout(flow_step, ctx.defaults),
        when_condition: flow_step.when.clone(),
        for_each_expr: for_each_text(flow_step),
        loop_source: None,
        loop_index: None,
        loop_total: None,
        loop_item: None,
        max_retries: retry.max_retries,
        retry_backoff_secs: retry.backoff_secs,
        retry_strategy: retry.strategy,
        retry_jitter: retry.jitter,
        action_workspace: Some(target.owner),
        action_revision: None,
        action_ref: None,
        task_workspace: None,
        task_ref: None,
        task_revision: None,
        ref_template: Some(template.to_string()),
        // Every deferred row keeps its template while the switch is on: its
        // action type is known only at the resolve, which never writes this
        // column (task step retry spec § 4.3).
        input_template: ctx
            .defaults
            .task_step_retry
            .then(|| serde_json::to_value(&flow_step.input).unwrap_or_default()),
    })
}

/// Compute the nesting depth of a job by walking the parent chain.
pub(crate) async fn compute_depth(pool: &PgPool, job: &JobRow) -> Result<u32> {
    let mut depth = 0u32;
    let mut current_parent = job.parent_job_id;
    while let Some(parent_id) = current_parent {
        crate::retry_wake::beat(); // one job read per level (spec 2026-12-09 § 4.6)
        depth += 1;
        if depth >= MAX_TASK_DEPTH {
            break;
        }
        let parent = JobRepo::get(pool, parent_id).await?;
        current_parent = parent.and_then(|p| p.parent_job_id);
    }
    Ok(depth)
}

/// Which config a resolved task lives in: the base config the caller already
/// holds, or another workspace's snapshot.
#[derive(Debug)]
pub(crate) enum OwnerConfig {
    Base,
    Foreign(Arc<WorkspaceConfig>),
}

/// A `type: task` reference resolved to its owner (spec § 3.1).
#[derive(Debug)]
pub(crate) struct ResolvedTask {
    pub workspace: String,
    pub task_name: String,
    pub task: TaskDef,
    pub config: OwnerConfig,
}

impl ResolvedTask {
    pub(crate) fn config<'a>(&'a self, base: &'a WorkspaceConfig) -> &'a WorkspaceConfig {
        match &self.config {
            OwnerConfig::Base => base,
            OwnerConfig::Foreign(c) => c.as_ref(),
        }
    }
}

/// Where today's rule (§ 4.3 without `ref`) puts a `type: task` reference
/// written in `base_cfg`.
enum TaskRefOwner<'r> {
    /// A key of `base_cfg.tasks` (local and library-flattened names).
    BaseKey,
    /// A dotted `ws.task` on a base miss, `ws` configured.
    Qualified { ws: &'r str, name: &'r str },
}

/// Today's owner rule for `task_ref`: a key of `base_cfg.tasks` first, else a
/// dotted `ws.task` naming a configured workspace. Errors are the outermost
/// message on purpose — `classify_execute_error` keys off them.
fn task_ref_owner<'r>(
    workspaces: &WorkspaceManager,
    base_ws: &str,
    base_cfg: &WorkspaceConfig,
    task_ref: &'r str,
) -> Result<TaskRefOwner<'r>> {
    if base_cfg.tasks.contains_key(task_ref) {
        return Ok(TaskRefOwner::BaseKey);
    }
    if let (Some(ws), name) = parse_qualified_ref(task_ref) {
        if !workspaces.has_workspace(ws) {
            bail!("task '{}': unknown workspace '{}'", task_ref, ws);
        }
        return Ok(TaskRefOwner::Qualified { ws, name });
    }
    bail!("Task '{}' not found in workspace '{}'", task_ref, base_ws)
}

/// Resolve `task_ref` relative to `base_ws` (the ACTION's owner): a key of
/// `base_cfg.tasks` first (local and library-flattened names), else a dotted
/// `ws.task` against another loaded workspace, LIVE. Errors are the outermost
/// message on purpose — `classify_execute_error` keys off them.
pub(crate) async fn resolve_task_ref(
    workspaces: &WorkspaceManager,
    base_ws: &str,
    base_cfg: &WorkspaceConfig,
    task_ref: &str,
) -> Result<ResolvedTask> {
    let (ws, name) = match task_ref_owner(workspaces, base_ws, base_cfg, task_ref)? {
        TaskRefOwner::BaseKey => {
            return Ok(ResolvedTask {
                workspace: base_ws.to_string(),
                task_name: task_ref.to_string(),
                task: base_cfg.tasks[task_ref].clone(),
                config: OwnerConfig::Base,
            })
        }
        TaskRefOwner::Qualified { ws, name } => (ws, name),
    };
    let cfg = workspaces.get_config(ws).await.ok_or_else(|| {
        anyhow::anyhow!("task '{}': workspace '{}' is not available", task_ref, ws)
    })?;
    let task = cfg.tasks.get(name).cloned().ok_or_else(|| {
        anyhow::anyhow!(
            "task '{}': workspace '{}' has no task '{}'",
            task_ref,
            ws,
            name
        )
    })?;
    Ok(ResolvedTask {
        workspace: ws.to_string(),
        task_name: name.to_string(),
        task,
        config: OwnerConfig::Foreign(cfg),
    })
}

/// The sets a `ref:` resolves in (spec § 4.3): library prefixes, configured
/// workspaces, and the git workspaces among them (only those can be pinned).
pub(crate) fn ref_world_sets(
    workspaces: &WorkspaceManager,
) -> (HashSet<String>, HashSet<String>, HashSet<String>) {
    let libraries: HashSet<String> = workspaces.get_library_paths().into_keys().collect();
    let configured: HashSet<String> = workspaces.configured_names().into_iter().collect();
    let git: HashSet<String> = configured
        .iter()
        .filter(|n| workspaces.pins().is_git(n))
        .cloned()
        .collect();
    (libraries, configured, git)
}

/// F43: a `ref:` is parsed before it is resolved, so a malformed one is a
/// [`GitRefError`](stroem_common::git_ref::GitRefError) (a 400 "invalid ref
/// name"), never a ref that was not found. `what` names where it is written.
fn parse_ref(git_ref: &str, what: &str) -> Result<()> {
    stroem_common::git_ref::parse_git_ref(git_ref)
        .map(|_| ())
        .with_context(|| format!("{what}: invalid ref name"))
}

/// One job creation's `(owner workspace, ref as written) → PinRef` memo: every
/// ref in a creation resolves to a commit ONCE, so a branch that moves between
/// two steps cannot split the job across two commits of the same ref. Keyed by
/// the string as written (`release/2.3` and `refs/heads/release/2.3` are
/// distinct, as their state partitions are). A std mutex, locked briefly and
/// never across an `.await`.
#[derive(Default)]
pub(crate) struct RefMemo(std::sync::Mutex<HashMap<(String, String), PinRef>>);

impl RefMemo {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A memo seeded with the job's own pin, so an explicit `ref:` naming the
    /// job's workspace at the job's ref string reuses the job's commit.
    fn seeded(workspace: &str, pin: Option<&PinRef>) -> Self {
        let memo = Self::new();
        if let Some(p) = pin {
            memo.insert(workspace, &p.git_ref, p.clone());
        }
        memo
    }

    pub(crate) fn get(&self, owner: &str, git_ref: &str) -> Option<PinRef> {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&(owner.to_string(), git_ref.to_string())).cloned()
    }

    pub(crate) fn insert(&self, owner: &str, git_ref: &str, pin: PinRef) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.entry((owner.to_string(), git_ref.to_string()))
            .or_insert(pin);
    }

    /// A memo holding a job's persisted entries (`job_ref_pin`), for the
    /// deferred-step pass (spec 2026-10-15 § 5.3 step 5).
    pub(crate) fn from_rows(rows: &[stroem_db::JobRefPinRow]) -> Self {
        let memo = Self::new();
        for row in rows {
            memo.insert(
                &row.workspace,
                &row.git_ref,
                PinRef {
                    git_ref: row.git_ref.clone(),
                    commit: row.commit.clone(),
                },
            );
        }
        memo
    }

    /// Every entry, to persist (`job_ref_pin`, spec 2026-10-15 § 5.2).
    pub(crate) fn entries(&self) -> Vec<stroem_db::JobRefPinRow> {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .map(|((workspace, git_ref), pin)| stroem_db::JobRefPinRow {
                workspace: workspace.clone(),
                git_ref: git_ref.clone(),
                commit: pin.commit.clone(),
            })
            .collect()
    }
}

/// § 4.3 steps 4–5: `owner`@`git_ref` resolved to a commit, and the config at
/// that commit. The commit is resolved once per `memo` (a hit only ensures the
/// memoised commit). A `PinLoadFailed` is replaced by its fixed sentence
/// ([`WorkspaceManager::pin_error_for_user`]); every other `PinError`
/// propagates as is, for `classify_execute_error` to downcast.
pub(crate) async fn pin_at_ref(
    workspaces: &WorkspaceManager,
    memo: &RefMemo,
    owner: &str,
    git_ref: &str,
) -> Result<(PinRef, Arc<Pinned>)> {
    let pin = match memo.get(owner, git_ref) {
        Some(pin) => pin,
        None => {
            let pin = workspaces.pins().resolve(owner, git_ref).await?.pin_ref();
            memo.insert(owner, git_ref, pin.clone());
            // A concurrent insert cannot happen within one creation, but
            // re-read so the memoised value always wins.
            memo.get(owner, git_ref).unwrap_or(pin)
        }
    };
    match workspaces.pins().ensure(owner, &pin.commit).await {
        Ok(pinned) => Ok((pin, pinned)),
        Err(e) => Err(workspaces.pin_error_for_user(owner, &pin, e).await),
    }
}

/// Action `local` of `cfg`, the config of `owner` at ref `git_ref`. Missing →
/// the "has no action … at ref" phrase (a 400).
fn action_at(
    written: &str,
    owner: &str,
    cfg: &WorkspaceConfig,
    local: &str,
    git_ref: &str,
) -> Result<ActionDef> {
    cfg.actions.get(local).cloned().ok_or_else(|| {
        anyhow::Error::new(MissingAtRef {
            kind: "action",
            written: written.to_string(),
            owner: owner.to_string(),
            local: local.to_string(),
            git_ref: git_ref.to_string(),
        })
    })
}

/// Task `local` of `cfg`, the config of `ws` at ref `git_ref`. Missing → the
/// "has no task … at ref" phrase (a 400).
fn task_named_at(
    task_ref: &str,
    ws: &str,
    cfg: &WorkspaceConfig,
    local: &str,
    git_ref: &str,
) -> Result<TaskDef> {
    cfg.tasks.get(local).cloned().ok_or_else(|| {
        anyhow::Error::new(MissingAtRef {
            kind: "task",
            written: task_ref.to_string(),
            owner: ws.to_string(),
            local: local.to_string(),
            git_ref: git_ref.to_string(),
        })
    })
}

/// The task `task_ref` names in `cfg`, the PINNED config of `ws` at ref
/// `git_ref`: its full key first (local and library-flattened names), its
/// bare name otherwise (`ws.task`). Returns the local name and the task. For
/// an inherited pin (§ 4.3) and for a step's stamped task pin (dispatch).
pub(crate) fn task_at(
    ws: &str,
    cfg: &WorkspaceConfig,
    task_ref: &str,
    git_ref: &str,
) -> Result<(String, TaskDef)> {
    let local = if cfg.tasks.contains_key(task_ref) {
        task_ref
    } else {
        parse_qualified_ref(task_ref).1
    };
    let task = task_named_at(task_ref, ws, cfg, local, git_ref)?;
    Ok((local.to_string(), task))
}

/// § 4.3 / § 7.1 for a `type: task` action whose config is `base_cfg` (workspace
/// `base_ws`, pinned at `base_pin` or live): the task owner `T`, its task, and the
/// pin to stamp. `None` ⇒ unpinned; dispatch resolves it live, as today.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_task_for_step(
    workspaces: &WorkspaceManager,
    base_ws: &str,
    base_cfg: &WorkspaceConfig,
    base_pin: Option<&PinRef>,
    task_ref: &str,
    git_ref: Option<&str>,
    world: &RefWorld<'_>,
    memo: &RefMemo,
) -> Result<(ResolvedTask, Option<PinRef>)> {
    if let Some(r) = git_ref {
        parse_ref(r, &format!("task '{task_ref}'"))?;
    }
    match plan_reference(base_ws, base_pin, task_ref, git_ref, world)? {
        RefPlan::AtRef { target, git_ref } => {
            let (pin, pinned) = pin_at_ref(workspaces, memo, &target.owner, &git_ref).await?;
            let task = task_named_at(
                task_ref,
                &target.owner,
                &pinned.config,
                &target.local_name,
                &git_ref,
            )?;
            Ok((
                ResolvedTask {
                    workspace: target.owner,
                    task_name: target.local_name,
                    task,
                    config: OwnerConfig::Foreign(Arc::clone(&pinned.config)),
                },
                Some(pin),
            ))
        }
        RefPlan::Today { base_pin } => {
            // Inheritance follows the RESOLVED owner, never the spelling
            // (F36): `base.task` lands in the base like `task` does, so it is
            // read from the pinned base config, not the live one.
            let owner = match task_ref_owner(workspaces, base_ws, base_cfg, task_ref)? {
                TaskRefOwner::BaseKey => base_ws,
                TaskRefOwner::Qualified { ws, .. } => ws,
            };
            match inherited_pin(base_ws, base_pin.as_ref(), owner) {
                None => Ok((
                    resolve_task_ref(workspaces, base_ws, base_cfg, task_ref).await?,
                    None,
                )),
                Some(pin) => {
                    let (task_name, task) = task_at(base_ws, base_cfg, task_ref, &pin.git_ref)?;
                    Ok((
                        ResolvedTask {
                            workspace: base_ws.to_string(),
                            task_name,
                            task,
                            config: OwnerConfig::Base,
                        },
                        Some(pin),
                    ))
                }
            }
        }
    }
}

/// A flow step's action as its row stamps it (§ 4.3, § 7.1).
struct StepAction {
    action: ActionDef,
    /// `action_workspace`: the owner, when the action is not read from the
    /// job's own config by its full key.
    workspace: Option<String>,
    /// `action_revision`.
    revision: Option<String>,
    /// The owner's local key (`action_name`).
    name: String,
    /// The owner's config when it is not the job's `workspace_config`.
    owner_cfg: Option<Arc<WorkspaceConfig>>,
    /// The pin the action was resolved at: its `ref:`, or the job pin a
    /// self-qualified name inherits. Stamped as `action_ref` + revision.
    pin: Option<PinRef>,
}

/// § 4.3 for a flow step's `action` (+ `ref`), written in `workspace_config`
/// (`workspace_name`, pinned at `job_pin` or live). `step_ref` is the step's
/// own `ref:`, or — for a deferred step — the rendered value (spec 2026-10-15
/// § 5.3 step 5).
#[allow(clippy::too_many_arguments)]
async fn resolve_step_action(
    workspaces: &WorkspaceManager,
    workspace_name: &str,
    workspace_config: &WorkspaceConfig,
    job_pin: Option<&PinRef>,
    step_name: &str,
    flow_step: &FlowStep,
    step_ref: Option<&str>,
    world: &RefWorld<'_>,
    memo: &RefMemo,
) -> Result<StepAction> {
    if let Some(step_ref) = step_ref {
        // With `ref:` the owner is decided syntactically, then the name is
        // looked up in owner@ref (§ 7.1).
        parse_ref(step_ref, &format!("step '{step_name}'"))?;
        let RefPlan::AtRef { target, git_ref } = plan_reference(
            workspace_name,
            None,
            &flow_step.action,
            Some(step_ref),
            world,
        )?
        else {
            unreachable!("plan_reference returns AtRef whenever a ref is given")
        };
        let (pin, pinned) = pin_at_ref(workspaces, memo, &target.owner, &git_ref).await?;
        let action = action_at(
            &flow_step.action,
            &target.owner,
            &pinned.config,
            &target.local_name,
            &git_ref,
        )?;
        if action.action_type == "agent" {
            return Err(RefResolveError::AgentAction(flow_step.action.clone()).into());
        }
        return Ok(StepAction {
            action,
            workspace: Some(target.owner),
            revision: Some(pin.commit.clone()),
            name: target.local_name,
            owner_cfg: Some(Arc::clone(&pinned.config)),
            pin: Some(pin),
        });
    }

    // flow_step.action may be "owner_ws.action" (cross-workspace) or a local name.
    let (owner_ws, bare_action) = parse_qualified_ref(&flow_step.action);
    // Cross-workspace only when it isn't already a local/library-flattened key
    // AND the named workspace exists (library precedence + backward compat).
    let qualified_owner = owner_ws.filter(|ws| {
        !workspace_config.actions.contains_key(&flow_step.action) && workspaces.has_workspace(ws)
    });
    let Some(ws) = qualified_owner else {
        let action = workspace_config
            .actions
            .get(&flow_step.action)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Action '{}' not found in workspace '{}'",
                    flow_step.action,
                    workspace_name
                )
            })?;
        return Ok(StepAction {
            action,
            workspace: None,
            revision: None,
            name: flow_step.action.clone(),
            owner_cfg: None,
            pin: None,
        });
    };

    // Inheritance follows the RESOLVED owner, never the spelling (F36):
    // `etl.hello` inside an etl@R job is etl's own, so it inherits the job pin
    // and is read from the pinned config, not the live one.
    if let Some(pin) = inherited_pin(workspace_name, job_pin, ws) {
        let action = action_at(
            &flow_step.action,
            ws,
            workspace_config,
            bare_action,
            &pin.git_ref,
        )?;
        return Ok(StepAction {
            action,
            workspace: Some(ws.to_string()),
            revision: Some(pin.commit.clone()),
            name: bare_action.to_string(),
            owner_cfg: None,
            pin: Some(pin),
        });
    }

    let owner_cfg = workspaces.get_config(ws).await.ok_or_else(|| {
        anyhow::anyhow!(
            "action '{}': workspace '{}' is not available",
            flow_step.action,
            ws
        )
    })?;
    let action = owner_cfg.actions.get(bare_action).cloned().ok_or_else(|| {
        anyhow::anyhow!(
            "action '{}': workspace '{}' has no action '{}'",
            flow_step.action,
            ws,
            bare_action
        )
    })?;
    Ok(StepAction {
        action,
        workspace: Some(ws.to_string()),
        revision: workspaces.get_revision(ws),
        name: bare_action.to_string(),
        owner_cfg: Some(owner_cfg),
        pin: None,
    })
}

/// Resolve the flow step's connection-typed inputs that are plain string
/// literals (no `{{`), with the same role scope the claim path will use
/// (spec § 7.4), so an author mistake surfaces as a job-creation error instead
/// of a failed step.
pub(crate) fn precheck_literal_connection_inputs(
    step_name: &str,
    flow_step: &FlowStep,
    action: &ActionDef,
    roles: &RoleScope<'_>,
) -> Result<()> {
    if flow_step.when.is_some() {
        // A `when`-guarded step may never run at all (condition false, or the
        // step cascade-skipped). Pre-checking its literal connection inputs
        // at job creation would reject jobs that are perfectly fine to
        // create — keep today's behaviour: a bad literal fails the step at
        // claim time, only if the step is actually reached.
        return Ok(());
    }
    let mut literal_schema = HashMap::new();
    let mut literal_values = serde_json::Map::new();
    for (field, def) in &action.input {
        if stroem_common::template::PRIMITIVE_TYPES.contains(&def.field_type.as_str()) {
            continue;
        }
        if let Some(serde_json::Value::String(s)) = flow_step.input.get(field) {
            if !stroem_common::template::looks_templated(s) {
                literal_schema.insert(field.clone(), def.clone());
                literal_values.insert(field.clone(), serde_json::Value::String(s.clone()));
            }
        }
    }
    if literal_schema.is_empty() {
        return Ok(());
    }
    let owner = roles.action_owner.unwrap_or(roles.caller);
    stroem_common::template::resolve_bucket_by_role(
        &serde_json::Value::Object(literal_values),
        &literal_schema,
        roles.caller,
        owner,
        roles.others,
    )
    .with_context(|| format!("step '{}': failed to resolve connection inputs", step_name))
    .map(|_| ())
}

/// Creation-time pre-check for a `type: task` step (spec § 3.2 item 3): the
/// caller's LITERAL values for the TASK's connection-typed inputs are checked
/// with the same role scope dispatch will use (spec § 7.4). `caller` is the
/// job's own config (pinned or live); the task owner answers with `resolved`'s
/// config at its pin. Caller first, then the task owner — gated by `shared`
/// across a workspace boundary — including the cross-workspace shape rule.
/// `when`-guarded steps are not pre-checked (the step may never run). The
/// error is wrapped so the classifier's "resolve connection" phrase answers
/// 400; an unavailable owner inside the chain still answers 500.
pub(crate) async fn precheck_task_step_literals(
    step_name: &str,
    flow_step: &FlowStep,
    resolved: &ResolvedTask,
    workspaces: &WorkspaceManager,
    caller: RoleConfig<'_>,
    base_cfg: &WorkspaceConfig,
) -> Result<()> {
    if flow_step.when.is_some() {
        return Ok(());
    }
    let mut literals = serde_json::Map::new();
    for (field, def) in &resolved.task.input {
        if stroem_common::template::PRIMITIVE_TYPES.contains(&def.field_type.as_str()) {
            continue;
        }
        match flow_step.input.get(field) {
            Some(serde_json::Value::String(s)) if stroem_common::template::looks_templated(s) => {}
            Some(v) => {
                literals.insert(field.clone(), v.clone());
            }
            None => {}
        }
    }
    if literals.is_empty() {
        return Ok(());
    }
    let t_cfg = resolved.config(base_cfg);
    let set = WorkspaceSet::load(workspaces, &resolved.workspace, Some(t_cfg)).await;
    let roles = RoleScope {
        caller,
        action_owner: None,
        task_owner: Some(RoleConfig {
            workspace: &resolved.workspace,
            config: t_cfg,
        }),
        others: &set,
    };
    stroem_common::template::resolve_task_input_by_provenance_roles(
        &serde_json::Value::Object(literals),
        &serde_json::json!({}),
        &resolved.task.input,
        &roles,
    )
    .with_context(|| format!("step '{}': failed to resolve connection inputs", step_name))
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn step_row(action_yaml: &str, step_yaml: &str) -> NewJobStep {
        step_row_with(action_yaml, step_yaml, false)
    }

    fn step_row_with(action_yaml: &str, step_yaml: &str, task_step_retry: bool) -> NewJobStep {
        let action: ActionDef = serde_yaml::from_str(action_yaml).unwrap();
        let flow_step: FlowStep = serde_yaml::from_str(step_yaml).unwrap();
        build_step(
            Uuid::nil(),
            "s",
            "a".to_string(),
            &flow_step,
            &action,
            Some(serde_json::to_value(&flow_step.input).unwrap()),
            StepStatus::Ready,
            JobDefaults {
                task_step_retry,
                ..JobDefaults::default()
            },
            None,
            None,
            None,
            None,
        )
    }

    /// Task step retry spec § 4.3, § 4.10, D9 (T32): with the switch on, a
    /// `type: task` row gets its input template and a budget clamped to the
    /// validated range (at most 10 executions, `delay` at most 1 h); a worker
    /// row is unchanged and gets no template.
    #[test]
    fn build_step_writes_template_and_clamped_budget_for_a_task_action_with_the_switch_on() {
        let row = step_row_with(
            "{ type: task, task: child }",
            "{ action: a, input: { x: '{{ input.y }}' }, \
               retry: { max_attempts: 2, delay: 5s, backoff: exponential, jitter: true } }",
            true,
        );
        assert_eq!(row.input_template, Some(json!({"x": "{{ input.y }}"})));
        assert_eq!(row.max_retries, Some(1));
        assert_eq!(row.retry_backoff_secs, Some(5));
        assert_eq!(row.retry_strategy.as_deref(), Some("exponential"));
        assert!(row.retry_jitter);

        // Action-level `retry:` is not range-checked: clamp it (D9).
        let row = step_row_with(
            "{ type: task, task: child, retry: { max_attempts: 50, delay: 2h } }",
            "{ action: a }",
            true,
        );
        assert_eq!(row.max_retries, Some(9), "at most 10 executions");
        assert_eq!(row.retry_backoff_secs, Some(3600), "delay at most 1 h");
        assert!(row.input_template.is_some(), "eligible without input too");

        // No `retry:` → eligible, but no budget.
        let row = step_row_with("{ type: task, task: child }", "{ action: a }", true);
        assert!(row.input_template.is_some());
        assert_eq!(row.max_retries, None);

        // A worker row: no template, budget unclamped as today.
        let row = step_row_with(
            "{ type: script, script: 'true', retry: { max_attempts: 50 } }",
            "{ action: a }",
            true,
        );
        assert_eq!(row.input_template, None);
        assert_eq!(row.max_retries, Some(49));
    }

    /// `retry:` has no effect on a `type: task` step, so its row carries no
    /// retry budget, from the step or from the action.
    #[test]
    fn build_step_writes_no_retry_budget_for_a_task_action() {
        let row = step_row(
            "{ type: task, task: child, retry: { max_attempts: 3 } }",
            "{ action: a, retry: { max_attempts: 2, delay: 5s, backoff: exponential, jitter: true } }",
        );
        assert_eq!(row.max_retries, None);
        assert_eq!(row.retry_backoff_secs, None);
        assert_eq!(row.retry_strategy, None);
        assert!(!row.retry_jitter);
        assert_eq!(row.input_template, None, "switch off: not eligible");

        let row = step_row(
            "{ type: script, script: 'true' }",
            "{ action: a, retry: { max_attempts: 2, delay: 5s } }",
        );
        assert_eq!(row.max_retries, Some(1), "other types keep it");
        assert_eq!(row.retry_backoff_secs, Some(5));
    }

    /// An action-level `retry:` is not range-checked by validation, so
    /// creation must not panic on one: `max_attempts: 0` means no retry.
    #[test]
    fn retry_cols_saturate_out_of_range_values() {
        let cols = retry_cols(Some(&RetryConfig {
            max_attempts: 0,
            delay: stroem_common::duration::HumanDuration(u64::MAX),
            backoff: BackoffStrategy::Fixed,
            jitter: false,
        }));
        assert_eq!(cols.max_retries, Some(0));
        assert_eq!(cols.backoff_secs, Some(i32::MAX));
        let cols = retry_cols(Some(&RetryConfig {
            max_attempts: u32::MAX,
            delay: stroem_common::duration::HumanDuration(1),
            backoff: BackoffStrategy::Fixed,
            jitter: false,
        }));
        assert_eq!(cols.max_retries, Some(i32::MAX));
    }

    #[test]
    fn apply_replay_fields_copies_the_source_value_whole() {
        let mut schema = HashMap::new();
        schema.insert(
            "cfg".to_string(),
            serde_yaml::from_str::<InputFieldDef>("type: json").unwrap(),
        );
        let mut input = json!({});
        apply_replay_fields(
            &mut input,
            &["cfg".into()],
            &json!({"cfg": {"a": "••••••x"}}),
            &schema,
        )
        .unwrap();
        assert_eq!(input, json!({"cfg": {"a": "••••••x"}}));
    }

    #[test]
    fn apply_replay_fields_rejects_bad_requests_without_echoing_unknown_names() {
        let mut schema = HashMap::new();
        schema.insert(
            "cfg".to_string(),
            serde_yaml::from_str::<InputFieldDef>("type: json").unwrap(),
        );
        schema.insert(
            "req".to_string(),
            serde_yaml::from_str::<InputFieldDef>("{ type: json, required: true }").unwrap(),
        );
        let src = json!({});
        let unknown = apply_replay_fields(&mut json!({}), &["canary-name".into()], &src, &schema)
            .unwrap_err();
        assert!(matches!(unknown, ReplayFieldsError::UnknownField));
        assert!(!unknown.to_string().contains("canary"), "{unknown}");
        let both = apply_replay_fields(&mut json!({"cfg": 1}), &["cfg".into()], &src, &schema)
            .unwrap_err();
        assert_eq!(
            both.to_string(),
            "field 'cfg' is both in input and in replay_fields"
        );
        let missing =
            apply_replay_fields(&mut json!({}), &["req".into()], &src, &schema).unwrap_err();
        assert_eq!(
            missing.to_string(),
            "the source job has no value for required field 'req'"
        );
        let mut absent = json!({});
        apply_replay_fields(&mut absent, &["cfg".into()], &src, &schema).unwrap();
        assert_eq!(
            absent,
            json!({}),
            "absent in source → absent (default applies)"
        );
    }

    #[test]
    fn precheck_rejects_literal_unshared_ref_and_ignores_templates() {
        use crate::workspace_set::WorkspaceSet;
        use std::sync::Arc;
        use stroem_common::models::workflow::{
            ActionDef, ConnectionDef, ConnectionTypeDef, FlowStep, InputFieldDef, WorkspaceConfig,
        };

        let mut owner = WorkspaceConfig::default();
        owner.connection_types.insert(
            "ch".to_string(),
            ConnectionTypeDef {
                properties: Default::default(),
            },
        );
        owner.connections.insert(
            "private".to_string(),
            ConnectionDef {
                connection_type: Some("ch".into()),
                shared: false,
                values: Default::default(),
            },
        );
        owner.connections.insert(
            "open".to_string(),
            ConnectionDef {
                connection_type: Some("ch".into()),
                shared: true,
                values: Default::default(),
            },
        );
        let caller = WorkspaceConfig::default();
        let set = WorkspaceSet::from_parts(
            "caller",
            Some(&caller),
            vec![("owner".to_string(), Arc::new(owner))],
            vec![],
        );
        let roles = RoleScope {
            caller: RoleConfig {
                workspace: "caller",
                config: &caller,
            },
            action_owner: None,
            task_owner: None,
            others: &set,
        };

        let mut action: ActionDef = serde_yaml::from_str("type: script\nscript: echo").unwrap();
        action.input.insert(
            "conn".to_string(),
            InputFieldDef {
                field_type: "owner.ch".to_string(),
                ..serde_yaml::from_str("type: string").unwrap()
            },
        );

        let step = |v: &str| -> FlowStep {
            serde_yaml::from_str(&format!("action: a\ninput:\n  conn: \"{v}\"")).unwrap()
        };

        // Literal, unshared → error mentioning "is not shared"
        let err = precheck_literal_connection_inputs("s", &step("owner.private"), &action, &roles)
            .unwrap_err();
        assert!(format!("{err:#}").contains("is not shared"), "{err:#}");
        // Literal, shared → ok
        precheck_literal_connection_inputs("s", &step("owner.open"), &action, &roles).unwrap();
        // Templated → skipped (no error even though it would not resolve)
        precheck_literal_connection_inputs("s", &step("{{ input.pick }}"), &action, &roles)
            .unwrap();
    }

    #[test]
    fn precheck_block_template_skipped_and_literal_error_is_value_free() {
        use crate::workspace_set::WorkspaceSet;
        use stroem_common::models::workflow::{
            ActionDef, ConnectionTypeDef, FlowStep, InputFieldDef, WorkspaceConfig,
        };

        let mut caller = WorkspaceConfig::default();
        caller.connection_types.insert(
            "ch".to_string(),
            ConnectionTypeDef {
                properties: Default::default(),
            },
        );
        let set = WorkspaceSet::from_parts("caller", Some(&caller), vec![], vec![]);
        let roles = RoleScope {
            caller: RoleConfig {
                workspace: "caller",
                config: &caller,
            },
            action_owner: None,
            task_owner: None,
            others: &set,
        };
        let mut action: ActionDef = serde_yaml::from_str("type: script\nscript: echo").unwrap();
        action.input.insert(
            "conn".to_string(),
            InputFieldDef {
                field_type: "ch".to_string(),
                ..serde_yaml::from_str("type: string").unwrap()
            },
        );
        let step = |v: &str| -> FlowStep {
            serde_yaml::from_str(&format!("action: a\ninput:\n  conn: \"{v}\"")).unwrap()
        };

        precheck_literal_connection_inputs(
            "s",
            &step("{% if true %}CONNCANARY{% endif %}"),
            &action,
            &roles,
        )
        .unwrap();
        precheck_literal_connection_inputs("s", &step("{# c #}CONNCANARY"), &action, &roles)
            .unwrap();
        let err = precheck_literal_connection_inputs("s", &step("CONNCANARY"), &action, &roles)
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("CONNCANARY"), "{text}");
        assert!(text.contains("Input field '"), "{text}");
    }

    #[test]
    fn precheck_skips_when_guarded_step_with_bad_literal() {
        use crate::workspace_set::WorkspaceSet;
        use std::sync::Arc;
        use stroem_common::models::workflow::{
            ActionDef, ConnectionDef, ConnectionTypeDef, FlowStep, InputFieldDef, WorkspaceConfig,
        };

        let mut owner = WorkspaceConfig::default();
        owner.connection_types.insert(
            "ch".to_string(),
            ConnectionTypeDef {
                properties: Default::default(),
            },
        );
        owner.connections.insert(
            "private".to_string(),
            ConnectionDef {
                connection_type: Some("ch".into()),
                shared: false,
                values: Default::default(),
            },
        );
        let caller = WorkspaceConfig::default();
        let set = WorkspaceSet::from_parts(
            "caller",
            Some(&caller),
            vec![("owner".to_string(), Arc::new(owner))],
            vec![],
        );
        let roles = RoleScope {
            caller: RoleConfig {
                workspace: "caller",
                config: &caller,
            },
            action_owner: None,
            task_owner: None,
            others: &set,
        };

        let mut action: ActionDef = serde_yaml::from_str("type: script\nscript: echo").unwrap();
        action.input.insert(
            "conn".to_string(),
            InputFieldDef {
                field_type: "owner.ch".to_string(),
                ..serde_yaml::from_str("type: string").unwrap()
            },
        );

        // Same literal, unshared reference as the rejected case above, but
        // this step is `when`-guarded: the pre-check must not run at all, so
        // job creation is not blocked by a step that may never execute.
        let mut step: FlowStep =
            serde_yaml::from_str("action: a\ninput:\n  conn: \"owner.private\"").unwrap();
        step.when = Some("input.flag".to_string());

        precheck_literal_connection_inputs("s", &step, &action, &roles).unwrap();
    }

    fn cfg_with_task(task: &str) -> WorkspaceConfig {
        let mut c = WorkspaceConfig::default();
        c.tasks.insert(
            task.to_string(),
            TaskDef {
                name: None,
                description: None,
                mode: "distributed".to_string(),
                folder: None,
                input: HashMap::new(),
                flow: HashMap::new(),
                timeout: None,
                retry: None,
                on_success: vec![],
                on_error: vec![],
                on_suspended: vec![],
                on_cancel: vec![],
            },
        );
        c
    }

    #[tokio::test]
    async fn resolve_task_ref_local_hit() {
        let a = cfg_with_task("deploy");
        let mgr = WorkspaceManager::from_configs(vec![("A".into(), a.clone(), None)]);
        let r = resolve_task_ref(&mgr, "A", &a, "deploy").await.unwrap();
        assert_eq!(r.workspace, "A");
        assert_eq!(r.task_name, "deploy");
        assert!(matches!(r.config, OwnerConfig::Base));
    }

    #[tokio::test]
    async fn resolve_task_ref_library_flattened_key_wins() {
        let a = cfg_with_task("common.deploy");
        let mgr = WorkspaceManager::from_configs(vec![
            ("A".into(), a.clone(), None),
            ("common".into(), cfg_with_task("deploy"), None),
        ]);
        let r = resolve_task_ref(&mgr, "A", &a, "common.deploy")
            .await
            .unwrap();
        assert_eq!(r.workspace, "A");
        assert_eq!(r.task_name, "common.deploy");
    }

    #[tokio::test]
    async fn resolve_task_ref_qualified_hit() {
        let a = WorkspaceConfig::default();
        let mgr = WorkspaceManager::from_configs(vec![
            ("A".into(), a.clone(), None),
            ("B".into(), cfg_with_task("deploy"), Some("rev-b".into())),
        ]);
        let r = resolve_task_ref(&mgr, "A", &a, "B.deploy").await.unwrap();
        assert_eq!(r.workspace, "B");
        assert_eq!(r.task_name, "deploy");
        assert!(matches!(r.config, OwnerConfig::Foreign(_)));
        assert!(r.config(&a).tasks.contains_key("deploy"));
    }

    #[tokio::test]
    async fn resolve_task_ref_error_phrases() {
        let a = WorkspaceConfig::default();
        let mgr = WorkspaceManager::from_configs(vec![
            ("A".into(), a.clone(), None),
            ("B".into(), cfg_with_task("deploy"), None),
            // Registered so `mark_unavailable_for_test` has an entry to flip;
            // its content is irrelevant once marked unhealthy.
            ("C".into(), cfg_with_task("deploy"), None),
        ]);
        mgr.mark_unavailable_for_test("C");

        let e = resolve_task_ref(&mgr, "A", &a, "Z.deploy")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(e, "task 'Z.deploy': unknown workspace 'Z'");

        let e = resolve_task_ref(&mgr, "A", &a, "B.nope")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(e, "task 'B.nope': workspace 'B' has no task 'nope'");

        let e = resolve_task_ref(&mgr, "A", &a, "deploy")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(e, "Task 'deploy' not found in workspace 'A'");

        // `has_workspace` is true for "C" (an entry exists), but the entry is
        // unhealthy — the "configured but unavailable" state, distinct from
        // "Z" above which has no entry at all.
        let e = resolve_task_ref(&mgr, "A", &a, "C.deploy")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(e, "task 'C.deploy': workspace 'C' is not available");
    }

    /// Task owner `T`: a `deploy` task with a connection-typed input `db`
    /// (type `pg`, declared in `T`) plus a plain-string `name`; and `T`'s own
    /// connection type `pg` with a shared connection `pg-prod` and an
    /// unshared `pg-private`.
    fn precheck_task_config() -> WorkspaceConfig {
        use stroem_common::models::workflow::{ConnectionDef, ConnectionTypeDef, InputFieldDef};

        let mut t = WorkspaceConfig::default();
        t.connection_types.insert(
            "pg".to_string(),
            ConnectionTypeDef {
                properties: Default::default(),
            },
        );
        t.connections.insert(
            "pg-prod".to_string(),
            ConnectionDef {
                connection_type: Some("pg".into()),
                shared: true,
                values: Default::default(),
            },
        );
        t.connections.insert(
            "pg-private".to_string(),
            ConnectionDef {
                connection_type: Some("pg".into()),
                shared: false,
                values: Default::default(),
            },
        );
        let mut input = HashMap::new();
        input.insert(
            "db".to_string(),
            InputFieldDef {
                field_type: "pg".to_string(),
                ..serde_yaml::from_str("type: string").unwrap()
            },
        );
        input.insert(
            "name".to_string(),
            InputFieldDef {
                field_type: "string".to_string(),
                ..serde_yaml::from_str("type: string").unwrap()
            },
        );
        t.tasks.insert(
            "deploy".to_string(),
            TaskDef {
                name: None,
                description: None,
                mode: "distributed".to_string(),
                folder: None,
                input,
                flow: HashMap::new(),
                timeout: None,
                retry: None,
                on_success: vec![],
                on_error: vec![],
                on_suspended: vec![],
                on_cancel: vec![],
            },
        );
        t
    }

    /// Caller `A`: its own connection `pg-local`, typed against `T`'s `pg`
    /// connection type via the qualified `T.pg` reference.
    fn precheck_caller_config() -> WorkspaceConfig {
        use stroem_common::models::workflow::ConnectionDef;

        let mut a = WorkspaceConfig::default();
        a.connections.insert(
            "pg-local".to_string(),
            ConnectionDef {
                connection_type: Some("T.pg".into()),
                shared: false,
                values: Default::default(),
            },
        );
        a
    }

    fn precheck_task_manager() -> (WorkspaceManager, WorkspaceConfig, WorkspaceConfig) {
        let a_cfg = precheck_caller_config();
        let t_cfg = precheck_task_config();
        let mgr = WorkspaceManager::from_configs(vec![
            ("A".into(), a_cfg.clone(), None),
            ("T".into(), t_cfg.clone(), None),
        ]);
        (mgr, a_cfg, t_cfg)
    }

    fn deploy_step(input_yaml: &str) -> FlowStep {
        serde_yaml::from_str(&format!("action: a\ninput:\n{input_yaml}")).unwrap()
    }

    #[tokio::test]
    async fn precheck_task_step_literals_skips_when_guarded_step() {
        let (mgr, a_cfg, t_cfg) = precheck_task_manager();
        let resolved = ResolvedTask {
            workspace: "T".to_string(),
            task_name: "deploy".to_string(),
            task: t_cfg.tasks.get("deploy").unwrap().clone(),
            config: OwnerConfig::Foreign(Arc::new(t_cfg.clone())),
        };
        // A literal object would normally trip the cross-workspace boundary
        // rule below — the `when` guard must short-circuit before that.
        let mut step = deploy_step("  db: {}");
        step.when = Some("input.flag".to_string());

        precheck_task_step_literals(
            "s",
            &step,
            &resolved,
            &mgr,
            RoleConfig {
                workspace: "A",
                config: &a_cfg,
            },
            &a_cfg,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn precheck_task_step_literals_caller_local_connection_ok() {
        let (mgr, a_cfg, t_cfg) = precheck_task_manager();
        let resolved = ResolvedTask {
            workspace: "T".to_string(),
            task_name: "deploy".to_string(),
            task: t_cfg.tasks.get("deploy").unwrap().clone(),
            config: OwnerConfig::Foreign(Arc::new(t_cfg.clone())),
        };
        let step = deploy_step("  db: \"pg-local\"");

        precheck_task_step_literals(
            "s",
            &step,
            &resolved,
            &mgr,
            RoleConfig {
                workspace: "A",
                config: &a_cfg,
            },
            &a_cfg,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn precheck_task_step_literals_shared_fallback_ok_unshared_rejected() {
        let (mgr, a_cfg, t_cfg) = precheck_task_manager();
        let resolved = ResolvedTask {
            workspace: "T".to_string(),
            task_name: "deploy".to_string(),
            task: t_cfg.tasks.get("deploy").unwrap().clone(),
            config: OwnerConfig::Foreign(Arc::new(t_cfg.clone())),
        };

        let shared_step = deploy_step("  db: \"pg-prod\"");
        precheck_task_step_literals(
            "s",
            &shared_step,
            &resolved,
            &mgr,
            RoleConfig {
                workspace: "A",
                config: &a_cfg,
            },
            &a_cfg,
        )
        .await
        .unwrap();

        let unshared_step = deploy_step("  db: \"pg-private\"");
        let err = precheck_task_step_literals(
            "s",
            &unshared_step,
            &resolved,
            &mgr,
            RoleConfig {
                workspace: "A",
                config: &a_cfg,
            },
            &a_cfg,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("is not shared"),
            "chain was: {err:#}"
        );
        assert!(err
            .to_string()
            .contains("failed to resolve connection inputs"));
    }

    #[tokio::test]
    async fn precheck_task_step_literals_foreign_object_and_null_rejected() {
        let (mgr, a_cfg, t_cfg) = precheck_task_manager();
        let resolved = ResolvedTask {
            workspace: "T".to_string(),
            task_name: "deploy".to_string(),
            task: t_cfg.tasks.get("deploy").unwrap().clone(),
            config: OwnerConfig::Foreign(Arc::new(t_cfg.clone())),
        };

        let object_step = deploy_step("  db: {}");
        let err = precheck_task_step_literals(
            "s",
            &object_step,
            &resolved,
            &mgr,
            RoleConfig {
                workspace: "A",
                config: &a_cfg,
            },
            &a_cfg,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("a connection passed across workspaces must be a connection name"),
            "chain was: {err:#}"
        );
        assert!(err
            .to_string()
            .contains("failed to resolve connection inputs"));

        let null_step = deploy_step("  db: null");
        let err = precheck_task_step_literals(
            "s",
            &null_step,
            &resolved,
            &mgr,
            RoleConfig {
                workspace: "A",
                config: &a_cfg,
            },
            &a_cfg,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("a connection passed across workspaces must be a connection name"),
            "chain was: {err:#}"
        );
        assert!(err
            .to_string()
            .contains("failed to resolve connection inputs"));
    }

    #[tokio::test]
    async fn precheck_task_step_literals_same_workspace_object_passthrough_ok() {
        let (mgr, _a_cfg, t_cfg) = precheck_task_manager();
        // base == T == A: the caller IS the task's own workspace, so the
        // cross-workspace boundary rule never applies and an already-object
        // literal passes through unchanged (same as the local-only path).
        let resolved = ResolvedTask {
            workspace: "T".to_string(),
            task_name: "deploy".to_string(),
            task: t_cfg.tasks.get("deploy").unwrap().clone(),
            config: OwnerConfig::Base,
        };
        let step = deploy_step("  db: {}");

        precheck_task_step_literals(
            "s",
            &step,
            &resolved,
            &mgr,
            RoleConfig {
                workspace: "T",
                config: &t_cfg,
            },
            &t_cfg,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn precheck_task_step_literals_block_template_skipped_and_error_value_free() {
        let (mgr, a_cfg, t_cfg) = precheck_task_manager();
        let resolved = ResolvedTask {
            workspace: "T".to_string(),
            task_name: "deploy".to_string(),
            task: t_cfg.tasks.get("deploy").unwrap().clone(),
            config: OwnerConfig::Foreign(Arc::new(t_cfg.clone())),
        };
        let caller = || RoleConfig {
            workspace: "A",
            config: &a_cfg,
        };

        let step = deploy_step("  db: \"{% if true %}CONNCANARY{% endif %}\"");
        precheck_task_step_literals("s", &step, &resolved, &mgr, caller(), &a_cfg)
            .await
            .unwrap();

        let step = deploy_step("  db: \"{# c #}CONNCANARY\"");
        precheck_task_step_literals("s", &step, &resolved, &mgr, caller(), &a_cfg)
            .await
            .unwrap();

        let step = deploy_step("  db: \"CONNCANARY\"");
        let err = precheck_task_step_literals("s", &step, &resolved, &mgr, caller(), &a_cfg)
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("CONNCANARY"), "{text}");
        assert!(text.contains("Input field '"), "{text}");
    }

    #[tokio::test]
    async fn precheck_task_step_literals_templated_value_not_checked() {
        let (mgr, a_cfg, t_cfg) = precheck_task_manager();
        let resolved = ResolvedTask {
            workspace: "T".to_string(),
            task_name: "deploy".to_string(),
            task: t_cfg.tasks.get("deploy").unwrap().clone(),
            config: OwnerConfig::Foreign(Arc::new(t_cfg.clone())),
        };
        let step = deploy_step("  db: \"{{ prev.output.db }}\"");

        precheck_task_step_literals(
            "s",
            &step,
            &resolved,
            &mgr,
            RoleConfig {
                workspace: "A",
                config: &a_cfg,
            },
            &a_cfg,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn precheck_task_step_literals_primitive_field_skipped() {
        let (mgr, a_cfg, t_cfg) = precheck_task_manager();
        let resolved = ResolvedTask {
            workspace: "T".to_string(),
            task_name: "deploy".to_string(),
            task: t_cfg.tasks.get("deploy").unwrap().clone(),
            config: OwnerConfig::Foreign(Arc::new(t_cfg.clone())),
        };
        // "name" is primitive-typed; an object literal there is never even
        // considered, regardless of the cross-workspace boundary rule.
        let step = deploy_step("  name: {}");

        precheck_task_step_literals(
            "s",
            &step,
            &resolved,
            &mgr,
            RoleConfig {
                workspace: "A",
                config: &a_cfg,
            },
            &a_cfg,
        )
        .await
        .unwrap();
    }

    /// Spec § 7.4: the caller and the task owner are ONE workspace at two
    /// commits. A caller literal resolves in the caller's commit first, then
    /// falls back UNGATED to the task owner's commit. The name-keyed set
    /// answered both roles with the task owner's commit.
    #[tokio::test]
    async fn precheck_task_step_literals_same_workspace_two_commits_reads_both() {
        use stroem_common::models::workflow::{ConnectionDef, ConnectionTypeDef};

        let (mgr, _a_cfg, t_cfg) = precheck_task_manager();
        // T at the job's own commit: only `pg-x`.
        let mut t_at_x = WorkspaceConfig::default();
        t_at_x.connection_types.insert(
            "pg".to_string(),
            ConnectionTypeDef {
                properties: Default::default(),
            },
        );
        t_at_x.connections.insert(
            "pg-x".to_string(),
            ConnectionDef {
                connection_type: Some("pg".into()),
                shared: false,
                values: Default::default(),
            },
        );
        // The task is read at another commit of T (`t_cfg`: `pg-prod`,
        // unshared `pg-private`).
        let resolved = ResolvedTask {
            workspace: "T".to_string(),
            task_name: "deploy".to_string(),
            task: t_cfg.tasks.get("deploy").unwrap().clone(),
            config: OwnerConfig::Foreign(Arc::new(t_cfg.clone())),
        };
        let caller = RoleConfig {
            workspace: "T",
            config: &t_at_x,
        };

        for ok in ["pg-x", "pg-private"] {
            precheck_task_step_literals(
                "s",
                &deploy_step(&format!("  db: \"{ok}\"")),
                &resolved,
                &mgr,
                caller,
                &t_at_x,
            )
            .await
            .unwrap_or_else(|e| panic!("{ok}: {e:#}"));
        }
        let err = precheck_task_step_literals(
            "s",
            &deploy_step("  db: \"nope\""),
            &resolved,
            &mgr,
            caller,
            &t_at_x,
        )
        .await
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("no connection with that name exists"),
            "{text}"
        );
        assert!(!text.contains("nope"), "{text}");
    }

    /// Spec 2026-10-15 § 5.2: the memo persists as rows and is rebuilt from
    /// them unchanged; the first writer of a key keeps it.
    #[test]
    fn ref_memo_entries_round_trip_through_from_rows() {
        let pin = |c: &str| PinRef {
            git_ref: "release/2.3".into(),
            commit: c.into(),
        };
        let memo = RefMemo::new();
        memo.insert("etl", "release/2.3", pin("c1"));
        memo.insert("etl", "release/2.3", pin("c2"));
        memo.insert(
            "billing",
            "v4.1.0",
            PinRef {
                git_ref: "v4.1.0".into(),
                commit: "c3".into(),
            },
        );
        let mut rows = memo.entries();
        rows.sort_by(|a, b| a.workspace.cmp(&b.workspace));
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[1].workspace.as_str(), rows[1].git_ref.as_str()),
            ("etl", "release/2.3")
        );
        assert_eq!(rows[1].commit, "c1");

        let back = RefMemo::from_rows(&rows);
        assert_eq!(back.get("etl", "release/2.3"), Some(pin("c1")));
        assert_eq!(
            back.get("billing", "v4.1.0").map(|p| p.commit),
            Some("c3".to_string())
        );
        assert_eq!(back.get("etl", "refs/heads/release/2.3"), None);
        assert!(RefMemo::new().entries().is_empty());
    }

    /// Spec 2026-10-15 § 5.1: a deferred row takes its owner from the action
    /// name, its retry columns from the flow step's own `retry:` only, and
    /// leaves every action-derived column empty.
    #[tokio::test]
    async fn deferred_row_columns_and_owner() {
        let mgr = WorkspaceManager::from_configs(vec![
            ("A".into(), WorkspaceConfig::default(), None),
            ("B".into(), WorkspaceConfig::default(), None),
        ]);
        let a_cfg = WorkspaceConfig::default();
        let libs: HashSet<String> = ["lib".to_string()].into();
        let configured: HashSet<String> = ["A".to_string(), "B".to_string()].into();
        let git = configured.clone();
        let world = RefWorld {
            library_names: &libs,
            configured: &configured,
            git: &git,
        };
        let memo = RefMemo::new();
        let ws_set = WorkspaceSet::load(&mgr, "A", Some(&a_cfg)).await;
        let ctx = StepRowCtx {
            workspaces: &mgr,
            job_id: Uuid::new_v4(),
            workspace_name: "A",
            workspace_config: &a_cfg,
            task_name: "t",
            job_pin: None,
            world: &world,
            memo: &memo,
            ws_set: &ws_set,
            defaults: JobDefaults {
                step_timeout_secs: Some(600),
                job_timeout_secs: None,
                ..JobDefaults::default()
            },
        };
        let step = |yaml: &str| -> FlowStep { serde_yaml::from_str(yaml).unwrap() };

        let row = deferred_row(
            &ctx,
            "s",
            &step(
                "action: B.deploy\nref: \"{{ input.b }}\"\ntimeout: 30s\n\
                 retry: { max_attempts: 3, delay: 2s, backoff: exponential, jitter: true }\n\
                 input: { x: 1 }",
            ),
            StepStatus::Ready,
        )
        .unwrap();
        assert_eq!(row.action_type, DEFERRED_ACTION_TYPE);
        assert_eq!(row.required_ability, DEFERRED_ACTION_TYPE);
        assert_eq!(row.runner, "none");
        assert!(row.required_tags.is_empty());
        assert_eq!(row.action_workspace.as_deref(), Some("B"));
        assert_eq!(row.action_name, "deploy");
        assert_eq!(row.ref_template.as_deref(), Some("{{ input.b }}"));
        assert_eq!(row.status, "ready");
        assert_eq!(row.input, Some(json!({"x": 1})));
        assert_eq!(row.timeout_secs, Some(30));
        assert_eq!(row.max_retries, Some(2));
        assert_eq!(row.retry_backoff_secs, Some(2));
        assert_eq!(row.retry_strategy.as_deref(), Some("exponential"));
        assert!(row.retry_jitter);
        assert!(row.action_spec.is_none() && row.action_image.is_none());
        assert!(row.action_revision.is_none() && row.action_ref.is_none());
        assert!(row.task_workspace.is_none() && row.task_ref.is_none());
        assert!(row.task_revision.is_none());

        // Undotted → the job's own workspace; no step `retry:` → no retry
        // columns yet (the action's are filled at resolution); the server
        // default timeout applies.
        let row = deferred_row(
            &ctx,
            "s",
            &step("action: hello\nref: \"{{ input.b }}\""),
            StepStatus::Pending,
        )
        .unwrap();
        assert_eq!(row.action_workspace.as_deref(), Some("A"));
        assert_eq!(row.action_name, "hello");
        assert_eq!(row.timeout_secs, Some(600));
        assert!(row.max_retries.is_none() && row.retry_strategy.is_none());
        assert!(!row.retry_jitter);

        assert!(row.input_template.is_none(), "switch off: no template");

        // Task step retry spec § 4.3: with the switch on, every deferred row
        // keeps its input template (its action type is known only at the
        // resolve, and only task dispatch reads the column).
        let on = StepRowCtx {
            defaults: JobDefaults {
                task_step_retry: true,
                ..ctx.defaults
            },
            ..ctx
        };
        let row = deferred_row(
            &on,
            "s",
            &step("action: B.deploy\nref: \"{{ input.b }}\"\ninput: { x: '{{ input.c }}' }"),
            StepStatus::Ready,
        )
        .unwrap();
        assert_eq!(row.input_template, Some(json!({"x": "{{ input.c }}"})));

        // § 4.2 rule 4: a library item or an unknown workspace is refused now.
        for (action, want) in [
            ("lib.x", RefResolveError::LibraryItem("lib.x".into())),
            ("nope.x", RefResolveError::UnknownWorkspace("nope".into())),
        ] {
            let err = deferred_row(
                &ctx,
                "s",
                &step(&format!("action: {action}\nref: \"{{{{ input.b }}}}\"")),
                StepStatus::Ready,
            )
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<RefResolveError>(),
                Some(&want),
                "{err:#}"
            );
        }
    }
}
