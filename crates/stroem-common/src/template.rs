use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::budget::{is_deadline_exceeded, run_with_deadline, LoadBudget};
use crate::file_field::{FileInputError, FileInputErrorKind, JobFiles, FILE_TYPE};
use crate::models::workflow::{ConnectionDef, InputFieldDef, WorkspaceConfig};
use crate::template_error::{TemplateError, ValsFailure, ValsFailureKind};

/// Name the `vals` filter is registered under.
pub(crate) const VALS_FILTER: &str = "vals";

/// The render progress hook ([`set_render_progress_hook`]); unset = no-op.
static RENDER_PROGRESS: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Install `hook`, called once after each render (`render_template_with`,
/// `render_ref_template`) and once after each `vals` process call inside a
/// render, success or failure: a render with one `vals` call reports 2. The
/// server's retry loop counts each call as progress (task step retry spec
/// § 4.6).
/// The first call wins; returns whether this call installed the hook.
pub fn set_render_progress_hook(hook: fn()) -> bool {
    RENDER_PROGRESS.set(hook).is_ok()
}

fn render_progress() {
    if let Some(hook) = RENDER_PROGRESS.get() {
        hook();
    }
}

/// Tera filter that resolves `ref+` secret references via the vals CLI.
///
/// Usage in templates: `{{ secret.KEY | vals }}`
/// - Non-string values and strings not starting with `ref+` pass through.
/// - `ref+` strings are resolved via `vals eval`, killed if `budget` expires.
///
/// A failure is recorded in `slot` (kind + stderr) and reported to Tera with
/// a fixed message: neither the reference nor the stderr enters Tera's text.
pub(crate) fn vals_filter_with(
    value: &tera::Value,
    budget: LoadBudget,
    slot: &Mutex<Option<ValsFailure>>,
) -> tera::TeraResult<tera::Value> {
    vals_filter_cmd(value, budget, slot, || {
        let mut cmd = std::process::Command::new("vals");
        cmd.args(["eval", "-f", "-", "-o", "json"]);
        cmd
    })
}

/// [`vals_filter_with`] with the `vals eval` command built by `command`
/// (tests pass a stub that prints a resolved value).
fn vals_filter_cmd(
    value: &tera::Value,
    budget: LoadBudget,
    slot: &Mutex<Option<ValsFailure>>,
    command: impl FnOnce() -> std::process::Command,
) -> tera::TeraResult<tera::Value> {
    let fail = |kind: ValsFailureKind, stderr: String| {
        *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(ValsFailure { kind, stderr });
        tera::Error::message("vals failed")
    };
    let s = match value.as_str() {
        Some(s) => s,
        None => return Ok(value.clone()),
    };
    if !s.starts_with("ref+") {
        return Ok(value.clone());
    }

    let input_str = serde_json::to_string(&serde_json::json!({ "_v": s }))
        .map_err(|_| fail(ValsFailureKind::BadOutput, String::new()))?;
    let output = run_with_deadline(command(), Some(input_str.as_bytes()), &budget);
    render_progress();
    let output = output.map_err(|e| {
        if is_deadline_exceeded(&e) {
            fail(ValsFailureKind::TimedOut, String::new())
        } else {
            fail(ValsFailureKind::SpawnFailed, format!("{e:#}"))
        }
    })?;
    if !output.status.success() {
        return Err(fail(
            ValsFailureKind::Exited(output.status.code()),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    let resolved: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| fail(ValsFailureKind::BadOutput, String::new()))?;
    match resolved.get("_v").and_then(|v| v.as_str()) {
        Some(resolved_str) => Ok(tera::Value::from(resolved_str)),
        None => Err(fail(ValsFailureKind::BadOutput, String::new())),
    }
}

/// True when `err` is, or wraps, a failure of the `vals` filter (typed: the
/// filter records it in a side channel, spec § 3.7).
pub fn is_vals_failure(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<TemplateError>()
            .is_some_and(TemplateError::is_vals_failure)
    })
}

/// Renders a single Tera template string against a JSON context
pub fn render_template(template: &str, context: &serde_json::Value) -> Result<String> {
    render_template_with(template, context, &LoadBudget::unbounded())
}

/// [`render_template`] whose `vals` filter honours `budget`.
pub fn render_template_with(
    template: &str,
    context: &serde_json::Value,
    budget: &LoadBudget,
) -> Result<String> {
    let slot = Arc::new(Mutex::new(None));
    let tera = crate::tera_engine::render_engine(*budget, slot.clone());
    let ctx = tera::Context::from_serialize(context)
        .map_err(|e| anyhow::Error::new(TemplateError::context_conversion(&e)))
        .context("Failed to convert JSON to Tera context")?;
    let rendered = tera.render_str(template, &ctx, false);
    // One unit of progress per render, success or failure (a render on a
    // large context can take long without any `vals` call).
    render_progress();
    rendered.map_err(|e| {
        let vals = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
        let outer = if matches!(e.kind(), tera::ErrorKind::SyntaxError(_)) {
            "Failed to parse template"
        } else {
            "Failed to render template"
        };
        anyhow::Error::new(TemplateError::from_tera(&e, Some(template), vals)).context(outer)
    })
}

/// Compile `src` exactly as rendering would (`render_str`'s one-off
/// restrictions included) without running anything that has a side effect.
/// A runtime error (undefined variable, filter failure on the empty context)
/// means the template compiled.
pub fn check_template_syntax(src: &str) -> std::result::Result<(), TemplateError> {
    let tera = crate::tera_engine::check_engine();
    match tera.render_str(src, &tera::Context::new(), false) {
        Ok(_) => Ok(()),
        Err(e) if matches!(e.kind(), tera::ErrorKind::RenderingError(_)) => Ok(()),
        Err(e) => Err(TemplateError::from_tera(&e, Some(src), None)),
    }
}

/// [`check_template_syntax`] for a `ref:` template: compiled on the ref engine,
/// which has no `vals` (spec 2026-10-15 § 4.2 rule 2), so `| vals` is a compile
/// error here. A runtime error on the empty context means it compiled.
pub fn check_ref_template_syntax(src: &str) -> std::result::Result<(), TemplateError> {
    let tera = crate::tera_engine::ref_engine();
    match tera.render_str(src, &tera::Context::new(), false) {
        Ok(_) => Ok(()),
        Err(e) if matches!(e.kind(), tera::ErrorKind::RenderingError(_)) => Ok(()),
        Err(e) => Err(TemplateError::from_tera(&e, Some(src), None)),
    }
}

/// Render a `ref:` template against `context` on the ref engine (no `vals`).
/// Errors are value-free [`TemplateError`]s, like every render.
pub fn render_ref_template(template: &str, context: &serde_json::Value) -> Result<String> {
    let tera = crate::tera_engine::ref_engine();
    let ctx = tera::Context::from_serialize(context)
        .map_err(|e| anyhow::Error::new(TemplateError::context_conversion(&e)))
        .context("Failed to convert JSON to Tera context")?;
    let rendered = tera.render_str(template, &ctx, false);
    render_progress();
    rendered.map_err(|e| {
        let outer = if matches!(e.kind(), tera::ErrorKind::SyntaxError(_)) {
            "Failed to parse template"
        } else {
            "Failed to render template"
        };
        anyhow::Error::new(TemplateError::from_tera(&e, Some(template), None)).context(outer)
    })
}

/// Split a possibly-qualified reference `workspace.item` on the FIRST `.`.
/// Returns `(Some(workspace), item)` for a qualified name, or `(None, name)`
/// for a local name or a degenerate form (empty workspace/item).
pub fn parse_qualified_ref(name: &str) -> (Option<&str>, &str) {
    match name.split_once('.') {
        Some((ws, item)) if !ws.is_empty() && !item.is_empty() => (Some(ws), item),
        _ => (None, name),
    }
}

/// Outcome of asking a [`WorkspaceLookup`] for a workspace by name.
pub enum Lookup<'a> {
    Found(&'a WorkspaceConfig),
    /// No workspace of that name is configured — an author error.
    Unknown,
    /// Configured, but not loaded / unhealthy right now — a server condition.
    Unavailable,
}

/// Access to workspace configs by name. The server implements this over its
/// in-memory `WorkspaceManager` snapshot; the CLI over the single local config.
///
/// `Send + Sync` supertraits: server-side callers hold a `&dyn WorkspaceLookup`
/// (e.g. `RenderContext::lookup`) across `.await` points in async handlers —
/// without these bounds the trait object itself isn't `Send`/`Sync` even when
/// every concrete implementor is, and the handler's future fails to be `Send`.
pub trait WorkspaceLookup: Send + Sync {
    /// The workspace the caller's YAML lives in.
    fn local_name(&self) -> &str;
    fn get(&self, name: &str) -> Lookup<'_>;
    /// `true` when no server is present, so a qualified reference can never be
    /// satisfied. Changes the error wording only.
    fn offline(&self) -> bool {
        false
    }
}

/// A [`WorkspaceLookup`] over exactly one config (CLI, unit tests).
pub struct SingleWorkspace<'a> {
    pub name: &'a str,
    pub config: &'a WorkspaceConfig,
}

impl WorkspaceLookup for SingleWorkspace<'_> {
    fn local_name(&self) -> &str {
        self.name
    }
    fn get(&self, name: &str) -> Lookup<'_> {
        if name == self.name {
            Lookup::Found(self.config)
        } else {
            Lookup::Unknown
        }
    }
    fn offline(&self) -> bool {
        true
    }
}

/// A connection-type reference normalised to the workspace that defines it.
/// Two references match only if both fields are equal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalType {
    pub workspace: String,
    pub name: String,
}

impl std::fmt::Display for CanonicalType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.workspace, self.name)
    }
}

fn found_config<'a>(
    lookup: &'a dyn WorkspaceLookup,
    ws: &str,
    what: &str,
) -> Result<&'a WorkspaceConfig> {
    match lookup.get(ws) {
        Lookup::Found(c) => Ok(c),
        Lookup::Unknown => bail!("{}: unknown workspace '{}'", what, ws),
        Lookup::Unavailable => bail!("{}: workspace '{}' is not available", what, ws),
    }
}

/// Canonicalise a connection-type reference written in `defining_ws`.
///
/// Precedence: a literal key in `defining_ws` (covers library-flattened
/// `lib.type`), then `ws.type` split on the first dot against a known
/// workspace, then — if the prefix is not a configured workspace — an opaque
/// local name (keeps pre-existing `type: foo.bar` string-compare configs
/// working). A bare name is always `(defining_ws, name)`.
pub fn canonical_type_ref(
    type_ref: &str,
    defining_ws: &str,
    lookup: &dyn WorkspaceLookup,
) -> Result<CanonicalType> {
    let local = |name: &str| CanonicalType {
        workspace: defining_ws.to_string(),
        name: name.to_string(),
    };
    let defining_cfg = found_config(
        lookup,
        defining_ws,
        &format!("connection type '{}'", type_ref),
    )?;
    if defining_cfg.connection_types.contains_key(type_ref) {
        return Ok(local(type_ref));
    }
    match parse_qualified_ref(type_ref) {
        (Some(ws), item) => match lookup.get(ws) {
            Lookup::Found(cfg) => {
                if cfg.connection_types.contains_key(item) {
                    Ok(CanonicalType {
                        workspace: ws.to_string(),
                        name: item.to_string(),
                    })
                } else {
                    bail!(
                        "connection type '{}': workspace '{}' has no connection type '{}'",
                        type_ref,
                        ws,
                        item
                    )
                }
            }
            Lookup::Unknown => Ok(local(type_ref)),
            Lookup::Unavailable => bail!(
                "connection type '{}': workspace '{}' is not available",
                type_ref,
                ws
            ),
        },
        (None, _) => Ok(local(type_ref)),
    }
}

/// Where a connection-typed input is resolved.
pub struct ResolveScope<'a> {
    pub lookup: &'a dyn WorkspaceLookup,
    /// Workspace whose YAML declares the input schema (types canonicalise here).
    pub schema_ws: &'a str,
    /// Workspace in which a bare connection name is looked up first.
    pub value_ws: &'a str,
    /// Second workspace tried for a bare name on a miss — only `shared`
    /// connections qualify. Used for caller-supplied values on a
    /// cross-workspace action step.
    pub fallback_ws: Option<&'a str>,
}

/// A connection located by [`resolve_connection_ref`].
pub struct ResolvedConnection<'a> {
    pub workspace: String,
    pub def: &'a ConnectionDef,
}

/// Why a connection reference did not resolve. Value-free: never holds the
/// reference, which may have been rendered from a secret (spec § 3.3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionRefError {
    NotFound,
    UnknownWorkspace,
    WorkspaceUnavailable,
    NotShared,
    OfflineCrossWorkspace,
}

impl std::fmt::Display for ConnectionRefError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotFound => "no connection with that name exists",
            Self::UnknownWorkspace => "the connection names an unknown workspace",
            Self::WorkspaceUnavailable => "the workspace that owns the connection is not available",
            Self::NotShared => "the connection exists but is not shared (set `shared: true` on it)",
            Self::OfflineCrossWorkspace => {
                "cross-workspace connection references require a server (run this task through `stroem-api trigger`)"
            }
        })
    }
}

impl std::error::Error for ConnectionRefError {}

/// True when a string contains any Tera template marker (`{{`, `{%`, `{#`).
pub fn looks_templated(s: &str) -> bool {
    s.contains("{{") || s.contains("{%") || s.contains("{#")
}

/// Locate a connection by bare or qualified name, enforcing the `shared` gate
/// for any reference that crosses a workspace boundary. Errors never carry the
/// reference (it may be a rendered secret).
pub fn resolve_connection_ref<'a>(
    conn_ref: &str,
    scope: &ResolveScope<'a>,
) -> std::result::Result<ResolvedConnection<'a>, ConnectionRefError> {
    let lookup = scope.lookup;
    let value_cfg = match lookup.get(scope.value_ws) {
        Lookup::Found(c) => c,
        Lookup::Unknown => return Err(ConnectionRefError::UnknownWorkspace),
        Lookup::Unavailable => return Err(ConnectionRefError::WorkspaceUnavailable),
    };

    // 1. Literal local key (bare name, or a connection literally named "a.b").
    if let Some(def) = value_cfg.connections.get(conn_ref) {
        return Ok(ResolvedConnection {
            workspace: scope.value_ws.to_string(),
            def,
        });
    }

    // 2. Qualified `ws.name`.
    if let (Some(ws), item) = parse_qualified_ref(conn_ref) {
        return match lookup.get(ws) {
            Lookup::Found(cfg) => match cfg.connections.get(item) {
                Some(def) if ws == scope.value_ws || def.shared => Ok(ResolvedConnection {
                    workspace: ws.to_string(),
                    def,
                }),
                Some(_) => Err(ConnectionRefError::NotShared),
                None => Err(ConnectionRefError::NotFound),
            },
            Lookup::Unknown if lookup.offline() => Err(ConnectionRefError::OfflineCrossWorkspace),
            Lookup::Unknown => Err(ConnectionRefError::UnknownWorkspace),
            Lookup::Unavailable => Err(ConnectionRefError::WorkspaceUnavailable),
        };
    }

    // 3. Bare name missed locally: try the fallback workspace, gated by `shared`.
    if let Some(fb) = scope.fallback_ws.filter(|fb| *fb != scope.value_ws) {
        if let Lookup::Found(cfg) = lookup.get(fb) {
            match cfg.connections.get(conn_ref) {
                Some(def) if def.shared => {
                    return Ok(ResolvedConnection {
                        workspace: fb.to_string(),
                        def,
                    })
                }
                Some(_) => return Err(ConnectionRefError::NotShared),
                None => {}
            }
        }
    }

    Err(ConnectionRefError::NotFound)
}

/// Evaluate a `when` condition template against a JSON context.
///
/// The rendered text is false when it is empty or, case-insensitively,
/// `false`, `null`, `none`, `[]`, `{}`, or a number equal to zero (`0`,
/// `0.0`, `-0.0`) — Strøm's convention over Tera 2's rendered output
/// (spec 2026-10-06 § 3.6 C4). Render errors propagate as `Err`.
pub fn evaluate_condition(template: &str, context: &serde_json::Value) -> Result<bool> {
    let rendered = render_template(template, context)?;
    let trimmed = rendered.trim();
    let lower = trimmed.to_lowercase();
    if matches!(lower.as_str(), "" | "false" | "null" | "none" | "[]" | "{}") {
        return Ok(false);
    }
    if trimmed.parse::<f64>().is_ok_and(|n| n == 0.0) {
        return Ok(false);
    }
    Ok(true)
}

/// Recursively renders all string values in a JSON value as Tera templates.
/// Objects and arrays are traversed; non-string leaves pass through unchanged.
/// An error locates the failing string by array indices only, never by an
/// object key or the template text (see [`render_location`]).
pub fn render_json_strings(
    value: &serde_json::Value,
    context: &serde_json::Value,
) -> Result<serde_json::Value> {
    render_strings_at(value, context, false, &mut Vec::new())
}

/// The error context naming where a nested render failed. Value-free by
/// construction: the walk records an object key only as `None` — a key is
/// author text (an action manifest's keys are arbitrary), so its text is
/// never captured. A path of array indices alone is named exactly
/// (`[1]`, e.g. the second `args` element); any other location, including
/// the top level, gets one fixed sentence. The caller's own context names
/// the root (`manifest`, `args`, the input field).
fn render_location(path: &[Option<usize>]) -> String {
    if !path.is_empty() && path.iter().all(Option::is_some) {
        let indices: String = path.iter().flatten().map(|i| format!("[{i}]")).collect();
        format!("Failed to render the template at `{indices}`")
    } else {
        "Failed to render a template in this value".to_string()
    }
}

/// Shared walk of [`render_json_strings`] (`only_templated == false`) and
/// [`render_value_deep`] (only strings containing `{{`). `path` holds one
/// entry per level: `Some(index)` in an array, `None` under an object key.
fn render_strings_at(
    value: &serde_json::Value,
    context: &serde_json::Value,
    only_templated: bool,
    path: &mut Vec<Option<usize>>,
) -> Result<serde_json::Value> {
    match value {
        serde_json::Value::String(s) => {
            if only_templated && !s.contains("{{") {
                return Ok(value.clone());
            }
            let rendered = render_template(s, context).with_context(|| render_location(path))?;
            Ok(serde_json::Value::String(rendered))
        }
        serde_json::Value::Object(map) => {
            let mut result = serde_json::Map::new();
            for (k, v) in map {
                path.push(None);
                let rendered = render_strings_at(v, context, only_templated, path)?;
                path.pop();
                result.insert(k.clone(), rendered);
            }
            Ok(serde_json::Value::Object(result))
        }
        serde_json::Value::Array(arr) => {
            let mut result = Vec::with_capacity(arr.len());
            for (i, v) in arr.iter().enumerate() {
                path.push(Some(i));
                result.push(render_strings_at(v, context, only_templated, path)?);
                path.pop();
            }
            Ok(serde_json::Value::Array(result))
        }
        other => Ok(other.clone()),
    }
}

/// Renders all values in a String→String env map, returns a new HashMap.
/// Each value is treated as a Tera template.
pub fn render_env_map(
    env_map: &HashMap<String, String>,
    context: &serde_json::Value,
) -> Result<HashMap<String, String>> {
    let mut result = HashMap::new();

    for (key, value) in env_map {
        let rendered = render_template(value, context)
            .with_context(|| format!("Failed to render env template for key '{}'", key))?;
        result.insert(key.clone(), rendered);
    }

    Ok(result)
}

/// Renders an optional string template. Returns None if input is None.
pub fn render_string_opt(
    template: &Option<String>,
    context: &serde_json::Value,
) -> Result<Option<String>> {
    match template {
        Some(s) => {
            let rendered =
                render_template(s, context).context("Failed to render string template")?;
            Ok(Some(rendered))
        }
        None => Ok(None),
    }
}

/// Renders all string values in an input map, returns a new JSON object.
/// Non-string values pass through unchanged.
///
/// For simple variable references like `{{ input.db }}` where the context value is
/// a non-string (object, array, number, boolean), the raw value is extracted directly
/// from the context. This preserves structured data (e.g. connection objects) flowing
/// through step input templates, so downstream action spec templates can access nested
/// fields like `{{ input.db.host }}`.
pub fn render_input_map(
    input_map: &HashMap<String, serde_json::Value>,
    context: &serde_json::Value,
) -> Result<serde_json::Value> {
    let mut result = serde_json::Map::new();

    for (key, value) in input_map {
        let rendered_value = match value {
            serde_json::Value::String(s) => {
                // For simple variable references ({{ path.to.value }}), extract the
                // raw value from context to preserve structured data (objects, arrays).
                // This is essential for connection objects flowing through step templates.
                // Only objects and arrays are extracted directly — primitives (strings,
                // numbers, booleans) continue through Tera to produce string output,
                // preserving backward compatibility.
                if let Some(path) = extract_simple_variable_path(s) {
                    if let Some(raw_value) = resolve_context_path(context, path) {
                        if raw_value.is_object() || raw_value.is_array() {
                            raw_value
                        } else {
                            // Primitive value — render through Tera for string output
                            let rendered = render_template(s, context).with_context(|| {
                                format!("Failed to render template for key '{}'", key)
                            })?;
                            serde_json::Value::String(rendered)
                        }
                    } else {
                        // Path not found — fall through to Tera for proper error message
                        let rendered = render_template(s, context).with_context(|| {
                            format!("Failed to render template for key '{}'", key)
                        })?;
                        serde_json::Value::String(rendered)
                    }
                } else {
                    let rendered = render_template(s, context)
                        .with_context(|| format!("Failed to render template for key '{}'", key))?;
                    serde_json::Value::String(rendered)
                }
            }
            // Pass through non-string values unchanged
            other => other.clone(),
        };
        result.insert(key.clone(), rendered_value);
    }

    Ok(serde_json::Value::Object(result))
}

/// The schema-free ref input of a `type: task` step (spec 2026-10-15 § 5.6
/// step 1): the top level exactly as [`render_input_map`] renders it (a simple
/// variable reference keeps a structured value; a top-level object or array is
/// copied), and inside every copied object or array each string leaf rendered
/// as a string, array length and order kept ([`render_json_strings`]). ANY
/// render error is returned: no ref is ever built from text that did not
/// render (a filter could strip the delimiters of a failed leaf, and a dropped
/// leaf would let `default` pick a fallback). Errors name the input field,
/// never its value.
pub fn render_ref_projection(
    input_map: &HashMap<String, serde_json::Value>,
    context: &serde_json::Value,
) -> Result<serde_json::Value> {
    let serde_json::Value::Object(top) = render_input_map(input_map, context)? else {
        unreachable!("render_input_map returns an object")
    };
    let mut out = serde_json::Map::new();
    for (key, value) in top {
        let value = match input_map.get(&key) {
            Some(serde_json::Value::Object(_)) | Some(serde_json::Value::Array(_)) => {
                render_json_strings(&value, context).with_context(|| {
                    format!("Failed to render a template inside input field '{key}'")
                })?
            }
            _ => value,
        };
        out.insert(key, value);
    }
    Ok(serde_json::Value::Object(out))
}

pub use crate::json_field::render_json_value;

/// Render a step/hook input map against `schema` (spec
/// 2026-10-06-json-input-type § 4.4): fields the schema types `json` by the
/// json rule, every other field exactly as [`render_input_map`] does.
pub fn render_input_typed(
    input_map: &HashMap<String, serde_json::Value>,
    schema: Option<&HashMap<String, InputFieldDef>>,
    context: &serde_json::Value,
) -> Result<serde_json::Value> {
    render_input_typed_with_files(input_map, schema, context, &JobFiles::empty())
}

/// [`render_input_typed`] that also renders `file` fields: the value is
/// rendered as a template, trimmed, and must name a file attached to the job
/// (its id or its path). An empty value or JSON `null` omits the field; any
/// other value is a value-free [`FileInputError`] (spec 2026-10-29 § 5.1).
pub fn render_input_typed_with_files(
    input_map: &HashMap<String, serde_json::Value>,
    schema: Option<&HashMap<String, InputFieldDef>>,
    context: &serde_json::Value,
    files: &JobFiles,
) -> Result<serde_json::Value> {
    let type_of = |k: &str| schema.and_then(|s| s.get(k)).map(|f| f.field_type.as_str());
    let mut json_fields = HashMap::new();
    let mut file_fields = HashMap::new();
    let mut rest = HashMap::new();
    for (k, v) in input_map {
        let target = match type_of(k) {
            Some(JSON_TYPE) => &mut json_fields,
            Some(FILE_TYPE) => &mut file_fields,
            _ => &mut rest,
        };
        target.insert(k.clone(), v.clone());
    }
    let mut out = render_input_map(&rest, context)?;
    let map = out
        .as_object_mut()
        .expect("render_input_map always returns an object");
    for (k, v) in &json_fields {
        map.insert(k.clone(), render_json_value(v, k, context)?);
    }
    for (k, v) in &file_fields {
        let cannot_use = || {
            anyhow::Error::new(FileInputError {
                field: k.clone(),
                kind: FileInputErrorKind::CannotUse,
            })
        };
        let text = match v {
            serde_json::Value::Null => continue,
            serde_json::Value::String(s) => render_template(s, context)?,
            _ => return Err(cannot_use()),
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let file = files.resolve_target(text).ok_or_else(cannot_use)?;
        map.insert(k.clone(), serde_json::Value::String(file.file_id.clone()));
    }
    Ok(out)
}

/// Check if a template string is a simple variable reference like `{{ input.db }}`.
/// Returns the variable path (e.g. "input.db") if it matches, None otherwise.
/// Does NOT match templates with filters, surrounding text, or multiple expressions.
fn extract_simple_variable_path(template: &str) -> Option<&str> {
    let trimmed = template.trim();
    let inner = trimmed.strip_prefix("{{")?.strip_suffix("}}")?.trim();
    // Must be a simple dot-path: alphanumeric, dots, underscores only
    if !inner.is_empty()
        && inner
            .chars()
            .all(|c| c.is_alphanumeric() || c == '.' || c == '_')
    {
        Some(inner)
    } else {
        None
    }
}

/// Resolve a dot-separated path against a JSON context value.
/// E.g. "input.db.host" resolves through context["input"]["db"]["host"].
fn resolve_context_path(context: &serde_json::Value, path: &str) -> Option<serde_json::Value> {
    let mut current = context;
    for part in path.split('.') {
        current = current.get(part)?;
    }
    Some(current.clone())
}

/// Merge task input defaults into user-provided input.
///
/// For each field in the input schema that is missing from `user_input`:
/// - If the field has a `default`, insert it (rendering string defaults through Tera with `context`)
/// - If the field is `required` and has no default, return an error
///
/// User-provided fields always take precedence. Extra user fields not in the schema pass through.
pub fn merge_defaults(
    user_input: &serde_json::Value,
    input_schema: &HashMap<String, InputFieldDef>,
    context: &serde_json::Value,
) -> Result<serde_json::Value> {
    let empty = serde_json::Map::new();
    let user_map = user_input.as_object().unwrap_or(&empty);

    let mut result = user_map.clone();

    // Fill in defaults for schema fields not provided by the user
    for (field_name, field_def) in input_schema {
        if result.contains_key(field_name) {
            continue;
        }

        if let Some(ref default_value) = field_def.default {
            let resolved = if field_def.field_type == JSON_TYPE {
                render_json_value(default_value, field_name, context).with_context(|| {
                    format!(
                        "Failed to render default template for input field '{}'",
                        field_name
                    )
                })?
            } else {
                match default_value {
                    serde_json::Value::String(s) => {
                        if s.contains("{{") {
                            let rendered = render_template(s, context).with_context(|| {
                                format!(
                                    "Failed to render default template for input field '{}'",
                                    field_name
                                )
                            })?;
                            serde_json::Value::String(rendered)
                        } else {
                            default_value.clone()
                        }
                    }
                    _ => default_value.clone(),
                }
            };
            result.insert(field_name.clone(), resolved);
        }
        // Note: required-field validation is intentionally not done here.
        // Webhooks and triggers supply different input shapes (body, headers, etc.)
        // that don't match the task's input schema.
    }

    Ok(serde_json::Value::Object(result))
}

/// The `json` input type (spec 2026-10-06-json-input-type): any JSON value; a
/// string that is exactly one `{{ expression }}` takes the expression's value.
pub const JSON_TYPE: &str = "json";

/// Primitive type names that are NOT connection type references.
pub const PRIMITIVE_TYPES: &[&str] = &[
    "string", "text", "integer", "number", "boolean", "date", "datetime", JSON_TYPE, FILE_TYPE,
];

/// Names a connection type may not take: every primitive, the `bool` alias
/// (`canonicalize_field_type`) and the agent output-schema types.
pub const RESERVED_TYPE_NAMES: &[&str] = &[
    "string", "text", "integer", "number", "boolean", "date", "datetime", JSON_TYPE, FILE_TYPE,
    "bool", "array", "object",
];

/// Resolve connection inputs: replace connection name strings with the full
/// connection object. See [`resolve_connection_inputs_scoped`]; this wrapper
/// resolves everything in `lookup.local_name()`.
pub fn resolve_connection_inputs(
    input: &serde_json::Value,
    input_schema: &HashMap<String, InputFieldDef>,
    lookup: &dyn WorkspaceLookup,
) -> Result<serde_json::Value> {
    let local = lookup.local_name();
    resolve_connection_inputs_scoped(
        input,
        input_schema,
        &ResolveScope {
            lookup,
            schema_ws: local,
            value_ws: local,
            fallback_ws: None,
        },
    )
}

/// Resolve connection inputs within an explicit [`ResolveScope`].
///
/// For each field in `input_schema` whose `field_type` is not a primitive, the
/// value must be a connection name (string) or an already-resolved object
/// (passed through). The name is located by [`resolve_connection_ref`], its
/// declared type is canonicalised in the connection's own workspace and must
/// equal the field's canonical type (untyped connections match anything —
/// existing rule). A connection whose type lives in a different workspace than
/// the connection itself gets that type's property defaults applied and its
/// values checked here, because the owner's load-time pass never saw the type.
pub fn resolve_connection_inputs_scoped(
    input: &serde_json::Value,
    input_schema: &HashMap<String, InputFieldDef>,
    scope: &ResolveScope,
) -> Result<serde_json::Value> {
    let empty = serde_json::Map::new();
    let input_map = input.as_object().unwrap_or(&empty);
    let mut result = input_map.clone();

    for (field_name, field_def) in input_schema {
        if PRIMITIVE_TYPES.contains(&field_def.field_type.as_str()) {
            continue;
        }
        let value = match result.get(field_name) {
            Some(v) => v.clone(),
            None => continue,
        };
        let conn_name = match value.as_str() {
            Some(s) => s,
            None => {
                if value.is_object() {
                    continue;
                }
                // Print only the JSON type name, never the value itself: this
                // value can be an owner action default that rendered a
                // `{{ secret.* }}` template into a real secret (e.g. a
                // connection-typed field defaulted to an array containing a
                // secret string). Printing the value here would put the
                // secret into a message that gets persisted to
                // `job_step.error_message`/`retry_history` and returned by
                // REST/MCP; the exact-string secret scrub only matches the
                // RAW secret value, so a JSON-escaped rendering of it (e.g.
                // inside a quoted array element) would slip past that scrub.
                bail!(
                    "Input field '{}' expects a connection name (string), got {}",
                    field_name,
                    json_type_name(&value)
                );
            }
        };

        let label = format!("Input field '{}'", field_name);
        let field_ct = canonical_type_ref(&field_def.field_type, scope.schema_ws, scope.lookup)
            .with_context(|| label.clone())?;
        let resolved = resolve_connection_ref(conn_name, scope)
            .map_err(|kind| anyhow::anyhow!("{label}: {kind}"))?;
        let values = match resolved.def.connection_type {
            None => resolved.def.values.clone(),
            Some(ref declared) => {
                let conn_ct = canonical_type_ref(declared, &resolved.workspace, scope.lookup)
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "{label}: the type of the connection it names could not be resolved"
                        )
                    })?;
                if conn_ct != field_ct {
                    bail!("{label} expects type '{field_ct}' but the connection it names is type '{conn_ct}'");
                }
                if conn_ct.workspace != resolved.workspace {
                    let type_cfg =
                        found_config(scope.lookup, &conn_ct.workspace, "connection type")?;
                    let type_def = type_cfg
                        .connection_types
                        .get(&conn_ct.name)
                        .with_context(|| format!("connection type '{}' vanished", conn_ct))?;
                    let with_defaults = resolved.def.values_with_type_defaults(type_def);
                    let field_label = format!("input field '{}'", field_name);
                    let warnings = crate::validation::check_connection_values(
                        &field_label,
                        &with_defaults,
                        &conn_ct.to_string(),
                        type_def,
                    )?;
                    for w in warnings {
                        tracing::warn!(field = %field_name, "{}", w);
                    }
                    with_defaults
                } else {
                    resolved.def.values.clone()
                }
            }
        };

        let values_json =
            serde_json::to_value(&values).context("Failed to serialize connection values")?;
        result.insert(field_name.clone(), values_json);
    }

    Ok(serde_json::Value::Object(result))
}

/// Sentinel string used by the server to redact secret values in API responses.
/// The UI sends this exact byte sequence on Re-run for fields the user did not
/// edit, signalling "replay this from the source job's `raw_input`".
pub const REDACTED_SENTINEL: &str = "••••••";

/// Resolve Re-run "reuse from source" sentinels in the incoming input.
///
/// For each field in the schema that is a secret or connection type, if the
/// incoming value equals [`REDACTED_SENTINEL`]:
/// - If the source job's `raw_input` has that field, replace the sentinel with
///   the source value.
/// - Otherwise, remove the field entirely so `merge_defaults` fills it from
///   the schema default (supports secret rotation).
///
/// All other fields pass through unchanged. The sentinel only has meaning for
/// secret and connection-typed fields — a user typing literal bullets into a
/// plain field is preserved verbatim.
pub fn resolve_rerun_sentinels(
    incoming: &serde_json::Value,
    source_raw_input: &serde_json::Value,
    input_schema: &HashMap<String, InputFieldDef>,
) -> Result<serde_json::Value> {
    let empty = serde_json::Map::new();
    let incoming_map = incoming.as_object().unwrap_or(&empty);
    let source_map = source_raw_input.as_object().unwrap_or(&empty);

    let mut result = incoming_map.clone();

    for (field_name, field_def) in input_schema {
        let is_connection = !PRIMITIVE_TYPES.contains(&field_def.field_type.as_str());
        let is_secret_or_connection = field_def.secret || is_connection;
        if !is_secret_or_connection {
            continue;
        }

        let value = match result.get(field_name) {
            Some(v) => v,
            None => continue,
        };
        if value.as_str() != Some(REDACTED_SENTINEL) {
            continue;
        }

        // Sentinel detected on a secret/connection field — replay or drop.
        match source_map.get(field_name) {
            Some(source_value) => {
                result.insert(field_name.clone(), source_value.clone());
            }
            None => {
                result.remove(field_name);
            }
        }
    }

    Ok(serde_json::Value::Object(result))
}

/// Recursively walk a JSON value tree and render all string values containing `{{`
/// through Tera. Objects and arrays are traversed recursively; other types are cloned as-is.
/// An error locates the failing string by array indices only, never by an
/// object key or the template text (see [`render_location`]).
pub fn render_value_deep(
    value: &serde_json::Value,
    context: &serde_json::Value,
) -> Result<serde_json::Value> {
    render_strings_at(value, context, true, &mut Vec::new())
}

/// Merge action-level input defaults into already-rendered step input.
///
/// Every schema field absent from `rendered_input` is filled from its RAW
/// schema default, and that default is rendered EXACTLY ONCE against
/// `context`: a string default containing `{{` through Tera, an object or
/// array default by walking it with `render_value_deep()`, e.g.
/// ```yaml
/// input:
///   clickhouse:
///     type: object
///     default:
///       host: "{{ secret.clickhouse.host }}"
///       port: 8443
/// ```
///
/// Exactly once matters (R26): the output of a render is never rendered
/// again. A default such as `"{{ input.note }}"` can render to a
/// caller-supplied literal `{{ secret.TOKEN }}` (the caller-side output of
/// `'{{ "{{ secret.TOKEN }}" }}'`); a second pass — this function used to
/// run `merge_defaults()` and then `render_value_deep()` over the same
/// fields — would render THAT against this call's context, for a
/// cross-workspace action the *owner's* `secret` map, and hand the owner's
/// secret to the caller.
///
/// Values already present in `rendered_input` are passed through
/// byte-for-byte for the same reason: they were rendered once already, in
/// the caller's own context.
pub fn merge_action_defaults(
    rendered_input: &serde_json::Value,
    action_input_schema: &HashMap<String, InputFieldDef>,
    context: &serde_json::Value,
) -> Result<serde_json::Value> {
    let mut merged_map = rendered_input.as_object().cloned().unwrap_or_default();

    for (field_name, field_def) in action_input_schema {
        if merged_map.contains_key(field_name) {
            continue;
        }
        let Some(default_value) = &field_def.default else {
            continue;
        };
        let rendered = if field_def.field_type == JSON_TYPE {
            render_json_value(default_value, field_name, context)
        } else {
            match default_value {
                serde_json::Value::String(s) if s.contains("{{") => {
                    render_template(s, context).map(serde_json::Value::String)
                }
                _ => render_value_deep(default_value, context),
            }
        }
        .with_context(|| {
            format!("Failed to render default template for input field '{field_name}'")
        })
        .context("Failed to merge action input defaults")?;
        merged_map.insert(field_name.clone(), rendered);
    }

    Ok(serde_json::Value::Object(merged_map))
}

/// Prepare action input: merge defaults, resolve connection references, all
/// within `lookup.local_name()` (a local step: caller == owner).
pub fn prepare_action_input(
    rendered_input: &serde_json::Value,
    action_input_schema: &HashMap<String, InputFieldDef>,
    lookup: &dyn WorkspaceLookup,
) -> Result<serde_json::Value> {
    let local = lookup.local_name();
    prepare_action_input_cross(rendered_input, action_input_schema, lookup, local, local)
}

/// Prepare action input for a step whose action is owned by `owner_ws` while
/// the flow step (and `rendered_input`) belong to `caller_ws`.
///
/// The name-keyed form of [`prepare_action_input_roles`]: each role answers
/// with the config `lookup` holds under its name. The owner must be loaded
/// (an unloaded owner fails before any resolution), and so must the caller
/// when it is a different workspace.
///
/// When `caller_ws == owner_ws` this is the local behaviour
/// ([`prepare_action_input`]).
pub fn prepare_action_input_cross(
    rendered_input: &serde_json::Value,
    action_input_schema: &HashMap<String, InputFieldDef>,
    lookup: &dyn WorkspaceLookup,
    caller_ws: &str,
    owner_ws: &str,
) -> Result<serde_json::Value> {
    let owner = RoleConfig {
        workspace: owner_ws,
        config: found_config(lookup, owner_ws, "action owner")?,
    };
    let caller = if caller_ws == owner_ws {
        owner
    } else {
        RoleConfig {
            workspace: caller_ws,
            config: found_config(lookup, caller_ws, "caller")?,
        }
    };
    prepare_action_input_roles(
        rendered_input,
        action_input_schema,
        &RoleScope {
            caller,
            action_owner: Some(owner),
            task_owner: None,
            others: lookup,
        },
    )
}

/// One role's config in a role-scoped resolution (git-refs spec § 7.4): the
/// workspace NAME the role belongs to, and the config — live or pinned — that
/// answers for it in this resolution.
#[derive(Clone, Copy)]
pub struct RoleConfig<'a> {
    pub workspace: &'a str,
    pub config: &'a WorkspaceConfig,
}

/// The configs a step's connection resolution may consult, by ROLE rather than
/// by workspace name (spec § 7.4). Two roles may be one workspace at two
/// commits — a name-keyed lookup would let one shadow the other.
#[derive(Clone, Copy)]
pub struct RoleScope<'a> {
    /// A: the job's own config (pinned or live).
    pub caller: RoleConfig<'a>,
    /// O: the step's action owner. `None` ⇒ the caller.
    pub action_owner: Option<RoleConfig<'a>>,
    /// T: a `type: task` step's task owner. `None` ⇒ the caller.
    pub task_owner: Option<RoleConfig<'a>>,
    /// Every other workspace, live.
    pub others: &'a dyn WorkspaceLookup,
}

/// Answers up to two workspace names from explicit configs, the rest from `base`.
struct RoleLookup<'a> {
    base: &'a dyn WorkspaceLookup,
    first: (&'a str, &'a WorkspaceConfig),
    second: Option<(&'a str, &'a WorkspaceConfig)>,
}

impl WorkspaceLookup for RoleLookup<'_> {
    fn local_name(&self) -> &str {
        self.base.local_name()
    }
    fn get(&self, name: &str) -> Lookup<'_> {
        if name == self.first.0 {
            return Lookup::Found(self.first.1);
        }
        if let Some((n, c)) = self.second {
            if name == n {
                return Lookup::Found(c);
            }
        }
        self.base.get(name)
    }
    fn offline(&self) -> bool {
        self.base.offline()
    }
}

/// The connection view of two commits of ONE workspace: `value`'s connections
/// and types first, then `fallback`'s for names `value` lacks — the ungated
/// same-workspace fallback of spec § 7.4. Resolution reads only these two maps.
fn merged_same_workspace(value: &WorkspaceConfig, fallback: &WorkspaceConfig) -> WorkspaceConfig {
    let mut connections = fallback.connections.clone();
    connections.extend(value.connections.clone());
    let mut connection_types = fallback.connection_types.clone();
    connection_types.extend(value.connection_types.clone());
    WorkspaceConfig {
        connections,
        connection_types,
        ..Default::default()
    }
}

/// Resolve one provenance bucket by role: bare connection names in `value`'s
/// config first, the field types canonicalised in `schema_role`'s, and a
/// fallback to `schema_role` — gated by `shared` across a workspace boundary,
/// ungated between two commits of one workspace. Identical to
/// [`resolve_connection_inputs_scoped`] with `schema_ws = schema_role`,
/// `value_ws = value`, `fallback_ws = schema_role if different` whenever the
/// roles' configs are the ones `others` would have returned.
pub fn resolve_bucket_by_role(
    input: &serde_json::Value,
    schema: &HashMap<String, InputFieldDef>,
    value: RoleConfig<'_>,
    schema_role: RoleConfig<'_>,
    others: &dyn WorkspaceLookup,
) -> Result<serde_json::Value> {
    if value.workspace == schema_role.workspace {
        let merged;
        let cfg: &WorkspaceConfig = if std::ptr::eq(value.config, schema_role.config) {
            value.config
        } else {
            merged = merged_same_workspace(value.config, schema_role.config);
            &merged
        };
        let lookup = RoleLookup {
            base: others,
            first: (value.workspace, cfg),
            second: None,
        };
        resolve_connection_inputs_scoped(
            input,
            schema,
            &ResolveScope {
                lookup: &lookup,
                schema_ws: schema_role.workspace,
                value_ws: value.workspace,
                fallback_ws: None,
            },
        )
    } else {
        let lookup = RoleLookup {
            base: others,
            first: (value.workspace, value.config),
            second: Some((schema_role.workspace, schema_role.config)),
        };
        resolve_connection_inputs_scoped(
            input,
            schema,
            &ResolveScope {
                lookup: &lookup,
                schema_ws: schema_role.workspace,
                value_ws: value.workspace,
                fallback_ws: Some(schema_role.workspace),
            },
        )
    }
}

/// Prepare a step's action input by role (spec § 7.4).
///
/// Provenance-aware two-pass:
/// 1. Fields present in `rendered_input` were supplied by the caller: resolve
///    them with the caller as value role and the action owner as schema role
///    (bare names in the caller first, then the owner — gated by `shared`
///    across a workspace boundary).
/// 2. Merge the owner's action defaults (rendered with the OWNER's secrets).
/// 3. Fields filled by defaults are the owner reading its own config: resolve
///    ungated in the owner. Fields resolved in pass 1 are objects by now and
///    pass through.
///
/// Each phase tags its error with a [`ProvenanceError`]: pass 1 `Caller`, the
/// merge and pass 3 `ActionDefault` (the owner's own templates and config).
/// Claim withholds an `ActionDefault` error across a workspace boundary
/// (git-refs spec § 7.2). The tag adds one `resolving … inputs` link to the
/// `{:#}` chain.
pub fn prepare_action_input_roles(
    rendered_input: &serde_json::Value,
    action_input_schema: &HashMap<String, InputFieldDef>,
    roles: &RoleScope<'_>,
) -> Result<serde_json::Value> {
    let owner = roles.action_owner.unwrap_or(roles.caller);
    let caller_resolved = resolve_bucket_by_role(
        rendered_input,
        action_input_schema,
        roles.caller,
        owner,
        roles.others,
    )
    .context(ProvenanceError {
        bucket: ProvenanceBucket::Caller,
    })
    .context("Failed to resolve action connection inputs")?;

    let secrets_ctx = serde_json::json!({ "secret": &owner.config.secrets });
    let merged = merge_action_defaults(&caller_resolved, action_input_schema, &secrets_ctx)
        .context(ProvenanceError {
            bucket: ProvenanceBucket::ActionDefault,
        })
        .context("Failed to merge action input defaults")?;

    resolve_bucket_by_role(&merged, action_input_schema, owner, owner, roles.others)
        .context(ProvenanceError {
            bucket: ProvenanceBucket::ActionDefault,
        })
        .context("Failed to resolve action connection inputs")
}

/// Which bucket of a `type: task` step's input a
/// [`resolve_task_input_by_provenance`] failure came from — or, for a
/// [`prepare_action_input_roles`] failure at claim, whether the caller's
/// value or the action owner's defaults failed.
///
/// Attached to the error chain via `.context(ProvenanceError { bucket })` so
/// a caller (`settlement/dispatch.rs::handle_task_steps_pass`) can tell
/// whether the offending value is the CALLER's own (safe to show — it's the
/// caller's own data, in the caller's own workspace) or came from an
/// owner-side ACTION DEFAULT (must be withheld from a caller in a different
/// workspace — spec § 3.3, "Error withholding at the ownership boundary").
/// Deciding by which PHASE of dispatch failed over-withholds: the boundary
/// rule's own bail (`resolve_provenance_bucket`, below) already prints only
/// a type name regardless of bucket, and a caller-supplied bad literal is
/// the caller's own value — round 3 hid both behind the withheld message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvenanceBucket {
    Caller,
    ActionDefault,
}

/// Error-chain marker recording which [`ProvenanceBucket`] a
/// `resolve_task_input_by_provenance` or `prepare_action_input_roles`
/// failure originated in. Find it with
/// `err.downcast_ref::<ProvenanceError>()` — `anyhow::Error::downcast_ref`
/// (called on the `anyhow::Error` itself, not on a `.chain()` link) walks
/// every `.context(...)` layer looking for a value of the given type; it
/// only requires `Display + Debug + Send + Sync + 'static`, not
/// `std::error::Error`, and finds a context value at any depth, not just
/// the outermost one.
#[derive(Debug)]
pub struct ProvenanceError {
    pub bucket: ProvenanceBucket,
}

impl std::fmt::Display for ProvenanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "resolving {:?} inputs", self.bucket)
    }
}

// `downcast_ref::<ProvenanceError>()` on a chain link requires this — a bare
// `Display + Debug` is not enough for `std::error::Error`'s blanket downcast.
impl std::error::Error for ProvenanceError {}

/// Resolve a `type: task` child's connection-typed inputs against the TASK's
/// schema, by provenance. `caller_input` was supplied by the caller's flow
/// step (workspace `caller_ws`); `action_defaults` are the keys the action's
/// own `input` defaults added (workspace `action_ws`); the task lives in
/// `task_ws`.
///
/// The name-keyed form of [`resolve_task_input_by_provenance_roles`]: each
/// role answers with the config `lookup` holds under its name, so all three
/// workspaces must be loaded.
pub fn resolve_task_input_by_provenance(
    caller_input: &serde_json::Value,
    action_defaults: &serde_json::Value,
    task_schema: &HashMap<String, InputFieldDef>,
    lookup: &dyn WorkspaceLookup,
    caller_ws: &str,
    action_ws: &str,
    task_ws: &str,
) -> Result<serde_json::Value> {
    let role = |workspace, what| -> Result<RoleConfig<'_>> {
        Ok(RoleConfig {
            workspace,
            config: found_config(lookup, workspace, what)?,
        })
    };
    resolve_task_input_by_provenance_roles(
        caller_input,
        action_defaults,
        task_schema,
        &RoleScope {
            caller: role(caller_ws, "caller")?,
            action_owner: Some(role(action_ws, "action owner")?),
            task_owner: Some(role(task_ws, "task owner")?),
            others: lookup,
        },
    )
}

/// Resolve a `type: task` child's connection-typed inputs against the TASK
/// owner's schema, by provenance and by role (spec § 7.4). `caller_input` was
/// supplied by the caller's flow step (bucket C, value role `caller`);
/// `action_defaults` are the keys the action's own `input` defaults added
/// (bucket D, value role `action_owner`). Each bucket resolves a bare name in
/// its value role's config first, then in the task owner's — gated by `shared`
/// across a workspace boundary, ungated between two commits of one workspace.
///
/// Boundary rule (by workspace NAME): a value crossing a workspace boundary
/// into a connection-typed field must be a connection NAME. Objects are
/// refused there because `resolve_connection_inputs_scoped` passes any object
/// through unchecked; within one workspace that pass-through is unchanged.
///
/// Each bucket's error is tagged with a [`ProvenanceError`] so a caller can
/// tell which one failed — see that type's doc comment for why this matters.
pub fn resolve_task_input_by_provenance_roles(
    caller_input: &serde_json::Value,
    action_defaults: &serde_json::Value,
    task_schema: &HashMap<String, InputFieldDef>,
    roles: &RoleScope<'_>,
) -> Result<serde_json::Value> {
    let task = roles.task_owner.unwrap_or(roles.caller);
    let action = roles.action_owner.unwrap_or(roles.caller);
    let caller =
        resolve_provenance_bucket(caller_input, task_schema, roles.caller, task, roles.others)
            .context(ProvenanceError {
                bucket: ProvenanceBucket::Caller,
            })?;
    let defaults =
        resolve_provenance_bucket(action_defaults, task_schema, action, task, roles.others)
            .context(ProvenanceError {
                bucket: ProvenanceBucket::ActionDefault,
            })?;
    let mut out = caller.as_object().cloned().unwrap_or_default();
    if let Some(d) = defaults.as_object() {
        for (k, v) in d {
            out.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    Ok(serde_json::Value::Object(out))
}

fn resolve_provenance_bucket(
    input: &serde_json::Value,
    task_schema: &HashMap<String, InputFieldDef>,
    value: RoleConfig<'_>,
    task: RoleConfig<'_>,
    others: &dyn WorkspaceLookup,
) -> Result<serde_json::Value> {
    if value.workspace != task.workspace {
        if let Some(map) = input.as_object() {
            for (field, def) in task_schema {
                if PRIMITIVE_TYPES.contains(&def.field_type.as_str()) {
                    continue;
                }
                if let Some(v) = map.get(field) {
                    if !v.is_string() {
                        bail!(
                            "input '{}': a connection passed across workspaces must be a connection name, got {}",
                            field,
                            json_type_name(v)
                        );
                    }
                }
            }
        }
    }
    resolve_bucket_by_role(input, task_schema, value, task, others)
}

pub fn json_type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file_schema() -> HashMap<String, InputFieldDef> {
        let mut schema = HashMap::new();
        schema.insert(
            "data".to_string(),
            InputFieldDef {
                field_type: FILE_TYPE.to_string(),
                ..Default::default()
            },
        );
        schema
    }

    fn one_file() -> (JobFiles, String, String) {
        let id = crate::file_field::new_file_id();
        let files = JobFiles::new(
            "/inputs",
            [(
                "f".to_string(),
                crate::file_field::FileRef {
                    file_id: id.clone(),
                    safe_name: "a.csv".to_string(),
                },
            )],
        );
        let path = files.path_of(&id).unwrap();
        (files, id, path)
    }

    #[test]
    fn render_file_target_accepts_id_and_path() {
        let (files, id, path) = one_file();
        let schema = file_schema();
        let input: HashMap<String, serde_json::Value> =
            HashMap::from([("data".to_string(), json!("{{ input.f }}"))]);
        for value in [&path, &id] {
            let ctx = json!({"input": {"f": value}});
            let out = render_input_typed_with_files(&input, Some(&schema), &ctx, &files).unwrap();
            assert_eq!(out["data"], json!(id));
        }
    }

    #[test]
    fn render_file_target_rejects_unknown() {
        let (files, _, _) = one_file();
        let schema = file_schema();
        let ctx = json!({"input": {"f": "/inputs/elsewhere/x.csv"}});
        for value in [json!("{{ input.f }}"), json!(5), json!(["x"])] {
            let input = HashMap::from([("data".to_string(), value)]);
            let err =
                render_input_typed_with_files(&input, Some(&schema), &ctx, &files).unwrap_err();
            let typed = err.downcast_ref::<FileInputError>().expect("typed error");
            assert_eq!(typed.field, "data");
            assert_eq!(typed.kind, FileInputErrorKind::CannotUse);
        }
    }

    #[test]
    fn render_file_target_empty_omits_field() {
        let (files, _, _) = one_file();
        let schema = file_schema();
        for value in [json!(""), json!("  "), json!(null)] {
            let input = HashMap::from([("data".to_string(), value)]);
            let out =
                render_input_typed_with_files(&input, Some(&schema), &json!({}), &files).unwrap();
            assert!(out.get("data").is_none());
        }
    }

    #[test]
    fn render_input_typed_without_files_rejects_file_value() {
        let (_, id, _) = one_file();
        let schema = file_schema();
        let input = HashMap::from([("data".to_string(), json!(id))]);
        let err = render_input_typed(&input, Some(&schema), &json!({})).unwrap_err();
        assert!(err.downcast_ref::<FileInputError>().is_some());
    }

    #[test]
    fn when_truth_table_follows_rendered_text() {
        let ctx = json!({"z": 0.0, "e": [], "m": {}, "s": "false", "n": null, "one": 1});
        let cases = [
            ("{{ z }}", false),
            ("{{ e }}", false),
            ("{{ m }}", false),
            ("{{ s }}", false),
            ("{{ n }}", false),
            ("", false),
            ("0", false),
            ("-0.0", false),
            ("None", false),
            ("NULL", false),
            ("{{ one }}", true),
            ("{{ [0] }}", true),
            ("x", true),
            ("0.5", true),
            ("{{ e and one }}", false),
            ("{{ one and e }}", false),
            ("{{ e or one }}", true),
        ];
        for (tpl, expected) in cases {
            assert_eq!(evaluate_condition(tpl, &ctx).unwrap(), expected, "{tpl}");
        }
    }

    #[test]
    fn test_render_simple_variable() {
        let template = "Hello {{ name }}";
        let context = json!({"name": "World"});

        let result = render_template(template, &context).unwrap();
        assert_eq!(result, "Hello World");
    }

    #[test]
    fn test_merge_action_defaults_renders_a_self_referencing_default_once() {
        // A string default renders exactly once (R26). `"{{ secret.X }}"`
        // renders to secret X's OWN raw value — the literal text
        // `{{ secret.Y }}` — and that output is never rendered again. Until
        // R26 `merge_action_defaults` ran `merge_defaults` (which renders a
        // string default) and then `render_value_deep` over the same fields,
        // landing on `yval`; this test pinned that. The end-to-end pin is
        // `crates/stroem-server/tests/integration_test.rs`
        // `test_xws_task_default_is_rendered_exactly_once`.
        use std::collections::HashMap;
        let caller_bucket = json!({});
        let mut schema = HashMap::new();
        schema.insert(
            "note".to_string(),
            InputFieldDef {
                field_type: "string".to_string(),
                default: Some(json!("{{ secret.X }}")),
                ..Default::default()
            },
        );
        let secrets_ctx = json!({"secret": {"X": "{{ secret.Y }}", "Y": "yval"}});
        let merged = merge_action_defaults(&caller_bucket, &schema, &secrets_ctx).unwrap();
        assert_eq!(merged, json!({"note": "{{ secret.Y }}"}));
    }

    #[test]
    fn test_render_nested_context() {
        let template = "{{ user.name }} lives in {{ user.city }}";
        let context = json!({
            "user": {
                "name": "Alice",
                "city": "Copenhagen"
            }
        });

        let result = render_template(template, &context).unwrap();
        assert_eq!(result, "Alice lives in Copenhagen");
    }

    #[test]
    fn test_render_step_output() {
        let template = "Previous step returned: {{ step1.output.result }}";
        let context = json!({
            "step1": {
                "output": {
                    "result": "success"
                }
            }
        });

        let result = render_template(template, &context).unwrap();
        assert_eq!(result, "Previous step returned: success");
    }

    #[test]
    fn test_render_missing_variable() {
        let template = "Hello {{ missing }}";
        let context = json!({});

        let result = render_template(template, &context);
        assert!(result.is_err());
    }

    #[test]
    fn test_render_input_map_all_strings() {
        let mut input_map = HashMap::new();
        input_map.insert("name".to_string(), json!("{{ input.name }}"));
        input_map.insert("greeting".to_string(), json!("Hello {{ input.name }}"));

        let context = json!({
            "input": {
                "name": "Alice"
            }
        });

        let result = render_input_map(&input_map, &context).unwrap();
        assert_eq!(result["name"], "Alice");
        assert_eq!(result["greeting"], "Hello Alice");
    }

    #[test]
    fn test_render_input_map_mixed_types() {
        let mut input_map = HashMap::new();
        input_map.insert("name".to_string(), json!("{{ input.name }}"));
        input_map.insert("count".to_string(), json!(42));
        input_map.insert("enabled".to_string(), json!(true));
        input_map.insert("items".to_string(), json!(["a", "b", "c"]));
        input_map.insert("config".to_string(), json!({"key": "value"}));

        let context = json!({
            "input": {
                "name": "Bob"
            }
        });

        let result = render_input_map(&input_map, &context).unwrap();
        assert_eq!(result["name"], "Bob");
        assert_eq!(result["count"], 42);
        assert_eq!(result["enabled"], true);
        assert_eq!(result["items"], json!(["a", "b", "c"]));
        assert_eq!(result["config"], json!({"key": "value"}));
    }

    #[test]
    fn test_render_input_map_empty() {
        let input_map = HashMap::new();
        let context = json!({});

        let result = render_input_map(&input_map, &context).unwrap();
        assert_eq!(result, json!({}));
    }

    #[test]
    fn test_render_input_map_template_error() {
        let mut input_map = HashMap::new();
        input_map.insert("bad".to_string(), json!("{{ missing.value }}"));

        let context = json!({});

        let result = render_input_map(&input_map, &context);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("bad"));
    }

    #[test]
    fn test_render_with_filters() {
        let template = "{{ name | upper }}";
        let context = json!({"name": "alice"});

        let result = render_template(template, &context).unwrap();
        assert_eq!(result, "ALICE");
    }

    #[test]
    fn test_render_with_conditionals() {
        let template = "{% if enabled %}Active{% else %}Inactive{% endif %}";
        let context = json!({"enabled": true});

        let result = render_template(template, &context).unwrap();
        assert_eq!(result, "Active");
    }

    #[test]
    fn test_render_workflow_like_context() {
        let template = "Deploy {{ input.env }} with tag {{ build.output.tag }}";
        let context = json!({
            "input": {
                "env": "production",
                "repo": "https://github.com/org/app.git"
            },
            "build": {
                "output": {
                    "tag": "v1.2.3"
                }
            }
        });

        let result = render_template(template, &context).unwrap();
        assert_eq!(result, "Deploy production with tag v1.2.3");
    }

    #[test]
    fn test_render_input_map_workflow_step() {
        let mut input_map = HashMap::new();
        input_map.insert("repo".to_string(), json!("{{ input.repo }}"));
        input_map.insert("tag".to_string(), json!("{{ build.output.tag }}"));
        input_map.insert("replicas".to_string(), json!(3));

        let context = json!({
            "input": {
                "repo": "company/app"
            },
            "build": {
                "output": {
                    "tag": "v2.0.0"
                }
            }
        });

        let result = render_input_map(&input_map, &context).unwrap();
        assert_eq!(result["repo"], "company/app");
        assert_eq!(result["tag"], "v2.0.0");
        assert_eq!(result["replicas"], 3);
    }

    #[test]
    fn test_render_env_map_simple() {
        let mut env = HashMap::new();
        env.insert("HOST".to_string(), "{{ input.host }}".to_string());
        env.insert("PORT".to_string(), "5432".to_string());

        let context = json!({ "input": { "host": "localhost" } });
        let result = render_env_map(&env, &context).unwrap();
        assert_eq!(result["HOST"], "localhost");
        assert_eq!(result["PORT"], "5432");
    }

    #[test]
    fn test_render_env_map_with_secrets() {
        let mut env = HashMap::new();
        env.insert("DB_PASSWORD".to_string(), "{{ secret.db_pw }}".to_string());
        env.insert("API_KEY".to_string(), "{{ secret.api_key }}".to_string());

        let context = json!({
            "secret": {
                "db_pw": "ref+awsssm:///prod/db/password",
                "api_key": "ref+vault://secret/data/api#key"
            }
        });
        let result = render_env_map(&env, &context).unwrap();
        assert_eq!(result["DB_PASSWORD"], "ref+awsssm:///prod/db/password");
        assert_eq!(result["API_KEY"], "ref+vault://secret/data/api#key");
    }

    #[test]
    fn test_render_env_map_with_nested_secrets() {
        let mut env = HashMap::new();
        env.insert(
            "DB_PASSWORD".to_string(),
            "{{ secret.db.password }}".to_string(),
        );
        env.insert("DB_HOST".to_string(), "{{ secret.db.host }}".to_string());
        env.insert("API_KEY".to_string(), "{{ secret.api_key }}".to_string());

        let context = json!({
            "secret": {
                "db": {
                    "password": "ref+sops://secrets.enc.yaml#/db/password",
                    "host": "ref+sops://secrets.enc.yaml#/db/host"
                },
                "api_key": "ref+vault://secret/data/api#key"
            }
        });
        let result = render_env_map(&env, &context).unwrap();
        assert_eq!(
            result["DB_PASSWORD"],
            "ref+sops://secrets.enc.yaml#/db/password"
        );
        assert_eq!(result["DB_HOST"], "ref+sops://secrets.enc.yaml#/db/host");
        assert_eq!(result["API_KEY"], "ref+vault://secret/data/api#key");
    }

    #[test]
    fn test_render_env_map_mixed() {
        let mut env = HashMap::new();
        env.insert("STATIC".to_string(), "plain-value".to_string());
        env.insert("DYNAMIC".to_string(), "{{ input.name }}".to_string());
        env.insert("SECRET".to_string(), "{{ secret.token }}".to_string());

        let context = json!({
            "input": { "name": "alice" },
            "secret": { "token": "ref+vault://x" }
        });
        let result = render_env_map(&env, &context).unwrap();
        assert_eq!(result["STATIC"], "plain-value");
        assert_eq!(result["DYNAMIC"], "alice");
        assert_eq!(result["SECRET"], "ref+vault://x");
    }

    #[test]
    fn test_render_env_map_error() {
        let mut env = HashMap::new();
        env.insert("BAD".to_string(), "{{ missing.var }}".to_string());

        let context = json!({});
        let result = render_env_map(&env, &context);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("BAD"));
    }

    #[test]
    fn test_render_string_opt_some() {
        let template = Some("echo {{ input.name }}".to_string());
        let context = json!({ "input": { "name": "world" } });
        let result = render_string_opt(&template, &context).unwrap();
        assert_eq!(result, Some("echo world".to_string()));
    }

    #[test]
    fn test_render_step_output_with_sanitized_hyphen() {
        // Step names like "say-hello" must be sanitized to "say_hello" in context
        // because Tera interprets hyphens as subtraction
        let template = "{{ say_hello.output.greeting }}";
        let context = json!({
            "say_hello": {
                "output": {
                    "greeting": "Hello World"
                }
            }
        });

        let result = render_template(template, &context).unwrap();
        assert_eq!(result, "Hello World");
    }

    #[test]
    fn test_render_hyphenated_name_fails() {
        // Proves that hyphens in variable names DON'T work in Tera
        let template = "{{ say-hello.output.greeting }}";
        let context = json!({
            "say-hello": {
                "output": {
                    "greeting": "Hello World"
                }
            }
        });

        let result = render_template(template, &context);
        assert!(result.is_err());
    }

    #[test]
    fn test_render_string_opt_none() {
        let template: Option<String> = None;
        let context = json!({});
        let result = render_string_opt(&template, &context).unwrap();
        assert_eq!(result, None);
    }

    fn vals_direct(value: tera::Value) -> tera::TeraResult<tera::Value> {
        vals_filter_with(&value, LoadBudget::unbounded(), &Mutex::new(None))
    }

    #[test]
    fn test_vals_filter_passthrough_non_string() {
        let result = vals_direct(tera::Value::from(42)).unwrap();
        assert_eq!(result.to_string(), "42");
    }

    #[test]
    fn test_vals_filter_passthrough_no_ref() {
        let result = vals_direct(tera::Value::from("plain-text")).unwrap();
        assert_eq!(result.as_str(), Some("plain-text"));
    }

    #[test]
    fn test_vals_filter_passthrough_empty() {
        let result = vals_direct(tera::Value::from("")).unwrap();
        assert_eq!(result.as_str(), Some(""));
    }

    #[test]
    fn test_vals_filter_passthrough_boolean() {
        let result = vals_direct(tera::Value::from(true)).unwrap();
        assert_eq!(result.as_bool(), Some(true));
    }

    #[test]
    fn test_vals_filter_passthrough_null() {
        let result = vals_direct(tera::Value::none()).unwrap();
        assert!(result.is_none(), "{result:?}");
    }

    #[test]
    fn test_vals_filter_ref_value_errors() {
        // vals missing ("could not be started") or the backend unreachable
        // ("failed (exit status N)"): typed either way, and the reference
        // never reaches the message.
        let err = render_template("{{ 'ref+vault://secret/key' | vals }}", &json!({})).unwrap_err();
        assert!(is_vals_failure(&err), "{err:#}");
        let text = format!("{err:#} {err:?}");
        assert!(
            text.contains("vals could not be started") || text.contains("vals failed (exit"),
            "Expected vals-related error, got: {text}"
        );
        assert!(!text.contains("vault://secret/key"), "{text}");
    }

    #[test]
    fn test_vals_filter_in_template_passthrough() {
        let template = "password={{ db_pw | vals }}";
        let context = json!({"db_pw": "plain-value"});
        let result = render_template(template, &context).unwrap();
        assert_eq!(result, "password=plain-value");
    }

    #[test]
    fn test_vals_filter_in_template_ref_errors() {
        // With a ref+ value, vals is invoked — either it's missing or the backend is unreachable
        let template = "password={{ secret.KEY | vals }}";
        let context = json!({"secret": {"KEY": "ref+awsssm:///prod/db/password"}});
        let result = render_template(template, &context);
        assert!(result.is_err());
    }

    #[test]
    fn test_vals_filter_chained_with_other_filters() {
        // vals on a non-ref+ string passes through, then upper transforms it
        let template = "{{ name | vals | upper }}";
        let context = json!({"name": "hello"});
        let result = render_template(template, &context).unwrap();
        assert_eq!(result, "HELLO");
    }

    #[test]
    fn test_vals_filter_with_literal_string() {
        // Inline literal strings that don't start with ref+ pass through vals unchanged
        let template = "{{ 'plain-value' | vals }}";
        let context = json!({});
        let result = render_template(template, &context).unwrap();
        assert_eq!(result, "plain-value");
    }

    #[test]
    fn ref_template_syntax_refuses_vals_but_accepts_plain_filters() {
        // `check_template_syntax` accepts `vals` (identity on the check
        // engine); a ref template must not (spec 2026-10-15 § 4.2 rule 2).
        let e = check_ref_template_syntax("{{ input.b | vals }}").unwrap_err();
        assert_eq!(e.message(), "template uses an unknown filter");
        assert!(check_ref_template_syntax("{{ input.b | default(value='main') | trim }}").is_ok());
        assert!(check_ref_template_syntax("rel-{{ input.n }}").is_ok());
        // A runtime error on the empty context means the template compiled.
        assert!(check_ref_template_syntax("{{ undefined.field }}").is_ok());
        assert!(check_ref_template_syntax("{{ input.b ").is_err());
        assert!(check_ref_template_syntax("{{ input.b | nope }}").is_err());
    }

    #[test]
    fn render_ref_template_renders_and_refuses_vals_at_runtime() {
        let ctx = json!({"input": {"b": "release/2.3"}});
        assert_eq!(
            render_ref_template("{{ input.b }}", &ctx).unwrap(),
            "release/2.3"
        );
        let err = render_ref_template("{{ 'ref+vault://x' | vals }}", &ctx).unwrap_err();
        let te = err
            .downcast_ref::<TemplateError>()
            .expect("a TemplateError");
        assert_eq!(te.message(), "template uses an unknown filter");
        let err = render_ref_template("{{ input.nope }}", &ctx).unwrap_err();
        let te = err
            .downcast_ref::<TemplateError>()
            .expect("a TemplateError");
        assert!(te.message().contains("undefined"), "{}", te.message());
    }

    #[test]
    fn check_template_syntax_accepts_vals_and_json_encode() {
        assert!(check_template_syntax("{{ 'ref+vault://x' | vals }}").is_ok());
        assert!(check_template_syntax("{{ x | json_encode() }}").is_ok());
        assert!(check_template_syntax("{{ undefined_var.field }}").is_ok());
    }

    #[test]
    fn check_template_syntax_rejects_unknown_filter_blocks_and_extends() {
        assert_eq!(
            check_template_syntax("{% if false %}{{ x | nope }}{% endif %}")
                .unwrap_err()
                .message(),
            "template uses an unknown filter"
        );
        assert_eq!(
            check_template_syntax("{% block b %}{% endblock %}")
                .unwrap_err()
                .message(),
            "{% block %} is not supported"
        );
        assert_eq!(
            check_template_syntax("{% extends \"x\" %}")
                .unwrap_err()
                .message(),
            "{% extends %} is not supported"
        );
    }

    #[test]
    fn vals_passes_non_ref_values_through() {
        assert_eq!(
            render_template("{{ 'plain' | vals }}", &json!({})).unwrap(),
            "plain"
        );
        assert_eq!(
            render_template("{{ 42 | vals }}", &json!({})).unwrap(),
            "42"
        );
    }

    #[test]
    fn vals_records_failure_kind_in_slot() {
        // vals passes an unknown scheme (`ref+bogus-backend://`) through
        // unchanged; a missing local file fails offline when vals is installed.
        let slot = std::sync::Mutex::new(None);
        let r = vals_filter_with(
            &tera::Value::from("ref+file:///nonexistent-stroem-test/x.txt"),
            LoadBudget::unbounded(),
            &slot,
        );
        assert!(r.is_err());
        let kind = slot.lock().unwrap().as_ref().map(|v| v.kind);
        assert!(
            matches!(
                kind,
                Some(ValsFailureKind::SpawnFailed) | Some(ValsFailureKind::Exited(_))
            ),
            "{kind:?}"
        );
    }

    thread_local! {
        static PROGRESS_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    fn count_progress() {
        PROGRESS_CALLS.with(|c| c.set(c.get() + 1));
    }

    /// Task step retry spec § 4.6: each `vals` process call reports one
    /// unit of render progress, success or failure; a value that starts no
    /// process reports none. Counted per thread: other tests call `vals` too.
    #[test]
    fn each_vals_process_call_reports_render_progress() {
        set_render_progress_hook(count_progress);
        let before = PROGRESS_CALLS.with(std::cell::Cell::get);
        for _ in 0..3 {
            // A missing local file: the process runs (or cannot start), and fails.
            let r = vals_direct(tera::Value::from(
                "ref+file:///nonexistent-stroem-test/x.txt",
            ));
            assert!(r.is_err());
        }
        assert!(vals_direct(tera::Value::from("plain")).is_ok());
        assert!(vals_direct(tera::Value::from(42)).is_ok());
        assert_eq!(PROGRESS_CALLS.with(std::cell::Cell::get) - before, 3);
    }

    /// Task step retry spec § 4.6: a SUCCESSFUL `vals` lookup reports one
    /// unit of progress too (a stub `vals eval` that prints a resolved
    /// value; no `vals` binary is needed). The stub is `/bin/sh`: unix only,
    /// like the subprocess tests in `budget.rs`.
    #[cfg(unix)]
    #[test]
    fn a_successful_vals_lookup_reports_render_progress() {
        set_render_progress_hook(count_progress);
        let before = PROGRESS_CALLS.with(std::cell::Cell::get);
        let stub = || {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", r#"cat >/dev/null; printf '{"_v":"resolved"}'"#]);
            cmd
        };
        let r = vals_filter_cmd(
            &tera::Value::from("ref+echo://x"),
            LoadBudget::unbounded(),
            &Mutex::new(None),
            stub,
        )
        .expect("the stub resolves the reference");
        assert_eq!(r.as_str(), Some("resolved"));
        assert_eq!(PROGRESS_CALLS.with(std::cell::Cell::get) - before, 1);
    }

    /// Task step retry spec § 4.6: every render reports one unit of
    /// progress, success or failure, with or without `vals` (a render that
    /// takes long on a large context is progress too). Both render entry
    /// points: `render_template_with` (every value, condition and input
    /// field) and `render_ref_template`.
    #[test]
    fn each_render_reports_render_progress() {
        set_render_progress_hook(count_progress);
        let before = PROGRESS_CALLS.with(std::cell::Cell::get);
        let ctx = json!({"x": 1});
        for _ in 0..3 {
            assert_eq!(render_template("v{{ x + 1 }}", &ctx).unwrap(), "v2");
        }
        assert!(render_template("{{ 'x' | int }}", &ctx).is_err());
        assert!(evaluate_condition("{{ x == 1 }}", &ctx).unwrap());
        assert_eq!(render_ref_template("r{{ x }}", &ctx).unwrap(), "r1");
        assert!(render_ref_template("{{ nope.deep }}", &ctx).is_err());
        assert_eq!(PROGRESS_CALLS.with(std::cell::Cell::get) - before, 7);
    }

    #[test]
    fn non_vals_render_error_is_not_a_vals_failure() {
        let err = render_template("{{ 'x' | int }}", &json!({})).unwrap_err();
        assert!(!is_vals_failure(&err));
    }

    #[test]
    fn json_encode_keeps_sorted_key_order() {
        let ctx = json!({"m": {"b": 1, "a": 2, "c": 3}});
        assert_eq!(
            render_template("{{ m | json_encode() }}", &ctx).unwrap(),
            r#"{"a":2,"b":1,"c":3}"#
        );
    }

    // --- merge_defaults tests ---

    fn field(
        field_type: &str,
        required: bool,
        default: Option<serde_json::Value>,
    ) -> InputFieldDef {
        InputFieldDef {
            field_type: field_type.to_string(),
            name: None,
            description: None,
            required,
            secret: false,
            default,
            options: None,
            allow_custom: false,
            multiple: false,
            order: None,
        }
    }

    #[test]
    fn test_merge_defaults_fills_missing_fields() {
        let user_input = json!({});
        let mut schema = HashMap::new();
        schema.insert(
            "env".to_string(),
            field("string", false, Some(json!("staging"))),
        );
        schema.insert(
            "retries".to_string(),
            field("number", false, Some(json!(3))),
        );

        let result = merge_defaults(&user_input, &schema, &json!({})).unwrap();
        assert_eq!(result["env"], "staging");
        assert_eq!(result["retries"], 3);
    }

    #[test]
    fn test_merge_defaults_user_values_take_precedence() {
        let user_input = json!({"env": "production"});
        let mut schema = HashMap::new();
        schema.insert(
            "env".to_string(),
            field("string", false, Some(json!("staging"))),
        );

        let result = merge_defaults(&user_input, &schema, &json!({})).unwrap();
        assert_eq!(result["env"], "production");
    }

    #[test]
    fn test_merge_defaults_template_rendered_with_secrets() {
        let user_input = json!({});
        let mut schema = HashMap::new();
        schema.insert(
            "api_key".to_string(),
            field("string", false, Some(json!("{{ secret.API_KEY }}"))),
        );

        let context = json!({ "secret": { "API_KEY": "sk-12345" } });
        let result = merge_defaults(&user_input, &schema, &context).unwrap();
        assert_eq!(result["api_key"], "sk-12345");
    }

    #[test]
    fn test_merge_defaults_required_field_missing_skipped() {
        // Required fields without defaults are silently skipped (not an error).
        // Webhooks and triggers pass different input shapes that don't match
        // the task schema, so strict validation would break those flows.
        let user_input = json!({});
        let mut schema = HashMap::new();
        schema.insert("name".to_string(), field("string", true, None));

        let result = merge_defaults(&user_input, &schema, &json!({}));
        assert!(result.is_ok());
        // The field is simply absent in the result
        let obj = result.unwrap();
        assert!(obj.get("name").is_none());
    }

    #[test]
    fn test_merge_defaults_required_field_with_default_ok() {
        let user_input = json!({});
        let mut schema = HashMap::new();
        schema.insert(
            "name".to_string(),
            field("string", true, Some(json!("default-name"))),
        );

        let result = merge_defaults(&user_input, &schema, &json!({})).unwrap();
        assert_eq!(result["name"], "default-name");
    }

    #[test]
    fn test_merge_defaults_extra_user_fields_preserved() {
        let user_input = json!({"env": "prod", "custom_flag": true});
        let mut schema = HashMap::new();
        schema.insert("env".to_string(), field("string", false, None));

        let result = merge_defaults(&user_input, &schema, &json!({})).unwrap();
        assert_eq!(result["env"], "prod");
        assert_eq!(result["custom_flag"], true);
    }

    #[test]
    fn test_merge_defaults_empty_schema_empty_input() {
        let result = merge_defaults(&json!({}), &HashMap::new(), &json!({})).unwrap();
        assert_eq!(result, json!({}));
    }

    #[test]
    fn test_merge_defaults_non_string_defaults_passthrough() {
        let user_input = json!({});
        let mut schema = HashMap::new();
        schema.insert("count".to_string(), field("number", false, Some(json!(42))));
        schema.insert(
            "enabled".to_string(),
            field("boolean", false, Some(json!(true))),
        );
        schema.insert(
            "tags".to_string(),
            field("string", false, Some(json!(["a", "b"]))),
        );

        let result = merge_defaults(&user_input, &schema, &json!({})).unwrap();
        assert_eq!(result["count"], 42);
        assert_eq!(result["enabled"], true);
        assert_eq!(result["tags"], json!(["a", "b"]));
    }

    #[test]
    fn test_merge_defaults_string_without_template_passthrough() {
        let user_input = json!({});
        let mut schema = HashMap::new();
        schema.insert(
            "env".to_string(),
            field("string", false, Some(json!("staging"))),
        );

        let result = merge_defaults(&user_input, &schema, &json!({})).unwrap();
        assert_eq!(result["env"], "staging");
    }

    #[test]
    fn test_merge_defaults_template_render_error() {
        let user_input = json!({});
        let mut schema = HashMap::new();
        schema.insert(
            "key".to_string(),
            field("string", false, Some(json!("{{ missing.var }}"))),
        );

        let result = merge_defaults(&user_input, &schema, &json!({}));
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("key"),
            "Error should mention field name: {err}"
        );
    }

    #[test]
    fn test_merge_defaults_optional_field_no_default_omitted() {
        let user_input = json!({});
        let mut schema = HashMap::new();
        schema.insert("optional_field".to_string(), field("string", false, None));

        let result = merge_defaults(&user_input, &schema, &json!({})).unwrap();
        assert!(result.get("optional_field").is_none());
    }

    #[test]
    fn test_merge_defaults_null_input() {
        // null input treated as empty object
        let mut schema = HashMap::new();
        schema.insert(
            "env".to_string(),
            field("string", false, Some(json!("staging"))),
        );

        let result = merge_defaults(&json!(null), &schema, &json!({})).unwrap();
        assert_eq!(result["env"], "staging");
    }

    #[test]
    fn test_merge_defaults_required_field_provided_by_user() {
        let user_input = json!({"name": "alice"});
        let mut schema = HashMap::new();
        schema.insert("name".to_string(), field("string", true, None));

        let result = merge_defaults(&user_input, &schema, &json!({})).unwrap();
        assert_eq!(result["name"], "alice");
    }

    #[test]
    fn test_merge_defaults_mix_provided_and_defaulted() {
        let user_input = json!({"env": "production"});
        let mut schema = HashMap::new();
        schema.insert("env".to_string(), field("string", true, None));
        schema.insert(
            "retries".to_string(),
            field("number", false, Some(json!(3))),
        );
        schema.insert(
            "notify".to_string(),
            field("boolean", false, Some(json!(true))),
        );

        let result = merge_defaults(&user_input, &schema, &json!({})).unwrap();
        assert_eq!(result["env"], "production");
        assert_eq!(result["retries"], 3);
        assert_eq!(result["notify"], true);
    }

    #[test]
    fn test_merge_defaults_secret_field_omitted_uses_default() {
        // Simulates the UI omitting a secret field (user didn't change the sentinel).
        // merge_defaults should fill in the default and render the template.
        let mut schema = HashMap::new();
        schema.insert(
            "api_key".to_string(),
            InputFieldDef {
                field_type: "string".to_string(),
                name: None,
                description: None,
                required: false,
                secret: true,
                default: Some(json!("the-secret-value")),
                options: None,
                allow_custom: false,
                multiple: false,
                order: None,
            },
        );
        schema.insert(
            "env".to_string(),
            InputFieldDef {
                field_type: "string".to_string(),
                name: None,
                description: None,
                required: false,
                secret: false,
                default: Some(json!("staging")),
                options: None,
                allow_custom: false,
                multiple: false,
                order: None,
            },
        );

        // User provides env but omits api_key (secret sentinel was unchanged)
        let user_input = json!({"env": "production"});
        let context = json!({});
        let result = merge_defaults(&user_input, &schema, &context).unwrap();

        assert_eq!(result["env"], "production");
        assert_eq!(result["api_key"], "the-secret-value");
    }

    #[test]
    fn test_merge_defaults_array_default_for_multiple_field() {
        // multiple:true field with an array default — user omits it, default fills in verbatim.
        let mut schema = HashMap::new();
        schema.insert(
            "environments".to_string(),
            InputFieldDef {
                field_type: "string".to_string(),
                multiple: true,
                options: Some(vec!["dev".into(), "staging".into(), "prod".into()]),
                default: Some(json!(["dev", "staging"])),
                ..Default::default()
            },
        );

        let result = merge_defaults(&json!({}), &schema, &json!({})).unwrap();
        assert_eq!(result["environments"], json!(["dev", "staging"]));
        // Crucially: the value is an array, not a stringified one.
        assert!(result["environments"].is_array());
    }

    #[test]
    fn test_render_template_join_filter_on_array_input() {
        // The multi-select.yaml fixture relies on `{{ input.environments | join(sep=', ') }}`
        // rendering correctly when `input.environments` is a JSON array.
        let context = json!({
            "input": {
                "environments": ["dev", "staging"],
            }
        });
        let result =
            render_template("{{ input.environments | join(sep=', ') }}", &context).unwrap();
        assert_eq!(result, "dev, staging");
    }

    #[test]
    fn test_resolve_rerun_sentinels_array_passthrough_for_multiple_field() {
        // A plain (non-secret, non-connection) multiple-true field with an array value
        // must pass through resolve_rerun_sentinels unchanged.
        let mut schema = HashMap::new();
        schema.insert(
            "environments".to_string(),
            InputFieldDef {
                field_type: "string".to_string(),
                multiple: true,
                options: Some(vec!["dev".into(), "staging".into()]),
                ..Default::default()
            },
        );

        let incoming = json!({ "environments": ["dev", "staging"] });
        let source_raw_input = json!({ "environments": ["prod"] });

        let result = resolve_rerun_sentinels(&incoming, &source_raw_input, &schema).unwrap();
        // The incoming array wins — no sentinel was sent, so the source value is not consulted.
        assert_eq!(result["environments"], json!(["dev", "staging"]));
    }

    // --- resolve_connection_inputs tests ---

    use crate::models::workflow::{ConnectionDef, ConnectionPropertyDef, ConnectionTypeDef};

    fn make_ws_with_connection() -> WorkspaceConfig {
        let mut ws = WorkspaceConfig::new();
        ws.connection_types.insert(
            "postgres".to_string(),
            ConnectionTypeDef {
                properties: {
                    let mut props = HashMap::new();
                    props.insert(
                        "host".to_string(),
                        ConnectionPropertyDef {
                            property_type: "string".to_string(),
                            required: true,
                            default: None,
                            secret: false,
                        },
                    );
                    props.insert(
                        "port".to_string(),
                        ConnectionPropertyDef {
                            property_type: "integer".to_string(),
                            required: false,
                            default: Some(json!(5432)),
                            secret: false,
                        },
                    );
                    props
                },
            },
        );
        ws.connections.insert(
            "prod_db".to_string(),
            ConnectionDef {
                connection_type: Some("postgres".to_string()),
                shared: false,
                values: {
                    let mut v = HashMap::new();
                    v.insert("host".to_string(), json!("db.example.com"));
                    v.insert("port".to_string(), json!(5432));
                    v.insert("database".to_string(), json!("myapp"));
                    v
                },
            },
        );
        ws
    }

    /// Test lookup over several named workspaces. `unavailable` names are
    /// configured-but-unloaded (Lookup::Unavailable); everything else unknown.
    struct MultiWs {
        local: String,
        configs: HashMap<String, WorkspaceConfig>,
        unavailable: Vec<String>,
    }
    impl WorkspaceLookup for MultiWs {
        fn local_name(&self) -> &str {
            &self.local
        }
        fn get(&self, name: &str) -> Lookup<'_> {
            if let Some(c) = self.configs.get(name) {
                Lookup::Found(c)
            } else if self.unavailable.iter().any(|u| u == name) {
                Lookup::Unavailable
            } else {
                Lookup::Unknown
            }
        }
    }

    fn conn(type_name: Option<&str>, shared: bool, host: &str) -> ConnectionDef {
        ConnectionDef {
            connection_type: type_name.map(|s| s.to_string()),
            shared,
            values: HashMap::from([("host".to_string(), json!(host))]),
        }
    }

    fn empty_type() -> ConnectionTypeDef {
        ConnectionTypeDef {
            properties: HashMap::new(),
        }
    }

    /// caller: no types/connections. jobs: type `clickhouse`, connections
    /// `clickhouse-prod` (shared) and `private-ch` (not shared).
    /// infra: connection `ch-eu` with `type: jobs.clickhouse`, shared.
    fn three_workspaces() -> MultiWs {
        let caller = WorkspaceConfig::default();
        let mut jobs = WorkspaceConfig::default();
        jobs.connection_types
            .insert("clickhouse".to_string(), empty_type());
        jobs.connections.insert(
            "clickhouse-prod".to_string(),
            conn(Some("clickhouse"), true, "ch.jobs.internal"),
        );
        jobs.connections.insert(
            "private-ch".to_string(),
            conn(Some("clickhouse"), false, "ch.private.internal"),
        );
        let mut infra = WorkspaceConfig::default();
        infra.connections.insert(
            "ch-eu".to_string(),
            conn(Some("jobs.clickhouse"), true, "ch.eu.internal"),
        );
        MultiWs {
            local: "caller".to_string(),
            configs: HashMap::from([
                ("caller".to_string(), caller),
                ("jobs".to_string(), jobs),
                ("infra".to_string(), infra),
            ]),
            unavailable: vec!["broken".to_string()],
        }
    }

    fn schema_of(field_type: &str) -> HashMap<String, InputFieldDef> {
        HashMap::from([("ch".to_string(), field(field_type, false, None))])
    }

    // ── canonical_type_ref ──────────────────────────────────────────────

    #[test]
    fn test_canonical_bare_type_is_local() {
        let ws = three_workspaces();
        let ct = canonical_type_ref("clickhouse", "jobs", &ws).unwrap();
        assert_eq!(
            ct,
            CanonicalType {
                workspace: "jobs".into(),
                name: "clickhouse".into()
            }
        );
        assert_eq!(ct.to_string(), "jobs.clickhouse");
    }

    #[test]
    fn test_canonical_dotted_type_resolves_to_owner() {
        let ws = three_workspaces();
        let ct = canonical_type_ref("jobs.clickhouse", "caller", &ws).unwrap();
        assert_eq!(ct.workspace, "jobs");
        assert_eq!(ct.name, "clickhouse");
    }

    #[test]
    fn test_canonical_literal_local_key_wins_over_split() {
        // Library-flattened type `common.pg` is a literal local key.
        let mut ws = three_workspaces();
        ws.configs
            .get_mut("caller")
            .unwrap()
            .connection_types
            .insert("common.pg".to_string(), empty_type());
        let ct = canonical_type_ref("common.pg", "caller", &ws).unwrap();
        assert_eq!(
            ct,
            CanonicalType {
                workspace: "caller".into(),
                name: "common.pg".into()
            }
        );
    }

    #[test]
    fn test_canonical_unknown_prefix_is_opaque_local() {
        let ws = three_workspaces();
        let ct = canonical_type_ref("nope.thing", "caller", &ws).unwrap();
        assert_eq!(
            ct,
            CanonicalType {
                workspace: "caller".into(),
                name: "nope.thing".into()
            }
        );
    }

    #[test]
    fn test_canonical_known_ws_missing_type_is_error() {
        let ws = three_workspaces();
        let err = canonical_type_ref("jobs.mysql", "caller", &ws).unwrap_err();
        assert!(
            err.to_string().contains("has no connection type 'mysql'"),
            "{err}"
        );
    }

    #[test]
    fn test_canonical_unavailable_ws_is_error() {
        let ws = three_workspaces();
        let err = canonical_type_ref("broken.x", "caller", &ws).unwrap_err();
        assert!(err.to_string().contains("not available"), "{err}");
    }

    // ── resolve_connection_inputs (qualified refs) ─────────────────────

    #[test]
    fn test_resolve_qualified_shared_connection_from_owner() {
        let ws = three_workspaces();
        let out = resolve_connection_inputs(
            &json!({"ch": "jobs.clickhouse-prod"}),
            &schema_of("jobs.clickhouse"),
            &ws,
        )
        .unwrap();
        assert_eq!(out["ch"]["host"], "ch.jobs.internal");
    }

    #[test]
    fn test_resolve_qualified_unshared_connection_is_rejected() {
        let ws = three_workspaces();
        let err = resolve_connection_inputs(
            &json!({"ch": "jobs.private-ch"}),
            &schema_of("jobs.clickhouse"),
            &ws,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("is not shared"), "{err:#}");
    }

    #[test]
    fn test_resolve_two_hop_connection_declaring_foreign_type() {
        // infra.ch-eu declares `type: jobs.clickhouse` → canonical (jobs, clickhouse)
        let ws = three_workspaces();
        let out = resolve_connection_inputs(
            &json!({"ch": "infra.ch-eu"}),
            &schema_of("jobs.clickhouse"),
            &ws,
        )
        .unwrap();
        assert_eq!(out["ch"]["host"], "ch.eu.internal");
    }

    #[test]
    fn test_resolve_local_bare_type_rejects_foreign_connection() {
        // caller declares its OWN `clickhouse` type → (caller, clickhouse) ≠ (jobs, clickhouse)
        let mut ws = three_workspaces();
        ws.configs
            .get_mut("caller")
            .unwrap()
            .connection_types
            .insert("clickhouse".to_string(), empty_type());
        let err = resolve_connection_inputs(
            &json!({"ch": "jobs.clickhouse-prod"}),
            &schema_of("clickhouse"),
            &ws,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("expects type 'caller.clickhouse'"), "{msg}");
        assert!(
            msg.contains("the connection it names is type 'jobs.clickhouse'"),
            "{msg}"
        );
    }

    #[test]
    fn test_resolve_unknown_workspace_is_user_error() {
        let ws = three_workspaces();
        let err =
            resolve_connection_inputs(&json!({"ch": "nope.x"}), &schema_of("jobs.clickhouse"), &ws)
                .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("names an unknown workspace"), "{msg}");
        assert!(!msg.contains("nope"), "{msg}");
    }

    #[test]
    fn test_resolve_unavailable_workspace_is_distinct_error() {
        let ws = three_workspaces();
        let err = resolve_connection_inputs(
            &json!({"ch": "broken.x"}),
            &schema_of("jobs.clickhouse"),
            &ws,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not available"), "{msg}");
        assert!(!msg.contains("unknown workspace"), "{msg}");
    }

    #[test]
    fn test_resolve_local_connection_declaring_foreign_type_matches() {
        // caller's own `local-ch` says `type: jobs.clickhouse` → satisfies `type: jobs.clickhouse`
        let mut ws = three_workspaces();
        ws.configs.get_mut("caller").unwrap().connections.insert(
            "local-ch".to_string(),
            conn(Some("jobs.clickhouse"), false, "ch.local"),
        );
        let out = resolve_connection_inputs(
            &json!({"ch": "local-ch"}),
            &schema_of("jobs.clickhouse"),
            &ws,
        )
        .unwrap();
        assert_eq!(out["ch"]["host"], "ch.local");
    }

    #[test]
    fn test_resolve_untyped_shared_connection_matches_any_type() {
        let mut ws = three_workspaces();
        ws.configs
            .get_mut("jobs")
            .unwrap()
            .connections
            .insert("loose".to_string(), conn(None, true, "loose.host"));
        let out = resolve_connection_inputs(
            &json!({"ch": "jobs.loose"}),
            &schema_of("jobs.clickhouse"),
            &ws,
        )
        .unwrap();
        assert_eq!(out["ch"]["host"], "loose.host");
    }

    #[test]
    fn test_resolve_foreign_typed_connection_gets_type_defaults_and_is_checked() {
        let mut ws = three_workspaces();
        // jobs.clickhouse gains a defaulted `port` and a required `host`.
        let type_def = ConnectionTypeDef {
            properties: HashMap::from([
                (
                    "port".to_string(),
                    crate::models::workflow::ConnectionPropertyDef {
                        property_type: "integer".into(),
                        required: false,
                        default: Some(json!(8443)),
                        secret: false,
                    },
                ),
                (
                    "host".to_string(),
                    crate::models::workflow::ConnectionPropertyDef {
                        property_type: "string".into(),
                        required: true,
                        default: None,
                        secret: false,
                    },
                ),
            ]),
        };
        ws.configs
            .get_mut("jobs")
            .unwrap()
            .connection_types
            .insert("clickhouse".to_string(), type_def);
        // Two-hop infra.ch-eu: gets port default applied at resolution.
        let out = resolve_connection_inputs(
            &json!({"ch": "infra.ch-eu"}),
            &schema_of("jobs.clickhouse"),
            &ws,
        )
        .unwrap();
        assert_eq!(out["ch"]["port"], 8443);
        // A foreign-typed connection missing a required field is rejected.
        ws.configs.get_mut("infra").unwrap().connections.insert(
            "bad".to_string(),
            ConnectionDef {
                connection_type: Some("jobs.clickhouse".into()),
                shared: true,
                values: HashMap::new(),
            },
        );
        let err = resolve_connection_inputs(
            &json!({"ch": "infra.bad"}),
            &schema_of("jobs.clickhouse"),
            &ws,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("missing required field 'host'"),
            "{err:#}"
        );
    }

    #[test]
    fn test_resolve_opaque_dotted_type_string_compare_compat() {
        // Pre-existing configs: input and connection both say `type: foo.bar`,
        // no such type and no workspace `foo`. Must keep working.
        let mut ws = three_workspaces();
        ws.configs.get_mut("caller").unwrap().connections.insert(
            "legacy".to_string(),
            conn(Some("foo.bar"), false, "legacy.host"),
        );
        let out = resolve_connection_inputs(&json!({"ch": "legacy"}), &schema_of("foo.bar"), &ws)
            .unwrap();
        assert_eq!(out["ch"]["host"], "legacy.host");
    }

    #[test]
    fn test_single_workspace_rejects_qualified_refs_with_server_hint() {
        let ws = make_ws_with_connection();
        let single = SingleWorkspace {
            name: "local",
            config: &ws,
        };
        let err = resolve_connection_inputs(
            &json!({"db": "other.prod_db"}),
            &{
                let mut s = HashMap::new();
                s.insert("db".to_string(), field("postgres", false, None));
                s
            },
            &single,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("require a server"), "{err:#}");
    }

    // ── prepare_action_input_cross (provenance-aware two-pass) ─────────

    #[test]
    fn test_cross_caller_supplied_bare_name_prefers_caller_then_shared_owner() {
        let mut ws = three_workspaces();
        // Owner action schema (written in jobs): ch: type clickhouse, default private-ch
        let mut schema = HashMap::new();
        schema.insert(
            "ch".to_string(),
            field("clickhouse", false, Some(json!("private-ch"))),
        );
        // (1) caller supplies shared owner name bare → falls back to owner, ok
        let out = prepare_action_input_cross(
            &json!({"ch": "clickhouse-prod"}),
            &schema,
            &ws,
            "caller",
            "jobs",
        )
        .unwrap();
        assert_eq!(out["ch"]["host"], "ch.jobs.internal");
        // (2) caller supplies UNSHARED owner name bare → rejected
        let err = prepare_action_input_cross(
            &json!({"ch": "private-ch"}),
            &schema,
            &ws,
            "caller",
            "jobs",
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("exists but is not shared"), "{msg}");
        assert!(!msg.contains("private-ch"), "{msg}");
        // (3) caller-local bare name wins over an owner name of the same spelling
        ws.configs.get_mut("caller").unwrap().connections.insert(
            "clickhouse-prod".to_string(),
            conn(Some("jobs.clickhouse"), false, "ch.caller.local"),
        );
        let out = prepare_action_input_cross(
            &json!({"ch": "clickhouse-prod"}),
            &schema,
            &ws,
            "caller",
            "jobs",
        )
        .unwrap();
        assert_eq!(out["ch"]["host"], "ch.caller.local");
    }

    #[test]
    fn test_cross_owner_default_resolves_ungated_in_owner() {
        let ws = three_workspaces();
        let mut schema = HashMap::new();
        schema.insert(
            "ch".to_string(),
            field("clickhouse", false, Some(json!("private-ch"))),
        );
        // Caller supplies nothing → owner's default `private-ch` (unshared) resolves.
        let out = prepare_action_input_cross(&json!({}), &schema, &ws, "caller", "jobs").unwrap();
        assert_eq!(out["ch"]["host"], "ch.private.internal");
    }

    #[test]
    fn test_cross_caller_value_is_not_rendered_against_owner_secrets() {
        let mut ws = three_workspaces();
        ws.configs
            .get_mut("jobs")
            .unwrap()
            .secrets
            .insert("TOKEN".to_string(), json!("owner-secret"));

        let mut schema = HashMap::new();
        schema.insert("ch".to_string(), field("clickhouse", false, None));
        schema.insert("note".to_string(), field("string", false, None));

        let out = prepare_action_input_cross(
            &json!({"ch": "clickhouse-prod", "note": "{{ secret.TOKEN }}"}),
            &schema,
            &ws,
            "caller",
            "jobs",
        )
        .unwrap();

        // Caller-supplied "note" must pass through verbatim, never rendered
        // against the owner's secrets.
        assert_eq!(out["note"], "{{ secret.TOKEN }}");
        assert_eq!(out["ch"]["host"], "ch.jobs.internal");
    }

    /// Git-refs spec § 7.2: claim decides withholding by ORIGIN. Each phase
    /// of `prepare_action_input_roles` tags its errors with the bucket it
    /// serves — the caller pass `Caller`, the defaults merge and the owner
    /// pass `ActionDefault`.
    #[test]
    fn test_cross_prepare_errors_carry_provenance_bucket() {
        let mut ws = three_workspaces();
        ws.configs
            .get_mut("jobs")
            .unwrap()
            .secrets
            .insert("TOKEN".to_string(), json!("owner-secret"));
        let bucket_of = |input: serde_json::Value, schema: &HashMap<String, InputFieldDef>| {
            let roles = RoleScope {
                caller: RoleConfig {
                    workspace: "caller",
                    config: &ws.configs["caller"],
                },
                action_owner: Some(RoleConfig {
                    workspace: "jobs",
                    config: &ws.configs["jobs"],
                }),
                task_owner: None,
                others: &ws,
            };
            let err = prepare_action_input_roles(&input, schema, &roles).unwrap_err();
            (
                err.downcast_ref::<ProvenanceError>().map(|p| p.bucket),
                format!("{err:#}"),
            )
        };

        // Caller supplies an UNSHARED owner connection bare → Caller.
        let schema = HashMap::from([(
            "ch".to_string(),
            field("clickhouse", false, Some(json!("private-ch"))),
        )]);
        let (bucket, msg) = bucket_of(json!({"ch": "private-ch"}), &schema);
        assert_eq!(bucket, Some(ProvenanceBucket::Caller), "{msg}");
        assert!(msg.contains("is not shared"), "{msg}");

        // Owner default that fails to render (defaults merge) → ActionDefault.
        // Tera's raw text quotes the owner's secret; the chain never does.
        const TPL: &str = "{{ 1 | round(method=secret.TOKEN) }}";
        assert!(
            crate::template_error::raw_detail_contains(
                TPL,
                &json!({"secret": {"TOKEN": "owner-secret"}}),
                "owner-secret"
            ),
            "fixture must leak through Tera's raw text, else this test is vacuous"
        );
        let schema =
            HashMap::from([("note".to_string(), field("string", false, Some(json!(TPL))))]);
        let (bucket, msg) = bucket_of(json!({}), &schema);
        assert_eq!(bucket, Some(ProvenanceBucket::ActionDefault), "{msg}");
        assert!(
            msg.contains("Failed to merge action input defaults"),
            "{msg}"
        );
        assert!(!msg.contains("owner-secret"), "{msg}");

        // Owner default naming a connection the owner lacks (owner pass) →
        // ActionDefault.
        let schema = HashMap::from([(
            "ch".to_string(),
            field("clickhouse", false, Some(json!("missing-ch"))),
        )]);
        let (bucket, msg) = bucket_of(json!({}), &schema);
        assert_eq!(bucket, Some(ProvenanceBucket::ActionDefault), "{msg}");
        assert!(!msg.contains("missing-ch"), "{msg}");
        assert!(msg.contains("Input field 'ch'"), "{msg}");
    }

    #[test]
    fn test_prepare_action_input_local_unchanged() {
        let ws = make_ws_with_connection();
        let single = SingleWorkspace {
            name: "local",
            config: &ws,
        };
        let mut schema = HashMap::new();
        schema.insert(
            "db".to_string(),
            field("postgres", false, Some(json!("prod_db"))),
        );
        let out = prepare_action_input(&json!({}), &schema, &single).unwrap();
        assert_eq!(out["db"]["host"], "db.example.com");
    }

    #[test]
    fn test_resolve_connection_inputs_valid() {
        let ws = make_ws_with_connection();
        let input = json!({"db": "prod_db", "env": "production"});
        let mut schema = HashMap::new();
        schema.insert("db".to_string(), field("postgres", false, None));
        schema.insert("env".to_string(), field("string", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        // db should be resolved to the connection's values
        assert_eq!(result["db"]["host"], "db.example.com");
        assert_eq!(result["db"]["port"], 5432);
        assert_eq!(result["db"]["database"], "myapp");
        // env should pass through unchanged
        assert_eq!(result["env"], "production");
    }

    #[test]
    fn rendered_connection_name_never_in_error_chain() {
        // (a) the name does not resolve
        let ws = make_ws_with_connection();
        let mut schema = HashMap::new();
        schema.insert("db".to_string(), field("postgres", false, None));
        let err = resolve_connection_inputs(
            &json!({"db": "CONNCANARY"}),
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("CONNCANARY"), "{text}");
        assert!(
            text.contains("Input field 'db': no connection with that name exists"),
            "{text}"
        );

        // (b) resolves to a foreign-typed connection missing a required field
        let mut multi = three_workspaces();
        multi
            .configs
            .get_mut("jobs")
            .unwrap()
            .connection_types
            .insert(
                "clickhouse".to_string(),
                ConnectionTypeDef {
                    properties: HashMap::from([(
                        "host".to_string(),
                        crate::models::workflow::ConnectionPropertyDef {
                            property_type: "string".into(),
                            required: true,
                            default: None,
                            secret: false,
                        },
                    )]),
                },
            );
        multi.configs.get_mut("infra").unwrap().connections.insert(
            "CONNCANARY".to_string(),
            ConnectionDef {
                connection_type: Some("jobs.clickhouse".into()),
                shared: true,
                values: HashMap::new(),
            },
        );
        let err = resolve_connection_inputs(
            &json!({"ch": "infra.CONNCANARY"}),
            &schema_of("jobs.clickhouse"),
            &multi,
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("CONNCANARY"), "{text}");
        assert!(
            text.contains("input field 'ch' is missing required field 'host'"),
            "{text}"
        );

        // (c) resolves to a connection of the wrong type
        let mut ws = make_ws_with_connection();
        ws.connection_types.insert(
            "redis".to_string(),
            ConnectionTypeDef {
                properties: HashMap::new(),
            },
        );
        let prod = ws.connections["prod_db"].clone();
        ws.connections.insert("CONNCANARY".to_string(), prod);
        let mut schema = HashMap::new();
        schema.insert("cache".to_string(), field("redis", false, None));
        let err = resolve_connection_inputs(
            &json!({"cache": "CONNCANARY"}),
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("CONNCANARY"), "{text}");
        assert!(text.contains("Input field 'cache' expects type"), "{text}");
    }

    #[test]
    fn every_connection_ref_error_kind_is_value_free_in_the_full_chain() {
        let mut multi = three_workspaces();
        multi.configs.get_mut("jobs").unwrap().connections.insert(
            "CONNCANARY".to_string(),
            conn(Some("clickhouse"), false, "x"),
        );
        let cases = [
            ("jobs.CONNCANARY", "exists but is not shared"),
            ("jobs.CONNCANARYZ", "no connection with that name exists"),
            ("CONNCANARYWS.x", "names an unknown workspace"),
            ("broken.CONNCANARY", "is not available"),
        ];
        for (reference, expected) in cases {
            let err = resolve_connection_inputs(
                &json!({"ch": reference}),
                &schema_of("jobs.clickhouse"),
                &multi,
            )
            .unwrap_err();
            let text = format!("{err:#}");
            assert!(!text.contains("CONNCANARY"), "{reference}: {text}");
            assert!(text.contains("Input field 'ch'"), "{reference}: {text}");
            assert!(text.contains(expected), "{reference}: {text}");
        }
        // Offline cross-workspace reference.
        let ws = make_ws_with_connection();
        let err = resolve_connection_inputs(
            &json!({"db": "CONNCANARYWS.x"}),
            &HashMap::from([("db".to_string(), field("postgres", false, None))]),
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("CONNCANARY"), "{text}");
        assert!(text.contains("Input field 'db'"), "{text}");
    }

    #[test]
    fn foreign_typed_connection_empty_value_and_unknown_field_use_field_label() {
        let mut multi = three_workspaces();
        multi
            .configs
            .get_mut("jobs")
            .unwrap()
            .connection_types
            .insert(
                "clickhouse".to_string(),
                ConnectionTypeDef {
                    properties: HashMap::from([(
                        "host".to_string(),
                        crate::models::workflow::ConnectionPropertyDef {
                            property_type: "string".into(),
                            required: false,
                            default: None,
                            secret: false,
                        },
                    )]),
                },
            );
        multi.configs.get_mut("infra").unwrap().connections.insert(
            "CONNCANARY".to_string(),
            ConnectionDef {
                connection_type: Some("jobs.clickhouse".into()),
                shared: true,
                values: HashMap::from([("host".to_string(), json!(""))]),
            },
        );
        let err = resolve_connection_inputs(
            &json!({"ch": "infra.CONNCANARY"}),
            &schema_of("jobs.clickhouse"),
            &multi,
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("CONNCANARY"), "{text}");
        assert!(
            text.contains("input field 'ch' field 'host' has an empty value"),
            "{text}"
        );

        // Unknown field: a warning, labelled by the input field.
        let type_def = ConnectionTypeDef {
            properties: HashMap::new(),
        };
        let warnings = crate::validation::check_connection_values(
            "input field 'ch'",
            &HashMap::from([("extra".to_string(), json!("v"))]),
            "jobs.clickhouse",
            &type_def,
        )
        .unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("input field 'ch'"), "{warnings:?}");
        assert!(!warnings[0].contains("CONNCANARY"), "{warnings:?}");
    }

    #[test]
    fn looks_templated_recognises_all_three_markers() {
        assert!(looks_templated("{{ x }}"));
        assert!(looks_templated("{% if x %}a{% endif %}"));
        assert!(looks_templated("{# c #}a"));
        assert!(!looks_templated("plain"));
    }

    #[test]
    fn test_resolve_connection_inputs_missing_connection() {
        let ws = make_ws_with_connection();
        let input = json!({"db": "nonexistent"});
        let mut schema = HashMap::new();
        schema.insert("db".to_string(), field("postgres", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        );
        assert!(result.is_err());
        let err = format!("{:#}", result.unwrap_err());
        assert!(!err.contains("nonexistent"), "{err}");
        assert!(err.contains("no connection with that name exists"), "{err}");
    }

    #[test]
    fn test_resolve_connection_inputs_type_mismatch() {
        let mut ws = make_ws_with_connection();
        ws.connection_types.insert(
            "redis".to_string(),
            ConnectionTypeDef {
                properties: HashMap::new(),
            },
        );
        // prod_db is type: postgres, but schema expects redis
        let input = json!({"cache": "prod_db"});
        let mut schema = HashMap::new();
        schema.insert("cache".to_string(), field("redis", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        );
        assert!(result.is_err());
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("expects type") && err.contains("redis"));
        assert!(
            err.contains("the connection it names is type") && err.contains("postgres"),
            "{err}"
        );
    }

    #[test]
    fn test_resolve_connection_inputs_primitives_passthrough() {
        let ws = WorkspaceConfig::new();
        let input = json!({"name": "alice", "count": 5});
        let mut schema = HashMap::new();
        schema.insert("name".to_string(), field("string", false, None));
        schema.insert("count".to_string(), field("integer", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert_eq!(result["name"], "alice");
        assert_eq!(result["count"], 5);
    }

    #[test]
    fn test_resolve_connection_inputs_text_type_is_primitive() {
        let ws = WorkspaceConfig::new();
        let input = json!({"query": "SELECT *\nFROM users\nWHERE active = true"});
        let mut schema = HashMap::new();
        schema.insert("query".to_string(), field("text", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert_eq!(result["query"], "SELECT *\nFROM users\nWHERE active = true");
    }

    #[test]
    fn test_resolve_connection_inputs_empty_input() {
        let ws = make_ws_with_connection();
        let input = json!({});
        let mut schema = HashMap::new();
        schema.insert("db".to_string(), field("postgres", false, None));

        // Missing field should be skipped (not an error)
        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert!(result.get("db").is_none());
    }

    #[test]
    fn test_resolve_connection_inputs_object_passthrough() {
        let ws = make_ws_with_connection();
        // Already an object (inline connection data) — should pass through
        let input = json!({"db": {"host": "inline.example.com", "port": 5433}});
        let mut schema = HashMap::new();
        schema.insert("db".to_string(), field("postgres", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert_eq!(result["db"]["host"], "inline.example.com");
        assert_eq!(result["db"]["port"], 5433);
    }

    #[test]
    fn test_render_input_map_preserves_connection_object() {
        // When a step input template references a connection object (e.g. {{ input.db }}),
        // Tera renders it as a JSON string. render_input_map should parse it back to
        // preserve the structured value, so downstream action spec templates can access
        // nested fields like {{ input.db.host }}.
        let mut input_map = HashMap::new();
        input_map.insert("db".to_string(), json!("{{ input.db }}"));
        input_map.insert("env".to_string(), json!("{{ input.env }}"));

        let context = json!({
            "input": {
                "db": {
                    "host": "db.example.com",
                    "port": 5432,
                    "database": "myapp"
                },
                "env": "production"
            }
        });

        let result = render_input_map(&input_map, &context).unwrap();
        // Connection object should be preserved as a structured value
        assert!(
            result["db"].is_object(),
            "db should be an object, got: {}",
            result["db"]
        );
        assert_eq!(result["db"]["host"], "db.example.com");
        assert_eq!(result["db"]["port"], 5432);
        assert_eq!(result["db"]["database"], "myapp");
        // Simple string should stay as string
        assert!(result["env"].is_string());
        assert_eq!(result["env"], "production");
    }

    #[test]
    fn test_render_input_map_preserves_array() {
        let mut input_map = HashMap::new();
        input_map.insert("tags".to_string(), json!("{{ input.tags }}"));

        let context = json!({
            "input": {
                "tags": ["web", "backend"]
            }
        });

        let result = render_input_map(&input_map, &context).unwrap();
        assert!(
            result["tags"].is_array(),
            "tags should be an array, got: {}",
            result["tags"]
        );
    }

    #[test]
    fn test_render_input_map_string_starting_with_brace_stays_string() {
        // A rendered string that starts with '{' but isn't valid JSON should stay as string
        let mut input_map = HashMap::new();
        input_map.insert("msg".to_string(), json!("{prefix} {{ input.name }}"));

        let context = json!({
            "input": {
                "name": "alice"
            }
        });

        let result = render_input_map(&input_map, &context).unwrap();
        assert!(result["msg"].is_string());
        assert_eq!(result["msg"], "{prefix} alice");
    }

    #[test]
    fn test_render_input_map_connection_then_action_spec() {
        // Full chain: resolved connection in job input → step input template → action spec context
        // Step 1: Simulate job input with resolved connection
        let job_input = json!({
            "db": {
                "host": "db.example.com",
                "port": 5432,
                "database": "myapp"
            },
            "env": "production"
        });

        // Step 2: Render step input template (flow_step.input)
        let mut step_input = HashMap::new();
        step_input.insert("db".to_string(), json!("{{ input.db }}"));
        step_input.insert("env".to_string(), json!("{{ input.env }}"));

        let step_context = json!({ "input": job_input });
        let rendered_step_input = render_input_map(&step_input, &step_context).unwrap();

        // Step 3: Build action spec context from rendered step input
        let spec_context = json!({ "input": rendered_step_input });

        // Step 4: Action cmd template can access nested fields
        let cmd = render_template(
            "migrate --host {{ input.db.host }} --port {{ input.db.port }} --env {{ input.env }}",
            &spec_context,
        )
        .unwrap();
        assert_eq!(
            cmd,
            "migrate --host db.example.com --port 5432 --env production"
        );
    }

    #[test]
    fn test_resolve_connection_inputs_non_string_non_object_value() {
        // Passing a number/boolean/array as connection input should error
        let ws = make_ws_with_connection();
        let input = json!({"db": 42});
        let mut schema = HashMap::new();
        schema.insert("db".to_string(), field("postgres", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        );
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("expects a connection name"));
    }

    /// H1 regression: the "expects a connection name" bail must print only
    /// the JSON type name, never the value. A connection-typed field can be
    /// filled by an owner action DEFAULT that rendered a `{{ secret.* }}`
    /// template into a real secret (e.g. a default of `["{{ secret.TOKEN
    /// }}"]`), so printing the value here would leak the secret into a
    /// message that `redact_secrets_in_str`'s exact-string scrub might not
    /// fully cover once JSON-escaped (see `workspace_set.rs`).
    #[test]
    fn test_resolve_connection_inputs_array_value_error_omits_value() {
        let ws = make_ws_with_connection();
        let secret = "s3cr3t-token-value";
        let input = json!({"db": [secret]});
        let mut schema = HashMap::new();
        schema.insert("db".to_string(), field("postgres", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        );
        let err = result.unwrap_err().to_string();
        assert!(err.contains("expects a connection name"));
        assert!(err.contains("array"), "{err}");
        assert!(!err.contains(secret), "{err}");
    }

    #[test]
    fn test_resolve_connection_inputs_mixed_primitive_and_connection() {
        let ws = make_ws_with_connection();
        let input = json!({"db": "prod_db", "env": "production", "retries": 3, "debug": false});
        let mut schema = HashMap::new();
        schema.insert("db".to_string(), field("postgres", false, None));
        schema.insert("env".to_string(), field("string", false, None));
        schema.insert("retries".to_string(), field("integer", false, None));
        schema.insert("debug".to_string(), field("boolean", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert!(result["db"].is_object());
        assert_eq!(result["db"]["host"], "db.example.com");
        assert_eq!(result["env"], "production");
        assert_eq!(result["retries"], 3);
        assert_eq!(result["debug"], false);
    }

    #[test]
    fn test_resolve_connection_inputs_date_datetime_are_primitives() {
        let ws = WorkspaceConfig::new();
        let input = json!({"start": "2024-01-01", "ts": "2024-01-01T00:00:00Z"});
        let mut schema = HashMap::new();
        schema.insert("start".to_string(), field("date", false, None));
        schema.insert("ts".to_string(), field("datetime", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert_eq!(result["start"], "2024-01-01");
        assert_eq!(result["ts"], "2024-01-01T00:00:00Z");
    }

    #[test]
    fn test_resolve_connection_inputs_number_primitive_passthrough() {
        let ws = WorkspaceConfig::new();
        let input = json!({"ratio": 0.75});
        let mut schema = HashMap::new();
        schema.insert("ratio".to_string(), field("number", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert_eq!(result["ratio"], 0.75);
    }

    #[test]
    fn test_resolve_connection_inputs_field_not_in_schema_passes_through() {
        // Fields not present in the schema should be left in the output untouched.
        let ws = make_ws_with_connection();
        let input = json!({"extra_field": "some-value", "count": 99});
        let schema = HashMap::new();

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert_eq!(result["extra_field"], "some-value");
        assert_eq!(result["count"], 99);
    }

    #[test]
    fn test_resolve_connection_inputs_null_input_treated_as_empty() {
        let ws = make_ws_with_connection();
        let mut schema = HashMap::new();
        schema.insert("db".to_string(), field("postgres", false, None));

        // null input is treated as empty object — missing field is silently skipped
        let result = resolve_connection_inputs(
            &json!(null),
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert!(result.get("db").is_none());
        assert_eq!(result, json!({}));
    }

    #[test]
    fn test_resolve_connection_inputs_boolean_value_for_connection_field_errors() {
        let ws = make_ws_with_connection();
        let input = json!({"db": true});
        let mut schema = HashMap::new();
        schema.insert("db".to_string(), field("postgres", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        );
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("expects a connection name"));
    }

    #[test]
    fn test_resolve_connection_inputs_multiple_connection_fields() {
        let mut ws = WorkspaceConfig::new();
        ws.connections.insert(
            "primary_db".to_string(),
            ConnectionDef {
                connection_type: None,
                shared: false,
                values: {
                    let mut v = HashMap::new();
                    v.insert("host".to_string(), json!("primary.example.com"));
                    v
                },
            },
        );
        ws.connections.insert(
            "replica_db".to_string(),
            ConnectionDef {
                connection_type: None,
                shared: false,
                values: {
                    let mut v = HashMap::new();
                    v.insert("host".to_string(), json!("replica.example.com"));
                    v
                },
            },
        );

        let input = json!({"primary": "primary_db", "replica": "replica_db"});
        let mut schema = HashMap::new();
        schema.insert("primary".to_string(), field("postgres", false, None));
        schema.insert("replica".to_string(), field("postgres", false, None));

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert_eq!(result["primary"]["host"], "primary.example.com");
        assert_eq!(result["replica"]["host"], "replica.example.com");
    }

    #[test]
    fn test_resolve_connection_inputs_empty_schema_passes_input_through() {
        let ws = WorkspaceConfig::new();
        let input = json!({"key": "value", "count": 5});
        let schema = HashMap::new();

        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert_eq!(result["key"], "value");
        assert_eq!(result["count"], 5);
    }

    #[test]
    fn test_resolve_connection_inputs_untyped_connection() {
        let mut ws = WorkspaceConfig::new();
        ws.connection_types.insert(
            "custom".to_string(),
            ConnectionTypeDef {
                properties: HashMap::new(),
            },
        );
        ws.connections.insert(
            "my_api".to_string(),
            ConnectionDef {
                connection_type: None, // untyped
                shared: false,
                values: {
                    let mut v = HashMap::new();
                    v.insert("url".to_string(), json!("https://api.example.com"));
                    v
                },
            },
        );

        let input = json!({"api": "my_api"});
        let mut schema = HashMap::new();
        schema.insert("api".to_string(), field("custom", false, None));

        // Untyped connection: no type mismatch check, just resolve
        let result = resolve_connection_inputs(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();
        assert_eq!(result["api"]["url"], "https://api.example.com");
    }

    // --- render_value_deep tests ---

    #[test]
    fn test_render_value_deep_string_with_template() {
        let value = json!("Hello {{ name }}");
        let context = json!({"name": "World"});
        let result = render_value_deep(&value, &context).unwrap();
        assert_eq!(result, json!("Hello World"));
    }

    #[test]
    fn test_render_value_deep_string_without_template() {
        let value = json!("plain text");
        let context = json!({});
        let result = render_value_deep(&value, &context).unwrap();
        assert_eq!(result, json!("plain text"));
    }

    #[test]
    fn test_render_value_deep_object_with_nested_templates() {
        let value = json!({
            "host": "{{ secret.db.host }}",
            "port": 8443,
            "nested": {
                "url": "https://{{ secret.db.host }}:8443"
            }
        });
        let context = json!({"secret": {"db": {"host": "clickhouse.example.com"}}});
        let result = render_value_deep(&value, &context).unwrap();
        assert_eq!(result["host"], "clickhouse.example.com");
        assert_eq!(result["port"], 8443);
        assert_eq!(
            result["nested"]["url"],
            "https://clickhouse.example.com:8443"
        );
    }

    #[test]
    fn test_render_value_deep_array_with_templates() {
        let value = json!(["{{ name }}", "plain", 42]);
        let context = json!({"name": "alice"});
        let result = render_value_deep(&value, &context).unwrap();
        assert_eq!(result, json!(["alice", "plain", 42]));
    }

    #[test]
    fn test_render_value_deep_primitives_passthrough() {
        let context = json!({});
        assert_eq!(render_value_deep(&json!(42), &context).unwrap(), json!(42));
        assert_eq!(
            render_value_deep(&json!(true), &context).unwrap(),
            json!(true)
        );
        assert_eq!(
            render_value_deep(&json!(null), &context).unwrap(),
            json!(null)
        );
        assert_eq!(
            render_value_deep(&json!(2.72), &context).unwrap(),
            json!(2.72)
        );
    }

    #[test]
    fn test_render_value_deep_error_propagates() {
        let value = json!({"key": "{{ missing.var }}"});
        let context = json!({});
        let result = render_value_deep(&value, &context);
        assert!(result.is_err());
    }

    /// Spec 2026-10-06 § 3.3 + R24: a failing nested template is located by
    /// array indices only — never by an object key (author text: an action
    /// manifest's keys are arbitrary), its template text or a value. The
    /// caller's context names the root (`manifest`, `args`, the field).
    #[test]
    fn deep_render_errors_never_name_object_keys_or_the_template() {
        const SRC: &str = "src-canary-path-3c";
        const KEY: &str = "keycanary-9z";
        let ctx = json!({"secret": {"X": "deep-secret"}});
        let tpl = format!("{{{{ secret.X | upper | int }}}} {SRC}");
        assert!(
            crate::template_error::raw_detail_contains(&tpl, &ctx, "DEEP-SECRET"),
            "fixture must leak through Tera's raw text, else this test is vacuous"
        );
        let forbidden = [
            SRC,
            KEY,
            "deep-secret",
            "DEEP-SECRET",
            "secret.X",
            "containers",
            "app.kubernetes.io",
        ];
        type Render = fn(&serde_json::Value, &serde_json::Value) -> Result<serde_json::Value>;
        let in_object = [
            json!({"spec": {"containers": [{"name": "ok"}, {KEY: tpl}]}}),
            json!({"metadata": {"labels": {"app.kubernetes.io/name": tpl}}}),
            json!({KEY: ["ok", tpl]}),
            json!({KEY: tpl}),
            json!(tpl),
        ];
        for render in [render_json_strings as Render, render_value_deep as Render] {
            for v in &in_object {
                let err = render(v, &ctx).unwrap_err();
                let text = format!("{err:#}");
                assert!(
                    text.contains("Failed to render a template in this value"),
                    "{text}"
                );
                assert!(!text.contains("at `"), "{text}");
                let all = format!("{text} {err:?}");
                for needle in forbidden {
                    assert!(!all.contains(needle), "{needle}: {all}");
                }
            }
            for (v, at) in [
                (json!(["a", tpl]), "[1]"),
                (json!([["a"], ["b", tpl]]), "[1][1]"),
            ] {
                let err = render(&v, &ctx).unwrap_err();
                let text = format!("{err:#}");
                assert!(
                    text.contains(&format!("Failed to render the template at `{at}`")),
                    "{text}"
                );
                let all = format!("{text} {err:?}");
                for needle in forbidden {
                    assert!(!all.contains(needle), "{needle}: {all}");
                }
            }
        }
    }

    /// R24 through an action default: an object default's key is never
    /// echoed; the chain names the input field (schema config) only.
    #[test]
    fn merge_action_defaults_error_never_names_an_object_default_key() {
        const KEY: &str = "keycanary-9z";
        let mut schema = HashMap::new();
        schema.insert(
            "conn".to_string(),
            field(
                "object",
                false,
                Some(json!({"nested": {KEY: "{{ secret.X | upper | int }}"}})),
            ),
        );
        let ctx = json!({"secret": {"X": "deep-secret"}});
        let err = merge_action_defaults(&json!({}), &schema, &ctx).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("Failed to merge action input defaults"),
            "{text}"
        );
        assert!(text.contains("input field 'conn'"), "{text}");
        assert!(
            text.contains("Failed to render a template in this value"),
            "{text}"
        );
        let all = format!("{text} {err:?}");
        for needle in [KEY, "nested", "deep-secret", "DEEP-SECRET"] {
            assert!(!all.contains(needle), "{needle}: {all}");
        }
    }

    // --- merge_action_defaults tests ---

    #[test]
    fn test_merge_action_defaults_object_default_with_templates() {
        let rendered_input = json!({"sql": "SELECT 1"});
        let mut schema = HashMap::new();
        schema.insert(
            "clickhouse".to_string(),
            field(
                "object",
                false,
                Some(json!({
                    "host": "{{ secret.clickhouse.host }}",
                    "port": 8443
                })),
            ),
        );
        schema.insert("sql".to_string(), field("string", true, None));

        let context = json!({"secret": {"clickhouse": {"host": "ch.example.com"}}});
        let result = merge_action_defaults(&rendered_input, &schema, &context).unwrap();
        assert_eq!(result["sql"], "SELECT 1");
        assert_eq!(result["clickhouse"]["host"], "ch.example.com");
        assert_eq!(result["clickhouse"]["port"], 8443);
    }

    #[test]
    fn test_merge_action_defaults_user_value_takes_precedence() {
        let rendered_input = json!({"clickhouse": {"host": "custom.host", "port": 9000}});
        let mut schema = HashMap::new();
        schema.insert(
            "clickhouse".to_string(),
            field(
                "object",
                false,
                Some(json!({
                    "host": "{{ secret.clickhouse.host }}",
                    "port": 8443
                })),
            ),
        );

        let context = json!({"secret": {"clickhouse": {"host": "ch.example.com"}}});
        let result = merge_action_defaults(&rendered_input, &schema, &context).unwrap();
        // User-provided value should win
        assert_eq!(result["clickhouse"]["host"], "custom.host");
        assert_eq!(result["clickhouse"]["port"], 9000);
    }

    #[test]
    fn test_merge_action_defaults_plain_string_default() {
        let rendered_input = json!({});
        let mut schema = HashMap::new();
        schema.insert(
            "env".to_string(),
            field("string", false, Some(json!("staging"))),
        );

        let context = json!({});
        let result = merge_action_defaults(&rendered_input, &schema, &context).unwrap();
        assert_eq!(result["env"], "staging");
    }

    #[test]
    fn test_merge_action_defaults_empty_schema_noop() {
        let rendered_input = json!({"key": "value"});
        let schema = HashMap::new();
        let context = json!({});
        let result = merge_action_defaults(&rendered_input, &schema, &context).unwrap();
        assert_eq!(result, json!({"key": "value"}));
    }

    #[test]
    fn test_merge_action_defaults_does_not_rerender_caller_values() {
        let mut schema = HashMap::new();
        schema.insert(
            "a".to_string(),
            field("string", false, Some(json!("{{ secret.x }}"))),
        );
        schema.insert("b".to_string(), field("string", false, None));

        let context = json!({"secret": {"x": "OWNER_SECRET", "y": "OTHER"}});
        let rendered_input = json!({"b": "{{ secret.y }}"});
        let result = merge_action_defaults(&rendered_input, &schema, &context).unwrap();

        // "a" was filled from the schema default → rendered.
        assert_eq!(result["a"], "OWNER_SECRET");
        // "b" was caller-supplied → passed through verbatim, NOT re-rendered.
        assert_eq!(result["b"], "{{ secret.y }}");
    }

    #[test]
    fn test_merge_action_defaults_deeply_nested_templates() {
        let rendered_input = json!({});
        let mut schema = HashMap::new();
        schema.insert(
            "config".to_string(),
            field(
                "object",
                false,
                Some(json!({
                    "level1": {
                        "level2": {
                            "value": "{{ secret.deep }}"
                        }
                    }
                })),
            ),
        );

        let context = json!({"secret": {"deep": "resolved"}});
        let result = merge_action_defaults(&rendered_input, &schema, &context).unwrap();
        assert_eq!(result["config"]["level1"]["level2"]["value"], "resolved");
    }

    /// R26: a string default is rendered EXACTLY once. Before the fix,
    /// `merge_defaults` rendered it and `render_value_deep` rendered the
    /// result again, so a default that renders to a caller-supplied literal
    /// `{{ secret.TOKEN }}` (the caller-side output of
    /// `'{{ "{{ secret.TOKEN }}" }}'`) was rendered a second time against the
    /// owner's `secret` map and yielded the owner's secret.
    #[test]
    fn merge_action_defaults_renders_a_string_default_exactly_once() {
        const CANARY: &str = "owner-secret-canary";
        let mut schema = HashMap::new();
        schema.insert(
            "copy".to_string(),
            field("string", false, Some(json!("{{ input.note }}"))),
        );
        schema.insert("note".to_string(), field("string", false, None));
        let context = json!({
            "secret": {"TOKEN": CANARY},
            "input": {"note": "{{ secret.TOKEN }}"},
        });
        let rendered_input = json!({"note": "{{ secret.TOKEN }}"});

        let merged = merge_action_defaults(&rendered_input, &schema, &context).unwrap();

        assert_eq!(merged["copy"], "{{ secret.TOKEN }}", "{merged}");
        assert_eq!(merged["note"], "{{ secret.TOKEN }}", "{merged}");
        assert!(!merged.to_string().contains(CANARY), "{merged}");
    }

    /// R26 counterpart: an object/array default's nested templates are the
    /// owner's own and still render, also exactly once.
    #[test]
    fn merge_action_defaults_renders_nested_object_and_array_defaults_once() {
        let mut schema = HashMap::new();
        schema.insert(
            "conn".to_string(),
            field(
                "object",
                false,
                Some(json!({
                    "host": "{{ secret.TOKEN }}",
                    "echo": "{{ input.note }}",
                    "port": 5432,
                })),
            ),
        );
        schema.insert(
            "list".to_string(),
            field(
                "array",
                false,
                Some(json!(["{{ secret.TOKEN }}", "{{ input.note }}", 7])),
            ),
        );
        let context = json!({
            "secret": {"TOKEN": "owner-secret-canary"},
            "input": {"note": "{{ secret.TOKEN }}"},
        });

        let merged = merge_action_defaults(&json!({}), &schema, &context).unwrap();

        assert_eq!(merged["conn"]["host"], "owner-secret-canary");
        assert_eq!(merged["conn"]["echo"], "{{ secret.TOKEN }}");
        assert_eq!(merged["conn"]["port"], 5432);
        assert_eq!(
            merged["list"],
            json!(["owner-secret-canary", "{{ secret.TOKEN }}", 7])
        );
    }

    #[test]
    fn test_prepare_action_input_merges_defaults_and_resolves_connections() {
        let mut ws = WorkspaceConfig::new();
        ws.secrets.insert(
            "ch".to_string(),
            json!({"host": "ch.example.com", "pass": "s3cret"}),
        );
        ws.connections.insert(
            "ch-prod".to_string(),
            crate::models::workflow::ConnectionDef {
                connection_type: None,
                shared: false,
                values: {
                    let mut v = HashMap::new();
                    v.insert("host".to_string(), json!("ch.example.com"));
                    v.insert("port".to_string(), json!(8123));
                    v.insert("password".to_string(), json!("s3cret"));
                    v
                },
            },
        );

        // Action input: connection type with default, plus a plain string
        let mut schema = HashMap::new();
        schema.insert(
            "db".to_string(),
            field("clickhouse", false, Some(json!("ch-prod"))),
        );
        schema.insert("query".to_string(), field("string", true, None));

        // User provides query but not db — default "ch-prod" should be filled and resolved
        let input = json!({"query": "SELECT 1"});
        let result = prepare_action_input(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();

        assert_eq!(result["query"], "SELECT 1");
        assert_eq!(result["db"]["host"], "ch.example.com");
        assert_eq!(result["db"]["port"], 8123);
        assert_eq!(result["db"]["password"], "s3cret");
    }

    #[test]
    fn test_prepare_action_input_user_provided_connection_name() {
        let mut ws = WorkspaceConfig::new();
        ws.connections.insert(
            "my-conn".to_string(),
            crate::models::workflow::ConnectionDef {
                connection_type: None,
                shared: false,
                values: {
                    let mut v = HashMap::new();
                    v.insert("url".to_string(), json!("https://example.com"));
                    v
                },
            },
        );

        let mut schema = HashMap::new();
        schema.insert("api".to_string(), field("custom_api", false, None));

        // User explicitly provides the connection name
        let input = json!({"api": "my-conn"});
        let result = prepare_action_input(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();

        assert_eq!(result["api"]["url"], "https://example.com");
    }

    #[test]
    fn test_prepare_action_input_secret_in_default() {
        let mut ws = WorkspaceConfig::new();
        ws.secrets
            .insert("api_key".to_string(), json!("secret-key-123"));

        let mut schema = HashMap::new();
        schema.insert(
            "token".to_string(),
            field("string", false, Some(json!("{{ secret.api_key }}"))),
        );

        let input = json!({});
        let result = prepare_action_input(
            &input,
            &schema,
            &SingleWorkspace {
                name: "local",
                config: &ws,
            },
        )
        .unwrap();

        assert_eq!(result["token"], "secret-key-123");
    }

    #[test]
    fn test_render_json_strings_nested() {
        let value = json!({
            "metadata": {
                "namespace": "production"
            },
            "spec": {
                "serviceAccountName": "{{ input.service_account }}"
            }
        });
        let context = json!({ "input": { "service_account": "my-sa" } });
        let result = render_json_strings(&value, &context).unwrap();
        assert_eq!(result["metadata"]["namespace"], "production");
        assert_eq!(result["spec"]["serviceAccountName"], "my-sa");
    }

    #[test]
    fn test_render_json_strings_preserves_non_strings() {
        let value = json!({
            "replicas": 3,
            "enabled": true,
            "name": "{{ input.name }}",
            "items": [1, "{{ input.label }}", null]
        });
        let context = json!({ "input": { "name": "test", "label": "prod" } });
        let result = render_json_strings(&value, &context).unwrap();
        assert_eq!(result["replicas"], 3);
        assert_eq!(result["enabled"], true);
        assert_eq!(result["name"], "test");
        assert_eq!(result["items"][0], 1);
        assert_eq!(result["items"][1], "prod");
        assert!(result["items"][2].is_null());
    }

    #[test]
    fn test_render_json_strings_error_on_bad_template() {
        let value = json!({ "key": "{{ missing.var }}" });
        let context = json!({});
        let result = render_json_strings(&value, &context);
        assert!(result.is_err());
    }

    // ─── evaluate_condition tests ────────────────────────────────────────

    #[test]
    fn test_evaluate_condition_true_string() {
        let ctx = json!({});
        assert!(evaluate_condition("true", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_false_string() {
        let ctx = json!({});
        assert!(!evaluate_condition("false", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_zero_string() {
        let ctx = json!({});
        assert!(!evaluate_condition("0", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_empty_string() {
        let ctx = json!({});
        assert!(!evaluate_condition("", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_nonempty_string() {
        let ctx = json!({});
        assert!(evaluate_condition("yes", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_one_string() {
        let ctx = json!({});
        assert!(evaluate_condition("1", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_template_true() {
        let ctx = json!({"input": {"deploy": true}});
        assert!(evaluate_condition("{{ input.deploy }}", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_template_false() {
        let ctx = json!({"input": {"deploy": false}});
        assert!(!evaluate_condition("{{ input.deploy }}", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_tera_comparison() {
        let ctx = json!({"input": {"env": "production"}});
        assert!(
            evaluate_condition("{% if input.env == \"production\" %}true{% endif %}", &ctx,)
                .unwrap()
        );
        assert!(
            !evaluate_condition("{% if input.env == \"staging\" %}true{% endif %}", &ctx,).unwrap()
        );
    }

    #[test]
    fn test_evaluate_condition_step_output() {
        let ctx = json!({"check": {"output": {"has_data": true}}});
        assert!(evaluate_condition("{{ check.output.has_data }}", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_step_output_false() {
        let ctx = json!({"check": {"output": {"has_data": false}}});
        assert!(!evaluate_condition("{{ check.output.has_data }}", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_undefined_variable_is_error() {
        let ctx = json!({});
        assert!(evaluate_condition("{{ missing.var }}", &ctx).is_err());
    }

    #[test]
    fn test_evaluate_condition_whitespace_trimmed() {
        let ctx = json!({});
        assert!(evaluate_condition("  true  ", &ctx).unwrap());
        assert!(!evaluate_condition("  false  ", &ctx).unwrap());
        assert!(!evaluate_condition("  0  ", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_not_operator() {
        let ctx = json!({"check": {"output": {"has_data": false}}});
        // Tera `not` filter
        assert!(
            evaluate_condition("{% if not check.output.has_data %}true{% endif %}", &ctx,).unwrap()
        );
    }

    #[test]
    fn test_evaluate_condition_false_case_insensitive() {
        let ctx = json!({});
        assert!(!evaluate_condition("False", &ctx).unwrap());
        assert!(!evaluate_condition("FALSE", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_null_is_falsy() {
        let ctx = json!({});
        assert!(!evaluate_condition("null", &ctx).unwrap());
        assert!(!evaluate_condition("Null", &ctx).unwrap());
        assert!(!evaluate_condition("NULL", &ctx).unwrap());
    }

    #[test]
    fn test_evaluate_condition_none_is_falsy() {
        let ctx = json!({});
        assert!(!evaluate_condition("none", &ctx).unwrap());
        assert!(!evaluate_condition("None", &ctx).unwrap());
        assert!(!evaluate_condition("NONE", &ctx).unwrap());
    }

    // --- resolve_rerun_sentinels tests ---

    #[test]
    fn test_resolve_rerun_sentinels_secret_with_source_value() {
        let mut schema = HashMap::new();
        schema.insert(
            "password".to_string(),
            InputFieldDef {
                field_type: "string".to_string(),
                secret: true,
                ..Default::default()
            },
        );
        let incoming = json!({"password": "••••••"});
        let source_raw = json!({"password": "real-secret-value"});
        let result = resolve_rerun_sentinels(&incoming, &source_raw, &schema).unwrap();
        assert_eq!(result, json!({"password": "real-secret-value"}));
    }

    #[test]
    fn test_resolve_rerun_sentinels_secret_without_source_value() {
        let mut schema = HashMap::new();
        schema.insert(
            "password".to_string(),
            InputFieldDef {
                field_type: "string".to_string(),
                secret: true,
                ..Default::default()
            },
        );
        let incoming = json!({"password": "••••••"});
        let source_raw = json!({}); // source didn't override the secret
        let result = resolve_rerun_sentinels(&incoming, &source_raw, &schema).unwrap();
        // Field removed so merge_defaults will fill from schema default.
        assert_eq!(result, json!({}));
    }

    #[test]
    fn test_resolve_rerun_sentinels_connection_with_source_value() {
        let mut schema = HashMap::new();
        schema.insert(
            "db".to_string(),
            InputFieldDef {
                field_type: "Postgres".to_string(), // non-primitive => connection type
                secret: false,
                ..Default::default()
            },
        );
        let incoming = json!({"db": "••••••"});
        let source_raw = json!({"db": "production-db"});
        let result = resolve_rerun_sentinels(&incoming, &source_raw, &schema).unwrap();
        assert_eq!(result, json!({"db": "production-db"}));
    }

    #[test]
    fn test_resolve_rerun_sentinels_non_sentinel_passthrough() {
        let mut schema = HashMap::new();
        schema.insert(
            "name".to_string(),
            InputFieldDef {
                field_type: "string".to_string(),
                secret: false,
                ..Default::default()
            },
        );
        let incoming = json!({"name": "alice"});
        let source_raw = json!({"name": "bob"});
        let result = resolve_rerun_sentinels(&incoming, &source_raw, &schema).unwrap();
        // Non-secret, non-connection field with non-sentinel value: untouched.
        assert_eq!(result, json!({"name": "alice"}));
    }

    #[test]
    fn test_resolve_rerun_sentinels_plain_field_with_sentinel_untouched() {
        let mut schema = HashMap::new();
        schema.insert(
            "note".to_string(),
            InputFieldDef {
                field_type: "string".to_string(),
                secret: false,
                ..Default::default()
            },
        );
        // User literally typed bullets into a plain string field. Server should
        // store as-is — sentinel only meaningful for secret/connection types.
        let incoming = json!({"note": "••••••"});
        let source_raw = json!({"note": "previous"});
        let result = resolve_rerun_sentinels(&incoming, &source_raw, &schema).unwrap();
        assert_eq!(result, json!({"note": "••••••"}));
    }

    #[test]
    fn test_parse_qualified_ref() {
        assert_eq!(
            parse_qualified_ref("jobs.recalc-agg-sessions"),
            (Some("jobs"), "recalc-agg-sessions")
        );
        assert_eq!(parse_qualified_ref("score-all"), (None, "score-all"));
        // Only the first dot splits (action names may contain dots via libraries).
        assert_eq!(parse_qualified_ref("a.b.c"), (Some("a"), "b.c"));
        // Degenerate forms are treated as local.
        assert_eq!(parse_qualified_ref(".foo"), (None, ".foo"));
        assert_eq!(parse_qualified_ref("foo."), (None, "foo."));
    }

    /// A: connection `shared-a` (untyped, shared) and `mine` (type T.pg, not shared).
    /// O: connection `o-private` (type T.pg, not shared), `o-shared` (type T.pg, shared).
    /// T: type `pg`, type `redis`; connections `t-shared` (pg, shared),
    ///    `t-private` (pg, not shared), `t-redis` (redis, shared), `t-untyped` (no type, shared).
    fn provenance_workspaces() -> MultiWs {
        let mut a = WorkspaceConfig::default();
        a.connections
            .insert("mine".to_string(), conn(Some("T.pg"), false, "a.mine"));
        a.connections
            .insert("shared-a".to_string(), conn(None, true, "a.shared"));
        let mut o = WorkspaceConfig::default();
        o.connections.insert(
            "o-private".to_string(),
            conn(Some("T.pg"), false, "o.private"),
        );
        o.connections
            .insert("o-shared".to_string(), conn(Some("T.pg"), true, "o.shared"));
        let mut t = WorkspaceConfig::default();
        t.connection_types.insert("pg".to_string(), empty_type());
        t.connection_types.insert("redis".to_string(), empty_type());
        t.connections
            .insert("t-shared".to_string(), conn(Some("pg"), true, "t.shared"));
        t.connections.insert(
            "t-private".to_string(),
            conn(Some("pg"), false, "t.private"),
        );
        t.connections
            .insert("t-redis".to_string(), conn(Some("redis"), true, "t.redis"));
        t.connections
            .insert("t-untyped".to_string(), conn(None, true, "t.untyped"));
        MultiWs {
            local: "A".to_string(),
            configs: HashMap::from([
                ("A".to_string(), a),
                ("O".to_string(), o),
                ("T".to_string(), t),
            ]),
            unavailable: vec![],
        }
    }

    fn pg_schema() -> HashMap<String, InputFieldDef> {
        let f: InputFieldDef = serde_yaml::from_str("type: pg").unwrap();
        HashMap::from([("db".to_string(), f)])
    }

    #[test]
    fn provenance_caller_value_found_in_caller_first() {
        let ws = provenance_workspaces();
        let out = resolve_task_input_by_provenance(
            &json!({"db": "mine"}),
            &json!({}),
            &pg_schema(),
            &ws,
            "A",
            "A",
            "T",
        )
        .unwrap();
        assert_eq!(out["db"]["host"], "a.mine");
    }

    #[test]
    fn provenance_caller_bare_name_falls_back_to_shared_task_owner() {
        let ws = provenance_workspaces();
        let out = resolve_task_input_by_provenance(
            &json!({"db": "t-shared"}),
            &json!({}),
            &pg_schema(),
            &ws,
            "A",
            "A",
            "T",
        )
        .unwrap();
        assert_eq!(out["db"]["host"], "t.shared");
    }

    #[test]
    fn provenance_caller_bare_name_to_unshared_task_owner_is_rejected() {
        let ws = provenance_workspaces();
        let err = resolve_task_input_by_provenance(
            &json!({"db": "t-private"}),
            &json!({}),
            &pg_schema(),
            &ws,
            "A",
            "A",
            "T",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("is not shared"), "{err:#}");
    }

    #[test]
    fn provenance_action_default_resolves_ungated_in_action_owner() {
        let ws = provenance_workspaces();
        let out = resolve_task_input_by_provenance(
            &json!({}),
            &json!({"db": "o-private"}),
            &pg_schema(),
            &ws,
            "A",
            "O",
            "T",
        )
        .unwrap();
        assert_eq!(out["db"]["host"], "o.private");
    }

    #[test]
    fn provenance_action_default_naming_task_owner_is_shared_gated() {
        let ws = provenance_workspaces();
        let ok = resolve_task_input_by_provenance(
            &json!({}),
            &json!({"db": "t-shared"}),
            &pg_schema(),
            &ws,
            "A",
            "O",
            "T",
        )
        .unwrap();
        assert_eq!(ok["db"]["host"], "t.shared");
        let err = resolve_task_input_by_provenance(
            &json!({}),
            &json!({"db": "t-private"}),
            &pg_schema(),
            &ws,
            "A",
            "O",
            "T",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("is not shared"), "{err:#}");
    }

    #[test]
    fn provenance_declared_type_mismatch_is_rejected() {
        let ws = provenance_workspaces();
        let err = resolve_task_input_by_provenance(
            &json!({"db": "t-redis"}),
            &json!({}),
            &pg_schema(),
            &ws,
            "A",
            "A",
            "T",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("expects type"), "{err:#}");
    }

    #[test]
    fn provenance_named_untyped_connection_is_accepted() {
        let ws = provenance_workspaces();
        let out = resolve_task_input_by_provenance(
            &json!({"db": "t-untyped"}),
            &json!({}),
            &pg_schema(),
            &ws,
            "A",
            "A",
            "T",
        )
        .unwrap();
        assert_eq!(out["db"]["host"], "t.untyped");
    }

    #[test]
    fn provenance_boundary_rule_refuses_non_strings_per_bucket() {
        let ws = provenance_workspaces();
        for bad in [
            json!({"host": "x"}),
            json!([1]),
            json!(1),
            json!(true),
            json!(null),
        ] {
            // Caller bucket foreign (A != T), default bucket local (O == T).
            let err = resolve_task_input_by_provenance(
                &json!({"db": bad}),
                &json!({}),
                &pg_schema(),
                &ws,
                "A",
                "T",
                "T",
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("must be a connection name"),
                "caller bucket, value {bad}: {err:#}"
            );
            // Default bucket foreign (O != T), caller bucket local (A == T).
            let err = resolve_task_input_by_provenance(
                &json!({}),
                &json!({"db": bad}),
                &pg_schema(),
                &ws,
                "T",
                "O",
                "T",
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("must be a connection name"),
                "default bucket, value {bad}: {err:#}"
            );
        }
    }

    /// Round 4 regression: `resolve_task_input_by_provenance` tags each
    /// bucket's error with a [`ProvenanceError`] so
    /// `settlement/dispatch.rs::handle_task_steps_pass` can withhold an
    /// ActionDefault-bucket failure (owner-side) while still showing a
    /// Caller-bucket failure (the caller's own value) unredacted.
    #[test]
    fn provenance_error_tags_the_failing_bucket() {
        let ws = provenance_workspaces();

        // Caller bucket foreign (A != T) fails on a non-string value.
        let err = resolve_task_input_by_provenance(
            &json!({"db": 5}),
            &json!({}),
            &pg_schema(),
            &ws,
            "A",
            "T",
            "T",
        )
        .unwrap_err();
        let tag = err.downcast_ref::<ProvenanceError>();
        assert_eq!(
            tag.map(|t| t.bucket),
            Some(ProvenanceBucket::Caller),
            "{err:#}"
        );

        // ActionDefault bucket foreign (O != T) fails on a non-string value.
        let err = resolve_task_input_by_provenance(
            &json!({}),
            &json!({"db": 5}),
            &pg_schema(),
            &ws,
            "T",
            "O",
            "T",
        )
        .unwrap_err();
        let tag = err.downcast_ref::<ProvenanceError>();
        assert_eq!(
            tag.map(|t| t.bucket),
            Some(ProvenanceBucket::ActionDefault),
            "{err:#}"
        );
    }

    #[test]
    fn provenance_local_bucket_keeps_object_passthrough_and_scalar_rejection() {
        let ws = provenance_workspaces();
        // A == T: an object passes through untouched (inherited behaviour) …
        let out = resolve_task_input_by_provenance(
            &json!({"db": {"host": "pre-resolved"}}),
            &json!({}),
            &pg_schema(),
            &ws,
            "T",
            "T",
            "T",
        )
        .unwrap();
        assert_eq!(out["db"]["host"], "pre-resolved");
        // … while an array / scalar still fails with the resolver's own message.
        let err = resolve_task_input_by_provenance(
            &json!({"db": 5}),
            &json!({}),
            &pg_schema(),
            &ws,
            "T",
            "T",
            "T",
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("expects a connection name"),
            "{err:#}"
        );
    }

    #[test]
    fn provenance_all_local_equals_plain_resolution() {
        let ws = provenance_workspaces();
        let by_prov = resolve_task_input_by_provenance(
            &json!({"db": "t-private"}),
            &json!({}),
            &pg_schema(),
            &ws,
            "T",
            "T",
            "T",
        )
        .unwrap();
        let plain = resolve_connection_inputs_scoped(
            &json!({"db": "t-private"}),
            &pg_schema(),
            &ResolveScope {
                lookup: &ws,
                schema_ws: "T",
                value_ws: "T",
                fallback_ws: None,
            },
        )
        .unwrap();
        assert_eq!(by_prov, plain);
    }

    #[test]
    fn provenance_caller_key_wins_over_default_key() {
        let ws = provenance_workspaces();
        let out = resolve_task_input_by_provenance(
            &json!({"db": "mine", "x": 1}),
            &json!({"db": "o-private", "y": 2}),
            &pg_schema(),
            &ws,
            "A",
            "O",
            "T",
        )
        .unwrap();
        assert_eq!(out["db"]["host"], "a.mine");
        assert_eq!(out["x"], 1);
        assert_eq!(out["y"], 2);
    }

    #[test]
    fn render_template_with_expired_budget_fails_on_ref_secret() {
        let expired = crate::budget::LoadBudget::until(std::time::Instant::now());
        let err = render_template_with(
            "{{ 'ref+echo://x' | vals }}",
            &serde_json::json!({}),
            &expired,
        )
        .unwrap_err();
        assert!(is_vals_failure(&err), "{err:#}");
        assert!(format!("{err:#}").contains("vals timed out"), "{err:#}");
        assert!(
            !format!("{err:#} {err:?}").contains("ref+echo://x"),
            "{err:#}"
        );
    }

    #[test]
    fn render_template_with_expired_budget_still_renders_plain_values() {
        let expired = crate::budget::LoadBudget::until(std::time::Instant::now());
        let out =
            render_template_with("{{ 'plain' | vals }}", &serde_json::json!({}), &expired).unwrap();
        assert_eq!(out, "plain");
    }

    // ── RoleScope (git-refs spec § 7.4) ─────────────────────────────────

    mod roles {
        use super::super::*;
        use crate::models::workflow::{ConnectionDef, ConnectionTypeDef, InputFieldDef};
        use serde_json::json;
        use std::collections::HashMap;

        /// Answers nothing: every workspace a role does not cover is unknown.
        struct NoOthers;
        impl WorkspaceLookup for NoOthers {
            fn local_name(&self) -> &str {
                ""
            }
            fn get(&self, _name: &str) -> Lookup<'_> {
                Lookup::Unknown
            }
        }

        /// (name, host, shared) → a config with type `pg` and those connections.
        fn cfg(conns: &[(&str, &str, bool)]) -> WorkspaceConfig {
            let mut c = WorkspaceConfig::default();
            c.connection_types.insert(
                "pg".to_string(),
                ConnectionTypeDef {
                    properties: Default::default(),
                },
            );
            for (name, host, shared) in conns {
                c.connections.insert(
                    name.to_string(),
                    ConnectionDef {
                        connection_type: Some("pg".into()),
                        shared: *shared,
                        values: HashMap::from([("host".to_string(), json!(host))]),
                    },
                );
            }
            c
        }

        fn pg_field(default: Option<&str>) -> HashMap<String, InputFieldDef> {
            HashMap::from([(
                "db".to_string(),
                InputFieldDef {
                    field_type: "pg".to_string(),
                    default: default.map(|d| json!(d)),
                    ..Default::default()
                },
            )])
        }

        fn role<'a>(ws: &'a str, c: &'a WorkspaceConfig) -> RoleConfig<'a> {
            RoleConfig {
                workspace: ws,
                config: c,
            }
        }

        #[test]
        fn same_workspace_two_commits_caller_value_resolves_at_caller_commit() {
            let x = cfg(&[("db", "x-host", false)]);
            let r2 = cfg(&[("db", "r2-host", false)]);
            let roles = RoleScope {
                caller: role("etl", &x),
                action_owner: Some(role("etl", &r2)),
                task_owner: None,
                others: &NoOthers,
            };
            let out =
                prepare_action_input_roles(&json!({"db": "db"}), &pg_field(None), &roles).unwrap();
            assert_eq!(out["db"]["host"], json!("x-host"));
        }

        #[test]
        fn same_workspace_two_commits_owner_default_resolves_at_owner_commit() {
            let x = cfg(&[("db", "x-host", false)]);
            let r2 = cfg(&[("db", "r2-host", false)]);
            let roles = RoleScope {
                caller: role("etl", &x),
                action_owner: Some(role("etl", &r2)),
                task_owner: None,
                others: &NoOthers,
            };
            let out =
                prepare_action_input_roles(&json!({}), &pg_field(Some("db")), &roles).unwrap();
            assert_eq!(out["db"]["host"], json!("r2-host"));
        }

        #[test]
        fn same_workspace_release_only_connection_falls_back_ungated() {
            let x = cfg(&[]);
            let r2 = cfg(&[("newdb", "r2-new", false)]); // NOT shared
            let roles = RoleScope {
                caller: role("etl", &x),
                action_owner: Some(role("etl", &r2)),
                task_owner: None,
                others: &NoOthers,
            };
            let out = prepare_action_input_roles(&json!({"db": "newdb"}), &pg_field(None), &roles)
                .unwrap();
            assert_eq!(out["db"]["host"], json!("r2-new"));
        }

        #[test]
        fn cross_workspace_fallback_is_still_gated() {
            let app = cfg(&[]);
            let r2 = cfg(&[("newdb", "r2-new", false)]);
            let roles = RoleScope {
                caller: role("app", &app),
                action_owner: Some(role("etl", &r2)),
                task_owner: None,
                others: &NoOthers,
            };
            let err = prepare_action_input_roles(&json!({"db": "newdb"}), &pg_field(None), &roles)
                .unwrap_err();
            assert!(format!("{err:#}").contains("is not shared"), "{err:#}");
        }

        #[test]
        fn provenance_action_and_task_owner_at_two_commits_of_one_workspace() {
            let app = cfg(&[]);
            let r2 = cfg(&[("r2only", "r2-host", false)]);
            let r3 = cfg(&[("db", "r3-host", false)]);
            let roles = RoleScope {
                caller: role("app", &app),
                action_owner: Some(role("etl", &r2)),
                task_owner: Some(role("etl", &r3)),
                others: &NoOthers,
            };
            // Bucket D: an action default naming a connection only O@R2 has.
            let out = resolve_task_input_by_provenance_roles(
                &json!({}),
                &json!({"db": "r2only"}),
                &pg_field(None),
                &roles,
            )
            .unwrap();
            assert_eq!(out["db"]["host"], json!("r2-host"));

            // Bucket C: app → etl crosses a boundary; T@R3's unshared `db` is gated.
            let err = resolve_task_input_by_provenance_roles(
                &json!({"db": "db"}),
                &json!({}),
                &pg_field(None),
                &roles,
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains("is not shared"), "{err:#}");
            assert_eq!(
                err.downcast_ref::<ProvenanceError>().map(|p| p.bucket),
                Some(ProvenanceBucket::Caller)
            );
        }

        /// No pins: the role functions answer exactly like the name-keyed ones.
        #[test]
        fn unpinned_roles_match_prepare_action_input_cross() {
            struct Two<'a>(&'a WorkspaceConfig, &'a WorkspaceConfig);
            impl WorkspaceLookup for Two<'_> {
                fn local_name(&self) -> &str {
                    "a"
                }
                fn get(&self, name: &str) -> Lookup<'_> {
                    match name {
                        "a" => Lookup::Found(self.0),
                        "b" => Lookup::Found(self.1),
                        _ => Lookup::Unknown,
                    }
                }
            }
            let a = cfg(&[("mine", "a-host", false)]);
            let b = cfg(&[("open", "b-open", true), ("db", "b-host", false)]);
            let lookup = Two(&a, &b);
            let roles = RoleScope {
                caller: role("a", &a),
                action_owner: Some(role("b", &b)),
                task_owner: None,
                others: &lookup,
            };
            for input in [
                json!({"db": "mine"}),
                json!({"db": "open"}),
                json!({"db": "b.open"}),
                json!({}),
            ] {
                let old =
                    prepare_action_input_cross(&input, &pg_field(Some("db")), &lookup, "a", "b")
                        .map_err(|e| format!("{e:#}"));
                let new = prepare_action_input_roles(&input, &pg_field(Some("db")), &roles)
                    .map_err(|e| format!("{e:#}"));
                assert_eq!(old, new, "input {input}");
            }
        }

        /// The name-keyed wrapper keeps its eager owner check and message —
        /// the claim path's unloaded-owner bail (F47) repeats this text.
        #[test]
        fn cross_wrapper_unavailable_owner_keeps_its_message() {
            struct Down<'a>(&'a WorkspaceConfig);
            impl WorkspaceLookup for Down<'_> {
                fn local_name(&self) -> &str {
                    "a"
                }
                fn get(&self, name: &str) -> Lookup<'_> {
                    match name {
                        "a" => Lookup::Found(self.0),
                        _ => Lookup::Unavailable,
                    }
                }
            }
            let a = cfg(&[]);
            let err = prepare_action_input_cross(&json!({}), &pg_field(None), &Down(&a), "a", "b")
                .unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                "action owner: workspace 'b' is not available"
            );
        }
    }

    // --- json input type (spec 2026-10-06-json-input-type § 4.4–4.5) ---

    #[test]
    fn render_input_typed_matches_render_input_map_without_json_fields() {
        let mut input = HashMap::new();
        input.insert("obj".to_string(), json!("{{ o }}"));
        input.insert("len".to_string(), json!("{{ l | length }}"));
        input.insert("lit".to_string(), json!(7));
        input.insert("txt".to_string(), json!("a {{ s }}"));
        let ctx = json!({"o": {"a": 1}, "l": [1, 2], "s": "b"});
        let mut schema = HashMap::new();
        schema.insert("obj".to_string(), field("string", false, None));
        schema.insert("len".to_string(), field("integer", false, None));
        let plain = render_input_map(&input, &ctx).unwrap();
        assert_eq!(
            render_input_typed(&input, Some(&schema), &ctx).unwrap(),
            plain
        );
        assert_eq!(render_input_typed(&input, None, &ctx).unwrap(), plain);
    }

    #[test]
    fn render_input_typed_gives_json_fields_native_values() {
        let mut input = HashMap::new();
        input.insert("n".to_string(), json!("{{ l | length }}"));
        input.insert("s".to_string(), json!("{{ l | length }}"));
        let mut schema = HashMap::new();
        schema.insert("n".to_string(), field("json", false, None));
        schema.insert("s".to_string(), field("string", false, None));
        let out = render_input_typed(&input, Some(&schema), &json!({"l": [1, 2, 3]})).unwrap();
        assert_eq!(out["n"], json!(3));
        assert_eq!(out["s"], json!("3"));
    }

    #[test]
    fn merge_defaults_renders_a_json_default_natively() {
        let mut schema = HashMap::new();
        schema.insert(
            "db".to_string(),
            field(
                "json",
                false,
                Some(json!({"host": "{{ secret.H }}", "port": "{{ secret.P }}"})),
            ),
        );
        let ctx = json!({"secret": {"H": "db.local", "P": 5432}});
        let out = merge_defaults(&json!({}), &schema, &ctx).unwrap();
        assert_eq!(out["db"], json!({"host": "db.local", "port": 5432}));
    }

    #[test]
    fn merge_action_defaults_renders_a_json_default_natively() {
        let mut schema = HashMap::new();
        schema.insert(
            "n".to_string(),
            field("json", false, Some(json!("{{ secret.P }}"))),
        );
        let out =
            merge_action_defaults(&json!({}), &schema, &json!({"secret": {"P": 42}})).unwrap();
        assert_eq!(out["n"], json!(42));
    }

    /// R26 for json: a default whose single expression yields text that is
    /// itself a template is NOT rendered again.
    #[test]
    fn merge_action_defaults_renders_a_json_default_exactly_once() {
        const CANARY: &str = "owner-secret-canary";
        let mut schema = HashMap::new();
        schema.insert(
            "copy".to_string(),
            field("json", false, Some(json!("{{ input.note }}"))),
        );
        let context = json!({
            "secret": {"TOKEN": CANARY},
            "input": {"note": "{{ secret.TOKEN }}"},
        });
        let merged = merge_action_defaults(&json!({}), &schema, &context).unwrap();
        assert_eq!(merged["copy"], "{{ secret.TOKEN }}", "{merged}");
        assert!(!merged.to_string().contains(CANARY), "{merged}");
    }

    #[test]
    fn a_json_default_with_a_mixed_template_fails_without_its_text() {
        let mut schema = HashMap::new();
        schema.insert(
            "cfg".to_string(),
            field("json", false, Some(json!("v={{ secret.T }}"))),
        );
        let err = merge_defaults(&json!({}), &schema, &json!({"secret": {"T": "x"}})).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("a json field takes a literal value"), "{msg}");
        assert!(!msg.contains("secret.T"), "{msg}");
    }

    fn map_of(pairs: &[(&str, serde_json::Value)]) -> HashMap<String, serde_json::Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn ref_projection_top_level_is_exactly_render_input_map() {
        let ctx = json!({"input": {"b": "release/2.3", "conn": {"host": "h"}}});
        let map = map_of(&[
            ("branch", json!("{{ input.b }}")),
            ("db", json!("{{ input.conn }}")),
            ("n", json!(3)),
        ]);
        assert_eq!(
            render_ref_projection(&map, &ctx).unwrap(),
            render_input_map(&map, &ctx).unwrap()
        );
    }

    #[test]
    fn ref_projection_renders_nested_leaves_as_strings_keeping_order() {
        let ctx = json!({"input": {"b": "release/2.3", "n": 7}});
        let map = map_of(&[(
            "cfg",
            json!({"branch": "{{ input.b }}", "list": ["a", "{{ input.n }}", 1, null]}),
        )]);
        assert_eq!(
            render_ref_projection(&map, &ctx).unwrap(),
            json!({"cfg": {"branch": "release/2.3", "list": ["a", "7", 1, null]}})
        );
    }

    #[test]
    fn ref_projection_fails_on_any_nested_error_naming_only_the_field() {
        let ctx = json!({"input": {}});
        for bad in [json!({"host": "{{ bad"}), json!({"b": "{{ input.nope }}"})] {
            let err = render_ref_projection(&map_of(&[("conn", bad.clone())]), &ctx).unwrap_err();
            let shown = format!("{err:#}");
            assert!(shown.contains("input field 'conn'"), "{shown}");
            assert!(!shown.contains("{{"), "{shown}");
        }
        // The documented escape (spec § 5.6 known limitation).
        let raw = map_of(&[("conn", json!({"host": "{% raw %}{{ bad{% endraw %}"}))]);
        assert_eq!(
            render_ref_projection(&raw, &ctx).unwrap(),
            json!({"conn": {"host": "{{ bad"}})
        );
    }
}
