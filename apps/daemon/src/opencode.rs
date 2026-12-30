//! OpenCode v2 native HTTP/SSE adapter.
//!
//! The adapter launches (or connects to explicitly trusted loopback) `opencode serve` instances
//! with isolated XDG directories, selects an explicit model/variant from the live catalog, binds a
//! validated working directory to each session, and maps native SSE events, permissions, forms,
//! interrupts and history into Clowder's adapter vocabulary. Credentials and complete environment
//! configuration never appear in errors, logs or returned wire data.

#[cfg(unix)]
use base64::Engine as _;
#[cfg(unix)]
use serde_json::json;
use serde_json::{Map, Value};
#[cfg(unix)]
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::collections::HashMap;
use std::collections::{BTreeMap, HashSet};
#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use crate::adapter::{
    AdapterCapabilities, AdapterDirectoryProbe, AdapterFactory, AdapterFuture,
    AdapterLaunchRequest, AdapterPurpose, AdapterTurn, AgentAdapter, DelegatedInteraction,
    DelegationSessionRequest, McpInjection, McpInjectionError, McpInjectionStatus,
    McpInjectionSummary, McpLaunchContext, McpLocalLaunchPlan, McpProcessCleanupReport,
    NativeModelEntry, NativeTurnHandle, ProcessLifecyclePolicy, SessionAdoptRequest,
    SessionCreateOutcome, SessionCreateRequest, TurnRequest, cleanup_mcp_processes,
    configure_isolated_process_group, mcp_env_wrapper_path, project_model_for_tool,
    rejected_entry_path, spawn_bounded_stderr_drain, stop_managed_child,
    validate_allowed_directory,
};
#[cfg(unix)]
use crate::targets::{ConfigSource, ConfigSourceKind, opencode_static_config_allowed};

#[cfg(windows)]
use crate::adapter::{
    AdapterCapabilities, AdapterDirectoryProbe, AdapterFuture, AdapterTurn, McpInjectionError,
    NativeTurnHandle,
};
#[cfg(windows)]
use crate::targets::ConfigSource;
#[cfg(windows)]
use std::time::Duration;

pub const TOOL_OPENCODE: &str = "opencode";
pub const TOOL_LABEL_OPENCODE: &str = "OpenCode";

/// Adapter failures, classified so callers can distinguish missing installs from startup,
/// version, login and transient/unverifiable conditions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterError {
    NotInstalled,
    StartFailed(String),
    VersionUnsupported {
        found: String,
    },
    LoginUnavailable(String),
    RateLimited,
    ModelUnavailable {
        model: String,
        detail: String,
    },
    InvalidModelSelection {
        model: String,
        detail: String,
    },
    InvalidDirectory(String),
    SessionNotOwned(String),
    SessionBindingChanged(String),
    InteractionNotPending,
    Unsupported(String),
    Protocol(String),
    Unknown(String),
    /// Location-scoped MCP injection was rejected or could not be reconciled.
    /// Carries only the private diagnostic class, never upstream stderr.
    McpInjection(McpInjectionError),
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => write!(f, "opencode binary not installed"),
            Self::StartFailed(d) => write!(f, "opencode instance failed to start: {d}"),
            Self::VersionUnsupported { found } => {
                write!(f, "opencode version {found} is not a supported v2 instance")
            }
            Self::LoginUnavailable(d) => write!(f, "opencode login unavailable: {d}"),
            Self::RateLimited => write!(f, "upstream rate limited"),
            Self::ModelUnavailable { model, detail } => {
                write!(f, "model {model} unavailable: {detail}")
            }
            Self::InvalidModelSelection { model, detail } => {
                write!(f, "invalid model selection {model}: {detail}")
            }
            Self::InvalidDirectory(d) => write!(f, "invalid working directory: {d}"),
            Self::SessionNotOwned(id) => write!(f, "session {id} was not created by this adapter"),
            Self::SessionBindingChanged(id) => {
                write!(f, "session {id} binding changed upstream")
            }
            Self::InteractionNotPending => write!(f, "interaction is no longer pending"),
            Self::Unsupported(d) => write!(f, "adapter capability unsupported: {d}"),
            Self::Protocol(d) => write!(f, "upstream protocol error: {d}"),
            Self::Unknown(d) => write!(f, "opencode state could not be verified: {d}"),
            Self::McpInjection(error) => write!(f, "mcp injection rejected: {error}"),
        }
    }
}

impl std::error::Error for AdapterError {}

/// Keep the delegation catalog's empty variant distinct from an explicit
/// `default` through discovery, persistence and adapter reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSelection {
    pub provider_id: String,
    pub id: String,
    pub variant: String,
}

impl ModelSelection {
    pub fn new(
        provider_id: impl Into<String>,
        id: impl Into<String>,
        variant: impl Into<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            id: id.into(),
            variant: variant.into(),
        }
    }

    #[cfg(unix)]
    fn native_variant(&self) -> &str {
        if self.variant.is_empty() {
            "default"
        } else {
            &self.variant
        }
    }

    pub fn display(&self) -> String {
        format!("{}/{}/{}", self.provider_id, self.id, self.variant)
    }
}

/// Authorized instance configuration for the current system account.
#[derive(Debug, Clone)]
pub struct InstanceConfig {
    /// Clowder-owned instance identifier; upstream has no stable instance id.
    pub instance_id: String,
    /// OpenCode v2.5.1 CLI binary to launch for a managed isolated instance.
    pub binary: PathBuf,
    /// Root for isolated XDG config/data/cache/state; never the user's global OpenCode data.
    pub instance_root: PathBuf,
    /// Instance `root` declared by `InstanceDef`; `opencode_project` paths are
    /// relative to this root, not to a per-model isolated directory.
    pub source_root: PathBuf,
    /// Canonical directories this instance may bind sessions to.
    pub allowed_directories: Vec<PathBuf>,
    /// Controlled launch arguments appended after the fixed `serve` argv. They
    /// were validated shell-free by `InstanceDef` and never pass through a shell.
    pub launch_args: Vec<String>,
    /// Launcher-provided environment names the instance opted into. Values are
    /// produced by the launcher (`launcher_env_value`), never copied from the
    /// host environment.
    pub env_allowlist: Vec<String>,
    /// Read-only configuration sources: `opencode_project` is exposed through
    /// `OPENCODE_CONFIG`, `opencode_global` through a read-only symlink in the
    /// generated XDG config directory.
    pub config_sources: Vec<ConfigSource>,
    pub model: ModelSelection,
    pub model_discovery_timeout: Duration,
    /// Deadline for ordinary control-plane HTTP requests (GET/POST/replies).
    pub http_timeout: Duration,
    /// Deadline for the prompt POST that queues one turn.
    pub prompt_timeout: Duration,
    /// Deadline for opening the SSE stream and receiving `server.connected`.
    pub sse_ready_timeout: Duration,
    /// Deadline for the launched child to report its loopback listening URL.
    pub launch_timeout: Duration,
    pub turn_timeout: Duration,
    /// Deadline for reconciling `GET /api/mcp` and `mcp.status.changed` after a
    /// runtime MCP PUT returned. Only a reconciled `connected` is reported.
    pub mcp_reconcile_timeout: Duration,
    /// Fallback polling slice between `GET /api/mcp` reads while waiting for
    /// `mcp.status.changed`. The event wakes the reconcile immediately.
    pub mcp_reconcile_poll_interval: Duration,
}

impl InstanceConfig {
    pub fn new(
        instance_id: impl Into<String>,
        binary: impl Into<PathBuf>,
        instance_root: impl Into<PathBuf>,
        allowed_directories: Vec<PathBuf>,
        model: ModelSelection,
    ) -> Self {
        let instance_root: PathBuf = instance_root.into();
        Self {
            instance_id: instance_id.into(),
            binary: binary.into(),
            source_root: instance_root.clone(),
            instance_root,
            allowed_directories,
            launch_args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            model,
            model_discovery_timeout: Duration::from_secs(10),
            http_timeout: Duration::from_secs(10),
            prompt_timeout: Duration::from_secs(10),
            sse_ready_timeout: Duration::from_secs(10),
            launch_timeout: Duration::from_secs(30),
            turn_timeout: Duration::from_secs(180),
            mcp_reconcile_timeout: Duration::from_secs(3),
            mcp_reconcile_poll_interval: Duration::from_millis(250),
        }
    }
}

/// Value the controlled launcher produces for an allowlisted OpenCode
/// environment name. `None` means the launcher has no value for it (the name
/// is not in the tool table) and nothing is set.
#[cfg(unix)]
fn launcher_env_value(name: &str, root: &Path) -> Option<OsString> {
    match name {
        "LANG" => Some(OsString::from("C.UTF-8")),
        "TMPDIR" => Some(root.join("tmp").into_os_string()),
        "OPENCODE_DISABLE_AUTOUPDATE"
        | "OPENCODE_DISABLE_DEFAULT_PLUGINS"
        | "OPENCODE_DISABLE_MODELS_FETCH" => Some(OsString::from("1")),
        _ => None,
    }
}

/// Daemon-side deadline for the synchronous runtime MCP PUT. Strictly shorter
/// than the upstream `timeout.startup` we send, so the Daemon gives up first
/// and never reports `Connected` for a PUT it did not see complete.
pub fn mcp_put_deadline(startup_timeout_ms: u64) -> Duration {
    Duration::from_millis(startup_timeout_ms.saturating_sub(500).max(500))
}

/// Explicitly configured loopback endpoint of a trusted existing instance.
#[derive(Clone)]
pub struct TrustedEndpoint {
    pub base_url: String,
    pub password: String,
}

impl std::fmt::Debug for TrustedEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrustedEndpoint")
            .field("base_url", &self.base_url)
            .field("password", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct InstanceReport {
    pub instance_id: String,
    pub version: String,
    pub base_url: String,
    pub pid: Option<u32>,
}

/// Confirmed instance capabilities derived from a live OpenCode v2 `/api/info`
/// probe combined with the directory's live model catalog.
pub type ProbedCapabilities = AdapterCapabilities;

/// Result of a live directory probe (`GET /api/info` + `GET /api/model`).
/// `capabilities` is `None` when the adapter cannot confirm capabilities
/// (unconnected, unsupported version, or unconfirmable `/api/info` capability shape).
pub type DirectoryProbe = AdapterDirectoryProbe;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(unix)]
struct ServerInfoCapabilities {
    supports_permission: bool,
    supports_question: bool,
    supports_interrupt: bool,
}

/// Redacted upstream state of one MCP server entry as reported by
/// `GET /api/mcp`. The raw `status.error` (child stderr) is folded into a
/// private diagnostic class and never kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(unix)]
enum McpUpstreamState {
    Connected,
    Pending,
    Disabled,
    NeedsAuth,
    Failed(McpInjectionError),
    Unknown,
    Absent,
}

#[cfg(unix)]
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// A catalog model entry as actually advertised by upstream. `variants` is copied verbatim;
/// the LiteLLM GLM 5.4 model advertises none.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelOption {
    pub provider_id: String,
    pub id: String,
    pub model_id: String,
    pub name: String,
    pub enabled: bool,
    pub status: String,
    pub variants: Vec<String>,
    pub tools: bool,
}

impl ModelOption {
    pub fn supports_variant(&self, variant: &str) -> bool {
        variant == "default" || self.variants.iter().any(|v| v == variant)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    pub id: String,
    pub model: Option<ModelRef>,
    pub location_directory: Option<String>,
    pub title: Option<String>,
    pub outcome: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub provider_id: String,
    pub id: String,
    pub variant: Option<String>,
}

/// Stable, safe machine error categories exposed by the adapter. Raw upstream messages,
/// response bodies, response headers and URLs are never kept in these values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeErrorCategory {
    Auth,
    RateLimited,
    QuotaExhausted,
    Provider,
    InvalidRequest,
    Aborted,
    PermissionRejected,
    Tool,
    Http,
    Unknown,
}

impl SafeErrorCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::RateLimited => "rate_limited",
            Self::QuotaExhausted => "quota_exhausted",
            Self::Provider => "provider",
            Self::InvalidRequest => "invalid_request",
            Self::Aborted => "aborted",
            Self::PermissionRejected => "permission_rejected",
            Self::Tool => "tool",
            Self::Http => "http",
            Self::Unknown => "unknown",
        }
    }
}

/// Sanitized upstream failure: only a stable category and an optional allowed HTTP status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeError {
    pub category: SafeErrorCategory,
    pub http_status: Option<u16>,
}

impl SafeError {
    pub fn new(category: SafeErrorCategory, http_status: Option<u16>) -> Self {
        Self {
            category,
            http_status,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PermissionRequest {
    pub id: String,
    pub session_id: String,
    pub action: String,
    /// Raw upstream resources, unmodified (never reduced to basenames).
    pub resources: Vec<String>,
    pub save: Vec<String>,
    pub metadata: Option<Value>,
    pub source: Option<PermissionSource>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionSource {
    pub message_id: String,
    pub tool_call_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Once,
    Always,
    Reject,
}

impl PermissionDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Always => "always",
            Self::Reject => "reject",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormOption {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FormField {
    pub key: String,
    pub kind: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub required: bool,
    pub custom: bool,
    pub options: Vec<FormOption>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FormInfo {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub metadata: Option<Value>,
    pub fields: Vec<FormField>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FormState {
    Pending,
    Answered(Map<String, Value>),
    Cancelled(Option<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct FormDetail {
    pub info: FormInfo,
    pub state: FormState,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoryTool {
    pub id: String,
    pub name: String,
    pub status: String,
    pub input: Option<Value>,
    pub content: Option<Value>,
    pub error: Option<SafeError>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AssistantContent {
    Text(String),
    Reasoning,
    Tool(HistoryTool),
}

#[derive(Debug, Clone, PartialEq)]
pub enum HistoryMessage {
    User {
        id: String,
        text: String,
    },
    Assistant {
        id: String,
        model: Option<ModelRef>,
        content: Vec<AssistantContent>,
    },
    Idle {
        id: String,
        outcome: String,
        error: Option<SafeError>,
    },
    Other {
        id: Option<String>,
        kind: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionHistory {
    pub messages: Vec<HistoryMessage>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextDelta {
    pub session_id: String,
    pub assistant_message_id: String,
    pub ordinal: u64,
    pub delta: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextEnded {
    pub session_id: String,
    pub assistant_message_id: String,
    pub ordinal: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub assistant_message_id: String,
    pub name: Option<String>,
    pub state: ToolState,
    pub input: Option<Value>,
    pub input_text: Option<String>,
    pub executed: Option<bool>,
    pub content: Option<Value>,
    pub error: Option<SafeError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Pending,
    Called,
    Succeeded,
    Failed,
}

/// Normalized adapter events. Unknown upstream event types are surfaced as `Unknown` and never
/// contribute to success.
#[derive(Debug, Clone, PartialEq)]
pub enum AdapterEvent {
    Connected {
        stream: Option<String>,
    },
    InboxEnqueued {
        session_id: String,
        inbox_id: String,
    },
    InboxDelivered {
        session_id: String,
        inbox_id: String,
    },
    ExecutionStarted {
        session_id: String,
    },
    ExecutionSucceeded {
        session_id: String,
    },
    ExecutionFailed {
        session_id: String,
        error: SafeError,
    },
    ExecutionInterrupted {
        session_id: String,
        reason: String,
    },
    TextDelta {
        session_id: String,
        assistant_message_id: String,
        ordinal: u64,
        delta: String,
    },
    TextEnded {
        session_id: String,
        assistant_message_id: String,
        ordinal: u64,
        text: String,
    },
    ToolInputStarted {
        session_id: String,
        assistant_message_id: String,
        tool_call_id: String,
        name: String,
    },
    ToolCalled {
        session_id: String,
        assistant_message_id: String,
        tool_call_id: String,
        input: Value,
        executed: Option<bool>,
    },
    ToolSuccess {
        session_id: String,
        assistant_message_id: String,
        tool_call_id: String,
        content: Value,
    },
    ToolFailed {
        session_id: String,
        assistant_message_id: String,
        tool_call_id: String,
        error: SafeError,
    },
    PermissionAsked(PermissionRequest),
    PermissionReplied {
        session_id: String,
        request_id: String,
        reply: String,
    },
    FormCreated(FormInfo),
    FormReplied {
        session_id: String,
        form_id: String,
        answer: Map<String, Value>,
    },
    FormCancelled {
        session_id: String,
        form_id: String,
    },
    Unknown {
        event_type: String,
        session_id: Option<String>,
    },
    Ignored {
        event_type: String,
        session_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum TurnStatus {
    Succeeded,
    Failed {
        error: SafeError,
    },
    Interrupted {
        reason: String,
    },
    /// No complete terminal for this round (disconnect, timeout, crash, missing inbox delivery).
    Incomplete {
        reason: String,
    },
}

impl TurnStatus {
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Succeeded)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnResult {
    pub session_id: String,
    pub inbox_id: String,
    pub status: TurnStatus,
    /// Complete `session.text.ended` texts only; partial deltas are never presented as final.
    pub final_texts: Vec<TextEnded>,
    pub deltas: Vec<TextDelta>,
    pub tools: Vec<ToolCall>,
    pub permissions: Vec<PermissionRequest>,
    pub forms: Vec<FormInfo>,
    pub unknown_events: Vec<String>,
}

impl TurnResult {
    pub fn is_success(&self) -> bool {
        self.status.is_success()
    }
    pub fn final_text(&self) -> Option<&str> {
        self.final_texts.last().map(|t| t.text.as_str())
    }
}

/// SSE envelope as defined by the v2 event schema: `{type, data, id, ...}`.
/// Some v2 events (notably `mcp.status.changed`) carry `location` at the top
/// level, outside `data`; it is preserved separately for location filtering.
#[derive(Debug, Clone, PartialEq)]
pub struct WireEvent {
    pub id: Option<Value>,
    pub event_type: String,
    pub data: Value,
    pub location: Option<Value>,
}

#[derive(Clone)]
#[cfg(unix)]
struct EndpointState {
    base_url: String,
    auth: String,
}

#[derive(Debug, Clone)]
#[cfg(unix)]
struct SessionBinding {
    directory: PathBuf,
    model: ModelRef,
}

#[derive(Default)]
#[cfg(unix)]
struct OpenCodeRuntime {
    endpoint: Option<EndpointState>,
    version: String,
    server_capabilities: Option<ServerInfoCapabilities>,
}

#[cfg(unix)]
struct ManagedOpenCodeChild {
    child: Child,
    process_group: bool,
}

#[cfg(unix)]
pub struct OpenCodeAdapter {
    cfg: InstanceConfig,
    runtime: Mutex<OpenCodeRuntime>,
    child: Mutex<Option<ManagedOpenCodeChild>>,
    client: reqwest::Client,
    owned_sessions: Mutex<BTreeMap<String, SessionBinding>>,
    active_sessions: Arc<Mutex<HashSet<String>>>,
    /// Reconciliation records keyed by `(canonical_location, server_id)`.
    /// Summaries only: no payload, no command, no environment, no session.
    mcp_injections: Mutex<HashMap<(String, String), McpInjectionSummary>>,
    /// Serializes injections per instance so a replacement always stops the
    /// old child before the new one starts.
    mcp_lock: tokio::sync::Mutex<()>,
}

#[cfg(unix)]
impl OpenCodeAdapter {
    pub fn new(cfg: InstanceConfig) -> Self {
        // `no_proxy` avoids forwarding loopback requests through environment proxies.
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client");
        Self {
            cfg,
            runtime: Mutex::new(OpenCodeRuntime::default()),
            child: Mutex::new(None),
            client,
            owned_sessions: Mutex::new(BTreeMap::new()),
            active_sessions: Arc::new(Mutex::new(HashSet::new())),
            mcp_injections: Mutex::new(HashMap::new()),
            mcp_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Connect to an explicitly trusted loopback instance and verify its info/version.
    pub async fn connect_trusted(
        cfg: InstanceConfig,
        trusted: TrustedEndpoint,
    ) -> Result<Self, AdapterError> {
        let base_url = validate_loopback_url(&trusted.base_url)?;
        let auth = basic_auth(&trusted.password);
        let adapter = Self::new(cfg);
        {
            let mut runtime = adapter
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            runtime.endpoint = Some(EndpointState { base_url, auth });
        }
        let report = adapter.verify_instance().await?;
        if !is_supported_v2_version(&report.version) {
            adapter
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .server_capabilities = None;
            return Err(AdapterError::VersionUnsupported {
                found: report.version,
            });
        }
        Ok(adapter)
    }

    /// Launch an isolated `opencode serve` child bound to loopback with isolated XDG roots,
    /// a temporary password and only the authorized model environment passed through.
    pub async fn launch(self) -> Result<Self, AdapterError> {
        // Re-check the entry point at launch time: a binary path validated at
        // config load may have been replaced by a shell/wrapper symlink.
        if rejected_entry_path(&self.cfg.binary) {
            return Err(AdapterError::StartFailed(
                "instance binary is a rejected shell or wrapper entry point".into(),
            ));
        }
        // Re-launching or replacing an instance must stop any prior child and clear old ownership.
        let has_prior = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
            || self
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .endpoint
                .is_some();
        if has_prior {
            self.stop_shared().await;
        }
        let root = &self.cfg.instance_root;
        if !root.is_absolute() {
            return Err(AdapterError::StartFailed(
                "instance root must be absolute".into(),
            ));
        }
        for dir in ["config", "data", "cache", "state", "tmp"] {
            std::fs::create_dir_all(root.join(dir)).map_err(|e| {
                AdapterError::StartFailed(format!("cannot create instance directory: {}", e.kind()))
            })?;
        }
        let password = random_token()?;
        let mut cmd = Command::new(&self.cfg.binary);
        cmd.args(["serve", "--hostname", "127.0.0.1", "--port", "0"])
            // Controlled `InstanceDef.args`: validated shell-free, passed to
            // execve item by item. The loopback binding above is verified again
            // from the child's reported listening URL.
            .args(&self.cfg.launch_args)
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin")),
            )
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("TMPDIR", root.join("tmp"))
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .env("OPENCODE_CONFIG_PROJECT_DISABLE", "1")
            .env("OPENCODE_FLAGS", "litellm")
            .env("OPENCODE_PASSWORD", &password)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let process_group = configure_isolated_process_group(&mut cmd);
        // Allowlisted names only ever receive launcher-produced values; the
        // host environment is never the source of an allowlisted variable.
        for name in &self.cfg.env_allowlist {
            if let Some(value) = launcher_env_value(name, root) {
                cmd.env(name, value);
            }
        }
        self.apply_config_sources(root, &mut cmd)?;
        // Only the authorized model variables are passed through; never copy user OpenCode config.
        for key in ["LITELLM_API_KEY", "LITELLM_BASE_URL"] {
            if let Some(value) = std::env::var(key).ok().filter(|v| !v.is_empty()) {
                cmd.env(key, value);
            }
        }
        let spawned = match cmd.spawn() {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(AdapterError::NotInstalled);
            }
            Err(e) => {
                return Err(AdapterError::StartFailed(format!(
                    "spawn failed: {}",
                    e.kind()
                )));
            }
        };
        // The guard owns the child before any await so cancellation or early return
        // always terminates and reaps it.
        let mut child = ChildGuard::new(spawned, process_group);
        let stdout = child.child_mut().stdout.take();
        let stderr = child.child_mut().stderr.take();
        // Upstream stderr is drained with bounded memory and discarded: it must never reach errors
        // or logs because it can contain environment-derived data.
        if let Some(stderr) = stderr {
            spawn_bounded_stderr_drain(stderr);
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        if let Some(mut stdout) = stdout {
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let mut line = Vec::new();
                let mut reported = false;
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            for &byte in &buf[..n] {
                                if byte == b'\n' {
                                    if !reported {
                                        let text = String::from_utf8_lossy(&line).into_owned();
                                        if parse_listen_line(&text).is_some() {
                                            reported = true;
                                            let _ = tx.send(text);
                                        }
                                    }
                                    line.clear();
                                } else if line.len() < 8192 {
                                    line.push(byte);
                                } else {
                                    // Drop oversized log lines to keep memory bounded.
                                    line.clear();
                                }
                            }
                        }
                    }
                }
            });
        }
        let deadline = Instant::now() + self.cfg.launch_timeout;
        let mut base_url: Option<String> = None;
        let mut stdout_closed = false;
        while Instant::now() < deadline {
            let line = if stdout_closed {
                tokio::time::sleep(Duration::from_millis(100)).await;
                None
            } else {
                match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
                    Ok(Some(line)) => Some(line),
                    Ok(None) => {
                        stdout_closed = true;
                        None
                    }
                    Err(_) => None,
                }
            };
            if let Some(line) = line
                && let Some(url) = parse_listen_line(&line)
            {
                base_url = Some(url);
                break;
            }
            if let Ok(Some(status)) = child.child_mut().try_wait() {
                return Err(AdapterError::StartFailed(format!(
                    "exited before listening ({status})"
                )));
            }
        }
        let Some(base_url) = base_url else {
            child.terminate().await;
            return Err(AdapterError::StartFailed(
                "server did not report a loopback listening URL".into(),
            ));
        };
        let base_url = match validate_loopback_url(&base_url) {
            Ok(url) => url,
            Err(e) => {
                child.terminate().await;
                return Err(e);
            }
        };
        {
            let mut runtime = self
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            runtime.endpoint = Some(EndpointState {
                base_url,
                auth: basic_auth(&password),
            });
        }
        let report = match self.verify_instance().await {
            Ok(report) => report,
            Err(e) => {
                child.terminate().await;
                return Err(e);
            }
        };
        if !is_supported_v2_version(&report.version) {
            self.runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .server_capabilities = None;
            child.terminate().await;
            return Err(AdapterError::VersionUnsupported {
                found: report.version,
            });
        }
        *self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ManagedOpenCodeChild {
            child: child.into_child(),
            process_group,
        });
        Ok(self)
    }

    /// Stop only the child process this adapter launched (SIGTERM, then SIGKILL after grace).
    pub async fn stop(&mut self) {
        self.stop_shared().await;
    }

    async fn stop_shared(&self) {
        let managed = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut managed) = managed {
            let _ = tokio::task::spawn_blocking(move || {
                stop_managed_child(
                    &mut managed.child,
                    managed.process_group,
                    Duration::from_secs(5),
                )
            })
            .await;
        }
        {
            let mut runtime = self
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            runtime.endpoint = None;
            runtime.version.clear();
            runtime.server_capabilities = None;
        }
        self.owned_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.mcp_injections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        // MCP children live in their own process groups (V04) and can be
        // reparented when the server is SIGKILLed; clean the whole attributed
        // tree after the server itself is gone. Shutdown is best-effort: the
        // trait `shutdown()` has no result channel, so a residual tree is only
        // reported (as `Incomplete`/`ResidualProcess`) on the injection paths
        // that do return a result.
        let _ = self.cleanup_mcp_tree(None, None).await;
        // Static-config snapshots are per-instance copies; remove them on
        // stop so a stopped adapter leaves no stale workspace config behind.
        cleanup_config_snapshots(&self.cfg.instance_root);
    }

    /// Blocking full-tree cleanup of MCP processes attributed to this instance,
    /// optionally scoped to one `(canonical_location, server_id)` pair. A
    /// server-scoped cleanup requires the location so same-named servers in
    /// other locations are never touched. Residuals after SIGKILL are returned
    /// to the caller as `AdapterError::McpInjection(ResidualProcess)`.
    async fn cleanup_mcp_tree(
        &self,
        canonical_location: Option<&str>,
        server_id: Option<&str>,
    ) -> Result<(), AdapterError> {
        let instance_id = self.cfg.instance_id.clone();
        let canonical_location = canonical_location.map(str::to_owned);
        let server_id = server_id.map(str::to_owned);
        let report = tokio::task::spawn_blocking(move || {
            cleanup_mcp_processes(
                &instance_id,
                canonical_location.as_deref(),
                server_id.as_deref(),
                Duration::from_secs(2),
            )
        })
        .await
        .unwrap_or_else(|_| {
            // The blocking task still ran to completion even if this future was
            // cancelled while waiting; without its report nothing can be proven.
            McpProcessCleanupReport {
                matched: Vec::new(),
                sigterm_sent: 0,
                sigkill_sent: 0,
                residual: vec![0],
                platform_supported: false,
                elapsed: Duration::ZERO,
            }
        });
        cleanup_report_result(report)
    }

    /// Bind read-only configuration sources into the generated environment.
    /// Both `opencode_project` (`OPENCODE_CONFIG`) and `opencode_global`
    /// (read-only symlink in the isolated XDG config directory) point at a
    /// per-instance controlled snapshot under `<instance_root>/config-snapshots`,
    /// never at the original workspace/host file: OpenCode 2.5.1 hot-reloads
    /// its live config path, so a runtime edit of the declared source must not
    /// be able to inject `mcp` outside the D1 `env -i` wrapper. Each launch
    /// re-validates the original file and refreshes the snapshot.
    /// `OPENCODE_CONFIG_CONTENT` is never used because it leaks into MCP
    /// children.
    fn apply_config_sources(&self, root: &Path, cmd: &mut Command) -> Result<(), AdapterError> {
        let mut current_snapshots: HashSet<String> = HashSet::new();
        let mut snapshot_root: Option<PathBuf> = None;
        let mut project_snapshot: Option<PathBuf> = None;
        let mut global_snapshot: Option<PathBuf> = None;
        for source in &self.cfg.config_sources {
            match source.kind {
                ConfigSourceKind::OpencodeProject => {
                    let Some(path) = source.path.as_deref() else {
                        continue;
                    };
                    // Re-validate at launch: the project file can change between
                    // config load and (re-)launch. The path is relative to the
                    // declared `InstanceDef.root`, never the per-model root.
                    let Ok(canonical_root) = std::fs::canonicalize(&self.cfg.source_root) else {
                        return Err(AdapterError::StartFailed(
                            "opencode project config root is unavailable".into(),
                        ));
                    };
                    let Ok(canonical) = std::fs::canonicalize(canonical_root.join(path)) else {
                        return Err(AdapterError::StartFailed(
                            "opencode project config source is unavailable".into(),
                        ));
                    };
                    if !canonical.starts_with(&canonical_root)
                        || !canonical.is_file()
                        || canonical.file_name().and_then(|name| name.to_str())
                            != Some("opencode.json")
                        || !opencode_static_config_allowed(&canonical)
                    {
                        return Err(AdapterError::StartFailed(
                            "opencode project config source is invalid".into(),
                        ));
                    }
                    let Some(bytes) = read_static_config_bytes(&canonical) else {
                        return Err(AdapterError::StartFailed(
                            "opencode project config source is invalid".into(),
                        ));
                    };
                    let (snapshots, snapshot) =
                        write_config_snapshot(root, &bytes).map_err(|_| {
                            AdapterError::StartFailed(
                                "opencode project config source is invalid".into(),
                            )
                        })?;
                    current_snapshots.insert(config_snapshot_hash(&bytes));
                    snapshot_root = Some(snapshots);
                    project_snapshot = Some(snapshot);
                }
                ConfigSourceKind::OpencodeGlobal => {
                    let Some(path) = source.path.as_deref() else {
                        continue;
                    };
                    // Re-validate the declared absolute normalized path at launch:
                    // no symlink substitution, regular file, no top-level `mcp`.
                    let Ok(canonical) = std::fs::canonicalize(path) else {
                        return Err(AdapterError::StartFailed(
                            "opencode global config source is unavailable".into(),
                        ));
                    };
                    if canonical != path
                        || !canonical.is_file()
                        || canonical.file_name().and_then(|name| name.to_str())
                            != Some("opencode.json")
                        || !opencode_static_config_allowed(&canonical)
                    {
                        return Err(AdapterError::StartFailed(
                            "opencode global config source is invalid".into(),
                        ));
                    }
                    let Some(bytes) = read_static_config_bytes(&canonical) else {
                        return Err(AdapterError::StartFailed(
                            "opencode global config source is invalid".into(),
                        ));
                    };
                    let (snapshots, snapshot) =
                        write_config_snapshot(root, &bytes).map_err(|_| {
                            AdapterError::StartFailed(
                                "opencode global config source is invalid".into(),
                            )
                        })?;
                    current_snapshots.insert(config_snapshot_hash(&bytes));
                    snapshot_root = Some(snapshots);
                    global_snapshot = Some(snapshot);
                }
                _ => {}
            }
        }
        // Remove older per-instance snapshot directories only after every
        // declared source has been written, so concurrent project+global
        // snapshots are both kept for this launch.
        if let Some(snapshot_root) = &snapshot_root {
            cleanup_stale_config_snapshots(snapshot_root, &current_snapshots);
        }
        if let Some(snapshot) = project_snapshot {
            cmd.env("OPENCODE_CONFIG", snapshot);
        }
        if let Some(snapshot) = global_snapshot {
            let dir = root.join("config").join("opencode");
            std::fs::create_dir_all(&dir).map_err(|e| {
                AdapterError::StartFailed(format!(
                    "cannot create instance config directory: {}",
                    e.kind()
                ))
            })?;
            let link = dir.join("opencode.json");
            match std::fs::symlink_metadata(&link) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    let _ = std::fs::remove_file(&link);
                }
                Ok(_) => {
                    return Err(AdapterError::StartFailed(
                        "instance global config link target is not a symlink".into(),
                    ));
                }
                Err(_) => {}
            }
            let linked = create_symlink(&snapshot, &link);
            linked.map_err(|e| {
                AdapterError::StartFailed(format!("cannot link global config: {e}"))
            })?;
        }
        Ok(())
    }

    fn mcp_launch_context(&self, canonical_location: &str) -> McpLaunchContext {
        let scratch = self.cfg.instance_root.join("tmp").join("mcp-home");
        let _ = std::fs::create_dir_all(&scratch);
        McpLaunchContext {
            instance_id: self.cfg.instance_id.clone(),
            canonical_location: canonical_location.to_owned(),
            scratch_dir: scratch,
            path: std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin")),
            env_wrapper: mcp_env_wrapper_path().unwrap_or_else(|| PathBuf::from("/usr/bin/env")),
        }
    }

    /// Reconciliation records kept for replay; summaries only.
    pub fn mcp_injection_summaries(&self) -> Vec<McpInjectionSummary> {
        let mut summaries: Vec<McpInjectionSummary> = self
            .mcp_injections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        summaries.sort_by(|a, b| {
            (&a.canonical_location, &a.server_id).cmp(&(&b.canonical_location, &b.server_id))
        });
        summaries
    }

    fn record_mcp_injection(
        &self,
        key: &(String, String),
        transport_kind: &str,
        fingerprint: &str,
        status: McpInjectionStatus,
    ) {
        self.mcp_injections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                key.clone(),
                McpInjectionSummary {
                    canonical_location: key.0.clone(),
                    server_id: key.1.clone(),
                    transport_kind: transport_kind.to_owned(),
                    injection_fingerprint: fingerprint.to_owned(),
                    updated_at_unix: unix_now_secs(),
                    status,
                },
            );
    }

    fn location_query(directory: &str) -> String {
        format!("?location%5Bdirectory%5D={}", url_encode(directory))
    }

    async fn mcp_upstream_state(
        &self,
        directory: &str,
        server_id: &str,
    ) -> Result<McpUpstreamState, AdapterError> {
        let value = self
            .get_json(&format!("/api/mcp{}", Self::location_query(directory)))
            .await
            .map_err(|error| match error {
                AdapterError::LoginUnavailable(inner) => AdapterError::LoginUnavailable(inner),
                AdapterError::RateLimited => AdapterError::RateLimited,
                _ => AdapterError::McpInjection(McpInjectionError::Protocol),
            })?;
        let entries = value
            .get("data")
            .and_then(Value::as_array)
            .or_else(|| value.as_array())
            .ok_or(AdapterError::McpInjection(McpInjectionError::Protocol))?;
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.get("name").and_then(Value::as_str) == Some(server_id))
        else {
            return Ok(McpUpstreamState::Absent);
        };
        let status = entry.get("status");
        // `status.error` carries raw child stderr (V04). It is only peeked at
        // to pick a private diagnostic class and is never stored or returned.
        let error_text = status
            .and_then(|status| status.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let state = match status
            .and_then(|status| status.get("status"))
            .and_then(Value::as_str)
        {
            Some("connected") => McpUpstreamState::Connected,
            Some("pending") => McpUpstreamState::Pending,
            Some("failed") => {
                let upper = error_text.to_ascii_lowercase();
                if upper.contains("timed out") || upper.contains("timeout") {
                    McpUpstreamState::Failed(McpInjectionError::StartTimeout)
                } else if upper.contains("version negotiation") {
                    McpUpstreamState::Failed(McpInjectionError::Protocol)
                } else if upper.contains("command is empty") || upper.contains("childprocess.spawn")
                {
                    McpUpstreamState::Failed(McpInjectionError::InvalidCommand)
                } else {
                    McpUpstreamState::Failed(McpInjectionError::Protocol)
                }
            }
            Some("needs_auth") => McpUpstreamState::NeedsAuth,
            Some("disabled") => McpUpstreamState::Disabled,
            _ => McpUpstreamState::Unknown,
        };
        Ok(state)
    }

    /// Synchronous runtime `PUT /api/experimental/mcp/{server}` with the
    /// explicit upstream `timeout.startup` embedded in the config. The Daemon
    /// deadline is strictly shorter; a PUT it did not see complete is a
    /// `StartTimeout`, never a success.
    async fn put_mcp_server(
        &self,
        directory: &str,
        plan: &McpLocalLaunchPlan,
    ) -> Result<(), AdapterError> {
        let path = format!(
            "/api/experimental/mcp/{}{}",
            url_encode_segment(&plan.server_id),
            Self::location_query(directory)
        );
        let config = serde_json::json!({
            // Canonical `mcp.servers.<name>` shape via the runtime API; the
            // deprecated `mcp.<name>` shape is never generated. No
            // `environment` field: OpenCode 2.5.1 cannot whitelist env, the
            // `env -i` wrapper inside `command` is what scrubs credentials.
            "type": "local",
            "command": plan.command,
            "timeout": {"startup": plan.startup_timeout_ms},
        });
        let deadline = mcp_put_deadline(plan.startup_timeout_ms);
        let (status, _text) = self
            .send_raw_with_timeout(
                reqwest::Method::PUT,
                &path,
                Some(serde_json::json!({"config": config})),
                deadline,
            )
            .await
            .map_err(|error| match error {
                AdapterError::LoginUnavailable(inner) => AdapterError::LoginUnavailable(inner),
                AdapterError::RateLimited => AdapterError::RateLimited,
                AdapterError::Unknown(_) => {
                    AdapterError::McpInjection(McpInjectionError::StartTimeout)
                }
                other => other,
            })?;
        match status {
            200..=204 => Ok(()),
            400 => Err(AdapterError::McpInjection(
                McpInjectionError::InvalidCommand,
            )),
            401 | 403 => Err(AdapterError::LoginUnavailable(
                "instance rejected credentials".into(),
            )),
            _ => Err(AdapterError::McpInjection(McpInjectionError::Protocol)),
        }
    }

    /// `DELETE /api/experimental/mcp/{server}` for the same location: stops the
    /// old child before a different fingerprint replaces it.
    async fn remove_mcp_server(
        &self,
        directory: &str,
        server_id: &str,
    ) -> Result<(), AdapterError> {
        let path = format!(
            "/api/experimental/mcp/{}{}",
            url_encode_segment(server_id),
            Self::location_query(directory)
        );
        // Cleanup DELETE is bounded shorter than ordinary control requests so a
        // stalled upstream cannot delay fail-closed teardown.
        let timeout = self.cfg.http_timeout.min(Duration::from_secs(2));
        let (status, _text) = self
            .send_raw_with_timeout(reqwest::Method::DELETE, &path, None, timeout)
            .await
            .map_err(|_| AdapterError::McpInjection(McpInjectionError::Protocol))?;
        match status {
            200..=204 | 404 => Ok(()),
            _ => Err(AdapterError::McpInjection(McpInjectionError::Protocol)),
        }
    }

    /// Wait for `mcp.status.changed` of `server_id` at `directory` on the
    /// global event stream. The event carries no status, so callers re-read
    /// `GET /api/mcp` afterwards. Errors opening the stream degrade to polling.
    async fn wait_mcp_status_changed(
        &self,
        directory: &str,
        server_id: &str,
        stream: &mut Option<EventStream>,
        max_wait: Duration,
    ) -> bool {
        let deadline = Instant::now() + max_wait;
        let poll = self.cfg.mcp_reconcile_poll_interval;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            if stream.is_none() {
                *stream = self.open_event_stream_inner().await.ok();
                if stream.is_none() {
                    tokio::time::sleep(remaining.min(poll)).await;
                    continue;
                }
            }
            let Some(current) = stream.as_mut() else {
                return false;
            };
            match tokio::time::timeout(remaining, current.next_wire()).await {
                Ok(Ok(Some(event))) => {
                    if event.event_type != "mcp.status.changed" {
                        continue;
                    }
                    // Real v2.5.1 emits `location` at the envelope top level
                    // (`data` only carries `server`, without status). Match
                    // this exact location so another location's same-named
                    // server never wakes this reconcile.
                    let event_location = event
                        .location
                        .as_ref()
                        .and_then(|location| location.get("directory"))
                        .and_then(Value::as_str);
                    let matches = event_location == Some(directory)
                        && event.data.get("server").and_then(Value::as_str) == Some(server_id);
                    if matches {
                        return true;
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                    // Stream ended, failed or the slice timed out: fall back to
                    // polling for the remainder of the deadline.
                    *stream = None;
                    tokio::time::sleep(remaining.min(poll)).await;
                }
            }
        }
    }

    /// Reconcile `GET /api/mcp?location[directory]` with `mcp.status.changed`
    /// until a definitive state or the deadline. Only `Connected` here may be
    /// reported as connected.
    async fn reconcile_mcp_state(
        &self,
        directory: &str,
        server_id: &str,
        deadline: Duration,
    ) -> McpUpstreamState {
        let end = Instant::now() + deadline;
        let mut stream: Option<EventStream> = None;
        loop {
            match self.mcp_upstream_state(directory, server_id).await {
                Ok(
                    state @ (McpUpstreamState::Connected
                    | McpUpstreamState::Failed(_)
                    | McpUpstreamState::NeedsAuth
                    | McpUpstreamState::Disabled),
                ) => return state,
                Ok(_) => {}
                Err(_) => return McpUpstreamState::Unknown,
            }
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return self
                    .mcp_upstream_state(directory, server_id)
                    .await
                    .unwrap_or(McpUpstreamState::Unknown);
            }
            // One polling slice: a matching `mcp.status.changed` returns early,
            // otherwise the slice elapses and `GET /api/mcp` is read again.
            self.wait_mcp_status_changed(
                directory,
                server_id,
                &mut stream,
                remaining.min(self.cfg.mcp_reconcile_poll_interval),
            )
            .await;
        }
    }

    /// Ensure `injection` is live at `directory`. Location-scoped: every
    /// session bound to the same canonical directory shares this MCP set.
    ///
    /// Flow (D6): reconcile `GET /api/mcp` → stop a differing old child →
    /// synchronous `PUT` with explicit `timeout.startup` and a shorter Daemon
    /// deadline → reconcile `GET /api/mcp` + `mcp.status.changed` →
    /// `Connected`. Reload, restart and evict all show the server as absent,
    /// so the same call replays the PUT from the kept summary's fingerprint.
    pub async fn ensure_mcp_injection(
        &self,
        directory: &Path,
        injection: &McpInjection,
    ) -> Result<McpInjectionStatus, AdapterError> {
        let canonical = self.validate_directory(directory)?;
        let Some(directory_text) = canonical.to_str().map(ToOwned::to_owned) else {
            return Err(AdapterError::McpInjection(
                McpInjectionError::InvalidCommand,
            ));
        };
        let context = self.mcp_launch_context(&directory_text);
        let plan = injection
            .local_launch_plan(&context)
            .map_err(AdapterError::McpInjection)?;
        let fingerprint = injection.fingerprint();
        let key = (directory_text.clone(), plan.server_id.clone());
        let _guard = self.mcp_lock.lock().await;
        let previous = self
            .mcp_injections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .cloned();
        match self
            .mcp_upstream_state(&directory_text, &plan.server_id)
            .await?
        {
            McpUpstreamState::Connected
                if previous
                    .as_ref()
                    .is_some_and(|summary| summary.injection_fingerprint == fingerprint) =>
            {
                // Still live with our fingerprint: the volatile PUT survived.
                return Ok(McpInjectionStatus::Connected);
            }
            McpUpstreamState::Connected => {
                // Live but not provably ours (different fingerprint or a
                // foreign entry under our name): stop the old child first.
                self.remove_mcp_server(&directory_text, &plan.server_id)
                    .await?;
                self.cleanup_mcp_tree(Some(&directory_text), Some(&plan.server_id))
                    .await?;
            }
            McpUpstreamState::Absent => {}
            _ => {
                // A failed, half-started or foreign-state entry may still own
                // processes in the startup window (V04); unbind it best-effort
                // and sweep before replacing.
                let _ = self
                    .remove_mcp_server(&directory_text, &plan.server_id)
                    .await;
                self.cleanup_mcp_tree(Some(&directory_text), Some(&plan.server_id))
                    .await?;
            }
        }
        self.record_mcp_injection(
            &key,
            &injection.transport_kind,
            &fingerprint,
            McpInjectionStatus::Pending,
        );
        if let Err(error) = self.put_mcp_server(&directory_text, &plan).await {
            let primary_status = matches!(
                &error,
                AdapterError::McpInjection(McpInjectionError::StartTimeout)
            )
            .then_some(McpInjectionStatus::Incomplete)
            .unwrap_or(McpInjectionStatus::Failed);
            // The synchronous upstream PUT may still be running or may just
            // have registered the server: unbind best-effort first, then sweep
            // the attributed process tree.
            let _ = self
                .remove_mcp_server(&directory_text, &plan.server_id)
                .await;
            let cleanup = self
                .cleanup_mcp_tree(Some(&directory_text), Some(&plan.server_id))
                .await;
            let (status, returned) = failed_injection_outcome(primary_status, error, cleanup);
            self.record_mcp_injection(&key, &injection.transport_kind, &fingerprint, status);
            return Err(returned);
        }
        let state = self
            .reconcile_mcp_state(
                &directory_text,
                &plan.server_id,
                self.cfg.mcp_reconcile_timeout,
            )
            .await;
        let (status, result) = match state {
            McpUpstreamState::Connected => (McpInjectionStatus::Connected, Ok(())),
            McpUpstreamState::Failed(error) => (McpInjectionStatus::Failed, Err(error)),
            McpUpstreamState::NeedsAuth => (
                McpInjectionStatus::Failed,
                Err(McpInjectionError::NeedsAuth),
            ),
            McpUpstreamState::Disabled | McpUpstreamState::Unknown => (
                McpInjectionStatus::Incomplete,
                Err(McpInjectionError::Protocol),
            ),
            McpUpstreamState::Pending | McpUpstreamState::Absent => (
                McpInjectionStatus::Incomplete,
                Err(McpInjectionError::StartTimeout),
            ),
        };
        self.record_mcp_injection(&key, &injection.transport_kind, &fingerprint, status);
        match result {
            Ok(()) => Ok(McpInjectionStatus::Connected),
            Err(error) => {
                let _ = self
                    .remove_mcp_server(&directory_text, &plan.server_id)
                    .await;
                let cleanup = self
                    .cleanup_mcp_tree(Some(&directory_text), Some(&plan.server_id))
                    .await;
                let (final_status, returned) =
                    failed_injection_outcome(status, AdapterError::McpInjection(error), cleanup);
                self.record_mcp_injection(
                    &key,
                    &injection.transport_kind,
                    &fingerprint,
                    final_status,
                );
                Err(returned)
            }
        }
    }

    /// True when this adapter launched a child process that has already exited.
    /// Used by the daemon target registry to drop stale adapters before reuse.
    pub fn process_exited(&mut self) -> bool {
        self.process_exited_shared()
    }

    fn process_exited_shared(&self) -> bool {
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match child.as_mut() {
            Some(managed) => matches!(managed.child.try_wait(), Ok(Some(_))),
            None => false,
        }
    }

    pub fn report(&self) -> InstanceReport {
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pid = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|c| c.child.id());
        InstanceReport {
            instance_id: self.cfg.instance_id.clone(),
            version: runtime.version.clone(),
            base_url: runtime
                .endpoint
                .as_ref()
                .map(|e| e.base_url.clone())
                .unwrap_or_default(),
            pid,
        }
    }

    async fn verify_instance(&self) -> Result<InstanceReport, AdapterError> {
        {
            let mut runtime = self
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            runtime.server_capabilities = None;
        }
        let (status, text) = self
            .send_raw(reqwest::Method::GET, "/api/info", None)
            .await?;
        if status != 200 {
            self.runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .version
                .clear();
            return Err(classify_http_failure(status, "GET /api/info", &text));
        }
        let info: Value = serde_json::from_str(&text).map_err(|_| {
            self.runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .version
                .clear();
            AdapterError::Unknown("server info was not valid JSON".into())
        })?;
        let version = info
            .get("version")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                self.runtime
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .version
                    .clear();
                AdapterError::Unknown("server info did not report a version".into())
            })?
            .to_string();
        let server_capabilities = parse_server_info_capabilities(&info, &version);
        let base_url = {
            let mut runtime = self
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            runtime.version = version.clone();
            runtime.server_capabilities = server_capabilities;
            runtime
                .endpoint
                .as_ref()
                .map(|e| e.base_url.clone())
                .unwrap_or_default()
        };
        let pid = info.get("pid").and_then(Value::as_u64).map(|v| v as u32);
        Ok(InstanceReport {
            instance_id: self.cfg.instance_id.clone(),
            version,
            base_url,
            pid,
        })
    }

    async fn send_raw(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, String), AdapterError> {
        self.send_raw_with_timeout(method, path, body, self.cfg.http_timeout)
            .await
    }

    async fn send_raw_with_timeout(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<(u16, String), AdapterError> {
        let endpoint = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .endpoint
            .clone()
            .ok_or_else(|| AdapterError::Unknown("instance not started".into()))?;
        let url = format!("{}{}", endpoint.base_url, path);
        let auth = endpoint.auth;
        let request = async move {
            let mut req = self
                .client
                .request(method, &url)
                .header("Authorization", &auth);
            if let Some(body) = body {
                req = req
                    .header("content-type", "application/json")
                    .body(serde_json::to_string(&body).unwrap_or_else(|_| "{}".into()));
            }
            let response = req
                .send()
                .await
                .map_err(|_| AdapterError::Unknown("instance unreachable".into()))?;
            let status = response.status().as_u16();
            let text = response
                .text()
                .await
                .map_err(|_| AdapterError::Unknown("failed to read instance response".into()))?;
            Ok::<_, AdapterError>((status, text))
        };
        let (status, text) = match tokio::time::timeout(timeout, request).await {
            Ok(result) => result?,
            Err(_) => return Err(AdapterError::Unknown("instance request timed out".into())),
        };
        if status == 401 || status == 403 {
            return Err(AdapterError::LoginUnavailable(
                "instance rejected credentials".into(),
            ));
        }
        Ok((status, text))
    }

    async fn get_json(&self, path: &str) -> Result<Value, AdapterError> {
        self.get_json_with_timeout(path, self.cfg.http_timeout)
            .await
    }

    async fn get_json_with_timeout(
        &self,
        path: &str,
        timeout: Duration,
    ) -> Result<Value, AdapterError> {
        let (status, text) = self
            .send_raw_with_timeout(reqwest::Method::GET, path, None, timeout)
            .await?;
        if status != 200 {
            return Err(classify_http_failure(status, "GET", &text));
        }
        serde_json::from_str(&text)
            .map_err(|_| AdapterError::Protocol("response was not valid JSON".into()))
    }

    async fn get_interaction_json(&self, path: &str) -> Result<Value, AdapterError> {
        let (status, text) = self.send_raw(reqwest::Method::GET, path, None).await?;
        if matches!(status, 404 | 409 | 410) {
            return Err(AdapterError::InteractionNotPending);
        }
        if status != 200 {
            return Err(classify_http_failure(status, "GET", &text));
        }
        serde_json::from_str(&text)
            .map_err(|_| AdapterError::Protocol("response was not valid JSON".into()))
    }

    async fn post_json(&self, path: &str, body: Value) -> Result<Value, AdapterError> {
        self.post_json_with_timeout(path, body, self.cfg.http_timeout)
            .await
    }

    async fn post_json_with_timeout(
        &self,
        path: &str,
        body: Value,
        timeout: Duration,
    ) -> Result<Value, AdapterError> {
        let (status, text) = self
            .send_raw_with_timeout(reqwest::Method::POST, path, Some(body), timeout)
            .await?;
        if status == 204 || text.trim().is_empty() && status < 300 {
            return Ok(Value::Null);
        }
        if !(200..300).contains(&status) {
            return Err(classify_http_failure(status, "POST", &text));
        }
        serde_json::from_str(&text)
            .map_err(|_| AdapterError::Protocol("response was not valid JSON".into()))
    }

    async fn post_interaction_json(&self, path: &str, body: Value) -> Result<Value, AdapterError> {
        let (status, text) = self
            .send_raw(reqwest::Method::POST, path, Some(body))
            .await?;
        if matches!(status, 404 | 409 | 410) {
            return Err(AdapterError::InteractionNotPending);
        }
        if status == 204 || text.trim().is_empty() && status < 300 {
            return Ok(Value::Null);
        }
        if !(200..300).contains(&status) {
            return Err(classify_http_failure(status, "POST", &text));
        }
        serde_json::from_str(&text)
            .map_err(|_| AdapterError::Protocol("response was not valid JSON".into()))
    }

    // The second upstream read follows the asynchronous binding check. Do
    // not reuse a normal reply method here: those methods can await another
    // binding/detail lookup after the caller has checked the turn fence.
    async fn commit_delegated_interaction(
        &self,
        action: DelegatedInteraction<'_>,
        still_active: AdapterFuture<'_, bool>,
    ) -> Result<(), AdapterError> {
        use reqwest::Method;
        let (method, path, body) = match action {
            DelegatedInteraction::Reject(expected, message) => {
                self.verify_session_binding(&expected.session_id).await?;
                let current = self
                    .get_permission(&expected.session_id, &expected.id)
                    .await?;
                if current != *expected {
                    return Err(AdapterError::InteractionNotPending);
                }
                let mut body = json!({"decision":"reject"});
                if let Some(message) = message {
                    body["message"] = Value::String(message.into());
                }
                (
                    Method::POST,
                    format!(
                        "/api/session/{}/permission/{}/reply",
                        url_encode_segment(&expected.session_id),
                        url_encode_segment(&expected.id)
                    ),
                    Some(body),
                )
            }
            DelegatedInteraction::Answer(expected, answer) => {
                self.verify_delegated_form(expected).await?;
                validate_form_answer(expected, &answer)?;
                (
                    Method::POST,
                    format!(
                        "/api/session/{}/form/{}/reply",
                        url_encode_segment(&expected.session_id),
                        url_encode_segment(&expected.id)
                    ),
                    Some(json!({"answer":answer})),
                )
            }
            DelegatedInteraction::Cancel(expected, message) => {
                self.verify_delegated_form(expected).await?;
                (
                    Method::DELETE,
                    Self::cancel_form_path(&expected.session_id, &expected.id, message),
                    None,
                )
            }
        };
        if !still_active.await {
            return Err(AdapterError::InteractionNotPending);
        }
        let (status, text) = self.send_raw(method, &path, body).await?;
        // Once sent, an unreadable response cannot establish that the write
        // was rejected. Only classify pre-write validation errors as conflicts.
        match status {
            404 | 409 | 410 => Err(AdapterError::InteractionNotPending),
            204 => Ok(()),
            200 if matches!(serde_json::from_str::<bool>(&text), Ok(true)) => Ok(()),
            200..=299 => Err(AdapterError::Unknown(
                "unverified interaction receipt".into(),
            )),
            _ => Err(classify_http_failure(status, "interaction", &text)),
        }
    }

    async fn verify_delegated_form(&self, expected: &FormInfo) -> Result<(), AdapterError> {
        self.verify_session_binding(&expected.session_id).await?;
        let current = self.get_form(&expected.session_id, &expected.id).await?;
        if current.info != *expected || current.state != FormState::Pending {
            return Err(AdapterError::InteractionNotPending);
        }
        Ok(())
    }

    /// Resolve and validate a working directory against the instance's allowed roots.
    pub fn validate_directory(&self, path: &Path) -> Result<PathBuf, AdapterError> {
        validate_allowed_directory(&self.cfg.allowed_directories, path)
    }

    /// Fetch the live model catalog for a validated directory.
    pub async fn list_models(&self, directory: &Path) -> Result<Vec<ModelOption>, AdapterError> {
        let dir = self.validate_directory(directory)?;
        self.list_models_in(&dir, self.cfg.http_timeout, false)
            .await
    }

    /// Derive confirmed instance capabilities from the adapter's verified
    /// `/api/info` probe and a live model catalog. Returns `None` when the
    /// adapter is not connected, not a verified v2 server, or upstream
    /// capabilities could not be confirmed (callers must fail closed).
    pub fn probed_capabilities(&self, models: &[ModelOption]) -> Option<ProbedCapabilities> {
        let (connected, version, info_caps) = {
            let runtime = self
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                runtime.endpoint.is_some(),
                runtime.version.clone(),
                runtime.server_capabilities,
            )
        };
        if !connected || !is_supported_v2_version(&version) {
            return None;
        }
        let info_caps = info_caps?;
        let has_tool_capable_model = models
            .iter()
            .any(|model| model.enabled && model.status != "deprecated" && model.tools);
        let mut interactions = Vec::new();
        if has_tool_capable_model {
            if info_caps.supports_permission {
                interactions.push("permission".to_owned());
            }
            if info_caps.supports_question {
                interactions.push("question".to_owned());
            }
        }
        let supports_permission_reject_message =
            has_tool_capable_model && info_caps.supports_permission;
        // OD-01: OpenCode may publish delegation only when the live v2 probe,
        // interrupt capability and a non-empty enabled model catalog all confirm.
        let has_valid_model_catalog = models
            .iter()
            .any(|model| model.enabled && model.status != "deprecated");
        Some(ProbedCapabilities {
            interactions,
            supports_interrupt: info_caps.supports_interrupt,
            supports_permission_reject_message,
            supports_history_replay: true,
            supports_steer: false,
            // Location-scoped runtime MCP injection through
            // `PUT /api/experimental/mcp/{server}` (V04, D1/D6): the verified
            // v2 instance exposes the endpoint and the adapter reconciles it.
            supports_tool_injection: true,
            supports_config_options: false,
            config_options: Vec::new(),
            supports_delegation: info_caps.supports_interrupt && has_valid_model_catalog,
        })
    }

    /// Re-verify the live upstream instance (`/api/info`), fetch the live model
    /// catalog (`/api/model`) for `directory`, and derive confirmed capabilities
    /// from those actual probe responses.
    pub async fn probe_directory(
        &mut self,
        directory: &Path,
    ) -> Result<DirectoryProbe, AdapterError> {
        self.probe_directory_shared(directory, false).await
    }

    async fn probe_directory_shared(
        &self,
        directory: &Path,
        exact: bool,
    ) -> Result<DirectoryProbe, AdapterError> {
        let dir = self.validate_directory(directory)?;
        let connected = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .endpoint
            .is_some();
        if !connected {
            self.runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .server_capabilities = None;
            return Err(AdapterError::Unknown("instance not started".into()));
        }
        let report = self.verify_instance().await?;
        if !is_supported_v2_version(&report.version) {
            self.runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .server_capabilities = None;
            return Err(AdapterError::VersionUnsupported {
                found: report.version,
            });
        }
        let models = match self
            .list_models_in(&dir, self.cfg.http_timeout, exact)
            .await
        {
            Ok(models) => models,
            Err(error) => {
                self.runtime
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .server_capabilities = None;
                return Err(error);
            }
        };
        let capabilities = self.probed_capabilities(&models);
        Ok(DirectoryProbe {
            models,
            capabilities,
        })
    }

    async fn list_models_in(
        &self,
        dir: &Path,
        timeout: Duration,
        exact: bool,
    ) -> Result<Vec<ModelOption>, AdapterError> {
        let encoded = url_encode(&dir.to_string_lossy());
        let value = self
            .get_json_with_timeout(
                &format!("/api/model?location%5Bdirectory%5D={encoded}"),
                timeout,
            )
            .await?;
        let list = match &value {
            Value::Array(list) => list.clone(),
            Value::Object(obj) => obj
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| AdapterError::Protocol("model catalog missing data array".into()))?,
            _ => {
                return Err(AdapterError::Protocol(
                    "model catalog has unexpected shape".into(),
                ));
            }
        };
        let options: Vec<_> = list.iter().filter_map(parse_model_option).collect();
        if exact
            && !list.is_empty()
            && options.iter().any(|m| {
                m.provider_id == self.cfg.model.provider_id
                    && (m.id == self.cfg.model.id || m.model_id == self.cfg.model.id)
            })
        {
            self.require_catalog_member(&list, &options)?;
        }
        Ok(options)
    }

    fn require_catalog_member(
        &self,
        raw: &[Value],
        models: &[ModelOption],
    ) -> Result<(), AdapterError> {
        let selected = &self.cfg.model;
        let invalid = || AdapterError::InvalidModelSelection {
            model: selected.display(),
            detail: "expected one enabled catalog member with the selected id and variant".into(),
        };
        let mut matching = models
            .iter()
            .filter(|m| m.provider_id == selected.provider_id && m.id == selected.id);
        let model = matching.next().ok_or_else(invalid)?;
        if matching.next().is_some() || !model.enabled || model.status == "deprecated" {
            return Err(invalid());
        }
        // The general parser skips malformed variant entries. Do not treat
        // a partial or malformed list as a verified delegation target.
        let item = raw
            .iter()
            .find(|value| value["providerID"] == model.provider_id && value["id"] == model.id)
            .ok_or_else(invalid)?;
        if item.get("variants").is_some_and(
            |v| !matches!(v, Value::Array(items) if items.len() == model.variants.len()),
        ) {
            return Err(invalid());
        }
        let projected = project_model_for_tool(
            TOOL_OPENCODE,
            &NativeModelEntry {
                provider_id: Some(&model.provider_id),
                model_id: Some(&model.id),
                name: Some(&model.name),
                variants: Some(model.variants.clone()),
                tools: model.tools,
            },
        )
        .ok_or_else(invalid)?;
        if projected.variants.is_empty() && !selected.variant.is_empty() {
            return Err(AdapterError::ModelUnavailable {
                model: selected.display(),
                detail: "configured variants are not present in the catalog".into(),
            });
        }
        if projected.variants.is_empty() || projected.variants.contains(&selected.variant) {
            Ok(())
        } else {
            Err(invalid())
        }
    }

    /// Discover and validate the configured model, waiting for cold plugin activation but never
    /// falling back to a different model. Classifies login vs model vs unverifiable states.
    pub async fn discover_model(&self, directory: &Path) -> Result<ModelOption, AdapterError> {
        self.validate_session_model(&self.cfg.model, false)?;
        self.discover_model_for(directory, false).await
    }

    async fn discover_model_for(
        &self,
        directory: &Path,
        exact: bool,
    ) -> Result<ModelOption, AdapterError> {
        let dir = self.validate_directory(directory)?;
        let deadline = Instant::now() + self.cfg.model_discovery_timeout;
        // A cold plugin may publish a model before its configured variants.
        // Wait only during discovery, never after creating or adopting a session.
        let activation_deadline = deadline.min(Instant::now() + Duration::from_secs(2));
        let mut catalog_reachable_missing = false;
        let mut last_error: Option<AdapterError> = None;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if catalog_reachable_missing {
                    // Catalog was reachable; only now classify login vs missing model.
                    self.classify_model_absence(&dir).await?;
                    return Err(AdapterError::ModelUnavailable {
                        model: self.cfg.model.display(),
                        detail: "model not present in catalog".into(),
                    });
                }
                if let Some(e) = last_error {
                    return Err(AdapterError::Unknown(format!(
                        "model catalog unavailable: {e}"
                    )));
                }
            }
            let request_timeout = remaining
                .max(Duration::from_millis(1))
                .min(self.cfg.http_timeout);
            match self.list_models_in(&dir, request_timeout, exact).await {
                Ok(models) => {
                    if let Some(model) = models.iter().find(|m| {
                        m.provider_id == self.cfg.model.provider_id
                            && (m.id == self.cfg.model.id
                                || (!exact && m.model_id == self.cfg.model.id))
                    }) {
                        if !model.enabled || model.status == "deprecated" {
                            return Err(AdapterError::ModelUnavailable {
                                model: self.cfg.model.display(),
                                detail: "model is disabled or deprecated in the catalog".into(),
                            });
                        }
                        let selected = &self.cfg.model;
                        if !exact && !model.supports_variant(&selected.variant) {
                            return Err(AdapterError::InvalidModelSelection {
                                model: self.cfg.model.display(),
                                detail: "variant is not offered by the model catalog".into(),
                            });
                        }
                        return Ok(model.clone());
                    }
                    catalog_reachable_missing = true;
                    last_error = None;
                    if Instant::now() >= deadline {
                        self.classify_model_absence(&dir).await?;
                        return Err(AdapterError::ModelUnavailable {
                            model: self.cfg.model.display(),
                            detail: "model not present in catalog".into(),
                        });
                    }
                }
                Err(AdapterError::ModelUnavailable { .. })
                    if exact && Instant::now() < activation_deadline => {}
                Err(e) if exact => return Err(e),
                Err(e @ AdapterError::LoginUnavailable(_))
                | Err(e @ AdapterError::RateLimited)
                | Err(e @ AdapterError::Protocol(_)) => return Err(e),
                Err(e) => {
                    catalog_reachable_missing = false;
                    if Instant::now() >= deadline {
                        return Err(AdapterError::Unknown(format!(
                            "model catalog unavailable: {e}"
                        )));
                    }
                    last_error = Some(e);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                continue;
            }
            tokio::time::sleep(Duration::from_millis(100).min(remaining)).await;
        }
    }

    async fn classify_model_absence(&self, dir: &Path) -> Result<(), AdapterError> {
        let encoded = url_encode(&dir.to_string_lossy());
        let path = format!("/api/integration?location%5Bdirectory%5D={encoded}");
        let value = match self.get_json(&path).await {
            Ok(value) => value,
            Err(e @ AdapterError::LoginUnavailable(_))
            | Err(e @ AdapterError::RateLimited)
            | Err(e @ AdapterError::Protocol(_)) => return Err(e),
            Err(e) => {
                return Err(AdapterError::Unknown(format!(
                    "integration state unavailable: {e}"
                )));
            }
        };
        let list = match &value {
            Value::Array(list) => list.clone(),
            Value::Object(obj) => obj
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| AdapterError::Unknown("integration response missing data".into()))?,
            _ => {
                return Err(AdapterError::Unknown(
                    "integration response has unexpected shape".into(),
                ));
            }
        };
        let integration = list.iter().find(|i| {
            i.get("id").and_then(Value::as_str) == Some(self.cfg.model.provider_id.as_str())
        });
        let Some(integration) = integration else {
            return Err(AdapterError::LoginUnavailable(format!(
                "provider {} is not available for this instance",
                self.cfg.model.provider_id
            )));
        };
        let connected = integration
            .get("connections")
            .and_then(Value::as_array)
            .map(|c| !c.is_empty())
            .unwrap_or(false);
        if connected {
            Err(AdapterError::ModelUnavailable {
                model: self.cfg.model.display(),
                detail: "provider connected but model not offered".into(),
            })
        } else {
            Err(AdapterError::LoginUnavailable(format!(
                "provider {} has no connection",
                self.cfg.model.provider_id
            )))
        }
    }

    /// Create a session bound to the validated directory and explicitly verified model.
    pub async fn create_session(&self, directory: &Path) -> Result<SessionInfo, AdapterError> {
        let dir = self.validate_directory(directory)?;
        self.discover_model(&dir).await?;
        self.create_verified_session(&dir).await
    }

    async fn create_verified_session(&self, dir: &Path) -> Result<SessionInfo, AdapterError> {
        let variant = self.cfg.model.native_variant();
        let dir_text = dir.to_string_lossy().to_string();
        let body = json!({
            "location": {"directory": dir_text},
            "model": {
                "providerID": self.cfg.model.provider_id,
                "id": self.cfg.model.id,
                "variant": variant,
            }
        });
        let value = self.post_json("/api/session", body).await?;
        let info = parse_session_info(&value.get("data").cloned().unwrap_or(Value::Null))?;
        let location = info.location_directory.as_deref().ok_or_else(|| {
            AdapterError::Protocol("created session did not report a location".into())
        })?;
        let bound = Path::new(location);
        let bound_canonical = std::fs::canonicalize(bound).map_err(|_| {
            AdapterError::Protocol("created session location is not accessible".into())
        })?;
        if bound_canonical != dir {
            return Err(AdapterError::Protocol(
                "created session location does not match the requested directory".into(),
            ));
        }
        let selected = info.model.as_ref().ok_or_else(|| {
            AdapterError::Protocol("created session did not report its model".into())
        })?;
        if selected.provider_id != self.cfg.model.provider_id
            || selected.id != self.cfg.model.id
            || selected.variant.as_deref().unwrap_or("default") != variant
        {
            return Err(AdapterError::InvalidModelSelection {
                model: self.cfg.model.display(),
                detail: "upstream session selected a different model or variant".into(),
            });
        }
        let actual_variant = selected
            .variant
            .clone()
            .unwrap_or_else(|| "default".to_string());
        self.owned_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                info.id.clone(),
                SessionBinding {
                    directory: bound_canonical,
                    model: ModelRef {
                        provider_id: selected.provider_id.clone(),
                        id: selected.id.clone(),
                        variant: Some(actual_variant),
                    },
                },
            );
        Ok(info)
    }

    /// Re-attach a previously created native session after a Daemon restart.
    /// The upstream session must still report the exact canonical directory
    /// and model/variant binding before any later turn is allowed.
    pub(crate) async fn adopt_session(
        &self,
        session_id: &str,
        directory: &Path,
        model: &ModelSelection,
    ) -> Result<(), AdapterError> {
        let dir = self.validate_directory(directory)?;
        if dir.as_os_str() != directory.as_os_str() {
            return Err(AdapterError::SessionBindingChanged(session_id.to_string()));
        }
        let info = self
            .fetch_session_info(session_id)
            .await
            .map_err(|err| match err {
                AdapterError::Unknown(ref detail) if detail.contains("HTTP 404") => {
                    AdapterError::SessionNotOwned(session_id.to_string())
                }
                other => other,
            })?;
        let location = info
            .location_directory
            .as_deref()
            .ok_or_else(|| AdapterError::SessionBindingChanged(session_id.to_string()))?;
        let canonical = std::fs::canonicalize(location)
            .map_err(|_| AdapterError::SessionBindingChanged(session_id.to_string()))?;
        if canonical != dir {
            return Err(AdapterError::SessionBindingChanged(session_id.to_string()));
        }
        let selected = info
            .model
            .ok_or_else(|| AdapterError::SessionBindingChanged(session_id.to_string()))?;
        let actual_variant = selected
            .variant
            .clone()
            .unwrap_or_else(|| "default".to_owned());
        if selected.provider_id != model.provider_id
            || selected.id != model.id
            || actual_variant != model.native_variant()
        {
            return Err(AdapterError::SessionBindingChanged(session_id.to_string()));
        }
        self.owned_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                session_id.to_string(),
                SessionBinding {
                    directory: canonical,
                    model: ModelRef {
                        provider_id: selected.provider_id,
                        id: selected.id,
                        variant: Some(actual_variant),
                    },
                },
            );
        Ok(())
    }

    fn ensure_owned(&self, session_id: &str) -> Result<(), AdapterError> {
        let owned = self
            .owned_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if owned.contains_key(session_id) {
            Ok(())
        } else {
            Err(AdapterError::SessionNotOwned(session_id.to_string()))
        }
    }

    async fn fetch_session_info(&self, session_id: &str) -> Result<SessionInfo, AdapterError> {
        let value = self
            .get_json(&format!("/api/session/{}", url_encode_segment(session_id)))
            .await?;
        parse_session_info(&value.get("data").cloned().unwrap_or(Value::Null))
    }

    pub async fn get_session(&self, session_id: &str) -> Result<SessionInfo, AdapterError> {
        self.ensure_owned(session_id)?;
        self.fetch_session_info(session_id).await
    }

    /// Re-read the session from the bound instance before an action and reject if upstream changed
    /// its canonical working directory or explicit model/variant in place.
    async fn verify_session_binding(&self, session_id: &str) -> Result<(), AdapterError> {
        self.ensure_owned(session_id)?;
        let binding = self
            .owned_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
            .ok_or_else(|| AdapterError::SessionNotOwned(session_id.to_string()))?;
        let info = self
            .fetch_session_info(session_id)
            .await
            .map_err(|err| match err {
                AdapterError::Unknown(ref detail) if detail.contains("HTTP 404") => {
                    AdapterError::SessionNotOwned(session_id.to_string())
                }
                other => other,
            })?;
        let changed = || AdapterError::SessionBindingChanged(session_id.to_string());
        let location = info.location_directory.ok_or_else(changed)?;
        let canonical = std::fs::canonicalize(&location).map_err(|_| changed())?;
        if canonical != binding.directory {
            return Err(changed());
        }
        let model = info.model.ok_or_else(changed)?;
        if model.provider_id != binding.model.provider_id
            || model.id != binding.model.id
            || model_variant_key(&model) != model_variant_key(&binding.model)
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Open the volatile SSE stream and wait for `server.connected` within the ready deadline.
    async fn open_event_stream(&self) -> Result<EventStream, AdapterError> {
        match tokio::time::timeout(self.cfg.sse_ready_timeout, self.open_event_stream_inner()).await
        {
            Ok(result) => result,
            Err(_) => Err(AdapterError::Unknown("event stream ready timed out".into())),
        }
    }

    async fn open_event_stream_inner(&self) -> Result<EventStream, AdapterError> {
        let endpoint = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .endpoint
            .clone()
            .ok_or_else(|| AdapterError::Unknown("instance not started".into()))?;
        let url = format!("{}/api/event", endpoint.base_url);
        let response = self
            .client
            .get(&url)
            .header("Authorization", &endpoint.auth)
            .send()
            .await
            .map_err(|_| AdapterError::Unknown("event stream unreachable".into()))?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return Err(AdapterError::LoginUnavailable(
                "instance rejected credentials".into(),
            ));
        }
        if status != 200 {
            return Err(AdapterError::Unknown(format!("event stream HTTP {status}")));
        }
        let mut stream = EventStream {
            response,
            buffer: Vec::new(),
            eof: false,
            pending: None,
        };
        loop {
            match stream.next_wire().await? {
                Some(event) if event.event_type == "server.connected" => {
                    stream.pending = Some(event);
                    break;
                }
                Some(_) => {}
                None => {
                    return Err(AdapterError::Unknown(
                        "event stream closed before server.connected".into(),
                    ));
                }
            }
        }
        Ok(stream)
    }

    /// Prompt a session. Only queues the turn; callers must wait for a complete terminal event.
    /// Rejects queueing while the same session already has an active turn consuming its stream.
    pub async fn prompt(&self, session_id: &str, text: &str) -> Result<String, AdapterError> {
        self.verify_session_binding(session_id).await?;
        let _guard = self.acquire_session(session_id)?;
        self.send_prompt(session_id, text).await
    }

    async fn send_prompt(&self, session_id: &str, text: &str) -> Result<String, AdapterError> {
        let value = self
            .post_json_with_timeout(
                &format!("/api/session/{}/prompt", url_encode_segment(session_id)),
                json!({"text": text}),
                self.cfg.prompt_timeout,
            )
            .await?;
        let data = value
            .get("data")
            .ok_or_else(|| AdapterError::Protocol("prompt response missing data".into()))?;
        let inbox_id = data
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| AdapterError::Protocol("prompt response missing inbox id".into()))?
            .to_string();
        if let Some(sid) = data.get("sessionID").and_then(Value::as_str)
            && sid != session_id
        {
            return Err(AdapterError::Protocol(
                "prompt response session mismatch".into(),
            ));
        }
        Ok(inbox_id)
    }

    /// Open an SSE stream, prompt the session and return a correlated active turn.
    pub async fn open_turn(
        &self,
        session_id: &str,
        text: &str,
    ) -> Result<ActiveTurn, AdapterError> {
        self.verify_session_binding(session_id).await?;
        let guard = self.acquire_session(session_id)?;
        let stream = self.open_event_stream().await?;
        let inbox_id = self.send_prompt(session_id, text).await?;
        Ok(ActiveTurn {
            session_id: session_id.to_string(),
            turn_handle: NativeTurnHandle::new(inbox_id),
            stream,
            accumulator: TurnAccumulator::default(),
            _session_guard: guard,
        })
    }

    fn acquire_session(&self, session_id: &str) -> Result<ActiveSessionGuard, AdapterError> {
        let mut active = self
            .active_sessions
            .lock()
            .map_err(|_| AdapterError::Protocol("active session state poisoned".into()))?;
        if !active.insert(session_id.to_string()) {
            return Err(AdapterError::Protocol(
                "session already has an active turn".into(),
            ));
        }
        Ok(ActiveSessionGuard {
            active: Arc::clone(&self.active_sessions),
            session_id: session_id.to_string(),
        })
    }

    /// Run a turn until its own complete terminal event or timeout/disconnect. Never auto-answers
    /// permissions or forms; callers must respond while iterating an `ActiveTurn` if interactive.
    pub async fn run_turn(&self, session_id: &str, text: &str) -> Result<TurnResult, AdapterError> {
        let mut turn = self.open_turn(session_id, text).await?;
        let deadline = Instant::now() + self.cfg.turn_timeout;
        let outcome = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break Err("timed out waiting for execution terminal".to_string());
            }
            match tokio::time::timeout(remaining, turn.next_event()).await {
                Ok(Ok(Some(_))) => {
                    if turn.accumulator.terminal.is_some() {
                        break Ok(());
                    }
                }
                Ok(Ok(None)) => {
                    break Err("event stream closed before execution terminal".to_string());
                }
                Ok(Err(e)) => break Err(format!("event stream error: {e}")),
                Err(_) => break Err("timed out waiting for execution terminal".to_string()),
            }
        };
        Ok(turn.finish(outcome.err()))
    }

    pub async fn interrupt(&self, session_id: &str) -> Result<bool, AdapterError> {
        self.ensure_owned(session_id)?;
        let value = self
            .post_json(
                &format!("/api/session/{}/interrupt", url_encode_segment(session_id)),
                Value::Null,
            )
            .await?;
        value
            .get("interrupted")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                AdapterError::Protocol("interrupt response missing boolean interrupted".into())
            })
    }

    /// GET list returns `{data: [Request]}`.
    pub async fn list_permissions(
        &self,
        session_id: &str,
    ) -> Result<Vec<PermissionRequest>, AdapterError> {
        self.ensure_owned(session_id)?;
        let value = self
            .get_json(&format!(
                "/api/session/{}/permission",
                url_encode_segment(session_id)
            ))
            .await?;
        let data = value.get("data").and_then(Value::as_array).ok_or_else(|| {
            AdapterError::Protocol("permission list data must be an array".into())
        })?;
        data.iter().map(parse_permission_request).collect()
    }

    /// GET detail returns `{data: Request}` (different shape from the list endpoint).
    pub async fn get_permission(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<PermissionRequest, AdapterError> {
        self.ensure_owned(session_id)?;
        let value = self
            .get_interaction_json(&format!(
                "/api/session/{}/permission/{}",
                url_encode_segment(session_id),
                url_encode_segment(request_id)
            ))
            .await?;
        let data = value.get("data").filter(|v| v.is_object()).ok_or_else(|| {
            AdapterError::Protocol("permission detail data must be an object".into())
        })?;
        parse_permission_request(data)
    }

    /// Reply to a pending permission with an explicit caller decision. The adapter never chooses
    /// a decision on its own and never writes persistent allow rules except when asked for `always`.
    pub async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: PermissionDecision,
        message: Option<&str>,
    ) -> Result<(), AdapterError> {
        self.verify_session_binding(session_id).await?;
        let mut body = Map::new();
        body.insert("decision".into(), Value::String(decision.as_str().into()));
        if let Some(message) = message {
            body.insert("message".into(), Value::String(message.into()));
        }
        self.post_interaction_json(
            &format!(
                "/api/session/{}/permission/{}/reply",
                url_encode_segment(session_id),
                url_encode_segment(request_id)
            ),
            Value::Object(body),
        )
        .await
        .map(|_| ())
    }

    pub async fn list_forms(&self, session_id: &str) -> Result<Vec<FormInfo>, AdapterError> {
        self.ensure_owned(session_id)?;
        let value = self
            .get_json(&format!(
                "/api/session/{}/form",
                url_encode_segment(session_id)
            ))
            .await?;
        let data = value
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| AdapterError::Protocol("form list data must be an array".into()))?;
        data.iter().map(parse_form_info).collect()
    }

    pub async fn get_form(
        &self,
        session_id: &str,
        form_id: &str,
    ) -> Result<FormDetail, AdapterError> {
        self.ensure_owned(session_id)?;
        let value = self
            .get_interaction_json(&format!(
                "/api/session/{}/form/{}",
                url_encode_segment(session_id),
                url_encode_segment(form_id)
            ))
            .await?;
        let data = value
            .get("data")
            .filter(|v| v.is_object())
            .ok_or_else(|| AdapterError::Protocol("form detail data must be an object".into()))?;
        parse_form_detail(data)
    }

    /// Answer a pending form with values (`FormOption::value`), matching the displayed label.
    pub async fn reply_form(
        &self,
        session_id: &str,
        form_id: &str,
        answer: Map<String, Value>,
    ) -> Result<(), AdapterError> {
        self.verify_session_binding(session_id).await?;
        let detail = self.get_form(session_id, form_id).await?;
        if !matches!(detail.state, FormState::Pending) {
            return Err(AdapterError::InteractionNotPending);
        }
        validate_form_answer(&detail.info, &answer)?;
        self.post_interaction_json(
            &format!(
                "/api/session/{}/form/{}/reply",
                url_encode_segment(session_id),
                url_encode_segment(form_id)
            ),
            json!({"answer": Value::Object(answer)}),
        )
        .await
        .map(|_| ())
    }

    pub async fn cancel_form(
        &self,
        session_id: &str,
        form_id: &str,
        message: Option<&str>,
    ) -> Result<(), AdapterError> {
        self.verify_session_binding(session_id).await?;
        let path = Self::cancel_form_path(session_id, form_id, message);
        let (status, text) = self.send_raw(reqwest::Method::DELETE, &path, None).await?;
        if matches!(status, 404 | 409 | 410) {
            return Err(AdapterError::InteractionNotPending);
        }
        if !(200..300).contains(&status) {
            return Err(classify_http_failure(status, "DELETE", &text));
        }
        Ok(())
    }

    fn cancel_form_path(session_id: &str, form_id: &str, message: Option<&str>) -> String {
        let mut path = format!(
            "/api/session/{}/form/{}",
            url_encode_segment(session_id),
            url_encode_segment(form_id)
        );
        if let Some(message) = message {
            path.push_str("?message=");
            path.push_str(&url_encode(message));
        }
        path
    }

    pub async fn history(&self, session_id: &str) -> Result<SessionHistory, AdapterError> {
        self.ensure_owned(session_id)?;
        // Deliberately a single bounded page; cursor pagination is not implemented yet. If the
        // current round falls outside this page, recovery fails closed as Incomplete below.
        let value = self
            .get_json(&format!(
                "/api/session/{}/message?order=asc&limit=200",
                url_encode_segment(session_id)
            ))
            .await?;
        let data = value.get("data").and_then(Value::as_array).ok_or_else(|| {
            AdapterError::Protocol("message history data must be an array".into())
        })?;
        let mut messages = Vec::new();
        for item in data {
            messages.push(parse_history_message(item)?);
        }
        Ok(SessionHistory { messages })
    }

    /// Rebuild this turn's state from history after a disconnect. Success requires the turn's own
    /// user message and subsequent idle marker; a stale prior outcome or dangling tools are never
    /// reported as success.
    pub async fn recover_turn(
        &self,
        session_id: &str,
        inbox_id: &str,
    ) -> Result<TurnResult, AdapterError> {
        let history = self.history(session_id).await?;
        Ok(recover_turn_from_history(session_id, inbox_id, &history))
    }
}

#[cfg(unix)]
impl std::fmt::Debug for OpenCodeAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (version, running) = self
            .runtime
            .lock()
            .map(|r| (r.version.clone(), r.endpoint.is_some()))
            .unwrap_or_default();
        f.debug_struct("OpenCodeAdapter")
            .field("instance_id", &self.cfg.instance_id)
            .field("version", &version)
            .field("running", &running)
            .field(
                "owned_sessions",
                &self
                    .owned_sessions
                    .lock()
                    .map(|sessions| sessions.len())
                    .unwrap_or(0),
            )
            .finish()
    }
}

#[cfg(unix)]
impl Drop for OpenCodeAdapter {
    fn drop(&mut self) {
        if let Some(mut managed) = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = stop_managed_child(
                &mut managed.child,
                managed.process_group,
                Duration::from_secs(5),
            );
        }
    }
}

impl AdapterTurn for ActiveTurn {
    fn native_session_id(&self) -> &str {
        self.session_id()
    }

    fn turn_handle(&self) -> &NativeTurnHandle {
        &self.turn_handle
    }

    fn next_event(&mut self) -> AdapterFuture<'_, Result<Option<AdapterEvent>, AdapterError>> {
        Box::pin(ActiveTurn::next_event(self))
    }

    fn terminal(&self) -> Option<&TurnStatus> {
        ActiveTurn::terminal(self)
    }

    fn finish(self: Box<Self>, incomplete_reason: Option<String>) -> TurnResult {
        (*self).finish(incomplete_reason)
    }
}

#[cfg(unix)]
impl OpenCodeAdapter {
    fn validate_session_model(
        &self,
        model: &ModelSelection,
        delegated: bool,
    ) -> Result<(), AdapterError> {
        if model != &self.cfg.model {
            return Err(AdapterError::InvalidModelSelection {
                model: model.display(),
                detail: "session selection differs from adapter configuration".into(),
            });
        }
        if !delegated && model.variant.is_empty() {
            return Err(AdapterError::InvalidModelSelection {
                model: model.display(),
                detail: "an explicit variant is required outside delegation".into(),
            });
        }
        Ok(())
    }

    async fn create_session_for(
        &self,
        request: SessionCreateRequest,
        delegated: bool,
    ) -> Result<SessionCreateOutcome, AdapterError> {
        self.validate_session_model(&request.model, delegated)?;
        // MCP injection is location-scoped: it is reconciled against the
        // canonical session directory before any session is created there.
        if let Some(injection) = request.mcp_injection.as_ref() {
            self.ensure_mcp_injection(&request.directory, injection)
                .await?;
        }
        let dir = self.validate_directory(&request.directory)?;
        self.discover_model_for(&dir, delegated).await?;
        let info = self.create_verified_session(&dir).await?;
        let capabilities = self.session_capabilities(&dir, delegated).await?;
        Ok(SessionCreateOutcome { info, capabilities })
    }

    async fn adopt_session_for(
        &self,
        request: SessionAdoptRequest,
        delegated: bool,
    ) -> Result<Option<AdapterCapabilities>, AdapterError> {
        self.validate_session_model(&request.model, delegated)?;
        if let Some(injection) = request.mcp_injection.as_ref() {
            self.ensure_mcp_injection(&request.directory, injection)
                .await?;
        }
        if delegated {
            self.discover_model_for(&request.directory, true).await?;
        }
        OpenCodeAdapter::adopt_session(
            self,
            &request.native_session_id,
            &request.directory,
            &request.model,
        )
        .await?;
        self.session_capabilities(&request.directory, delegated)
            .await
    }

    async fn session_capabilities(
        &self,
        directory: &Path,
        exact: bool,
    ) -> Result<Option<AdapterCapabilities>, AdapterError> {
        let probe = self.probe_directory_shared(directory, exact).await;
        if !exact {
            // Ordinary chat may still use its confirmed generation cache.
            return Ok(probe.ok().and_then(|probe| probe.capabilities));
        }
        let probe = probe?;
        if !probe
            .models
            .iter()
            .any(|m| m.provider_id == self.cfg.model.provider_id && m.id == self.cfg.model.id)
            || !probe
                .capabilities
                .as_ref()
                .is_some_and(|caps| caps.supports_delegation)
        {
            return Err(AdapterError::InvalidModelSelection {
                model: self.cfg.model.display(),
                detail: "delegation target could not be confirmed".into(),
            });
        }
        Ok(probe.capabilities)
    }
}

#[cfg(unix)]
impl AgentAdapter for OpenCodeAdapter {
    fn process_exited(&self) -> bool {
        self.process_exited_shared()
    }

    fn probe_directory<'a>(
        &'a self,
        directory: &'a Path,
    ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>> {
        Box::pin(self.probe_directory_shared(directory, false))
    }

    fn create_session<'a>(
        &'a self,
        request: SessionCreateRequest,
    ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
        Box::pin(self.create_session_for(request, false))
    }

    fn create_delegation_session<'a>(
        &'a self,
        request: DelegationSessionRequest<SessionCreateRequest>,
    ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
        Box::pin(self.create_session_for(request.0, true))
    }

    fn adopt_session<'a>(
        &'a self,
        request: SessionAdoptRequest,
    ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
        Box::pin(self.adopt_session_for(request, false))
    }

    fn adopt_delegation_session<'a>(
        &'a self,
        request: DelegationSessionRequest<SessionAdoptRequest>,
    ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
        Box::pin(self.adopt_session_for(request.0, true))
    }

    fn open_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        request: TurnRequest,
    ) -> AdapterFuture<'a, Result<Box<dyn AdapterTurn>, AdapterError>> {
        Box::pin(async move {
            if request.model != self.cfg.model {
                return Err(AdapterError::InvalidModelSelection {
                    model: request.model.display(),
                    detail: "OpenCode does not support changing model per turn".into(),
                });
            }
            if let Some(effort) = request.effort.as_deref()
                && (self.cfg.model.native_variant() == "default"
                    || effort != self.cfg.model.variant)
            {
                return Err(AdapterError::Unsupported(
                    "OpenCode does not support this per-turn effort".into(),
                ));
            }
            if !request.config_options.is_empty() {
                return Err(AdapterError::Unsupported(
                    "OpenCode does not support per-turn config_options".into(),
                ));
            }
            let turn = OpenCodeAdapter::open_turn(self, native_session_id, &request.text).await?;
            Ok(Box::new(turn) as Box<dyn AdapterTurn>)
        })
    }

    fn interrupt<'a>(
        &'a self,
        native_session_id: &'a str,
        _turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<bool, AdapterError>> {
        Box::pin(OpenCodeAdapter::interrupt(self, native_session_id))
    }

    fn apply_delegated_interaction<'a>(
        &'a self,
        action: DelegatedInteraction<'a>,
        still_active: AdapterFuture<'a, bool>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(self.commit_delegated_interaction(action, still_active))
    }

    fn get_permission<'a>(
        &'a self,
        native_session_id: &'a str,
        request_id: &'a str,
    ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
        Box::pin(OpenCodeAdapter::get_permission(
            self,
            native_session_id,
            request_id,
        ))
    }

    fn reply_permission<'a>(
        &'a self,
        native_session_id: &'a str,
        request_id: &'a str,
        decision: PermissionDecision,
        message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(OpenCodeAdapter::reply_permission(
            self,
            native_session_id,
            request_id,
            decision,
            message,
        ))
    }

    fn get_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
    ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
        Box::pin(OpenCodeAdapter::get_form(self, native_session_id, form_id))
    }

    fn reply_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
        answer: Map<String, Value>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(OpenCodeAdapter::reply_form(
            self,
            native_session_id,
            form_id,
            answer,
        ))
    }

    fn cancel_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
        message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(OpenCodeAdapter::cancel_form(
            self,
            native_session_id,
            form_id,
            message,
        ))
    }

    fn recover_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
        Box::pin(OpenCodeAdapter::recover_turn(
            self,
            native_session_id,
            turn_handle.as_str(),
        ))
    }

    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        Box::pin(self.stop_shared())
    }
}

/// Built-in factory owning OpenCode v2 process strategy, isolated XDG root
/// derivation, and `opencode serve` launch.
#[cfg(unix)]
pub struct OpenCodeAdapterFactory;

#[cfg(unix)]
impl OpenCodeAdapterFactory {
    fn build_config(request: &AdapterLaunchRequest<'_>) -> InstanceConfig {
        let def = request.def;
        let mut cfg = match request.purpose {
            AdapterPurpose::Probe => {
                // Target selection probes live models and capabilities without dispatching work.
                let placeholder =
                    ModelSelection::new("selection-only", "selection-only", "default");
                let root = def.root.join(&def.id);
                InstanceConfig::new(
                    &def.id,
                    def.binary.clone(),
                    root,
                    def.allowed_directories.clone(),
                    placeholder,
                )
            }
            AdapterPurpose::Chat => {
                let model = request
                    .model
                    .cloned()
                    .unwrap_or_else(|| ModelSelection::new("default", "default", "default"));
                let root =
                    def.root
                        .join(format!("chat-{}-{}", def.id, stable_tag(&model.display())));
                InstanceConfig::new(
                    &def.id,
                    def.binary.clone(),
                    root,
                    def.allowed_directories.clone(),
                    model,
                )
            }
        };
        // Controlled-launch inputs validated by `load_instances`; copied
        // verbatim so the launcher applies exactly what was declared.
        cfg.source_root = def.root.clone();
        cfg.launch_args = def.args.clone();
        cfg.env_allowlist = def.env_allowlist.clone();
        cfg.config_sources = def.config_sources.clone();
        cfg
    }
}

#[cfg(unix)]
impl AdapterFactory for OpenCodeAdapterFactory {
    fn supports_bot_prompt(&self, def: &crate::targets::InstanceDef) -> bool {
        def.tool == self.tool_id()
    }

    fn tool_id(&self) -> &str {
        TOOL_OPENCODE
    }

    fn tool_label(&self) -> &str {
        TOOL_LABEL_OPENCODE
    }

    fn process_policy(&self) -> ProcessLifecyclePolicy {
        ProcessLifecyclePolicy::LongLivedShared
    }

    fn adapter_cache_key(
        &self,
        def: &crate::targets::InstanceDef,
        purpose: AdapterPurpose,
        model: Option<&ModelSelection>,
        _session_id: Option<&str>,
    ) -> String {
        match purpose {
            AdapterPurpose::Probe => format!("probe:{}", def.id),
            AdapterPurpose::Chat => match model {
                Some(model) => format!("{}\0{}", def.id, model.display()),
                None => def.id.clone(),
            },
        }
    }

    fn launch<'a>(
        &'a self,
        request: AdapterLaunchRequest<'a>,
    ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>> {
        let cfg = Self::build_config(&request);
        Box::pin(async move {
            let launched = OpenCodeAdapter::new(cfg).launch().await?;
            Ok(Arc::new(launched) as Arc<dyn AgentAdapter>)
        })
    }
}

/// FNV-1a is a fixed, cross-version stable tag for deriving an isolated
/// OpenCode instance root from the model selection; Rust's DefaultHasher is not stable.
#[cfg(unix)]
fn stable_tag(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Releases the per-session active-turn reservation on drop.
struct ActiveSessionGuard {
    active: Arc<Mutex<HashSet<String>>>,
    session_id: String,
}

impl Drop for ActiveSessionGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.session_id);
        }
    }
}

/// Correlated live turn: filtered SSE stream plus accumulator for one prompt round.
pub struct ActiveTurn {
    // Bound for the lifetime of the turn so filtering, reservation cleanup and result
    // attribution all use the original session and inbox ids.
    session_id: String,
    turn_handle: NativeTurnHandle,
    stream: EventStream,
    accumulator: TurnAccumulator,
    _session_guard: ActiveSessionGuard,
}

impl ActiveTurn {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn inbox_id(&self) -> &str {
        self.turn_handle.as_str()
    }

    /// Read the next event belonging to this session and turn, applying it to the accumulator.
    /// Other sessions' events are skipped; stale same-session events before this round's inbox
    /// delivery are neither returned nor accumulated.
    pub async fn next_event(&mut self) -> Result<Option<AdapterEvent>, AdapterError> {
        loop {
            let wire = match self.stream.next_wire().await {
                Ok(Some(wire)) => wire,
                Ok(None) => return Ok(None),
                Err(e) => {
                    self.accumulator.mark_incomplete("event stream error");
                    return Err(e);
                }
            };
            let event = match normalize_event(&wire) {
                Ok(event) => event,
                Err(e) => {
                    self.accumulator.mark_incomplete("event parse error");
                    return Err(e);
                }
            };
            let had_terminal = self.accumulator.terminal.is_some();
            self.accumulator
                .apply(&self.session_id, self.turn_handle.as_str(), &event);
            if !event_matches_session(&event, &self.session_id) {
                continue;
            }
            if is_round_scoped(&event) && (had_terminal || !self.accumulator.has_delivered()) {
                continue;
            }
            #[cfg(windows)]
            if matches!(
                event,
                AdapterEvent::PermissionAsked(_)
                    | AdapterEvent::FormCreated(_)
                    | AdapterEvent::ToolInputStarted { .. }
                    | AdapterEvent::ToolCalled { .. }
                    | AdapterEvent::ToolSuccess { .. }
                    | AdapterEvent::ToolFailed { .. }
            ) {
                self.accumulator
                    .mark_incomplete("unsupported tool or interaction");
                return Err(AdapterError::Unsupported("text only".into()));
            }
            return Ok(Some(event));
        }
    }

    pub fn terminal(&self) -> Option<&TurnStatus> {
        self.accumulator.terminal.as_ref().map(|t| &t.status)
    }

    pub fn finish(self, incomplete_reason: Option<String>) -> TurnResult {
        turn_result_from(
            self.session_id,
            self.turn_handle.into_inner(),
            self.accumulator,
            incomplete_reason,
        )
    }
}

fn event_matches_session(event: &AdapterEvent, session_id: &str) -> bool {
    match event {
        AdapterEvent::Connected { .. } => true,
        AdapterEvent::InboxEnqueued { session_id: s, .. }
        | AdapterEvent::InboxDelivered { session_id: s, .. }
        | AdapterEvent::ExecutionStarted { session_id: s }
        | AdapterEvent::ExecutionSucceeded { session_id: s }
        | AdapterEvent::ExecutionFailed { session_id: s, .. }
        | AdapterEvent::ExecutionInterrupted { session_id: s, .. }
        | AdapterEvent::TextDelta { session_id: s, .. }
        | AdapterEvent::TextEnded { session_id: s, .. }
        | AdapterEvent::ToolInputStarted { session_id: s, .. }
        | AdapterEvent::ToolCalled { session_id: s, .. }
        | AdapterEvent::ToolSuccess { session_id: s, .. }
        | AdapterEvent::ToolFailed { session_id: s, .. }
        | AdapterEvent::PermissionReplied { session_id: s, .. }
        | AdapterEvent::FormReplied { session_id: s, .. }
        | AdapterEvent::FormCancelled { session_id: s, .. } => s == session_id,
        AdapterEvent::PermissionAsked(request) => request.session_id == session_id,
        AdapterEvent::FormCreated(form) => form.session_id == session_id,
        AdapterEvent::Unknown {
            session_id: Some(s),
            ..
        }
        | AdapterEvent::Ignored {
            session_id: Some(s),
            ..
        } => s == session_id,
        AdapterEvent::Unknown {
            session_id: None, ..
        }
        | AdapterEvent::Ignored {
            session_id: None, ..
        } => true,
    }
}

fn is_round_scoped(event: &AdapterEvent) -> bool {
    matches!(
        event,
        AdapterEvent::ExecutionSucceeded { .. }
            | AdapterEvent::ExecutionFailed { .. }
            | AdapterEvent::ExecutionInterrupted { .. }
            | AdapterEvent::TextDelta { .. }
            | AdapterEvent::TextEnded { .. }
            | AdapterEvent::ToolInputStarted { .. }
            | AdapterEvent::ToolCalled { .. }
            | AdapterEvent::ToolSuccess { .. }
            | AdapterEvent::ToolFailed { .. }
            | AdapterEvent::PermissionAsked(_)
            | AdapterEvent::PermissionReplied { .. }
            | AdapterEvent::FormCreated(_)
            | AdapterEvent::FormReplied { .. }
            | AdapterEvent::FormCancelled { .. }
    )
}

/// Maximum buffered SSE frame or field size before failing closed as a protocol error.
const MAX_SSE_FRAME_BYTES: usize = 1024 * 1024;

/// Private SSE frame reader for the OpenCode event feed. `pending` preserves the initial
/// connected event observed while opening the stream. Frames are split on bytes and only then
/// strictly decoded as UTF-8, so a multi-byte character split across HTTP chunks is preserved.
struct EventStream {
    #[cfg(unix)]
    response: reqwest::Response,
    #[cfg(windows)]
    response: windows::StreamBody,
    buffer: Vec<u8>,
    eof: bool,
    pending: Option<WireEvent>,
}

impl EventStream {
    async fn next_wire(&mut self) -> Result<Option<WireEvent>, AdapterError> {
        if let Some(event) = self.pending.take() {
            return Ok(Some(event));
        }
        loop {
            if let Some(frame) = take_sse_frame(&mut self.buffer)? {
                if let Some(event) = parse_sse_frame(&frame)? {
                    return Ok(Some(event));
                }
                continue;
            }
            if self.buffer.len() > MAX_SSE_FRAME_BYTES {
                return Err(AdapterError::Protocol(
                    "SSE field exceeds maximum size".into(),
                ));
            }
            if self.eof {
                return Ok(None);
            }
            match self.response.chunk().await {
                Ok(Some(bytes)) => {
                    self.buffer.extend_from_slice(&bytes);
                }
                Ok(None) => {
                    self.eof = true;
                    if !self.buffer.is_empty() {
                        terminate_trailing_frame(&mut self.buffer);
                    }
                }
                Err(_) => {
                    return Err(AdapterError::Unknown("event stream disconnected".into()));
                }
            }
        }
    }
}

fn terminate_trailing_frame(buffer: &mut Vec<u8>) {
    if buffer.ends_with(b"\r\n\r\n") || buffer.ends_with(b"\n\n") {
        return;
    }
    if buffer.ends_with(b"\r\n") {
        buffer.extend_from_slice(b"\r\n");
    } else if buffer.ends_with(b"\n") {
        buffer.push(b'\n');
    } else {
        buffer.extend_from_slice(b"\n\n");
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn take_sse_frame(buffer: &mut Vec<u8>) -> Result<Option<Vec<u8>>, AdapterError> {
    let lf = find_bytes(buffer, b"\n\n");
    let crlf = find_bytes(buffer, b"\r\n\r\n");
    let (idx, sep_len) = match (lf, crlf) {
        (Some(a), Some(b)) => {
            if a <= b {
                (a, 2)
            } else {
                (b, 4)
            }
        }
        (Some(a), None) => (a, 2),
        (None, Some(b)) => (b, 4),
        (None, None) => return Ok(None),
    };
    if idx > MAX_SSE_FRAME_BYTES {
        return Err(AdapterError::Protocol(
            "SSE field exceeds maximum size".into(),
        ));
    }
    let frame = buffer[..idx].to_vec();
    buffer.drain(..idx + sep_len);
    Ok(Some(frame))
}

fn parse_sse_frame(frame: &[u8]) -> Result<Option<WireEvent>, AdapterError> {
    let text = std::str::from_utf8(frame)
        .map_err(|_| AdapterError::Protocol("SSE frame was not valid UTF-8".into()))?;
    let mut data_lines = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data_lines.is_empty() {
        return Ok(None);
    }
    let payload = data_lines.join("\n");
    let value: Value = serde_json::from_str(&payload)
        .map_err(|_| AdapterError::Protocol("SSE data was not valid JSON".into()))?;
    parse_wire_envelope(&value).map(Some)
}

/// Parse the v2 SSE envelope `{type, data, id, ...}`. Rejects projected research fixtures that
/// lack the envelope instead of treating them as native wire data.
pub fn parse_wire_envelope(value: &Value) -> Result<WireEvent, AdapterError> {
    let object = value
        .as_object()
        .ok_or_else(|| AdapterError::Protocol("event envelope must be an object".into()))?;
    let event_type = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| AdapterError::Protocol("event envelope missing string type".into()))?
        .to_string();
    let data = object
        .get("data")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(|| AdapterError::Protocol("event envelope missing object data".into()))?;
    Ok(WireEvent {
        id: object.get("id").cloned(),
        event_type,
        data,
        location: object.get("location").cloned(),
    })
}

pub fn normalize_event(wire: &WireEvent) -> Result<AdapterEvent, AdapterError> {
    let d = &wire.data;
    let sid = || {
        d.get("sessionID")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let need_sid = || {
        sid()
            .ok_or_else(|| AdapterError::Protocol(format!("{} missing sessionID", wire.event_type)))
    };
    let need_str = |key: &str| -> Result<String, AdapterError> {
        d.get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| AdapterError::Protocol(format!("{} missing {key}", wire.event_type)))
    };
    match wire.event_type.as_str() {
        "server.connected" => Ok(AdapterEvent::Connected {
            stream: d.get("stream").and_then(Value::as_str).map(str::to_string),
        }),
        "session.inbox.enqueued" => Ok(AdapterEvent::InboxEnqueued {
            session_id: need_sid()?,
            inbox_id: need_str("inboxID")?,
        }),
        "session.inbox.delivered" => Ok(AdapterEvent::InboxDelivered {
            session_id: need_sid()?,
            inbox_id: need_str("inboxID")?,
        }),
        "session.execution.succeeded" => Ok(AdapterEvent::ExecutionSucceeded {
            session_id: need_sid()?,
        }),
        "session.execution.failed" => Ok(AdapterEvent::ExecutionFailed {
            session_id: need_sid()?,
            error: sanitize_error(d.get("error").unwrap_or(&Value::Null)),
        }),
        "session.execution.interrupted" => {
            let reason = need_str("reason")?;
            Ok(AdapterEvent::ExecutionInterrupted {
                session_id: need_sid()?,
                reason: sanitize_interrupt_reason(&reason),
            })
        }
        "session.execution.started" => Ok(AdapterEvent::ExecutionStarted {
            session_id: need_sid()?,
        }),
        "session.text.delta" => Ok(AdapterEvent::TextDelta {
            session_id: need_sid()?,
            assistant_message_id: need_str("assistantMessageID")?,
            ordinal: d.get("ordinal").and_then(Value::as_u64).ok_or_else(|| {
                AdapterError::Protocol("session.text.delta missing ordinal".into())
            })?,
            delta: need_str("delta")?,
        }),
        "session.text.ended" => Ok(AdapterEvent::TextEnded {
            session_id: need_sid()?,
            assistant_message_id: need_str("assistantMessageID")?,
            ordinal: d.get("ordinal").and_then(Value::as_u64).ok_or_else(|| {
                AdapterError::Protocol("session.text.ended missing ordinal".into())
            })?,
            text: need_str("text")?,
        }),
        "session.tool.input.started" => Ok(AdapterEvent::ToolInputStarted {
            session_id: need_sid()?,
            assistant_message_id: need_str("assistantMessageID")?,
            tool_call_id: need_str("id")?,
            name: need_str("name")?,
        }),
        "session.tool.called" => Ok(AdapterEvent::ToolCalled {
            session_id: need_sid()?,
            assistant_message_id: need_str("assistantMessageID")?,
            tool_call_id: need_str("id")?,
            input: d.get("input").cloned().unwrap_or(Value::Null),
            executed: d.get("executed").and_then(Value::as_bool),
        }),
        "session.tool.success" => Ok(AdapterEvent::ToolSuccess {
            session_id: need_sid()?,
            assistant_message_id: need_str("assistantMessageID")?,
            tool_call_id: need_str("id")?,
            content: d.get("content").cloned().unwrap_or(Value::Null),
        }),
        "session.tool.failed" => Ok(AdapterEvent::ToolFailed {
            session_id: need_sid()?,
            assistant_message_id: need_str("assistantMessageID")?,
            tool_call_id: need_str("id")?,
            error: sanitize_error(d.get("error").unwrap_or(&Value::Null)),
        }),
        "permission.asked" => Ok(AdapterEvent::PermissionAsked(parse_permission_request(d)?)),
        "permission.replied" => Ok(AdapterEvent::PermissionReplied {
            session_id: need_sid()?,
            request_id: need_str("requestID")?,
            reply: need_str("reply")?,
        }),
        "form.created" => {
            let form = d
                .get("form")
                .ok_or_else(|| AdapterError::Protocol("form.created missing data.form".into()))?;
            Ok(AdapterEvent::FormCreated(parse_form_info(form)?))
        }
        "form.replied" => {
            let answer = d
                .get("answer")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| AdapterError::Protocol("form.replied missing answer".into()))?;
            Ok(AdapterEvent::FormReplied {
                session_id: need_sid()?,
                form_id: need_str("id")?,
                answer,
            })
        }
        "form.cancelled" => Ok(AdapterEvent::FormCancelled {
            session_id: need_sid()?,
            form_id: need_str("id")?,
        }),
        // Known non-mapped session/step/reasoning/lifecycle events.
        t if t.starts_with("session.") || t.contains('.') => {
            let _ = (need_sid, need_str);
            if [
                "session.step.started",
                "session.step.first-token",
                "session.step.streamed",
                "session.step.ended",
                "session.step.failed",
                "session.text.started",
                "session.reasoning.started",
                "session.reasoning.delta",
                "session.reasoning.ended",
                "session.tool.input.delta",
                "session.tool.input.ended",
                "session.tool.progress",
                "session.usage.updated",
                "session.renamed",
                "session.created",
                "session.model.selected",
                "session.agent.selected",
                "session.instructions.updated",
                "session.synthetic",
                "session.status",
                "session.idle",
                "session.deleted",
                "session.viewed",
                "session.permissions",
                "session.metadata.updated",
                "project.updated",
                "model.updated",
                "provider.updated",
                "integration.updated",
                "agent.updated",
                "command.updated",
                "skill.updated",
                "artifact.updated",
                "websearch.updated",
                "reference.updated",
                "plugin.updated",
                "vcs.branch.updated",
                "shell.created",
                "shell.exited",
                "server.heartbeat",
            ]
            .contains(&t)
            {
                Ok(AdapterEvent::Ignored {
                    event_type: wire.event_type.clone(),
                    session_id: sid(),
                })
            } else {
                Ok(AdapterEvent::Unknown {
                    event_type: wire.event_type.clone(),
                    session_id: sid(),
                })
            }
        }
        _ => Ok(AdapterEvent::Unknown {
            event_type: wire.event_type.clone(),
            session_id: sid(),
        }),
    }
}

pub fn parse_permission_request(value: &Value) -> Result<PermissionRequest, AdapterError> {
    let obj = value
        .as_object()
        .ok_or_else(|| AdapterError::Protocol("permission request must be an object".into()))?;
    let string_field = |key: &str| -> Result<String, AdapterError> {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| AdapterError::Protocol(format!("permission request missing {key}")))
    };
    let resources = obj
        .get("resources")
        .and_then(Value::as_array)
        .ok_or_else(|| AdapterError::Protocol("permission request missing resources".into()))?
        .iter()
        .map(|r| {
            r.as_str().map(str::to_string).ok_or_else(|| {
                AdapterError::Protocol("permission resource must be a string".into())
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let save = obj
        .get("save")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let source = match obj.get("source") {
        Some(Value::Null) | None => None,
        Some(value) => {
            let src = value.as_object().ok_or_else(|| {
                AdapterError::Protocol("permission source must be an object".into())
            })?;
            if src.get("type").and_then(Value::as_str) != Some("tool") {
                return Err(AdapterError::Protocol(
                    "unsupported permission source type".into(),
                ));
            }
            Some(PermissionSource {
                message_id: src
                    .get("messageID")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AdapterError::Protocol("permission source missing messageID".into())
                    })?
                    .to_string(),
                tool_call_id: src
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AdapterError::Protocol("permission source missing id".into()))?
                    .to_string(),
            })
        }
    };
    Ok(PermissionRequest {
        id: string_field("id")?,
        session_id: string_field("sessionID")?,
        action: string_field("action")?,
        resources,
        save,
        metadata: obj.get("metadata").cloned(),
        source,
        message: obj
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn parse_form_fields(fields: &Value) -> Result<Vec<FormField>, AdapterError> {
    let fields = fields
        .as_array()
        .ok_or_else(|| AdapterError::Protocol("form fields must be an array".into()))?;
    let mut out = Vec::new();
    for field in fields {
        let obj = field
            .as_object()
            .ok_or_else(|| AdapterError::Protocol("form field must be an object".into()))?;
        let key = obj
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| AdapterError::Protocol("form field missing key".into()))?
            .to_string();
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| AdapterError::Protocol("form field missing type".into()))?
            .to_string();
        let mut options = Vec::new();
        if let Some(raw_options) = obj.get("options") {
            let list = raw_options.as_array().ok_or_else(|| {
                AdapterError::Protocol("form field options must be an array".into())
            })?;
            for opt in list {
                // Wire shape is an array of objects with real label and value, never bare strings.
                let opt = opt.as_object().ok_or_else(|| {
                    AdapterError::Protocol("form option must be an object".into())
                })?;
                options.push(FormOption {
                    value: opt
                        .get("value")
                        .and_then(Value::as_str)
                        .ok_or_else(|| AdapterError::Protocol("form option missing value".into()))?
                        .to_string(),
                    label: opt
                        .get("label")
                        .and_then(Value::as_str)
                        .ok_or_else(|| AdapterError::Protocol("form option missing label".into()))?
                        .to_string(),
                    description: opt
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                });
            }
        }
        out.push(FormField {
            key,
            kind,
            title: obj.get("title").and_then(Value::as_str).map(str::to_string),
            description: obj
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string),
            required: obj
                .get("required")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            custom: obj.get("custom").and_then(Value::as_bool).unwrap_or(false),
            options,
        });
    }
    Ok(out)
}

pub fn parse_form_info(value: &Value) -> Result<FormInfo, AdapterError> {
    let obj = value
        .as_object()
        .ok_or_else(|| AdapterError::Protocol("form must be an object".into()))?;
    let string_field = |key: &str| -> Result<String, AdapterError> {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| AdapterError::Protocol(format!("form missing {key}")))
    };
    Ok(FormInfo {
        id: string_field("id")?,
        session_id: string_field("sessionID")?,
        title: string_field("title")?,
        metadata: obj.get("metadata").cloned(),
        fields: parse_form_fields(
            obj.get("fields")
                .ok_or_else(|| AdapterError::Protocol("form missing fields".into()))?,
        )?,
    })
}

pub fn parse_form_detail(value: &Value) -> Result<FormDetail, AdapterError> {
    let info = parse_form_info(value)?;
    let state = value
        .get("state")
        .and_then(Value::as_object)
        .ok_or_else(|| AdapterError::Protocol("form detail missing state".into()))?;
    let state = match state.get("status").and_then(Value::as_str) {
        Some("pending") => FormState::Pending,
        Some("answered") => FormState::Answered(
            state
                .get("answer")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| AdapterError::Protocol("answered form missing answer".into()))?,
        ),
        Some("cancelled") => FormState::Cancelled(
            state
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string),
        ),
        _ => {
            return Err(AdapterError::Protocol(
                "form state has unknown status".into(),
            ));
        }
    };
    Ok(FormDetail { info, state })
}

#[cfg(unix)]
fn validate_form_answer(form: &FormInfo, answer: &Map<String, Value>) -> Result<(), AdapterError> {
    for (key, value) in answer {
        let field = form
            .fields
            .iter()
            .find(|f| &f.key == key)
            .ok_or_else(|| AdapterError::Protocol(format!("unknown form field {key}")))?;
        if matches!(field.kind.as_str(), "external") {
            return Err(AdapterError::Protocol(format!(
                "field {key} is not answerable"
            )));
        }
        if field.options.is_empty() || field.custom {
            continue;
        }
        let offered = |v: &str| field.options.iter().any(|o| o.value == v);
        let valid = match (&field.kind[..], value) {
            ("multiselect", Value::Array(items)) => items
                .iter()
                .all(|item| item.as_str().map(offered).unwrap_or(false)),
            ("multiselect", _) => false,
            (_, Value::String(s)) => offered(s),
            _ => false,
        };
        if !valid {
            return Err(AdapterError::Protocol(format!(
                "answer for {key} must use an offered option value"
            )));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_supported_v2_version(version: &str) -> bool {
    version.split('.').next() == Some("2")
        && !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_graphic())
}

#[cfg(unix)]
fn parse_server_info_capabilities(info: &Value, version: &str) -> Option<ServerInfoCapabilities> {
    if !is_supported_v2_version(version) {
        return None;
    }
    match info.get("capabilities") {
        None | Some(Value::Null) => Some(ServerInfoCapabilities {
            supports_permission: true,
            supports_question: true,
            supports_interrupt: true,
        }),
        Some(Value::Object(caps)) => {
            let supports_interrupt = match caps.get("interrupt") {
                None => true,
                Some(Value::Bool(flag)) => *flag,
                Some(_) => return None,
            };
            let (supports_permission, supports_question) =
                if let Some(list) = caps.get("interactions") {
                    let items = list.as_array()?;
                    let mut permission = false;
                    let mut question = false;
                    for item in items {
                        let kind = item.as_str()?;
                        match kind {
                            "permission" => permission = true,
                            "question" => question = true,
                            _ => {}
                        }
                    }
                    (permission, question)
                } else {
                    let permission = match caps.get("permission") {
                        None => true,
                        Some(Value::Bool(flag)) => *flag,
                        Some(_) => return None,
                    };
                    let question = match caps.get("question") {
                        None => true,
                        Some(Value::Bool(flag)) => *flag,
                        Some(_) => return None,
                    };
                    (permission, question)
                };
            Some(ServerInfoCapabilities {
                supports_permission,
                supports_question,
                supports_interrupt,
            })
        }
        Some(_) => None,
    }
}

fn parse_model_option(value: &Value) -> Option<ModelOption> {
    let obj = value.as_object()?;
    let provider_id = obj.get("providerID")?.as_str()?.to_string();
    let id = obj.get("id")?.as_str()?.to_string();
    let model_id = obj
        .get("modelID")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_string();
    let variants = obj
        .get("variants")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.get("id").and_then(Value::as_str).map(str::to_string))
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ModelOption {
        provider_id,
        id,
        model_id,
        name: obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        enabled: obj.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        status: obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        variants,
        tools: obj
            .get("capabilities")
            .and_then(|c| c.get("tools"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn parse_model_ref(value: &Value) -> Option<ModelRef> {
    let obj = value.as_object()?;
    Some(ModelRef {
        provider_id: obj.get("providerID")?.as_str()?.to_string(),
        id: obj.get("id")?.as_str()?.to_string(),
        variant: match obj.get("variant") {
            None => None,
            Some(value) => Some(value.as_str()?.to_owned()),
        },
    })
}

fn parse_session_info(value: &Value) -> Result<SessionInfo, AdapterError> {
    let obj = value
        .as_object()
        .ok_or_else(|| AdapterError::Protocol("session info must be an object".into()))?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| AdapterError::Protocol("session info missing id".into()))?
        .to_string();
    let location_directory = obj
        .get("location")
        .and_then(|l| l.get("directory"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(SessionInfo {
        id,
        model: obj.get("model").and_then(parse_model_ref),
        location_directory,
        title: obj.get("title").and_then(Value::as_str).map(str::to_string),
        outcome: obj
            .get("outcome")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

#[cfg(unix)]
fn parse_history_message(value: &Value) -> Result<HistoryMessage, AdapterError> {
    let obj = value
        .as_object()
        .ok_or_else(|| AdapterError::Protocol("history message must be an object".into()))?;
    let id = obj.get("id").and_then(Value::as_str).map(str::to_string);
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| AdapterError::Protocol("history message missing type".into()))?
        .to_string();
    match kind.as_str() {
        "user" => Ok(HistoryMessage::User {
            id: id.ok_or_else(|| AdapterError::Protocol("user message missing id".into()))?,
            text: obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }),
        "assistant" => {
            let id =
                id.ok_or_else(|| AdapterError::Protocol("assistant message missing id".into()))?;
            let mut content = Vec::new();
            for item in obj
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let item_obj = item.as_object().ok_or_else(|| {
                    AdapterError::Protocol("assistant content must be an object".into())
                })?;
                match item_obj.get("type").and_then(Value::as_str) {
                    Some("text") => content.push(AssistantContent::Text(
                        item_obj
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    )),
                    Some("reasoning") => content.push(AssistantContent::Reasoning),
                    Some("tool") => {
                        let tool_id = item_obj
                            .get("id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                AdapterError::Protocol("tool content missing id".into())
                            })?
                            .to_string();
                        let name = item_obj
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                AdapterError::Protocol("tool content missing name".into())
                            })?
                            .to_string();
                        let state = item_obj
                            .get("state")
                            .and_then(Value::as_object)
                            .ok_or_else(|| {
                                AdapterError::Protocol("tool content missing state".into())
                            })?;
                        let status = state
                            .get("status")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                AdapterError::Protocol("tool state missing status".into())
                            })?
                            .to_string();
                        content.push(AssistantContent::Tool(HistoryTool {
                            id: tool_id,
                            name,
                            status,
                            input: state.get("input").cloned(),
                            content: state.get("content").cloned(),
                            error: state
                                .get("error")
                                .filter(|v| !v.is_null())
                                .map(sanitize_error),
                        }));
                    }
                    Some(_) => {}
                    None => {
                        return Err(AdapterError::Protocol(
                            "assistant content missing type".into(),
                        ));
                    }
                }
            }
            Ok(HistoryMessage::Assistant {
                id,
                model: obj.get("model").and_then(parse_model_ref),
                content,
            })
        }
        "idle" => {
            let id = id.ok_or_else(|| AdapterError::Protocol("idle message missing id".into()))?;
            let outcome = obj
                .get("outcome")
                .and_then(Value::as_str)
                .ok_or_else(|| AdapterError::Protocol("idle message missing outcome".into()))?
                .to_string();
            Ok(HistoryMessage::Idle {
                id,
                outcome,
                error: obj
                    .get("error")
                    .filter(|v| !v.is_null())
                    .map(sanitize_error),
            })
        }
        _ => Ok(HistoryMessage::Other { id, kind }),
    }
}

/// Recover a turn's result from durable history. Success only when this turn's own user message
/// is the only delivered user prompt in a segment ending in an idle marker with `succeeded`.
/// Overlapping user prompts between idles are ambiguous and fail closed as `Incomplete`.
pub fn recover_turn_from_history(
    session_id: &str,
    inbox_id: &str,
    history: &SessionHistory,
) -> TurnResult {
    let incomplete = |reason: &str| TurnResult {
        session_id: session_id.to_string(),
        inbox_id: inbox_id.to_string(),
        status: TurnStatus::Incomplete {
            reason: reason.to_string(),
        },
        final_texts: Vec::new(),
        deltas: Vec::new(),
        tools: Vec::new(),
        permissions: Vec::new(),
        forms: Vec::new(),
        unknown_events: Vec::new(),
    };

    let mut segments: Vec<(usize, Option<usize>)> = Vec::new();
    let mut segment_start = 0usize;
    for (index, message) in history.messages.iter().enumerate() {
        if matches!(message, HistoryMessage::Idle { .. }) {
            segments.push((segment_start, Some(index)));
            segment_start = index + 1;
        }
    }
    if segment_start < history.messages.len() {
        segments.push((segment_start, None));
    }
    let mut found: Option<(usize, usize, Option<usize>)> = None;
    for &(seg_start, idle_idx) in &segments {
        let seg_end = idle_idx.unwrap_or(history.messages.len());
        for (index, message) in history
            .messages
            .iter()
            .enumerate()
            .take(seg_end)
            .skip(seg_start)
        {
            if let HistoryMessage::User { id, .. } = message
                && id == inbox_id
            {
                found = Some((seg_start, index, idle_idx));
                break;
            }
        }
        if found.is_some() {
            break;
        }
    }
    let Some((seg_start, target_idx, idle_idx)) = found else {
        return incomplete("prompt user message not present in history");
    };
    let seg_end = idle_idx.unwrap_or(history.messages.len());
    let user_count = history.messages[seg_start..seg_end]
        .iter()
        .filter(|m| matches!(m, HistoryMessage::User { .. }))
        .count();
    if user_count != 1 {
        // Multiple delivered user prompts before one idle marker cannot be attributed to one
        // particular round; never present partial messages as final output.
        return incomplete("history round boundary is ambiguous");
    }

    let mut final_texts = Vec::new();
    let mut tools: BTreeMap<String, ToolCall> = BTreeMap::new();
    for message in &history.messages[target_idx..seg_end] {
        let HistoryMessage::Assistant { id, content, .. } = message else {
            continue;
        };
        for item in content {
            match item {
                AssistantContent::Text(text) => final_texts.push(TextEnded {
                    session_id: session_id.to_string(),
                    assistant_message_id: id.clone(),
                    ordinal: final_texts.len() as u64,
                    text: text.clone(),
                }),
                AssistantContent::Reasoning => {}
                AssistantContent::Tool(tool) => {
                    let state = match tool.status.as_str() {
                        "completed" => ToolState::Succeeded,
                        "error" => ToolState::Failed,
                        _ => ToolState::Called,
                    };
                    tools.insert(
                        tool.id.clone(),
                        ToolCall {
                            id: tool.id.clone(),
                            assistant_message_id: id.clone(),
                            name: Some(tool.name.clone()),
                            state,
                            input: tool.input.clone(),
                            input_text: None,
                            executed: None,
                            content: tool.content.clone(),
                            error: tool.error.clone(),
                        },
                    );
                }
            }
        }
    }
    let status = match idle_idx.map(|i| &history.messages[i]) {
        Some(HistoryMessage::Idle { outcome, error, .. }) => match outcome.as_str() {
            "succeeded" => TurnStatus::Succeeded,
            "failed" => TurnStatus::Failed {
                error: error
                    .clone()
                    .unwrap_or(SafeError::new(SafeErrorCategory::Unknown, None)),
            },
            "interrupted" => TurnStatus::Interrupted {
                reason: "interrupted".into(),
            },
            "cancelled" => TurnStatus::Interrupted {
                reason: "interrupted".into(),
            },
            _ => TurnStatus::Incomplete {
                reason: "unrecognized idle outcome".into(),
            },
        },
        None => TurnStatus::Incomplete {
            reason: "no idle marker for this turn".into(),
        },
        _ => TurnStatus::Incomplete {
            reason: "invalid idle marker".into(),
        },
    };
    let (final_texts, tools) = if matches!(status, TurnStatus::Incomplete { .. }) {
        (Vec::new(), BTreeMap::new())
    } else {
        (final_texts, tools)
    };
    TurnResult {
        session_id: session_id.to_string(),
        inbox_id: inbox_id.to_string(),
        status,
        final_texts,
        deltas: Vec::new(),
        tools: tools.into_values().collect(),
        permissions: Vec::new(),
        forms: Vec::new(),
        unknown_events: Vec::new(),
    }
}

struct RoundTerminal {
    status: TurnStatus,
}

#[derive(Default)]
pub struct TurnAccumulator {
    delivered: bool,
    terminal: Option<RoundTerminal>,
    pub deltas: Vec<TextDelta>,
    pub final_texts: Vec<TextEnded>,
    pub tools: BTreeMap<String, ToolCall>,
    pub permissions: Vec<PermissionRequest>,
    pub forms: Vec<FormInfo>,
    pub unknown_events: Vec<String>,
}

impl TurnAccumulator {
    pub fn has_delivered(&self) -> bool {
        self.delivered
    }

    pub fn mark_incomplete(&mut self, reason: &str) {
        if self.terminal.is_none() {
            self.terminal = Some(RoundTerminal {
                status: TurnStatus::Incomplete {
                    reason: reason.to_string(),
                },
            });
        }
    }

    fn accepts_content(&self) -> bool {
        self.delivered && self.terminal.is_none()
    }

    pub fn apply(&mut self, session_id: &str, inbox_id: &str, event: &AdapterEvent) {
        match event {
            AdapterEvent::Connected { .. } => {}
            AdapterEvent::InboxEnqueued { session_id: s, .. } if s == session_id => {}
            AdapterEvent::InboxDelivered {
                session_id: s,
                inbox_id: delivered,
            } if s == session_id => {
                if delivered == inbox_id {
                    self.delivered = true;
                } else if self.delivered {
                    self.mark_incomplete("another round delivered for this session");
                }
            }
            AdapterEvent::ExecutionStarted { session_id: s } if s == session_id => {}
            AdapterEvent::ExecutionSucceeded { session_id: s } if s == session_id => {
                if self.accepts_content() {
                    self.terminal = Some(RoundTerminal {
                        status: TurnStatus::Succeeded,
                    });
                }
            }
            AdapterEvent::ExecutionFailed {
                session_id: s,
                error,
            } if s == session_id => {
                if self.accepts_content() {
                    self.terminal = Some(RoundTerminal {
                        status: TurnStatus::Failed {
                            error: error.clone(),
                        },
                    });
                }
            }
            AdapterEvent::ExecutionInterrupted {
                session_id: s,
                reason,
            } if s == session_id => {
                if self.accepts_content() {
                    self.terminal = Some(RoundTerminal {
                        status: TurnStatus::Interrupted {
                            reason: reason.clone(),
                        },
                    });
                }
            }
            AdapterEvent::TextDelta {
                session_id: s,
                assistant_message_id,
                ordinal,
                delta,
            } if s == session_id && self.accepts_content() => {
                self.deltas.push(TextDelta {
                    session_id: s.clone(),
                    assistant_message_id: assistant_message_id.clone(),
                    ordinal: *ordinal,
                    delta: delta.clone(),
                });
            }
            AdapterEvent::TextEnded {
                session_id: s,
                assistant_message_id,
                ordinal,
                text,
            } if s == session_id && self.accepts_content() => {
                self.final_texts.push(TextEnded {
                    session_id: s.clone(),
                    assistant_message_id: assistant_message_id.clone(),
                    ordinal: *ordinal,
                    text: text.clone(),
                });
            }
            AdapterEvent::ToolInputStarted {
                session_id: s,
                assistant_message_id,
                tool_call_id,
                name,
            } if s == session_id && self.accepts_content() => {
                let tool = self
                    .tools
                    .entry(tool_call_id.clone())
                    .or_insert_with(|| ToolCall {
                        id: tool_call_id.clone(),
                        assistant_message_id: assistant_message_id.clone(),
                        name: None,
                        state: ToolState::Pending,
                        input: None,
                        input_text: None,
                        executed: None,
                        content: None,
                        error: None,
                    });
                tool.name = Some(name.clone());
            }
            AdapterEvent::ToolCalled {
                session_id: s,
                assistant_message_id,
                tool_call_id,
                input,
                executed,
            } if s == session_id && self.accepts_content() => {
                let tool = self
                    .tools
                    .entry(tool_call_id.clone())
                    .or_insert_with(|| ToolCall {
                        id: tool_call_id.clone(),
                        assistant_message_id: assistant_message_id.clone(),
                        name: None,
                        state: ToolState::Called,
                        input: None,
                        input_text: None,
                        executed: None,
                        content: None,
                        error: None,
                    });
                tool.input = Some(input.clone());
                tool.executed = *executed;
                if tool.state == ToolState::Pending {
                    tool.state = ToolState::Called;
                }
            }
            AdapterEvent::ToolSuccess {
                session_id: s,
                assistant_message_id,
                tool_call_id,
                content,
            } if s == session_id && self.accepts_content() => {
                let tool = self
                    .tools
                    .entry(tool_call_id.clone())
                    .or_insert_with(|| ToolCall {
                        id: tool_call_id.clone(),
                        assistant_message_id: assistant_message_id.clone(),
                        name: None,
                        state: ToolState::Succeeded,
                        input: None,
                        input_text: None,
                        executed: None,
                        content: None,
                        error: None,
                    });
                tool.state = ToolState::Succeeded;
                tool.content = Some(content.clone());
            }
            AdapterEvent::ToolFailed {
                session_id: s,
                assistant_message_id,
                tool_call_id,
                error,
            } if s == session_id && self.accepts_content() => {
                let tool = self
                    .tools
                    .entry(tool_call_id.clone())
                    .or_insert_with(|| ToolCall {
                        id: tool_call_id.clone(),
                        assistant_message_id: assistant_message_id.clone(),
                        name: None,
                        state: ToolState::Failed,
                        input: None,
                        input_text: None,
                        executed: None,
                        content: None,
                        error: None,
                    });
                tool.state = ToolState::Failed;
                tool.error = Some(error.clone());
            }
            AdapterEvent::PermissionAsked(request)
                if request.session_id.as_str() == session_id && self.accepts_content() =>
            {
                self.permissions.push(request.clone());
            }
            AdapterEvent::FormCreated(form)
                if form.session_id.as_str() == session_id && self.accepts_content() =>
            {
                self.forms.push(form.clone());
            }
            AdapterEvent::PermissionReplied {
                session_id: s,
                request_id,
                ..
            } if s == session_id && self.accepts_content() => {
                if let Some(pos) = self.permissions.iter().position(|p| &p.id == request_id) {
                    self.permissions.remove(pos);
                }
            }
            AdapterEvent::FormReplied {
                session_id: s,
                form_id,
                ..
            } if s == session_id && self.accepts_content() => {
                if let Some(pos) = self.forms.iter().position(|f| &f.id == form_id) {
                    self.forms.remove(pos);
                }
            }
            AdapterEvent::FormCancelled {
                session_id: s,
                form_id,
            } if s == session_id && self.accepts_content() => {
                if let Some(pos) = self.forms.iter().position(|f| &f.id == form_id) {
                    self.forms.remove(pos);
                }
            }
            AdapterEvent::Unknown {
                event_type,
                session_id: event_session,
            } => {
                let same_session = match event_session.as_deref() {
                    Some(s) => s == session_id,
                    None => true,
                };
                if same_session && self.accepts_content() {
                    self.unknown_events.push(event_type.clone());
                }
            }
            _ => {}
        }
    }

    pub fn terminal_status(&self) -> Option<&TurnStatus> {
        self.terminal.as_ref().map(|t| &t.status)
    }
}

fn turn_result_from(
    session_id: String,
    inbox_id: String,
    acc: TurnAccumulator,
    incomplete_reason: Option<String>,
) -> TurnResult {
    let status = match acc.terminal {
        Some(RoundTerminal { status }) => status,
        None => TurnStatus::Incomplete {
            reason: incomplete_reason
                .unwrap_or_else(|| "no complete terminal for this round".into()),
        },
    };
    TurnResult {
        session_id,
        inbox_id,
        status,
        final_texts: acc.final_texts,
        deltas: acc.deltas,
        tools: acc.tools.into_values().collect(),
        permissions: acc.permissions,
        forms: acc.forms,
        unknown_events: acc.unknown_events,
    }
}

const EXPLICIT_PATH_ACTIONS: &[&str] = &["read", "write", "edit", "patch", "delete"];

fn has_glob_meta(resource: &str) -> bool {
    resource
        .chars()
        .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\0'))
}

/// Resolve a raw permission resource against a bound session directory and confirm it stays inside.
/// The adapter keeps raw resources untouched; callers use this to scope explicit decisions. Only
/// verifiable explicit file paths inside the canonical directory resolve; wildcards, empty paths,
/// traversal and symlink escapes (including dangling/unresolvable descendants) return `None`.
pub fn resolve_resource_in_directory(workdir: &Path, resource: &str) -> Option<PathBuf> {
    if resource.is_empty() || has_glob_meta(resource) {
        return None;
    }
    let base = std::fs::canonicalize(workdir).ok()?;
    if !base.is_dir() {
        return None;
    }
    let raw = Path::new(resource);
    let components: Vec<Component<'_>> = raw.components().collect();
    let mut current = if raw.is_absolute() {
        PathBuf::from("/")
    } else {
        base.clone()
    };
    for (index, component) in components.iter().enumerate() {
        let is_last = index + 1 == components.len();
        match component {
            Component::RootDir => current = PathBuf::from("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                // `current` is always the canonical existing path resolved so far, so `..` follows
                // symlink targets exactly as the filesystem would.
                if !current.pop() {
                    return None;
                }
            }
            Component::Normal(name) => {
                let candidate = current.join(name);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(_) => {
                        // Canonicalize every existing component; dangling symlinks fail here.
                        current = std::fs::canonicalize(&candidate).ok()?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && is_last => {
                        // Only the final path component may be absent (a new explicit file inside
                        // an already verified real directory).
                        current.push(name);
                    }
                    Err(_) => return None,
                }
            }
            _ => return None,
        }
    }
    current.starts_with(&base).then_some(current)
}

/// Decide whether an explicit permission request targets only verifiable explicit file paths for
/// the session directory. Unknown actions, wildcards and unverifiable symlink descendants never
/// receive an in-scope hint. This is a pure policy helper; it never sends a decision on its own.
pub fn permission_in_scope(workdir: &Path, request: &PermissionRequest) -> bool {
    EXPLICIT_PATH_ACTIONS.contains(&request.action.as_str())
        && !request.resources.is_empty()
        && request
            .resources
            .iter()
            .all(|r| resolve_resource_in_directory(workdir, r).is_some())
}

#[cfg(unix)]
fn basic_auth(password: &str) -> String {
    let token = base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
    format!("Basic {token}")
}

#[cfg(unix)]
fn random_token() -> Result<String, AdapterError> {
    use std::io::Read;
    let mut bytes = [0u8; 24];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| {
            AdapterError::StartFailed(format!("cannot generate instance password: {}", e.kind()))
        })?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(unix)]
fn validate_loopback_url(raw: &str) -> Result<String, AdapterError> {
    let trimmed = raw.trim_end_matches('/');
    let port = trimmed
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| trimmed.strip_prefix("http://[::1]:"))
        .ok_or_else(|| AdapterError::StartFailed("instance URL must be loopback http".into()))?;
    if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
        return Err(AdapterError::StartFailed(
            "instance URL has an invalid loopback port".into(),
        ));
    }
    let parsed: u16 = port
        .parse()
        .map_err(|_| AdapterError::StartFailed("instance URL port is out of range".into()))?;
    if parsed == 0 {
        return Err(AdapterError::StartFailed(
            "instance URL port must be non-zero".into(),
        ));
    }
    Ok(trimmed.to_string())
}

#[cfg(unix)]
fn parse_listen_line(line: &str) -> Option<String> {
    let marker = "server listening on ";
    let idx = line.find(marker)?;
    let rest = &line[idx + marker.len()..];
    let url = rest.split_whitespace().next()?;
    if url.starts_with("http://127.0.0.1:") || url.starts_with("http://[::1]:") {
        Some(url.to_string())
    } else {
        None
    }
}

#[cfg(unix)]
fn classify_http_failure(status: u16, action: &str, _body: &str) -> AdapterError {
    match status {
        401 | 403 => AdapterError::LoginUnavailable("instance rejected credentials".into()),
        429 => AdapterError::RateLimited,
        s => AdapterError::Unknown(format!("{action} failed with HTTP {s}")),
    }
}

#[cfg(unix)]
fn model_variant_key(model: &ModelRef) -> String {
    model
        .variant
        .clone()
        .unwrap_or_else(|| "default".to_string())
}

fn normalized_error_kind(kind: &str) -> String {
    kind.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn categorize_error_kind(kind: &str) -> Option<SafeErrorCategory> {
    match kind {
        "auth" | "authentication" | "authorization" | "providerautherror" | "unauthorized"
        | "forbidden" => Some(SafeErrorCategory::Auth),
        "ratelimit" | "ratelimiterror" | "ratelimited" | "toomanyrequests" | "http429" => {
            Some(SafeErrorCategory::RateLimited)
        }
        // Billing errors are conservatively folded into the quota_exhausted
        // safe category: precise billing semantics are less important than
        // guaranteeing a non-retrying, no-account-switch failure path and
        // not leaking raw provider messages.
        "quotaexceeded"
        | "quotaexceedederror"
        | "insufficientquota"
        | "insufficientquotaerror"
        | "exceededquota"
        | "exceededquotaerror"
        | "billing"
        | "billingerror" => Some(SafeErrorCategory::QuotaExhausted),
        "permissionrejected" | "permissiondenied" | "permission" => {
            Some(SafeErrorCategory::PermissionRejected)
        }
        "aborted" | "messageabortederror" | "cancelled" | "canceled" | "interrupted" => {
            Some(SafeErrorCategory::Aborted)
        }
        "provider" | "providererror" | "modelerror" => Some(SafeErrorCategory::Provider),
        "invalidrequest" | "badrequest" | "validationerror" => {
            Some(SafeErrorCategory::InvalidRequest)
        }
        "tool" | "toolerror" | "toolexecution" => Some(SafeErrorCategory::Tool),
        "http" | "httperror" | "apierror" | "api" | "servererror" => Some(SafeErrorCategory::Http),
        _ => None,
    }
}

fn extract_http_status(value: &Value, depth: usize) -> Option<u16> {
    if depth > 4 {
        return None;
    }
    let Value::Object(obj) = value else {
        return None;
    };
    for key in ["status", "statusCode", "httpStatus", "status_code"] {
        if let Some(status) = obj.get(key).and_then(Value::as_u64)
            && (100..=599).contains(&status)
        {
            return Some(status as u16);
        }
    }
    for key in ["response", "data", "error"] {
        if let Some(found) = obj.get(key).and_then(|v| extract_http_status(v, depth + 1)) {
            return Some(found);
        }
    }
    None
}

/// Convert an arbitrary upstream error object into a stable safe category and allowed HTTP status.
/// Raw provider messages, response bodies, headers, URLs and nested configuration are discarded.
pub fn sanitize_error(value: &Value) -> SafeError {
    let mut kinds = Vec::new();
    match value {
        Value::String(kind) => kinds.push(normalized_error_kind(kind)),
        Value::Object(obj) => {
            let mut collect = |map: &Map<String, Value>| {
                for key in ["type", "name", "code"] {
                    if let Some(kind) = map.get(key).and_then(Value::as_str) {
                        kinds.push(normalized_error_kind(kind));
                    }
                }
            };
            collect(obj);
            if let Some(data) = obj.get("data").and_then(Value::as_object) {
                collect(data);
            }
            if let Some(error) = obj.get("error").and_then(Value::as_object) {
                collect(error);
            }
        }
        _ => {}
    }
    let http_status = extract_http_status(value, 0);
    let category = if http_status == Some(429) {
        SafeErrorCategory::RateLimited
    } else if matches!(http_status, Some(401) | Some(403)) {
        SafeErrorCategory::Auth
    } else if let Some(category) = kinds.iter().find_map(|k| categorize_error_kind(k)) {
        category
    } else if let Some(status) = http_status {
        if (400..500).contains(&status) {
            SafeErrorCategory::InvalidRequest
        } else {
            SafeErrorCategory::Http
        }
    } else {
        SafeErrorCategory::Unknown
    };
    SafeError::new(category, http_status)
}

/// Only known interruption reasons are forwarded; unknown values collapse to a safe label.
pub fn sanitize_interrupt_reason(reason: &str) -> String {
    match reason {
        "user" | "shutdown" | "superseded" | "inactivity" => reason.to_string(),
        _ => "unknown".to_string(),
    }
}

/// Owns a spawned child during launch so cancellation or early errors cannot leak it.
/// Ownership moves into the adapter only after startup verification succeeds.
#[cfg(unix)]
struct ChildGuard {
    child: Option<Child>,
    process_group: bool,
}

#[cfg(unix)]
impl ChildGuard {
    fn new(child: Child, process_group: bool) -> Self {
        Self {
            child: Some(child),
            process_group,
        }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("guarded child")
    }

    fn into_child(mut self) -> Child {
        self.child.take().expect("guarded child")
    }

    /// Graceful shutdown off the Tokio worker; the blocking task still completes if this
    /// future is cancelled while waiting for it.
    async fn terminate(mut self) {
        if let Some(mut child) = self.child.take() {
            let process_group = self.process_group;
            let _ = tokio::task::spawn_blocking(move || {
                stop_managed_child(&mut child, process_group, Duration::from_secs(5))
            })
            .await;
        }
    }
}

#[cfg(unix)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // Cancellation path: kill and reap immediately so no long graceful wait runs
            // on a Tokio worker.
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = stop_managed_child(&mut child, self.process_group, Duration::ZERO);
            }
        }
    }
}

fn url_encode(input: &str) -> String {
    let mut out = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn url_encode_segment(input: &str) -> String {
    url_encode(input)
}

#[cfg(unix)]
const CONFIG_SNAPSHOT_DIR: &str = "config-snapshots";
#[cfg(unix)]
const CONFIG_SNAPSHOT_FILE: &str = "opencode.json";

#[cfg(unix)]
fn config_snapshot_hash(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut hash = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hash.push(HEX[(byte >> 4) as usize] as char);
        hash.push(HEX[(byte & 0x0f) as usize] as char);
    }
    hash
}

#[cfg(unix)]
fn static_config_bytes_allowed(bytes: &[u8]) -> bool {
    bytes.len() as u64 <= crate::targets::MAX_OPENCODE_STATIC_CONFIG_BYTES
        && matches!(
            serde_json::from_slice::<Value>(bytes),
            Ok(Value::Object(ref object)) if !object.contains_key("mcp")
        )
}

/// Read a static OpenCode config through one file descriptor, bounded to the
/// same size limit, and validate the bytes before they are copied.
#[cfg(unix)]
fn read_static_config_bytes(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > crate::targets::MAX_OPENCODE_STATIC_CONFIG_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(crate::targets::MAX_OPENCODE_STATIC_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    static_config_bytes_allowed(&bytes).then_some(bytes)
}

#[cfg(unix)]
fn set_snapshot_mode(path: &Path, mode: u32) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(unix)]
fn create_snapshot_dir(path: &Path) -> Result<(), std::io::Error> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

/// Write `bytes` as a content-addressed per-instance snapshot under
/// `<instance_root>/config-snapshots/<sha256>/opencode.json`. The snapshot
/// root and hash directory are `0700`, the file is `0444`, writes use
/// `create_new`, symlinked directories/files are rejected, and the result is
/// verified to stay inside the canonical instance root.
#[cfg(unix)]
fn write_config_snapshot(root: &Path, bytes: &[u8]) -> Result<(PathBuf, PathBuf), ()> {
    let canonical_root = std::fs::canonicalize(root).map_err(|_| ())?;
    let snapshot_root = root.join(CONFIG_SNAPSHOT_DIR);
    match std::fs::symlink_metadata(&snapshot_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_snapshot_dir(&snapshot_root).map_err(|_| ())?;
        }
        Err(_) => return Err(()),
    }
    set_snapshot_mode(&snapshot_root, 0o700).map_err(|_| ())?;
    let canonical_snapshot_root = std::fs::canonicalize(&snapshot_root).map_err(|_| ())?;
    if canonical_snapshot_root != canonical_root.join(CONFIG_SNAPSHOT_DIR) {
        return Err(());
    }

    let hash = config_snapshot_hash(bytes);
    let snapshot_dir = snapshot_root.join(&hash);
    match std::fs::symlink_metadata(&snapshot_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_snapshot_dir(&snapshot_dir).map_err(|_| ())?;
        }
        Err(_) => return Err(()),
    }
    set_snapshot_mode(&snapshot_dir, 0o700).map_err(|_| ())?;
    let canonical_dir = std::fs::canonicalize(&snapshot_dir).map_err(|_| ())?;
    if !canonical_dir.starts_with(&canonical_snapshot_root) {
        return Err(());
    }

    let snapshot_path = snapshot_dir.join(CONFIG_SNAPSHOT_FILE);
    let existed = match std::fs::symlink_metadata(&snapshot_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(());
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => return Err(()),
    };
    if existed {
        std::fs::remove_file(&snapshot_path).map_err(|_| ())?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&snapshot_path).map_err(|_| ())?;
    if file.write_all(bytes).is_err() || file.sync_all().is_err() {
        drop(file);
        let _ = std::fs::remove_file(&snapshot_path);
        return Err(());
    }
    drop(file);
    if set_snapshot_mode(&snapshot_path, 0o444).is_err() {
        let _ = std::fs::remove_file(&snapshot_path);
        return Err(());
    }
    let canonical_path = match std::fs::canonicalize(&snapshot_path) {
        Ok(path) => path,
        Err(_) => {
            let _ = std::fs::remove_file(&snapshot_path);
            return Err(());
        }
    };
    if !canonical_path.starts_with(&canonical_dir)
        || !opencode_static_config_allowed(&canonical_path)
    {
        let _ = std::fs::remove_file(&snapshot_path);
        return Err(());
    }
    Ok((snapshot_root, snapshot_path))
}

/// Remove older content-addressed snapshot directories after a launch has
/// written all current snapshots. Only real directories inside the owned
/// snapshot root are removed; symlinks are never followed.
#[cfg(unix)]
fn cleanup_stale_config_snapshots(snapshot_root: &Path, keep: &HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(snapshot_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if keep.contains(name) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(unix)]
fn cleanup_config_snapshots(root: &Path) {
    let snapshot_root = root.join(CONFIG_SNAPSHOT_DIR);
    let Ok(meta) = std::fs::symlink_metadata(&snapshot_root) else {
        return;
    };
    if meta.file_type().is_symlink() {
        let _ = std::fs::remove_file(&snapshot_root);
    } else if meta.is_dir() {
        let _ = std::fs::remove_dir_all(&snapshot_root);
    }
}

/// Read-only symlink to a declared configuration source. Reports only the
/// error kind so paths never reach error text.
#[cfg(unix)]
fn create_symlink(target: &Path, link: &Path) -> Result<(), std::io::ErrorKind> {
    std::os::unix::fs::symlink(target, link).map_err(|error| error.kind())
}

/// Map a cleanup report to its fail-closed result: a platform without `/proc`
/// attribution or any residual process after SIGKILL is `ResidualProcess`.
#[cfg(unix)]
fn cleanup_report_result(report: McpProcessCleanupReport) -> Result<(), AdapterError> {
    if report.platform_supported && report.residual.is_empty() {
        Ok(())
    } else {
        Err(AdapterError::McpInjection(
            McpInjectionError::ResidualProcess,
        ))
    }
}

/// Decide the summary status and returned error of a failed injection attempt
/// after cleanup ran: a residual tree always forces `Incomplete` and surfaces
/// `ResidualProcess` instead of being swallowed by the primary failure.
#[cfg(unix)]
fn failed_injection_outcome(
    primary_status: McpInjectionStatus,
    primary_error: AdapterError,
    cleanup: Result<(), AdapterError>,
) -> (McpInjectionStatus, AdapterError) {
    if cleanup.is_err() {
        (
            McpInjectionStatus::Incomplete,
            AdapterError::McpInjection(McpInjectionError::ResidualProcess),
        )
    } else {
        (primary_status, primary_error)
    }
}

#[cfg(test)]
#[cfg(unix)]
mod mcp_cleanup_tests {
    use super::*;

    fn report(residual: Vec<u32>, platform_supported: bool) -> McpProcessCleanupReport {
        McpProcessCleanupReport {
            matched: Vec::new(),
            sigterm_sent: 0,
            sigkill_sent: 0,
            residual,
            platform_supported,
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn residual_cleanup_forces_incomplete_and_surfaces_residual_process() {
        let cleanup = cleanup_report_result(report(vec![4242], true));
        assert_eq!(
            cleanup,
            Err(AdapterError::McpInjection(
                McpInjectionError::ResidualProcess
            ))
        );
        let (status, error) = failed_injection_outcome(
            McpInjectionStatus::Failed,
            AdapterError::McpInjection(McpInjectionError::Protocol),
            cleanup,
        );
        assert_eq!(status, McpInjectionStatus::Incomplete);
        assert_eq!(
            error,
            AdapterError::McpInjection(McpInjectionError::ResidualProcess)
        );

        // Timeout primary failure with a clean sweep keeps its own projection.
        let (status, error) = failed_injection_outcome(
            McpInjectionStatus::Incomplete,
            AdapterError::McpInjection(McpInjectionError::StartTimeout),
            cleanup_report_result(report(Vec::new(), true)),
        );
        assert_eq!(status, McpInjectionStatus::Incomplete);
        assert_eq!(
            error,
            AdapterError::McpInjection(McpInjectionError::StartTimeout)
        );

        // A platform without process attribution never claims a clean sweep.
        assert_eq!(
            cleanup_report_result(report(Vec::new(), false)),
            Err(AdapterError::McpInjection(
                McpInjectionError::ResidualProcess
            ))
        );
        assert_eq!(cleanup_report_result(report(Vec::new(), true)), Ok(()));
    }
}

#[cfg(any(windows, test))]
mod trial;

#[cfg(windows)]
mod windows;
