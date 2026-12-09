use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use stroem_common::duration::HumanDuration;
use stroem_common::validation::{MAX_JOB_TIMEOUT_SECS, MAX_STEP_TIMEOUT_SECS};

/// Database configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbConfig {
    pub url: String,
}

/// S3 configuration for log archival (legacy format, still supported)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct S3Config {
    pub bucket: String,
    pub region: String,
    #[serde(default)]
    pub prefix: String,
    pub endpoint: Option<String>,
}

/// Archive backend configuration.
///
/// Flat struct with `archive_type` discriminator + optional fields per backend.
/// Using a flat struct instead of `#[serde(tag = "type")]` enum to avoid issues
/// with the `config` crate's env var override mechanism.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveConfig {
    /// Backend type: `"s3"` or `"local"`
    #[serde(rename = "type")]
    pub archive_type: String,

    // --- S3 fields ---
    pub bucket: Option<String>,
    pub region: Option<String>,
    pub endpoint: Option<String>,

    // --- Local fields ---
    pub path: Option<String>,

    // --- Shared ---
    #[serde(default)]
    pub prefix: String,
}

/// Log storage configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogStorageConfig {
    pub local_dir: String,
    /// Legacy S3 config — use `archive` instead for new deployments.
    pub s3: Option<S3Config>,
    /// New pluggable archive config (takes precedence over `s3`).
    #[serde(default)]
    pub archive: Option<ArchiveConfig>,
    /// Bounds on log reads (tail sizes, line and merge caps).
    #[serde(default)]
    pub read: LogReadConfig,
}

/// Bounds on log reads — `docs/superpowers/specs/2026-09-22-log-tail-streaming-design.md` § 3.5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogReadConfig {
    /// Tail size when a request names none.
    pub tail_default_bytes: u64,
    /// Largest `tail_bytes` a request may ask for.
    pub tail_max_bytes: u64,
    /// How far back a step tail scans before giving up.
    pub tail_scan_max_bytes: u64,
    /// Longest single line a filtered read carries; longer lines are skipped.
    pub max_line_bytes: usize,
    /// Local length + archive decompressed length under which a terminal
    /// full read still merges the two sources in memory.
    pub merge_max_bytes: u64,
    /// Most lines a union merge (tail or full) will hold.
    pub merge_max_lines: usize,
}

impl Default for LogReadConfig {
    fn default() -> Self {
        Self {
            tail_default_bytes: 256 * 1024,
            tail_max_bytes: 4 * 1024 * 1024,
            tail_scan_max_bytes: 64 * 1024 * 1024,
            max_line_bytes: 1024 * 1024,
            merge_max_bytes: 16 * 1024 * 1024,
            merge_max_lines: 131_072,
        }
    }
}

impl LogReadConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        for (name, value) in [
            ("tail_default_bytes", self.tail_default_bytes),
            ("tail_max_bytes", self.tail_max_bytes),
            ("tail_scan_max_bytes", self.tail_scan_max_bytes),
            ("max_line_bytes", self.max_line_bytes as u64),
            ("merge_max_bytes", self.merge_max_bytes),
            ("merge_max_lines", self.merge_max_lines as u64),
        ] {
            if value == 0 {
                anyhow::bail!("log_storage.read.{name} must be greater than 0");
            }
        }
        if self.tail_default_bytes > self.tail_max_bytes {
            anyhow::bail!(
                "log_storage.read.tail_default_bytes ({}) must not exceed tail_max_bytes ({})",
                self.tail_default_bytes,
                self.tail_max_bytes
            );
        }
        if self.tail_max_bytes > self.tail_scan_max_bytes {
            anyhow::bail!(
                "log_storage.read.tail_max_bytes ({}) must not exceed tail_scan_max_bytes ({})",
                self.tail_max_bytes,
                self.tail_scan_max_bytes
            );
        }
        if self.max_line_bytes as u64 > self.merge_max_bytes {
            anyhow::bail!(
                "log_storage.read.max_line_bytes ({}) must not exceed merge_max_bytes ({})",
                self.max_line_bytes,
                self.merge_max_bytes
            );
        }
        Ok(())
    }
}

impl LogStorageConfig {
    /// Resolve the effective archive configuration.
    ///
    /// `archive` takes precedence over legacy `s3`. Returns `None` if neither is set.
    pub fn effective_archive(&self) -> Option<ArchiveConfig> {
        if let Some(ref archive) = self.archive {
            return Some(archive.clone());
        }
        // Convert legacy s3 config to ArchiveConfig
        self.s3.as_ref().map(|s3| ArchiveConfig {
            archive_type: "s3".to_string(),
            bucket: Some(s3.bucket.clone()),
            region: Some(s3.region.clone()),
            endpoint: s3.endpoint.clone(),
            path: None,
            prefix: s3.prefix.clone(),
        })
    }
}

/// Task state snapshot storage configuration (optional)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateStorageConfig {
    /// Key prefix for state objects
    #[serde(default = "default_state_prefix")]
    pub prefix: String,
    /// Max snapshots to retain per workspace + task
    #[serde(default = "default_max_snapshots")]
    pub max_snapshots: usize,
    /// Max snapshots for global workspace state. Defaults to `max_snapshots` when absent.
    pub global_max_snapshots: Option<usize>,
    /// Optional dedicated archive backend (defaults to log_storage archive when absent)
    pub archive: Option<ArchiveConfig>,
}

fn default_state_prefix() -> String {
    "state/".to_string()
}

fn default_max_snapshots() -> usize {
    5
}

/// Artifact storage configuration (optional).
///
/// Controls per-file and per-job size limits, the key prefix used in the blob
/// archive, and an optional dedicated archive backend. When absent, defaults
/// kick in: 100 MiB per file, 1 GiB per job, prefix `artifacts/`, and the
/// shared log archive backend is reused.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactStorageConfig {
    #[serde(default = "default_max_file_bytes")]
    pub max_file_bytes: u64,
    #[serde(default = "default_max_job_bytes")]
    pub max_job_bytes: u64,
    #[serde(default = "default_artifact_prefix")]
    pub prefix: String,
    pub archive: Option<ArchiveConfig>,
}

fn default_max_file_bytes() -> u64 {
    100 * 1024 * 1024
}
fn default_max_job_bytes() -> u64 {
    1024 * 1024 * 1024
}
fn default_artifact_prefix() -> String {
    "artifacts/".to_string()
}

impl Default for ArtifactStorageConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: default_max_file_bytes(),
            max_job_bytes: default_max_job_bytes(),
            prefix: default_artifact_prefix(),
            archive: None,
        }
    }
}

/// Upper bound for `input_files.mcp_inline_max_bytes`: the base64 form of the
/// decoded size must fit the 2 MiB `/mcp` body limit.
pub const MAX_MCP_INLINE_BYTES: u64 = 1_468_006;

/// Upper bound for `input_files.upload_ttl_secs` (30 days). Larger values
/// overflow the expiry arithmetic (`chrono::Duration::seconds` panics) and the
/// sweep's signed age.
pub const MAX_UPLOAD_TTL_SECS: u64 = 2_592_000;

/// Upper bound for `input_files.upload_url_ttl_secs` (24 hours).
pub const MAX_UPLOAD_URL_TTL_SECS: u64 = 86_400;

/// Most parts in one S3 multipart upload.
pub const S3_MAX_PARTS: u64 = 10_000;

/// Upper bound for `input_files.max_file_bytes`: an S3 multipart upload has at
/// most [`S3_MAX_PARTS`] parts of `S3_PART_BYTES` each.
pub const MAX_INPUT_FILE_BYTES: u64 =
    S3_MAX_PARTS * crate::input_files::stream::S3_PART_BYTES as u64;

/// Input file (`type: file`) storage and upload limits.
///
/// All fields optional; absent section = defaults. The blob backend falls back
/// to the artifact backend, then to the log archive.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InputFilesConfig {
    #[serde(default = "default_input_max_file_bytes")]
    pub max_file_bytes: u64,
    #[serde(default = "default_input_upload_ttl_secs")]
    pub upload_ttl_secs: u64,
    #[serde(default = "default_input_upload_url_ttl_secs")]
    pub upload_url_ttl_secs: u64,
    #[serde(default = "default_input_mcp_inline_max_bytes")]
    pub mcp_inline_max_bytes: u64,
    #[serde(default = "default_input_prefix")]
    pub prefix: String,
    pub archive: Option<ArchiveConfig>,
}

fn default_input_max_file_bytes() -> u64 {
    100 * 1024 * 1024
}
fn default_input_upload_ttl_secs() -> u64 {
    86_400
}
fn default_input_upload_url_ttl_secs() -> u64 {
    900
}
fn default_input_mcp_inline_max_bytes() -> u64 {
    1024 * 1024
}
fn default_input_prefix() -> String {
    "inputs/".to_string()
}

impl Default for InputFilesConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: default_input_max_file_bytes(),
            upload_ttl_secs: default_input_upload_ttl_secs(),
            upload_url_ttl_secs: default_input_upload_url_ttl_secs(),
            mcp_inline_max_bytes: default_input_mcp_inline_max_bytes(),
            prefix: default_input_prefix(),
            archive: None,
        }
    }
}

/// Git auth configuration for workspace sources
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitAuthConfig {
    #[serde(rename = "type")]
    pub auth_type: String, // "ssh_key" | "token"
    pub key_path: Option<String>,
    pub key: Option<String>,
    pub token: Option<String>,
    pub username: Option<String>,
}

fn default_git_ref() -> String {
    "main".to_string()
}

/// Library source definition — shared action/task/connection-type libraries
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum LibraryDef {
    #[serde(rename = "folder")]
    Folder { path: String },
    #[serde(rename = "git")]
    Git {
        url: String,
        #[serde(rename = "ref", default = "default_git_ref")]
        git_ref: String,
        /// References a named entry in `git_auth` (server config level)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auth: Option<String>,
    },
}

fn default_poll_interval() -> u64 {
    60
}

/// Workspace source definition (folder or git)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WorkspaceSourceDef {
    #[serde(rename = "folder")]
    Folder {
        path: String,
        /// When `false`, the workspace's triggers (cron schedules, webhooks,
        /// event sources) are loaded but never fired on this server. Tasks
        /// remain runnable manually. Lets a staging server mirror a
        /// production repo without duplicating its scheduled work.
        #[serde(default = "default_true", deserialize_with = "lenient_bool")]
        triggers: bool,
        /// Human-readable name the UI shows instead of the workspace key.
        /// Lives in the server config (not the workspace YAML), so it is
        /// known even when the workspace fails to load.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
        /// Free-text description shown with the workspace in the UI.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    #[serde(rename = "git")]
    Git {
        url: String,
        #[serde(rename = "ref", default = "default_git_ref")]
        git_ref: String,
        #[serde(default = "default_poll_interval")]
        poll_interval_secs: u64,
        auth: Option<GitAuthConfig>,
        /// See `Folder::triggers`.
        #[serde(default = "default_true", deserialize_with = "lenient_bool")]
        triggers: bool,
        /// See `Folder::display_name`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
        /// See `Folder::description`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
}

impl WorkspaceSourceDef {
    /// Whether this server should fire the workspace's triggers.
    pub fn triggers_enabled(&self) -> bool {
        match self {
            Self::Folder { triggers, .. } | Self::Git { triggers, .. } => *triggers,
        }
    }

    /// The configured `display_name`, trimmed; `None` when absent or blank.
    pub fn display_name(&self) -> Option<&str> {
        match self {
            Self::Folder { display_name, .. } | Self::Git { display_name, .. } => {
                non_blank(display_name)
            }
        }
    }

    /// The configured `description`, trimmed; `None` when absent or blank.
    pub fn description(&self) -> Option<&str> {
        match self {
            Self::Folder { description, .. } | Self::Git { description, .. } => {
                non_blank(description)
            }
        }
    }
}

/// An empty or whitespace-only string (e.g. an env override set to `""`)
/// counts as unset, so the UI falls back to the workspace key.
fn non_blank(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn default_true() -> bool {
    true
}

/// Accepts `true`/`false` as a real boolean OR as the strings `"true"` /
/// `"false"` (case-insensitive). Needed for fields inside `#[serde(tag)]`
/// enums such as `WorkspaceSourceDef`: serde buffers an internally-tagged
/// enum's content before dispatching, which bypasses the `config` crate's
/// own string→bool coercion, so `STROEM__WORKSPACES__<name>__TRIGGERS=false`
/// would otherwise arrive as the string `"false"` and be rejected. Anything
/// else (`"maybe"`, `1`, `null`) is still an error.
fn lenient_bool<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    use serde::de::{Error, Unexpected};
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum BoolOrStr<'a> {
        Bool(bool),
        Str(std::borrow::Cow<'a, str>),
    }
    match BoolOrStr::deserialize(d)? {
        BoolOrStr::Bool(b) => Ok(b),
        BoolOrStr::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err(D::Error::invalid_value(
                Unexpected::Str(other),
                &"a boolean (true/false)",
            )),
        },
    }
}

/// OIDC/internal provider configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub provider_type: String, // "internal" or "oidc"
    pub display_name: Option<String>,
    pub issuer_url: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    /// Group names to assign to a brand-new user provisioned via this
    /// provider (JIT step 3 in `oidc::provision_user`).
    ///
    /// Applied ONLY when a fresh user record is created — never on
    /// subsequent logins, never on the "existing user found by email"
    /// path. This keeps the config declarative and doesn't fight admins
    /// who edit memberships in the UI later.
    ///
    /// Empty (default) = no default groups.
    #[serde(default)]
    pub default_groups: Vec<String>,
}

/// Initial user to seed on startup
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitialUserConfig {
    pub email: String,
    pub password: String,
}

/// Auth configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    pub jwt_secret: String,
    pub refresh_secret: String,
    pub base_url: Option<String>,
    #[serde(default)]
    pub providers: HashMap<String, ProviderConfig>,
    pub initial_user: Option<InitialUserConfig>,
    #[serde(default)]
    pub rate_limit: AuthRateLimitConfig,
}

/// Per-IP rate limiting on the auth routes (login, refresh, logout/me/OIDC,
/// API keys).
///
/// This switch exists so test harnesses (e.g. the Playwright suite) can run
/// many logins and page loads from a single IP. NEVER disable it in
/// production: it is the brute-force protection on login and refresh.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthRateLimitConfig {
    #[serde(default = "default_rate_limit_enabled")]
    pub enabled: bool,
}

fn default_rate_limit_enabled() -> bool {
    true
}

impl Default for AuthRateLimitConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// ACL action: what a matching rule grants
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AclAction {
    Run,
    View,
    Deny,
}

impl AclAction {
    /// Numeric priority for highest-wins evaluation (higher = more permissive)
    pub fn priority(self) -> u8 {
        match self {
            AclAction::Deny => 1,
            AclAction::View => 2,
            AclAction::Run => 3,
        }
    }
}

/// A single ACL rule
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclRule {
    /// Workspace name or "*" for all
    pub workspace: String,
    /// Glob patterns on task names (e.g. ["deploy/*", "build"])
    #[serde(default = "default_wildcard_vec")]
    pub tasks: Vec<String>,
    /// Permission to grant
    pub action: AclAction,
    /// Groups that this rule applies to (OR'd with users)
    #[serde(default)]
    pub groups: Vec<String>,
    /// User emails that this rule applies to (OR'd with groups)
    #[serde(default)]
    pub users: Vec<String>,
}

fn default_wildcard_vec() -> Vec<String> {
    vec!["*".to_string()]
}

fn default_acl_action() -> AclAction {
    AclAction::Deny
}

/// ACL configuration section in server-config.yaml
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclConfig {
    /// Default action when no rule matches (default: deny)
    #[serde(default = "default_acl_action")]
    pub default: AclAction,
    /// ACL rules — all matching rules are checked, highest permission wins
    #[serde(default)]
    pub rules: Vec<AclRule>,
}

/// MCP server configuration
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    /// Whether the MCP endpoint is enabled (default: false)
    #[serde(default)]
    pub enabled: bool,
    /// Extra hostnames (or `host:port` authorities) accepted by the MCP
    /// Streamable-HTTP transport's DNS-rebinding guard, in addition to the
    /// loopback defaults and the host derived from `auth.base_url`.
    ///
    /// Only needed when the server is reachable under more than one public
    /// hostname (e.g. an alias domain or a separate ingress). The canonical
    /// `auth.base_url` host is allow-listed automatically.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Allowed browser `Origin` values for the MCP transport. Empty (default)
    /// disables Origin validation — correct for non-browser MCP clients such
    /// as Claude Code. Set this only when browser-based clients connect.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
}

/// Prometheus `/metrics` endpoint configuration.
///
/// When absent, the endpoint is enabled and requires a worker-token Bearer
/// header (same auth posture as `/healthz/detail`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    /// If true, `/metrics` requires no authentication. Default false.
    #[serde(default)]
    pub public: bool,
    /// Optional separate Bearer token for scraping `/metrics`. Falls back
    /// to `worker_token` when unset, preserving backward compatibility.
    /// Set this to a different value to rotate scraper credentials
    /// independently of worker credentials.
    #[serde(default)]
    pub token: Option<String>,
}

/// Recovery configuration for detecting stale workers and recovering stuck steps
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryConfig {
    /// Seconds without heartbeat before a worker is considered stale (default: 120)
    #[serde(default = "default_heartbeat_timeout")]
    pub heartbeat_timeout_secs: u64,
    /// How often the recovery sweeper runs in seconds (default: 60)
    #[serde(default = "default_sweep_interval")]
    pub sweep_interval_secs: u64,
    /// Seconds a ready step can wait without a matching worker before being failed (default: 30)
    #[serde(default = "default_unmatched_step_timeout")]
    pub unmatched_step_timeout_secs: u64,
}

/// Workspace watcher reload tuning (spec § 4). Server-level so env overrides
/// (`STROEM__WORKSPACE_RELOAD__LOAD_TIMEOUT_SECS=…`) coerce normally.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceReloadConfig {
    /// K — consecutive failed peeks before a forced load (default 5).
    #[serde(default = "default_peek_failure_threshold")]
    pub peek_failure_threshold: u32,
    /// P — budget for one peek, seconds (default 30).
    #[serde(default = "default_peek_timeout_secs")]
    pub peek_timeout_secs: u64,
    /// L — budget for one load, seconds (default 300).
    #[serde(default = "default_load_timeout_secs")]
    pub load_timeout_secs: u64,
    /// Cap of the retry backoff for a workspace in load error, seconds (default 900).
    #[serde(default = "default_max_backoff_secs")]
    pub max_backoff_secs: u64,
    /// libgit2 TCP connect timeout, milliseconds, process-wide (default 10 000).
    #[serde(default = "default_git_connect_timeout_ms")]
    pub git_connect_timeout_ms: u32,
    /// libgit2 per-read socket timeout, milliseconds, process-wide (default 60 000).
    #[serde(default = "default_git_read_timeout_ms")]
    pub git_read_timeout_ms: u32,
}

/// Upper bound (24 h) on `workspace_reload.{peek,load}_timeout_secs` and
/// `max_backoff_secs`, enforced by [`ServerConfig::validate`].
pub const MAX_WORKSPACE_RELOAD_SECS: u64 = 86_400;

fn default_peek_failure_threshold() -> u32 {
    5
}
fn default_peek_timeout_secs() -> u64 {
    30
}
fn default_load_timeout_secs() -> u64 {
    300
}
fn default_max_backoff_secs() -> u64 {
    900
}
fn default_git_connect_timeout_ms() -> u32 {
    10_000
}
fn default_git_read_timeout_ms() -> u32 {
    60_000
}

impl Default for WorkspaceReloadConfig {
    fn default() -> Self {
        Self {
            peek_failure_threshold: default_peek_failure_threshold(),
            peek_timeout_secs: default_peek_timeout_secs(),
            load_timeout_secs: default_load_timeout_secs(),
            max_backoff_secs: default_max_backoff_secs(),
            git_connect_timeout_ms: default_git_connect_timeout_ms(),
            git_read_timeout_ms: default_git_read_timeout_ms(),
        }
    }
}

/// Leader election (spec `docs/superpowers/specs/2026-10-20-leader-stale-lock-design.md`
/// § 4.1). Every other timing value is derived from the lease
/// ([`crate::leader::LeaderTiming::from_lease`]). A plain struct, so env
/// overrides (`STROEM__LEADER__LEASE_SECS=…`) coerce normally.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaderConfig {
    /// `idle_session_timeout` of the leader session, seconds (default 30).
    #[serde(default = "default_leader_lease_secs")]
    pub lease_secs: u64,
    /// How long a leader-gated loop must stay stalled or stopped before the
    /// leader releases the lock, seconds (default 30). `0` turns
    /// self-release off.
    #[serde(default = "default_self_release_after_secs")]
    pub self_release_after_secs: u64,
}

/// Bounds of `leader.lease_secs`, enforced by [`ServerConfig::validate`].
pub const MIN_LEADER_LEASE_SECS: u64 = 10;
pub const MAX_LEADER_LEASE_SECS: u64 = 3600;
/// Upper bound of `leader.self_release_after_secs`.
pub const MAX_SELF_RELEASE_AFTER_SECS: u64 = 3600;

fn default_leader_lease_secs() -> u64 {
    30
}
fn default_self_release_after_secs() -> u64 {
    30
}

impl Default for LeaderConfig {
    fn default() -> Self {
        Self {
            lease_secs: default_leader_lease_secs(),
            self_release_after_secs: default_self_release_after_secs(),
        }
    }
}

impl LeaderConfig {
    /// The election loop's timing for these settings.
    pub fn timing(&self) -> crate::leader::LeaderTiming {
        let after = self.self_release_after_secs;
        crate::leader::LeaderTiming::from_lease(
            std::time::Duration::from_secs(self.lease_secs),
            (after > 0).then(|| std::time::Duration::from_secs(after)),
        )
    }

    fn validate(&self) -> anyhow::Result<()> {
        if !(MIN_LEADER_LEASE_SECS..=MAX_LEADER_LEASE_SECS).contains(&self.lease_secs) {
            anyhow::bail!(
                "leader.lease_secs must be between {MIN_LEADER_LEASE_SECS} and \
                 {MAX_LEADER_LEASE_SECS}, got {}",
                self.lease_secs
            );
        }
        if self.self_release_after_secs > MAX_SELF_RELEASE_AFTER_SECS {
            anyhow::bail!(
                "leader.self_release_after_secs must be 0 (off) or at most \
                 {MAX_SELF_RELEASE_AFTER_SECS}, got {}",
                self.self_release_after_secs
            );
        }
        // A release build has no debug assertions: check the derived values here.
        let timing = self.timing();
        timing.check().map_err(|e| {
            anyhow::anyhow!(
                "leader.lease_secs = {} gives an invalid timing {timing:?}: {e}",
                self.lease_secs
            )
        })
    }
}

/// Pin store (spec § 5.1, § 10). Every field optional.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinStoreSection {
    /// Where bare repos and per-commit checkouts live. Must be private to
    /// ONE server process (it is locked). Default `<temp>/stroem/pins`.
    #[serde(default)]
    pub dir: Option<String>,
    /// Recently used pins kept per workspace beyond what active jobs
    /// hold. Default 5.
    #[serde(default)]
    pub keep_recent_per_workspace: Option<usize>,
    /// How long a worker's claim waits for the pins it needs to load
    /// (spec § 7.2). Past it the claim is released back to `ready` and the
    /// load goes on in the background. Keep it clearly BELOW the workers'
    /// `request_timeout_secs` (30 s by default): a claim answered after the
    /// worker gave up leaves its step `running` with nobody executing it.
    /// Default [`DEFAULT_CLAIM_PIN_LOAD_BUDGET_SECS`].
    #[serde(default)]
    pub claim_load_budget_secs: Option<u64>,
}

/// Upper bound on `pin_store.keep_recent_per_workspace`.
pub const MAX_PIN_KEEP_RECENT: usize = 1000;

/// Default `pin_store.claim_load_budget_secs`: 20 s, against the worker's
/// default `request_timeout_secs` of 30 s (`stroem-worker` `client.rs`),
/// leaving 10 s for the rest of the claim and the network.
pub const DEFAULT_CLAIM_PIN_LOAD_BUDGET_SECS: u64 = 20;
// Below the worker's default claim request timeout (30 s).
const _: () = assert!(DEFAULT_CLAIM_PIN_LOAD_BUDGET_SECS < 30);

/// Data retention configuration for cleaning up old workers, jobs, and logs
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionConfig {
    /// Hours after which inactive workers are deleted (default: disabled).
    /// Only workers with `status = 'inactive'` and `last_heartbeat` older than
    /// this threshold are removed.
    #[serde(default)]
    pub worker_hours: Option<u64>,
    /// Days after which terminal jobs and their logs are deleted (default: disabled).
    /// Only completed, failed, cancelled, or skipped jobs are removed.
    #[serde(default)]
    pub job_days: Option<u64>,
    /// How often the retention cleanup runs in seconds (default: 3600 — once per hour).
    /// The retention cleanup is rate-limited independently of the recovery sweep interval so
    /// that frequent sweeps do not trigger expensive deletion scans on every cycle.
    #[serde(default = "default_retention_interval")]
    pub interval_secs: u64,
}

fn default_heartbeat_timeout() -> u64 {
    120
}
fn default_sweep_interval() -> u64 {
    60
}
fn default_unmatched_step_timeout() -> u64 {
    30
}
fn default_retention_interval() -> u64 {
    3600
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            heartbeat_timeout_secs: 120,
            sweep_interval_secs: 60,
            unmatched_step_timeout_secs: 30,
        }
    }
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            worker_hours: None,
            job_days: None,
            interval_secs: 3600,
        }
    }
}

/// Server configuration - loaded from YAML
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub listen: String, // "0.0.0.0:8080"
    pub db: DbConfig,
    pub log_storage: LogStorageConfig,
    #[serde(default)]
    pub workspaces: HashMap<String, WorkspaceSourceDef>,
    /// Shared action/task/connection-type libraries available to all workspaces
    #[serde(default)]
    pub libraries: HashMap<String, LibraryDef>,
    /// Named git auth configs referenced by library `auth` field
    #[serde(default)]
    pub git_auth: HashMap<String, GitAuthConfig>,
    pub worker_token: String, // shared secret for worker auth
    pub auth: Option<AuthConfig>,
    #[serde(default)]
    pub recovery: RecoveryConfig,
    #[serde(default)]
    pub retention: RetentionConfig,
    /// ACL configuration (optional — when absent, all authenticated users have full access)
    pub acl: Option<AclConfig>,
    /// MCP server endpoint configuration (optional)
    pub mcp: Option<McpConfig>,
    /// Prometheus /metrics endpoint configuration (optional)
    #[serde(default)]
    pub metrics: Option<MetricsConfig>,
    /// Agent provider configuration (optional)
    pub agents: Option<AgentsConfig>,
    /// Task state snapshot configuration (optional — defaults to log archive backend)
    pub state_storage: Option<StateStorageConfig>,
    /// Artifact storage configuration (optional — defaults to log archive backend
    /// with 100 MiB per-file and 1 GiB per-job limits)
    #[serde(default)]
    pub artifact_storage: Option<ArtifactStorageConfig>,
    /// Input file (`type: file`) limits and storage (optional — defaults apply).
    #[serde(default)]
    pub input_files: Option<InputFilesConfig>,
    /// Default step timeout applied when a `FlowStep` has no `timeout` field.
    /// Capped at the same 24h limit as per-step timeouts. `None` = no default
    /// (existing behaviour: steps without timeouts run unbounded).
    #[serde(default)]
    pub default_step_timeout: Option<HumanDuration>,
    /// Default job timeout applied when a `TaskDef` has no `timeout` field.
    /// Capped at the same 7d limit as per-task timeouts. `None` = no default.
    #[serde(default)]
    pub default_job_timeout: Option<HumanDuration>,
    /// Workspace watcher reload tuning (spec § 4). Defaults apply when absent.
    #[serde(default)]
    pub workspace_reload: WorkspaceReloadConfig,
    /// Leader election timing (`leader:`).
    #[serde(default)]
    pub leader: LeaderConfig,
    /// Pinned ref store (git refs on actions/tasks/triggers). Defaults apply when absent.
    #[serde(default)]
    pub pin_store: Option<PinStoreSection>,
    /// `retry:` on a `type: task` step or action starts a new child job per
    /// attempt (task step retry spec 2026-12-09, D2). Off by default: turn it
    /// on only after every server replica runs this release. Only rows
    /// created while it is on can retry.
    #[serde(default)]
    pub task_step_retry: bool,
}

/// Resolved server defaults passed into job creation.
///
/// Bundles the timeout defaults and the input-file storage flag so we don't
/// have to thread more arguments through every `create_job_for_task` call
/// site. `Copy` + `Default` keep test callers terse: `JobDefaults::default()`.
///
/// Production paths build it with `AppState::job_defaults`, which sets
/// `input_storage` from the configured blob backend. `From<&ServerConfig>`
/// and `Default` cannot see that backend and assume storage is there.
#[derive(Debug, Clone, Copy)]
pub struct JobDefaults {
    /// Default step timeout in seconds. `None` = no default (run unbounded).
    pub step_timeout_secs: Option<i32>,
    /// Default job timeout in seconds. `None` = no default.
    pub job_timeout_secs: Option<i32>,
    /// Input-file storage is configured. When `false`, a creation whose input
    /// carries a `file` value is refused with
    /// `input_files::InputStorageUnavailable` (file inputs spec § 4.3).
    pub input_storage: bool,
    /// `ServerConfig::task_step_retry`: a `type: task` row created now gets
    /// its input template and retry budget (task step retry spec § 4.3, § 4.10).
    pub task_step_retry: bool,
}

impl Default for JobDefaults {
    fn default() -> Self {
        Self {
            step_timeout_secs: None,
            job_timeout_secs: None,
            input_storage: true,
            task_step_retry: false,
        }
    }
}

impl From<&ServerConfig> for JobDefaults {
    /// Conversion is fallible only at the `i32::try_from` cast, which
    /// validation guarantees fits (caps are well below `i32::MAX`).
    /// `input_storage` is `true`: use `AppState::job_defaults` on a server.
    fn from(config: &ServerConfig) -> Self {
        Self {
            step_timeout_secs: config.default_step_timeout.map(|d| {
                i32::try_from(d.as_secs()).expect("default_step_timeout validated to fit i32")
            }),
            job_timeout_secs: config.default_job_timeout.map(|d| {
                i32::try_from(d.as_secs()).expect("default_job_timeout validated to fit i32")
            }),
            input_storage: true,
            task_step_retry: config.task_step_retry,
        }
    }
}

/// Agent provider configuration types — defined in `stroem-agent` and re-exported here.
pub use stroem_agent::config::{AgentProviderConfig, AgentsConfig, SUPPORTED_AGENT_PROVIDERS};

impl ServerConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.worker_token.len() < 32 {
            anyhow::bail!("worker_token must be at least 32 characters");
        }
        if self.worker_token == "change-me-in-production" {
            tracing::warn!(
                "worker_token is set to the default placeholder value \
                 — replace it with a random secret before running in production"
            );
        }
        if let Some(ref auth) = self.auth {
            if auth.jwt_secret.len() < 32 {
                anyhow::bail!("jwt_secret must be at least 32 characters");
            }
            if auth.refresh_secret.len() < 32 {
                anyhow::bail!("refresh_secret must be at least 32 characters");
            }
            // OAuth 2.1 audience binding requires a stable, pinned issuer.
            // Without `base_url`, `canonical_issuer` derives the audience
            // from request headers — spoofable via `X-Forwarded-Host` and
            // host-name-dependent (a request via a private DNS name vs. a
            // public one mints differently-aud'd tokens). Require it
            // whenever MCP-with-auth is wired up so the policy is one
            // string in config, not a per-request derivation.
            if self.mcp.as_ref().is_some_and(|m| m.enabled) && auth.base_url.is_none() {
                anyhow::bail!(
                    "auth.base_url is required when mcp.enabled = true \
                     (it pins the OAuth issuer and audience claims)"
                );
            }
        }
        if self.recovery.heartbeat_timeout_secs < 10 {
            anyhow::bail!("heartbeat_timeout_secs must be at least 10");
        }
        if self.recovery.sweep_interval_secs < 5 {
            anyhow::bail!("sweep_interval_secs must be at least 5");
        }
        if self.recovery.unmatched_step_timeout_secs < 5 {
            anyhow::bail!("unmatched_step_timeout_secs must be at least 5");
        }
        self.log_storage.read.validate()?;
        if let Some(hours) = self.retention.worker_hours {
            if hours < 1 {
                anyhow::bail!("retention.worker_hours must be at least 1");
            }
        }
        if let Some(days) = self.retention.job_days {
            if days < 1 {
                anyhow::bail!("retention.job_days must be at least 1");
            }
        }
        // Zero is already rejected by HumanDuration's deserializer, so we only
        // need to enforce the upper bounds. The cap constants live in
        // `stroem-common::validation` and are shared with the per-step /
        // per-task timeout checks so the two paths can't drift.
        if let Some(ref t) = self.default_step_timeout {
            if t.as_secs() > MAX_STEP_TIMEOUT_SECS {
                anyhow::bail!(
                    "default_step_timeout {}s exceeds maximum of {}s (24h)",
                    t.as_secs(),
                    MAX_STEP_TIMEOUT_SECS
                );
            }
        }
        if let Some(ref t) = self.default_job_timeout {
            if t.as_secs() > MAX_JOB_TIMEOUT_SECS {
                anyhow::bail!(
                    "default_job_timeout {}s exceeds maximum of {}s (7d)",
                    t.as_secs(),
                    MAX_JOB_TIMEOUT_SECS
                );
            }
        }
        if let Some(ref agents) = self.agents {
            for (name, provider) in &agents.providers {
                if !SUPPORTED_AGENT_PROVIDERS.contains(&provider.provider_type.as_str()) {
                    anyhow::bail!(
                        "Agent provider '{}' has unknown type: '{}' (supported: {})",
                        name,
                        provider.provider_type,
                        SUPPORTED_AGENT_PROVIDERS.join(", ")
                    );
                }
                if provider.max_retries > 10 {
                    anyhow::bail!(
                        "Agent provider '{}' max_retries must be at most 10, got {}",
                        name,
                        provider.max_retries
                    );
                }
            }
        }
        let r = &self.workspace_reload;
        if r.peek_failure_threshold == 0 {
            anyhow::bail!("workspace_reload.peek_failure_threshold must be at least 1");
        }
        if r.peek_timeout_secs == 0 || r.load_timeout_secs == 0 || r.max_backoff_secs == 0 {
            anyhow::bail!("workspace_reload timeouts and max_backoff_secs must be at least 1");
        }
        // Bounded so every `Instant + Duration` derived from them is
        // representable (spec § 4.5).
        for (field, value) in [
            ("peek_timeout_secs", r.peek_timeout_secs),
            ("load_timeout_secs", r.load_timeout_secs),
            ("max_backoff_secs", r.max_backoff_secs),
        ] {
            if value > MAX_WORKSPACE_RELOAD_SECS {
                anyhow::bail!(
                    "workspace_reload.{field} must be at most {MAX_WORKSPACE_RELOAD_SECS} (24h), got {value}"
                );
            }
        }
        let c_int_max = i32::MAX as u32;
        if r.git_connect_timeout_ms == 0
            || r.git_read_timeout_ms == 0
            || r.git_connect_timeout_ms > c_int_max
            || r.git_read_timeout_ms > c_int_max
        {
            anyhow::bail!("workspace_reload git timeouts must be between 1 and {c_int_max} ms");
        }
        self.leader.validate()?;
        if let Some(f) = &self.input_files {
            for (key, value) in [
                ("max_file_bytes", f.max_file_bytes),
                ("upload_ttl_secs", f.upload_ttl_secs),
                ("upload_url_ttl_secs", f.upload_url_ttl_secs),
                ("mcp_inline_max_bytes", f.mcp_inline_max_bytes),
            ] {
                if value == 0 {
                    anyhow::bail!("input_files.{key} must be greater than 0");
                }
            }
            if f.mcp_inline_max_bytes > MAX_MCP_INLINE_BYTES {
                anyhow::bail!(
                    "input_files.mcp_inline_max_bytes must be at most {MAX_MCP_INLINE_BYTES} (the base64 form must fit the 2 MiB /mcp body limit), got {}",
                    f.mcp_inline_max_bytes
                );
            }
            if f.upload_ttl_secs > MAX_UPLOAD_TTL_SECS {
                anyhow::bail!(
                    "input_files.upload_ttl_secs must be at most {MAX_UPLOAD_TTL_SECS} (30 days), got {}",
                    f.upload_ttl_secs
                );
            }
            if f.upload_url_ttl_secs > MAX_UPLOAD_URL_TTL_SECS {
                anyhow::bail!(
                    "input_files.upload_url_ttl_secs must be at most {MAX_UPLOAD_URL_TTL_SECS} (24 hours), got {}",
                    f.upload_url_ttl_secs
                );
            }
            if f.max_file_bytes > MAX_INPUT_FILE_BYTES {
                anyhow::bail!(
                    "input_files.max_file_bytes must be at most {MAX_INPUT_FILE_BYTES} ({S3_MAX_PARTS} S3 parts of {} bytes), got {}",
                    crate::input_files::stream::S3_PART_BYTES,
                    f.max_file_bytes
                );
            }
        }
        if let Some(p) = &self.pin_store {
            if p.dir.as_deref().is_some_and(str::is_empty) {
                anyhow::bail!("pin_store.dir must not be empty");
            }
            if let Some(n) = p.keep_recent_per_workspace {
                if n > MAX_PIN_KEEP_RECENT {
                    anyhow::bail!(
                        "pin_store.keep_recent_per_workspace must be at most {MAX_PIN_KEEP_RECENT}, got {n}"
                    );
                }
            }
            if let Some(secs) = p.claim_load_budget_secs {
                if secs == 0 || secs > MAX_WORKSPACE_RELOAD_SECS {
                    anyhow::bail!(
                        "pin_store.claim_load_budget_secs must be between 1 and \
                         {MAX_WORKSPACE_RELOAD_SECS}, got {secs}"
                    );
                }
            }
        }
        Ok(())
    }

    /// `pin_store.claim_load_budget_secs`, or its default: how long a claim
    /// waits for its pins to load before it releases the step (spec § 7.2).
    pub fn claim_pin_load_budget(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.pin_store
                .as_ref()
                .and_then(|p| p.claim_load_budget_secs)
                .unwrap_or(DEFAULT_CLAIM_PIN_LOAD_BUDGET_SECS),
        )
    }
}

/// Log HA-relevant diagnostics at startup.
///
/// Emits presence-only information about JWT secrets to confirm they are
/// loaded, without logging any value that could serve as an offline oracle
/// for guessing weak secrets in multi-tenant SIEM environments.
/// No-op when auth isn't configured.
pub fn log_ha_diagnostics(config: &ServerConfig) {
    if let Some(auth) = &config.auth {
        if !auth.rate_limit.enabled {
            tracing::warn!(
                "Auth rate limiting is DISABLED via auth.rate_limit.enabled = false. \
                 This removes brute-force protection on login/refresh and must only be used for tests."
            );
        }
    }
    if let Some(auth) = &config.auth {
        tracing::info!(
            "HA: auth.jwt_secret loaded (len={}). All replicas MUST share this value — verify via your secret-management workflow.",
            auth.jwt_secret.len()
        );
        tracing::info!(
            "HA: auth.refresh_secret loaded (len={}). Same: must match across replicas.",
            auth.refresh_secret.len()
        );
    } else {
        tracing::info!("HA: auth disabled — no JWT secrets to synchronize across replicas");
    }
}

/// Load server config from a YAML file with STROEM__ env var overrides.
pub fn load_config(path: &str) -> anyhow::Result<ServerConfig> {
    use anyhow::Context;
    let config: ServerConfig = config::Config::builder()
        .add_source(config::File::new(path, config::FileFormat::Yaml))
        .add_source(
            config::Environment::with_prefix("STROEM")
                .prefix_separator("__")
                .separator("__"),
        )
        .build()
        .with_context(|| format!("Failed to build config from: {}", path))?
        .try_deserialize()
        .with_context(|| format!("Failed to deserialize config from: {}", path))?;
    config.validate()?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_config_folder_workspace() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://user:pass@localhost:5432/stroem"
log_storage:
  local_dir: "/var/stroem/logs"
workspaces:
  default:
    type: folder
    path: "/var/stroem/workspace"
worker_token: "secret-token-123"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.listen, "0.0.0.0:8080");
        assert_eq!(config.db.url, "postgres://user:pass@localhost:5432/stroem");
        assert_eq!(config.log_storage.local_dir, "/var/stroem/logs");
        assert_eq!(config.workspaces.len(), 1);
        match &config.workspaces["default"] {
            WorkspaceSourceDef::Folder { path, .. } => {
                assert_eq!(path, "/var/stroem/workspace");
            }
            _ => panic!("Expected folder workspace"),
        }
        assert_eq!(config.worker_token, "secret-token-123");
        assert!(config.auth.is_none());
    }

    #[test]
    fn test_workspace_triggers_default_true() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  local:
    type: folder
    path: "./workspace"
  remote:
    type: git
    url: "https://github.com/org/repo.git"
worker_token: "secret-token-123"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(config.workspaces["local"].triggers_enabled());
        assert!(config.workspaces["remote"].triggers_enabled());
    }

    #[test]
    fn test_workspace_triggers_false_parses_for_both_source_types() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  local:
    type: folder
    path: "./workspace"
    triggers: false
  remote:
    type: git
    url: "https://github.com/org/repo.git"
    triggers: false
worker_token: "secret-token-123"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(!config.workspaces["local"].triggers_enabled());
        assert!(!config.workspaces["remote"].triggers_enabled());
        match &config.workspaces["local"] {
            WorkspaceSourceDef::Folder { path, .. } => assert_eq!(path, "./workspace"),
            _ => panic!("Expected folder workspace"),
        }
    }

    #[test]
    fn test_workspace_triggers_rejects_non_bool() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  local:
    type: folder
    path: "./workspace"
    triggers: "maybe"
worker_token: "secret-token-123"
"#;
        assert!(serde_yaml::from_str::<ServerConfig>(yaml).is_err());
    }

    #[test]
    fn test_workspace_display_name_and_description_absent_by_default() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  local:
    type: folder
    path: "./workspace"
  remote:
    type: git
    url: "https://github.com/org/repo.git"
worker_token: "secret-token-123"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        for name in ["local", "remote"] {
            assert_eq!(config.workspaces[name].display_name(), None);
            assert_eq!(config.workspaces[name].description(), None);
        }
    }

    #[test]
    fn test_workspace_display_name_and_description_parse_for_both_source_types() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  local:
    type: folder
    path: "./workspace"
    display_name: "Local jobs"
    description: "Jobs from the local folder"
  remote:
    type: git
    url: "https://github.com/org/repo.git"
    display_name: "Data platform"
    description: "Nightly ETL jobs and reports"
worker_token: "secret-token-123"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            config.workspaces["local"].display_name(),
            Some("Local jobs")
        );
        assert_eq!(
            config.workspaces["local"].description(),
            Some("Jobs from the local folder")
        );
        assert_eq!(
            config.workspaces["remote"].display_name(),
            Some("Data platform")
        );
        assert_eq!(
            config.workspaces["remote"].description(),
            Some("Nightly ETL jobs and reports")
        );
        // The source fields are untouched.
        match &config.workspaces["remote"] {
            WorkspaceSourceDef::Git { url, .. } => {
                assert_eq!(url, "https://github.com/org/repo.git")
            }
            _ => panic!("Expected git workspace"),
        }
    }

    #[test]
    fn test_workspace_display_name_blank_counts_as_unset() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  local:
    type: folder
    path: "./workspace"
    display_name: "   "
    description: ""
worker_token: "secret-token-123"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.workspaces["local"].display_name(), None);
        assert_eq!(config.workspaces["local"].description(), None);
    }

    #[test]
    fn test_workspace_display_name_is_trimmed() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  local:
    type: folder
    path: "./workspace"
    display_name: "  Local jobs  "
worker_token: "secret-token-123"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            config.workspaces["local"].display_name(),
            Some("Local jobs")
        );
    }

    #[test]
    fn test_parse_multiple_workspaces() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
  data-team:
    type: git
    url: "https://github.com/org/data-workflows.git"
    ref: main
    poll_interval_secs: 120
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.workspaces.len(), 2);
        match &config.workspaces["default"] {
            WorkspaceSourceDef::Folder { path, .. } => assert_eq!(path, "./workspace"),
            _ => panic!("Expected folder"),
        }
        match &config.workspaces["data-team"] {
            WorkspaceSourceDef::Git {
                url,
                git_ref,
                poll_interval_secs,
                auth,
                ..
            } => {
                assert_eq!(url, "https://github.com/org/data-workflows.git");
                assert_eq!(git_ref, "main");
                assert_eq!(*poll_interval_secs, 120);
                assert!(auth.is_none());
            }
            _ => panic!("Expected git"),
        }
    }

    #[test]
    fn test_parse_git_workspace_with_auth() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  private:
    type: git
    url: "git@github.com:org/private.git"
    auth:
      type: ssh_key
      key_path: "/home/user/.ssh/id_rsa"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        match &config.workspaces["private"] {
            WorkspaceSourceDef::Git {
                url,
                git_ref,
                poll_interval_secs,
                auth,
                ..
            } => {
                assert_eq!(url, "git@github.com:org/private.git");
                assert_eq!(git_ref, "main"); // default
                assert_eq!(*poll_interval_secs, 60); // default
                let auth = auth.as_ref().unwrap();
                assert_eq!(auth.auth_type, "ssh_key");
                assert_eq!(auth.key_path.as_deref(), Some("/home/user/.ssh/id_rsa"));
            }
            _ => panic!("Expected git"),
        }
    }

    #[test]
    fn test_parse_git_workspace_with_token_auth() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  private:
    type: git
    url: "https://github.com/org/private.git"
    ref: develop
    auth:
      type: token
      token: "ghp_xxxx"
      username: "x-access-token"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        match &config.workspaces["private"] {
            WorkspaceSourceDef::Git { auth, git_ref, .. } => {
                assert_eq!(git_ref, "develop");
                let auth = auth.as_ref().unwrap();
                assert_eq!(auth.auth_type, "token");
                assert_eq!(auth.token.as_deref(), Some("ghp_xxxx"));
                assert_eq!(auth.username.as_deref(), Some("x-access-token"));
            }
            _ => panic!("Expected git"),
        }
    }

    #[test]
    fn test_parse_config_with_s3() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
  s3:
    bucket: "my-stroem-logs"
    region: "eu-west-1"
    prefix: "logs/"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let s3 = config.log_storage.s3.unwrap();
        assert_eq!(s3.bucket, "my-stroem-logs");
        assert_eq!(s3.region, "eu-west-1");
        assert_eq!(s3.prefix, "logs/");
        assert!(s3.endpoint.is_none());
    }

    #[test]
    fn test_parse_config_without_s3() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(config.log_storage.s3.is_none());
    }

    #[test]
    fn test_parse_config_s3_with_endpoint() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
  s3:
    bucket: "stroem-logs"
    region: "us-east-1"
    endpoint: "http://minio:9000"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let s3 = config.log_storage.s3.unwrap();
        assert_eq!(s3.bucket, "stroem-logs");
        assert_eq!(s3.region, "us-east-1");
        assert_eq!(s3.prefix, ""); // default
        assert_eq!(s3.endpoint.as_deref(), Some("http://minio:9000"));
    }

    #[test]
    fn test_parse_config_with_auth() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
auth:
  jwt_secret: "my-jwt-secret"
  refresh_secret: "my-refresh-secret"
  providers:
    internal:
      provider_type: "internal"
  initial_user:
    email: "admin@example.com"
    password: "changeme"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let auth = config.auth.unwrap();
        assert_eq!(auth.jwt_secret, "my-jwt-secret");
        assert_eq!(auth.refresh_secret, "my-refresh-secret");
        assert!(auth.providers.contains_key("internal"));
        assert_eq!(auth.providers["internal"].provider_type, "internal");
        let initial = auth.initial_user.unwrap();
        assert_eq!(initial.email, "admin@example.com");
        assert_eq!(initial.password, "changeme");
    }

    #[test]
    fn test_parse_config_with_auth_no_initial_user() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
auth:
  jwt_secret: "secret"
  refresh_secret: "refresh"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let auth = config.auth.unwrap();
        assert_eq!(auth.jwt_secret, "secret");
        assert!(auth.initial_user.is_none());
        assert!(auth.providers.is_empty());
    }

    #[test]
    fn test_parse_missing_workspaces_field_defaults_to_empty() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(
            config.workspaces.is_empty(),
            "Config without workspaces field should default to empty"
        );
    }

    #[test]
    fn test_parse_empty_workspaces_succeeds() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {}
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(config.workspaces.is_empty());
    }

    #[test]
    fn test_parse_unknown_workspace_type_fails() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: s3
    bucket: my-bucket
worker_token: "token"
"#;
        let result = serde_yaml::from_str::<ServerConfig>(yaml);
        assert!(result.is_err(), "Unknown workspace type should fail");
    }

    #[test]
    fn test_parse_missing_db_url_fails() {
        let yaml = r#"
listen: "0.0.0.0:8080"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
"#;
        let result = serde_yaml::from_str::<ServerConfig>(yaml);
        assert!(result.is_err(), "Config without db section should fail");
    }

    #[test]
    fn test_parse_missing_worker_token_fails() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
"#;
        let result = serde_yaml::from_str::<ServerConfig>(yaml);
        assert!(result.is_err(), "Config without worker_token should fail");
    }

    #[test]
    fn test_parse_git_workspace_defaults() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  repo:
    type: git
    url: "https://github.com/org/repo.git"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        match &config.workspaces["repo"] {
            WorkspaceSourceDef::Git {
                url,
                git_ref,
                poll_interval_secs,
                auth,
                ..
            } => {
                assert_eq!(url, "https://github.com/org/repo.git");
                assert_eq!(git_ref, "main");
                assert_eq!(*poll_interval_secs, 60);
                assert!(auth.is_none());
            }
            _ => panic!("Expected git workspace"),
        }
    }

    #[test]
    fn test_parse_git_workspace_missing_url_fails() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  repo:
    type: git
    ref: main
worker_token: "token"
"#;
        let result = serde_yaml::from_str::<ServerConfig>(yaml);
        assert!(result.is_err(), "Git workspace without url should fail");
    }

    #[test]
    fn test_parse_folder_workspace_missing_path_fails() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
worker_token: "token"
"#;
        let result = serde_yaml::from_str::<ServerConfig>(yaml);
        assert!(result.is_err(), "Folder workspace without path should fail");
    }

    #[test]
    fn test_parse_git_auth_ssh_key_without_key_path() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  private:
    type: git
    url: "git@github.com:org/private.git"
    auth:
      type: ssh_key
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        match &config.workspaces["private"] {
            WorkspaceSourceDef::Git { auth, .. } => {
                let auth = auth.as_ref().unwrap();
                assert_eq!(auth.auth_type, "ssh_key");
                assert!(auth.key_path.is_none());
            }
            _ => panic!("Expected git workspace"),
        }
    }

    #[test]
    fn test_parse_git_auth_token_without_username() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  private:
    type: git
    url: "https://github.com/org/private.git"
    auth:
      type: token
      token: "ghp_xxxx"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        match &config.workspaces["private"] {
            WorkspaceSourceDef::Git { auth, .. } => {
                let auth = auth.as_ref().unwrap();
                assert_eq!(auth.auth_type, "token");
                assert_eq!(auth.token.as_deref(), Some("ghp_xxxx"));
                assert!(auth.username.is_none());
            }
            _ => panic!("Expected git workspace"),
        }
    }

    #[test]
    fn test_parse_config_with_many_workspaces() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  local-dev:
    type: folder
    path: "/opt/workflows"
  data-team:
    type: git
    url: "https://github.com/org/data-workflows.git"
    ref: main
  ml-team:
    type: git
    url: "git@github.com:org/ml-workflows.git"
    ref: production
    poll_interval_secs: 300
    auth:
      type: ssh_key
      key_path: "/keys/ml-deploy"
  infra-team:
    type: git
    url: "https://gitlab.com/org/infra-workflows.git"
    ref: stable
    auth:
      type: token
      token: "glpat-xxxx"
      username: "oauth2"
  scratch:
    type: folder
    path: "/tmp/workflows"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.workspaces.len(), 5);

        match &config.workspaces["local-dev"] {
            WorkspaceSourceDef::Folder { path, .. } => assert_eq!(path, "/opt/workflows"),
            _ => panic!("Expected folder"),
        }

        match &config.workspaces["data-team"] {
            WorkspaceSourceDef::Git {
                url, git_ref, auth, ..
            } => {
                assert_eq!(url, "https://github.com/org/data-workflows.git");
                assert_eq!(git_ref, "main");
                assert!(auth.is_none());
            }
            _ => panic!("Expected git"),
        }

        match &config.workspaces["ml-team"] {
            WorkspaceSourceDef::Git {
                url,
                git_ref,
                poll_interval_secs,
                auth,
                ..
            } => {
                assert_eq!(url, "git@github.com:org/ml-workflows.git");
                assert_eq!(git_ref, "production");
                assert_eq!(*poll_interval_secs, 300);
                let auth = auth.as_ref().unwrap();
                assert_eq!(auth.auth_type, "ssh_key");
                assert_eq!(auth.key_path.as_deref(), Some("/keys/ml-deploy"));
            }
            _ => panic!("Expected git"),
        }

        match &config.workspaces["infra-team"] {
            WorkspaceSourceDef::Git { auth, .. } => {
                let auth = auth.as_ref().unwrap();
                assert_eq!(auth.auth_type, "token");
                assert_eq!(auth.token.as_deref(), Some("glpat-xxxx"));
                assert_eq!(auth.username.as_deref(), Some("oauth2"));
            }
            _ => panic!("Expected git"),
        }

        match &config.workspaces["scratch"] {
            WorkspaceSourceDef::Folder { path, .. } => assert_eq!(path, "/tmp/workflows"),
            _ => panic!("Expected folder"),
        }
    }

    #[test]
    fn test_parse_oidc_provider_with_default_groups() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {}
worker_token: "token"
auth:
  jwt_secret: "secret"
  refresh_secret: "refresh"
  base_url: "https://stroem.company.com"
  providers:
    google:
      provider_type: "oidc"
      display_name: "Google"
      issuer_url: "https://accounts.google.com"
      client_id: "id"
      client_secret: "secret"
      default_groups: [employees, deploy]
    contractors:
      provider_type: "oidc"
      issuer_url: "https://contractor-idp.example"
      client_id: "id"
      client_secret: "secret"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let providers = &config.auth.unwrap().providers;
        assert_eq!(
            providers["google"].default_groups,
            vec!["employees", "deploy"]
        );
        // Empty by default when omitted — this is the common case.
        assert!(providers["contractors"].default_groups.is_empty());
    }

    #[test]
    fn test_parse_config_with_oidc_provider() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
auth:
  jwt_secret: "secret"
  refresh_secret: "refresh"
  base_url: "https://stroem.company.com"
  providers:
    internal:
      provider_type: "internal"
    google:
      provider_type: "oidc"
      display_name: "Google"
      issuer_url: "https://accounts.google.com"
      client_id: "123456.apps.googleusercontent.com"
      client_secret: "GOCSPX-secret"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let auth = config.auth.unwrap();
        assert_eq!(auth.base_url.as_deref(), Some("https://stroem.company.com"));
        assert_eq!(auth.providers.len(), 2);

        let internal = &auth.providers["internal"];
        assert_eq!(internal.provider_type, "internal");

        let google = &auth.providers["google"];
        assert_eq!(google.provider_type, "oidc");
        assert_eq!(google.display_name.as_deref(), Some("Google"));
        assert_eq!(
            google.issuer_url.as_deref(),
            Some("https://accounts.google.com")
        );
        assert_eq!(
            google.client_id.as_deref(),
            Some("123456.apps.googleusercontent.com")
        );
        assert_eq!(google.client_secret.as_deref(), Some("GOCSPX-secret"));
    }

    #[test]
    fn test_parse_config_recovery_defaults() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.recovery.heartbeat_timeout_secs, 120);
        assert_eq!(config.recovery.sweep_interval_secs, 60);
        assert_eq!(config.recovery.unmatched_step_timeout_secs, 30);
    }

    #[test]
    fn test_parse_config_recovery_custom() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
recovery:
  heartbeat_timeout_secs: 300
  sweep_interval_secs: 30
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.recovery.heartbeat_timeout_secs, 300);
        assert_eq!(config.recovery.sweep_interval_secs, 30);
    }

    #[test]
    fn test_parse_config_recovery_partial() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
recovery:
  heartbeat_timeout_secs: 180
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.recovery.heartbeat_timeout_secs, 180);
        assert_eq!(config.recovery.sweep_interval_secs, 60); // default
    }

    #[test]
    fn test_parse_config_oidc_display_name_defaults() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "token"
auth:
  jwt_secret: "secret"
  refresh_secret: "refresh"
  providers:
    google:
      provider_type: "oidc"
      issuer_url: "https://accounts.google.com"
      client_id: "id"
      client_secret: "secret"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let auth = config.auth.unwrap();
        let google = &auth.providers["google"];
        // display_name is optional (defaults to None, handled at runtime)
        assert!(google.display_name.is_none());
        // base_url is optional
        assert!(auth.base_url.is_none());
    }

    /// Serialize access to env vars in tests to avoid races between parallel tests
    static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_env_override_db_url() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://placeholder:5432/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {}
worker_token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, yaml.as_bytes()).unwrap();
        std::io::Write::flush(&mut file).unwrap();

        // SAFETY: test-only, serialized by ENV_MUTEX
        unsafe {
            std::env::set_var("STROEM__DB__URL", "postgres://overridden:5432/stroem");
            std::env::set_var(
                "STROEM__WORKER_TOKEN",
                "env-token-that-is-long-enough-for-validation",
            );
        }

        let config = load_config(file.path().to_str().unwrap()).unwrap();

        unsafe {
            std::env::remove_var("STROEM__DB__URL");
            std::env::remove_var("STROEM__WORKER_TOKEN");
        }

        assert_eq!(config.db.url, "postgres://overridden:5432/stroem");
        assert_eq!(
            config.worker_token,
            "env-token-that-is-long-enough-for-validation"
        );
        // Non-overridden values preserved from YAML
        assert_eq!(config.listen, "0.0.0.0:8080");
        assert_eq!(config.log_storage.local_dir, "./logs");
    }

    #[test]
    fn test_env_override_workspace_triggers() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://placeholder:5432/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, yaml.as_bytes()).unwrap();
        std::io::Write::flush(&mut file).unwrap();

        // SAFETY: test-only, serialized by ENV_MUTEX
        unsafe {
            std::env::set_var("STROEM__WORKSPACES__DEFAULT__TRIGGERS", "false");
        }

        let config = load_config(file.path().to_str().unwrap());

        unsafe {
            std::env::remove_var("STROEM__WORKSPACES__DEFAULT__TRIGGERS");
        }

        let config = config.unwrap();
        assert!(!config.workspaces["default"].triggers_enabled());
        // The source itself is untouched by the override.
        match &config.workspaces["default"] {
            WorkspaceSourceDef::Folder { path, .. } => assert_eq!(path, "./workspace"),
            _ => panic!("Expected folder workspace"),
        }
    }

    #[test]
    fn test_env_override_workspace_display_name_and_description() {
        let _lock = ENV_MUTEX.lock().unwrap();
        // `default` sets display_name in YAML (env overrides it) and has no
        // description (env adds it); `remote` is a git source set via YAML only.
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://placeholder:5432/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
    display_name: "From YAML"
  remote:
    type: git
    url: "https://github.com/org/repo.git"
    display_name: "Data platform"
    description: "Nightly ETL jobs and reports"
worker_token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, yaml.as_bytes()).unwrap();
        std::io::Write::flush(&mut file).unwrap();

        // SAFETY: test-only, serialized by ENV_MUTEX
        unsafe {
            std::env::set_var("STROEM__WORKSPACES__DEFAULT__DISPLAY_NAME", "From env");
            std::env::set_var("STROEM__WORKSPACES__DEFAULT__DESCRIPTION", "2024 jobs");
        }

        let config = load_config(file.path().to_str().unwrap());

        unsafe {
            std::env::remove_var("STROEM__WORKSPACES__DEFAULT__DISPLAY_NAME");
            std::env::remove_var("STROEM__WORKSPACES__DEFAULT__DESCRIPTION");
        }

        let config = config.unwrap();
        assert_eq!(
            config.workspaces["default"].display_name(),
            Some("From env")
        );
        assert_eq!(
            config.workspaces["default"].description(),
            Some("2024 jobs")
        );
        assert_eq!(
            config.workspaces["remote"].display_name(),
            Some("Data platform")
        );
        assert_eq!(
            config.workspaces["remote"].description(),
            Some("Nightly ETL jobs and reports")
        );
        match &config.workspaces["default"] {
            WorkspaceSourceDef::Folder { path, .. } => assert_eq!(path, "./workspace"),
            _ => panic!("Expected folder workspace"),
        }
    }

    const RATE_LIMIT_AUTH_BASE: &str = r#"
  jwt_secret: "the-quick-brown-fox-needs-32-chars!"
  refresh_secret: "another-secret-for-refresh-32-ch"
"#;

    fn rate_limit_yaml(auth_extra: &str) -> String {
        format!(
            r#"listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost:5432/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {{}}
worker_token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
auth:{RATE_LIMIT_AUTH_BASE}{auth_extra}"#
        )
    }

    fn load_yaml_str(yaml: &str) -> ServerConfig {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, yaml.as_bytes()).unwrap();
        std::io::Write::flush(&mut file).unwrap();
        load_config(file.path().to_str().unwrap()).unwrap()
    }

    #[test]
    fn test_auth_rate_limit_enabled_when_absent() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let config = load_yaml_str(&rate_limit_yaml(""));
        assert!(config.auth.unwrap().rate_limit.enabled);
    }

    #[test]
    fn test_auth_rate_limit_enabled_when_section_empty() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let config = load_yaml_str(&rate_limit_yaml("  rate_limit: {}\n"));
        assert!(config.auth.unwrap().rate_limit.enabled);
    }

    #[test]
    fn test_auth_rate_limit_disabled_by_yaml() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let config = load_yaml_str(&rate_limit_yaml("  rate_limit:\n    enabled: false\n"));
        assert!(!config.auth.unwrap().rate_limit.enabled);
    }

    #[test]
    fn test_env_override_auth_rate_limit_disabled() {
        let _lock = ENV_MUTEX.lock().unwrap();
        // SAFETY: test-only, serialized by ENV_MUTEX
        unsafe {
            std::env::set_var("STROEM__AUTH__RATE_LIMIT__ENABLED", "false");
        }
        let config = std::panic::catch_unwind(|| load_yaml_str(&rate_limit_yaml("")));
        unsafe {
            std::env::remove_var("STROEM__AUTH__RATE_LIMIT__ENABLED");
        }
        assert!(!config.unwrap().auth.unwrap().rate_limit.enabled);
    }

    #[test]
    fn test_env_override_listen() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost:5432/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {}
worker_token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, yaml.as_bytes()).unwrap();
        std::io::Write::flush(&mut file).unwrap();

        // SAFETY: test-only, serialized by ENV_MUTEX
        unsafe {
            std::env::set_var("STROEM__LISTEN", "0.0.0.0:9090");
        }

        let config = load_config(file.path().to_str().unwrap()).unwrap();

        unsafe {
            std::env::remove_var("STROEM__LISTEN");
        }

        assert_eq!(config.listen, "0.0.0.0:9090");
    }

    #[test]
    fn test_parse_config_with_folder_library() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
libraries:
  local-lib:
    type: folder
    path: "/shared/stroem-libraries/notifications"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.libraries.len(), 1);
        match &config.libraries["local-lib"] {
            LibraryDef::Folder { path } => {
                assert_eq!(path, "/shared/stroem-libraries/notifications");
            }
            _ => panic!("Expected folder library"),
        }
    }

    #[test]
    fn test_parse_config_with_git_library() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
libraries:
  common:
    type: git
    url: https://github.com/org/stroem-common-library.git
    ref: v1.2.0
    auth: my-git-token
git_auth:
  my-git-token:
    type: token
    token: "ghp_xxxx"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.libraries.len(), 1);
        match &config.libraries["common"] {
            LibraryDef::Git { url, git_ref, auth } => {
                assert_eq!(url, "https://github.com/org/stroem-common-library.git");
                assert_eq!(git_ref, "v1.2.0");
                assert_eq!(auth.as_deref(), Some("my-git-token"));
            }
            _ => panic!("Expected git library"),
        }
        assert_eq!(config.git_auth.len(), 1);
        let auth = &config.git_auth["my-git-token"];
        assert_eq!(auth.auth_type, "token");
        assert_eq!(auth.token.as_deref(), Some("ghp_xxxx"));
    }

    #[test]
    fn test_parse_config_git_library_defaults() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {}
libraries:
  common:
    type: git
    url: https://github.com/org/lib.git
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        match &config.libraries["common"] {
            LibraryDef::Git { url, git_ref, auth } => {
                assert_eq!(url, "https://github.com/org/lib.git");
                assert_eq!(git_ref, "main"); // default
                assert!(auth.is_none());
            }
            _ => panic!("Expected git library"),
        }
    }

    #[test]
    fn test_parse_config_no_libraries_defaults_empty() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {}
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(config.libraries.is_empty());
        assert!(config.git_auth.is_empty());
    }

    fn valid_32char_token() -> &'static str {
        "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4"
    }

    #[test]
    fn test_server_config_deny_unknown_fields() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {}
worker_token: "token"
unknown_field: "should fail"
"#;
        let result = serde_yaml::from_str::<ServerConfig>(yaml);
        assert!(result.is_err(), "Unknown fields should be rejected");
    }

    #[test]
    fn test_server_config_validate_short_worker_token() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {}
worker_token: "short"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("worker_token"),
            "Error should mention worker_token: {}",
            err
        );
    }

    #[test]
    fn test_server_config_validate_short_jwt_secret() {
        let token = valid_32char_token();
        let yaml = format!(
            r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {{}}
worker_token: "{token}"
auth:
  jwt_secret: "short"
  refresh_secret: "{token}"
"#
        );
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("jwt_secret"),
            "Error should mention jwt_secret: {}",
            err
        );
    }

    #[test]
    fn test_server_config_validate_short_refresh_secret() {
        let token = valid_32char_token();
        let yaml = format!(
            r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {{}}
worker_token: "{token}"
auth:
  jwt_secret: "{token}"
  refresh_secret: "short"
"#
        );
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("refresh_secret"),
            "Error should mention refresh_secret: {}",
            err
        );
    }

    #[test]
    fn test_server_config_validate_valid() {
        let token = valid_32char_token();
        let yaml = format!(
            r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {{}}
worker_token: "{token}"
auth:
  jwt_secret: "{token}"
  refresh_secret: "{token}"
"#
        );
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_parse_config_multiple_libraries() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {}
libraries:
  common:
    type: git
    url: https://github.com/org/common.git
    ref: v1.0.0
  local-lib:
    type: folder
    path: /shared/libs
  infra:
    type: git
    url: https://github.com/org/infra.git
    ref: main
    auth: gh-token
git_auth:
  gh-token:
    type: token
    token: "ghp_xxxx"
    username: "x-access-token"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.libraries.len(), 3);
        assert!(matches!(
            &config.libraries["common"],
            LibraryDef::Git { .. }
        ));
        assert!(matches!(
            &config.libraries["local-lib"],
            LibraryDef::Folder { .. }
        ));
        assert!(matches!(&config.libraries["infra"], LibraryDef::Git { .. }));
        assert_eq!(config.git_auth.len(), 1);
    }

    // ─── Boundary validation tests ────────────────────────────────────────────

    fn make_valid_server_config(worker_token: &str) -> ServerConfig {
        let yaml = format!(
            r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {{}}
worker_token: "{worker_token}"
"#
        );
        serde_yaml::from_str(&yaml).unwrap()
    }

    fn make_valid_server_config_with_auth(worker_token: &str, jwt_secret: &str) -> ServerConfig {
        let yaml = format!(
            r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {{}}
worker_token: "{worker_token}"
auth:
  jwt_secret: "{jwt_secret}"
  refresh_secret: "{worker_token}"
"#
        );
        serde_yaml::from_str(&yaml).unwrap()
    }

    fn make_valid_server_config_with_recovery(
        heartbeat_timeout_secs: u64,
        sweep_interval_secs: u64,
    ) -> ServerConfig {
        let token = valid_32char_token();
        let yaml = format!(
            r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {{}}
worker_token: "{token}"
recovery:
  heartbeat_timeout_secs: {heartbeat_timeout_secs}
  sweep_interval_secs: {sweep_interval_secs}
"#
        );
        serde_yaml::from_str(&yaml).unwrap()
    }

    #[test]
    fn test_validate_worker_token_exactly_32_chars() {
        // Exactly 32 characters — must pass
        let token: String = "a".repeat(32);
        let config = make_valid_server_config(&token);
        assert!(
            config.validate().is_ok(),
            "32-char worker_token should pass validation"
        );
    }

    #[test]
    fn test_validate_worker_token_31_chars_fails() {
        // 31 characters — must fail (below the 32-char minimum)
        let token: String = "a".repeat(31);
        let config = make_valid_server_config(&token);
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("worker_token"),
            "Error should mention worker_token: {}",
            err
        );
    }

    #[test]
    fn test_validate_jwt_secret_exactly_32_chars() {
        // Exactly 32 characters — must pass
        let token = valid_32char_token();
        let jwt: String = "b".repeat(32);
        let config = make_valid_server_config_with_auth(token, &jwt);
        assert!(
            config.validate().is_ok(),
            "32-char jwt_secret should pass validation"
        );
    }

    #[test]
    fn test_validate_jwt_secret_31_chars_fails() {
        // 31 characters — must fail
        let token = valid_32char_token();
        let jwt: String = "b".repeat(31);
        let config = make_valid_server_config_with_auth(token, &jwt);
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("jwt_secret"),
            "Error should mention jwt_secret: {}",
            err
        );
    }

    #[test]
    fn test_validate_heartbeat_timeout_exactly_10() {
        // heartbeat_timeout_secs = 10 (the minimum) — must pass
        let config = make_valid_server_config_with_recovery(10, 5);
        assert!(
            config.validate().is_ok(),
            "heartbeat_timeout_secs = 10 should pass validation"
        );
    }

    #[test]
    fn test_validate_heartbeat_timeout_9_fails() {
        // heartbeat_timeout_secs = 9 (below the minimum of 10) — must fail
        let config = make_valid_server_config_with_recovery(9, 5);
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("heartbeat_timeout_secs"),
            "Error should mention heartbeat_timeout_secs: {}",
            err
        );
    }

    #[test]
    fn test_validate_sweep_interval_exactly_5() {
        // sweep_interval_secs = 5 (the minimum) — must pass
        let config = make_valid_server_config_with_recovery(10, 5);
        assert!(
            config.validate().is_ok(),
            "sweep_interval_secs = 5 should pass validation"
        );
    }

    #[test]
    fn test_validate_sweep_interval_4_fails() {
        // sweep_interval_secs = 4 (below the minimum of 5) — must fail
        let config = make_valid_server_config_with_recovery(10, 4);
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("sweep_interval_secs"),
            "Error should mention sweep_interval_secs: {}",
            err
        );
    }

    fn make_valid_server_config_with_unmatched_timeout(
        unmatched_step_timeout_secs: u64,
    ) -> ServerConfig {
        let token = valid_32char_token();
        let yaml = format!(
            r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces: {{}}
worker_token: "{token}"
recovery:
  heartbeat_timeout_secs: 120
  sweep_interval_secs: 60
  unmatched_step_timeout_secs: {unmatched_step_timeout_secs}
"#
        );
        serde_yaml::from_str(&yaml).unwrap()
    }

    #[test]
    fn test_validate_unmatched_step_timeout_exactly_5() {
        let config = make_valid_server_config_with_unmatched_timeout(5);
        assert!(
            config.validate().is_ok(),
            "unmatched_step_timeout_secs = 5 should pass validation"
        );
    }

    #[test]
    fn test_validate_unmatched_step_timeout_4_fails() {
        let config = make_valid_server_config_with_unmatched_timeout(4);
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("unmatched_step_timeout_secs"),
            "Error should mention unmatched_step_timeout_secs: {}",
            err
        );
    }

    #[test]
    fn test_parse_config_without_acl() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(config.acl.is_none());
    }

    #[test]
    fn test_parse_config_with_acl() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
worker_token: "token"
acl:
  default: deny
  rules:
    - workspace: production
      tasks: ["deploy/*"]
      action: run
      groups: [devops]
      users: [contractor@ext.com]
    - workspace: "*"
      tasks: ["*"]
      action: view
      groups: [engineering]
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let acl = config.acl.unwrap();
        assert!(matches!(acl.default, AclAction::Deny));
        assert_eq!(acl.rules.len(), 2);

        let r0 = &acl.rules[0];
        assert_eq!(r0.workspace, "production");
        assert_eq!(r0.tasks, vec!["deploy/*"]);
        assert!(matches!(r0.action, AclAction::Run));
        assert_eq!(r0.groups, vec!["devops"]);
        assert_eq!(r0.users, vec!["contractor@ext.com"]);

        let r1 = &acl.rules[1];
        assert_eq!(r1.workspace, "*");
        assert_eq!(r1.tasks, vec!["*"]);
        assert!(matches!(r1.action, AclAction::View));
        assert_eq!(r1.groups, vec!["engineering"]);
        assert!(r1.users.is_empty());
    }

    #[test]
    fn test_parse_acl_rule_defaults() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
worker_token: "token"
acl:
  rules:
    - workspace: "*"
      action: view
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let acl = config.acl.unwrap();
        // default action defaults to deny
        assert!(matches!(acl.default, AclAction::Deny));
        let rule = &acl.rules[0];
        // tasks defaults to ["*"]
        assert_eq!(rule.tasks, vec!["*"]);
        // groups and users default to empty
        assert!(rule.groups.is_empty());
        assert!(rule.users.is_empty());
    }

    #[test]
    fn test_parse_acl_empty_rules() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
worker_token: "token"
acl:
  default: view
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let acl = config.acl.unwrap();
        assert!(matches!(acl.default, AclAction::View));
        assert!(acl.rules.is_empty());
    }

    #[test]
    fn test_acl_action_priority() {
        assert_eq!(AclAction::Deny.priority(), 1);
        assert_eq!(AclAction::View.priority(), 2);
        assert_eq!(AclAction::Run.priority(), 3);
    }

    // ─── McpConfig parsing tests ──────────────────────────────────────────────

    #[test]
    fn test_parse_mcp_config_enabled() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
worker_token: "token"
mcp:
  enabled: true
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let mcp = config.mcp.expect("mcp section should be present");
        assert!(mcp.enabled);
    }

    #[test]
    fn test_parse_mcp_config_disabled() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
worker_token: "token"
mcp:
  enabled: false
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let mcp = config.mcp.expect("mcp section should be present");
        assert!(!mcp.enabled);
    }

    #[test]
    fn test_parse_mcp_absent_defaults_to_none() {
        // When the `mcp` section is omitted, `ServerConfig.mcp` should be None.
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
worker_token: "token"
"#;
        let config: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(config.mcp.is_none());
    }

    #[test]
    fn test_parse_mcp_config_unknown_field_rejected() {
        // `McpConfig` has `#[serde(deny_unknown_fields)]`, so extra fields must fail.
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
worker_token: "token"
mcp:
  enabled: true
  unknown_key: "should fail"
"#;
        let result = serde_yaml::from_str::<ServerConfig>(yaml);
        assert!(
            result.is_err(),
            "Unknown fields in mcp section should be rejected"
        );
    }

    // ─── Agent provider config tests ────────────────────────────────────────

    #[test]
    fn test_agent_provider_config_type_field() {
        let yaml = r#"
type: anthropic
model: claude-sonnet-4-20250514
api_key: "sk-test"
"#;
        let config: AgentProviderConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.provider_type, "anthropic");
        assert_eq!(config.model, "claude-sonnet-4-20250514");
        assert_eq!(config.max_tokens, 4096); // default
        assert_eq!(config.max_retries, 3); // default
    }

    #[test]
    fn test_agent_provider_config_backward_compat_provider_type() {
        let yaml = r#"
provider_type: openai
model: gpt-4o
api_key: "sk-test"
"#;
        let config: AgentProviderConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.provider_type, "openai");
    }

    #[test]
    fn test_agent_provider_config_optional_fields() {
        let yaml = r#"
type: ollama
model: llama3
api_endpoint: "http://localhost:11434"
"#;
        let config: AgentProviderConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.provider_type, "ollama");
        assert!(config.api_key.is_none());
        assert_eq!(
            config.api_endpoint.as_deref(),
            Some("http://localhost:11434")
        );
    }

    fn make_minimal_config_with_agents(agents_yaml: &str) -> String {
        format!(
            r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
agents:
{agents_yaml}
"#
        )
    }

    #[test]
    fn test_validate_accepts_all_supported_providers() {
        for &provider in SUPPORTED_AGENT_PROVIDERS {
            let agents_yaml = format!(
                "  providers:\n    test-provider:\n      type: {}\n      model: test\n      api_key: \"key\"",
                provider
            );
            let yaml = make_minimal_config_with_agents(&agents_yaml);
            let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
            assert!(
                config.validate().is_ok(),
                "validate() should accept provider type '{}'",
                provider
            );
        }
    }

    #[test]
    fn test_validate_rejects_unknown_provider_type() {
        let agents_yaml =
            "  providers:\n    bad:\n      type: bedrock\n      model: test\n      api_key: \"key\"";
        let yaml = make_minimal_config_with_agents(agents_yaml);
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        let err = config.validate().unwrap_err();
        let msg = format!("{}", err);
        assert!(
            msg.contains("unknown type"),
            "Expected 'unknown type' error, got: {}",
            msg
        );
        assert!(
            msg.contains("bedrock"),
            "Error should mention the bad type, got: {}",
            msg
        );
    }

    // ───── default_step_timeout / default_job_timeout ─────────────────────

    fn make_minimal_config_with_field(extra: &str) -> String {
        format!(
            r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://localhost/stroem"
log_storage:
  local_dir: "./logs"
workspaces:
  default:
    type: folder
    path: "./workspace"
worker_token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
{extra}
"#
        )
    }

    #[test]
    fn test_default_timeouts_absent_yields_none() {
        let yaml = make_minimal_config_with_field("");
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(config.default_step_timeout.is_none());
        assert!(config.default_job_timeout.is_none());
        assert!(config.validate().is_ok());
        let defaults = JobDefaults::from(&config);
        assert!(defaults.step_timeout_secs.is_none());
        assert!(defaults.job_timeout_secs.is_none());
    }

    #[test]
    fn test_default_timeouts_parsed_from_human_duration() {
        let yaml = make_minimal_config_with_field(
            "default_step_timeout: \"5m\"\ndefault_job_timeout: \"2h\"\n",
        );
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(config.validate().is_ok());
        let defaults = JobDefaults::from(&config);
        assert_eq!(defaults.step_timeout_secs, Some(300));
        assert_eq!(defaults.job_timeout_secs, Some(7200));
    }

    #[test]
    fn test_default_step_timeout_at_max_24h_passes() {
        let yaml = make_minimal_config_with_field("default_step_timeout: \"24h\"\n");
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_default_step_timeout_over_24h_fails() {
        let yaml = make_minimal_config_with_field("default_step_timeout: \"25h\"\n");
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("default_step_timeout"),
            "got: {}",
            err
        );
    }

    #[test]
    fn test_default_job_timeout_at_max_7d_passes() {
        // HumanDuration doesn't recognise "d" — operators specify days via h or integer.
        let yaml = make_minimal_config_with_field("default_job_timeout: 604800\n");
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_default_job_timeout_over_7d_fails() {
        let yaml = make_minimal_config_with_field("default_job_timeout: 604801\n");
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("default_job_timeout"),
            "got: {}",
            err
        );
    }

    #[test]
    fn test_default_step_timeout_zero_rejected_at_parse() {
        // 0 is rejected by HumanDuration's deserializer before validate() is even called.
        let yaml = make_minimal_config_with_field("default_step_timeout: 0\n");
        let result: Result<ServerConfig, _> = serde_yaml::from_str(&yaml);
        assert!(result.is_err(), "0 should fail to deserialize");
    }

    #[test]
    fn test_default_job_timeout_zero_rejected_at_parse() {
        // Mirror of the step-side test: HumanDuration rejects 0 on the job
        // field too, before validate() is called. Independent confirmation
        // that the job path is wired through the same deserializer.
        let yaml = make_minimal_config_with_field("default_job_timeout: 0\n");
        let result: Result<ServerConfig, _> = serde_yaml::from_str(&yaml);
        assert!(result.is_err(), "0 should fail to deserialize");
    }

    #[test]
    fn test_only_step_default_converts_correctly() {
        // Asymmetric config: only step default is set. Guards against a future
        // bug where the From impl couples the two fields.
        let yaml = make_minimal_config_with_field("default_step_timeout: \"10m\"\n");
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(config.validate().is_ok());
        let defaults = JobDefaults::from(&config);
        assert_eq!(defaults.step_timeout_secs, Some(600));
        assert_eq!(defaults.job_timeout_secs, None);
    }

    #[test]
    fn test_only_job_default_converts_correctly() {
        // Mirror: only job default is set.
        let yaml = make_minimal_config_with_field("default_job_timeout: \"1h\"\n");
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(config.validate().is_ok());
        let defaults = JobDefaults::from(&config);
        assert_eq!(defaults.step_timeout_secs, None);
        assert_eq!(defaults.job_timeout_secs, Some(3600));
    }

    #[test]
    fn test_job_defaults_default_is_none() {
        let d = JobDefaults::default();
        assert!(d.step_timeout_secs.is_none());
        assert!(d.job_timeout_secs.is_none());
    }

    /// The config alone cannot see the blob backend: `Default` and
    /// `From<&ServerConfig>` assume storage (`AppState::job_defaults` is the
    /// production source of `input_storage`).
    #[test]
    fn test_job_defaults_without_state_assume_input_storage() {
        assert!(JobDefaults::default().input_storage);
        let yaml = make_minimal_config_with_field("");
        let config: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(JobDefaults::from(&config).input_storage);
    }

    /// Task step retry spec § 4.10 (D2): the switch is off by default and
    /// reaches job creation through `JobDefaults`.
    #[test]
    fn test_task_step_retry_switch_reaches_job_defaults() {
        let config: ServerConfig =
            serde_yaml::from_str(&make_minimal_config_with_field("")).unwrap();
        assert!(!config.task_step_retry);
        assert!(!JobDefaults::from(&config).task_step_retry);
        assert!(!JobDefaults::default().task_step_retry);
        let config: ServerConfig =
            serde_yaml::from_str(&make_minimal_config_with_field("task_step_retry: true\n"))
                .unwrap();
        assert!(JobDefaults::from(&config).task_step_retry);
    }

    /// `log_ha_diagnostics` must not emit secret bytes.
    ///
    /// We set up a tracing subscriber that captures log output, call
    /// `log_ha_diagnostics` with a known JWT secret, and assert:
    ///   1. The output contains "len=" (confirming the length was logged).
    ///   2. The actual secret string does NOT appear in the output.
    ///
    /// This replaces the previously-planned fingerprint test (the fingerprint
    /// was removed as a security fix per the HA review).
    #[test]
    fn log_ha_diagnostics_logs_presence_no_secret_bytes() {
        use std::sync::{Arc, Mutex};
        use tracing::subscriber::with_default;
        use tracing_subscriber::fmt::MakeWriter;

        // A simple writer that captures output into a Vec<u8>.
        #[derive(Clone)]
        struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for CaptureWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> MakeWriter<'a> for CaptureWriter {
            type Writer = CaptureWriter;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let secret = "the-quick-brown-fox-needs-32-chars!";
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer = CaptureWriter(buf.clone());

        let subscriber = tracing_subscriber::fmt()
            .with_writer(writer)
            .with_max_level(tracing::Level::INFO)
            .finish();

        with_default(subscriber, || {
            let mut config = minimal_config();
            config.auth = Some(AuthConfig {
                jwt_secret: secret.to_string(),
                refresh_secret: "another-secret-for-refresh-32-ch".to_string(),
                base_url: None,
                initial_user: None,
                providers: std::collections::HashMap::new(),
                rate_limit: Default::default(),
            });
            log_ha_diagnostics(&config);
        });

        let output = String::from_utf8(buf.lock().unwrap().clone()).unwrap();

        assert!(
            output.contains("len="),
            "log output must contain 'len=' to show secret was loaded; got: {output}"
        );
        assert!(
            !output.contains(secret),
            "log output must NOT contain the raw secret value; got: {output}"
        );
    }

    /// `log_ha_diagnostics` must be a no-op (no panic, no crash) when auth
    /// is not configured.
    #[test]
    fn log_ha_diagnostics_no_op_when_auth_absent() {
        let mut config = minimal_config();
        config.auth = None;
        // Must not panic.
        log_ha_diagnostics(&config);
    }

    /// Minimal valid `ServerConfig` for tests that don't need real workspaces.
    fn minimal_config() -> ServerConfig {
        ServerConfig {
            listen: "127.0.0.1:0".to_string(),
            db: DbConfig {
                url: "postgres://invalid:5432/db".to_string(),
            },
            log_storage: LogStorageConfig {
                local_dir: "/tmp".to_string(),
                s3: None,
                archive: None,
                read: Default::default(),
            },
            workspaces: std::collections::HashMap::new(),
            libraries: std::collections::HashMap::new(),
            git_auth: std::collections::HashMap::new(),
            worker_token: "test-token-must-be-long-enough-32".to_string(),
            auth: None,
            recovery: RecoveryConfig::default(),
            retention: RetentionConfig::default(),
            acl: None,
            mcp: None,
            agents: None,
            metrics: None,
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

    #[test]
    fn metrics_block_absent_yields_none() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: "/tmp"
worker_token: "tok"
"#;
        let cfg: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.metrics.is_none());
    }

    #[test]
    fn metrics_public_parses() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: "/tmp"
worker_token: "tok"
metrics:
  public: true
"#;
        let cfg: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.metrics.as_ref().map(|m| m.public), Some(true));
    }

    #[test]
    fn metrics_empty_block_yields_some_with_default_public_false() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: "/tmp"
worker_token: "tok"
metrics: {}
"#;
        let cfg: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.metrics.as_ref().map(|m| m.public), Some(false));
    }

    #[test]
    fn artifact_storage_defaults_used_when_unset() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: "/tmp"
worker_token: "t"
"#;
        let cfg: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let art = cfg.artifact_storage.unwrap_or_default();
        assert_eq!(art.max_file_bytes, 100 * 1024 * 1024);
        assert_eq!(art.max_job_bytes, 1024 * 1024 * 1024);
        assert!(art.archive.is_none());
        assert_eq!(art.prefix, "artifacts/");
    }

    #[test]
    fn artifact_storage_size_limits_parsed() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: "/tmp"
worker_token: "t"
artifact_storage:
  max_file_bytes: 52428800
  max_job_bytes: 524288000
  prefix: "art/"
"#;
        let cfg: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let art = cfg.artifact_storage.unwrap();
        assert_eq!(art.max_file_bytes, 52_428_800);
        assert_eq!(art.max_job_bytes, 524_288_000);
        assert_eq!(art.prefix, "art/");
    }

    const INPUT_FILES_BASE_YAML: &str = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: "./logs"
workspaces: {}
worker_token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;

    #[test]
    fn input_files_defaults() {
        let cfg: ServerConfig = serde_yaml::from_str(INPUT_FILES_BASE_YAML).unwrap();
        assert!(cfg.input_files.is_none());
        let f = cfg.input_files.unwrap_or_default();
        assert_eq!(f.max_file_bytes, 104_857_600);
        assert_eq!(f.upload_ttl_secs, 86_400);
        assert_eq!(f.upload_url_ttl_secs, 900);
        assert_eq!(f.mcp_inline_max_bytes, 1_048_576);
        assert_eq!(f.prefix, "inputs/");
        assert!(f.archive.is_none());
        let partial: ServerConfig = serde_yaml::from_str(&format!(
            "{INPUT_FILES_BASE_YAML}input_files:\n  prefix: \"x/\"\n"
        ))
        .unwrap();
        let p = partial.input_files.unwrap();
        assert_eq!(p.prefix, "x/");
        assert_eq!(p.max_file_bytes, 104_857_600);
    }

    #[test]
    fn input_files_env_override() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, INPUT_FILES_BASE_YAML.as_bytes()).unwrap();
        std::io::Write::flush(&mut file).unwrap();
        // SAFETY: test-only, serialized by ENV_MUTEX
        unsafe {
            std::env::set_var("STROEM__INPUT_FILES__MAX_FILE_BYTES", "10");
        }
        let config = load_config(file.path().to_str().unwrap());
        unsafe {
            std::env::remove_var("STROEM__INPUT_FILES__MAX_FILE_BYTES");
        }
        let f = config.unwrap().input_files.unwrap();
        assert_eq!(f.max_file_bytes, 10);
        assert_eq!(f.prefix, "inputs/");
    }

    fn input_files_cfg(f: impl FnOnce(&mut InputFilesConfig)) -> ServerConfig {
        let mut cfg: ServerConfig = serde_yaml::from_str(INPUT_FILES_BASE_YAML).unwrap();
        let mut i = InputFilesConfig::default();
        f(&mut i);
        cfg.input_files = Some(i);
        cfg
    }

    #[test]
    fn input_files_default_config_validates() {
        input_files_cfg(|_| {}).validate().unwrap();
    }

    #[test]
    fn validate_rejects_zero_caps() {
        type Setter = fn(&mut InputFilesConfig);
        let cases: [(&str, Setter); 4] = [
            ("max_file_bytes", |i| i.max_file_bytes = 0),
            ("upload_ttl_secs", |i| i.upload_ttl_secs = 0),
            ("upload_url_ttl_secs", |i| i.upload_url_ttl_secs = 0),
            ("mcp_inline_max_bytes", |i| i.mcp_inline_max_bytes = 0),
        ];
        for (key, set) in cases {
            let err = input_files_cfg(set).validate().unwrap_err().to_string();
            assert_eq!(err, format!("input_files.{key} must be greater than 0"));
        }
    }

    #[test]
    fn validate_rejects_mcp_inline_over_cap() {
        input_files_cfg(|i| i.mcp_inline_max_bytes = MAX_MCP_INLINE_BYTES)
            .validate()
            .unwrap();
        let err = input_files_cfg(|i| i.mcp_inline_max_bytes = 1_468_007)
            .validate()
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "input_files.mcp_inline_max_bytes must be at most 1468006 (the base64 form must fit the 2 MiB /mcp body limit), got 1468007"
        );
    }

    #[test]
    fn validate_caps_input_file_ttls_and_size() {
        type Setter = fn(&mut InputFilesConfig);
        let at_cap: [Setter; 3] = [
            |i| i.upload_ttl_secs = 2_592_000,
            |i| i.upload_url_ttl_secs = 86_400,
            |i| i.max_file_bytes = 83_886_080_000,
        ];
        for set in at_cap {
            input_files_cfg(set).validate().unwrap();
        }
        let over: [(Setter, &str); 3] = [
            (
                |i| i.upload_ttl_secs = 2_592_001,
                "input_files.upload_ttl_secs must be at most 2592000 (30 days), got 2592001",
            ),
            (
                |i| i.upload_url_ttl_secs = 86_401,
                "input_files.upload_url_ttl_secs must be at most 86400 (24 hours), got 86401",
            ),
            (
                |i| i.max_file_bytes = 83_886_080_001,
                "input_files.max_file_bytes must be at most 83886080000 (10000 S3 parts of 8388608 bytes), got 83886080001",
            ),
        ];
        for (set, msg) in over {
            let err = input_files_cfg(set).validate().unwrap_err().to_string();
            assert_eq!(err, msg);
        }
        // u64::MAX would overflow `chrono::Duration::seconds` and wrap the
        // sweep's `as i64` cast negative.
        for set in [
            (|i| i.upload_ttl_secs = u64::MAX) as Setter,
            |i| i.upload_url_ttl_secs = u64::MAX,
            |i| i.max_file_bytes = u64::MAX,
        ] {
            assert!(input_files_cfg(set).validate().is_err());
        }
    }

    #[test]
    fn workspace_reload_defaults_when_absent() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: /tmp/logs
worker_token: "0123456789abcdef0123456789abcdef"
"#;
        let cfg: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let r = &cfg.workspace_reload;
        assert_eq!(r.peek_failure_threshold, 5);
        assert_eq!(r.peek_timeout_secs, 30);
        assert_eq!(r.load_timeout_secs, 300);
        assert_eq!(r.max_backoff_secs, 900);
        assert_eq!(r.git_connect_timeout_ms, 10_000);
        assert_eq!(r.git_read_timeout_ms, 60_000);
    }

    #[test]
    fn pin_store_section_parses_and_is_optional() {
        let base = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: /tmp/logs
worker_token: "0123456789abcdef0123456789abcdef"
"#;
        let cfg: ServerConfig = serde_yaml::from_str(base).unwrap();
        assert!(cfg.pin_store.is_none());
        let with = format!(
            "{base}pin_store:\n  dir: /var/lib/stroem/pins\n  keep_recent_per_workspace: 3\n"
        );
        let cfg: ServerConfig = serde_yaml::from_str(&with).unwrap();
        let p = cfg.pin_store.unwrap();
        assert_eq!(p.dir.as_deref(), Some("/var/lib/stroem/pins"));
        assert_eq!(p.keep_recent_per_workspace, Some(3));
        let unknown = format!("{base}pin_store:\n  bogus: 1\n");
        assert!(serde_yaml::from_str::<ServerConfig>(&unknown).is_err());
    }

    #[test]
    fn pin_store_validation_rejects_empty_dir_and_huge_keep_recent() {
        let base = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: /tmp/logs
worker_token: "0123456789abcdef0123456789abcdef"
"#;
        let mut cfg: ServerConfig = serde_yaml::from_str(base).unwrap();
        cfg.pin_store = Some(PinStoreSection {
            dir: Some(String::new()),
            ..Default::default()
        });
        assert!(cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("pin_store.dir"));
        cfg.pin_store = Some(PinStoreSection {
            keep_recent_per_workspace: Some(MAX_PIN_KEEP_RECENT + 1),
            ..Default::default()
        });
        assert!(cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("keep_recent_per_workspace"));
        cfg.pin_store = Some(PinStoreSection {
            keep_recent_per_workspace: Some(0),
            ..Default::default()
        });
        cfg.validate().unwrap();
    }

    #[test]
    fn claim_pin_load_budget_defaults_parses_and_is_bounded() {
        let base = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: /tmp/logs
worker_token: "0123456789abcdef0123456789abcdef"
"#;
        let mut cfg: ServerConfig = serde_yaml::from_str(base).unwrap();
        assert_eq!(
            cfg.claim_pin_load_budget(),
            std::time::Duration::from_secs(DEFAULT_CLAIM_PIN_LOAD_BUDGET_SECS)
        );

        let with = format!("{base}pin_store:\n  claim_load_budget_secs: 5\n");
        let parsed: ServerConfig = serde_yaml::from_str(&with).unwrap();
        assert_eq!(
            parsed.claim_pin_load_budget(),
            std::time::Duration::from_secs(5)
        );
        parsed.validate().unwrap();

        for bad in [0, MAX_WORKSPACE_RELOAD_SECS + 1] {
            cfg.pin_store = Some(PinStoreSection {
                claim_load_budget_secs: Some(bad),
                ..Default::default()
            });
            let err = cfg.validate().unwrap_err().to_string();
            assert!(err.contains("claim_load_budget_secs"), "{bad}: {err}");
        }
    }

    #[test]
    fn workspace_reload_overrides_parse() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: /tmp/logs
worker_token: "0123456789abcdef0123456789abcdef"
workspace_reload:
  peek_failure_threshold: 3
  load_timeout_secs: 120
"#;
        let cfg: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.workspace_reload.peek_failure_threshold, 3);
        assert_eq!(cfg.workspace_reload.load_timeout_secs, 120);
        assert_eq!(cfg.workspace_reload.peek_timeout_secs, 30);
        cfg.validate().unwrap();
    }

    #[test]
    fn workspace_reload_rejects_zero_and_overflowing_values() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: /tmp/logs
worker_token: "0123456789abcdef0123456789abcdef"
"#;
        let base: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        for mutate in [
            (|c: &mut ServerConfig| c.workspace_reload.peek_failure_threshold = 0)
                as fn(&mut ServerConfig),
            |c| c.workspace_reload.peek_timeout_secs = 0,
            |c| c.workspace_reload.load_timeout_secs = 0,
            |c| c.workspace_reload.max_backoff_secs = 0,
            |c| c.workspace_reload.git_connect_timeout_ms = 0,
            |c| c.workspace_reload.git_read_timeout_ms = u32::MAX,
            |c| c.workspace_reload.peek_timeout_secs = 86_401,
            |c| c.workspace_reload.load_timeout_secs = 86_401,
            |c| c.workspace_reload.max_backoff_secs = 86_401,
            |c| c.workspace_reload.load_timeout_secs = u64::MAX,
        ] {
            let mut c = base.clone();
            mutate(&mut c);
            assert!(c.validate().is_err());
        }
        // The cap itself is accepted.
        let mut c = base.clone();
        c.workspace_reload.peek_timeout_secs = 86_400;
        c.workspace_reload.load_timeout_secs = 86_400;
        c.workspace_reload.max_backoff_secs = 86_400;
        assert!(c.validate().is_ok(), "{:?}", c.validate());
    }

    const LEADER_BASE_YAML: &str = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: /tmp/logs
worker_token: "0123456789abcdef0123456789abcdef"
"#;

    #[test]
    fn leader_defaults_when_absent() {
        let cfg: ServerConfig = serde_yaml::from_str(LEADER_BASE_YAML).unwrap();
        assert_eq!(cfg.leader.lease_secs, 30);
        assert_eq!(cfg.leader.self_release_after_secs, 30);
        assert_eq!(cfg.leader.timing(), crate::leader::LeaderTiming::default());
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
    }

    #[test]
    fn leader_overrides_parse_and_derive_the_timing() {
        let yaml =
            format!("{LEADER_BASE_YAML}leader:\n  lease_secs: 60\n  self_release_after_secs: 0\n");
        let cfg: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(cfg.leader.lease_secs, 60);
        assert_eq!(cfg.leader.self_release_after_secs, 0);
        let t = cfg.leader.timing();
        assert_eq!(t.lease, std::time::Duration::from_secs(60));
        assert_eq!(t.validity, std::time::Duration::from_secs(40));
        assert_eq!(t.release_after, None, "0 turns self-release off");
    }

    #[test]
    fn leader_rejects_unknown_fields() {
        let yaml = format!("{LEADER_BASE_YAML}leader:\n  lease: 30\n");
        assert!(serde_yaml::from_str::<ServerConfig>(&yaml).is_err());
    }

    #[test]
    fn leader_validate_enforces_the_ranges() {
        let base: ServerConfig = serde_yaml::from_str(LEADER_BASE_YAML).unwrap();
        for (lease_secs, self_release_after_secs, ok) in [
            (9, 30, false),
            (10, 30, true),
            (3600, 30, true),
            (3601, 30, false),
            (30, 0, true),
            (30, 1, true),
            (30, 3600, true),
            (30, 3601, false),
        ] {
            let mut c = base.clone();
            c.leader = LeaderConfig {
                lease_secs,
                self_release_after_secs,
            };
            assert_eq!(
                c.validate().is_ok(),
                ok,
                "lease_secs {lease_secs}, self_release_after_secs {self_release_after_secs}: {:?}",
                c.validate()
            );
        }
    }

    #[test]
    fn test_env_override_leader_settings() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, LEADER_BASE_YAML.as_bytes()).unwrap();
        std::io::Write::flush(&mut file).unwrap();

        // SAFETY: test-only, serialized by ENV_MUTEX
        unsafe {
            std::env::set_var("STROEM__LEADER__LEASE_SECS", "45");
            std::env::set_var("STROEM__LEADER__SELF_RELEASE_AFTER_SECS", "0");
        }
        let config = load_config(file.path().to_str().unwrap());
        unsafe {
            std::env::remove_var("STROEM__LEADER__LEASE_SECS");
            std::env::remove_var("STROEM__LEADER__SELF_RELEASE_AFTER_SECS");
        }

        let config = config.unwrap();
        assert_eq!(config.leader.lease_secs, 45);
        assert_eq!(config.leader.self_release_after_secs, 0);
    }

    #[test]
    fn log_read_defaults_when_absent() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: /tmp/logs
worker_token: "0123456789abcdef0123456789abcdef"
"#;
        let cfg: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let r = cfg.log_storage.read;
        assert_eq!(r.tail_default_bytes, 262_144);
        assert_eq!(r.tail_max_bytes, 4_194_304);
        assert_eq!(r.tail_scan_max_bytes, 67_108_864);
        assert_eq!(r.max_line_bytes, 1_048_576);
        assert_eq!(r.merge_max_bytes, 16_777_216);
        assert_eq!(r.merge_max_lines, 131_072);
        cfg.validate().unwrap();
    }

    #[test]
    fn log_read_overrides_parse_and_unknown_keys_are_rejected() {
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://x"
log_storage:
  local_dir: /tmp/logs
  read:
    tail_max_bytes: 1048576
worker_token: "0123456789abcdef0123456789abcdef"
"#;
        let cfg: ServerConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.log_storage.read.tail_max_bytes, 1_048_576);
        assert_eq!(cfg.log_storage.read.tail_default_bytes, 262_144);
        cfg.validate().unwrap();

        let bad = yaml.replace("tail_max_bytes", "tail_maxx_bytes");
        assert!(serde_yaml::from_str::<ServerConfig>(&bad).is_err());
    }

    #[test]
    fn log_read_validation_rejects_zero_and_inverted_limits() {
        let base = minimal_config();
        for mutate in [
            (|c: &mut ServerConfig| c.log_storage.read.tail_default_bytes = 0)
                as fn(&mut ServerConfig),
            |c| c.log_storage.read.tail_max_bytes = 0,
            |c| c.log_storage.read.tail_scan_max_bytes = 0,
            |c| c.log_storage.read.max_line_bytes = 0,
            |c| c.log_storage.read.merge_max_bytes = 0,
            |c| c.log_storage.read.merge_max_lines = 0,
            |c| c.log_storage.read.tail_default_bytes = c.log_storage.read.tail_max_bytes + 1,
            |c| c.log_storage.read.tail_max_bytes = c.log_storage.read.tail_scan_max_bytes + 1,
            |c| c.log_storage.read.max_line_bytes = c.log_storage.read.merge_max_bytes as usize + 1,
        ] {
            let mut c = base.clone();
            mutate(&mut c);
            let err = c.validate().unwrap_err().to_string();
            assert!(err.contains("log_storage.read"), "unexpected error: {err}");
        }
    }

    #[test]
    fn log_read_env_override_coerces_strings() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let yaml = r#"
listen: "0.0.0.0:8080"
db:
  url: "postgres://placeholder:5432/stroem"
log_storage:
  local_dir: "./logs"
worker_token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, yaml.as_bytes()).unwrap();
        std::io::Write::flush(&mut file).unwrap();
        // SAFETY: test-only, serialized by ENV_MUTEX
        unsafe {
            std::env::set_var("STROEM__LOG_STORAGE__READ__TAIL_MAX_BYTES", "1048576");
        }
        let config = load_config(file.path().to_str().unwrap());
        unsafe {
            std::env::remove_var("STROEM__LOG_STORAGE__READ__TAIL_MAX_BYTES");
        }
        assert_eq!(config.unwrap().log_storage.read.tail_max_bytes, 1_048_576);
    }
}
