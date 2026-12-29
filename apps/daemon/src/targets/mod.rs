//! Instance declarations and offline validation, independent of live target probing.
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use clowder_protocol::{
    TOOL_CODEX, TOOL_HERMES, TOOL_OPENCODE, is_known_tool, is_valid_instance_id, tool_label,
};
use serde::Deserialize;

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
mod inspection;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) use inspection::ChatDirectory;
#[cfg(all(windows, target_arch = "x86_64"))]
pub use inspection::{WindowsOpenCode, WindowsState, inspect_windows_instance};
pub(crate) mod launch;
use launch::{
    MCP_SHELL_METACHARACTERS, normalized_absolute_path, rejected_command_flag, rejected_entry_path,
};

#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
mod runtime;
#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
pub use runtime::*;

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

#[cfg(all(windows, target_arch = "x86_64"))]
pub fn current_system_account() -> Result<String, String> {
    inspection::current_account().ok_or_else(|| "无法核对本机普通账号。".to_owned())
}

#[cfg(not(any(unix, all(windows, target_arch = "x86_64"))))]
pub fn current_system_account() -> Result<String, String> {
    Err("当前平台无法确认有效系统账号，已拒绝目标探测。".to_owned())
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
            Self::CodexAuthReadOnlyMount => Some(TOOL_CODEX),
            Self::HermesConfigReadOnly | Self::HermesInstallsReadOnlyLink => Some(TOOL_HERMES),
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
    // The Windows build has no approved way to open a tool configuration.
    if !cfg!(unix) {
        return false;
    }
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
#[cfg(unix)]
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
#[cfg(unix)]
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
    // Identity and path verification must both be available before reading a catalog.
    if !cfg!(unix) {
        const UNSUPPORTED: &str = "当前平台暂不支持账号和路径核验，未检查实例配置。";
        return Err(InstanceCheckError {
            summary: UNSUPPORTED,
            detail: UNSUPPORTED.to_owned(),
        });
    }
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
        #[cfg(unix)]
        {
            if !normalized_absolute_path(&def.binary) {
                return Err(problem(INVALID, "请将 binary 设为程序的规范绝对路径。"));
            }
            if !clowder_offline::readable(&def.binary, false)
                || !launch::executable_present(&def.binary)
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
        }
        validate_definition(def, false)
            .map_err(|error| problem(INVALID, &definition_hint(def, error)))?;
    }
    Ok(file)
}
