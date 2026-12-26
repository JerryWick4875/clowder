//! Private types for the Codex 0.179.0 app-server adapter (#96).
//!
//! Nothing in this module is part of the public protocol. Native thread, turn
//! and item IDs, upstream error text, stderr, credentials and raw frames stay
//! inside the adapter and never cross public events or logs.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::adapter::{
    AdapterCapabilities, AdapterFuture, MAX_MODEL_LABEL_CHARS, MAX_MODEL_VARIANT_CHARS,
    StdioWritePolicy,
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
    /// Synchronous rejection from the independent approval reader. Real
    /// transports must bound both queue admission and the pipe write.
    fn send_until(
        &self,
        frame: Value,
        _deadline: std::time::Instant,
    ) -> Result<(), CodexClientError> {
        self.send(frame)
    }
    /// Cancellable bounded send used by probe RPC paths. Implementations may
    /// abort the write and kill the unusable transport when `cancelled` is
    /// raised; the default forwards to `send` for test/synthetic transports.
    fn send_cancellable(
        &self,
        frame: Value,
        cancelled: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), CodexClientError> {
        let _ = cancelled;
        self.send(frame)
    }
    /// Async send through the transport's single bounded writer boundary.
    /// Default forwards to the synchronous seam for synthetic transports.
    fn send_with_policy<'a>(
        &'a self,
        frame: Value,
        policy: StdioWritePolicy,
    ) -> AdapterFuture<'a, Result<(), CodexClientError>> {
        let _ = policy;
        Box::pin(async move { self.send(frame) })
    }

    /// Async send with an absolute request/turn deadline covering queue wait
    /// and pipe write. Synthetic transports may ignore the deadline.
    fn send_with_policy_deadline<'a>(
        &'a self,
        frame: Value,
        policy: StdioWritePolicy,
        deadline: Option<std::time::Instant>,
    ) -> AdapterFuture<'a, Result<(), CodexClientError>> {
        let _ = deadline;
        self.send_with_policy(frame, policy)
    }
    /// Blocking read of the next JSON object frame. `Ok(None)` means EOF.
    fn recv(&self) -> Result<Option<Value>, CodexClientError>;
    fn is_exited(&self) -> bool;
    /// Terminal loss of child identity, distinct from a confirmed self-reap.
    /// Wrappers around a process transport must forward this classification.
    fn identity_lost(&self) -> bool {
        false
    }
    fn pid(&self) -> Option<u32> {
        None
    }
    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()>;
    /// Confirmation-returning async shutdown used by callers that must not
    /// finalize `shutdown_done` or delete session directories unless the child
    /// is confirmed stopped and reaped. Synchronous test transports that
    /// implement `shutdown` by stopping inline keep the default `true`.
    fn shutdown_confirmed<'a>(&'a self) -> AdapterFuture<'a, bool> {
        let shutdown = self.shutdown();
        Box::pin(async move {
            shutdown.await;
            true
        })
    }
    /// Synchronous bounded stop used by Drop/cancellation paths. Must stop
    /// and reap the child before returning so directory cleanup is ordered
    /// after process termination.
    fn stop_blocking(&self);
    /// Confirmation-returning variant of `stop_blocking`. Only implementations
    /// that can observe reclamation failures need to override this; otherwise
    /// the default preserves the synchronous stop contract.
    fn stop_blocking_confirmed(&self) -> bool {
        self.stop_blocking();
        true
    }
    /// Cooperative deadline for waits on an existing stop. The adapter
    /// enforces its hard timeout outside the transport, on a separate thread,
    /// since neither a custom stop nor an active OS wait can be preempted.
    fn stop_blocking_confirmed_until(&self, deadline: std::time::Instant) -> bool {
        std::time::Instant::now() < deadline && self.stop_blocking_confirmed()
    }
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
    /// Idle interval for an active turn (#165): each non-terminal progress
    /// event actually delivered to the caller renews it while the turn is
    /// active. Zero means immediate expiry with the same bounded cleanup.
    pub turn_timeout: Duration,
    /// Chat sessions use a deterministic per-(instance, session) controlled
    /// directory that survives shutdown for cross-process recovery (#101).
    /// Direct construction and Probe launches keep temporary cleanup.
    pub persistent_session: bool,
    /// True only for `AdapterPurpose::Probe`: selects the bounded 250 ms
    /// probe write policy. Chat launches keep the normal execution contract.
    pub probe: bool,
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
            persistent_session: false,
            probe: false,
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
    /// True for Chat persistent directories; shutdown keeps `codex-home`.
    pub persistent: bool,
    /// True when this launch created the directory (rollback removes it).
    pub created: bool,
    /// Process-local launch ownership generation for this deterministic
    /// directory; rollback may only remove a directory still owned by this
    /// launch generation.
    ownership_generation: u64,
}

struct SessionOwnershipTable {
    next_generation: u64,
    current: HashMap<PathBuf, u64>,
    detached: HashMap<u64, PathBuf>,
}

static SESSION_OWNERSHIP: OnceLock<Mutex<SessionOwnershipTable>> = OnceLock::new();

fn ownership_table() -> &'static Mutex<SessionOwnershipTable> {
    SESSION_OWNERSHIP.get_or_init(|| {
        Mutex::new(SessionOwnershipTable {
            next_generation: 1,
            current: HashMap::new(),
            detached: HashMap::new(),
        })
    })
}

fn claim_session_ownership_locked(table: &mut SessionOwnershipTable, session_root: &Path) -> u64 {
    let generation = table.next_generation;
    let next = generation.wrapping_add(1);
    table.next_generation = if next == 0 { 1 } else { next };
    table.current.insert(session_root.to_path_buf(), generation);
    generation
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
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path).map_err(|_| {
            AdapterError::StartFailed("codex session directory could not be created".into())
        })?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|_| {
            AdapterError::StartFailed("codex session directory permissions could not be set".into())
        })?;
        let meta = std::fs::symlink_metadata(path).map_err(|_| {
            AdapterError::StartFailed("codex session directory could not be inspected".into())
        })?;
        if meta.file_type().is_symlink()
            || !meta.is_dir()
            || meta.permissions().mode() & 0o777 != 0o700
        {
            return Err(AdapterError::StartFailed(
                "codex session directory is not a controlled private directory".into(),
            ));
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path).map_err(|_| {
            AdapterError::StartFailed("codex session directory could not be created".into())
        })?;
    }
    Ok(())
}

/// Validate (and optionally create) every intermediate parent directory from
/// canonical `base_root` down to `session_root` before any file/symlink is
/// created. Existing parents must be real 0700 directories canonically inside
/// `base_root`; symlinks and permission drift fail closed.
fn ensure_controlled_parents(
    base_root: &Path,
    session_root: &Path,
    create_missing: bool,
) -> Result<(), AdapterError> {
    let parent = session_root.parent().ok_or_else(|| {
        AdapterError::StartFailed("codex session directory has no controlled parent".into())
    })?;
    if !parent.starts_with(base_root) {
        return Err(AdapterError::StartFailed(
            "codex session directory is outside the controlled root".into(),
        ));
    }
    if parent == base_root {
        return Ok(());
    }
    let relative = parent.strip_prefix(base_root).map_err(|_| {
        AdapterError::StartFailed("codex session directory is outside the controlled root".into())
    })?;
    let mut current = base_root.to_path_buf();
    let mut created: Vec<PathBuf> = Vec::new();
    let result = (|| -> Result<(), AdapterError> {
        for component in relative.components() {
            let Component::Normal(part) = component else {
                return Err(AdapterError::StartFailed(
                    "codex session parent path is invalid".into(),
                ));
            };
            current.push(part);
            match std::fs::symlink_metadata(&current) {
                Ok(meta) => {
                    validate_parent_directory(&current, &meta, base_root)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if !create_missing {
                        return Err(AdapterError::StartFailed(
                            "codex session parent directory is missing".into(),
                        ));
                    }
                    set_private_dir(&current)?;
                    created.push(current.clone());
                    let meta = std::fs::symlink_metadata(&current).map_err(|_| {
                        AdapterError::StartFailed(
                            "codex session parent directory could not be inspected".into(),
                        )
                    })?;
                    validate_parent_directory(&current, &meta, base_root)?;
                }
                Err(_) => {
                    return Err(AdapterError::StartFailed(
                        "codex session parent directory could not be inspected".into(),
                    ));
                }
            }
        }
        Ok(())
    })();
    if result.is_err() {
        for directory in created.into_iter().rev() {
            let _ = std::fs::remove_dir(&directory);
        }
    }
    result
}

fn validate_parent_directory(
    path: &Path,
    meta: &std::fs::Metadata,
    base_root: &Path,
) -> Result<(), AdapterError> {
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(AdapterError::StartFailed(
            "codex session parent directory is not a controlled private directory".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o777 != 0o700 {
            return Err(AdapterError::StartFailed(
                "codex session parent directory permissions changed".into(),
            ));
        }
    }
    let canonical = std::fs::canonicalize(path).map_err(|_| {
        AdapterError::StartFailed("codex session parent directory is not accessible".into())
    })?;
    if canonical != path || !canonical.starts_with(base_root) {
        return Err(AdapterError::StartFailed(
            "codex session parent directory escapes the controlled root".into(),
        ));
    }
    Ok(())
}

/// Result of a controlled session-directory removal attempt. Callers that
/// own launch/shutdown cleanup must only release ownership after a terminal
/// outcome; a real filesystem failure stays retryable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupOutcome {
    /// The controlled tree was removed (or was already absent).
    Removed,
    /// The directory was intentionally preserved (persistent history or a
    /// safety refusal that must never delete the path).
    Preserved,
    /// A newer launch generation owns the path; rollback must not delete it.
    HandedOff,
    /// The filesystem removal failed and ownership is retained for retry.
    Failed,
}

impl CleanupOutcome {
    pub(crate) fn is_done(self) -> bool {
        !matches!(self, Self::Failed)
    }
}

fn remove_session_tree(base_root: &Path, session_root: &Path) -> CleanupOutcome {
    let meta = match std::fs::symlink_metadata(session_root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return CleanupOutcome::Removed;
        }
        Err(_) => return CleanupOutcome::Failed,
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return CleanupOutcome::Preserved;
    }
    if !session_root.starts_with(base_root)
        || session_root == base_root
        || session_root.parent().is_none()
        || session_root.file_name().is_none()
    {
        return CleanupOutcome::Preserved;
    }
    let Ok(canonical_base) = std::fs::canonicalize(base_root) else {
        return CleanupOutcome::Failed;
    };
    let Ok(canonical_session) = std::fs::canonicalize(session_root) else {
        return CleanupOutcome::Failed;
    };
    if !canonical_session.starts_with(&canonical_base) || canonical_session == canonical_base {
        return CleanupOutcome::Preserved;
    }
    match std::fs::remove_dir_all(session_root) {
        Ok(()) => CleanupOutcome::Removed,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => CleanupOutcome::Removed,
        Err(_) => CleanupOutcome::Failed,
    }
}

impl CodexSessionEnvironment {
    /// Create the isolated directories and symlink the declared auth file.
    /// The source file is only referenced by symlink and is never opened or
    /// copied by Clowder. Any partial failure rolls back only this session's
    /// controlled directory.
    pub fn prepare(config: &CodexInstanceConfig) -> Result<Self, AdapterError> {
        Self::prepare_cancellable(config, || false)
    }

    /// Cancellable variant used by async launch preparation: checks
    /// cancellation before and after acquiring the global ownership lock, and
    /// again before publishing a new ownership generation so a late cancelled
    /// prepare never mutates or claims ownership over a newer launch.
    pub(crate) fn prepare_cancellable<F>(
        config: &CodexInstanceConfig,
        mut is_cancelled: F,
    ) -> Result<Self, AdapterError>
    where
        F: FnMut() -> bool,
    {
        if is_cancelled() {
            return Err(AdapterError::StartFailed(
                "codex environment preparation was cancelled".into(),
            ));
        }
        let mut table = ownership_table()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if is_cancelled() {
            return Err(AdapterError::StartFailed(
                "codex environment preparation was cancelled".into(),
            ));
        }
        let mut env = Self::prepare_inner(config, None)?;
        if is_cancelled() && remove_session_tree(&env.base_root, &env.session_root).is_done() {
            return Err(AdapterError::StartFailed(
                "codex environment preparation was cancelled".into(),
            ));
        }
        env.ownership_generation = claim_session_ownership_locked(&mut table, &env.session_root);
        Ok(env)
    }

    fn prepare_inner(
        config: &CodexInstanceConfig,
        #[cfg(test)] fail_after: Option<PrepareStage>,
        #[cfg(not(test))] _fail_after: Option<()>,
    ) -> Result<Self, AdapterError> {
        let (base_root, canonical_auth) = validate_isolated_locations(config)?;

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
        ensure_controlled_parents(&base_root, &config.session_root, true)?;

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
            for sub in [
                ".config",
                ".cache",
                ".local",
                ".local/share",
                ".local/state",
            ] {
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
                persistent: false,
                created: true,
                ownership_generation: 0,
            })
        })();
        match created {
            Ok(environment) => Ok(environment),
            Err(error) => {
                let _ = remove_session_tree(&base_root, &config.session_root);
                Err(error)
            }
        }
    }

    /// Create or reopen the controlled persistent directory used by Chat
    /// sessions. New directories carry an opaque instance/path/auth digest
    /// metadata file; reopen accepts only this instance's 0700 non-symlink
    /// directories and the declared read-only auth symlink.
    pub fn prepare_or_reopen(config: &CodexInstanceConfig) -> Result<Self, AdapterError> {
        Self::prepare_or_reopen_cancellable(config, || false)
    }

    /// Cancellable persistent-session variant: after acquiring the global
    /// ownership lock (and before mutating the directory or claiming a new
    /// generation), re-checks cancellation so an aborted launch arriving late
    /// cannot reopen a directory created by a newer launch and overwrite its
    /// ownership generation.
    pub(crate) fn prepare_or_reopen_cancellable<F>(
        config: &CodexInstanceConfig,
        mut is_cancelled: F,
    ) -> Result<Self, AdapterError>
    where
        F: FnMut() -> bool,
    {
        if is_cancelled() {
            return Err(AdapterError::StartFailed(
                "codex environment preparation was cancelled".into(),
            ));
        }
        // Ownership handoff and rollback removal share this lock: a new
        // successful reopen claims the deterministic directory before the old
        // launch's asynchronous rollback can inspect/remove it, so the old
        // rollback cannot delete a directory now owned by the new launch.
        let mut table = ownership_table()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if is_cancelled() {
            return Err(AdapterError::StartFailed(
                "codex environment preparation was cancelled".into(),
            ));
        }
        let mut env = {
            let (base_root, canonical_auth) = validate_isolated_locations(config)?;
            match std::fs::symlink_metadata(&config.session_root) {
                Ok(_) => Self::reopen_persistent(config, &base_root, &canonical_auth)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Self::create_persistent(config, &base_root, &canonical_auth)?
                }
                Err(_) => {
                    return Err(AdapterError::StartFailed(
                        "codex session directory could not be inspected".into(),
                    ));
                }
            }
        };
        if is_cancelled() {
            if !env.created {
                // Reopened an existing directory after cancellation: do not
                // touch the directory and do not overwrite the active owner's
                // generation.
                return Err(AdapterError::StartFailed(
                    "codex environment preparation was cancelled".into(),
                ));
            }
            if remove_session_tree(&env.base_root, &env.session_root).is_done() {
                return Err(AdapterError::StartFailed(
                    "codex environment preparation was cancelled".into(),
                ));
            }
            // Newly created directory could not be removed inline: claim a
            // generation so the caller hands it to durable launch rollback.
        }
        env.ownership_generation = claim_session_ownership_locked(&mut table, &env.session_root);
        Ok(env)
    }

    fn create_persistent(
        config: &CodexInstanceConfig,
        base_root: &Path,
        canonical_auth: &Path,
    ) -> Result<Self, AdapterError> {
        ensure_controlled_parents(base_root, &config.session_root, true)?;
        let created = (|| -> Result<Self, AdapterError> {
            set_private_dir(&config.session_root)?;
            let home = config.session_root.join("home");
            let codex_home = config.session_root.join("codex-home");
            let tmp = config.session_root.join("tmp");
            set_private_dir(&home)?;
            set_private_dir(&codex_home)?;
            set_private_dir(&tmp)?;
            for sub in [
                ".config",
                ".cache",
                ".local",
                ".local/share",
                ".local/state",
            ] {
                set_private_dir(&home.join(sub))?;
            }
            let auth_link = codex_home.join("auth.json");
            if std::fs::symlink_metadata(&auth_link).is_ok() {
                return Err(AdapterError::StartFailed(
                    "codex auth mount destination already exists".into(),
                ));
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(canonical_auth, &auth_link).map_err(|_| {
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
            let canonical_session = std::fs::canonicalize(&config.session_root).map_err(|_| {
                AdapterError::StartFailed("codex session directory is not accessible".into())
            })?;
            if canonical_session != config.session_root {
                return Err(AdapterError::StartFailed(
                    "codex session directory is not a controlled directory".into(),
                ));
            }
            let digest = session_metadata_digest(config, &canonical_session, canonical_auth)?;
            write_session_metadata(&config.session_root.join(SESSION_METADATA_FILE), &digest)?;
            Ok(Self {
                base_root: base_root.to_path_buf(),
                session_root: config.session_root.clone(),
                home,
                codex_home,
                tmp,
                auth_link,
                auth_source: canonical_auth.to_path_buf(),
                persistent: true,
                created: true,
                ownership_generation: 0,
            })
        })();
        match created {
            Ok(environment) => Ok(environment),
            Err(error) => {
                let _ = remove_session_tree(base_root, &config.session_root);
                Err(error)
            }
        }
    }

    fn reopen_persistent(
        config: &CodexInstanceConfig,
        base_root: &Path,
        canonical_auth: &Path,
    ) -> Result<Self, AdapterError> {
        ensure_controlled_parents(base_root, &config.session_root, false)?;
        let meta = std::fs::symlink_metadata(&config.session_root).map_err(|_| {
            AdapterError::StartFailed("codex session directory could not be inspected".into())
        })?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(AdapterError::StartFailed(
                "codex session directory is not a controlled directory".into(),
            ));
        }
        let canonical_session = std::fs::canonicalize(&config.session_root).map_err(|_| {
            AdapterError::StartFailed("codex session directory is not accessible".into())
        })?;
        if canonical_session != config.session_root {
            return Err(AdapterError::StartFailed(
                "codex session directory is not a controlled directory".into(),
            ));
        }
        let home = config.session_root.join("home");
        let codex_home = config.session_root.join("codex-home");
        let tmp = config.session_root.join("tmp");
        let mut controlled = vec![
            config.session_root.clone(),
            home.clone(),
            codex_home.clone(),
            tmp.clone(),
        ];
        for sub in [
            ".config",
            ".cache",
            ".local",
            ".local/share",
            ".local/state",
        ] {
            controlled.push(home.join(sub));
        }
        for directory in &controlled {
            validate_private_control_dir(directory)?;
        }
        let recovery_dir = config.session_root.join("recovery");
        match std::fs::symlink_metadata(&recovery_dir) {
            Ok(_) => validate_private_control_dir(&recovery_dir)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(AdapterError::StartFailed(
                    "codex recovery directory could not be inspected".into(),
                ));
            }
        }
        let auth_link = codex_home.join("auth.json");
        let auth_meta = std::fs::symlink_metadata(&auth_link).map_err(|_| {
            AdapterError::StartFailed("codex auth link is missing or inaccessible".into())
        })?;
        if !auth_meta.file_type().is_symlink() {
            return Err(AdapterError::StartFailed(
                "codex auth mount is not a read-only symlink".into(),
            ));
        }
        let auth_target = std::fs::read_link(&auth_link).map_err(|_| {
            AdapterError::StartFailed("codex auth link could not be inspected".into())
        })?;
        if auth_target != canonical_auth {
            return Err(AdapterError::StartFailed(
                "codex auth symlink target changed".into(),
            ));
        }
        if !canonical_auth.is_file() {
            return Err(AdapterError::LoginUnavailable(
                "codex auth mount is unavailable".into(),
            ));
        }
        let digest = session_metadata_digest(config, &canonical_session, canonical_auth)?;
        validate_session_metadata(&config.session_root.join(SESSION_METADATA_FILE), &digest)?;
        Ok(Self {
            base_root: base_root.to_path_buf(),
            session_root: config.session_root.clone(),
            home,
            codex_home,
            tmp,
            auth_link,
            auth_source: canonical_auth.to_path_buf(),
            persistent: true,
            created: false,
            ownership_generation: 0,
        })
    }

    /// Release this launch's ownership record without touching the directory.
    /// A newer launch's generation is left intact.
    fn release_ownership_if_current_locked(&self, table: &mut SessionOwnershipTable) {
        if table.current.get(&self.session_root).copied() == Some(self.ownership_generation) {
            table.current.remove(&self.session_root);
        }
    }

    /// The leader has exited but still pins its PID. Retire the public
    /// temporary path before wait, without deleting anything until wait
    /// confirms our reap. Never replace an existing destination.
    pub(super) fn detach_temporary_root(&self) {
        if self.persistent {
            return;
        }
        let mut table = ownership_table().lock().unwrap_or_else(|e| e.into_inner());
        if table.current.get(&self.session_root) != Some(&self.ownership_generation)
            || std::fs::canonicalize(&self.session_root).as_ref().ok() != Some(&self.session_root)
            || !self.session_root.starts_with(&self.base_root)
            || self.session_root == self.base_root
        {
            return;
        }
        let retired = self.base_root.join(format!(
            ".clowder-retired-{}-{}",
            std::process::id(),
            self.ownership_generation
        ));
        if set_private_dir(&retired).is_err() {
            return;
        }
        if std::fs::rename(&self.session_root, &retired).is_err() {
            let _ = std::fs::remove_dir(retired);
            return;
        }
        table.detached.insert(self.ownership_generation, retired);
    }

    /// Identity loss ends retries but does not authorize directory deletion.
    pub(super) fn preserve_after_identity_loss(&self) {
        let mut table = ownership_table()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(path) = table.detached.remove(&self.ownership_generation)
            && table.current.get(&self.session_root) == Some(&self.ownership_generation)
            && set_private_dir(&self.session_root).is_ok()
        {
            let _ = std::fs::rename(path, &self.session_root);
        }
        self.release_ownership_if_current_locked(&mut table);
    }

    /// Remove only this session's controlled directory after the process has
    /// stopped. Never follows a symlink and never removes the base root.
    pub fn cleanup(&self) {
        let mut table = ownership_table()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if table.current.get(&self.session_root).copied() != Some(self.ownership_generation) {
            return;
        }
        let outcome = remove_session_tree(&self.base_root, &self.session_root);
        if outcome.is_done() {
            self.release_ownership_if_current_locked(&mut table);
        }
    }

    pub(crate) fn cleanup_on_failure_status(&self) -> CleanupOutcome {
        if !self.persistent || self.created {
            self.cleanup_if_owner_status()
        } else {
            let mut table = ownership_table()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.release_ownership_if_current_locked(&mut table);
            CleanupOutcome::Preserved
        }
    }

    /// Roll back a failed launch. Temporary directories and newly created
    /// persistent directories are removed; an existing persistent directory
    /// is preserved so a failed reopen cannot destroy prior history.
    pub fn cleanup_on_failure(&self) {
        let _ = self.cleanup_on_failure_status();
    }

    pub(crate) fn cleanup_after_shutdown_status(&self) -> CleanupOutcome {
        if !self.persistent {
            self.cleanup_if_owner_status()
        } else {
            let mut table = ownership_table()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.release_ownership_if_current_locked(&mut table);
            CleanupOutcome::Preserved
        }
    }

    /// Cleanup after a successful/aborted process shutdown. Persistent Chat
    /// directories keep `codex-home` and metadata for cross-process recovery.
    pub fn cleanup_after_shutdown(&self) {
        let _ = self.cleanup_after_shutdown_status();
    }

    /// Remove the controlled directory only while this launch still owns the
    /// deterministic path. A newer launch's reopen/claim revokes older
    /// rollback cleanup so an already-taken-over directory is never deleted.
    fn cleanup_if_owner_status(&self) -> CleanupOutcome {
        let mut table = ownership_table()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(path) = table.detached.get(&self.ownership_generation) {
            let outcome = remove_session_tree(&self.base_root, path);
            if outcome.is_done() {
                table.detached.remove(&self.ownership_generation);
                self.release_ownership_if_current_locked(&mut table);
            }
            return outcome;
        }
        if table.current.get(&self.session_root).copied() != Some(self.ownership_generation) {
            return CleanupOutcome::HandedOff;
        }
        let outcome = remove_session_tree(&self.base_root, &self.session_root);
        if outcome.is_done() {
            self.release_ownership_if_current_locked(&mut table);
        }
        outcome
    }
}

const SESSION_METADATA_FILE: &str = ".clowder-session.json";

fn validate_isolated_locations(
    config: &CodexInstanceConfig,
) -> Result<(PathBuf, PathBuf), AdapterError> {
    if !config.base_root.is_absolute() {
        return Err(AdapterError::StartFailed(
            "codex instance root must be absolute".into(),
        ));
    }
    let base_root = std::fs::canonicalize(&config.base_root)
        .map_err(|_| AdapterError::StartFailed("codex instance root is not accessible".into()))?;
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
    let canonical_auth = std::fs::canonicalize(&auth_source)
        .map_err(|_| AdapterError::LoginUnavailable("codex auth mount is unavailable".into()))?;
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
    Ok((base_root, canonical_auth))
}

fn validate_private_control_dir(path: &Path) -> Result<(), AdapterError> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| {
        AdapterError::StartFailed("codex controlled directory is missing or inaccessible".into())
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(AdapterError::StartFailed(
            "codex controlled directory is not a private directory".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o777 != 0o700 {
            return Err(AdapterError::StartFailed(
                "codex controlled directory permissions changed".into(),
            ));
        }
    }
    Ok(())
}

fn session_metadata_digest(
    config: &CodexInstanceConfig,
    canonical_session: &Path,
    canonical_auth: &Path,
) -> Result<String, AdapterError> {
    let session_text = canonical_session.to_str().ok_or_else(|| {
        AdapterError::StartFailed("codex session directory is not valid UTF-8".into())
    })?;
    let auth_text = canonical_auth.to_str().ok_or_else(|| {
        AdapterError::LoginUnavailable("codex auth mount is not valid UTF-8".into())
    })?;
    let mut hasher = Sha256::new();
    hasher.update(b"clowder-codex-session-metadata-v1\0");
    hasher.update(config.instance_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(session_text.as_bytes());
    hasher.update(b"\0");
    hasher.update(auth_text.as_bytes());
    let digest = hasher.finalize();
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn write_session_metadata(path: &Path, digest: &str) -> Result<(), AdapterError> {
    let bytes = serde_json::to_vec(&json!({"version": 1, "digest": digest})).map_err(|_| {
        AdapterError::StartFailed("codex session metadata could not be encoded".into())
    })?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|_| {
        AdapterError::StartFailed("codex session metadata could not be created".into())
    })?;
    if file.write_all(&bytes).is_err() || file.sync_all().is_err() {
        return Err(AdapterError::StartFailed(
            "codex session metadata could not be written".into(),
        ));
    }
    Ok(())
}

fn validate_session_metadata(path: &Path, expected_digest: &str) -> Result<(), AdapterError> {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|_| {
                AdapterError::StartFailed(
                    "codex session metadata is missing or inaccessible".into(),
                )
            })?;
        let meta = file.metadata().map_err(|_| {
            AdapterError::StartFailed("codex session metadata could not be inspected".into())
        })?;
        if !meta.file_type().is_file()
            || meta.len() > 4096
            || meta.permissions().mode() & 0o777 != 0o600
        {
            return Err(AdapterError::StartFailed(
                "codex session metadata is not a private regular file".into(),
            ));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(4097)
            .read_to_end(&mut bytes)
            .map_err(|_| {
                AdapterError::StartFailed("codex session metadata could not be read".into())
            })?;
        if bytes.len() > 4096 {
            return Err(AdapterError::StartFailed(
                "codex session metadata exceeded its bound".into(),
            ));
        }
        bytes
    };
    #[cfg(not(unix))]
    let bytes = {
        let meta = std::fs::symlink_metadata(path).map_err(|_| {
            AdapterError::StartFailed("codex session metadata is missing or inaccessible".into())
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 4096 {
            return Err(AdapterError::StartFailed(
                "codex session metadata is not a private regular file".into(),
            ));
        }
        std::fs::read(path).map_err(|_| {
            AdapterError::StartFailed("codex session metadata could not be read".into())
        })?
    };
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| AdapterError::StartFailed("codex session metadata is malformed".into()))?;
    let object = value
        .as_object()
        .ok_or_else(|| AdapterError::StartFailed("codex session metadata is malformed".into()))?;
    let version = object.get("version").and_then(Value::as_u64);
    let digest = object.get("digest").and_then(Value::as_str);
    if object.len() != 2 || version != Some(1) || digest != Some(expected_digest) {
        return Err(AdapterError::StartFailed(
            "codex session metadata does not belong to this instance".into(),
        ));
    }
    Ok(())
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
    fn detached_temporary_root_is_preserved_on_identity_loss() {
        let work = tempfile::tempdir().unwrap();
        let config = temp_config(work.path());
        let env = CodexSessionEnvironment::prepare(&config).unwrap();
        let marker = env.session_root.join("marker");
        std::fs::write(&marker, "retain").unwrap();
        env.detach_temporary_root();
        assert!(!env.session_root.exists());
        env.preserve_after_identity_loss();
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "retain");
        assert_eq!(
            env.cleanup_after_shutdown_status(),
            CleanupOutcome::HandedOff
        );
        assert!(marker.exists());
    }

    #[test]
    fn detached_cleanup_does_not_remove_replacement_launch() {
        let work = tempfile::tempdir().unwrap();
        let config = temp_config(work.path());
        let old = CodexSessionEnvironment::prepare(&config).unwrap();
        old.detach_temporary_root();
        let new = CodexSessionEnvironment::prepare(&config).unwrap();
        assert_eq!(old.cleanup_after_shutdown_status(), CleanupOutcome::Removed);
        assert!(new.codex_home.exists());
        assert_eq!(new.cleanup_after_shutdown_status(), CleanupOutcome::Removed);
        assert!(std::fs::read_dir(&new.base_root).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".clowder-retired-")
        }));
    }

    #[test]
    fn partial_prepare_failure_rolls_back_only_this_session_directory() {
        let work = tempfile::tempdir().unwrap();
        let sibling = work.path().join("root").join("sessions").join("keep-me");
        std::fs::create_dir_all(&sibling).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                sibling.parent().unwrap(),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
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

/// This helper is the single source of truth consumed by the live adapter and
/// its fail-closed capability seam. Verified permission approval (#105) and
/// two-phase interrupt (#109) are enabled; history replay is wired (#101).
/// PD02 has no active-turn steer; the native `config_options` wire is
/// unsupported (D5) and no question/reject-message capability has evidence.
/// `supports_delegation` stays `false` in this frozen constructor; #104 can
/// publish it only through `CodexAdapter::capabilities()` after `state.confirmed`.
pub fn codex_capabilities() -> AdapterCapabilities {
    AdapterCapabilities {
        interactions: vec!["permission".to_owned()],
        supports_interrupt: true,
        supports_permission_reject_message: false,
        supports_history_replay: true,
        supports_steer: false,
        supports_tool_injection: false,
        supports_config_options: false,
        config_options: Vec::new(),
        supports_delegation: false,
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
    pub items_revision: Option<String>,
    pub thread_id: Option<String>,
}

/// Wire facts captured from `thread/turns/list` for validation and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadTurnRequestRecord {
    pub thread_id: String,
    pub limit: u32,
    pub sort_direction: String,
    pub cursor: Option<String>,
}
