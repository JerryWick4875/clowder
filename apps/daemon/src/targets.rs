//! Daemon-side target selection: actual configured Agent instances for this
//! paired environment and live directory/model capability probing through the
//! unified `AdapterRegistry` / `AgentAdapter` seam. No chat, file listing or
//! execution happens here.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use clowder_protocol::{
    CapabilitySource, TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES,
    TARGET_CANCEL_TYPE, TARGET_RESPONSE_TYPE, TOOL_OPENCODE, TargetCancel, TargetInstanceView,
    TargetRequest, TargetResponse, is_known_tool, is_valid_instance_id, tool_label,
};
use serde::Deserialize;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

use crate::adapter::{
    AdapterCapabilities, AdapterFactory, AdapterLaunchOptions, AdapterLaunchRequest,
    AdapterPurpose, AdapterRegistry, AgentAdapter, CapabilitiesCache, CleanupContext, CleanupScope,
    MCP_SHELL_METACHARACTERS, NativeModelEntry, normalized_absolute_path, project_capabilities,
    project_model_for_tool, rejected_command_flag, rejected_entry_path, report_cleanup_outcomes,
    with_cleanup_context,
};
use crate::opencode::AdapterError;

const MAX_DIRECTORY_CHARS: usize = 4096;

pub const DAEMON_MAX_CONCURRENT_CHECKS: usize = 4;
pub const DAEMON_MAX_QUEUED_CHECKS: usize = 12;
pub const DAEMON_MAX_IN_FLIGHT_PER_INSTANCE: usize = 4;
pub const DAEMON_MAX_IN_FLIGHT_LIST_INSTANCES: usize = 4;
pub const DAEMON_TARGET_OUTBOUND_CAPACITY: usize = 32;

/// Controlled-launch limits for `InstanceDef` (§4.1).
pub const MAX_INSTANCE_ARGS: usize = 64;
pub const MAX_INSTANCE_ARG_BYTES: usize = 1024;
pub const MAX_ENV_ALLOWLIST: usize = 32;
pub const MAX_ENV_NAME_CHARS: usize = 64;

/// Redacted validation failure categories. Never include the rejected value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceDefError {
    InvalidId,
    DuplicateId,
    UnknownTool,
    RelativeBinary,
    ShellEntry,
    RelativeRoot,
    RelativeAllowedDirectory,
    RelativeGitMetadataRoot,
    InvalidArgs,
    InvalidEnvAllowlist,
    InvalidConfigSource,
}

impl std::fmt::Display for InstanceDefError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidId => {
                "Agent 实例标识无效。请使用 1-64 个字母、数字、点、横线或下划线，且不能是 . 或 ..。"
            }
            Self::DuplicateId => "Agent 实例标识重复，拒绝启动。",
            Self::UnknownTool => "Agent 实例配置了当前 Daemon 不支持的工具。",
            Self::RelativeBinary => "Agent 实例可执行文件必须是绝对路径。",
            Self::ShellEntry => {
                "Agent 实例可执行文件不能是 shell 或包装器入口（含软链目标），受控启动永远不经过 shell。"
            }
            Self::RelativeRoot => "Agent 实例根目录必须是绝对路径。",
            Self::RelativeAllowedDirectory => "Agent 实例允许目录必须是绝对路径。",
            Self::RelativeGitMetadataRoot => "Agent 实例允许的 Git 元数据根目录必须是绝对路径。",
            Self::InvalidArgs => {
                "Agent 实例启动参数无效：最多 64 项，每项 1-1024 字节，不能是空项、控制字符或 shell 语义。"
            }
            Self::InvalidEnvAllowlist => {
                "Agent 实例环境白名单无效：最多 32 项，按字典序去重，且只能使用该工具登记的变量名。"
            }
            Self::InvalidConfigSource => {
                "Agent 实例配置来源无效：只能声明适用于该工具的只读来源，路径或端点必须规范且不重复。"
            }
        };
        f.write_str(message)
    }
}

impl std::error::Error for InstanceDefError {}

/// Confirmed per-instance capability matrix populated by live target probing
/// (`check_directory`). Absence in the cache always means fail-closed.
pub type InstanceCapabilities = AdapterCapabilities;

/// Generation-scoped capability cache shared with `ChatService`.
pub type InstanceCapabilitiesCache = CapabilitiesCache;

/// Resolve the operating-system account name for the current effective UID
/// through `getpwuid_r`. Errors are intentionally generic and contain no raw
/// account or system data.
#[cfg(unix)]
pub fn current_system_account() -> Result<String, String> {
    use std::ffi::CStr;
    unsafe {
        let uid = libc::geteuid();
        let mut size = libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX);
        if size < 16_384 {
            size = 16_384;
        }
        let mut buffer = vec![0u8; size as usize];
        let mut passwd: libc::passwd = std::mem::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            uid,
            &mut passwd,
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() || passwd.pw_name.is_null() {
            return Err("无法确认当前有效系统账号，已拒绝目标探测。".to_owned());
        }
        let name = CStr::from_ptr(passwd.pw_name)
            .to_str()
            .map_err(|_| "无法确认当前有效系统账号，已拒绝目标探测。".to_owned())?;
        if name.is_empty() {
            return Err("无法确认当前有效系统账号，已拒绝目标探测。".to_owned());
        }
        Ok(name.to_owned())
    }
}

#[cfg(not(unix))]
pub fn current_system_account() -> Result<String, String> {
    Err("当前平台无法确认有效系统账号，已拒绝目标探测。".to_owned())
}

/// Build a redacted failure response for a probe that exceeded its total deadline.
pub fn query_failed_response(request: &TargetRequest) -> TargetResponse {
    TargetResponse {
        bot_memory_proof: None,
        supports_bot_prompt: false,
        message_type: TARGET_RESPONSE_TYPE.to_owned(),
        request_id: request.request_id.clone(),
        environment_id: request.environment_id.clone(),
        action: request.action.clone(),
        ok: false,
        instances: Vec::new(),
        instance_id: request.instance_id.clone(),
        directory: request.directory.clone(),
        canonical_directory: None,
        models: Vec::new(),
        interactions: Vec::new(),
        supports_interrupt: false,
        supports_delegation: false,
        capabilities: None,
        error: Some("query_failed".to_owned()),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstancesFile {
    pub instances: Vec<InstanceDef>,
}

/// Controlled read-only configuration source declared by an instance. Only the
/// kinds applicable to `InstanceDef.tool` are accepted; every kind binds to
/// exactly one tool so a Codex credential cannot be mounted into OpenCode.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigSource {
    pub kind: ConfigSourceKind,
    #[serde(default)]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub endpoint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSourceKind {
    /// `opencode.json` inside the instance `root`, referenced through the
    /// `OPENCODE_CONFIG` entry point V04 confirmed. `opencode.local.json` is
    /// rejected explicitly.
    OpencodeProject,
    /// Absolute, normalized, read-only global `opencode.json`.
    OpencodeGlobal,
    /// Absolute, normalized, read-only Codex `auth.json`; consumed by the
    /// Codex adapter (#96) as a read-only mount, never copied.
    CodexAuthReadOnlyMount,
    /// Absolute, normalized, read-only Hermes `config.yaml` (#97).
    HermesConfigReadOnly,
    /// Absolute, normalized read-only link to the Hermes `installs` directory.
    HermesInstallsReadOnlyLink,
    /// Loopback credential broker endpoint; never carries a path.
    CredentialBrokerLoopback,
}

impl ConfigSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpencodeProject => "opencode_project",
            Self::OpencodeGlobal => "opencode_global",
            Self::CodexAuthReadOnlyMount => "codex_auth_read_only_mount",
            Self::HermesConfigReadOnly => "hermes_config_read_only",
            Self::HermesInstallsReadOnlyLink => "hermes_installs_read_only_link",
            Self::CredentialBrokerLoopback => "credential_broker_loopback",
        }
    }

    /// The only tool allowed to declare this kind; `None` means any known tool.
    pub fn allowed_tool(self) -> Option<&'static str> {
        match self {
            Self::OpencodeProject | Self::OpencodeGlobal => Some(TOOL_OPENCODE),
            Self::CodexAuthReadOnlyMount => Some(crate::adapter::PROVIDER_ID_CODEX),
            Self::HermesConfigReadOnly | Self::HermesInstallsReadOnlyLink => {
                Some(crate::adapter::PROVIDER_ID_HERMES)
            }
            Self::CredentialBrokerLoopback => None,
        }
    }

    /// Required file or directory name for path-bound kinds.
    fn required_file_name(self) -> Option<&'static str> {
        match self {
            Self::OpencodeProject | Self::OpencodeGlobal => Some("opencode.json"),
            Self::CodexAuthReadOnlyMount => Some("auth.json"),
            Self::HermesConfigReadOnly => Some("config.yaml"),
            Self::HermesInstallsReadOnlyLink => Some("installs"),
            Self::CredentialBrokerLoopback => None,
        }
    }
}

/// One Agent instance this Daemon may launch. Every new field has a serde
/// default so older `instances.json` files and test literals still load.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceDef {
    pub id: String,
    #[serde(default = "default_tool")]
    pub tool: String,
    pub binary: PathBuf,
    /// Controlled launch arguments appended after the tool's own base argv.
    #[serde(default)]
    pub args: Vec<String>,
    /// Launcher-provided environment names the instance opts into. Values never
    /// come from the host environment.
    #[serde(default)]
    pub env_allowlist: Vec<String>,
    /// Read-only configuration sources bound to this tool.
    #[serde(default)]
    pub config_sources: Vec<ConfigSource>,
    pub root: PathBuf,
    #[serde(default)]
    pub allowed_directories: Vec<PathBuf>,
    #[serde(default)]
    pub allowed_git_metadata_roots: Vec<PathBuf>,
    #[serde(default)]
    pub system_account: Option<String>,
}

fn default_tool() -> String {
    TOOL_OPENCODE.to_owned()
}

/// Environment names no instance may allowlist: the launcher generates them
/// per instance/session, or they would re-introduce host control or
/// credentials into the child.
pub const RESERVED_ENV_EXACT: &[&str] = &[
    "HOME",
    "CODEX_HOME",
    "HERMES_HOME",
    "OPENCODE_PASSWORD",
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_CONTENT",
    "LITELLM_API_KEY",
    "LITELLM_BASE_URL",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "PATH",
    "SHELL",
    "BASH_ENV",
];
pub const RESERVED_ENV_PREFIXES: &[&str] = &["XDG_", "OPENCODE_", "LITELLM_", "CODEX_", "HERMES_"];
pub const RESERVED_ENV_SUFFIX: &str = "_API_KEY";

/// Per-tool table of environment names the controlled launcher can provide a
/// value for. A name outside this table is rejected even if it is not
/// reserved, because no launcher could supply it without the host environment.
pub fn allowed_env_names(tool: &str) -> &'static [&'static str] {
    match tool {
        TOOL_OPENCODE => &[
            "LANG",
            "OPENCODE_DISABLE_AUTOUPDATE",
            "OPENCODE_DISABLE_DEFAULT_PLUGINS",
            "OPENCODE_DISABLE_MODELS_FETCH",
            "TMPDIR",
        ],
        _ => &[],
    }
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase()
        && name.chars().count() <= MAX_ENV_NAME_CHARS
        && chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}

fn env_name_reserved(name: &str, tool: &str) -> bool {
    if allowed_env_names(tool).contains(&name) {
        return false;
    }
    RESERVED_ENV_EXACT.contains(&name)
        || RESERVED_ENV_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || name.ends_with(RESERVED_ENV_SUFFIX)
}

fn valid_launch_arg(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    // The launcher fixes `--hostname 127.0.0.1 --port 0`; an instance must not
    // override the loopback listener through `args`.
    let overrides_loopback = lower == "--hostname"
        || lower.starts_with("--hostname=")
        || lower == "--port"
        || lower.starts_with("--port=");
    !arg.is_empty()
        && arg.len() <= MAX_INSTANCE_ARG_BYTES
        && arg.trim() == arg
        && !arg.chars().any(char::is_control)
        && !rejected_command_flag(arg)
        && !overrides_loopback
        && !MCP_SHELL_METACHARACTERS
            .iter()
            .any(|marker| arg.contains(marker))
}

/// Maximum size of a declared read-only `opencode.json` read during
/// validation.
pub const MAX_OPENCODE_STATIC_CONFIG_BYTES: u64 = 1024 * 1024;

/// Read-only validation of a declared static OpenCode configuration: bounded
/// regular file, valid JSON object, and no top-level `mcp` key (either
/// `mcp.servers` or the deprecated `mcp.<name>` shape). A static config must
/// never spawn an MCP child outside the D1 `env -i` wrapper that carries
/// `OPENCODE_PASSWORD` and provider credentials.
pub fn opencode_static_config_allowed(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() > MAX_OPENCODE_STATIC_CONFIG_BYTES {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(serde_json::Value::Object(object)) = serde_json::from_slice(&bytes) else {
        return false;
    };
    !object.contains_key("mcp")
}

/// Reject a shell / wrapper entry point by its declared basename or, when the
/// path resolves, by the canonical target's basename (catching a symlink such
/// as `/opt/x -> /bin/bash`). A missing path keeps the declared-name result so
/// load semantics for not-yet-installed binaries stay unchanged.
fn shell_basename(path: &Path) -> bool {
    rejected_entry_path(path)
}

fn valid_broker_endpoint(endpoint: &str) -> bool {
    let Some(rest) = endpoint
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| endpoint.strip_prefix("http://[::1]:"))
    else {
        return false;
    };
    // Digits only: no userinfo, path, query or fragment can survive this.
    !rest.is_empty()
        && rest.bytes().all(|byte| byte.is_ascii_digit())
        && rest.parse::<u16>().is_ok_and(|port| port != 0)
}

fn validate_config_source(
    def: &InstanceDef,
    source: &ConfigSource,
    inspect_contents: bool,
) -> Result<(), InstanceDefError> {
    if source
        .kind
        .allowed_tool()
        .is_some_and(|tool| tool != def.tool)
    {
        return Err(InstanceDefError::InvalidConfigSource);
    }
    if source.kind == ConfigSourceKind::CredentialBrokerLoopback {
        if source.path.is_some() {
            return Err(InstanceDefError::InvalidConfigSource);
        }
        let Some(endpoint) = source.endpoint.as_deref() else {
            return Err(InstanceDefError::InvalidConfigSource);
        };
        if !valid_broker_endpoint(endpoint) {
            return Err(InstanceDefError::InvalidConfigSource);
        }
        return Ok(());
    }
    if source.endpoint.is_some() {
        return Err(InstanceDefError::InvalidConfigSource);
    }
    let Some(path) = source.path.as_deref() else {
        return Err(InstanceDefError::InvalidConfigSource);
    };
    if path
        .to_str()
        .is_none_or(|text| text.chars().any(char::is_control))
    {
        return Err(InstanceDefError::InvalidConfigSource);
    }
    let file_name = path.file_name().and_then(|name| name.to_str());
    if source.kind == ConfigSourceKind::OpencodeProject {
        // Safe relative path inside `root`; `..`, absolute prefixes and the
        // unrecognized `opencode.local.json` are all rejected.
        if path.is_absolute()
            || path
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
            || file_name != Some("opencode.json")
        {
            return Err(InstanceDefError::InvalidConfigSource);
        }
        let Ok(root) = std::fs::canonicalize(&def.root) else {
            return Err(InstanceDefError::InvalidConfigSource);
        };
        let Ok(canonical) = std::fs::canonicalize(root.join(path)) else {
            return Err(InstanceDefError::InvalidConfigSource);
        };
        if !canonical.starts_with(&root)
            || !canonical.is_file()
            || canonical.file_name().and_then(|name| name.to_str()) != Some("opencode.json")
            || (inspect_contents && !opencode_static_config_allowed(&canonical))
        {
            return Err(InstanceDefError::InvalidConfigSource);
        }
        return Ok(());
    }
    let Some(required) = source.kind.required_file_name() else {
        return Err(InstanceDefError::InvalidConfigSource);
    };
    if file_name != Some(required) || !normalized_absolute_path(path) {
        return Err(InstanceDefError::InvalidConfigSource);
    }
    let Ok(canonical) = std::fs::canonicalize(path) else {
        return Err(InstanceDefError::InvalidConfigSource);
    };
    if canonical != path {
        return Err(InstanceDefError::InvalidConfigSource);
    }
    match source.kind {
        ConfigSourceKind::HermesInstallsReadOnlyLink => {
            if !canonical.is_dir() || canonical == Path::new("/") {
                return Err(InstanceDefError::InvalidConfigSource);
            }
            // Never point at the host `$HOME` itself or any of its ancestors.
            if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                let home = std::fs::canonicalize(&home).unwrap_or(home);
                if home.starts_with(&canonical) {
                    return Err(InstanceDefError::InvalidConfigSource);
                }
            }
        }
        ConfigSourceKind::OpencodeGlobal => {
            if !canonical.is_file()
                || (inspect_contents && !opencode_static_config_allowed(&canonical))
            {
                return Err(InstanceDefError::InvalidConfigSource);
            }
        }
        _ => {
            if !canonical.is_file() {
                return Err(InstanceDefError::InvalidConfigSource);
            }
        }
    }
    Ok(())
}

/// Validate one instance definition against the controlled-launch rules:
/// tool/label table, shell-free argv, bounded and tool-registered
/// `env_allowlist`, and tool-bound read-only configuration sources.
pub fn validate_instance_def(def: &InstanceDef) -> Result<(), InstanceDefError> {
    validate_definition(def, true)
}

fn validate_definition(def: &InstanceDef, inspect_contents: bool) -> Result<(), InstanceDefError> {
    if !is_valid_instance_id(&def.id) {
        return Err(InstanceDefError::InvalidId);
    }
    if !is_known_tool(&def.tool) || tool_label(&def.tool).is_none() {
        return Err(InstanceDefError::UnknownTool);
    }
    if !def.binary.is_absolute() {
        return Err(InstanceDefError::RelativeBinary);
    }
    if shell_basename(&def.binary) {
        return Err(InstanceDefError::ShellEntry);
    }
    if def.args.len() > MAX_INSTANCE_ARGS || def.args.iter().any(|arg| !valid_launch_arg(arg)) {
        return Err(InstanceDefError::InvalidArgs);
    }
    if def.env_allowlist.len() > MAX_ENV_ALLOWLIST {
        return Err(InstanceDefError::InvalidEnvAllowlist);
    }
    let allowed = allowed_env_names(&def.tool);
    let mut previous: Option<&str> = None;
    for name in &def.env_allowlist {
        let sorted = previous.is_none_or(|previous| previous < name.as_str());
        if !valid_env_name(name)
            || !sorted
            || env_name_reserved(name, &def.tool)
            || !allowed.contains(&name.as_str())
        {
            return Err(InstanceDefError::InvalidEnvAllowlist);
        }
        previous = Some(name.as_str());
    }
    let mut seen_sources = HashSet::new();
    let mut seen_kinds = HashSet::new();
    for source in &def.config_sources {
        if !seen_sources.insert((source.kind, source.path.clone(), source.endpoint.clone())) {
            return Err(InstanceDefError::InvalidConfigSource);
        }
        // File/directory sources are singular per kind (a project config, a
        // global config, a credential mount, a Hermes config and an installs
        // link); only distinct loopback broker endpoints may repeat a kind.
        if source.kind != ConfigSourceKind::CredentialBrokerLoopback
            && !seen_kinds.insert(source.kind)
        {
            return Err(InstanceDefError::InvalidConfigSource);
        }
        validate_config_source(def, source, inspect_contents)?;
    }
    if !def.root.is_absolute() {
        return Err(InstanceDefError::RelativeRoot);
    }
    for dir in &def.allowed_directories {
        if !dir.is_absolute() {
            return Err(InstanceDefError::RelativeAllowedDirectory);
        }
    }
    for dir in &def.allowed_git_metadata_roots {
        if !dir.is_absolute() {
            return Err(InstanceDefError::RelativeGitMetadataRoot);
        }
    }
    Ok(())
}

/// Load and validate the explicit instance catalog. Unknown tools or malformed
/// identifiers are rejected instead of being scheduled by guesswork.
pub fn load_instances(path: &Path) -> Result<Vec<InstanceDef>, String> {
    let bytes = std::fs::read(path)
        .map_err(|_| "无法读取 Agent 实例配置，请检查 --instances 路径。".to_owned())?;
    let file: InstancesFile = serde_json::from_slice(&bytes)
        .map_err(|_| "Agent 实例配置格式无效，无法启动连接。".to_owned())?;
    let mut seen = HashSet::new();
    for def in &file.instances {
        if !is_valid_instance_id(&def.id) {
            return Err(InstanceDefError::InvalidId.to_string());
        }
        if !seen.insert(def.id.as_str()) {
            return Err(InstanceDefError::DuplicateId.to_string());
        }
        validate_instance_def(def).map_err(|error| error.to_string())?;
    }
    Ok(file.instances)
}

/// Offline input is the public catalog only. Never read tool configuration
/// bodies, probe tools, or accept paths with a symlink component.
pub fn check_instances(input: impl std::io::Read) -> Result<(), &'static str> {
    checked_instances(input)
        .map(|_| ())
        .map_err(|err| err.summary)
}

/// Only list validated public identifiers after the entire catalog passes.
pub fn explain_instances(input: impl std::io::Read) -> Result<String, String> {
    let file = checked_instances(input).map_err(|err| err.detail)?;
    if file.instances.is_empty() {
        return Err("请在 instances 中至少声明一个工具实例。".to_owned());
    }
    let mut report = String::new();
    for (index, def) in file.instances.iter().enumerate() {
        let number = index + 1;
        if def.allowed_directories.is_empty() {
            return Err(format!(
                "实例 {number}，请在 allowed_directories 中至少授权一个工作目录。"
            ));
        }
        // Launch creates isolated runtime directories under root. Check access
        // without creating a probe file or requiring write access for cold backups.
        #[cfg(unix)]
        if !writable_root(&def.root) {
            return Err(format!(
                "实例 {number}，请将 root 设为当前账号可写的实例根目录。"
            ));
        }
        let account = if def.system_account.is_some() {
            "账号匹配"
        } else {
            "使用当前账号"
        };
        report.push_str(&format!(
            "实例 {number} {} ({}) 本地检查通过，{account}，程序可执行，根目录可读写，授权目录 {} 项通过。\n",
            def.id, def.tool, def.allowed_directories.len()
        ));
    }
    report.push_str("未检查模型是否可用。首次接入请先 pair，已配对请用 connect --instances 指定同一份配置，在线后到 Web 校验目标。");
    Ok(report)
}

#[cfg(unix)]
fn writable_root(root: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = CString::new(root.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: path remains a live, NUL-terminated string for the call.
    unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::W_OK, libc::AT_EACCESS) == 0 }
}

struct InstanceCheckError {
    // The default output is part of the offline diagnostic contract.
    summary: &'static str,
    detail: String,
}

fn catalog_format_hint(err: &serde_json::Error) -> String {
    // Parser messages may contain arbitrary input. Only name known required
    // fields and fall back to the location for any other diagnostic.
    let location = format!("实例 JSON 第 {} 行第 {} 列", err.line(), err.column());
    let message = err.to_string();
    for field in ["instances", "id", "binary", "root", "kind"] {
        if message.starts_with(&format!("missing field `{field}`")) {
            return format!("{location}，请补充 {field} 字段。");
        }
    }
    format!("{location} 有误，请核对 instances 数组中各项的 JSON 语法、字段名和类型。")
}

fn definition_hint(def: &InstanceDef, error: InstanceDefError) -> String {
    if error == InstanceDefError::InvalidConfigSource {
        for (index, source) in def.config_sources.iter().enumerate() {
            let (field, missing) = if source.kind == ConfigSourceKind::CredentialBrokerLoopback {
                ("endpoint", source.endpoint.is_none())
            } else {
                ("path", source.path.is_none())
            };
            if missing {
                return format!("请为 config_sources 第 {} 项补充 {field} 字段。", index + 1);
            }
        }
    }
    error.to_string()
}

fn checked_instances(input: impl std::io::Read) -> Result<InstancesFile, InstanceCheckError> {
    const INVALID: &str = "实例配置无效，请核对格式、工具、路径和唯一标识";
    let file: InstancesFile = serde_json::from_reader(input).map_err(|err| InstanceCheckError {
        summary: INVALID,
        detail: catalog_format_hint(&err),
    })?;
    let account = current_system_account().map_err(|_| InstanceCheckError {
        summary: "实例配置未检查，请确认系统账号",
        detail: "无法确认当前系统账号，请切换到实例所属的普通账号重试。".to_owned(),
    })?;
    let mut seen = HashSet::new();
    for (index, def) in file.instances.iter().enumerate() {
        let problem = |summary, detail: &str| InstanceCheckError {
            summary,
            detail: format!("实例 {}，{detail}", index + 1),
        };
        if def
            .system_account
            .as_ref()
            .is_some_and(|name| name != &account)
        {
            return Err(problem(
                "实例配置账号不符，请使用实例所属账号",
                "system_account 与当前账号不符，请使用实例所属账号并用 id -un 核对。",
            ));
        }
        if !seen.insert(&def.id) {
            return Err(problem(INVALID, "id 重复，请为每个实例设置唯一标识。"));
        }
        if !normalized_absolute_path(&def.binary) {
            return Err(problem(INVALID, "请将 binary 设为程序的规范绝对路径。"));
        }
        if !clowder_offline::readable(&def.binary, false)
            || !crate::adapter::executable_present(&def.binary)
        {
            return Err(problem(
                "实例程序缺失或不可执行，请检查安装和路径权限",
                "请核对 binary 指向已安装且可读、可执行的程序，使用不含符号链接的绝对路径。",
            ));
        }
        for (field, dirs) in [
            ("root", std::slice::from_ref(&def.root)),
            ("allowed_directories", def.allowed_directories.as_slice()),
            (
                "allowed_git_metadata_roots",
                def.allowed_git_metadata_roots.as_slice(),
            ),
        ] {
            for (i, dir) in dirs.iter().enumerate() {
                if !clowder_offline::readable(dir, true) || !dir.is_dir() {
                    return Err(problem(
                        "实例配置目录缺失或不可用，请核对目录路径和权限",
                        &format!(
                            "请核对 {field} 第 {} 项是已存在、可读且可进入的目录，使用不含符号链接的绝对路径。",
                            i + 1
                        ),
                    ));
                }
            }
        }
        for (i, source) in def.config_sources.iter().enumerate() {
            if let Some(path) = &source.path
                && !clowder_offline::readable(
                    &def.root.join(path),
                    source.kind == ConfigSourceKind::HermesInstallsReadOnlyLink,
                )
            {
                return Err(problem(
                    INVALID,
                    &format!(
                        "请核对 config_sources 第 {} 项的路径和读取权限，避免符号链接。",
                        i + 1
                    ),
                ));
            }
        }
        validate_definition(def, false)
            .map_err(|error| problem(INVALID, &definition_hint(def, error)))?;
    }
    Ok(file)
}

struct InstanceAdapterSlot {
    adapter: Option<Arc<dyn AgentAdapter>>,
    closed: bool,
}

struct RuntimeInstance {
    def: InstanceDef,
    slot: tokio::sync::Mutex<InstanceAdapterSlot>,
}

/// Actual instances belonging to this paired environment identity, keyed by
/// the environment and system account from the pairing announcement.
///
/// Connection-scoped: probes and cached probe adapters belong to a single WSS
/// connection and are dropped/stopped on reconnect without disturbing running
/// `ChatService` turns.
pub struct TargetRegistry {
    environment_id: String,
    system_account: String,
    actual_account: Option<String>,
    account_error: Option<&'static str>,
    instances: Vec<RuntimeInstance>,
    instance_indices: HashMap<String, usize>,
    adapter_registry: Arc<AdapterRegistry>,
    capabilities_cache: InstanceCapabilitiesCache,
    connection_generation: AtomicU64,
    cleanup_scope: Arc<CleanupScope>,
    closed: AtomicBool,
}

impl TargetRegistry {
    pub fn new(
        environment_id: impl Into<String>,
        paired_system_account: impl Into<String>,
        definitions: Vec<InstanceDef>,
    ) -> Self {
        let paired_account = paired_system_account.into();
        let (actual_account, account_error) = match current_system_account() {
            Ok(actual) if actual == paired_account => (Some(actual), None),
            Ok(_) => (None, Some("execution_account_mismatch")),
            Err(_) => (None, Some("execution_account_unavailable")),
        };
        let instances: Vec<RuntimeInstance> = definitions
            .into_iter()
            .map(|def| RuntimeInstance {
                def,
                slot: tokio::sync::Mutex::new(InstanceAdapterSlot {
                    adapter: None,
                    closed: false,
                }),
            })
            .collect();
        let mut instance_indices = HashMap::with_capacity(instances.len());
        for (index, item) in instances.iter().enumerate() {
            // Keep the first occurrence to match the previous linear lookup
            // semantics for duplicate definitions.
            instance_indices.entry(item.def.id.clone()).or_insert(index);
        }
        Self {
            environment_id: environment_id.into(),
            system_account: paired_account,
            actual_account,
            account_error,
            instances,
            instance_indices,
            adapter_registry: Arc::new(AdapterRegistry::with_builtin_tools()),
            capabilities_cache: CapabilitiesCache::new(),
            connection_generation: AtomicU64::new(0),
            cleanup_scope: CleanupScope::new(),
            closed: AtomicBool::new(false),
        }
    }

    /// Inject a custom `AdapterRegistry` (for fake adapters in tests or
    /// additional tool factories).
    pub fn with_adapter_registry(mut self, registry: Arc<AdapterRegistry>) -> Self {
        self.adapter_registry = registry;
        self
    }

    /// Share the generation-scoped capabilities cache with `ChatService` so
    /// probes and chat acknowledgements/sync stay consistent and fail closed
    /// across generation switches.
    pub fn with_capabilities_cache(mut self, cache: InstanceCapabilitiesCache) -> Self {
        self.capabilities_cache = cache;
        self
    }

    /// Pin this connection-scoped registry to a specific connection generation
    /// so stale probes can never overwrite a newer connection's capabilities.
    pub fn with_connection_generation(self, generation: u64) -> Self {
        self.connection_generation
            .store(generation, Ordering::Release);
        self
    }

    /// Update the pinned connection generation after handshake completes.
    pub fn set_connection_generation(&mut self, generation: u64) {
        self.set_connection_generation_shared(generation);
    }

    /// Shared-reference variant used by the connection loop before probes run.
    pub fn set_connection_generation_shared(&self, generation: u64) {
        self.connection_generation
            .store(generation, Ordering::Release);
    }

    fn effective_generation(&self) -> u64 {
        let pinned = self.connection_generation.load(Ordering::Acquire);
        if pinned == 0 {
            self.capabilities_cache.current_generation()
        } else {
            pinned
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn instance_count(&self) -> usize {
        self.instances.len()
    }

    fn instance_index(&self, instance_id: &str) -> Option<usize> {
        self.instance_indices.get(instance_id).copied()
    }

    /// Server-assigned connection generation the active handshake announced.
    /// Capability projections are only emitted when it is known so the Server
    /// can bind them to the exact generation it issued.
    pub fn projection_generation(&self) -> Option<u64> {
        self.capabilities_cache.server_generation()
    }

    pub fn probed_capabilities(&self, instance_id: &str) -> Option<InstanceCapabilities> {
        let generation = self.effective_generation();
        self.capabilities_cache
            .get_instance(generation, instance_id)
    }

    fn record_capabilities(
        &self,
        generation: u64,
        instance_id: &str,
        capabilities: AdapterCapabilities,
    ) {
        self.capabilities_cache
            .set_instance(generation, instance_id, capabilities);
    }

    fn clear_capabilities(&self, generation: u64, instance_id: &str) {
        self.capabilities_cache
            .clear_instance(generation, instance_id);
    }

    /// Redacted local identity diagnostic exposed to the connection loop.
    pub fn account_error(&self) -> Option<&'static str> {
        self.account_error
    }

    /// Connection-owned cleanup scope: only probe work started on this
    /// connection registers here; chat adapters and other connections never
    /// extend this connection's drain.
    pub fn cleanup_scope(&self) -> Arc<CleanupScope> {
        Arc::clone(&self.cleanup_scope)
    }

    /// Stop and drop a cached probe adapter for one instance after a timed-out probe.
    pub async fn clear_adapter_shared(&self, instance_id: &str) {
        let generation = self.effective_generation();
        self.clear_capabilities(generation, instance_id);
        if let Some(index) = self.instance_index(instance_id) {
            let adapter = {
                let mut slot = self.instances[index].slot.lock().await;
                slot.adapter.take()
            };
            if let Some(adapter) = adapter {
                adapter.shutdown().await;
            }
        }
    }

    /// Compatibility `&mut self` wrapper for existing callers.
    pub async fn clear_adapter(&mut self, instance_id: &str) {
        self.clear_adapter_shared(instance_id).await;
    }

    /// Bounded, parallel shutdown of all probe adapters owned by this
    /// connection-scoped registry. Never stops `ChatService`-owned execution
    /// adapters.
    pub async fn shutdown_shared(&self) {
        self.closed.store(true, Ordering::Release);
        let mut adapters = Vec::new();
        for item in &self.instances {
            let mut slot = item.slot.lock().await;
            slot.closed = true;
            if let Some(adapter) = slot.adapter.take() {
                adapters.push(adapter);
            }
        }
        futures_util::future::join_all(adapters.iter().map(|adapter| adapter.shutdown())).await;
        // Drain only cleanup handles owned by this connection's probe tasks;
        // unrelated chat cleanups and cleanups registered later by other
        // owners are never included.
        let outcomes = self.cleanup_scope.wait_all().await;
        report_cleanup_outcomes(&outcomes);
    }

    /// Compatibility `&mut self` wrapper for existing callers.
    pub async fn shutdown(&mut self) {
        self.shutdown_shared().await;
    }

    fn error_response(
        &self,
        request: &TargetRequest,
        error: &'static str,
        instance_id: Option<String>,
        directory: Option<String>,
    ) -> TargetResponse {
        TargetResponse {
            bot_memory_proof: None,
            supports_bot_prompt: false,
            message_type: TARGET_RESPONSE_TYPE.to_owned(),
            request_id: request.request_id.clone(),
            environment_id: request.environment_id.clone(),
            action: request.action.clone(),
            ok: false,
            instances: Vec::new(),
            instance_id,
            directory,
            canonical_directory: None,
            models: Vec::new(),
            interactions: Vec::new(),
            supports_interrupt: false,
            supports_delegation: false,
            capabilities: None,
            error: Some(error.to_owned()),
        }
    }

    fn precheck_request(
        &self,
        request: &TargetRequest,
    ) -> Result<PrecheckedRequest, Box<TargetResponse>> {
        if request.message_type != clowder_protocol::TARGET_REQUEST_TYPE {
            return Err(Box::new(self.error_response(
                request,
                "invalid_request",
                None,
                None,
            )));
        }
        if request.environment_id != self.environment_id {
            return Err(Box::new(self.error_response(
                request,
                "environment_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            )));
        }
        if let Some(error) = self.account_error {
            return Err(Box::new(self.error_response(
                request,
                error,
                request.instance_id.clone(),
                request.directory.clone(),
            )));
        }
        let Some(expected_account) = request.expected_system_account.as_deref() else {
            return Err(Box::new(self.error_response(
                request,
                "execution_account_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            )));
        };
        let Some(actual_account) = self.actual_account.as_deref() else {
            return Err(Box::new(self.error_response(
                request,
                "execution_account_unavailable",
                request.instance_id.clone(),
                request.directory.clone(),
            )));
        };
        if expected_account != self.system_account || self.system_account != actual_account {
            return Err(Box::new(self.error_response(
                request,
                "execution_account_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            )));
        }
        match request.action.as_str() {
            TARGET_ACTION_LIST_INSTANCES => Ok(PrecheckedRequest::List),
            TARGET_ACTION_CHECK_DIRECTORY => {
                let probe_generation = self.effective_generation();
                let Some(instance_id) = request.instance_id.clone() else {
                    return Err(Box::new(self.error_response(
                        request,
                        "invalid_request",
                        None,
                        request.directory.clone(),
                    )));
                };
                let Some(directory_text) = request.directory.clone() else {
                    return Err(Box::new(self.error_response(
                        request,
                        "invalid_request",
                        Some(instance_id),
                        None,
                    )));
                };
                if !valid_directory_text(&directory_text) {
                    return Err(Box::new(self.error_response(
                        request,
                        "invalid_directory",
                        Some(instance_id),
                        Some(directory_text),
                    )));
                }
                let Some(index) = self.instance_index(&instance_id) else {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return Err(Box::new(self.error_response(
                        request,
                        "instance_not_found",
                        Some(instance_id),
                        Some(directory_text),
                    )));
                };
                let actual = self
                    .actual_account
                    .as_deref()
                    .unwrap_or(&self.system_account);
                if let Some(account) = self.instances[index].def.system_account.as_deref()
                    && account != actual
                {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return Err(Box::new(self.error_response(
                        request,
                        "account_mismatch",
                        Some(instance_id),
                        Some(directory_text),
                    )));
                }
                let Some(factory) = self.adapter_registry.get(&self.instances[index].def.tool)
                else {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return Err(Box::new(self.error_response(
                        request,
                        "tool_unavailable",
                        Some(instance_id),
                        Some(directory_text),
                    )));
                };
                Ok(PrecheckedRequest::Check(PrecheckedCheck {
                    index,
                    instance_id,
                    directory_text,
                    factory,
                }))
            }
            _ => Err(Box::new(self.error_response(
                request,
                "invalid_request",
                None,
                None,
            ))),
        }
    }

    pub async fn handle(&mut self, request: TargetRequest) -> TargetResponse {
        self.handle_shared(request).await
    }

    pub async fn handle_shared(&self, request: TargetRequest) -> TargetResponse {
        match self.precheck_request(&request) {
            Ok(PrecheckedRequest::List) => self.list_instances_shared(&request),
            Ok(PrecheckedRequest::Check(check)) => {
                self.check_directory_shared(&request, &check).await
            }
            Err(response) => *response,
        }
    }

    pub fn list_instances_shared(&self, request: &TargetRequest) -> TargetResponse {
        let instances = self
            .instances
            .iter()
            .filter(|item| {
                let actual = self
                    .actual_account
                    .as_deref()
                    .unwrap_or(&self.system_account);
                item.def
                    .system_account
                    .as_deref()
                    .is_none_or(|account| account == actual)
            })
            .map(|item| {
                let factory = self.adapter_registry.get(&item.def.tool);
                let available = factory
                    .as_ref()
                    .is_some_and(|factory| factory.is_available(&item.def));
                let supports_delegation = available
                    && self
                        .probed_capabilities(&item.def.id)
                        .is_some_and(|caps| caps.supports_delegation);
                TargetInstanceView {
                    supports_bot_prompt: available
                        && factory.is_some_and(|factory| factory.supports_bot_prompt(&item.def)),
                    id: item.def.id.clone(),
                    tool: item.def.tool.clone(),
                    tool_label: self.adapter_registry.tool_label(&item.def.tool),
                    system_account: self
                        .actual_account
                        .clone()
                        .unwrap_or_else(|| self.system_account.clone()),
                    status: if available {
                        "available".to_owned()
                    } else {
                        "not_installed".to_owned()
                    },
                    supports_delegation,
                }
            })
            .collect();
        TargetResponse {
            bot_memory_proof: None,
            supports_bot_prompt: false,
            message_type: TARGET_RESPONSE_TYPE.to_owned(),
            request_id: request.request_id.clone(),
            environment_id: self.environment_id.clone(),
            action: request.action.clone(),
            ok: true,
            instances,
            instance_id: None,
            directory: None,
            canonical_directory: None,
            models: Vec::new(),
            interactions: Vec::new(),
            supports_interrupt: false,
            supports_delegation: false,
            capabilities: None,
            error: None,
        }
    }

    fn validate_check_directory(
        &self,
        request: &TargetRequest,
        check: &PrecheckedCheck,
    ) -> Result<(PathBuf, String), Box<TargetResponse>> {
        let def = &self.instances[check.index].def;
        let directory = Path::new(&check.directory_text);
        let canonical = match check.factory.validate_directory(def, directory) {
            Ok(path) => path,
            Err(AdapterError::InvalidDirectory(_)) => {
                return Err(Box::new(self.error_response(
                    request,
                    "invalid_directory",
                    Some(check.instance_id.clone()),
                    Some(check.directory_text.clone()),
                )));
            }
            Err(_) => {
                return Err(Box::new(self.error_response(
                    request,
                    "query_failed",
                    Some(check.instance_id.clone()),
                    Some(check.directory_text.clone()),
                )));
            }
        };
        let Some(canonical_text) = canonical.to_str().map(ToOwned::to_owned) else {
            return Err(Box::new(self.error_response(
                request,
                "invalid_directory",
                Some(check.instance_id.clone()),
                Some(check.directory_text.clone()),
            )));
        };
        Ok((canonical, canonical_text))
    }

    async fn check_directory_shared(
        &self,
        request: &TargetRequest,
        check: &PrecheckedCheck,
    ) -> TargetResponse {
        let (canonical, canonical_text) = match self.validate_check_directory(request, check) {
            Ok(paths) => paths,
            Err(response) => return *response,
        };
        let mut slot = self.instances[check.index].slot.lock().await;
        if slot.closed || self.is_closed() {
            return query_failed_response(request);
        }
        self.run_launch_and_probe(request, check, canonical, canonical_text, &mut slot)
            .await
    }

    async fn run_launch_and_probe(
        &self,
        request: &TargetRequest,
        check: &PrecheckedCheck,
        canonical: PathBuf,
        canonical_text: String,
        slot: &mut InstanceAdapterSlot,
    ) -> TargetResponse {
        let probe_generation = self.effective_generation();
        let instance_id = check.instance_id.clone();
        let directory_text = check.directory_text.clone();
        let def = &self.instances[check.index].def;
        let factory = &check.factory;

        // Recover from a previously launched process that exited unexpectedly.
        if slot
            .adapter
            .as_ref()
            .is_some_and(|adapter| adapter.process_exited())
            && let Some(dead) = slot.adapter.take()
        {
            self.clear_capabilities(probe_generation, &instance_id);
            dead.shutdown().await;
        }

        if slot.adapter.is_none() {
            if !factory.is_available(def) {
                self.clear_capabilities(probe_generation, &instance_id);
                return self.error_response(
                    request,
                    "not_installed",
                    Some(instance_id),
                    Some(directory_text),
                );
            }
            let launch_options = AdapterLaunchOptions::default();
            let launch_request = AdapterLaunchRequest {
                def,
                purpose: AdapterPurpose::Probe,
                model: None,
                session_id: None,
                launch_options: &launch_options,
            };
            match factory.launch(launch_request).await {
                Ok(adapter) => slot.adapter = Some(adapter),
                Err(AdapterError::NotInstalled) => {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return self.error_response(
                        request,
                        "not_installed",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
                Err(AdapterError::LoginUnavailable(_)) => {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return self.error_response(
                        request,
                        "login_unavailable",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
                Err(AdapterError::RateLimited) => {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return self.error_response(
                        request,
                        "rate_limited",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
                Err(_) => {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return self.error_response(
                        request,
                        "tool_unavailable",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
            }
        }
        let probe_result = match slot.adapter.as_ref() {
            Some(adapter) => adapter.probe_directory(&canonical).await,
            None => {
                self.clear_capabilities(probe_generation, &instance_id);
                return self.error_response(
                    request,
                    "query_failed",
                    Some(instance_id),
                    Some(directory_text),
                );
            }
        };

        let probe = match probe_result {
            Ok(probe) => probe,
            Err(error) => {
                let exited = slot
                    .adapter
                    .as_ref()
                    .is_some_and(|adapter| adapter.process_exited());
                if (exited
                    || matches!(
                        error,
                        AdapterError::Unknown(_)
                            | AdapterError::Protocol(_)
                            | AdapterError::VersionUnsupported { .. }
                    ))
                    && let Some(dead) = slot.adapter.take()
                {
                    dead.shutdown().await;
                }
                let category = match error {
                    AdapterError::InvalidDirectory(_) => "invalid_directory",
                    AdapterError::LoginUnavailable(_) => "login_unavailable",
                    AdapterError::RateLimited => "rate_limited",
                    AdapterError::NotInstalled => "not_installed",
                    AdapterError::McpInjection(error) => error.public_target_error(),
                    _ => "query_failed",
                };
                if category != "invalid_directory" {
                    self.clear_capabilities(probe_generation, &instance_id);
                }
                return self.error_response(
                    request,
                    category,
                    Some(instance_id),
                    Some(directory_text),
                );
            }
        };

        // Stable `(tool, provider_id, model_id, variant)` mapping: OpenCode
        // keeps native ids, Codex/Hermes fold onto their stable provider id.
        // An entry missing provider/model or carrying an empty variant fails
        // closed and is dropped from the catalog.
        let tool = def.tool.clone();
        let models: Vec<_> = probe
            .models
            .iter()
            .filter(|model| model.enabled && model.status != "deprecated")
            .filter_map(|model| {
                project_model_for_tool(
                    &tool,
                    &NativeModelEntry {
                        provider_id: Some(model.provider_id.as_str()),
                        model_id: Some(model.id.as_str()),
                        name: Some(model.name.as_str()),
                        variants: Some(model.variants.clone()),
                        tools: model.tools,
                    },
                )
            })
            .collect();

        let confirmed = probe.capabilities.is_some();
        let (interactions, supports_interrupt, supports_delegation, capabilities) =
            match probe.capabilities {
                Some(caps) => {
                    let sanitized = caps.sanitized();
                    let interactions = sanitized.interactions.clone();
                    let supports_interrupt = sanitized.supports_interrupt;
                    let supports_delegation = sanitized.supports_delegation;
                    let projection = self.projection_generation().map(|generation| {
                        project_capabilities(
                            &tool,
                            &instance_id,
                            generation,
                            &sanitized,
                            CapabilitySource::Probe,
                        )
                    });
                    self.record_capabilities(probe_generation, &instance_id, sanitized);
                    (
                        interactions,
                        supports_interrupt,
                        supports_delegation,
                        projection,
                    )
                }
                None => {
                    self.clear_capabilities(probe_generation, &instance_id);
                    (Vec::new(), false, false, None)
                }
            };

        let bot_memory_proof = match slot.adapter.as_ref() {
            Some(adapter) if !models.is_empty() && confirmed => adapter.bot_memory_proof(def).await,
            _ => None,
        };
        TargetResponse {
            bot_memory_proof,
            supports_bot_prompt: factory.supports_bot_prompt(def),
            message_type: TARGET_RESPONSE_TYPE.to_owned(),
            request_id: request.request_id.clone(),
            environment_id: self.environment_id.clone(),
            action: request.action.clone(),
            ok: true,
            instances: Vec::new(),
            instance_id: Some(instance_id),
            directory: Some(directory_text),
            canonical_directory: Some(canonical_text),
            models,
            interactions,
            supports_interrupt,
            supports_delegation,
            capabilities,
            error: None,
        }
    }
}

struct PrecheckedCheck {
    index: usize,
    instance_id: String,
    directory_text: String,
    factory: Arc<dyn AdapterFactory>,
}

enum PrecheckedRequest {
    List,
    Check(PrecheckedCheck),
}

/// Redacted `concurrency_limit_exceeded` response bound to the rejected request.
pub fn concurrency_limit_response(request: &TargetRequest) -> TargetResponse {
    TargetResponse {
        bot_memory_proof: None,
        supports_bot_prompt: false,
        message_type: TARGET_RESPONSE_TYPE.to_owned(),
        request_id: request.request_id.clone(),
        environment_id: request.environment_id.clone(),
        action: request.action.clone(),
        ok: false,
        instances: Vec::new(),
        instance_id: request.instance_id.clone(),
        directory: request.directory.clone(),
        canonical_directory: None,
        models: Vec::new(),
        interactions: Vec::new(),
        supports_interrupt: false,
        supports_delegation: false,
        capabilities: None,
        error: Some("concurrency_limit_exceeded".to_owned()),
    }
}

/// Validate an inbound `target_cancel` binding without touching the cancel table.
pub fn valid_target_cancel(
    cancel: &TargetCancel,
    environment_id: &str,
    server_generation: Option<u64>,
) -> bool {
    cancel.message_type == TARGET_CANCEL_TYPE
        && !cancel.request_id.is_empty()
        && cancel.environment_id == environment_id
        && match (cancel.connection_generation, server_generation) {
            (Some(cancel_generation), Some(current_generation)) => {
                cancel_generation == current_generation
            }
            _ => true,
        }
}

fn try_send_target_response(outbound: &mpsc::Sender<Message>, response: TargetResponse) {
    let Ok(serialized) = serde_json::to_string(&response) else {
        return;
    };
    match outbound.try_send(Message::Text(serialized.into())) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            eprintln!("警告：目标探测出站队列已满，已丢弃一个目标响应。");
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {}
    }
}

async fn send_target_response_with_backpressure(
    outbound: &mpsc::Sender<Message>,
    response: TargetResponse,
    conn_cancel: &mut watch::Receiver<bool>,
    req_cancel: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> bool {
    let Ok(serialized) = serde_json::to_string(&response) else {
        return false;
    };
    let send = outbound.send(Message::Text(serialized.into()));
    tokio::pin!(send);
    tokio::select! {
        biased;
        _ = conn_cancel.changed() => false,
        _ = req_cancel.changed() => false,
        _ = tokio::time::sleep_until(deadline) => false,
        result = &mut send => result.is_ok(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetProbeLimits {
    pub max_concurrent_checks: usize,
    pub max_queued_checks: usize,
    pub max_in_flight_per_instance: usize,
    pub max_in_flight_list_instances: usize,
}

impl Default for TargetProbeLimits {
    fn default() -> Self {
        Self {
            max_concurrent_checks: DAEMON_MAX_CONCURRENT_CHECKS,
            max_queued_checks: DAEMON_MAX_QUEUED_CHECKS,
            max_in_flight_per_instance: DAEMON_MAX_IN_FLIGHT_PER_INSTANCE,
            max_in_flight_list_instances: DAEMON_MAX_IN_FLIGHT_LIST_INSTANCES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TargetProbeMetricsSnapshot {
    pub active_checks: usize,
    pub active_lists: usize,
    pub running_checks: usize,
    pub active_requests: usize,
    pub rejected_total: usize,
    pub cancelled_before_start_total: usize,
}

/// Direct permit availability snapshot used by leak/no-regression tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetProbePermitSnapshot {
    pub check_admit_available: usize,
    pub check_exec_available: usize,
    pub list_admit_available: usize,
    pub instance_admit_available: Vec<usize>,
    pub max_probe_tasks: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestLane {
    Check,
    List,
}

struct ActiveRequestEntry {
    registration_id: u64,
    cancel: watch::Sender<bool>,
}

struct ActiveRequestGuard {
    coordinator: Arc<TargetProbeCoordinator>,
    request_id: String,
    registration_id: u64,
    lane: RequestLane,
    _check_admit_permit: Option<OwnedSemaphorePermit>,
    _instance_admit_permit: Option<OwnedSemaphorePermit>,
    _list_admit_permit: Option<OwnedSemaphorePermit>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        {
            let mut active = self
                .coordinator
                .active_requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if active
                .get(&self.request_id)
                .is_some_and(|entry| entry.registration_id == self.registration_id)
            {
                active.remove(&self.request_id);
            }
        }
        match self.lane {
            RequestLane::Check => {
                self.coordinator
                    .active_checks
                    .fetch_sub(1, Ordering::AcqRel);
            }
            RequestLane::List => {
                self.coordinator.active_lists.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

struct RunningCheckGuard {
    coordinator: Arc<TargetProbeCoordinator>,
}

impl RunningCheckGuard {
    fn new(coordinator: Arc<TargetProbeCoordinator>) -> Self {
        coordinator.running_checks.fetch_add(1, Ordering::AcqRel);
        Self { coordinator }
    }
}

impl Drop for RunningCheckGuard {
    fn drop(&mut self) {
        self.coordinator
            .running_checks
            .fetch_sub(1, Ordering::AcqRel);
    }
}

struct InstanceQueue {
    order: std::sync::Mutex<VecDeque<u64>>,
    notify: Notify,
}

impl InstanceQueue {
    fn new() -> Self {
        Self {
            order: std::sync::Mutex::new(VecDeque::new()),
            notify: Notify::new(),
        }
    }

    fn lock_order(&self) -> std::sync::MutexGuard<'_, VecDeque<u64>> {
        self.order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Removes one admitted request from its per-instance FIFO admission queue.
/// The guard is created synchronously in `dispatch` (so admission order is
/// fixed there) and dropped on completion, cancellation, timeout or task
/// abort; dropping the head wakes the next admitted same-instance request.
struct InstanceTurnGuard {
    coordinator: Arc<TargetProbeCoordinator>,
    instance_index: usize,
    registration_id: u64,
}

impl Drop for InstanceTurnGuard {
    fn drop(&mut self) {
        self.coordinator
            .leave_instance_queue(self.instance_index, self.registration_id);
    }
}

/// Connection-scoped admission and execution coordinator for target probes.
///
/// `check_directory` has a bounded admission queue (execution + waiting) and a
/// separate execution semaphore, with a per-instance admission cap so one
/// slow/blocked instance cannot exhaust the queue. Admission also records a
/// bounded per-instance FIFO order synchronously before any task is spawned,
/// so later requests cannot acquire the instance slot ahead of earlier ones.
/// `list_instances` runs on an independent fast lane and never touches
/// instance locks, FIFO queues or execution permits.
pub struct TargetProbeCoordinator {
    limits: TargetProbeLimits,
    check_admit_semaphore: Arc<Semaphore>,
    check_exec_semaphore: Arc<Semaphore>,
    list_admit_semaphore: Arc<Semaphore>,
    instance_admit_semaphores: Vec<Arc<Semaphore>>,
    instance_queues: Vec<InstanceQueue>,
    active_requests: std::sync::Mutex<std::collections::HashMap<String, ActiveRequestEntry>>,
    next_registration: AtomicU64,
    active_checks: AtomicUsize,
    active_lists: AtomicUsize,
    running_checks: AtomicUsize,
    rejected_total: AtomicUsize,
    cancelled_before_start_total: AtomicUsize,
    closed: AtomicBool,
}

impl TargetProbeCoordinator {
    pub fn new(instance_count: usize) -> Self {
        Self::with_limits(instance_count, TargetProbeLimits::default())
    }

    pub fn with_limits(instance_count: usize, limits: TargetProbeLimits) -> Self {
        let admit = limits.max_concurrent_checks + limits.max_queued_checks;
        Self {
            limits,
            check_admit_semaphore: Arc::new(Semaphore::new(admit)),
            check_exec_semaphore: Arc::new(Semaphore::new(limits.max_concurrent_checks)),
            list_admit_semaphore: Arc::new(Semaphore::new(limits.max_in_flight_list_instances)),
            instance_admit_semaphores: (0..instance_count)
                .map(|_| Arc::new(Semaphore::new(limits.max_in_flight_per_instance)))
                .collect(),
            instance_queues: (0..instance_count).map(|_| InstanceQueue::new()).collect(),
            active_requests: std::sync::Mutex::new(std::collections::HashMap::new()),
            next_registration: AtomicU64::new(1),
            active_checks: AtomicUsize::new(0),
            active_lists: AtomicUsize::new(0),
            running_checks: AtomicUsize::new(0),
            rejected_total: AtomicUsize::new(0),
            cancelled_before_start_total: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }
    }

    pub fn limits(&self) -> TargetProbeLimits {
        self.limits
    }

    pub fn metrics(&self) -> TargetProbeMetricsSnapshot {
        let active_requests = self
            .active_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        TargetProbeMetricsSnapshot {
            active_checks: self.active_checks.load(Ordering::Acquire),
            active_lists: self.active_lists.load(Ordering::Acquire),
            running_checks: self.running_checks.load(Ordering::Acquire),
            active_requests,
            rejected_total: self.rejected_total.load(Ordering::Acquire),
            cancelled_before_start_total: self.cancelled_before_start_total.load(Ordering::Acquire),
        }
    }

    /// Hard cap for connection-owned probe tasks, including completed tasks
    /// that have not yet been joined out of the `JoinSet`.
    pub fn max_probe_tasks(&self) -> usize {
        self.limits.max_concurrent_checks
            + self.limits.max_queued_checks
            + self.limits.max_in_flight_list_instances
    }

    /// Directly inspect every admission/execution semaphore's available
    /// permits for leak-free regression tests.
    pub fn available_permits(&self) -> TargetProbePermitSnapshot {
        TargetProbePermitSnapshot {
            check_admit_available: self.check_admit_semaphore.available_permits(),
            check_exec_available: self.check_exec_semaphore.available_permits(),
            list_admit_available: self.list_admit_semaphore.available_permits(),
            instance_admit_available: self
                .instance_admit_semaphores
                .iter()
                .map(|semaphore| semaphore.available_permits())
                .collect(),
            max_probe_tasks: self.max_probe_tasks(),
        }
    }

    fn enqueue_instance_turn(&self, instance_index: usize, registration_id: u64) {
        let queue = &self.instance_queues[instance_index];
        let mut order = queue.lock_order();
        order.push_back(registration_id);
        drop(order);
        queue.notify.notify_waiters();
    }

    fn leave_instance_queue(&self, instance_index: usize, registration_id: u64) {
        let queue = &self.instance_queues[instance_index];
        let removed = {
            let mut order = queue.lock_order();
            if let Some(position) = order.iter().position(|id| *id == registration_id) {
                order.remove(position);
                true
            } else {
                false
            }
        };
        if removed {
            queue.notify.notify_waiters();
        }
    }

    /// Cancel one in-flight or queued target request. Unknown ids are a no-op.
    pub fn cancel_request(&self, request_id: &str) -> bool {
        let active = self
            .active_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = active.get(request_id) {
            let _ = entry.cancel.send(true);
            true
        } else {
            false
        }
    }

    /// Stop admitting new work and signal cancellation to every active request.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let active = self
            .active_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for entry in active.values() {
            let _ = entry.cancel.send(true);
        }
        drop(active);
        for queue in &self.instance_queues {
            queue.notify.notify_waiters();
        }
    }

    fn reject_capacity(&self, outbound: &mpsc::Sender<Message>, request: &TargetRequest) {
        self.rejected_total.fetch_add(1, Ordering::AcqRel);
        try_send_target_response(outbound, concurrency_limit_response(request));
    }

    /// Perform the O(1) precheck, non-blocking admission, and spawn the bounded
    /// task into the connection-owned `JoinSet`.
    pub fn dispatch(
        self: &Arc<Self>,
        registry: Arc<TargetRegistry>,
        request: TargetRequest,
        outbound: mpsc::Sender<Message>,
        conn_cancel: watch::Receiver<bool>,
        deadline: tokio::time::Instant,
        probe_tasks: &mut tokio::task::JoinSet<()>,
    ) -> bool {
        if self.closed.load(Ordering::Acquire) {
            try_send_target_response(&outbound, query_failed_response(&request));
            return false;
        }
        // Reclaim completed tasks before admission so completed-but-unjoined
        // entries cannot push `JoinSet::len()` past the hard task bound.
        while probe_tasks.try_join_next().is_some() {}
        let precheck = match registry.precheck_request(&request) {
            Ok(precheck) => precheck,
            Err(response) => {
                try_send_target_response(&outbound, *response);
                return false;
            }
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let registration_id = self.next_registration.fetch_add(1, Ordering::Relaxed);
        let mut check_admit_permit: Option<OwnedSemaphorePermit> = None;
        let mut instance_admit_permit: Option<OwnedSemaphorePermit> = None;
        let mut list_admit_permit: Option<OwnedSemaphorePermit> = None;
        let lane;
        {
            // Hold the active-ID table lock across duplicate detection,
            // capacity checks, and registration so concurrent admissions can
            // never overwrite an existing request id or race its cancellation
            // handle. Duplicate detection always runs before capacity refusal.
            let mut active = self
                .active_requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if active.contains_key(&request.request_id) {
                drop(active);
                let response = registry.error_response(
                    &request,
                    "invalid_request",
                    request.instance_id.clone(),
                    request.directory.clone(),
                );
                try_send_target_response(&outbound, response);
                return false;
            }
            if probe_tasks.len() >= self.max_probe_tasks() {
                drop(active);
                self.reject_capacity(&outbound, &request);
                return false;
            }
            match &precheck {
                PrecheckedRequest::List => {
                    match Arc::clone(&self.list_admit_semaphore).try_acquire_owned() {
                        Ok(permit) => list_admit_permit = Some(permit),
                        Err(_) => {
                            drop(active);
                            self.reject_capacity(&outbound, &request);
                            return false;
                        }
                    }
                    lane = RequestLane::List;
                }
                PrecheckedRequest::Check(check) => {
                    match Arc::clone(&self.check_admit_semaphore).try_acquire_owned() {
                        Ok(permit) => check_admit_permit = Some(permit),
                        Err(_) => {
                            drop(active);
                            self.reject_capacity(&outbound, &request);
                            return false;
                        }
                    }
                    match Arc::clone(&self.instance_admit_semaphores[check.index])
                        .try_acquire_owned()
                    {
                        Ok(permit) => instance_admit_permit = Some(permit),
                        Err(_) => {
                            drop(check_admit_permit.take());
                            drop(active);
                            self.reject_capacity(&outbound, &request);
                            return false;
                        }
                    }
                    lane = RequestLane::Check;
                }
            }
            active.insert(
                request.request_id.clone(),
                ActiveRequestEntry {
                    registration_id,
                    cancel: cancel_tx,
                },
            );
            if let PrecheckedRequest::Check(check) = &precheck {
                self.enqueue_instance_turn(check.index, registration_id);
            }
        }
        match lane {
            RequestLane::Check => {
                self.active_checks.fetch_add(1, Ordering::AcqRel);
            }
            RequestLane::List => {
                self.active_lists.fetch_add(1, Ordering::AcqRel);
            }
        }
        let guard = ActiveRequestGuard {
            coordinator: Arc::clone(self),
            request_id: request.request_id.clone(),
            registration_id,
            lane,
            _check_admit_permit: check_admit_permit,
            _instance_admit_permit: instance_admit_permit,
            _list_admit_permit: list_admit_permit,
        };
        match precheck {
            PrecheckedRequest::List => {
                probe_tasks.spawn(run_list_task(
                    Arc::clone(&registry),
                    request,
                    outbound,
                    conn_cancel,
                    cancel_rx,
                    deadline,
                    guard,
                ));
            }
            PrecheckedRequest::Check(check) => {
                let turn_guard = InstanceTurnGuard {
                    coordinator: Arc::clone(self),
                    instance_index: check.index,
                    registration_id,
                };
                probe_tasks.spawn(run_check_task(CheckTask {
                    coordinator: Arc::clone(self),
                    registry,
                    request,
                    check,
                    outbound,
                    conn_cancel,
                    req_cancel: cancel_rx,
                    deadline,
                    guard,
                    turn_guard,
                }));
            }
        }
        true
    }
}

async fn run_list_task(
    registry: Arc<TargetRegistry>,
    request: TargetRequest,
    outbound: mpsc::Sender<Message>,
    mut conn_cancel: watch::Receiver<bool>,
    mut req_cancel: watch::Receiver<bool>,
    deadline: tokio::time::Instant,
    _guard: ActiveRequestGuard,
) {
    if *conn_cancel.borrow() || *req_cancel.borrow() || registry.is_closed() {
        return;
    }
    let response = registry.list_instances_shared(&request);
    let _ = send_target_response_with_backpressure(
        &outbound,
        response,
        &mut conn_cancel,
        &mut req_cancel,
        deadline,
    )
    .await;
}

enum RunOutcome {
    ConnCancel,
    ReqCancel,
    Deadline,
    Completed(Box<TargetResponse>),
}

struct CheckTask {
    coordinator: Arc<TargetProbeCoordinator>,
    registry: Arc<TargetRegistry>,
    request: TargetRequest,
    check: PrecheckedCheck,
    outbound: mpsc::Sender<Message>,
    conn_cancel: watch::Receiver<bool>,
    req_cancel: watch::Receiver<bool>,
    deadline: tokio::time::Instant,
    guard: ActiveRequestGuard,
    turn_guard: InstanceTurnGuard,
}

enum InstanceTurnOutcome {
    Turn,
    ConnCancel,
    ReqCancel,
    Cancelled,
    Deadline,
}

async fn wait_for_instance_turn(
    queue: &InstanceQueue,
    registration_id: u64,
    conn_cancel: &mut watch::Receiver<bool>,
    req_cancel: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> InstanceTurnOutcome {
    loop {
        let notified = queue.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let order = queue.lock_order();
            if order.front() == Some(&registration_id) {
                return InstanceTurnOutcome::Turn;
            }
            if !order.contains(&registration_id) {
                return InstanceTurnOutcome::Cancelled;
            }
        }
        tokio::select! {
            biased;
            _ = conn_cancel.changed() => return InstanceTurnOutcome::ConnCancel,
            _ = req_cancel.changed() => return InstanceTurnOutcome::ReqCancel,
            _ = tokio::time::sleep_until(deadline) => return InstanceTurnOutcome::Deadline,
            _ = &mut notified => {}
        }
    }
}

async fn run_check_task(task: CheckTask) {
    let CheckTask {
        coordinator,
        registry,
        request,
        check,
        outbound,
        mut conn_cancel,
        mut req_cancel,
        deadline,
        guard: _guard,
        turn_guard,
    } = task;
    // Step 1: validate the directory without touching the instance slot lock.
    let (canonical, canonical_text) = match registry.validate_check_directory(&request, &check) {
        Ok(paths) => paths,
        Err(response) => {
            drop(turn_guard);
            let _ = send_target_response_with_backpressure(
                &outbound,
                *response,
                &mut conn_cancel,
                &mut req_cancel,
                deadline,
            )
            .await;
            return;
        }
    };

    // Step 2: wait for this admitted request to become the head of the
    // per-instance FIFO queue (synchronously established at dispatch time).
    if *conn_cancel.borrow() || *req_cancel.borrow() || registry.is_closed() {
        coordinator
            .cancelled_before_start_total
            .fetch_add(1, Ordering::AcqRel);
        return;
    }
    match wait_for_instance_turn(
        &coordinator.instance_queues[check.index],
        turn_guard.registration_id,
        &mut conn_cancel,
        &mut req_cancel,
        deadline,
    )
    .await
    {
        InstanceTurnOutcome::Turn => {}
        InstanceTurnOutcome::ConnCancel
        | InstanceTurnOutcome::ReqCancel
        | InstanceTurnOutcome::Cancelled => {
            coordinator
                .cancelled_before_start_total
                .fetch_add(1, Ordering::AcqRel);
            return;
        }
        InstanceTurnOutcome::Deadline => {
            try_send_target_response(&outbound, query_failed_response(&request));
            return;
        }
    }
    let mut slot = tokio::select! {
        biased;
        _ = conn_cancel.changed() => {
            coordinator
                .cancelled_before_start_total
                .fetch_add(1, Ordering::AcqRel);
            return;
        }
        _ = req_cancel.changed() => {
            coordinator
                .cancelled_before_start_total
                .fetch_add(1, Ordering::AcqRel);
            return;
        }
        _ = tokio::time::sleep_until(deadline) => {
            try_send_target_response(&outbound, query_failed_response(&request));
            return;
        }
        guard = registry.instances[check.index].slot.lock() => guard,
    };

    // Step 3: wait for the shared execution permit while holding only this
    // instance's slot (lock order instance.slot -> check_exec_semaphore).
    if *conn_cancel.borrow() || *req_cancel.borrow() || slot.closed || registry.is_closed() {
        coordinator
            .cancelled_before_start_total
            .fetch_add(1, Ordering::AcqRel);
        return;
    }
    let exec_permit = tokio::select! {
        biased;
        _ = conn_cancel.changed() => {
            coordinator
                .cancelled_before_start_total
                .fetch_add(1, Ordering::AcqRel);
            return;
        }
        _ = req_cancel.changed() => {
            coordinator
                .cancelled_before_start_total
                .fetch_add(1, Ordering::AcqRel);
            return;
        }
        _ = tokio::time::sleep_until(deadline) => {
            drop(slot);
            try_send_target_response(&outbound, query_failed_response(&request));
            return;
        }
        permit = Arc::clone(&coordinator.check_exec_semaphore).acquire_owned() => match permit {
            Ok(permit) => permit,
            Err(_) => {
                drop(slot);
                try_send_target_response(&outbound, query_failed_response(&request));
                return;
            }
        },
    };

    if *conn_cancel.borrow() || *req_cancel.borrow() || slot.closed || registry.is_closed() {
        drop(exec_permit);
        drop(slot);
        coordinator
            .cancelled_before_start_total
            .fetch_add(1, Ordering::AcqRel);
        return;
    }

    let running_guard = RunningCheckGuard::new(Arc::clone(&coordinator));
    let request_cleanup = CleanupScope::new();
    let cleanup_context = CleanupContext {
        request: Arc::clone(&request_cleanup),
        connection: registry.cleanup_scope(),
    };
    let outcome = {
        let run = with_cleanup_context(
            cleanup_context.clone(),
            registry.run_launch_and_probe(&request, &check, canonical, canonical_text, &mut slot),
        );
        tokio::pin!(run);
        tokio::select! {
            biased;
            _ = conn_cancel.changed() => RunOutcome::ConnCancel,
            _ = req_cancel.changed() => RunOutcome::ReqCancel,
            _ = tokio::time::sleep_until(deadline) => RunOutcome::Deadline,
            response = &mut run => RunOutcome::Completed(Box::new(response)),
        }
    };
    drop(running_guard);

    match outcome {
        RunOutcome::Completed(response) => {
            // A normal completion can still have spawned background cleanup
            // (for example a Hermes launch early-exit/cancel guard). The
            // request owns those handles and must converge them before its
            // execution permit/instance slot are returned.
            let outcomes = request_cleanup.wait_all().await;
            report_cleanup_outcomes(&outcomes);
            drop(exec_permit);
            drop(slot);
            drop(turn_guard);
            let _ = send_target_response_with_backpressure(
                &outbound,
                *response,
                &mut conn_cancel,
                &mut req_cancel,
                deadline,
            )
            .await;
        }
        RunOutcome::Deadline => {
            let generation = registry.effective_generation();
            registry.clear_capabilities(generation, &check.instance_id);
            if let Some(adapter) = slot.adapter.take() {
                with_cleanup_context(cleanup_context.clone(), async {
                    adapter.shutdown().await;
                })
                .await;
            }
            // Keep the execution permit until this request's cancelled launch
            // cleanup converges; unrelated cleanups never extend the wait.
            let outcomes = request_cleanup.wait_all().await;
            report_cleanup_outcomes(&outcomes);
            drop(slot);
            drop(exec_permit);
            drop(turn_guard);
            if !*conn_cancel.borrow() && !*req_cancel.borrow() {
                try_send_target_response(&outbound, query_failed_response(&request));
            }
        }
        RunOutcome::ReqCancel => {
            let generation = registry.effective_generation();
            let adapter_dead_or_absent = slot
                .adapter
                .as_ref()
                .is_none_or(|adapter| adapter.process_exited());
            if adapter_dead_or_absent {
                registry.clear_capabilities(generation, &check.instance_id);
                if let Some(adapter) = slot.adapter.take() {
                    with_cleanup_context(cleanup_context.clone(), async {
                        adapter.shutdown().await;
                    })
                    .await;
                }
            }
            let outcomes = request_cleanup.wait_all().await;
            report_cleanup_outcomes(&outcomes);
            drop(slot);
            drop(exec_permit);
            drop(turn_guard);
        }
        RunOutcome::ConnCancel => {
            let outcomes = request_cleanup.wait_all().await;
            report_cleanup_outcomes(&outcomes);
            drop(slot);
            drop(exec_permit);
            drop(turn_guard);
        }
    }
}

fn valid_directory_text(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= MAX_DIRECTORY_CHARS
        && !value.chars().any(char::is_control)
}
