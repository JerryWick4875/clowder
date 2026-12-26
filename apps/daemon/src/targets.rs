//! Daemon-side target selection: actual configured Agent instances for this
//! paired environment and live directory/model capability probing through the
//! unified `AdapterRegistry` / `AgentAdapter` seam. No chat, file listing or
//! execution happens here.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use clowder_protocol::{
    CapabilitySource, TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES,
    TARGET_RESPONSE_TYPE, TOOL_OPENCODE, TargetInstanceView, TargetRequest, TargetResponse,
    is_known_tool, is_valid_instance_id, tool_label,
};
use serde::Deserialize;

use crate::adapter::{
    AdapterCapabilities, AdapterLaunchOptions, AdapterLaunchRequest, AdapterPurpose,
    AdapterRegistry, AgentAdapter, CapabilitiesCache, MCP_SHELL_METACHARACTERS, NativeModelEntry,
    normalized_absolute_path, project_capabilities, project_model_for_tool, rejected_command_flag,
    rejected_entry_path,
};
use crate::opencode::AdapterError;

const MAX_DIRECTORY_CHARS: usize = 4096;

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
    let invalid = "实例配置无效，请核对格式、工具、路径和唯一标识";
    let file: InstancesFile = serde_json::from_reader(input).map_err(|_| invalid)?;
    let account = current_system_account().map_err(|_| "实例配置未检查，请确认系统账号")?;
    let mut seen = HashSet::new();
    for def in file.instances {
        if def
            .system_account
            .as_ref()
            .is_some_and(|name| name != &account)
        {
            return Err("实例配置账号不符，请使用实例所属账号");
        }
        if !seen.insert(def.id.clone()) || !normalized_absolute_path(&def.binary) {
            return Err(invalid);
        }
        if !clowder_offline::readable(&def.binary, false)
            || !crate::adapter::executable_present(&def.binary)
        {
            return Err("实例程序缺失或不可执行，请检查安装和路径权限");
        }
        for dir in std::iter::once(&def.root)
            .chain(&def.allowed_directories)
            .chain(&def.allowed_git_metadata_roots)
        {
            if !clowder_offline::readable(dir, true) || !dir.is_dir() {
                return Err("实例配置目录缺失或不可用，请核对目录路径和权限");
            }
        }
        for source in &def.config_sources {
            if let Some(path) = &source.path
                && !clowder_offline::readable(
                    &def.root.join(path),
                    source.kind == ConfigSourceKind::HermesInstallsReadOnlyLink,
                )
            {
                return Err(invalid);
            }
        }
        validate_definition(&def, false).map_err(|_| invalid)?;
    }
    Ok(())
}

struct RuntimeInstance {
    def: InstanceDef,
    adapter: Option<Arc<dyn AgentAdapter>>,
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
    adapter_registry: Arc<AdapterRegistry>,
    capabilities_cache: InstanceCapabilitiesCache,
    connection_generation: Option<u64>,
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
        Self {
            environment_id: environment_id.into(),
            system_account: paired_account,
            actual_account,
            account_error,
            instances: definitions
                .into_iter()
                .map(|def| RuntimeInstance { def, adapter: None })
                .collect(),
            adapter_registry: Arc::new(AdapterRegistry::with_builtin_tools()),
            capabilities_cache: CapabilitiesCache::new(),
            connection_generation: None,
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
    pub fn with_connection_generation(mut self, generation: u64) -> Self {
        self.connection_generation = Some(generation);
        self
    }

    /// Update the pinned connection generation after handshake completes.
    pub fn set_connection_generation(&mut self, generation: u64) {
        self.connection_generation = Some(generation);
    }

    fn effective_generation(&self) -> u64 {
        self.connection_generation
            .unwrap_or_else(|| self.capabilities_cache.current_generation())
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

    /// Stop and drop a cached probe adapter for one instance after a timed-out probe.
    pub async fn clear_adapter(&mut self, instance_id: &str) {
        let generation = self.effective_generation();
        self.clear_capabilities(generation, instance_id);
        if let Some(index) = self
            .instances
            .iter()
            .position(|item| item.def.id == instance_id)
            && let Some(adapter) = self.instances[index].adapter.take()
        {
            adapter.shutdown().await;
        }
    }

    /// Bounded shutdown of all probe adapters owned by this connection-scoped
    /// registry. Never stops `ChatService`-owned execution adapters.
    pub async fn shutdown(&mut self) {
        for item in &mut self.instances {
            if let Some(adapter) = item.adapter.take() {
                adapter.shutdown().await;
            }
        }
    }

    fn error_response(
        &self,
        request: &TargetRequest,
        error: &'static str,
        instance_id: Option<String>,
        directory: Option<String>,
    ) -> TargetResponse {
        TargetResponse {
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

    pub async fn handle(&mut self, request: TargetRequest) -> TargetResponse {
        if request.message_type != clowder_protocol::TARGET_REQUEST_TYPE {
            return self.error_response(&request, "invalid_request", None, None);
        }
        if request.environment_id != self.environment_id {
            return self.error_response(
                &request,
                "environment_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            );
        }
        if let Some(error) = self.account_error {
            return self.error_response(
                &request,
                error,
                request.instance_id.clone(),
                request.directory.clone(),
            );
        }
        let Some(expected_account) = request.expected_system_account.as_deref() else {
            return self.error_response(
                &request,
                "execution_account_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            );
        };
        let Some(actual_account) = self.actual_account.as_deref() else {
            return self.error_response(
                &request,
                "execution_account_unavailable",
                request.instance_id.clone(),
                request.directory.clone(),
            );
        };
        if expected_account != self.system_account || self.system_account != actual_account {
            return self.error_response(
                &request,
                "execution_account_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            );
        }
        match request.action.as_str() {
            TARGET_ACTION_LIST_INSTANCES => self.list_instances(&request),
            TARGET_ACTION_CHECK_DIRECTORY => self.check_directory(&request).await,
            _ => self.error_response(&request, "invalid_request", None, None),
        }
    }

    fn list_instances(&self, request: &TargetRequest) -> TargetResponse {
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
                let available = self
                    .adapter_registry
                    .get(&item.def.tool)
                    .is_some_and(|factory| factory.is_available(&item.def));
                let supports_delegation = available
                    && self
                        .probed_capabilities(&item.def.id)
                        .is_some_and(|caps| caps.supports_delegation);
                TargetInstanceView {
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

    async fn check_directory(&mut self, request: &TargetRequest) -> TargetResponse {
        let probe_generation = self.effective_generation();
        let Some(instance_id) = request.instance_id.clone() else {
            return self.error_response(
                request,
                "invalid_request",
                None,
                request.directory.clone(),
            );
        };
        let Some(directory_text) = request.directory.clone() else {
            return self.error_response(request, "invalid_request", Some(instance_id), None);
        };
        if !valid_directory_text(&directory_text) {
            return self.error_response(
                request,
                "invalid_directory",
                Some(instance_id),
                Some(directory_text),
            );
        }
        let Some(index) = self
            .instances
            .iter()
            .position(|item| item.def.id == instance_id)
        else {
            self.clear_capabilities(probe_generation, &instance_id);
            return self.error_response(
                request,
                "instance_not_found",
                Some(instance_id),
                Some(directory_text),
            );
        };
        if let Some(account) = self.instances[index].def.system_account.as_deref()
            && account
                != self
                    .actual_account
                    .as_deref()
                    .unwrap_or(&self.system_account)
        {
            self.clear_capabilities(probe_generation, &instance_id);
            return self.error_response(
                request,
                "account_mismatch",
                Some(instance_id),
                Some(directory_text),
            );
        }

        let Some(factory) = self.adapter_registry.get(&self.instances[index].def.tool) else {
            self.clear_capabilities(probe_generation, &instance_id);
            return self.error_response(
                request,
                "tool_unavailable",
                Some(instance_id),
                Some(directory_text),
            );
        };

        let directory = Path::new(&directory_text);
        // Validate directory against this exact instance's allowed roots before
        // starting or reusing any tool process.
        let canonical = match factory.validate_directory(&self.instances[index].def, directory) {
            Ok(path) => path,
            Err(AdapterError::InvalidDirectory(_)) => {
                return self.error_response(
                    request,
                    "invalid_directory",
                    Some(instance_id),
                    Some(directory_text),
                );
            }
            Err(_) => {
                return self.error_response(
                    request,
                    "query_failed",
                    Some(instance_id),
                    Some(directory_text),
                );
            }
        };

        // Reject non-UTF-8 canonical paths losslessly before starting or querying tools.
        let Some(canonical_text) = canonical.to_str().map(ToOwned::to_owned) else {
            return self.error_response(
                request,
                "invalid_directory",
                Some(instance_id),
                Some(directory_text),
            );
        };

        // Recover from a previously launched process that exited unexpectedly.
        if self.instances[index]
            .adapter
            .as_ref()
            .is_some_and(|adapter| adapter.process_exited())
            && let Some(dead) = self.instances[index].adapter.take()
        {
            self.clear_capabilities(probe_generation, &instance_id);
            dead.shutdown().await;
        }

        if self.instances[index].adapter.is_none() {
            if !factory.is_available(&self.instances[index].def) {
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
                def: &self.instances[index].def,
                purpose: AdapterPurpose::Probe,
                model: None,
                session_id: None,
                launch_options: &launch_options,
            };
            match factory.launch(launch_request).await {
                Ok(adapter) => self.instances[index].adapter = Some(adapter),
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
        let probe_result = match self.instances[index].adapter.as_ref() {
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
                let exited = self.instances[index]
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
                    && let Some(dead) = self.instances[index].adapter.take()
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
        let tool = self.instances[index].def.tool.clone();
        let models = probe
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

        let (interactions, supports_interrupt, supports_delegation, capabilities) =
            match probe.capabilities {
                Some(caps) => {
                    let sanitized = caps.sanitized();
                    let interactions = sanitized.interactions.clone();
                    let supports_interrupt = sanitized.supports_interrupt;
                    let supports_delegation = sanitized.supports_delegation;
                    let projection = self.projection_generation().map(|generation| {
                        project_capabilities(
                            &self.instances[index].def.tool,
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

        TargetResponse {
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

fn valid_directory_text(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= MAX_DIRECTORY_CHARS
        && !value.chars().any(char::is_control)
}
