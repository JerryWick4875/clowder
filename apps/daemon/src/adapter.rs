//! Unified Daemon-side Agent Adapter seam, factory/registry, generation-scoped
//! capability cache, capability projection onto protocol v1 frames, bounded
//! stdio process lifecycle, the shared stdio/JSON-RPC helper, and the
//! credential-free MCP injection launcher (S6-1b).
//!
//! `ChatService` and `TargetRegistry` talk to tool implementations exclusively
//! through `AdapterRegistry` -> `AdapterFactory` -> `AgentAdapter` /
//! `AdapterTurn`. Tool-specific launch policies, process pooling, directory
//! validation, and wire translation stay inside each adapter.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use clowder_protocol::{
    CapabilityEntry, CapabilitySource, ConfigOptionChoiceProjection, ConfigOptionProjection,
    ConfigOptionSource, InteractionCapabilityEntries, MAX_CAPABILITY_STRING_CHARS,
    MAX_CONFIG_OPTION_CHOICES, MAX_CONFIG_OPTION_DESCRIPTION_CHARS, MAX_CONFIG_OPTION_LABEL_CHARS,
    MAX_CONFIG_OPTIONS, MAX_CONFIG_VALUE_CHARS, TOOL_CODEX, TOOL_HERMES,
    TargetCapabilityProjection,
};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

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

/// MCP / tool injection request scoped to one **location** (canonical working
/// directory). OpenCode 2.5.1 has no session-level MCP (V04): every session
/// bound to the same location shares one MCP set, so this object must never
/// claim session isolation.
///
/// `opaque_payload` is an in-memory, Clowder-owned launch spec
/// (`{"command": [...], "env": {...}, "startup_timeout_ms": N}`) consumed only
/// by the controlled launcher. It is never logged, persisted or summarized into
/// something executable; `Debug` always prints `<redacted>`.
#[derive(Clone, PartialEq, Eq)]
pub struct McpInjection {
    pub server_id: String,
    pub transport_kind: String,
    pub opaque_payload: Value,
}

impl McpInjection {
    pub const MAX_SERVER_ID_CHARS: usize = 64;

    pub fn new(
        server_id: impl Into<String>,
        transport_kind: impl Into<String>,
        opaque_payload: Value,
    ) -> Self {
        Self {
            server_id: server_id.into(),
            transport_kind: transport_kind.into(),
            opaque_payload,
        }
    }

    /// Server names follow the instance-id rules: one path-safe component.
    pub fn is_valid_server_id(&self) -> bool {
        clowder_protocol::is_valid_instance_id(&self.server_id)
    }

    /// Stable SHA-256 fingerprint of the canonical request. Only the hex
    /// digest is kept in summaries; it cannot be turned back into a payload.
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.transport_kind.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.server_id.as_bytes());
        hasher.update(b"\0");
        // serde_json preserves insertion order for objects owned by the
        // caller; canonicalize through sorted maps so equal payloads that were
        // built differently still share one fingerprint.
        hasher.update(
            serde_json::to_string(&canonical_json(&self.opaque_payload))
                .unwrap_or_default()
                .as_bytes(),
        );
        hex(&hasher.finalize())
    }

    /// Build the credential-free local launch plan for this injection. The
    /// resulting argv is what OpenCode spawns: `[env, "-i", NAME=VALUE..., server argv...]`.
    pub fn local_launch_plan(
        &self,
        context: &McpLaunchContext,
    ) -> Result<McpLocalLaunchPlan, McpInjectionError> {
        build_mcp_launch_plan(self, context)
    }
}

fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), canonical_json(&map[key])))
                    .collect::<Map<String, Value>>(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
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

/// Only transport #92 can launch: a local stdio server behind the
/// credential-free `env -i` wrapper. `remote` and anything else fail closed.
pub const MCP_TRANSPORT_LOCAL: &str = "local";

/// Launcher-owned environment names that attribute MCP processes to a Clowder
/// instance, canonical location and server so the whole tree can be cleaned up
/// even after reparenting, scoped by the `(instance_id, canonical_location,
/// server_id)` key. They never carry credentials and cannot be supplied by a
/// payload (`CLOWDER_` is denied by `mcp_env_name_denied`).
pub const MCP_MARKER_INSTANCE_ENV: &str = "CLOWDER_MCP_INSTANCE";
pub const MCP_MARKER_LOCATION_ENV: &str = "CLOWDER_MCP_LOCATION";
pub const MCP_MARKER_SERVER_ENV: &str = "CLOWDER_MCP_SERVER";

/// Stable location marker derived from the canonical location path. The child
/// only sees the SHA-256 hex digest, so the marker is bounded and contains no
/// path characters.
pub fn mcp_location_marker(canonical_location: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canonical_location.as_bytes());
    hex(&hasher.finalize())
}

pub const MCP_MAX_COMMAND_ITEMS: usize = 64;
pub const MCP_MAX_COMMAND_ITEM_BYTES: usize = 1024;
pub const MCP_MAX_ENV_ENTRIES: usize = 64;
pub const MCP_MAX_ENV_VALUE_BYTES: usize = 4096;
pub const MCP_DEFAULT_STARTUP_TIMEOUT_MS: u64 = 5_000;
pub const MCP_MIN_STARTUP_TIMEOUT_MS: u64 = 1_000;
pub const MCP_MAX_STARTUP_TIMEOUT_MS: u64 = 30_000;

/// Entry-point basenames that must never be an MCP server command or an
/// `InstanceDef.binary`: shells, code-string interpreters and wrappers that can
/// re-enter a shell or signal a whole process group.
pub const MCP_REJECTED_ENTRY_BASENAMES: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "cmd",
    "powershell",
    "pwsh",
    "env",
    "xargs",
    "eval",
    "exec",
    "nohup",
    "busybox",
    "setsid",
    "script",
    "timeout",
    "nice",
    "stdbuf",
    "unshare",
    "nsenter",
    "strace",
    "find",
];

/// True when `name` is a rejected entry-point basename (also covers the
/// dynamic-loader family `ld-linux*`, which can start arbitrary binaries).
pub fn rejected_entry_basename(name: &str) -> bool {
    MCP_REJECTED_ENTRY_BASENAMES.contains(&name) || name.starts_with("ld-linux")
}

/// True when `item` is a normalized absolute path string: rooted, no empty
/// segment (double/trailing slash), no `.` or `..` segment. String-level so
/// `env` receives the exact argv item that was validated.
fn normalized_absolute_entry(item: &str) -> bool {
    item.starts_with('/')
        && item.len() > 1
        && item
            .split('/')
            .skip(1)
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// True when `path` is a normalized absolute path: rooted, made only of plain
/// components, without `.`/`..`/prefix/root repetitions.
pub fn normalized_absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

/// True when `path` or, if it resolves, its canonical target has a rejected
/// entry-point basename. A symlink `/opt/x -> /bin/bash` is caught by the
/// canonical check; a missing path keeps the declared-name result so existing
/// load semantics (unknown binary = not installed at launch) stay unchanged.
pub fn rejected_entry_path(path: &Path) -> bool {
    let declared = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(rejected_entry_basename);
    if declared {
        return true;
    }
    std::fs::canonicalize(path)
        .ok()
        .and_then(|canonical| {
            canonical
                .file_name()
                .and_then(|name| name.to_str())
                .map(rejected_entry_basename)
        })
        .unwrap_or(false)
}

/// True when an argv item switches an interpreter/wrapper into inline
/// command or eval mode. Matching is ASCII case-insensitive and covers
/// GNU/PowerShell long forms and attached short options (`-cCODE`, `-e...`).
///
/// Windows `cmd`-style switches `/c`, `/e` and `/k` match only exactly or as
/// `:`-suffixed forms (`/c:...`); a Linux absolute path such as `/etc/...`,
/// `/cache/...` or `/custom/...` is never treated as a switch. The command
/// entry (`argv[0]`) is validated separately as an absolute path.
pub fn rejected_command_flag(item: &str) -> bool {
    let lower = item.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const EXACT: &[&str] = &[
        "-c",
        "-e",
        "-k",
        "-lc",
        "-ec",
        "-ic",
        "-xc",
        "/c",
        "/e",
        "/k",
        "--eval",
        "-eval",
        "--command",
        "-command",
        "--encodedcommand",
        "-encodedcommand",
        "-enc",
        "--enc",
    ];
    if EXACT.contains(&lower.as_str()) {
        return true;
    }
    if ["/c", "/e", "/k"].iter().any(|prefix| {
        lower
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(':'))
    }) {
        return true;
    }
    [
        "-c",
        "-e",
        "--eval",
        "--command",
        "--encodedcommand",
        "-command",
        "-encodedcommand",
        "-enc",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// Substrings that only make sense when a shell would interpret the argument:
/// command substitution, redirection, pipes and shell conjunctions.
pub const MCP_SHELL_METACHARACTERS: &[&str] = &["`", "$(", ">", "<", "|", ";", "&&", "||"];

/// Private diagnostics for a rejected or failed injection. These names never
/// enter the public protocol; `public_target_error` folds them into the
/// existing `classify_target_error` whitelist (§4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpInjectionError {
    /// `mcp_invalid_command`
    InvalidCommand,
    /// `mcp_env_policy_denied`
    EnvPolicyDenied,
    UnsupportedTransport,
    WrapperUnavailable,
    /// `mcp_start_timeout`
    StartTimeout,
    /// `mcp_protocol_error`
    Protocol,
    NeedsAuth,
    /// `process_residual`: something survived SIGKILL
    ResidualProcess,
}

impl McpInjectionError {
    /// Public projection used for chat acknowledgements and target errors.
    pub fn public_target_error(self) -> &'static str {
        match self {
            Self::NeedsAuth => "login_unavailable",
            Self::Protocol | Self::ResidualProcess => "query_failed",
            Self::InvalidCommand
            | Self::EnvPolicyDenied
            | Self::UnsupportedTransport
            | Self::WrapperUnavailable
            | Self::StartTimeout => "tool_unavailable",
        }
    }
}

impl std::fmt::Display for McpInjectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::InvalidCommand => "mcp command array is invalid",
            Self::EnvPolicyDenied => "mcp environment is not permitted",
            Self::UnsupportedTransport => "mcp transport kind is not supported",
            Self::WrapperUnavailable => "mcp credential-free wrapper is unavailable",
            Self::StartTimeout => "mcp server did not start before the deadline",
            Self::Protocol => "mcp server status could not be reconciled",
            Self::NeedsAuth => "mcp server requires authentication",
            Self::ResidualProcess => "mcp process tree still has residual processes",
        };
        f.write_str(text)
    }
}

impl std::error::Error for McpInjectionError {}

/// Reconciliation status of one injection. `Connected` is only reported after
/// `GET /api/mcp` and `mcp.status.changed` agreed; `Pending` is the lazy
/// first start; `Failed` is an upstream failure; `Incomplete` means the
/// process tree could not be proven clean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpInjectionStatus {
    Pending,
    Connected,
    Failed,
    Incomplete,
}

/// Bookkeeping record kept for replay and reconciliation. Deliberately holds
/// only the location, names, fingerprint, time and safe status: no payload,
/// no command, no environment, no session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpInjectionSummary {
    pub canonical_location: String,
    pub server_id: String,
    pub transport_kind: String,
    pub injection_fingerprint: String,
    pub updated_at_unix: u64,
    pub status: McpInjectionStatus,
}

/// Launcher-provided context for a credential-free MCP launch.
#[derive(Debug, Clone)]
pub struct McpLaunchContext {
    pub instance_id: String,
    /// Canonical location (working directory) of the session that triggered
    /// the injection. Registered as the launcher-owned `CLOWDER_MCP_LOCATION`
    /// marker so cleanup stays scoped to `(instance_id, canonical_location,
    /// server_id)`.
    pub canonical_location: String,
    /// Isolated scratch directory the launcher owns (`HOME`/`TMPDIR` for the child).
    pub scratch_dir: PathBuf,
    /// Launcher `PATH`; never inherited by the child implicitly.
    pub path: std::ffi::OsString,
    /// Absolute path of the `env` wrapper that performs `env -i`.
    pub env_wrapper: PathBuf,
}

/// Validated local launch: the exact argv OpenCode will spawn and the explicit
/// upstream startup timeout. Contains no OpenCode credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct McpLocalLaunchPlan {
    pub server_id: String,
    pub command: Vec<String>,
    pub startup_timeout_ms: u64,
}

impl std::fmt::Debug for McpLocalLaunchPlan {
    /// Redacted: the command carries payload env values and server arguments,
    /// so only its length is printable.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpLocalLaunchPlan")
            .field("server_id", &self.server_id)
            .field("command_len", &self.command.len())
            .field("startup_timeout_ms", &self.startup_timeout_ms)
            .finish()
    }
}

fn valid_mcp_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase()
        && name.len() <= 64
        && chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}

/// Names no MCP payload may set: shells and loaders that would re-introduce
/// host control, the launcher's own reserved variables, and every credential
/// or provider naming pattern Clowder knows about.
pub fn mcp_env_name_denied(name: &str) -> bool {
    const DENIED_EXACT: &[&str] = &[
        "HOME",
        "PATH",
        "SHELL",
        "BASH_ENV",
        "ENV",
        "IFS",
        "PWD",
        "OLDPWD",
        "USER",
        "LOGNAME",
        "CODEX_HOME",
        "HERMES_HOME",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "LD_AUDIT",
        "DYLD_INSERT_LIBRARIES",
        "PYTHONPATH",
        "PYTHONSTARTUP",
        "PERL5LIB",
        "NODE_OPTIONS",
        "NODE_PATH",
        "RUBYLIB",
        "GIT_SSH_COMMAND",
        "SSH_AUTH_SOCK",
    ];
    const DENIED_PREFIXES: &[&str] = &[
        "XDG_",
        "OPENCODE_",
        "LITELLM_",
        "CLOWDER_",
        "HERMES_",
        "CODEX_",
    ];
    const DENIED_SUFFIXES: &[&str] = &[
        "_API_KEY",
        "_TOKEN",
        "_SECRET",
        "_PASSWORD",
        "_CREDENTIAL",
        "_CREDENTIALS",
        "_PRIVATE_KEY",
    ];
    DENIED_EXACT.contains(&name)
        || DENIED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || DENIED_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || name == "API_KEY"
        || name == "TOKEN"
}

fn valid_mcp_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

/// Validate a payload `command` array: bounded, absolute entry point, never a
/// shell, never a command-string flag, never shell metacharacter semantics.
pub fn validate_mcp_command(command: &[String]) -> Result<(), McpInjectionError> {
    if command.is_empty() || command.len() > MCP_MAX_COMMAND_ITEMS {
        return Err(McpInjectionError::InvalidCommand);
    }
    for (index, item) in command.iter().enumerate() {
        // `argv[0]` is validated as an absolute path below, not as a flag (its
        // path may legitimately start with `/c...` or `/e...`).
        if !valid_mcp_text(item, MCP_MAX_COMMAND_ITEM_BYTES)
            || (index > 0 && rejected_command_flag(item))
            || MCP_SHELL_METACHARACTERS
                .iter()
                .any(|marker| item.contains(marker))
        {
            return Err(McpInjectionError::InvalidCommand);
        }
        if index == 0 {
            let path = Path::new(item);
            // `env -i` parses every leading `NAME=VALUE` operand (even one
            // starting with `/`) as an environment assignment, and options
            // start with `-`. The command entry must be an unambiguous
            // normalized absolute path with no `=` and no leading `-`, so it
            // can never inject env assignments, spoof the CLOWDER markers or
            // bypass the entry-point blacklist.
            if item.contains('=')
                || item.starts_with('-')
                || !path.is_absolute()
                || !normalized_absolute_entry(item)
                || path.file_name().is_none()
                || rejected_entry_path(path)
            {
                return Err(McpInjectionError::InvalidCommand);
            }
        }
    }
    Ok(())
}

/// Validate a payload `env` object against the MCP environment policy.
pub fn validate_mcp_env(
    env: &Map<String, Value>,
) -> Result<Vec<(String, String)>, McpInjectionError> {
    if env.len() > MCP_MAX_ENV_ENTRIES {
        return Err(McpInjectionError::EnvPolicyDenied);
    }
    let mut entries = Vec::with_capacity(env.len());
    for (name, value) in env {
        if !valid_mcp_env_name(name) || mcp_env_name_denied(name) {
            return Err(McpInjectionError::EnvPolicyDenied);
        }
        let Value::String(value) = value else {
            return Err(McpInjectionError::EnvPolicyDenied);
        };
        if value.len() > MCP_MAX_ENV_VALUE_BYTES
            || value
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\t'))
        {
            return Err(McpInjectionError::EnvPolicyDenied);
        }
        entries.push((name.clone(), value.clone()));
    }
    entries.sort();
    Ok(entries)
}

/// Locate the `env` wrapper used for `env -i`. Checked, not searched, so a
/// polluted `PATH` cannot substitute another binary.
pub fn mcp_env_wrapper_path() -> Option<PathBuf> {
    ["/usr/bin/env", "/bin/env"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| executable_present(path))
}

fn build_mcp_launch_plan(
    injection: &McpInjection,
    context: &McpLaunchContext,
) -> Result<McpLocalLaunchPlan, McpInjectionError> {
    if !injection.is_valid_server_id() {
        return Err(McpInjectionError::InvalidCommand);
    }
    if injection.transport_kind != MCP_TRANSPORT_LOCAL {
        return Err(McpInjectionError::UnsupportedTransport);
    }
    let Value::Object(payload) = &injection.opaque_payload else {
        return Err(McpInjectionError::InvalidCommand);
    };
    const ALLOWED_KEYS: &[&str] = &["command", "env", "startup_timeout_ms"];
    if payload
        .keys()
        .any(|key| !ALLOWED_KEYS.contains(&key.as_str()))
    {
        return Err(McpInjectionError::InvalidCommand);
    }
    let Some(command_value) = payload.get("command") else {
        return Err(McpInjectionError::InvalidCommand);
    };
    let Some(command) = command_value.as_array() else {
        return Err(McpInjectionError::InvalidCommand);
    };
    let mut argv = Vec::with_capacity(command.len());
    for item in command {
        let Some(item) = item.as_str() else {
            return Err(McpInjectionError::InvalidCommand);
        };
        argv.push(item.to_owned());
    }
    validate_mcp_command(&argv)?;
    let mut env = match payload.get("env") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(env)) => validate_mcp_env(env)?,
        Some(_) => return Err(McpInjectionError::EnvPolicyDenied),
    };
    let startup_timeout_ms = match payload.get("startup_timeout_ms") {
        None | Some(Value::Null) => MCP_DEFAULT_STARTUP_TIMEOUT_MS,
        Some(Value::Number(number)) => {
            let Some(value) = number.as_u64() else {
                return Err(McpInjectionError::InvalidCommand);
            };
            if (MCP_MIN_STARTUP_TIMEOUT_MS..=MCP_MAX_STARTUP_TIMEOUT_MS).contains(&value) {
                value
            } else {
                return Err(McpInjectionError::InvalidCommand);
            }
        }
        Some(_) => return Err(McpInjectionError::InvalidCommand),
    };
    if !context.env_wrapper.is_absolute() || !executable_present(&context.env_wrapper) {
        return Err(McpInjectionError::WrapperUnavailable);
    }
    if !context.scratch_dir.is_absolute() {
        return Err(McpInjectionError::WrapperUnavailable);
    }
    if context.canonical_location.is_empty()
        || context.canonical_location.chars().any(char::is_control)
    {
        return Err(McpInjectionError::InvalidCommand);
    }
    let mut command = Vec::with_capacity(env.len() + argv.len() + 12);
    command.push(context.env_wrapper.to_string_lossy().into_owned());
    command.push("-i".to_owned());
    // `--` ends `env` option parsing as defense in depth; the primary guard is
    // that `validate_mcp_command` already rejected `=` in `command[0]`.
    command.push("--".to_owned());
    // Payload env first, then launcher-owned values and attribution markers
    // last, so a payload assignment can never override the launcher's `PATH`,
    // `HOME`, `TMPDIR`, `LANG` or `CLOWDER_MCP_*` markers (`CLOWDER_` names are
    // also denied by `mcp_env_name_denied`).
    for (name, value) in env.drain(..) {
        command.push(format!("{name}={value}"));
    }
    let fixed = [
        (
            "PATH".to_owned(),
            context.path.to_string_lossy().into_owned(),
        ),
        (
            "HOME".to_owned(),
            context.scratch_dir.to_string_lossy().into_owned(),
        ),
        (
            "TMPDIR".to_owned(),
            context.scratch_dir.to_string_lossy().into_owned(),
        ),
        ("LANG".to_owned(), "C.UTF-8".to_owned()),
        (
            MCP_MARKER_INSTANCE_ENV.to_owned(),
            context.instance_id.clone(),
        ),
        (
            MCP_MARKER_LOCATION_ENV.to_owned(),
            mcp_location_marker(&context.canonical_location),
        ),
        (
            MCP_MARKER_SERVER_ENV.to_owned(),
            injection.server_id.clone(),
        ),
    ];
    for (name, value) in fixed {
        command.push(format!("{name}={value}"));
    }
    command.extend(argv);
    Ok(McpLocalLaunchPlan {
        server_id: injection.server_id.clone(),
        command,
        startup_timeout_ms,
    })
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
    /// Whether this adapter can execute a delegated child turn. This bit is
    /// intentionally excluded from `TargetCapabilityProjection`; target views,
    /// target responses, submit ACKs and sync status carry it as a separate
    /// wire field. Defaults to fail-closed `false`.
    pub supports_delegation: bool,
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
            supports_delegation: self.supports_delegation && session.supports_delegation,
        }
        .sanitized()
    }
}

/// Project a confirmed capability matrix onto the protocol-v1 tri-state DTO.
///
/// `source` records where the evidence came from: `Probe` for the live
/// instance probe returned by `probe_directory`, `AdapterProjection` for
/// session-level re-confirmation returned by `create_session` /
/// `adopt_session`. Consumers that have no confirmed record project
/// `TargetCapabilityProjection::blocked` with source `unknown`.
///
/// Config options that would breach a protocol limit fold
/// `supports_config_options` to `blocked` with an empty list instead of
/// publishing a truncated catalog.
pub fn project_capabilities(
    tool: &str,
    instance_id: &str,
    connection_generation: u64,
    capabilities: &AdapterCapabilities,
    source: CapabilitySource,
) -> TargetCapabilityProjection {
    let entry = |confirmed: bool| CapabilityEntry::confirmed(confirmed, source);
    let (supports_config_options, config_options) = if !capabilities.supports_config_options {
        (entry(false), Vec::new())
    } else {
        match project_config_options(&capabilities.config_options) {
            Some(options) => (entry(true), options),
            None => (CapabilityEntry::BLOCKED, Vec::new()),
        }
    };
    TargetCapabilityProjection {
        tool: tool.to_owned(),
        instance_id: instance_id.to_owned(),
        connection_generation,
        interactions: InteractionCapabilityEntries {
            permission: entry(
                capabilities
                    .interactions
                    .iter()
                    .any(|kind| kind == "permission"),
            ),
            question: entry(
                capabilities
                    .interactions
                    .iter()
                    .any(|kind| kind == "question"),
            ),
        },
        supports_interrupt: entry(capabilities.supports_interrupt),
        supports_history_replay: entry(capabilities.supports_history_replay),
        supports_permission_reject_message: entry(capabilities.supports_permission_reject_message),
        supports_steer: entry(capabilities.supports_steer),
        supports_tool_injection: entry(capabilities.supports_tool_injection),
        supports_config_options,
        config_options,
    }
}

fn projected_string_valid(value: &str, max_chars: usize) -> bool {
    !value.is_empty()
        && value.chars().count() <= max_chars
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn project_config_options(options: &[ConfigOptionSpec]) -> Option<Vec<ConfigOptionProjection>> {
    if options.len() > MAX_CONFIG_OPTIONS {
        return None;
    }
    let mut seen_ids = HashSet::new();
    let mut projected = Vec::with_capacity(options.len());
    for option in options {
        if !projected_string_valid(&option.id, MAX_CAPABILITY_STRING_CHARS)
            || !seen_ids.insert(option.id.as_str())
            || !projected_string_valid(&option.label, MAX_CONFIG_OPTION_LABEL_CHARS)
            || !projected_string_valid(&option.kind, MAX_CAPABILITY_STRING_CHARS)
            || option.choices.len() > MAX_CONFIG_OPTION_CHOICES
            || option
                .current_value
                .as_deref()
                .is_some_and(|value| !projected_string_valid(value, MAX_CONFIG_VALUE_CHARS))
        {
            return None;
        }
        let mut seen_values = HashSet::new();
        let mut choices = Vec::with_capacity(option.choices.len());
        for choice in &option.choices {
            let description = choice.description.clone().unwrap_or_default();
            if !projected_string_valid(&choice.value, MAX_CAPABILITY_STRING_CHARS)
                || !seen_values.insert(choice.value.as_str())
                || !projected_string_valid(&choice.label, MAX_CAPABILITY_STRING_CHARS)
                || description.chars().count() > MAX_CONFIG_OPTION_DESCRIPTION_CHARS
                || description.trim() != description
                || description.chars().any(char::is_control)
            {
                return None;
            }
            choices.push(ConfigOptionChoiceProjection {
                value: choice.value.clone(),
                label: choice.label.clone(),
                description,
            });
        }
        projected.push(ConfigOptionProjection {
            id: option.id.clone(),
            label: option.label.clone(),
            kind: option.kind.clone(),
            current_value: option.current_value.clone(),
            choices,
            // Daemon adapters project their own declarative catalogs; no
            // adapter forwards a native option wire in #92.
            source: ConfigOptionSource::AdapterProjection,
        });
    }
    Some(projected)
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
    /// Server-assigned `connection_generation` of the active handshake, when
    /// the Server announced one. Projections are only emitted while known.
    server_generation: Option<u64>,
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

    /// Server-assigned connection generation of the active handshake, if any.
    pub fn server_generation(&self) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .server_generation
    }

    /// Record the Server-assigned connection generation announced for the
    /// active handshake. `None` means the Server did not announce one.
    pub fn set_server_generation(&self, generation: Option<u64>) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .server_generation = generation.filter(|value| *value > 0);
    }

    /// Activate a new connection generation and clear all capabilities cached
    /// for previous generations.
    pub fn activate_generation(&self, generation: u64) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active_generation = generation;
        state.server_generation = None;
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
            state.server_generation = None;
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
    pub bot_memory: Option<clowder_protocol::BotMemory>,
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
#[derive(Clone, PartialEq, Eq)]
pub struct TurnRequest {
    /// Snapshot metadata only. Never append it to the input or grant permissions.
    pub bot_prompt: Option<String>,
    /// Exact input to send and use for history reconciliation, already encoded.
    pub text: String,
    pub model: ModelSelection,
    /// Explicit per-turn reasoning/effort label (derived from explicit option
    /// or non-`"default"` variant).
    pub effort: Option<String>,
    /// Per-turn configuration option overrides preserved verbatim through
    /// `ChatService`.
    pub config_options: Vec<ConfigOptionOverride>,
}

impl std::fmt::Debug for TurnRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnRequest").finish_non_exhaustive()
    }
}

/// Streaming active turn returned by `AgentAdapter::open_turn`.
pub trait AdapterTurn: Send {
    fn native_session_id(&self) -> &str;
    fn turn_handle(&self) -> &NativeTurnHandle;
    fn next_event(&mut self) -> AdapterFuture<'_, Result<Option<AdapterEvent>, AdapterError>>;
    fn terminal(&self) -> Option<&TurnStatus>;
    fn finish(self: Box<Self>, incomplete_reason: Option<String>) -> TurnResult;
}

/// Session request routed by the Daemon's verified delegation path.
/// The wrapper keeps the source separate from the public model selection
/// and cannot be constructed from a caller-supplied request.
///
/// ```compile_fail
/// use clowder_daemon::adapter::{DelegationSessionRequest, SessionCreateRequest};
/// fn forge(request: SessionCreateRequest) {
///     let _ = DelegationSessionRequest(request);
/// }
/// ```
pub struct DelegationSessionRequest<T>(pub(crate) T);

/// Tool-neutral Daemon Agent Adapter contract.
///
/// All upstream protocol details (HTTP/SSE, JSON-RPC stdio, ACP), native IDs,
/// stderr handling, and child process cleanup stay behind this trait.
pub trait AgentAdapter: Send + Sync {
    fn bot_memory(&self) -> Option<&clowder_protocol::BotMemory> {
        None
    }

    /// Only a successful, current directory probe may publish this proof.
    fn bot_memory_proof<'a>(&'a self, _def: &'a InstanceDef) -> AdapterFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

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

    /// Adapters whose catalog semantics are the same for delegation and
    /// direct chat can keep their existing session implementations.
    fn create_delegation_session<'a>(
        &'a self,
        request: DelegationSessionRequest<SessionCreateRequest>,
    ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
        self.create_session(request.0)
    }

    /// Re-verify a persisted child binding using the adapter's delegation rules.
    fn adopt_delegation_session<'a>(
        &'a self,
        request: DelegationSessionRequest<SessionAdoptRequest>,
    ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
        self.adopt_session(request.0)
    }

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

    /// Opt in only if every chat launch for this instance consumes Bot context.
    fn supports_bot_prompt(&self, _def: &InstanceDef) -> bool {
        false
    }

    /// Opt in only if the factory verifies the proof on every fresh launch.
    fn supports_bot_memory(&self, _def: &InstanceDef) -> bool {
        false
    }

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

    /// Wait for background cleanup owned by this tool (for example a
    /// cancelled launch's isolated-home process sweep) and surface residual or
    /// failure summaries. Tools without asynchronous cleanup complete
    /// immediately.
    fn flush_pending_cleanups(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async {})
    }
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

    /// Default production registry containing the built-in OpenCode v2,
    /// Codex app-server, and Hermes ACP adapters. `CodexStubFactory` and
    /// `HermesStubFactory` are retained historical names, but they are real
    /// production factories that check executable availability and launch the
    /// actual adapters; instances configured for them probe real tool output.
    pub fn with_builtin_tools() -> Self {
        let mut registry = Self::with_default_opencode();
        registry.register(Arc::new(crate::codex::CodexStubFactory));
        registry.register(Arc::new(crate::acp::HermesStubFactory));
        registry
    }

    /// Registry containing only the built-in OpenCode v2 adapter.
    pub fn with_default_opencode() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(crate::opencode::OpenCodeAdapterFactory));
        registry
    }

    /// Register or replace a factory by its `tool_id()`. Returns `false` and
    /// registers nothing when a known tool's factory label disagrees with the
    /// shared `(tool, tool_label)` table (fail closed; the tool stays
    /// unavailable instead of being projected under a wrong label).
    pub fn register(&mut self, factory: Arc<dyn AdapterFactory>) -> bool {
        if !factory_label_matches_table(factory.as_ref()) {
            return false;
        }
        self.factories.insert(factory.tool_id().to_owned(), factory);
        true
    }

    pub fn get(&self, tool_id: &str) -> Option<Arc<dyn AdapterFactory>> {
        self.factories.get(tool_id).cloned()
    }

    /// Label from the shared `(tool, tool_label)` table. Only a tool outside
    /// the table (custom test seam) falls back to its factory label.
    pub fn tool_label(&self, tool_id: &str) -> String {
        clowder_protocol::tool_label(tool_id)
            .map(str::to_owned)
            .or_else(|| {
                self.factories
                    .get(tool_id)
                    .map(|factory| factory.tool_label().to_owned())
            })
            .unwrap_or_else(|| tool_id.to_owned())
    }
}

/// True when `factory`'s label matches the shared `(tool, tool_label)` table.
/// A custom tool id outside the table (Daemon test seams only; production
/// catalogs reject unknown tools) is accepted by its own factory label.
pub fn factory_label_matches_table(factory: &dyn AdapterFactory) -> bool {
    clowder_protocol::tool_label(factory.tool_id())
        .is_none_or(|label| label == factory.tool_label())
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

/// Async/sync cleanup completion handle shared by launch guards, adapters and
/// request/connection scopes. Exactly one completion is recorded and every
/// waiter observes the same terminal outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupOutcome {
    pub context: &'static str,
    pub residual: usize,
    pub failed: bool,
}

impl CleanupOutcome {
    pub fn ok(context: &'static str) -> Self {
        Self {
            context,
            residual: 0,
            failed: false,
        }
    }

    pub fn failed(context: &'static str) -> Self {
        Self {
            context,
            residual: 0,
            failed: true,
        }
    }
}

type CleanupJob = Box<dyn FnOnce(&tokio::runtime::Runtime) + Send>;

/// Reserve a single-use cleanup worker *before* acquiring a child or
/// home. Launch fails if either resource is unavailable. No thread
/// creation, runtime construction or shared queue is needed on Drop.
#[derive(Clone)]
pub(crate) struct CleanupWorker(std::sync::mpsc::SyncSender<CleanupJob>);

impl CleanupWorker {
    pub(crate) async fn reserve() -> Result<Self, AdapterError> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<CleanupJob>(1);
        let (ready, wait) = tokio::sync::oneshot::channel();
        let unavailable = || AdapterError::StartFailed("cleanup worker unavailable".into());
        std::thread::Builder::new()
            .name("clowder-cleanup".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                if ready.send(()).is_ok()
                    && let Ok(job) = rx.recv()
                {
                    job(&runtime);
                }
            })
            .map_err(|_| unavailable())?;
        wait.await.map_err(|_| unavailable())?;
        Ok(Self(tx))
    }

    pub(crate) fn submit(&self, job: impl FnOnce(&tokio::runtime::Runtime) + Send + 'static) {
        // The launch guard transfers this single submission right to
        // the adapter only after a successful handshake.
        self.0
            .try_send(Box::new(job))
            .expect("unique cleanup owner");
    }
}

pub struct CleanupHandle {
    done: AtomicBool,
    outcome: Mutex<Option<CleanupOutcome>>,
    notify: tokio::sync::Notify,
    done_cv: Condvar,
}

impl std::fmt::Debug for CleanupHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CleanupHandle")
            .field("done", &self.done.load(Ordering::SeqCst))
            .finish()
    }
}

impl CleanupHandle {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            outcome: Mutex::new(None),
            notify: tokio::sync::Notify::new(),
            done_cv: Condvar::new(),
        })
    }

    /// Publish the terminal outcome before flipping `done`, so a waiter that
    /// observes completion always sees the real result instead of a fallback
    /// diagnostic.
    pub fn complete(&self, outcome: CleanupOutcome) {
        {
            let mut slot = self
                .outcome
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot.is_some() {
                return;
            }
            *slot = Some(outcome);
            self.done.store(true, Ordering::SeqCst);
        }
        self.notify.notify_waiters();
        self.done_cv.notify_all();
    }

    pub fn complete_if_pending(&self, outcome: CleanupOutcome) {
        if self.done.load(Ordering::SeqCst) {
            return;
        }
        self.complete(outcome);
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    pub fn outcome_now(&self) -> Option<CleanupOutcome> {
        self.outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub async fn wait(&self) -> CleanupOutcome {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(outcome) = self.outcome_now() {
                return outcome;
            }
            notified.await;
        }
    }

    /// Blocking wait for dedicated cleanup/owner threads or bounded sync
    /// teardown paths; never called from a cancelled probe runtime future.
    pub fn wait_blocking(&self) -> CleanupOutcome {
        let mut slot = self
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(outcome) = slot.clone() {
                return outcome;
            }
            slot = self
                .done_cv
                .wait(slot)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

/// Owner-scoped set of cleanup handles. Waiting only covers handles registered
/// into this scope (one probe request or one daemon connection), never
/// unrelated chat cleanups or cleanups registered later by other owners.
#[derive(Default)]
pub struct CleanupScope {
    handles: Mutex<Vec<Arc<CleanupHandle>>>,
}

impl std::fmt::Debug for CleanupScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CleanupScope")
            .field("active", &self.pending_count())
            .finish()
    }
}

impl CleanupScope {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn register(&self, handle: Arc<CleanupHandle>) {
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        handles.retain(|entry| !entry.is_done());
        if !handles.iter().any(|entry| Arc::ptr_eq(entry, &handle)) {
            handles.push(handle);
        }
    }

    pub fn pending_count(&self) -> usize {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|entry| !entry.is_done())
            .count()
    }

    pub fn record_count(&self) -> usize {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Await and remove the handles that were registered when this wait
    /// started. Handles registered afterwards belong to a later owner and are
    /// deliberately left in the scope instead of extending this wait.
    pub async fn wait_all(&self) -> Vec<CleanupOutcome> {
        let snapshot: Vec<Arc<CleanupHandle>> = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut outcomes = Vec::with_capacity(snapshot.len());
        for handle in &snapshot {
            outcomes.push(handle.wait().await);
        }
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        handles.retain(|entry| {
            !snapshot.iter().any(|waited| Arc::ptr_eq(waited, entry)) || !entry.is_done()
        });
        outcomes
    }
}

#[derive(Clone)]
pub struct CleanupContext {
    pub request: Arc<CleanupScope>,
    pub connection: Arc<CleanupScope>,
}

impl CleanupContext {
    pub fn register(&self, handle: Arc<CleanupHandle>) {
        self.request.register(Arc::clone(&handle));
        self.connection.register(handle);
    }
}

tokio::task_local! {
    static CLEANUP_CONTEXT: CleanupContext;
}

/// Run one probe request under its own and the connection's cleanup scopes.
pub async fn with_cleanup_context<F: Future>(context: CleanupContext, future: F) -> F::Output {
    CLEANUP_CONTEXT.scope(context, future).await
}

/// Register a cleanup handle with the active request/connection scopes (if
/// called from a scoped probe). Outside a probe the handle stays solely with
/// its creator/background thread and never enters a process-wide pending list.
pub fn register_cleanup(handle: Arc<CleanupHandle>) {
    let _ = CLEANUP_CONTEXT.try_with(|context| {
        context.register(handle);
    });
}

/// Capture the active request/connection cleanup context while the scoped
/// launch future is being polled, so a Drop guard can still register its own
/// cleanup handle even when the future is dropped outside a poll.
pub fn current_cleanup_context() -> Option<CleanupContext> {
    CLEANUP_CONTEXT.try_with(Clone::clone).ok()
}

/// Bounded stdout stderr diagnostics are printed directly; no process-wide
/// unbounded table of completed cleanups is kept.
pub fn report_cleanup_outcomes(outcomes: &[CleanupOutcome]) {
    for outcome in outcomes {
        if outcome.residual > 0 || outcome.failed {
            eprintln!(
                "后台清理汇总未收敛：{} 残留 {} 项，失败={}。",
                outcome.context, outcome.residual, outcome.failed
            );
        }
    }
}

/// Bounded asynchronous write policy for managed stdio children.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdioWritePolicy {
    /// One pending target-probe frame: the 250 ms budget covers queue wait
    /// and pipe writes. Cancellation before any byte is written is safe and
    /// leaves the child reusable; a partial or blocked write fails closed and
    /// kills the child.
    Probe,
    /// Normal chat/execution write: queued on the same single writer boundary
    /// under the caller's request/turn deadline (no short probe budget).
    /// Cancellation before any byte is written is safe; cancellation after a
    /// partial write is an explicit fail-closed connection teardown instead of
    /// leaving a truncated JSON frame on a reusable pipe.
    Chat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdioWriteErrorKind {
    Closed,
    CancelledBeforeWrite,
    CancelledAfterPartial,
    TimedOut,
    WriteFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdioWriteError {
    kind: StdioWriteErrorKind,
}

impl StdioWriteError {
    fn new(kind: StdioWriteErrorKind) -> Self {
        Self { kind }
    }

    pub fn kind(&self) -> StdioWriteErrorKind {
        self.kind
    }
}

impl std::fmt::Display for StdioWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self.kind {
            StdioWriteErrorKind::Closed => "stdio process is closed",
            StdioWriteErrorKind::CancelledBeforeWrite => "stdio write cancelled before any byte",
            StdioWriteErrorKind::CancelledAfterPartial => {
                "stdio write cancelled after partial bytes; connection must stop"
            }
            StdioWriteErrorKind::TimedOut => "stdio write timed out or blocked",
            StdioWriteErrorKind::WriteFailed => "stdio write failed",
        };
        f.write_str(text)
    }
}

impl std::error::Error for StdioWriteError {}

/// Upper bound for one probe stdin frame write, including queue wait.
const STDIN_WRITE_TIMEOUT: Duration = Duration::from_millis(250);
const STDIO_WRITE_QUEUE_CAPACITY: usize = 32;
const STDIO_ACTOR_POLL_SLICE: Duration = Duration::from_millis(4);
const STDIO_WRITE_POLL_SLICE: Duration = Duration::from_millis(5);

/// Command-path-scoped failure injection: only the explicitly configured
/// executable path gets the non-blocking setup failure, so concurrent tests
/// and unrelated launches keep their normal conditions.
static FAIL_STDIN_NONBLOCK_COMMANDS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn canonical_command_program(program: &Path) -> PathBuf {
    std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf())
}

/// Test-only seam: force non-blocking stdin setup to fail only for launches of
/// this exact command path.
#[doc(hidden)]
pub fn configure_stdin_nonblock_failure_for_test(binary: &Path, fail: bool) {
    let key = canonical_command_program(binary);
    let mut entries = FAIL_STDIN_NONBLOCK_COMMANDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    entries.retain(|entry| entry != &key);
    if fail {
        entries.push(key);
    }
}

fn stdin_nonblock_failure_configured(cmd: &Command) -> bool {
    let program = canonical_command_program(Path::new(cmd.get_program()));
    FAIL_STDIN_NONBLOCK_COMMANDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&program)
}

/// Ownership is sampled at the signal site, independent of lifecycle state.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct ManagedSignal {
    pub target: i32,
    pub owned: bool,
}

#[doc(hidden)]
pub struct SignalAudit(Arc<Mutex<Vec<ManagedSignal>>>);
type AuditObserver = std::sync::Weak<Mutex<Vec<ManagedSignal>>>;
static PROCESS_SIGNAL_AUDIT: Mutex<Vec<AuditObserver>> = Mutex::new(Vec::new());

#[doc(hidden)]
pub fn begin_process_signal_audit_for_test() -> SignalAudit {
    let audit = SignalAudit(Arc::default());
    let mut observers = PROCESS_SIGNAL_AUDIT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    observers.retain(|entry| entry.strong_count() > 0);
    observers.push(Arc::downgrade(&audit.0));
    audit
}
#[doc(hidden)]
pub fn take_process_signal_audit_for_test(audit: SignalAudit) -> Vec<ManagedSignal> {
    audit.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn audit_managed_signal(target: i32) {
    let mut observers = PROCESS_SIGNAL_AUDIT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if observers.is_empty() {
        return;
    }
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            target.unsigned_abs(),
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    observers.retain(|entry| {
        let Some(observer) = entry.upgrade() else {
            return false;
        };
        observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ManagedSignal {
                target,
                owned: rc == 0,
            });
        true
    });
}

/// Observe exit without releasing the PID. Only the child owner may
/// sweep the group, finish temporary resource cleanup and finally reap.
fn child_exited(pid: u32, blocking: bool) -> std::io::Result<bool> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid fills the supplied siginfo and does not reap the child.
    loop {
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT | if blocking { 0 } else { libc::WNOHANG },
            )
        };
        if result == 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    // SAFETY: waitid succeeded and the buffer was zero-initialized.
    Ok(unsafe { info.assume_init().si_pid() } != 0)
}

pub(crate) fn try_reap_group(
    child: &mut Child,
    group: bool,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    try_reap_with_cleanup(child, group, &mut None)
}

fn try_reap_with_cleanup(
    child: &mut Child,
    group: bool,
    cleanup: &mut Option<Box<dyn FnOnce() + Send>>,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let pid = child.id();
    if !child_exited(pid, false)? {
        return Ok(None);
    }
    if group {
        let target = -(pid as i32);
        audit_managed_signal(target);
        unsafe {
            libc::kill(target, libc::SIGKILL);
        }
    }
    if let Some(cleanup) = cleanup.take() {
        cleanup();
    }
    child.wait().map(Some)
}

/// Default bound for a single `write_stdin` call when no explicit timeout is
/// supplied. A child that stops reading stdin can never stall callers forever.
pub const DEFAULT_STDIN_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Managed stdio child process with process-group isolation, bounded stderr
/// draining, ordered `stdin -> SIGTERM -> SIGKILL` shutdown, and drop-time
/// leak protection.
///
/// Designed for non-OpenCode stdio adapters (Codex App Server, ACP tools such
/// as Hermes) without requiring `tokio/process`. Stdin writes are nonblocking
/// with a bounded timeout and self-wake pipe so a child that stops reading
/// stdin cannot stall `pid()`, `has_exited()`, shutdown, or drop paths.
pub struct BoundedStdioProcess {
    pid: u32,
    writer: std::sync::OnceLock<Arc<ProcessInner>>,
    stdin_closed: Arc<AtomicBool>,
    orphaned: AtomicBool,
    #[cfg(unix)]
    wake_read: OwnedFd,
    #[cfg(unix)]
    wake_write: OwnedFd,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    lifecycle: Arc<Mutex<LifecycleSlot>>,
    policy: StdioShutdownPolicy,
}

struct ManagedLifecycleInner {
    before_reap: Option<Box<dyn FnOnce() + Send>>,
    child: Child,
    stdout: Option<ChildStdout>,
    process_group: bool,
    start_time_ticks: Option<u64>,
}

/// Exclusive ownership of the child lifecycle object. `Owned` is the only
/// state that may perform reclamation; `Reclaiming` marks the lease currently
/// running on another thread/task; `Reaped` is terminal only after a verified
/// `wait` confirmed the child was reaped; `IdentityLost` is terminal after an
/// `ECHILD` where the process is confirmed gone or no longer our child so we
/// never signal a reused PID/PGID.
enum LifecycleSlot {
    Owned(ManagedLifecycleInner),
    Reclaiming,
    Reaped,
    IdentityLost,
}

/// Classification of one reclamation attempt. Callers must only publish
/// stopped/shutdown-done and delete controlled directories for confirmed
/// reclamation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReclaimStatus {
    /// Normal bounded shutdown confirmed the child exited and was reaped.
    Reclaimed,
    /// The graceful task failed/panicked (JoinError) or hit a wait error, but
    /// ownership was retained and verified fallback reclamation reaped it.
    ReclaimedAfterFailure,
    /// Reclamation failed; ownership remains retained for a later retry and
    /// callers must treat reclamation as unconfirmed.
    Failed,
    /// Another path currently owns reclamation or no attempt was possible;
    /// callers must treat reclamation as unconfirmed.
    Incomplete,
    /// `wait` returned `ECHILD` and the OS process table confirmed our child
    /// identity no longer exists (already reaped externally or PID reused).
    /// Callers must never signal the old numeric PID/PGID again, nor treat
    /// this as a confirmed self-reap.
    IdentityLost,
}

impl ReclaimStatus {
    pub(crate) fn is_reclaimed(self) -> bool {
        matches!(self, Self::Reclaimed | Self::ReclaimedAfterFailure)
    }

    pub(crate) fn is_identity_lost(self) -> bool {
        matches!(self, Self::IdentityLost)
    }

    pub(crate) fn is_terminal(self) -> bool {
        self.is_reclaimed() || self.is_identity_lost()
    }
}

/// RAII lease for the lifecycle object. Dropping an unconfirmed lease restores
/// `Owned` so a panic/JoinError/wait error never loses the ability to reap.
struct ReclaimLease {
    slot: Arc<Mutex<LifecycleSlot>>,
    inner: Option<ManagedLifecycleInner>,
}

impl ReclaimLease {
    fn new(slot: Arc<Mutex<LifecycleSlot>>, inner: ManagedLifecycleInner) -> Self {
        Self {
            slot,
            inner: Some(inner),
        }
    }

    fn mark_reaped(mut self) {
        self.inner.take();
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = LifecycleSlot::Reaped;
    }

    fn mark_identity_lost(mut self) {
        self.inner.take();
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = LifecycleSlot::IdentityLost;
    }
}

impl Drop for ReclaimLease {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            let mut slot = self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = LifecycleSlot::Owned(inner);
        }
    }
}

fn take_owned_lifecycle(
    slot: &Arc<Mutex<LifecycleSlot>>,
) -> Result<Option<ReclaimLease>, ReclaimStatus> {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match std::mem::replace(&mut *guard, LifecycleSlot::Reclaiming) {
        LifecycleSlot::Owned(inner) => Ok(Some(ReclaimLease::new(Arc::clone(slot), inner))),
        LifecycleSlot::Reclaiming => {
            *guard = LifecycleSlot::Reclaiming;
            Err(ReclaimStatus::Incomplete)
        }
        LifecycleSlot::Reaped => {
            *guard = LifecycleSlot::Reaped;
            Ok(None)
        }
        LifecycleSlot::IdentityLost => {
            *guard = LifecycleSlot::IdentityLost;
            Err(ReclaimStatus::IdentityLost)
        }
    }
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

#[cfg(unix)]
fn create_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds: [libc::c_int; 2] = [-1, -1];
    #[cfg(target_os = "linux")]
    {
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let close_both = || {
            for raw in fds {
                if raw >= 0 {
                    unsafe {
                        libc::close(raw);
                    }
                }
            }
        };
        for fd in fds {
            let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if fd_flags < 0
                || unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0
            {
                let err = std::io::Error::last_os_error();
                close_both();
                return Err(err);
            }
            let status_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if status_flags < 0
                || unsafe { libc::fcntl(fd, libc::F_SETFL, status_flags | libc::O_NONBLOCK) } < 0
            {
                let err = std::io::Error::last_os_error();
                close_both();
                return Err(err);
            }
        }
    }
    // Both ends are created atomically/configured with O_CLOEXEC above so the
    // wake pipe is never leaked into any child process.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[cfg(unix)]
fn set_stdin_nonblocking(stdin: &ChildStdin) -> std::io::Result<()> {
    let fd = stdin.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn stdin_closed_error(message: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, message)
}

fn stdin_timeout_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "stdin write timed out")
}

fn empty_shutdown_report() -> ProcessShutdownReport {
    ProcessShutdownReport {
        pid: None,
        exited_cleanly_after_eof: false,
        escalated_to_sigterm: false,
        escalated_to_sigkill: false,
        elapsed: Duration::ZERO,
    }
}

pub(crate) struct StdioSpawnFailure {
    pub(crate) identity_lost: bool,
    pub(crate) error: AdapterError,
    /// Process ownership retained when post-spawn configuration/thread
    /// creation failed without confirmed reclamation. Callers must hand this
    /// to a retryable rollback owner before deleting any session directory.
    pub(crate) retained: Option<Arc<BoundedStdioProcess>>,
}

impl StdioSpawnFailure {
    fn confirmed(error: AdapterError) -> Self {
        Self {
            error,
            retained: None,
            identity_lost: false,
        }
    }

    fn retained(error: AdapterError, process: Arc<BoundedStdioProcess>) -> Self {
        Self {
            error,
            retained: Some(process),
            identity_lost: false,
        }
    }

    pub(crate) fn confirmed_for(error: AdapterError) -> Self {
        Self::confirmed(error)
    }

    pub(crate) fn retained_for(error: AdapterError, process: Arc<BoundedStdioProcess>) -> Self {
        Self::retained(error, process)
    }
}

struct OrphanedStdioEntry {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    lifecycle: Arc<Mutex<LifecycleSlot>>,
    _keep_alive: Option<Arc<BoundedStdioProcess>>,
}

static ORPHANED_STDIO_PROCESSES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::VecDeque<OrphanedStdioEntry>>,
> = std::sync::OnceLock::new();

fn orphaned_stdio_processes()
-> &'static std::sync::Mutex<std::collections::VecDeque<OrphanedStdioEntry>> {
    ORPHANED_STDIO_PROCESSES
        .get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::new()))
}

static ORPHAN_FALLBACK_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

pub(crate) fn register_orphan_fallback_hook(hook: fn()) {
    let _ = ORPHAN_FALLBACK_HOOK.set(hook);
}

/// Two independent consumers each claim only one entry at a time. A blocked
/// wait cannot reserve another child's turn or silence the stop-slot hook.
fn retry_orphaned_stdio_processes() {
    let entry = orphaned_stdio_processes()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .pop_front();
    let Some(entry) = entry else { return };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        force_kill_lifecycle(
            &entry.lifecycle,
            Some(&entry.stdin),
            Instant::now(),
            ReclaimStatus::Reclaimed,
        )
        .1
    }));
    if !matches!(result, Ok(status) if status.is_terminal()) {
        orphaned_stdio_processes()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back(entry);
    }
}

const ORPHAN_WORKERS: u64 = 2;
static ORPHAN_WORKERS_STARTED: AtomicU64 = AtomicU64::new(0);

fn orphan_workers_ready() -> bool {
    ORPHAN_WORKERS_STARTED.load(Ordering::SeqCst) == ORPHAN_WORKERS
}

static ORPHAN_RECOVERY_LEASE: AtomicU64 = AtomicU64::new(0);
static ORPHAN_RECOVERY_NEXT: AtomicU64 = AtomicU64::new(1);

fn orphan_recovery_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct OrphanRetryLease {
    id: u64,
}

impl Drop for OrphanRetryLease {
    fn drop(&mut self) {
        let _ =
            ORPHAN_RECOVERY_LEASE.compare_exchange(self.id, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

fn orphan_recovery_loop() {
    loop {
        std::thread::sleep(Duration::from_millis(50));
        let _ = std::panic::catch_unwind(retry_orphaned_stdio_processes);
        if let Some(hook) = ORPHAN_FALLBACK_HOOK.get() {
            let _ = std::panic::catch_unwind(*hook);
        }
    }
}

// Called under orphan_recovery_lock. A partial start is retained on retry.
fn try_start_orphan_recovery_thread() -> bool {
    while !orphan_workers_ready() {
        if std::thread::Builder::new()
            .name("clowder-stdio-orphan".to_owned())
            .spawn(orphan_recovery_loop)
            .is_err()
        {
            return false;
        }
        ORPHAN_WORKERS_STARTED.fetch_add(1, Ordering::SeqCst);
    }
    true
}

pub(crate) fn ensure_orphan_recovery_driver() -> bool {
    if orphan_workers_ready() {
        return true;
    }
    let guard = orphan_recovery_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if orphan_workers_ready() {
        return true;
    }
    if try_start_orphan_recovery_thread() {
        return true;
    }
    drop(guard);
    schedule_orphan_recovery_retry();
    false
}

fn schedule_orphan_recovery_retry() -> bool {
    if orphan_workers_ready() {
        return true;
    }
    let _guard = orphan_recovery_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if orphan_workers_ready() {
        return true;
    }
    if ORPHAN_RECOVERY_LEASE.load(Ordering::SeqCst) != 0 {
        return true;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let id = ORPHAN_RECOVERY_NEXT.fetch_add(1, Ordering::SeqCst);
    if ORPHAN_RECOVERY_LEASE
        .compare_exchange(0, id, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return true;
    }
    let lease = OrphanRetryLease { id };
    let submitted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let task_lease = lease;
        drop(handle.spawn(async move {
            let _lease = task_lease;
            loop {
                if orphan_workers_ready() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                if ensure_orphan_recovery_driver() {
                    break;
                }
            }
        }));
    }));
    if submitted.is_err() {
        let _ = ORPHAN_RECOVERY_LEASE.compare_exchange(id, 0, Ordering::SeqCst, Ordering::SeqCst);
        false
    } else {
        true
    }
}

fn retain_orphaned_lifecycle(
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    lifecycle: Arc<Mutex<LifecycleSlot>>,
    keep_alive: Option<Arc<BoundedStdioProcess>>,
) {
    orphaned_stdio_processes()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push_back(OrphanedStdioEntry {
            stdin,
            lifecycle,
            _keep_alive: keep_alive,
        });
    let _ = ensure_orphan_recovery_driver();
}

pub(crate) fn retain_orphaned_stdio_process(process: Arc<BoundedStdioProcess>) {
    process.wake_stdin_waiters();
    process.orphaned.store(true, Ordering::SeqCst);
    let stdin = Arc::clone(&process.stdin);
    let lifecycle = Arc::clone(&process.lifecycle);
    retain_orphaned_lifecycle(stdin, lifecycle, Some(process));
}

impl BoundedStdioProcess {
    /// Configure `cmd` with piped `stdin`/`stdout`/`stderr` and Unix process
    /// group isolation (`setpgid(0, 0)`), spawn it, and start a fixed-buffer
    /// background thread to drain and discard `stderr`.
    pub fn spawn(cmd: Command, policy: StdioShutdownPolicy) -> Result<Self, AdapterError> {
        if !ensure_orphan_recovery_driver() {
            return Err(AdapterError::StartFailed(
                "shared stdio process recovery could not start".into(),
            ));
        }
        match Self::spawn_recoverable(cmd, policy) {
            Ok(process) => Ok(process),
            Err(failure) => {
                if let Some(retained) = failure.retained {
                    // Public callers have no directory/rollback context; keep
                    // the process-owned reclamation retryable rather than
                    // dropping an unconfirmed child.
                    retain_orphaned_stdio_process(retained);
                }
                Err(failure.error)
            }
        }
    }

    pub(crate) fn spawn_recoverable(
        cmd: Command,
        policy: StdioShutdownPolicy,
    ) -> Result<Self, StdioSpawnFailure> {
        Self::spawn_inner(cmd, policy)
    }

    fn spawn_inner(
        mut cmd: Command,
        policy: StdioShutdownPolicy,
    ) -> Result<Self, StdioSpawnFailure> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let process_group = configure_isolated_process_group(&mut cmd);
        #[cfg(unix)]
        let (wake_read, wake_write) = create_wake_pipe().map_err(|err| {
            StdioSpawnFailure::confirmed(AdapterError::StartFailed(format!(
                "wake pipe failed: {}",
                err.kind()
            )))
        })?;
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(StdioSpawnFailure::confirmed(AdapterError::NotInstalled));
            }
            Err(err) => {
                return Err(StdioSpawnFailure::confirmed(AdapterError::StartFailed(
                    format!("spawn failed: {}", err.kind()),
                )));
            }
        };
        let pid = child.id();
        let start_time_ticks = read_child_start_time_ticks(pid);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        #[cfg(unix)]
        if let Some(stdin_handle) = stdin.as_ref()
            && let Err(err) = set_stdin_nonblocking(stdin_handle).and_then(|()| {
                if stdin_nonblock_failure_configured(&cmd) {
                    Err(std::io::Error::other("non-blocking setup failed"))
                } else {
                    Ok(())
                }
            })
        {
            let error = AdapterError::StartFailed(format!(
                "failed to configure non-blocking stdin: {}",
                err.kind()
            ));
            // From a successful spawn onward, failure to configure/start
            // helpers must either confirm reclamation or retain ownership.
            drop(stdin);
            drop(stdout);
            kill_child_process_group(&mut child, process_group, true);
            let retained_result = child.wait();
            return match retained_result {
                Ok(_) => Err(StdioSpawnFailure::confirmed(error)),
                Err(wait_err)
                    if is_identity_lost_after_wait_error(&wait_err, pid, start_time_ticks) =>
                {
                    Err(StdioSpawnFailure {
                        error,
                        retained: None,
                        identity_lost: true,
                    })
                }
                Err(_) => {
                    let retained = Arc::new(Self {
                        pid,
                        writer: std::sync::OnceLock::new(),
                        stdin_closed: Arc::new(AtomicBool::new(true)),
                        orphaned: AtomicBool::new(false),
                        #[cfg(unix)]
                        wake_read,
                        #[cfg(unix)]
                        wake_write,
                        stdin: Arc::new(Mutex::new(None)),
                        lifecycle: Arc::new(Mutex::new(LifecycleSlot::Owned(
                            ManagedLifecycleInner {
                                before_reap: None,
                                child,
                                stdout: None,
                                process_group,
                                start_time_ticks,
                            },
                        ))),
                        policy,
                    });
                    Err(StdioSpawnFailure::retained(error, retained))
                }
            };
        }
        if let Some(stderr) = child.stderr.take()
            && let Err(err) = spawn_bounded_stderr_drain_checked(stderr)
        {
            let error =
                AdapterError::StartFailed(format!("failed to start stderr drain: {}", err.kind()));
            drop(stdin);
            drop(stdout);
            kill_child_process_group(&mut child, process_group, true);
            let retained_result = child.wait();
            return match retained_result {
                Ok(_) => Err(StdioSpawnFailure::confirmed(error)),
                Err(wait_err)
                    if is_identity_lost_after_wait_error(&wait_err, pid, start_time_ticks) =>
                {
                    Err(StdioSpawnFailure {
                        error,
                        retained: None,
                        identity_lost: true,
                    })
                }
                Err(_) => {
                    let retained = Arc::new(Self {
                        pid,
                        writer: std::sync::OnceLock::new(),
                        stdin_closed: Arc::new(AtomicBool::new(true)),
                        orphaned: AtomicBool::new(false),
                        #[cfg(unix)]
                        wake_read,
                        #[cfg(unix)]
                        wake_write,
                        stdin: Arc::new(Mutex::new(None)),
                        lifecycle: Arc::new(Mutex::new(LifecycleSlot::Owned(
                            ManagedLifecycleInner {
                                before_reap: None,
                                child,
                                stdout: None,
                                process_group,
                                start_time_ticks,
                            },
                        ))),
                        policy,
                    });
                    Err(StdioSpawnFailure::retained(error, retained))
                }
            };
        }
        Ok(Self {
            pid,
            writer: std::sync::OnceLock::new(),
            stdin_closed: Arc::new(AtomicBool::new(false)),
            orphaned: AtomicBool::new(false),
            #[cfg(unix)]
            wake_read,
            #[cfg(unix)]
            wake_write,
            stdin: Arc::new(Mutex::new(stdin)),
            lifecycle: Arc::new(Mutex::new(LifecycleSlot::Owned(ManagedLifecycleInner {
                before_reap: None,
                child,
                stdout,
                process_group,
                start_time_ticks,
            }))),
            policy,
        })
    }

    pub(crate) fn before_reap(&self, cleanup: impl FnOnce() + Send + 'static) {
        if let LifecycleSlot::Owned(inner) =
            &mut *self.lifecycle.lock().unwrap_or_else(|e| e.into_inner())
        {
            inner.before_reap = Some(Box::new(cleanup));
        }
    }
    pub fn pid(&self) -> Option<u32> {
        let guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*guard, LifecycleSlot::Owned(_)) {
            Some(self.pid)
        } else {
            None
        }
    }

    /// Wake any blocked nonblocking stdin writer so it fails closed and drops
    /// the pipe before shutdown/kill proceeds. Never holds a lock.
    fn wake_stdin_waiters(&self) {
        self.stdin_closed.store(true, Ordering::SeqCst);
        if let Some(writer) = self.writer.get() {
            writer.actor_cv.notify_all();
        }
        #[cfg(unix)]
        {
            let byte = 1u8;
            let _ =
                unsafe { libc::write(self.wake_write.as_raw_fd(), (&byte as *const u8).cast(), 1) };
        }
    }

    fn poison_stdin_locked(&self, guard: &mut Option<ChildStdin>) {
        self.stdin_closed.store(true, Ordering::SeqCst);
        drop(guard.take());
    }

    /// Write bytes to the process-owned stdin without exposing the pipe
    /// handle to callers. Shutdown can therefore always close the same handle
    /// first and preserve the EOF → SIGTERM → SIGKILL ordering.
    pub fn write_stdin(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.write_stdin_timeout(bytes, DEFAULT_STDIN_WRITE_TIMEOUT)
    }

    fn poison_if_unlocked(&self) {
        match self.stdin.try_lock() {
            Ok(mut guard) => self.poison_stdin_locked(&mut guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                self.poison_stdin_locked(&mut poisoned.into_inner())
            }
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
    }

    /// Acquire the stdin writer lock within the caller's absolute deadline.
    /// Another writer may hold the lock during a bounded nonblocking write, so
    /// queue waiters poll the wake pipe instead of blocking indefinitely on
    /// the mutex. Timing out or cancelling while queued closes the stream
    /// fail-closed so no queued/partial frame can follow a timed-out peer.
    fn lock_stdin_until<F>(
        &self,
        deadline: Instant,
        cancelled: &mut F,
    ) -> std::io::Result<std::sync::MutexGuard<'_, Option<ChildStdin>>>
    where
        F: FnMut() -> bool,
    {
        loop {
            if self.stdin_closed.load(Ordering::Acquire) {
                return Err(stdin_closed_error("stdin is closed"));
            }
            if cancelled() {
                self.wake_stdin_waiters();
                self.poison_if_unlocked();
                return Err(stdin_closed_error("stdin write cancelled"));
            }
            if Instant::now() >= deadline {
                self.wake_stdin_waiters();
                self.poison_if_unlocked();
                return Err(stdin_timeout_error());
            }
            match self.stdin.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    return Ok(poisoned.into_inner());
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        self.wake_stdin_waiters();
                        self.poison_if_unlocked();
                        return Err(stdin_timeout_error());
                    }
                    #[cfg(unix)]
                    {
                        let wait_ms = remaining.as_millis().clamp(1, 5) as libc::c_int;
                        let mut pfd = libc::pollfd {
                            fd: self.wake_read.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                        if rc < 0 {
                            let err = std::io::Error::last_os_error();
                            if err.raw_os_error() == Some(libc::EINTR) {
                                continue;
                            }
                            self.wake_stdin_waiters();
                            return Err(err);
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        std::thread::sleep(remaining.min(Duration::from_millis(5)));
                    }
                }
            }
        }
    }

    /// Write bytes to stdin while enforcing an absolute caller deadline and a
    /// cancellation predicate. The deadline covers waiting for the stdin
    /// writer lock and every syscall in the write loop; cancellation is checked
    /// before each syscall and wake-poll iteration so an in-flight request can
    /// stop without writing an expired or cancelled frame. On timeout,
    /// cancellation, or pipe error the stdin handle is dropped (poisoned) so a
    /// partial frame can never be appended to by later writes.
    pub fn write_stdin_until<F>(
        &self,
        bytes: &[u8],
        deadline: Instant,
        cancelled: F,
    ) -> std::io::Result<()>
    where
        F: FnMut() -> bool,
    {
        #[cfg(unix)]
        {
            self.write_stdin_until_ordered(bytes, deadline, cancelled, |stdin, data| {
                let fd = stdin.as_raw_fd();
                let written = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
                if written < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(written as usize)
                }
            })
        }
        #[cfg(not(unix))]
        {
            self.write_stdin_until_ordered(bytes, deadline, cancelled, |stdin, data| {
                std::io::Write::write_all(stdin, data).map(|()| data.len())
            })
        }
    }

    /// Ordered variant used by the Codex client send gate. `write_once` is
    /// called for each individual nonblocking write syscall and may sequence
    /// that single call against connection close/cancellation. It must return
    /// promptly (no pipe-writability wait inside the ordered section); waiting
    /// for POLLOUT happens in this loop outside the callback.
    pub(crate) fn write_stdin_until_ordered<F, W>(
        &self,
        bytes: &[u8],
        deadline: Instant,
        mut cancelled: F,
        mut write_once: W,
    ) -> std::io::Result<()>
    where
        F: FnMut() -> bool,
        W: FnMut(&mut ChildStdin, &[u8]) -> std::io::Result<usize>,
    {
        if self.stdin_closed.load(Ordering::Acquire) {
            return Err(stdin_closed_error("stdin is closed"));
        }
        if cancelled() {
            self.wake_stdin_waiters();
            self.poison_if_unlocked();
            return Err(stdin_closed_error("stdin write cancelled"));
        }
        if Instant::now() >= deadline {
            self.wake_stdin_waiters();
            self.poison_if_unlocked();
            return Err(stdin_timeout_error());
        }
        let mut guard = self.lock_stdin_until(deadline, &mut cancelled)?;
        if self.stdin_closed.load(Ordering::Acquire) || guard.is_none() {
            self.poison_stdin_locked(&mut guard);
            return Err(stdin_closed_error("stdin is closed"));
        }
        if cancelled() {
            self.poison_stdin_locked(&mut guard);
            return Err(stdin_closed_error("stdin write cancelled"));
        }
        if Instant::now() >= deadline {
            self.poison_stdin_locked(&mut guard);
            return Err(stdin_timeout_error());
        }
        let mut offset = 0usize;
        while offset < bytes.len() {
            if cancelled() {
                self.poison_stdin_locked(&mut guard);
                return Err(stdin_closed_error("stdin write cancelled"));
            }
            if self.stdin_closed.load(Ordering::Acquire) {
                self.poison_stdin_locked(&mut guard);
                return Err(stdin_closed_error("stdin is closed"));
            }
            if Instant::now() >= deadline {
                self.poison_stdin_locked(&mut guard);
                return Err(stdin_timeout_error());
            }
            let stdin = match guard.as_mut() {
                Some(stdin) => stdin,
                None => {
                    self.poison_stdin_locked(&mut guard);
                    return Err(stdin_closed_error("stdin is closed"));
                }
            };
            let write_result = write_once(stdin, &bytes[offset..]);
            match write_result {
                Ok(0) => {
                    self.poison_stdin_locked(&mut guard);
                    return Err(stdin_closed_error("stdin write returned zero bytes"));
                }
                Ok(written) => {
                    offset += written;
                    continue;
                }
                Err(err) => {
                    #[cfg(unix)]
                    match err.raw_os_error() {
                        Some(libc::EINTR) => continue,
                        Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => {
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() {
                                self.poison_stdin_locked(&mut guard);
                                return Err(stdin_timeout_error());
                            }
                            // Wait for pipe writability outside the ordered
                            // single-write section so close/cancel never waits
                            // for a full pipe.
                            let fd = match guard.as_ref() {
                                Some(stdin) => stdin.as_raw_fd(),
                                None => {
                                    self.poison_stdin_locked(&mut guard);
                                    return Err(stdin_closed_error("stdin is closed"));
                                }
                            };
                            let timeout_ms = remaining.as_millis().clamp(1, 5) as libc::c_int;
                            let mut pfds = [
                                libc::pollfd {
                                    fd,
                                    events: libc::POLLOUT,
                                    revents: 0,
                                },
                                libc::pollfd {
                                    fd: self.wake_read.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                            ];
                            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
                            if rc < 0 {
                                let poll_err = std::io::Error::last_os_error();
                                if poll_err.raw_os_error() == Some(libc::EINTR) {
                                    continue;
                                }
                                self.poison_stdin_locked(&mut guard);
                                return Err(poll_err);
                            }
                            if rc == 0 {
                                continue;
                            }
                            if pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
                                || self.stdin_closed.load(Ordering::Acquire)
                            {
                                self.poison_stdin_locked(&mut guard);
                                return Err(stdin_closed_error("stdin is closed"));
                            }
                            if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)
                                != 0
                            {
                                self.poison_stdin_locked(&mut guard);
                                return Err(stdin_closed_error("stdin pipe closed"));
                            }
                            continue;
                        }
                        _ => {
                            self.poison_stdin_locked(&mut guard);
                            return Err(err);
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = &err;
                        self.poison_stdin_locked(&mut guard);
                        return Err(err);
                    }
                }
            }
        }
        if cancelled() {
            self.poison_stdin_locked(&mut guard);
            return Err(stdin_closed_error("stdin write cancelled"));
        }
        if self.stdin_closed.load(Ordering::Acquire) {
            self.poison_stdin_locked(&mut guard);
            return Err(stdin_closed_error("stdin is closed"));
        }
        if Instant::now() >= deadline {
            self.poison_stdin_locked(&mut guard);
            return Err(stdin_timeout_error());
        }
        // A concurrent close may race with the final check above while we
        // still hold the lock. Re-check after releasing and poison under
        // the lock so the last writer always physically drops the pipe.
        drop(guard);
        if self.stdin_closed.load(Ordering::Acquire) {
            self.poison_if_unlocked();
        }
        Ok(())
    }

    /// Write bytes to stdin with an explicit bounded timeout. The deadline
    /// covers queueing behind another writer and every syscall in the write
    /// loop; expiry before or between syscalls never writes further bytes. On
    /// timeout, cancellation or pipe error the stdin handle is dropped
    /// (poisoned) so a partial frame can never be appended to by later writes.
    pub fn write_stdin_timeout(&self, bytes: &[u8], timeout: Duration) -> std::io::Result<()> {
        let deadline = Instant::now() + timeout;
        self.write_stdin_until(bytes, deadline, || false)
    }

    /// Force-kill and reap the child synchronously without grace periods. Used
    /// by cancellation, Drop and `stop_blocking` paths; preempts any blocked
    /// stdin writer via the wake pipe and never depends on Arc refcount drops.
    pub fn force_kill_blocking(&self) {
        let _ = self.force_kill_blocking_checked();
    }

    /// Confirmation-returning force-kill used by production stop paths. Only
    /// `Reclaimed`/`ReclaimedAfterFailure` means the child was verified reaped;
    /// failed `wait` errors restore ownership for a later retry.
    pub(crate) fn force_kill_blocking_checked(&self) -> ReclaimStatus {
        self.wake_stdin_waiters();
        let (_, status) = force_kill_lifecycle(
            &self.lifecycle,
            Some(&self.stdin),
            Instant::now(),
            ReclaimStatus::Reclaimed,
        );
        status
    }

    /// Close the process-owned stdin, producing EOF for the child.
    pub fn close_stdin(&self) {
        self.wake_stdin_waiters();
        let mut guard = self
            .stdin
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        drop(guard.take());
    }

    /// Take ownership of the child's `stdout` handle for reading framed output.
    pub fn take_stdout(&self) -> Option<ChildStdout> {
        match &mut *self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            LifecycleSlot::Owned(inner) => inner.stdout.take(),
            LifecycleSlot::Reclaiming | LifecycleSlot::Reaped | LifecycleSlot::IdentityLost => None,
        }
    }

    pub fn has_exited(&self) -> bool {
        if self.writer.get().is_some_and(|w| {
            *w.probe_in_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        }) {
            return true;
        }
        let exited = reap_exited(&self.lifecycle);
        if exited {
            self.wake_stdin_waiters();
        }
        exited
    }

    pub fn terminate_now(&self) {
        self.force_kill_blocking();
    }

    // Both the queued policy API and synchronous ordered sends serialize
    // on the same stdin. A direct writer never holds the lifecycle lock.
    fn writer(&self) -> &ProcessInner {
        self.writer.get_or_init(|| {
            let inner = Arc::new(ProcessInner {
                lifecycle: self.lifecycle.clone(),
                stdin: self.stdin.clone(),
                stdin_closed: self.stdin_closed.clone(),
                probe_in_progress: Mutex::new(false),
                queue: Mutex::new(StdioQueueState {
                    jobs: std::collections::VecDeque::new(),
                    closed: false,
                }),
                actor_cv: Condvar::new(),
                space_cv: Condvar::new(),
                space_notify: tokio::sync::Notify::new(),
            });
            let actor = inner.clone();
            if std::thread::Builder::new()
                .name("clowder-stdio-writer".into())
                .spawn(move || stdio_actor_main(actor))
                .is_err()
            {
                inner.actor_exited();
            }
            inner
        })
    }
    /// Legacy bounded/cancellable synchronous write. Probe budget includes
    /// queue wait; cancellation before any byte is written leaves the child
    /// reusable, while a blocked/partial write kills it via the serialized
    /// lifecycle owner.
    pub fn write_stdin_bounded(
        &self,
        bytes: &[u8],
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> std::io::Result<()> {
        self.write_probe_until(bytes, Instant::now() + timeout, cancelled, None)
    }

    pub(crate) fn write_probe_until(
        &self,
        bytes: &[u8],
        deadline: Instant,
        cancelled: &AtomicBool,
        closed: Option<StdioWriteGate>,
    ) -> std::io::Result<()> {
        self.writer()
            .submit_sync(
                bytes,
                StdioWritePolicy::Probe,
                Some(deadline),
                Some(cancelled),
                closed,
            )
            .map_err(write_error_to_io)
    }

    /// Async write through the shared single-writer boundary. Dropping the
    /// future raises the job's cancellation flag: cancellation before any
    /// byte (or before the write attempt) is safe; partial/blocked writes are
    /// failed closed and kill the child.
    pub async fn write_async(
        &self,
        bytes: Vec<u8>,
        policy: StdioWritePolicy,
    ) -> Result<(), StdioWriteError> {
        self.write_async_until(bytes, policy, None).await
    }

    /// Async write with an absolute caller deadline covering both queue wait
    /// and pipe write. `Probe` additionally caps at its own 250 ms budget.
    pub async fn write_async_until(
        &self,
        bytes: Vec<u8>,
        policy: StdioWritePolicy,
        deadline: Option<Instant>,
    ) -> Result<(), StdioWriteError> {
        self.write_async_guarded(bytes, policy, deadline, None)
            .await
    }

    pub(crate) async fn write_async_guarded(
        &self,
        bytes: Vec<u8>,
        policy: StdioWritePolicy,
        deadline: Option<Instant>,
        closed: Option<StdioWriteGate>,
    ) -> Result<(), StdioWriteError> {
        struct CancelOnDrop {
            flag: Option<Arc<AtomicBool>>,
        }
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                if let Some(flag) = self.flag.take() {
                    flag.store(true, Ordering::SeqCst);
                }
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let mut guard = CancelOnDrop {
            flag: Some(Arc::clone(&cancel)),
        };
        let result = self
            .writer()
            .submit_async(bytes, policy, cancel, deadline, closed)
            .await;
        guard.flag = None;
        result
    }

    /// Close stdin (EOF), wait up to `eof_grace`, then send `SIGTERM` to the
    /// child's process group and wait up to `term_grace`, then escalate to
    /// `SIGKILL` and reap the child off the Tokio worker thread.
    ///
    /// The returned report only carries success flags for confirmed
    /// reclamation; callers that must gate shutdown/cleanup use
    /// `shutdown_with_status` so JoinError/panic/wait failures are never
    /// converted into completion.
    pub async fn shutdown(&self) -> ProcessShutdownReport {
        self.shutdown_with_status().await.0
    }

    pub(crate) async fn shutdown_with_status(&self) -> (ProcessShutdownReport, ReclaimStatus) {
        self.wake_stdin_waiters();
        let start = Instant::now();
        {
            let guard = self
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*guard {
                LifecycleSlot::Reaped => {
                    return (empty_shutdown_report(), ReclaimStatus::Reclaimed);
                }
                LifecycleSlot::IdentityLost => {
                    return (empty_shutdown_report(), ReclaimStatus::IdentityLost);
                }
                LifecycleSlot::Reclaiming => {
                    return (empty_shutdown_report(), ReclaimStatus::Incomplete);
                }
                LifecycleSlot::Owned(_) => {}
            }
        }
        let policy = self.policy;
        let slot = Arc::clone(&self.lifecycle);
        let stdin = Arc::clone(&self.stdin);
        let fallback_slot = Arc::clone(&self.lifecycle);
        let fallback_stdin = Arc::clone(&self.stdin);
        // The lease is taken *inside* the blocking task, not before creating
        // it. If Tokio panics while creating the worker thread, the queued
        // task may never run; ownership stays `Owned` and the synchronous
        // fallback below can still verify reap/close instead of hanging on an
        // unowned `Reclaiming` slot.
        let spawned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tokio::task::spawn_blocking(move || {
                let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    match take_owned_lifecycle(&slot) {
                        Ok(Some(lease)) => shutdown_stdio_inner(lease, Arc::clone(&stdin), policy),
                        Ok(None) => (empty_shutdown_report(), ReclaimStatus::Reclaimed),
                        Err(status) => (empty_shutdown_report(), status),
                    }
                }));
                match attempt {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        // The lease restored `Owned` while unwinding; reclaim with
                        // the verified fallback before classifying the outcome.
                        force_kill_lifecycle(
                            &fallback_slot,
                            Some(&fallback_stdin),
                            start,
                            ReclaimStatus::ReclaimedAfterFailure,
                        )
                    }
                }
            })
        }));
        let task = match spawned {
            Ok(task) => task,
            Err(_) => {
                // Creating the blocking worker panicked before the task could
                // run; ownership was never leased, so reclaim synchronously
                // here. The queued closure only holds Arc handles and is inert
                // if it later observes `Reclaimed`.
                return force_kill_lifecycle(
                    &self.lifecycle,
                    Some(&self.stdin),
                    start,
                    ReclaimStatus::ReclaimedAfterFailure,
                );
            }
        };
        match task.await {
            Ok(outcome) => outcome,
            Err(_) => {
                // A blocked-task JoinError/cancellation also must not become a
                // success report; attempt verified fallback using retained
                // ownership, otherwise leave the state retryable.
                force_kill_lifecycle(
                    &self.lifecycle,
                    Some(&self.stdin),
                    start,
                    ReclaimStatus::ReclaimedAfterFailure,
                )
            }
        }
    }
}

impl Drop for BoundedStdioProcess {
    fn drop(&mut self) {
        if self.orphaned.load(Ordering::SeqCst) {
            return;
        }
        // Cancellation/drop path must never block for long grace periods:
        // wake any blocked writer, close stdio pipes, force-kill the process
        // group, and reap. If reclamation could not be confirmed, hand off
        // the lifecycle ownership to the orphan recovery driver so the child
        // is never dropped unreaped.
        let status = self.force_kill_blocking_checked();
        if !status.is_terminal() {
            retain_orphaned_lifecycle(Arc::clone(&self.stdin), Arc::clone(&self.lifecycle), None);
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
pub(crate) fn spawn_bounded_stderr_drain(stderr: impl Read + Send + 'static) {
    match spawn_bounded_stderr_drain_checked(stderr) {
        Ok(()) => {}
        Err(_) => panic!("bounded stderr drain thread could not start"),
    }
}

fn spawn_bounded_stderr_drain_checked(
    mut stderr: impl Read + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("clowder-codex-stderr-drain".to_owned())
        .spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        })
        .map(|_| ())
}

#[cfg(target_os = "linux")]
fn read_proc_ppid_and_starttime(pid: u32) -> Option<(u32, u64)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = text.rfind(')')?;
    let fields: Vec<&str> = text[after_comm + 1..].split_ascii_whitespace().collect();
    // After `(comm)`, index 0 is state (field 3), index 1 is ppid (field 4),
    // and index 19 is starttime (field 22).
    let ppid = fields.get(1)?.parse::<u32>().ok()?;
    let starttime = fields.get(19)?.parse::<u64>().ok()?;
    Some((ppid, starttime))
}

pub(crate) fn read_child_start_time_ticks(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        read_proc_ppid_and_starttime(pid).map(|(_, starttime)| starttime)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

pub(crate) fn is_identity_lost_after_wait_error(
    err: &std::io::Error,
    pid: u32,
    expected_start_time: Option<u64>,
) -> bool {
    #[cfg(unix)]
    {
        if err.raw_os_error() != Some(libc::ECHILD) {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            let Some((ppid, starttime)) = read_proc_ppid_and_starttime(pid) else {
                // Process no longer exists in /proc (already reaped).
                return true;
            };
            if ppid != std::process::id() {
                // PID was reused by a process with a different parent.
                return true;
            }
            if let Some(expected) = expected_start_time
                && starttime != expected
            {
                // PID was reused by a newer child with a different start time.
                return true;
            }
            false
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (pid, expected_start_time);
            true
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (err, pid, expected_start_time);
        false
    }
}

enum ExitWait {
    Exited,
    Running,
    Error(std::io::Error),
}

fn wait_until_exited(
    child: &mut Child,
    cleanup: &mut Option<Box<dyn FnOnce() + Send>>,
    group: bool,
    deadline: Instant,
    poll_interval: Duration,
) -> ExitWait {
    let step = poll_interval.max(Duration::from_millis(5));
    loop {
        match try_reap_with_cleanup(child, group, cleanup) {
            Ok(Some(_)) => return ExitWait::Exited,
            Err(err) => return ExitWait::Error(err),
            Ok(None) => {}
        }
        let now = Instant::now();
        if now >= deadline {
            return match try_reap_with_cleanup(child, group, cleanup) {
                Ok(Some(_)) => ExitWait::Exited,
                Ok(None) => ExitWait::Running,
                Err(err) => ExitWait::Error(err),
            };
        }
        std::thread::sleep(step.min(deadline.saturating_duration_since(now)));
    }
}

fn close_shared_stdin(stdin: &Arc<Mutex<Option<ChildStdin>>>) {
    let mut guard = stdin
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    drop(guard.take());
}

fn shutdown_report(
    pid: Option<u32>,
    started: Instant,
    exited_cleanly_after_eof: bool,
    escalated_to_sigterm: bool,
    escalated_to_sigkill: bool,
) -> ProcessShutdownReport {
    ProcessShutdownReport {
        pid,
        exited_cleanly_after_eof,
        escalated_to_sigterm,
        escalated_to_sigkill,
        elapsed: started.elapsed(),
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
            audit_managed_signal(if process_group { -pid } else { pid });
            unsafe {
                if process_group {
                    let _ = libc::kill(-pid, sig);
                } else {
                    let _ = libc::kill(pid, sig);
                }
            }
        }
        if force_kill {
            audit_managed_signal(pid);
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

impl ManagedLifecycleInner {
    fn wait_after_kill(&mut self) -> std::io::Result<std::process::ExitStatus> {
        if self.before_reap.is_some()
            && child_exited(self.child.id(), true)?
            && let Some(cleanup) = self.before_reap.take()
        {
            cleanup();
        }
        self.child.wait()
    }
}

fn force_kill_lease(
    mut lease: ReclaimLease,
    started: Instant,
    success_status: ReclaimStatus,
) -> (ProcessShutdownReport, ReclaimStatus) {
    let pid = lease.inner.as_ref().map(|inner| inner.child.id());
    let mut killed = false;
    let outcome = {
        let Some(inner) = lease.inner.as_mut() else {
            return (
                shutdown_report(pid, started, false, false, false),
                ReclaimStatus::Failed,
            );
        };
        drop(inner.stdout.take());
        match try_reap_with_cleanup(
            &mut inner.child,
            inner.process_group,
            &mut inner.before_reap,
        ) {
            Ok(Some(_)) => success_status,
            Ok(None) => {
                // Kernel confirmed this child is still alive and ours: safe to
                // force-kill its isolated process group and wait.
                kill_child_process_group(&mut inner.child, inner.process_group, true);
                killed = true;
                match inner.wait_after_kill() {
                    Ok(_) => success_status,
                    Err(err)
                        if is_identity_lost_after_wait_error(
                            &err,
                            inner.child.id(),
                            inner.start_time_ticks,
                        ) =>
                    {
                        ReclaimStatus::IdentityLost
                    }
                    Err(_) => ReclaimStatus::Failed,
                }
            }
            Err(err) => {
                // Never signal the old numeric PID/PGID after `try_wait`
                // returned an error: we did not confirm the process is still
                // ours and alive. Distinguish confirmed identity loss (reaped
                // externally or PID reused) from a retryable wait failure.
                if is_identity_lost_after_wait_error(&err, inner.child.id(), inner.start_time_ticks)
                {
                    ReclaimStatus::IdentityLost
                } else {
                    ReclaimStatus::Failed
                }
            }
        }
    };
    let report = shutdown_report(pid, started, false, false, killed);
    if outcome.is_reclaimed() {
        lease.mark_reaped();
        (report, outcome)
    } else if outcome.is_identity_lost() {
        lease.mark_identity_lost();
        (report, ReclaimStatus::IdentityLost)
    } else {
        // Dropping the lease restores `Owned` so a later attempt can retry.
        (report, ReclaimStatus::Failed)
    }
}

fn force_kill_lifecycle(
    slot: &Arc<Mutex<LifecycleSlot>>,
    stdin: Option<&Arc<Mutex<Option<ChildStdin>>>>,
    started: Instant,
    success_status: ReclaimStatus,
) -> (ProcessShutdownReport, ReclaimStatus) {
    if let Some(stdin) = stdin {
        close_shared_stdin(stdin);
    }
    match take_owned_lifecycle(slot) {
        Ok(Some(lease)) => force_kill_lease(lease, started, success_status),
        Ok(None) => (
            shutdown_report(None, started, false, false, false),
            ReclaimStatus::Reclaimed,
        ),
        Err(status) => (shutdown_report(None, started, false, false, false), status),
    }
}

fn shutdown_stdio_inner(
    mut lease: ReclaimLease,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    policy: StdioShutdownPolicy,
) -> (ProcessShutdownReport, ReclaimStatus) {
    let start = Instant::now();
    let (report, status) = shutdown_stdio_borrowed(&mut lease, &stdin, policy, start);
    if status.is_reclaimed() {
        lease.mark_reaped();
    } else if status.is_identity_lost() {
        lease.mark_identity_lost();
    }
    (report, status)
}

fn shutdown_stdio_borrowed(
    lease: &mut ReclaimLease,
    stdin: &Arc<Mutex<Option<ChildStdin>>>,
    policy: StdioShutdownPolicy,
    start: Instant,
) -> (ProcessShutdownReport, ReclaimStatus) {
    let Some(first) = lease.inner.as_ref() else {
        return (
            shutdown_report(None, start, false, false, false),
            ReclaimStatus::Failed,
        );
    };
    let pid_raw = first.child.id();
    let pid = Some(pid_raw);
    let start_time_ticks = first.start_time_ticks;
    let inner = lease.inner.as_mut().expect("lease owns lifecycle");

    // Step 1: Close stdin first to give stdio servers a clean EOF shutdown.
    close_shared_stdin(stdin);
    match try_reap_with_cleanup(
        &mut inner.child,
        inner.process_group,
        &mut inner.before_reap,
    ) {
        Ok(Some(_)) => {
            drop(inner.stdout.take());
            return (
                shutdown_report(pid, start, true, false, false),
                ReclaimStatus::Reclaimed,
            );
        }
        Err(err) => {
            let status = if is_identity_lost_after_wait_error(&err, pid_raw, start_time_ticks) {
                ReclaimStatus::IdentityLost
            } else {
                ReclaimStatus::Failed
            };
            return (shutdown_report(pid, start, false, false, false), status);
        }
        Ok(None) => {}
    }
    if !policy.eof_grace.is_zero() {
        match wait_until_exited(
            &mut inner.child,
            &mut inner.before_reap,
            inner.process_group,
            Instant::now() + policy.eof_grace,
            policy.poll_interval,
        ) {
            ExitWait::Exited => {
                drop(inner.stdout.take());
                return (
                    shutdown_report(pid, start, true, false, false),
                    ReclaimStatus::Reclaimed,
                );
            }
            ExitWait::Error(err) => {
                let status = if is_identity_lost_after_wait_error(&err, pid_raw, start_time_ticks) {
                    ReclaimStatus::IdentityLost
                } else {
                    ReclaimStatus::Failed
                };
                return (shutdown_report(pid, start, false, false, false), status);
            }
            ExitWait::Running => {}
        }
    }

    // Step 2: Drop stdout and send SIGTERM to the isolated process group.
    drop(inner.stdout.take());
    kill_child_process_group(&mut inner.child, inner.process_group, false);
    match wait_until_exited(
        &mut inner.child,
        &mut inner.before_reap,
        inner.process_group,
        Instant::now() + policy.term_grace,
        policy.poll_interval,
    ) {
        ExitWait::Exited => {
            return (
                shutdown_report(pid, start, false, true, false),
                ReclaimStatus::Reclaimed,
            );
        }
        ExitWait::Error(err) => {
            let status = if is_identity_lost_after_wait_error(&err, pid_raw, start_time_ticks) {
                ReclaimStatus::IdentityLost
            } else {
                ReclaimStatus::Failed
            };
            return (shutdown_report(pid, start, false, true, false), status);
        }
        ExitWait::Running => {}
    }

    // Step 3: Escalate to SIGKILL for the entire process group and reap. A
    // `wait` error is an unconfirmed result and restores ownership on drop
    // unless identity loss is confirmed.
    kill_child_process_group(&mut inner.child, inner.process_group, true);
    match inner.wait_after_kill() {
        Ok(_) => (
            shutdown_report(pid, start, false, true, true),
            ReclaimStatus::Reclaimed,
        ),
        Err(err) => {
            let status = if is_identity_lost_after_wait_error(&err, pid_raw, start_time_ticks) {
                ReclaimStatus::IdentityLost
            } else {
                ReclaimStatus::Failed
            };
            (shutdown_report(pid, start, false, true, true), status)
        }
    }
}

fn reap_exited(lifecycle: &Mutex<LifecycleSlot>) -> bool {
    let mut slot = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
    let LifecycleSlot::Owned(inner) = &mut *slot else {
        return !matches!(*slot, LifecycleSlot::Reclaiming);
    };
    // A status query must never run filesystem cleanup on the runtime.
    if inner.before_reap.is_some() {
        return !matches!(child_exited(inner.child.id(), false), Ok(false));
    }
    match try_reap_with_cleanup(
        &mut inner.child,
        inner.process_group,
        &mut inner.before_reap,
    ) {
        Ok(Some(_)) => *slot = LifecycleSlot::Reaped,
        Err(err)
            if is_identity_lost_after_wait_error(
                &err,
                inner.child.id(),
                inner.start_time_ticks,
            ) =>
        {
            *slot = LifecycleSlot::IdentityLost
        }
        _ => return false,
    }
    true
}

/// The connection closes this gate under the same lock as the final
/// nonblocking write. No queue wait or pipe polling holds this lock.
pub(crate) type StdioWriteGate = Arc<Mutex<bool>>;

struct StdioWriteJob {
    closed: Option<StdioWriteGate>,
    bytes: Vec<u8>,
    policy: StdioWritePolicy,
    deadline: Option<Instant>,
    cancel: Arc<AtomicBool>,
    reply: StdioWriteReply,
}

enum StdioWriteReply {
    Async(tokio::sync::oneshot::Sender<Result<(), StdioWriteError>>),
    Sync(Arc<SyncWriteWait>),
}

impl StdioWriteReply {
    fn send(self, result: Result<(), StdioWriteError>) {
        match self {
            Self::Async(sender) => {
                let _ = sender.send(result);
            }
            Self::Sync(wait) => wait.complete(result),
        }
    }
}

struct SyncWriteWait {
    state: Mutex<Option<Result<(), StdioWriteError>>>,
    ready: std::sync::Condvar,
}

impl SyncWriteWait {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(None),
            ready: std::sync::Condvar::new(),
        })
    }

    fn complete(&self, result: Result<(), StdioWriteError>) {
        *self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
        self.ready.notify_all();
    }

    fn wait(
        &self,
        external_cancel: Option<&AtomicBool>,
        cancel_job: &AtomicBool,
        deadline: Option<Instant>,
    ) -> Result<(), StdioWriteError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(result) = *state {
                return result;
            }
            if let Some(flag) = external_cancel
                && flag.load(Ordering::SeqCst)
            {
                cancel_job.store(true, Ordering::SeqCst);
            }
            let now = Instant::now();
            if let Some(deadline) = deadline
                && now >= deadline
            {
                cancel_job.store(true, Ordering::SeqCst);
                return Err(StdioWriteError::new(StdioWriteErrorKind::TimedOut));
            }
            let mut slice = Duration::from_millis(3);
            if let Some(deadline) = deadline {
                slice = slice.min(deadline.saturating_duration_since(now));
            }
            let (next, _) = self
                .ready
                .wait_timeout(state, slice.max(Duration::from_millis(1)))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
    }
}

struct StdioQueueState {
    jobs: std::collections::VecDeque<StdioWriteJob>,
    closed: bool,
}

struct ProcessInner {
    lifecycle: Arc<Mutex<LifecycleSlot>>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    stdin_closed: Arc<AtomicBool>,
    probe_in_progress: Mutex<bool>,
    queue: Mutex<StdioQueueState>,
    actor_cv: std::sync::Condvar,
    space_cv: std::sync::Condvar,
    space_notify: tokio::sync::Notify,
}
impl ProcessInner {
    fn write_admission_closed(&self) -> bool {
        self.stdin_closed.load(Ordering::Acquire)
    }
    fn actor_exited(&self) {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.closed = true;
        let drained: Vec<StdioWriteJob> = queue.jobs.drain(..).collect();
        drop(queue);
        for job in drained {
            job.reply
                .send(Err(StdioWriteError::new(StdioWriteErrorKind::Closed)));
        }
        self.space_cv.notify_all();
        self.space_notify.notify_waiters();
    }
}
impl ProcessInner {
    fn submit_sync(
        &self,
        bytes: &[u8],
        policy: StdioWritePolicy,
        deadline: Option<Instant>,
        external_cancel: Option<&AtomicBool>,
        closed: Option<StdioWriteGate>,
    ) -> Result<(), StdioWriteError> {
        if self.write_admission_closed() {
            return Err(StdioWriteError::new(StdioWriteErrorKind::Closed));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let wait = SyncWriteWait::new();
        let job = StdioWriteJob {
            closed,
            bytes: bytes.to_vec(),
            policy,
            deadline,
            cancel: Arc::clone(&cancel),
            reply: StdioWriteReply::Sync(Arc::clone(&wait)),
        };
        // Acquire bounded queue space using the absolute deadline created at
        // submission, so queue wait counts against the same budget.
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if self.write_admission_closed() || queue.closed {
                return Err(StdioWriteError::new(StdioWriteErrorKind::Closed));
            }
            if let Some(flag) = external_cancel
                && flag.load(Ordering::SeqCst)
            {
                return Err(StdioWriteError::new(
                    StdioWriteErrorKind::CancelledBeforeWrite,
                ));
            }
            let now = Instant::now();
            if let Some(deadline) = deadline
                && now >= deadline
            {
                return Err(StdioWriteError::new(StdioWriteErrorKind::TimedOut));
            }
            if queue.jobs.len() < STDIO_WRITE_QUEUE_CAPACITY {
                break;
            }
            let mut slice = Duration::from_millis(3);
            if let Some(deadline) = deadline {
                slice = slice.min(deadline.saturating_duration_since(now));
            }
            let (next, _) = self
                .space_cv
                .wait_timeout(queue, slice.max(Duration::from_millis(1)))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue = next;
        }
        if self.write_admission_closed() || queue.closed {
            return Err(StdioWriteError::new(StdioWriteErrorKind::Closed));
        }
        if let Some(flag) = external_cancel
            && flag.load(Ordering::SeqCst)
        {
            return Err(StdioWriteError::new(
                StdioWriteErrorKind::CancelledBeforeWrite,
            ));
        }
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            return Err(StdioWriteError::new(StdioWriteErrorKind::TimedOut));
        }

        queue.jobs.push_back(job);
        drop(queue);
        self.actor_cv.notify_all();
        wait.wait(external_cancel, &cancel, deadline)
    }

    async fn submit_async(
        &self,
        bytes: Vec<u8>,
        policy: StdioWritePolicy,
        cancel: Arc<AtomicBool>,
        deadline_hint: Option<Instant>,
        closed: Option<StdioWriteGate>,
    ) -> Result<(), StdioWriteError> {
        let deadline = match policy {
            StdioWritePolicy::Probe => {
                let probe_deadline = Instant::now() + STDIN_WRITE_TIMEOUT;
                Some(
                    deadline_hint
                        .map(|hint| hint.min(probe_deadline))
                        .unwrap_or(probe_deadline),
                )
            }
            StdioWritePolicy::Chat => deadline_hint,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut pending_bytes = Some(bytes);
        let mut pending_tx = Some(tx);
        loop {
            if self.write_admission_closed() || cancel.load(Ordering::SeqCst) {
                let kind = if cancel.load(Ordering::SeqCst) {
                    StdioWriteErrorKind::CancelledBeforeWrite
                } else {
                    StdioWriteErrorKind::Closed
                };
                return Err(StdioWriteError::new(kind));
            }
            if let Some(deadline) = deadline
                && Instant::now() >= deadline
            {
                return Err(StdioWriteError::new(StdioWriteErrorKind::TimedOut));
            }
            let notified = self.space_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let pushed = {
                let mut queue = self
                    .queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if queue.closed || self.write_admission_closed() {
                    return Err(StdioWriteError::new(StdioWriteErrorKind::Closed));
                }
                if cancel.load(Ordering::SeqCst) {
                    return Err(StdioWriteError::new(
                        StdioWriteErrorKind::CancelledBeforeWrite,
                    ));
                }
                if let Some(deadline) = deadline
                    && Instant::now() >= deadline
                {
                    return Err(StdioWriteError::new(StdioWriteErrorKind::TimedOut));
                }
                if queue.jobs.len() < STDIO_WRITE_QUEUE_CAPACITY {
                    queue.jobs.push_back(StdioWriteJob {
                        closed: closed.clone(),
                        bytes: pending_bytes.take().expect("bytes pushed once"),
                        policy,
                        deadline,
                        cancel: Arc::clone(&cancel),
                        reply: StdioWriteReply::Async(
                            pending_tx.take().expect("reply channel pushed once"),
                        ),
                    });
                    true
                } else {
                    false
                }
            };
            if pushed {
                self.actor_cv.notify_all();
                break;
            }
            if let Some(deadline) = deadline {
                let now = Instant::now();
                if now >= deadline {
                    return Err(StdioWriteError::new(StdioWriteErrorKind::TimedOut));
                }
                tokio::select! {
                    _ = notified => {}
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                }
            } else {
                notified.await;
            }
        }
        if let Some(deadline) = deadline {
            let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
            tokio::pin!(sleep);
            tokio::select! {
                result = rx => result.unwrap_or_else(|_| {
                    Err(StdioWriteError::new(StdioWriteErrorKind::Closed))
                }),
                _ = &mut sleep => {
                    cancel.store(true, Ordering::SeqCst);
                    Err(StdioWriteError::new(StdioWriteErrorKind::TimedOut))
                }
            }
        } else {
            rx.await
                .unwrap_or_else(|_| Err(StdioWriteError::new(StdioWriteErrorKind::Closed)))
        }
    }
}

fn write_error_to_io(error: StdioWriteError) -> std::io::Error {
    use std::io::{Error, ErrorKind};
    let kind = match error.kind() {
        StdioWriteErrorKind::Closed => ErrorKind::BrokenPipe,
        StdioWriteErrorKind::CancelledBeforeWrite => ErrorKind::Interrupted,
        StdioWriteErrorKind::CancelledAfterPartial => ErrorKind::BrokenPipe,
        StdioWriteErrorKind::TimedOut => ErrorKind::TimedOut,
        StdioWriteErrorKind::WriteFailed => ErrorKind::BrokenPipe,
    };
    Error::new(kind, error.to_string())
}

fn stdio_actor_main(inner: Arc<ProcessInner>) {
    while !inner.write_admission_closed() && !reap_exited(&inner.lifecycle) {
        let job = {
            let mut queue = inner.queue.lock().unwrap_or_else(|e| e.into_inner());
            let Some(job) = queue.jobs.pop_front() else {
                drop(inner.actor_cv.wait_timeout(queue, STDIO_ACTOR_POLL_SLICE));
                continue;
            };
            job
        };
        inner.space_cv.notify_one();
        inner.space_notify.notify_waiters();
        let result = run_stdio_write(&inner, &job);
        if let Err(error) = result
            && matches!(
                error.kind(),
                StdioWriteErrorKind::TimedOut
                    | StdioWriteErrorKind::WriteFailed
                    | StdioWriteErrorKind::CancelledAfterPartial
            )
        {
            inner.stdin_closed.store(true, Ordering::Release);
            force_kill_lifecycle(
                &inner.lifecycle,
                Some(&inner.stdin),
                Instant::now(),
                ReclaimStatus::Reclaimed,
            );
        }
        if job.policy == StdioWritePolicy::Probe {
            *inner
                .probe_in_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = false;
        }
        job.reply.send(result);
    }
    inner.stdin_closed.store(true, Ordering::Release);
    inner.actor_exited();
}

fn run_stdio_write(inner: &ProcessInner, job: &StdioWriteJob) -> Result<(), StdioWriteError> {
    #[cfg(unix)]
    {
        let guard = loop {
            if inner.write_admission_closed() {
                return Err(StdioWriteError::new(StdioWriteErrorKind::Closed));
            }
            if job.cancel.load(Ordering::SeqCst) {
                return Err(StdioWriteError::new(
                    StdioWriteErrorKind::CancelledBeforeWrite,
                ));
            }
            if job
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Err(StdioWriteError::new(StdioWriteErrorKind::TimedOut));
            }
            match inner.stdin.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(STDIO_WRITE_POLL_SLICE)
                }
            }
        };
        let Some(fd) = guard.as_ref().map(AsRawFd::as_raw_fd) else {
            return Err(StdioWriteError::new(StdioWriteErrorKind::Closed));
        };
        let mut written = 0usize;
        let mut attempted = false;
        while written < job.bytes.len() {
            // Serialize the first nonblocking syscall with a post-cancel
            // status query. A queued job can never publish a late attempt.
            let mut probe = (job.policy == StdioWritePolicy::Probe).then(|| {
                inner
                    .probe_in_progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
            });
            let closed = job
                .closed
                .as_ref()
                .map(|gate| gate.lock().unwrap_or_else(|e| e.into_inner()));
            if job.cancel.load(Ordering::SeqCst) || closed.as_deref() == Some(&true) {
                let tainted = written > 0 || (job.policy == StdioWritePolicy::Probe && attempted);
                if tainted {
                    // Partial/probed frame cannot be safely reused on the
                    // connection: fail closed and let the actor stop/reap it.
                    return Err(StdioWriteError::new(
                        StdioWriteErrorKind::CancelledAfterPartial,
                    ));
                }
                return Err(StdioWriteError::new(
                    StdioWriteErrorKind::CancelledBeforeWrite,
                ));
            }
            if let Some(active) = probe.as_mut() {
                **active = true;
            }
            if inner.write_admission_closed() {
                return Err(StdioWriteError::new(StdioWriteErrorKind::Closed));
            }
            if let Some(deadline) = job.deadline
                && Instant::now() >= deadline
            {
                return Err(StdioWriteError::new(StdioWriteErrorKind::TimedOut));
            }
            attempted = true;
            let rc = unsafe {
                libc::write(
                    fd,
                    job.bytes[written..].as_ptr() as *const libc::c_void,
                    job.bytes.len() - written,
                )
            };
            if rc > 0 {
                written += rc as usize;
                if written == job.bytes.len()
                    && let Some(active) = probe.as_mut()
                {
                    **active = false;
                }
                continue;
            }
            let error = std::io::Error::last_os_error();
            drop(closed);
            drop(probe);
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => {
                    let now = Instant::now();
                    let mut slice = STDIO_WRITE_POLL_SLICE;
                    if let Some(deadline) = job.deadline {
                        let remaining = deadline.saturating_duration_since(now);
                        if remaining.is_zero() {
                            return Err(StdioWriteError::new(StdioWriteErrorKind::TimedOut));
                        }
                        slice = slice.min(remaining);
                    }
                    let mut pollfd = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let millis = slice.as_millis().max(1).min(i32::MAX as u128) as i32;
                    unsafe {
                        libc::poll(&mut pollfd, 1, millis);
                    }
                }
                _ => {
                    return Err(StdioWriteError::new(StdioWriteErrorKind::WriteFailed));
                }
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (inner, job);
        Err(StdioWriteError::new(StdioWriteErrorKind::Closed))
    }
}

/// Stable `(provider_id, model_id, variant)` mapping per tool (§4.2).
///
/// OpenCode keeps its native provider/model ids. Codex and Hermes fold onto
/// the stable `codex` / `hermes` provider ids so the same model name from two
/// tools never collides in the Web matrix.
pub const PROVIDER_ID_CODEX: &str = "codex";
pub const PROVIDER_ID_HERMES: &str = "hermes";

/// Native catalog fields a tool adapter extracted from its own wire. Only the
/// fields the tool actually advertises are populated; nothing is inferred.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeModelEntry<'a> {
    /// OpenCode `providerID`. Ignored for Codex/Hermes.
    pub provider_id: Option<&'a str>,
    /// OpenCode `id`, Codex `model/list[].id`, Hermes `models.availableModels[].modelId`.
    pub model_id: Option<&'a str>,
    pub name: Option<&'a str>,
    /// OpenCode `variants`, Codex `supportedReasoningEfforts`, Hermes
    /// `reasoning_effort`. `None` means the field is absent upstream.
    pub variants: Option<Vec<String>>,
    pub tools: bool,
}

pub const MAX_MODEL_LABEL_CHARS: usize = 256;
pub const MAX_MODEL_VARIANT_CHARS: usize = 128;

fn valid_model_label(value: &str, max_chars: usize) -> bool {
    !value.is_empty()
        && value.chars().count() <= max_chars
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

/// Normalize native variants: absent or empty → no selectable variant (the
/// catalog's `default` applies, matching `probe_target_common` and
/// `TurnRequest.effort`); any empty, duplicate or malformed entry fails closed
/// for the whole model.
pub fn project_model_variants(variants: Option<&[String]>) -> Option<Vec<String>> {
    let Some(variants) = variants else {
        return Some(Vec::new());
    };
    let mut seen = HashSet::new();
    let mut projected = Vec::with_capacity(variants.len());
    for variant in variants {
        if !valid_model_label(variant, MAX_MODEL_VARIANT_CHARS) || !seen.insert(variant.as_str()) {
            return None;
        }
        projected.push(variant.clone());
    }
    Some(projected)
}

/// Project one native catalog entry onto the stable wire view for `tool`.
/// Returns `None` (fail-closed) for an unknown tool, a missing provider or
/// model id, or an invalid variant list.
pub fn project_model_for_tool(
    tool: &str,
    entry: &NativeModelEntry<'_>,
) -> Option<clowder_protocol::TargetModelView> {
    let provider_id = match tool {
        crate::opencode::TOOL_OPENCODE => entry.provider_id?,
        TOOL_CODEX => PROVIDER_ID_CODEX,
        TOOL_HERMES => PROVIDER_ID_HERMES,
        // Unknown tools keep their native ids. Production catalogs never carry
        // one (`load_instances` and `validate_instance_list` both reject them);
        // this branch only serves custom test seams registered in the Daemon.
        _ => entry.provider_id?,
    };
    let model_id = entry.model_id?;
    if !valid_model_label(provider_id, MAX_MODEL_LABEL_CHARS)
        || !valid_model_label(model_id, MAX_MODEL_LABEL_CHARS)
    {
        return None;
    }
    let name = match entry.name {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => model_id.to_owned(),
    };
    if !valid_model_label(&name, MAX_MODEL_LABEL_CHARS) {
        return None;
    }
    Some(clowder_protocol::TargetModelView {
        provider_id: provider_id.to_owned(),
        id: model_id.to_owned(),
        name,
        variants: project_model_variants(entry.variants.as_deref())?,
        tools: entry.tools,
    })
}

/// Maximum single NDJSON frame the shared stdio/JSON-RPC helper accepts
/// before failing closed as `FrameTooLarge`.
pub const MAX_STDIO_RPC_FRAME_BYTES: usize = 1024 * 1024;

/// Redacted failure classes of the shared stdio/JSON-RPC helper. `Display`
/// never includes frame payload, stderr or native ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdioRpcError {
    FrameTooLarge,
    NonObjectFrame,
    MalformedFrame,
    ProtocolVersion,
    PeerClosed,
    WriteFailed,
    StaleGeneration,
    UnknownRequestId,
    Timeout,
}

impl std::fmt::Display for StdioRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::FrameTooLarge => "stdio frame exceeded the bounded limit",
            Self::NonObjectFrame => "stdio frame was not a JSON object",
            Self::MalformedFrame => "stdio frame was malformed",
            Self::ProtocolVersion => "stdio peer negotiated an unsupported protocol version",
            Self::PeerClosed => "stdio peer closed the connection",
            Self::WriteFailed => "stdio write failed",
            Self::StaleGeneration => "stdio frame belongs to a stale connection generation",
            Self::UnknownRequestId => "stdio response id does not match a pending request",
            Self::Timeout => "stdio request timed out",
        };
        f.write_str(text)
    }
}

impl std::error::Error for StdioRpcError {}

/// Maximum consecutive empty lines `BoundedFrameReader::next_json` skips in
/// one call before failing closed as `MalformedFrame`.
pub const MAX_CONSECUTIVE_EMPTY_FRAMES: usize = 64;

/// Bounded NDJSON frame reader over a child's stdout. Frames are split on
/// bytes and only then decoded strictly as UTF-8; oversized frames fail closed
/// instead of growing memory.
pub struct BoundedFrameReader {
    stdout: ChildStdout,
    stop: Option<Arc<AtomicBool>>,
    buffer: Vec<u8>,
    max_frame_bytes: usize,
}

impl BoundedFrameReader {
    pub fn new(stdout: ChildStdout, max_frame_bytes: usize) -> Self {
        Self {
            stdout,
            stop: None,
            buffer: Vec::new(),
            max_frame_bytes,
        }
    }

    pub(crate) fn with_stop(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Blocking read of the next frame (call via `spawn_blocking`). Returns
    /// `Ok(None)` at EOF once the buffer is drained.
    pub fn read_frame(&mut self) -> Result<Option<Vec<u8>>, StdioRpcError> {
        loop {
            if let Some(index) = self.buffer.iter().position(|byte| *byte == b'\n') {
                if index > self.max_frame_bytes {
                    return Err(StdioRpcError::FrameTooLarge);
                }
                let mut frame: Vec<u8> = self.buffer.drain(..=index).collect();
                frame.pop();
                if frame.last() == Some(&b'\r') {
                    frame.pop();
                }
                return Ok(Some(frame));
            }
            if self.buffer.len() > self.max_frame_bytes {
                return Err(StdioRpcError::FrameTooLarge);
            }
            if let Some(stop) = &self.stop {
                if stop.load(Ordering::Acquire) {
                    return Ok(None);
                }
                // Sole reader of this pipe. POLLIN/HUP guarantees a read
                // won't wait for a full frame or a descendant to close it.
                let mut fd = libc::pollfd {
                    fd: self.stdout.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut fd, 1, 10) };
                if ready == 0
                    || (ready < 0
                        && std::io::Error::last_os_error().kind()
                            == std::io::ErrorKind::Interrupted)
                {
                    continue;
                }
                if ready < 0 {
                    return Err(StdioRpcError::PeerClosed);
                }
            }
            let mut chunk = [0u8; 8192];
            let read = self
                .stdout
                .read(&mut chunk)
                .map_err(|_| StdioRpcError::PeerClosed)?;
            if read == 0 {
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                let frame = std::mem::take(&mut self.buffer);
                return Ok(Some(frame));
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    /// Next frame parsed as a JSON object. Non-object JSON and malformed
    /// frames are safe `Incomplete` failures, never success. Empty lines are
    /// skipped in a loop with a bounded consecutive count so an empty-line
    /// flood fails closed instead of recursing or spinning forever.
    pub fn next_json(&mut self) -> Result<Option<Value>, StdioRpcError> {
        let mut empty_frames = 0usize;
        loop {
            let Some(frame) = self.read_frame()? else {
                return Ok(None);
            };
            if frame.is_empty() {
                empty_frames += 1;
                if empty_frames > MAX_CONSECUTIVE_EMPTY_FRAMES {
                    return Err(StdioRpcError::MalformedFrame);
                }
                continue;
            }
            let text = std::str::from_utf8(&frame).map_err(|_| StdioRpcError::MalformedFrame)?;
            let value: Value =
                serde_json::from_str(text).map_err(|_| StdioRpcError::MalformedFrame)?;
            if !value.is_object() {
                return Err(StdioRpcError::NonObjectFrame);
            }
            return Ok(Some(value));
        }
    }
}

/// Per-request id binding for one connection generation. Every outgoing
/// request receives a fresh numeric id; a response is accepted only when its
/// id is still pending and the generation is current. Late frames from a
/// replaced generation are dropped.
#[derive(Debug)]
pub struct RequestIdBinder {
    generation: u64,
    next_id: u64,
    pending: HashSet<u64>,
}

impl RequestIdBinder {
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            next_id: 1,
            pending: HashSet::new(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Allocate the id for the next request written on `generation`.
    pub fn bind(&mut self, generation: u64) -> Result<u64, StdioRpcError> {
        if generation != self.generation {
            return Err(StdioRpcError::StaleGeneration);
        }
        let id = self
            .next_id
            .checked_add(1)
            .ok_or(StdioRpcError::UnknownRequestId)?;
        self.next_id = id;
        self.pending.insert(id);
        Ok(id)
    }

    /// Match a response id against the pending set for `generation`.
    pub fn resolve(&mut self, id: &Value, generation: u64) -> Result<u64, StdioRpcError> {
        if generation != self.generation {
            return Err(StdioRpcError::StaleGeneration);
        }
        let id = id.as_u64().ok_or(StdioRpcError::UnknownRequestId)?;
        if self.pending.remove(&id) {
            Ok(id)
        } else {
            Err(StdioRpcError::UnknownRequestId)
        }
    }

    /// Drop every pending binding (disconnect or generation switch).
    pub fn invalidate(&mut self) {
        self.pending.clear();
    }
}

/// Fail closed unless the peer negotiated one of the explicitly supported
/// protocol versions.
pub fn require_protocol_version(
    supported: &[&str],
    found: Option<&str>,
) -> Result<(), StdioRpcError> {
    match found {
        Some(found) if supported.contains(&found) => Ok(()),
        _ => Err(StdioRpcError::ProtocolVersion),
    }
}

/// Result of a full-tree MCP cleanup. `residual` lists processes still alive
/// after SIGKILL; callers map a non-empty list to `Incomplete`.
/// `platform_supported` is `false` off Linux, where `/proc` attribution does
/// not exist: callers must treat that as fail-closed instead of a clean sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpProcessCleanupReport {
    pub matched: Vec<u32>,
    pub sigterm_sent: usize,
    pub sigkill_sent: usize,
    pub residual: Vec<u32>,
    pub platform_supported: bool,
    pub elapsed: Duration,
}

#[cfg(target_os = "linux")]
fn proc_environ_markers(pid: u32) -> Option<Vec<Vec<u8>>> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(
        environ
            .split(|byte| *byte == 0)
            .map(<[u8]>::to_vec)
            .collect(),
    )
}

#[cfg(not(target_os = "linux"))]
fn proc_environ_markers(_pid: u32) -> Option<Vec<Vec<u8>>> {
    None
}

#[cfg(target_os = "linux")]
fn proc_stat_fields(pid: u32) -> Option<(libc::pid_t, libc::pid_t, u8)> {
    // Fields after the `(comm)` token: state is field 3, pgrp field 5 and
    // ppid field 4; `comm` may contain spaces and parentheses.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.as_bytes().first().copied()?;
    let ppid: libc::pid_t = fields.next()?.parse().ok()?;
    let pgrp: libc::pid_t = fields.next()?.parse().ok()?;
    Some((ppid, pgrp, state))
}

#[cfg(not(target_os = "linux"))]
fn proc_stat_fields(_pid: u32) -> Option<(libc::pid_t, libc::pid_t, u8)> {
    None
}

#[cfg(target_os = "linux")]
fn list_proc_pids() -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn list_proc_pids() -> Vec<u32> {
    Vec::new()
}

fn process_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        match proc_stat_fields(pid) {
            // Zombies are already dead; they only wait to be reaped by their parent.
            Some((_, _, state)) => state != b'Z',
            None => false,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
}

/// Pids whose environment carries this instance's marker plus the location
/// marker (when `canonical_location` is given) and the server marker (when
/// `server_id` is given), plus every descendant still reachable through the
/// `/proc` ppid chain.
///
/// A server-scoped scan always requires a location: `(instance_id,
/// canonical_location, server_id)` is the replacement key, and a server name
/// alone would match the same-named server of every location. The invalid
/// `(location=None, server=Some)` combination therefore matches nothing
/// (fail closed); `(None, None)` is the whole-instance sweep used on shutdown.
pub(crate) fn find_mcp_process_tree(
    instance_id: &str,
    canonical_location: Option<&str>,
    server_id: Option<&str>,
) -> Vec<u32> {
    if server_id.is_some() && canonical_location.is_none() {
        return Vec::new();
    }
    let instance_marker = format!("{MCP_MARKER_INSTANCE_ENV}={instance_id}").into_bytes();
    let location_marker = canonical_location.map(|location| {
        format!(
            "{MCP_MARKER_LOCATION_ENV}={}",
            mcp_location_marker(location)
        )
        .into_bytes()
    });
    let server_marker =
        server_id.map(|server| format!("{MCP_MARKER_SERVER_ENV}={server}").into_bytes());
    let own_pid = std::process::id();
    let pids = list_proc_pids();
    let marked: HashSet<u32> = pids
        .iter()
        .copied()
        .filter(|pid| *pid != own_pid)
        .filter(|pid| {
            let Some(entries) = proc_environ_markers(*pid) else {
                return false;
            };
            entries.contains(&instance_marker)
                && location_marker
                    .as_ref()
                    .is_none_or(|marker| entries.contains(marker))
                && server_marker
                    .as_ref()
                    .is_none_or(|marker| entries.contains(marker))
        })
        .collect();
    if marked.is_empty() {
        return Vec::new();
    }
    let mut tree = marked.clone();
    loop {
        let mut grew = false;
        for pid in &pids {
            if tree.contains(pid) {
                continue;
            }
            if let Some((ppid, _, _)) = proc_stat_fields(*pid)
                && ppid > 0
                && tree.contains(&(ppid as u32))
            {
                tree.insert(*pid);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let mut result: Vec<u32> = tree.into_iter().collect();
    result.sort_unstable();
    result
}

fn signal_mcp_tree(tree: &[u32], signal: libc::c_int) -> usize {
    let own_pgid = unsafe { libc::getpgrp() };
    let mut signalled = 0usize;
    let mut groups = HashSet::new();
    for pid in tree {
        // Only signal a process group when its leader is itself part of the
        // matched tree. If an MCP child inherited a pgid whose leader is not
        // matched (e.g. `opencode serve`), group-signalling would kill the
        // whole server group instead of just the attributed pid.
        #[cfg(target_os = "linux")]
        if let Some((_, pgrp, _)) = proc_stat_fields(*pid)
            && pgrp > 1
            && pgrp != own_pgid
            && tree.contains(&(pgrp as u32))
        {
            groups.insert(pgrp);
        }
        unsafe {
            libc::kill(*pid as libc::pid_t, signal);
        }
        signalled += 1;
    }
    for group in groups {
        unsafe {
            libc::kill(-group, signal);
        }
    }
    signalled
}

/// Terminate every process attributed to `instance_id`, optionally scoped to
/// one `(canonical_location, server_id)` pair: SIGTERM the whole tree including
/// independent process groups whose leader is in the tree, wait up to
/// `term_grace`, then SIGKILL and rescan. Blocking; call through
/// `spawn_blocking`. Never signals Clowder's own process group.
#[cfg(not(target_os = "linux"))]
pub fn cleanup_mcp_processes(
    instance_id: &str,
    canonical_location: Option<&str>,
    server_id: Option<&str>,
    term_grace: Duration,
) -> McpProcessCleanupReport {
    // Without `/proc` there is no marker attribution: report explicitly that
    // the platform is unsupported so callers fail closed instead of claiming a
    // clean sweep.
    let _ = (instance_id, canonical_location, server_id, term_grace);
    McpProcessCleanupReport {
        matched: Vec::new(),
        sigterm_sent: 0,
        sigkill_sent: 0,
        residual: Vec::new(),
        platform_supported: false,
        elapsed: Duration::ZERO,
    }
}

#[cfg(target_os = "linux")]
pub fn cleanup_mcp_processes(
    instance_id: &str,
    canonical_location: Option<&str>,
    server_id: Option<&str>,
    term_grace: Duration,
) -> McpProcessCleanupReport {
    let start = Instant::now();
    let matched = find_mcp_process_tree(instance_id, canonical_location, server_id);
    if matched.is_empty() {
        return McpProcessCleanupReport {
            matched,
            sigterm_sent: 0,
            sigkill_sent: 0,
            residual: Vec::new(),
            platform_supported: true,
            elapsed: start.elapsed(),
        };
    }
    let sigterm_sent = signal_mcp_tree(&matched, libc::SIGTERM);
    let deadline = Instant::now() + term_grace;
    let mut remaining: Vec<u32> = matched
        .iter()
        .copied()
        .filter(|pid| process_alive(*pid))
        .collect();
    while !remaining.is_empty() && Instant::now() < deadline {
        std::thread::sleep(
            Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
        );
        remaining.retain(|pid| process_alive(*pid));
    }
    // Re-scan right before SIGKILL: a process can fork a descendant inside its
    // SIGTERM handler and exit; the union ensures the new descendant is also
    // killed instead of escaping into `residual`.
    let mut kill_targets: HashSet<u32> = remaining.into_iter().collect();
    kill_targets.extend(
        find_mcp_process_tree(instance_id, canonical_location, server_id)
            .into_iter()
            .filter(|pid| process_alive(*pid)),
    );
    let mut kill_list: Vec<u32> = kill_targets.into_iter().collect();
    kill_list.sort_unstable();
    let sigkill_sent = if kill_list.is_empty() {
        0
    } else {
        signal_mcp_tree(&kill_list, libc::SIGKILL)
    };
    if sigkill_sent > 0 {
        // Give the kernel a moment to reap SIGKILL before the final scan.
        std::thread::sleep(Duration::from_millis(100));
    }
    let residual = find_mcp_process_tree(instance_id, canonical_location, server_id)
        .into_iter()
        .filter(|pid| process_alive(*pid))
        .collect();
    McpProcessCleanupReport {
        matched,
        sigterm_sent,
        sigkill_sent,
        residual,
        platform_supported: true,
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
    if matches!(
        wait_until_exited(
            child,
            &mut None,
            process_group,
            Instant::now() + grace,
            Duration::from_millis(50)
        ),
        ExitWait::Exited
    ) {
        return Ok(());
    }
    kill_child_process_group(child, process_group, true);
    let _ = child.wait();
    Ok(())
}
