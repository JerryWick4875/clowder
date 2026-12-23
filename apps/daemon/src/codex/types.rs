//! Private types for the Codex 0.179.0 app-server adapter (#96).
//!
//! Nothing in this module is part of the public protocol. Native thread, turn
//! and item IDs, upstream error text, stderr, credentials and raw frames stay
//! inside the adapter and never cross public events or logs.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::adapter::{
    AdapterCapabilities, AdapterFuture, MAX_MODEL_LABEL_CHARS, MAX_MODEL_VARIANT_CHARS,
};
use crate::opencode::{AdapterError, ModelOption};

pub const TOOL_CODEX: &str = clowder_protocol::TOOL_CODEX;
pub const TOOL_LABEL_CODEX: &str = "Codex";
pub const EXPECTED_CODEX_VERSION: &str = "0.179.0";
pub const EXPECTED_CODEX_VERSION_LINE: &str = "codex-cli 0.179.0";
pub const CODEX_DEFAULT_VARIANT: &str = "default";
pub const CODEX_SANDBOX_READ_ONLY: &str = "read-only";
pub const CODEX_APPROVAL_POLICY_DEFAULT: &str = "on-request";
pub const MAX_CODEX_LIST_PAGES: usize = 64;
pub const MAX_CODEX_MODELS_PER_PAGE: usize = 500;
pub const MAX_CODEX_TURNS_PER_PAGE: usize = 500;
pub const CODEX_CLIENT_NAME: &str = "clowder";
pub const CODEX_CLIENT_VERSION: &str = "0.1";
/// Bounded producer→dispatcher frame queue. A full queue stops the transport
/// and fails closed instead of growing memory without bound.
pub const MAX_INCOMING_FRAMES: usize = 1024;
/// Bounded version-check stdout capture.
pub const MAX_VERSION_OUTPUT_BYTES: usize = 4096;

/// Fail-closed answers to server→client requests. #96 never sends an approval
/// acceptance; #105 owns interactive approval semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalFailClosedPolicy {
    /// Decline command/file approval requests and answer every other server
    /// request with JSON-RPC `-32601`.
    Decline,
    /// Answer every server request with JSON-RPC `-32601`.
    MethodNotFound,
}

/// Redacted failure classes of the private Codex client. `Display` never
/// includes native IDs, raw JSON-RPC payloads, stderr or credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexClientError {
    Timeout,
    Closed,
    Malformed,
    Protocol,
    WriteFailed,
    Stale,
    Overflow,
}

impl std::fmt::Display for CodexClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Timeout => "codex request timed out",
            Self::Closed => "codex app-server closed the connection",
            Self::Malformed => "codex app-server emitted a malformed frame",
            Self::Protocol => "codex app-server returned an upstream error",
            Self::WriteFailed => "codex app-server stdin write failed",
            Self::Stale => "codex frame belongs to a stale generation",
            Self::Overflow => "codex incoming frame queue overflowed",
        };
        f.write_str(text)
    }
}

impl CodexClientError {
    pub fn into_adapter_error(self) -> AdapterError {
        match self {
            Self::Timeout
            | Self::Closed
            | Self::Malformed
            | Self::Protocol
            | Self::Stale
            | Self::Overflow => AdapterError::Protocol(self.to_string()),
            Self::WriteFailed => AdapterError::Unknown(self.to_string()),
        }
    }
}

/// Blocking frame transport used by `CodexClient`. Implementations must never
/// include credentials, stderr or raw frames in errors.
pub trait CodexTransport: Send + Sync {
    fn send(&self, frame: Value) -> Result<(), CodexClientError>;
    /// Blocking read of the next JSON object frame. `Ok(None)` means EOF.
    fn recv(&self) -> Result<Option<Value>, CodexClientError>;
    fn is_exited(&self) -> bool;
    fn pid(&self) -> Option<u32> {
        None
    }
    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()>;
    /// Synchronous bounded stop used by Drop/cancellation paths. Must stop
    /// and reap the child before returning so directory cleanup is ordered
    /// after process termination.
    fn stop_blocking(&self);
}

/// Instance-level launch configuration for a single controlled Codex process.
#[derive(Debug, Clone)]
pub struct CodexInstanceConfig {
    pub instance_id: String,
    pub binary: PathBuf,
    /// Controlled instance root; the factory places the per-session directory
    /// below `base_root/sessions`.
    pub base_root: PathBuf,
    /// This process's exclusive controlled directory. Its children (`home`,
    /// `codex-home`, `tmp`) are created with mode 0700 and removed on shutdown.
    pub session_root: PathBuf,
    pub allowed_directories: Vec<PathBuf>,
    /// Declared `codex_auth_read_only_mount` source path. Never copied or read.
    pub auth_source: Option<PathBuf>,
    /// Validated controlled launch arguments appended after `app-server --stdio`.
    pub launch_args: Vec<String>,
    pub approval_policy: String,
    pub server_request_policy: ApprovalFailClosedPolicy,
    pub request_timeout: Duration,
    pub turn_timeout: Duration,
}

impl CodexInstanceConfig {
    pub fn new(
        instance_id: impl Into<String>,
        binary: impl Into<PathBuf>,
        base_root: impl Into<PathBuf>,
        session_root: impl Into<PathBuf>,
        allowed_directories: Vec<PathBuf>,
        auth_source: Option<PathBuf>,
    ) -> Self {
        Self {
            instance_id: instance_id.into(),
            binary: binary.into(),
            base_root: base_root.into(),
            session_root: session_root.into(),
            allowed_directories,
            auth_source,
            launch_args: Vec::new(),
            approval_policy: CODEX_APPROVAL_POLICY_DEFAULT.to_owned(),
            server_request_policy: ApprovalFailClosedPolicy::Decline,
            request_timeout: Duration::from_secs(30),
            turn_timeout: Duration::from_secs(180),
        }
    }
}

/// Isolated per-session directories and the read-only auth symlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexSessionEnvironment {
    pub base_root: PathBuf,
    pub session_root: PathBuf,
    pub home: PathBuf,
    pub codex_home: PathBuf,
    pub tmp: PathBuf,
    pub auth_link: PathBuf,
    pub auth_source: PathBuf,
}

fn normalized_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

fn set_private_dir(path: &Path) -> Result<(), AdapterError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path).map_err(|_| {
            AdapterError::StartFailed("codex session directory could not be created".into())
        })?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path).map_err(|_| {
            AdapterError::StartFailed("codex session directory could not be created".into())
        })?;
    }
    Ok(())
}

fn remove_session_tree(base_root: &Path, session_root: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(session_root) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    if !session_root.starts_with(base_root)
        || session_root == base_root
        || session_root.parent().is_none()
        || session_root.file_name().is_none()
    {
        return;
    }
    let Ok(canonical_base) = std::fs::canonicalize(base_root) else {
        return;
    };
    let Ok(canonical_session) = std::fs::canonicalize(session_root) else {
        return;
    };
    if !canonical_session.starts_with(&canonical_base) || canonical_session == canonical_base {
        return;
    }
    let _ = std::fs::remove_dir_all(session_root);
}

impl CodexSessionEnvironment {
    /// Create the isolated directories and symlink the declared auth file.
    /// The source file is only referenced by symlink and is never opened or
    /// copied by Clowder. Any partial failure rolls back only this session's
    /// controlled directory.
    pub fn prepare(config: &CodexInstanceConfig) -> Result<Self, AdapterError> {
        Self::prepare_inner(config, None)
    }

    fn prepare_inner(
        config: &CodexInstanceConfig,
        #[cfg(test)] fail_after: Option<PrepareStage>,
        #[cfg(not(test))] _fail_after: Option<()>,
    ) -> Result<Self, AdapterError> {
        if !config.base_root.is_absolute() {
            return Err(AdapterError::StartFailed(
                "codex instance root must be absolute".into(),
            ));
        }
        let base_root = std::fs::canonicalize(&config.base_root).map_err(|_| {
            AdapterError::StartFailed("codex instance root is not accessible".into())
        })?;
        if !normalized_absolute(&config.session_root)
            || config.session_root == config.base_root
            || !config.session_root.starts_with(&config.base_root)
            || !config.session_root.starts_with(&base_root)
        {
            return Err(AdapterError::StartFailed(
                "codex session directory is outside the controlled root".into(),
            ));
        }
        let auth_source = config.auth_source.clone().ok_or_else(|| {
            AdapterError::LoginUnavailable("codex auth mount is not configured".into())
        })?;
        let canonical_auth = std::fs::canonicalize(&auth_source).map_err(|_| {
            AdapterError::LoginUnavailable("codex auth mount is unavailable".into())
        })?;
        if !normalized_absolute(&auth_source)
            || canonical_auth != auth_source
            || !canonical_auth.is_file()
            || canonical_auth.file_name().and_then(|name| name.to_str()) != Some("auth.json")
        {
            return Err(AdapterError::LoginUnavailable(
                "codex auth mount is not a canonical auth.json file".into(),
            ));
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let home = std::fs::canonicalize(&home).unwrap_or(home);
            if canonical_auth == home || home.starts_with(&canonical_auth) {
                return Err(AdapterError::LoginUnavailable(
                    "codex auth mount must not reference the host home directory".into(),
                ));
            }
        }

        match std::fs::symlink_metadata(&config.session_root) {
            Ok(_) => {
                return Err(AdapterError::StartFailed(
                    "codex session directory already exists".into(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(AdapterError::StartFailed(
                    "codex session directory could not be inspected".into(),
                ));
            }
        }

        let created = (|| -> Result<Self, AdapterError> {
            set_private_dir(&config.session_root)?;
            let home = config.session_root.join("home");
            let codex_home = config.session_root.join("codex-home");
            let tmp = config.session_root.join("tmp");
            set_private_dir(&home)?;
            #[cfg(test)]
            if fail_after == Some(PrepareStage::Home) {
                return Err(AdapterError::StartFailed("injected prepare failure".into()));
            }
            set_private_dir(&codex_home)?;
            #[cfg(test)]
            if fail_after == Some(PrepareStage::CodexHome) {
                return Err(AdapterError::StartFailed("injected prepare failure".into()));
            }
            set_private_dir(&tmp)?;
            for sub in [".config", ".cache", ".local/share", ".local/state"] {
                set_private_dir(&home.join(sub))?;
            }
            #[cfg(test)]
            if fail_after == Some(PrepareStage::HomeSubdirs) {
                return Err(AdapterError::StartFailed("injected prepare failure".into()));
            }
            let auth_link = codex_home.join("auth.json");
            if std::fs::symlink_metadata(&auth_link).is_ok() {
                return Err(AdapterError::StartFailed(
                    "codex auth mount destination already exists".into(),
                ));
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&canonical_auth, &auth_link).map_err(|_| {
                    AdapterError::StartFailed(
                        "codex auth read-only link could not be created".into(),
                    )
                })?;
            }
            #[cfg(not(unix))]
            {
                return Err(AdapterError::Unsupported(
                    "codex auth read-only link requires unix".into(),
                ));
            }
            Ok(Self {
                base_root: base_root.clone(),
                session_root: config.session_root.clone(),
                home,
                codex_home,
                tmp,
                auth_link,
                auth_source: canonical_auth,
            })
        })();
        match created {
            Ok(environment) => Ok(environment),
            Err(error) => {
                remove_session_tree(&base_root, &config.session_root);
                Err(error)
            }
        }
    }

    /// Remove only this session's controlled directory after the process has
    /// stopped. Never follows a symlink and never removes the base root.
    pub fn cleanup(&self) {
        remove_session_tree(&self.base_root, &self.session_root);
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrepareStage {
    Home,
    CodexHome,
    HomeSubdirs,
}

#[cfg(test)]
mod prepare_rollback_tests {
    use super::*;

    fn temp_config(work: &Path) -> CodexInstanceConfig {
        let base = work.join("root");
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(base).unwrap();
        let auth_dir = work.join("auth");
        std::fs::create_dir_all(&auth_dir).unwrap();
        let auth = auth_dir.join("auth.json");
        std::fs::write(&auth, b"{}\n").unwrap();
        let auth = std::fs::canonicalize(auth).unwrap();
        CodexInstanceConfig::new(
            "test",
            "/nonexistent/codex",
            base.clone(),
            base.join("sessions/session-rollback"),
            vec![work.to_path_buf()],
            Some(auth),
        )
    }

    #[test]
    fn partial_prepare_failure_rolls_back_only_this_session_directory() {
        let work = tempfile::tempdir().unwrap();
        let sibling = work.path().join("root").join("sessions").join("keep-me");
        std::fs::create_dir_all(&sibling).unwrap();
        let sentinel = sibling.join("keep.txt");
        std::fs::write(&sentinel, b"keep").unwrap();
        for stage in [
            PrepareStage::Home,
            PrepareStage::CodexHome,
            PrepareStage::HomeSubdirs,
        ] {
            let config = temp_config(work.path());
            let error = CodexSessionEnvironment::prepare_inner(&config, Some(stage))
                .expect_err("injected failure must fail");
            assert!(matches!(error, AdapterError::StartFailed(_)));
            assert!(!config.session_root.exists());
            assert!(sentinel.exists());
        }
    }
}

/// One `model/list[].id` entry with its verified reasoning efforts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexModel {
    pub id: String,
    pub display_name: Option<String>,
    /// `None` = field absent (`default` applies); `Some(list)` = verified
    /// efforts. A present but empty/invalid list fails parsing closed.
    pub supported_reasoning_efforts: Option<Vec<String>>,
    pub default_reasoning_effort: Option<String>,
    pub is_default: bool,
    pub hidden: bool,
}

fn valid_label(value: &str, max_chars: usize) -> bool {
    !value.is_empty()
        && value.chars().count() <= max_chars
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

impl CodexModel {
    /// Project to the shared `(provider_id, model_id, variant)` wire view.
    /// Returns `None` fail-closed for an empty/invalid id or variant list.
    pub fn to_model_option(&self) -> Option<ModelOption> {
        if !valid_label(&self.id, MAX_MODEL_LABEL_CHARS) {
            return None;
        }
        let name = self
            .display_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.id)
            .to_owned();
        if !valid_label(&name, MAX_MODEL_LABEL_CHARS) {
            return None;
        }
        let variants = match &self.supported_reasoning_efforts {
            None => Vec::new(),
            Some(efforts) => {
                if efforts.is_empty() {
                    return None;
                }
                efforts.clone()
            }
        };
        if variants
            .iter()
            .any(|effort| !valid_label(effort, MAX_MODEL_VARIANT_CHARS))
        {
            return None;
        }
        Some(ModelOption {
            provider_id: crate::adapter::PROVIDER_ID_CODEX.to_owned(),
            id: self.id.clone(),
            model_id: self.id.clone(),
            name,
            enabled: !self.hidden,
            status: "active".to_owned(),
            variants,
            tools: false,
        })
    }

    pub fn supports_effort(&self, effort: &str) -> bool {
        valid_label(effort, MAX_MODEL_VARIANT_CHARS)
            && self
                .supported_reasoning_efforts
                .as_ref()
                .is_some_and(|efforts| efforts.iter().any(|item| item == effort))
    }
}

/// Explicit fail-closed capability matrix for Codex 0.179.0 (#96).
///
/// PD02 has no active-turn steer; #96 has no interrupt (owned by #109), no
/// interactive approval (owned by #105), no history recovery (#101) and no
/// independent native `config_options` wire (D5).
pub fn codex_capabilities() -> AdapterCapabilities {
    AdapterCapabilities {
        interactions: Vec::new(),
        supports_interrupt: false,
        supports_permission_reject_message: false,
        supports_history_replay: false,
        supports_steer: false,
        supports_tool_injection: false,
        supports_config_options: false,
        config_options: Vec::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadTurnsSort {
    Asc,
    Desc,
}

impl ThreadTurnsSort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

/// Validated `thread/turns/list` request parameters for real cursor pagination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadTurnsListParams {
    pub limit: u32,
    pub sort_direction: ThreadTurnsSort,
    pub cursor: Option<String>,
    pub items_view: Option<String>,
}

impl ThreadTurnsListParams {
    pub fn new(limit: u32, sort_direction: ThreadTurnsSort) -> Self {
        Self {
            limit,
            sort_direction,
            cursor: None,
            items_view: None,
        }
    }

    pub fn with_cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    pub fn with_items_view(mut self, view: impl Into<String>) -> Self {
        self.items_view = Some(view.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexTurnSummary {
    pub id: String,
    pub status: String,
}

/// One bounded page from `thread/turns/list`. A `None` terminal cursor means
/// the server reported `nextCursor: null`/absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadTurnsPage {
    pub turns: Vec<CodexTurnSummary>,
    pub next_cursor: Option<String>,
    pub backwards_cursor: Option<String>,
}

/// Wire facts captured from `thread/turns/list` for validation and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadTurnRequestRecord {
    pub thread_id: String,
    pub limit: u32,
    pub sort_direction: String,
    pub cursor: Option<String>,
}
