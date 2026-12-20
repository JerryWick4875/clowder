//! Unified Daemon-side Agent Adapter seam, factory/registry, generation-scoped
//! capability cache, and bounded stdio process lifecycle.
//!
//! `ChatService` and `TargetRegistry` talk to tool implementations exclusively
//! through `AdapterRegistry` -> `AdapterFactory` -> `AgentAdapter` /
//! `AdapterTurn`. Tool-specific launch policies, process pooling, directory
//! validation, and wire translation stay inside each adapter.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::opencode::{
    AdapterError, AdapterEvent, FormDetail, ModelOption, ModelSelection, PermissionDecision,
    PermissionRequest, SessionInfo, TurnResult, TurnStatus,
};
use crate::targets::InstanceDef;

/// Object-safe boxed future returned by `AdapterFactory`, `AgentAdapter`, and
/// `AdapterTurn` methods without adding external proc-macro dependencies.
pub type AdapterFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Opaque native turn handle returned by an adapter when opening a turn.
///
/// For OpenCode this carries `inbox_id`; for Codex App Server or ACP tools it
/// can carry a native turn ID or request correlation handle. Persisted only in
/// Daemon-local `chat.sqlite` (`chat_requests.inbox_id`, schema v3 unchanged)
/// and never emitted on public wire frames or logs.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct NativeTurnHandle(String);

impl NativeTurnHandle {
    pub fn new(handle: impl Into<String>) -> Self {
        Self(handle.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for NativeTurnHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeTurnHandle(<redacted>)")
    }
}

/// Declarative choice for an adapter `config_options` descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigOptionChoice {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

/// Declarative per-instance or per-session configuration option advertised by
/// an adapter (e.g., effort, mode, approval profile).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigOptionSpec {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub current_value: Option<String>,
    pub choices: Vec<ConfigOptionChoice>,
}

/// Opaque per-turn or per-session config option selection forwarded through
/// `ChatService` without persisting tool-specific fields into local schema v3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigOptionOverride {
    pub id: String,
    pub value: String,
}

/// Opaque MCP / tool injection slot reserved for S5 delegation and S6-1b V04
/// probe results. Contains no OpenCode-specific parameters and redacts its
/// payload in `Debug` output so tokens or local paths never enter logs.
#[derive(Clone, PartialEq, Eq)]
pub struct McpInjection {
    pub server_id: String,
    pub transport_kind: String,
    pub opaque_payload: Value,
}

impl std::fmt::Debug for McpInjection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpInjection")
            .field("server_id", &self.server_id)
            .field("transport_kind", &self.transport_kind)
            .field("opaque_payload", &"<redacted>")
            .finish()
    }
}

/// Explicit, fail-closed capability matrix for an adapter instance or session.
///
/// `Default` sets every capability to `false` / empty so unknown, unprobed,
/// invalidated, or stale-generation lookups always fail closed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdapterCapabilities {
    /// Supported interactive kinds projected to wire (`"permission"`, `"question"`).
    pub interactions: Vec<String>,
    /// Whether active turn interruption (`interrupt`) is supported.
    pub supports_interrupt: bool,
    /// Whether permission rejection accepts a caller-supplied reject message.
    pub supports_permission_reject_message: bool,
    /// Whether durable history replay / recovery (`recover_turn`) is supported.
    pub supports_history_replay: bool,
    /// Whether active-turn steering is supported (Codex PD02: `false`; no
    /// external steer protocol in S6-1a).
    pub supports_steer: bool,
    /// Whether MCP / tool injection is supported at launch or session level.
    pub supports_tool_injection: bool,
    /// Whether declarative `config_options` are supported.
    pub supports_config_options: bool,
    /// Advertised configuration options (empty when unsupported).
    pub config_options: Vec<ConfigOptionSpec>,
}

impl AdapterCapabilities {
    /// Explicit fail-closed capabilities: nothing allowed, nothing advertised.
    pub fn fail_closed() -> Self {
        Self::default()
    }

    /// Normalize interactive capability names to the protocol whitelist while
    /// preserving all explicit capability bits.
    pub fn sanitized(mut self) -> Self {
        let mut seen = HashSet::new();
        self.interactions = self
            .interactions
            .into_iter()
            .filter(|cap| matches!(cap.as_str(), "permission" | "question"))
            .filter(|cap| seen.insert(cap.clone()))
            .collect();
        if !self.supports_config_options {
            self.config_options.clear();
        }
        self
    }

    /// Combine instance-level and session-level capabilities conservatively:
    /// a session may restrict instance capabilities and refine session-scoped
    /// config options, never widen disabled boolean gates.
    pub fn restrict_with(&self, session: &Self) -> Self {
        let session_interactions: HashSet<&str> =
            session.interactions.iter().map(String::as_str).collect();
        let interactions = self
            .interactions
            .iter()
            .filter(|kind| session_interactions.contains(kind.as_str()))
            .cloned()
            .collect();
        let supports_config_options =
            self.supports_config_options && session.supports_config_options;
        let config_options = if supports_config_options {
            // An empty list is a confirmed session-level answer. It must not
            // be confused with an absent session capability entry, which is
            // handled by `effective_for_session_current` below.
            session.config_options.clone()
        } else {
            Vec::new()
        };
        Self {
            interactions,
            supports_interrupt: self.supports_interrupt && session.supports_interrupt,
            supports_permission_reject_message: self.supports_permission_reject_message
                && session.supports_permission_reject_message,
            supports_history_replay: self.supports_history_replay
                && session.supports_history_replay,
            supports_steer: self.supports_steer && session.supports_steer,
            supports_tool_injection: self.supports_tool_injection
                && session.supports_tool_injection,
            supports_config_options,
            config_options,
        }
        .sanitized()
    }
}

/// Result of a live directory probe through `AgentAdapter::probe_directory`.
/// `capabilities` is `None` whenever the adapter cannot confirm capabilities;
/// callers must clear cached capabilities and fail closed.
#[derive(Debug, Clone, PartialEq)]
pub struct AdapterDirectoryProbe {
    pub models: Vec<ModelOption>,
    pub capabilities: Option<AdapterCapabilities>,
}

/// Generation-scoped capability cache shared between `TargetRegistry` and
/// `ChatService`.
///
/// Entries are keyed by `(connection_generation, instance_id)` and
/// `(connection_generation, instance_id, session_id)`. Switching or clearing a
/// connection generation immediately wipes all prior-generation entries so
/// stale capabilities can never survive reconnects or Server restarts.
#[derive(Clone, Debug)]
pub struct CapabilitiesCache {
    inner: Arc<Mutex<CapabilitiesCacheState>>,
}

#[derive(Debug, Default)]
struct CapabilitiesCacheState {
    active_generation: u64,
    instances: HashMap<(u64, String), AdapterCapabilities>,
    sessions: HashMap<(u64, String, String), AdapterCapabilities>,
}

impl Default for CapabilitiesCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CapabilitiesCache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(CapabilitiesCacheState::default())),
        }
    }

    /// Return the currently active connection generation tracked by this cache.
    pub fn current_generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_generation
    }

    /// Activate a new connection generation and clear all capabilities cached
    /// for previous generations.
    pub fn activate_generation(&self, generation: u64) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active_generation = generation;
        state.instances.clear();
        state.sessions.clear();
    }

    /// Clear all capabilities belonging to `generation` if it is still the
    /// active generation (ignoring late disconnects from superseded generations).
    pub fn clear_generation(&self, generation: u64) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.active_generation == generation {
            state.instances.clear();
            state.sessions.clear();
        }
    }

    /// Unconditionally clear all cached instance and session capabilities.
    pub fn clear_all(&self) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.instances.clear();
        state.sessions.clear();
    }

    /// Store confirmed instance capabilities for `generation`. Writes targeting
    /// a stale generation are ignored fail-closed.
    pub fn set_instance(
        &self,
        generation: u64,
        instance_id: impl Into<String>,
        capabilities: AdapterCapabilities,
    ) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.active_generation != generation {
            return;
        }
        state
            .instances
            .insert((generation, instance_id.into()), capabilities.sanitized());
    }

    /// Store confirmed instance capabilities under the currently active
    /// generation.
    pub fn set_instance_current(
        &self,
        instance_id: impl Into<String>,
        capabilities: AdapterCapabilities,
    ) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = state.active_generation;
        state
            .instances
            .insert((generation, instance_id.into()), capabilities.sanitized());
    }

    /// Clear cached capabilities for `instance_id` and all sessions belonging
    /// to that instance within `generation`.
    pub fn clear_instance(&self, generation: u64, instance_id: &str) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .instances
            .remove(&(generation, instance_id.to_owned()));
        state
            .sessions
            .retain(|(gen_id, inst_id, _), _| !(*gen_id == generation && inst_id == instance_id));
    }

    /// Clear cached capabilities for `instance_id` (and its sessions) in the
    /// currently active generation.
    pub fn clear_instance_current(&self, instance_id: &str) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = state.active_generation;
        state
            .instances
            .remove(&(generation, instance_id.to_owned()));
        state
            .sessions
            .retain(|(gen_id, inst_id, _), _| !(*gen_id == generation && inst_id == instance_id));
    }

    /// Store confirmed session capabilities for `(generation, instance_id, session_id)`.
    /// Stale generation writes are ignored fail-closed.
    pub fn set_session(
        &self,
        generation: u64,
        instance_id: impl Into<String>,
        session_id: impl Into<String>,
        capabilities: AdapterCapabilities,
    ) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.active_generation != generation {
            return;
        }
        state.sessions.insert(
            (generation, instance_id.into(), session_id.into()),
            capabilities.sanitized(),
        );
    }

    /// Clear session-scoped capabilities for `(generation, instance_id, session_id)`.
    pub fn clear_session(&self, generation: u64, instance_id: &str, session_id: &str) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .sessions
            .remove(&(generation, instance_id.to_owned(), session_id.to_owned()));
    }

    /// Lookup instance capabilities for `generation`. Returns `None` when
    /// `generation` is not active or the instance has not been probed.
    pub fn get_instance(&self, generation: u64, instance_id: &str) -> Option<AdapterCapabilities> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.active_generation != generation {
            return None;
        }
        state
            .instances
            .get(&(generation, instance_id.to_owned()))
            .cloned()
    }

    /// Lookup instance capabilities for the currently active generation.
    pub fn get_instance_current(&self, instance_id: &str) -> Option<AdapterCapabilities> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = state.active_generation;
        state
            .instances
            .get(&(generation, instance_id.to_owned()))
            .cloned()
    }

    /// Lookup session capabilities for `(generation, instance_id, session_id)`.
    pub fn get_session(
        &self,
        generation: u64,
        instance_id: &str,
        session_id: &str,
    ) -> Option<AdapterCapabilities> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.active_generation != generation {
            return None;
        }
        state
            .sessions
            .get(&(generation, instance_id.to_owned(), session_id.to_owned()))
            .cloned()
    }

    /// Resolve effective capabilities for a session in the currently active
    /// generation. If both instance and session entries exist, session
    /// capabilities conservatively restrict instance capabilities. If neither
    /// exists, returns `AdapterCapabilities::fail_closed()`.
    pub fn effective_for_session_current(
        &self,
        instance_id: &str,
        session_id: &str,
    ) -> AdapterCapabilities {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = state.active_generation;
        let instance_caps = state.instances.get(&(generation, instance_id.to_owned()));
        let session_caps =
            state
                .sessions
                .get(&(generation, instance_id.to_owned(), session_id.to_owned()));
        match (instance_caps, session_caps) {
            (Some(inst), Some(sess)) => inst.restrict_with(sess),
            (Some(inst), None) => inst.clone(),
            // Session capabilities can only narrow a confirmed instance. A
            // session-only entry must never widen an unprobed instance.
            (None, Some(_)) => AdapterCapabilities::fail_closed(),
            (None, None) => AdapterCapabilities::fail_closed(),
        }
    }
}

/// Process pooling strategy owned by each tool's `AdapterFactory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessLifecyclePolicy {
    /// Long-lived child process reused across turns/sessions that share the
    /// factory's cache key (e.g. OpenCode HTTP/SSE server per instance+model,
    /// or a long-lived app-server per instance).
    LongLivedShared,
    /// Dedicated adapter process per Clowder session; isolated per session and
    /// retained for continuations until shutdown.
    PerSession,
    /// Ephemeral adapter process launched per turn and shut down immediately
    /// after the turn finishes.
    PerTurn,
}

/// Caller intent when requesting an adapter from `AdapterFactory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterPurpose {
    Probe,
    Chat,
}

/// Opaque launch options passed into `AdapterFactory::launch`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdapterLaunchOptions {
    pub mcp_injection: Option<McpInjection>,
    pub config_options: Vec<ConfigOptionOverride>,
}

/// Parameters passed to `AdapterFactory::launch`.
#[derive(Debug, Clone)]
pub struct AdapterLaunchRequest<'a> {
    pub def: &'a InstanceDef,
    pub purpose: AdapterPurpose,
    pub model: Option<&'a ModelSelection>,
    pub session_id: Option<&'a str>,
    pub launch_options: &'a AdapterLaunchOptions,
}

/// Parameters passed to `AgentAdapter::create_session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCreateRequest {
    pub directory: PathBuf,
    pub model: ModelSelection,
    pub config_options: Vec<ConfigOptionOverride>,
    pub mcp_injection: Option<McpInjection>,
}

/// Outcome of `AgentAdapter::create_session`, optionally returning confirmed
/// session-scoped capabilities.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionCreateOutcome {
    pub info: SessionInfo,
    pub capabilities: Option<AdapterCapabilities>,
}

/// Parameters passed to `AgentAdapter::adopt_session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAdoptRequest {
    pub native_session_id: String,
    pub directory: PathBuf,
    pub model: ModelSelection,
    pub config_options: Vec<ConfigOptionOverride>,
    pub mcp_injection: Option<McpInjection>,
}

/// Per-turn execution request passed from `ChatService` to
/// `AgentAdapter::open_turn`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRequest {
    pub text: String,
    pub model: ModelSelection,
    /// Explicit per-turn reasoning/effort label (derived from explicit option
    /// or non-`"default"` variant).
    pub effort: Option<String>,
    /// Per-turn configuration option overrides preserved verbatim through
    /// `ChatService`.
    pub config_options: Vec<ConfigOptionOverride>,
}

/// Streaming active turn returned by `AgentAdapter::open_turn`.
pub trait AdapterTurn: Send {
    fn native_session_id(&self) -> &str;
    fn turn_handle(&self) -> &NativeTurnHandle;
    fn next_event(&mut self) -> AdapterFuture<'_, Result<Option<AdapterEvent>, AdapterError>>;
    fn terminal(&self) -> Option<&TurnStatus>;
    fn finish(self: Box<Self>, incomplete_reason: Option<String>) -> TurnResult;
}

/// Tool-neutral Daemon Agent Adapter contract.
///
/// All upstream protocol details (HTTP/SSE, JSON-RPC stdio, ACP), native IDs,
/// stderr handling, and child process cleanup stay behind this trait.
pub trait AgentAdapter: Send + Sync {
    /// True when the adapter's backing child process is known to have exited.
    fn process_exited(&self) -> bool;

    /// Probe live models and confirm instance capabilities for `directory`.
    fn probe_directory<'a>(
        &'a self,
        directory: &'a Path,
    ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>>;

    /// Create a new native session bound to `request.directory` and `request.model`.
    fn create_session<'a>(
        &'a self,
        request: SessionCreateRequest,
    ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>>;

    /// Re-verify and adopt a persisted native session after reconnect or restart.
    fn adopt_session<'a>(
        &'a self,
        request: SessionAdoptRequest,
    ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>>;

    /// Open a correlated live turn for `native_session_id`.
    fn open_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        request: TurnRequest,
    ) -> AdapterFuture<'a, Result<Box<dyn AdapterTurn>, AdapterError>>;

    /// Request interruption of an active turn identified by both its native
    /// session ID and its opaque `NativeTurnHandle`.
    fn interrupt<'a>(
        &'a self,
        native_session_id: &'a str,
        turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<bool, AdapterError>>;

    /// Verify a pending permission request upstream before forwarding a reply.
    fn get_permission<'a>(
        &'a self,
        native_session_id: &'a str,
        request_id: &'a str,
    ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>>;

    /// Submit an explicit caller decision for a pending permission.
    fn reply_permission<'a>(
        &'a self,
        native_session_id: &'a str,
        request_id: &'a str,
        decision: PermissionDecision,
        message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>>;

    /// Verify a pending interactive question/form upstream before forwarding a reply.
    fn get_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
    ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>>;

    /// Submit validated answers for a pending question/form.
    fn reply_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
        answer: Map<String, Value>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>>;

    /// Explicitly cancel a pending question/form.
    fn cancel_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
        message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>>;

    /// Conservatively recover a turn from durable upstream history using the
    /// persisted opaque `NativeTurnHandle`.
    fn recover_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>>;

    /// Bounded shutdown of any child process owned by this adapter.
    fn shutdown(&self) -> AdapterFuture<'_, ()>;
}

/// Factory seam owning tool metadata, directory validation, process pooling
/// policy, and adapter launch.
pub trait AdapterFactory: Send + Sync {
    /// Stable tool identifier matching `InstanceDef::tool` (e.g. `"opencode"`).
    fn tool_id(&self) -> &str;

    /// Human-readable tool label projected to target directory views.
    fn tool_label(&self) -> &str;

    /// Process pooling / lifetime strategy for chat execution.
    fn process_policy(&self) -> ProcessLifecyclePolicy;

    /// Check whether the configured binary/entrypoint is available for the
    /// current effective OS identity.
    fn is_available(&self, def: &InstanceDef) -> bool {
        executable_present(&def.binary)
    }

    /// Validate and canonicalize `directory` against `def.allowed_directories`.
    fn validate_directory(
        &self,
        def: &InstanceDef,
        directory: &Path,
    ) -> Result<PathBuf, AdapterError> {
        validate_allowed_directory(&def.allowed_directories, directory)
    }

    /// Compute the process/adapter cache key used by `ChatService` when
    /// `process_policy()` is `LongLivedShared` or `PerSession`.
    fn adapter_cache_key(
        &self,
        def: &InstanceDef,
        purpose: AdapterPurpose,
        model: Option<&ModelSelection>,
        session_id: Option<&str>,
    ) -> String {
        match (purpose, self.process_policy()) {
            (AdapterPurpose::Probe, _) => format!("probe:{}", def.id),
            (AdapterPurpose::Chat, ProcessLifecyclePolicy::PerSession) => {
                format!("session:{}:{}", def.id, session_id.unwrap_or_default())
            }
            (AdapterPurpose::Chat, ProcessLifecyclePolicy::PerTurn) => {
                format!("turn:{}", def.id)
            }
            (AdapterPurpose::Chat, ProcessLifecyclePolicy::LongLivedShared) => match model {
                Some(model) => format!("{}\0{}", def.id, model.display()),
                None => def.id.clone(),
            },
        }
    }

    /// Launch (or initialize) an adapter instance for `request`.
    fn launch<'a>(
        &'a self,
        request: AdapterLaunchRequest<'a>,
    ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>>;
}

/// Registry mapping stable tool IDs to their `AdapterFactory`.
#[derive(Default)]
pub struct AdapterRegistry {
    factories: BTreeMap<String, Arc<dyn AdapterFactory>>,
}

impl AdapterRegistry {
    pub fn new() -> Self {
        Self {
            factories: BTreeMap::new(),
        }
    }

    /// Default production registry containing the built-in OpenCode v2 adapter.
    pub fn with_default_opencode() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(crate::opencode::OpenCodeAdapterFactory));
        registry
    }

    /// Register or replace a factory by its `tool_id()`.
    pub fn register(&mut self, factory: Arc<dyn AdapterFactory>) {
        self.factories.insert(factory.tool_id().to_owned(), factory);
    }

    pub fn get(&self, tool_id: &str) -> Option<Arc<dyn AdapterFactory>> {
        self.factories.get(tool_id).cloned()
    }

    pub fn tool_label(&self, tool_id: &str) -> String {
        self.factories
            .get(tool_id)
            .map(|factory| factory.tool_label().to_owned())
            .unwrap_or_else(|| tool_id.to_owned())
    }
}

/// Validate that `path` is an existing absolute directory whose canonical path
/// stays within at least one canonicalized entry of `allowed_directories`.
pub fn validate_allowed_directory(
    allowed_directories: &[PathBuf],
    path: &Path,
) -> Result<PathBuf, AdapterError> {
    if !path.is_absolute() {
        return Err(AdapterError::InvalidDirectory(
            "path must be absolute".into(),
        ));
    }
    let canonical = std::fs::canonicalize(path).map_err(|_| {
        AdapterError::InvalidDirectory("path does not exist or is unreadable".into())
    })?;
    if !canonical.is_dir() {
        return Err(AdapterError::InvalidDirectory(
            "path is not a directory".into(),
        ));
    }
    let mut roots = Vec::with_capacity(allowed_directories.len());
    for allowed in allowed_directories {
        let root = std::fs::canonicalize(allowed).map_err(|_| {
            AdapterError::InvalidDirectory("allowed directory is not configured".into())
        })?;
        roots.push(root);
    }
    if roots.iter().any(|root| canonical.starts_with(root)) {
        Ok(canonical)
    } else {
        Err(AdapterError::InvalidDirectory(
            "path is outside the allowed directories".into(),
        ))
    }
}

/// Check executable permission for the effective OS identity (including ACLs
/// and supplementary groups on Unix), not merely any execute bit.
pub fn executable_present(binary: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(binary) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = CString::new(binary.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Bounded shutdown timing policy for managed stdio child processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdioShutdownPolicy {
    /// Grace window after closing stdin (EOF) before sending SIGTERM.
    pub eof_grace: Duration,
    /// Grace window after SIGTERM before escalating to SIGKILL.
    pub term_grace: Duration,
    /// Poll interval while waiting for exit during grace windows.
    pub poll_interval: Duration,
}

impl Default for StdioShutdownPolicy {
    fn default() -> Self {
        Self {
            eof_grace: Duration::from_millis(200),
            term_grace: Duration::from_secs(2),
            poll_interval: Duration::from_millis(20),
        }
    }
}

/// Redacted, structured summary of a bounded stdio process shutdown. Never
/// contains stderr output, environment variables, or credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessShutdownReport {
    pub pid: Option<u32>,
    pub exited_cleanly_after_eof: bool,
    pub escalated_to_sigterm: bool,
    pub escalated_to_sigkill: bool,
    pub elapsed: Duration,
}

/// Managed stdio child process with process-group isolation, bounded stderr
/// draining, ordered `stdin -> SIGTERM -> SIGKILL` shutdown, and drop-time
/// leak protection.
///
/// Designed for non-OpenCode stdio adapters (Codex App Server, ACP tools such
/// as Hermes) without requiring `tokio/process`.
pub struct BoundedStdioProcess {
    inner: Mutex<Option<ManagedStdioInner>>,
    policy: StdioShutdownPolicy,
}

struct ManagedStdioInner {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    process_group: bool,
}

impl std::fmt::Debug for BoundedStdioProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pid = self.pid();
        f.debug_struct("BoundedStdioProcess")
            .field("pid", &pid)
            .field("policy", &self.policy)
            .finish()
    }
}

impl BoundedStdioProcess {
    /// Configure `cmd` with piped `stdin`/`stdout`/`stderr` and Unix process
    /// group isolation (`setpgid(0, 0)`), spawn it, and start a fixed-buffer
    /// background thread to drain and discard `stderr`.
    pub fn spawn(mut cmd: Command, policy: StdioShutdownPolicy) -> Result<Self, AdapterError> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let process_group = configure_isolated_process_group(&mut cmd);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(AdapterError::NotInstalled);
            }
            Err(err) => {
                return Err(AdapterError::StartFailed(format!(
                    "spawn failed: {}",
                    err.kind()
                )));
            }
        };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        if let Some(stderr) = child.stderr.take() {
            spawn_bounded_stderr_drain(stderr);
        }
        Ok(Self {
            inner: Mutex::new(Some(ManagedStdioInner {
                child,
                stdin,
                stdout,
                process_group,
            })),
            policy,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|inner| inner.child.id())
    }

    /// Write bytes to the process-owned stdin without exposing the pipe
    /// handle to callers. Shutdown can therefore always close the same handle
    /// first and preserve the EOF → SIGTERM → SIGKILL ordering.
    pub fn write_stdin(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let inner = guard
            .as_mut()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "process exited"))?;
        let stdin = inner.stdin.as_mut().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stdin is closed")
        })?;
        std::io::Write::write_all(stdin, bytes)
    }

    /// Close the process-owned stdin, producing EOF for the child.
    pub fn close_stdin(&self) {
        if let Some(inner) = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_mut()
        {
            drop(inner.stdin.take());
        }
    }

    /// Take ownership of the child's `stdout` handle for reading framed output.
    pub fn take_stdout(&self) -> Option<ChildStdout> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_mut()
            .and_then(|inner| inner.stdout.take())
    }

    /// True once the child has exited or been shut down.
    pub fn has_exited(&self) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_mut() {
            Some(inner) => matches!(inner.child.try_wait(), Ok(Some(_))),
            None => true,
        }
    }

    /// Close stdin (EOF), wait up to `eof_grace`, then send `SIGTERM` to the
    /// child's process group and wait up to `term_grace`, then escalate to
    /// `SIGKILL` and reap the child off the Tokio worker thread.
    pub async fn shutdown(&self) -> ProcessShutdownReport {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let policy = self.policy;
        let Some(inner) = inner else {
            return ProcessShutdownReport {
                pid: None,
                exited_cleanly_after_eof: false,
                escalated_to_sigterm: false,
                escalated_to_sigkill: false,
                elapsed: Duration::ZERO,
            };
        };
        match tokio::task::spawn_blocking(move || shutdown_stdio_inner(inner, policy)).await {
            Ok(report) => report,
            Err(_) => ProcessShutdownReport {
                pid: None,
                exited_cleanly_after_eof: false,
                escalated_to_sigterm: false,
                escalated_to_sigkill: false,
                elapsed: Duration::ZERO,
            },
        }
    }
}

impl Drop for BoundedStdioProcess {
    fn drop(&mut self) {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut inner) = inner {
            // Cancellation/drop path must never block for long grace periods:
            // close stdio pipes, force-kill the process group, and reap.
            drop(inner.stdin.take());
            drop(inner.stdout.take());
            if !matches!(inner.child.try_wait(), Ok(Some(_))) {
                kill_child_process_group(&mut inner.child, inner.process_group, true);
                let _ = inner.child.wait();
            }
        }
    }
}

/// Configure Unix process-group isolation (`setpgid(0, 0)`) on `cmd` so child
/// and descendant processes can be terminated atomically without orphans.
pub(crate) fn configure_isolated_process_group(cmd: &mut Command) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
        false
    }
}

/// Drain an upstream stderr pipe using fixed bounded memory (4 KiB) and
/// discard every byte so noisy stderr never deadlocks pipes or leaks into
/// errors/logs.
pub(crate) fn spawn_bounded_stderr_drain(mut stderr: impl Read + Send + 'static) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
}

fn wait_until_exited(child: &mut Child, deadline: Instant, poll_interval: Duration) -> bool {
    let step = poll_interval.max(Duration::from_millis(5));
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return matches!(child.try_wait(), Ok(Some(_)));
        }
        std::thread::sleep(step.min(deadline.saturating_duration_since(now)));
    }
}

fn kill_child_process_group(child: &mut Child, process_group: bool, force_kill: bool) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            let sig = if force_kill {
                libc::SIGKILL
            } else {
                libc::SIGTERM
            };
            unsafe {
                if process_group {
                    let _ = libc::kill(-pid, sig);
                } else {
                    let _ = libc::kill(pid, sig);
                }
            }
        }
        if force_kill {
            let _ = child.kill();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = process_group;
        if force_kill {
            let _ = child.kill();
        }
    }
}

fn shutdown_stdio_inner(
    mut inner: ManagedStdioInner,
    policy: StdioShutdownPolicy,
) -> ProcessShutdownReport {
    let start = Instant::now();
    let pid = Some(inner.child.id());

    // Step 1: Close stdin first to give stdio servers a clean EOF shutdown.
    drop(inner.stdin.take());
    if matches!(inner.child.try_wait(), Ok(Some(_))) {
        drop(inner.stdout.take());
        return ProcessShutdownReport {
            pid,
            exited_cleanly_after_eof: true,
            escalated_to_sigterm: false,
            escalated_to_sigkill: false,
            elapsed: start.elapsed(),
        };
    }
    if !policy.eof_grace.is_zero()
        && wait_until_exited(
            &mut inner.child,
            Instant::now() + policy.eof_grace,
            policy.poll_interval,
        )
    {
        drop(inner.stdout.take());
        return ProcessShutdownReport {
            pid,
            exited_cleanly_after_eof: true,
            escalated_to_sigterm: false,
            escalated_to_sigkill: false,
            elapsed: start.elapsed(),
        };
    }

    // Step 2: Drop stdout and send SIGTERM to the isolated process group.
    drop(inner.stdout.take());
    kill_child_process_group(&mut inner.child, inner.process_group, false);
    if wait_until_exited(
        &mut inner.child,
        Instant::now() + policy.term_grace,
        policy.poll_interval,
    ) {
        return ProcessShutdownReport {
            pid,
            exited_cleanly_after_eof: false,
            escalated_to_sigterm: true,
            escalated_to_sigkill: false,
            elapsed: start.elapsed(),
        };
    }

    // Step 3: Escalate to SIGKILL for the entire process group and reap.
    kill_child_process_group(&mut inner.child, inner.process_group, true);
    let _ = inner.child.wait();
    ProcessShutdownReport {
        pid,
        exited_cleanly_after_eof: false,
        escalated_to_sigterm: true,
        escalated_to_sigkill: true,
        elapsed: start.elapsed(),
    }
}

/// Shared bounded termination helper for child processes that do not expose
/// interactive stdin (e.g. `opencode serve`), using isolated process-group
/// SIGTERM -> grace -> SIGKILL + reap.
pub(crate) fn stop_managed_child(
    child: &mut Child,
    process_group: bool,
    grace: Duration,
) -> std::io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    kill_child_process_group(child, process_group, false);
    if wait_until_exited(child, Instant::now() + grace, Duration::from_millis(50)) {
        return Ok(());
    }
    kill_child_process_group(child, process_group, true);
    let _ = child.wait();
    Ok(())
}
