//! Codex 0.179.0 app-server adapter (#96).
//!
//! Implements `initialize`, `thread/start`, `turn/start`, live model/turn
//! pagination, fail-closed approval/sandbox handling, an isolated per-session
//! `CODEX_HOME` with a read-only auth symlink, and bounded process cleanup.
//! Native IDs, raw frames, stderr, credentials and upstream error text never
//! cross public events or logs.

pub mod client;
pub mod fake_transport;
mod interaction;
mod interrupt;
pub mod recovery;
pub mod types;

pub use client::{CodexClient, StdioTransport, configure_controlled_env};
pub use types::*;

use self::interaction::{InteractionRegistry, InteractionTransport, form_unavailable};
use self::interrupt::{
    AckFailureDecision, CleanupTrigger, InterruptCoordinator, InterruptDiagnostic, InterruptGate,
    InterruptOutcome, TransportFailureDecision, TurnDirective,
};

use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(not(unix))]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use crate::adapter::{
    AdapterCapabilities, AdapterDirectoryProbe, AdapterFactory, AdapterFuture,
    AdapterLaunchRequest, AdapterPurpose, AdapterTurn, AgentAdapter, CleanupContext, CleanupHandle,
    CleanupOutcome, NativeTurnHandle, ProcessLifecyclePolicy, SessionAdoptRequest,
    SessionCreateOutcome, SessionCreateRequest, StdioShutdownPolicy, TurnRequest,
    current_cleanup_context, executable_present, register_cleanup, validate_allowed_directory,
};
use crate::opencode::{
    AdapterError, AdapterEvent, FormDetail, ModelOption, ModelRef, ModelSelection,
    PermissionDecision, PermissionRequest, SafeError, SafeErrorCategory, SessionInfo, TextDelta,
    TextEnded, ToolCall, ToolState, TurnResult, TurnStatus,
};
use crate::targets::{ConfigSourceKind, InstanceDef};

use self::recovery::{
    FileRecoveryExpectationStore, RECOVERY_DEFAULT_PAGE_SIZE, RECOVERY_MAX_TURNS, RecoveryBinding,
    RecoveryExpectation, RecoveryExpectationStore, RecoveryMachine, RecoveryRequest, RecoveryState,
    hydrate_full_turn_items, persist_expectation, recover_turn_from_history,
};

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);
const MAX_CODEX_TOTAL_MODELS: usize = 1000;
const CODEX_RECOVERY_GENERATION: u64 = 1;

/// Real Codex factory. `AdapterRegistry::with_builtin_tools` registers this
/// under the historical #92 `CodexStubFactory` name.
pub struct CodexStubFactory;

impl AdapterFactory for CodexStubFactory {
    fn tool_id(&self) -> &str {
        TOOL_CODEX
    }

    fn tool_label(&self) -> &str {
        TOOL_LABEL_CODEX
    }

    fn process_policy(&self) -> ProcessLifecyclePolicy {
        ProcessLifecyclePolicy::PerSession
    }

    fn is_available(&self, def: &InstanceDef) -> bool {
        executable_present(&def.binary)
    }

    fn launch<'a>(
        &'a self,
        request: AdapterLaunchRequest<'a>,
    ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>> {
        let config = match config_from_launch(&request) {
            Ok(config) => config,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        Box::pin(async move {
            let adapter = CodexAdapter::launch(config).await?;
            Ok(adapter as Arc<dyn AgentAdapter>)
        })
    }
}

const REJECTED_CODEX_LAUNCH_FLAGS: &[&str] = &[
    "--listen",
    "--config",
    "-c",
    "--dangerously-bypass-approvals-and-sandbox",
    "--yolo",
    "--sandbox",
    "--ask-for-approval",
];

fn rejected_codex_launch_arg(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    REJECTED_CODEX_LAUNCH_FLAGS.iter().any(|flag| {
        lower == *flag
            || lower.starts_with(&format!("{flag}="))
            || (*flag == "-c" && lower.starts_with("-c") && lower.len() > 2)
    })
}

fn config_from_launch(
    request: &AdapterLaunchRequest<'_>,
) -> Result<CodexInstanceConfig, AdapterError> {
    if !request.launch_options.config_options.is_empty() {
        return Err(AdapterError::Unsupported(
            "codex config_options are not supported".into(),
        ));
    }
    if request.launch_options.mcp_injection.is_some() {
        return Err(AdapterError::Unsupported(
            "codex mcp injection is not supported".into(),
        ));
    }
    let def = request.def;
    if !def.env_allowlist.is_empty() {
        return Err(AdapterError::Unsupported(
            "codex instance environment allowlist is not supported".into(),
        ));
    }
    if def.args.iter().any(|arg| rejected_codex_launch_arg(arg)) {
        return Err(AdapterError::Unsupported(
            "codex instance launch args contain a forbidden override flag".into(),
        ));
    }
    let auth_source = codex_auth_source(def)?;
    std::fs::create_dir_all(&def.root).map_err(|_| {
        AdapterError::StartFailed("codex instance root could not be created".into())
    })?;
    let base_root = std::fs::canonicalize(&def.root)
        .map_err(|_| AdapterError::StartFailed("codex instance root is not accessible".into()))?;
    let chat_session_id = match (request.purpose, request.session_id) {
        (AdapterPurpose::Chat, Some(session_id)) => Some(session_id),
        _ => None,
    };
    if let Some(session_id) = chat_session_id
        && !valid_opaque_id(session_id)
    {
        return Err(AdapterError::StartFailed(
            "codex chat session id is invalid".into(),
        ));
    }
    let session_root = match chat_session_id {
        Some(session_id) => deterministic_session_root(&base_root, def.id.as_str(), session_id),
        None => allocate_session_root(&base_root, def.id.as_str(), request.session_id),
    };
    let mut config = CodexInstanceConfig::new(
        def.id.clone(),
        def.binary.clone(),
        base_root,
        session_root,
        def.allowed_directories.clone(),
        auth_source,
    );
    config.launch_args = def.args.clone();
    config.persistent_session = chat_session_id.is_some();
    config.probe = request.purpose == AdapterPurpose::Probe;
    Ok(config)
}

fn codex_auth_source(def: &InstanceDef) -> Result<Option<PathBuf>, AdapterError> {
    let mut auth_source = None;
    for source in &def.config_sources {
        match source.kind {
            ConfigSourceKind::CodexAuthReadOnlyMount => {
                if auth_source.is_some() {
                    return Err(AdapterError::LoginUnavailable(
                        "codex auth mount is declared more than once".into(),
                    ));
                }
                auth_source = Some(source.path.clone().ok_or_else(|| {
                    AdapterError::LoginUnavailable("codex auth mount path is missing".into())
                })?);
            }
            ConfigSourceKind::CredentialBrokerLoopback => {
                // #96 uses only the controlled read-only auth mount.
                return Err(AdapterError::Unsupported(
                    "codex credential broker loopback is not implemented in #96".into(),
                ));
            }
            _ => {
                return Err(AdapterError::LoginUnavailable(
                    "codex instance declares a foreign configuration source".into(),
                ));
            }
        }
    }
    Ok(auth_source)
}

fn allocate_session_root(base_root: &Path, instance_id: &str, session_id: Option<&str>) -> PathBuf {
    let nonce = SESSION_COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(instance_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(session_id.unwrap_or("probe").as_bytes());
    hasher.update(b"\0");
    hasher.update(std::process::id().to_be_bytes());
    hasher.update(nanos.to_be_bytes());
    hasher.update(nonce.to_be_bytes());
    let digest = hex(&hasher.finalize());
    base_root
        .join("sessions")
        .join(format!("session-{}", &digest[..24]))
}

fn deterministic_session_root(base_root: &Path, instance_id: &str, session_id: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(b"clowder-codex-chat-session-v1\0");
    hasher.update(instance_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(session_id.as_bytes());
    let digest = hex(&hasher.finalize());
    base_root
        .join("sessions")
        .join(format!("session-{}", &digest[..32]))
}

fn prepare_environment(
    config: &CodexInstanceConfig,
) -> Result<CodexSessionEnvironment, AdapterError> {
    if config.persistent_session {
        CodexSessionEnvironment::prepare_or_reopen(config)
    } else {
        CodexSessionEnvironment::prepare(config)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn short_hash(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hex(&hasher.finalize())[..12].to_owned()
}

fn valid_opaque_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn valid_label(value: &str, max_chars: usize) -> bool {
    !value.is_empty()
        && value.chars().count() <= max_chars
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn parse_version_output(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let line = text.lines().next()?.trim();
    let version = line.strip_prefix("codex-cli ")?;
    if version.is_empty()
        || version.len() > 32
        || !version
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '+'))
    {
        return None;
    }
    Some(version.to_owned())
}

#[derive(Debug, Clone, Default)]
struct VersionCheckTestSeams {
    observer: Option<Arc<()>>,
    publish_delay_ms: u64,
    worker_delay: Option<(Duration, Arc<tokio::sync::Notify>)>,
    fail_cleanup_thread: bool,
}

/// Per-executable test seams: keyed by launch binary path so parallel tests
/// never change another test's launch conditions.
static VERSION_CHECK_TEST_SEAMS: Mutex<Vec<(PathBuf, VersionCheckTestSeams)>> =
    Mutex::new(Vec::new());

fn version_seam_key(binary: &Path) -> PathBuf {
    std::fs::canonicalize(binary).unwrap_or_else(|_| binary.to_path_buf())
}

fn update_version_check_seam(binary: &Path, update: impl FnOnce(&mut VersionCheckTestSeams)) {
    let key = version_seam_key(binary);
    let mut entries = VERSION_CHECK_TEST_SEAMS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let index = match entries.iter().position(|(path, _)| path == &key) {
        Some(index) => index,
        None => {
            entries.push((key, VersionCheckTestSeams::default()));
            entries.len() - 1
        }
    };
    update(&mut entries[index].1);
    if entries[index].1.publish_delay_ms == 0
        && entries[index].1.worker_delay.is_none()
        && entries[index].1.observer.is_none()
        && !entries[index].1.fail_cleanup_thread
    {
        entries.remove(index);
    }
}

fn version_check_seams(binary: &Path) -> VersionCheckTestSeams {
    let key = version_seam_key(binary);
    VERSION_CHECK_TEST_SEAMS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .find(|(path, _)| path == &key)
        .map(|(_, seams)| seams.clone())
        .unwrap_or_default()
}

/// One token travels with each submitted closure. Count after cancelled
/// launch futures have dropped, while the blocking pool is still gated.
#[doc(hidden)]
pub fn observe_version_jobs_for_test(binary: &Path, observer: Option<Arc<()>>) {
    update_version_check_seam(binary, |seams| seams.observer = observer);
}

/// Test-only seam: delay PID publication after `spawn()` for one binary path.
#[doc(hidden)]
pub fn configure_version_check_publish_delay_for_test(binary: &Path, delay_ms: u64) {
    update_version_check_seam(binary, |seams| seams.publish_delay_ms = delay_ms);
}

/// Signal that the worker owns the job before delaying child creation.
/// A queued cancellation has different permit semantics.
#[doc(hidden)]
pub fn configure_version_check_worker_delay_for_test(
    binary: &Path,
    delay_ms: u64,
) -> Arc<tokio::sync::Notify> {
    let running = Arc::new(tokio::sync::Notify::new());
    update_version_check_seam(binary, |seams| {
        seams.worker_delay =
            (delay_ms > 0).then(|| (Duration::from_millis(delay_ms), running.clone()));
    });
    running
}

/// Test-only seam: fail creation of the dedicated version cleanup thread for
/// one binary path so the worker-owned completion fallback can be verified.
#[doc(hidden)]
pub fn configure_version_check_cleanup_thread_failure_for_test(binary: &Path, fail: bool) {
    update_version_check_seam(binary, |seams| seams.fail_cleanup_thread = fail);
}

const VERSION_PHASE_QUEUED: u8 = 0;
const VERSION_PHASE_RUNNING: u8 = 1;
const VERSION_PHASE_CANCELLED_QUEUED: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionCompletionOwner {
    Unset,
    CleanupThread,
    Worker,
}

struct VersionCompletionState {
    finished: bool,
    cancelled: bool,
    owner: VersionCompletionOwner,
}

/// Cooperative cancellation and completion state shared by the submitted
/// blocking version worker, the launch future guard and the async cleanup
/// thread. Ownership and the completion handle are established before the
/// blocking task is submitted, not inside the worker closure.
struct VersionCheckControl {
    cancelled: AtomicBool,
    phase: AtomicU8,
    deadline: Instant,
    completion: Mutex<VersionCompletionState>,
    finished_cv: Condvar,
    handle: Arc<CleanupHandle>,
    cleanup_claimed: AtomicBool,
    fail_cleanup_thread: bool,
}

impl VersionCheckControl {
    fn new(deadline: Instant, fail_cleanup_thread: bool) -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            phase: AtomicU8::new(VERSION_PHASE_QUEUED),
            deadline,
            completion: Mutex::new(VersionCompletionState {
                finished: false,
                cancelled: false,
                owner: VersionCompletionOwner::Unset,
            }),
            finished_cv: Condvar::new(),
            handle: CleanupHandle::new(),
            cleanup_claimed: AtomicBool::new(false),
            fail_cleanup_thread,
        })
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn try_start(&self) -> bool {
        self.phase
            .compare_exchange(
                VERSION_PHASE_QUEUED,
                VERSION_PHASE_RUNNING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    fn cancel(&self) -> bool {
        self.cancelled.store(true, Ordering::SeqCst);
        let queued_cancelled = self
            .phase
            .compare_exchange(
                VERSION_PHASE_QUEUED,
                VERSION_PHASE_CANCELLED_QUEUED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok();
        {
            let mut state = self
                .completion
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.cancelled = true;
            if queued_cancelled && !state.finished {
                state.finished = true;
                self.finished_cv.notify_all();
            }
        }
        queued_cancelled
    }

    /// Blocking wait used only by the dedicated background cleanup thread or
    /// fallback paths, never by a Tokio worker thread while running.
    fn wait_finished_blocking(&self) {
        let mut state = self
            .completion
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !state.finished {
            state = self
                .finished_cv
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn run_cleanup_and_complete(&self, env: &CodexSessionEnvironment) {
        if !self.cleanup_claimed.swap(true, Ordering::SeqCst) {
            env.cleanup_on_failure();
        }
        self.handle
            .complete(CleanupOutcome::ok("codex_version_cancel"));
    }

    fn complete_normal(&self, outcome: CleanupOutcome) {
        if self.cleanup_claimed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.handle.complete(outcome);
    }
}

struct VersionCheckCancelGuard {
    control: Arc<VersionCheckControl>,
    env: Option<CodexSessionEnvironment>,
    armed: bool,
}

impl VersionCheckCancelGuard {
    fn new(control: Arc<VersionCheckControl>, env: &CodexSessionEnvironment) -> Self {
        Self {
            control,
            env: Some(env.clone()),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.env = None;
    }

    fn complete_normal(&self, outcome: CleanupOutcome) {
        self.control.complete_normal(outcome);
    }
}

impl Drop for VersionCheckCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Cancellation itself is non-blocking. Queue cancellation marks the
        // task finished immediately because the worker will never spawn a
        // child once it fails to transition QUEUED -> RUNNING. A running
        // worker keeps ownership until it actually stops/reaps its child.
        self.control.cancel();
        let Some(env) = self.env.take() else {
            return;
        };
        let control = Arc::clone(&self.control);
        let handle = Arc::clone(&self.control.handle);
        struct ThreadGuard {
            control: Arc<VersionCheckControl>,
            handle: Arc<CleanupHandle>,
            armed: bool,
        }
        impl Drop for ThreadGuard {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                self.handle
                    .complete_if_pending(CleanupOutcome::failed("codex_version_cancel"));
                let _ = &self.control;
            }
        }
        let spawned = if self.control.fail_cleanup_thread {
            false
        } else {
            let thread_control = Arc::clone(&control);
            let thread_env = env.clone();
            let thread_handle = Arc::clone(&handle);
            std::thread::Builder::new()
                .name("clowder-codex-version-cleanup".to_owned())
                .spawn(move || {
                    let mut guard = ThreadGuard {
                        control: Arc::clone(&thread_control),
                        handle: Arc::clone(&thread_handle),
                        armed: true,
                    };
                    thread_control.wait_finished_blocking();
                    if !thread_control.cleanup_claimed.swap(true, Ordering::SeqCst) {
                        thread_env.cleanup_on_failure();
                    }
                    thread_handle.complete(CleanupOutcome::ok("codex_version_cancel"));
                    guard.armed = false;
                })
                .is_ok()
        };
        if spawned {
            let mut state = self
                .control
                .completion
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.owner = VersionCompletionOwner::CleanupThread;
            return;
        }
        // Cleanup-thread creation failed (or was injected): never release
        // completion while the worker may still own a live child. If the
        // worker already finished / was cancelled while queued, no child can
        // exist and cleanup can run here; otherwise the worker performs the
        // bounded cleanup itself after reaping its child.
        let inline = {
            let mut state = self
                .control
                .completion
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.finished {
                true
            } else {
                state.owner = VersionCompletionOwner::Worker;
                false
            }
        };
        if inline {
            control.run_cleanup_and_complete(&env);
        }
    }
}

struct VersionTaskFinishGuard {
    control: Arc<VersionCheckControl>,
    env: CodexSessionEnvironment,
}

impl Drop for VersionTaskFinishGuard {
    fn drop(&mut self) {
        let do_cleanup = {
            let mut state = self
                .control
                .completion
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.finished {
                state.finished = true;
                self.control.finished_cv.notify_all();
            }
            state.cancelled && state.owner == VersionCompletionOwner::Worker
        };
        if do_cleanup {
            self.control.run_cleanup_and_complete(&self.env);
        }
    }
}

struct VersionChild {
    child: Option<std::process::Child>,
    process_group: bool,
}

enum VersionChildWait {
    Exited(std::process::ExitStatus),
    Alive,
    Failed,
}

impl VersionChild {
    fn new(child: std::process::Child, process_group: bool) -> Self {
        Self {
            child: Some(child),
            process_group,
        }
    }

    fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.as_mut()?.stdout.take()
    }

    fn try_reap(&mut self) -> VersionChildWait {
        let Some(child) = self.child.as_mut() else {
            return VersionChildWait::Failed;
        };
        match crate::adapter::try_reap_group(child, self.process_group, &mut None) {
            Ok(Some(status)) => {
                self.child = None;
                VersionChildWait::Exited(status)
            }
            Ok(None) => VersionChildWait::Alive,
            Err(_) => VersionChildWait::Failed,
        }
    }

    /// Serialized terminate/reap: numeric PID/process-group signals are only
    /// sent while this owner still holds the un-reaped direct child. Once the
    /// direct child is reaped this method is a no-op, so descendant-held pipes
    /// can never cause a stale PGID signal.
    fn terminate_and_reap(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        crate::adapter::terminate_group(&mut child, self.process_group, &mut None);
    }
}

impl Drop for VersionChild {
    fn drop(&mut self) {
        self.terminate_and_reap();
    }
}

// Hold the slot inside the submitted closure, even when its waiter is
// cancelled. Saturation cannot accumulate more jobs in Tokio's blocking pool.
static VERSION_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);

fn verify_codex_version(
    config: &CodexInstanceConfig,
    env: &CodexSessionEnvironment,
    control: &VersionCheckControl,
    seams: VersionCheckTestSeams,
) -> Result<(), AdapterError> {
    let deadline = control.deadline;
    if control.is_cancelled() {
        return Err(AdapterError::StartFailed(
            "codex version check cancelled".into(),
        ));
    }
    if Instant::now() >= deadline {
        return Err(AdapterError::StartFailed(
            "codex version check timed out".into(),
        ));
    }
    let mut cmd = std::process::Command::new(&config.binary);
    cmd.arg("--version");
    configure_controlled_env(&mut cmd, &config.binary, env);
    cmd.current_dir(&env.tmp);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    let process_group = crate::adapter::configure_isolated_process_group(&mut cmd);
    let child = cmd.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            AdapterError::NotInstalled
        } else {
            AdapterError::StartFailed("codex version check could not start".into())
        }
    })?;
    let mut child = VersionChild::new(child, process_group);
    if seams.publish_delay_ms > 0 {
        std::thread::sleep(Duration::from_millis(seams.publish_delay_ms));
    }
    if control.is_cancelled() {
        child.terminate_and_reap();
        return Err(AdapterError::StartFailed(
            "codex version check cancelled".into(),
        ));
    }
    if Instant::now() >= deadline {
        child.terminate_and_reap();
        return Err(AdapterError::StartFailed(
            "codex version check timed out".into(),
        ));
    }
    // Drain in the version worker itself. Keep the leader waitable until
    // EOF, even when a descendant inherited the pipe and the leader exited.
    let mut stdout = child
        .take_stdout()
        .ok_or_else(|| AdapterError::StartFailed("missing version output".into()))?;
    let mut output = Vec::new();
    let mut eof = false;
    let status = loop {
        if control.is_cancelled() {
            return Err(AdapterError::StartFailed(
                "codex version check cancelled".into(),
            ));
        }
        if Instant::now() >= deadline {
            return Err(AdapterError::StartFailed(
                "codex version check timed out".into(),
            ));
        }
        if eof {
            match child.try_reap() {
                VersionChildWait::Exited(status) => break status,
                VersionChildWait::Alive => std::thread::sleep(Duration::from_millis(5)),
                VersionChildWait::Failed => {
                    return Err(AdapterError::StartFailed(
                        "codex version check failed".into(),
                    ));
                }
            }
            continue;
        }
        let mut fd = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut fd, 1, 10) };
        if ready == 0
            || (ready < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted)
        {
            continue;
        }
        if ready < 0 {
            return Err(AdapterError::StartFailed(
                "codex version poll failed".into(),
            ));
        }
        let mut chunk = [0u8; 4096];
        match std::io::Read::read(&mut stdout, &mut chunk) {
            Ok(0) => eof = true,
            Ok(n) if output.len() + n <= MAX_VERSION_OUTPUT_BYTES => {
                output.extend_from_slice(&chunk[..n])
            }
            Ok(_) => {
                return Err(AdapterError::StartFailed(
                    "codex version output exceeded the bound".into(),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                return Err(AdapterError::StartFailed(
                    "codex version read failed".into(),
                ));
            }
        }
    };
    if !status.success() {
        return Err(AdapterError::VersionUnsupported {
            found: "unknown".into(),
        });
    }
    let found = parse_version_output(&output).unwrap_or_else(|| "unknown".into());
    if found == EXPECTED_CODEX_VERSION {
        Ok(())
    } else {
        Err(AdapterError::VersionUnsupported { found })
    }
}

fn same_isolated_home(found: &str, expected: &Path) -> bool {
    let found_path = Path::new(found);
    if !found_path.is_absolute() {
        return false;
    }
    match (
        std::fs::canonicalize(found_path),
        std::fs::canonicalize(expected),
    ) {
        (Ok(found), Ok(expected)) => found == expected,
        _ => found_path == expected,
    }
}

#[derive(Debug, Clone)]
struct SessionBinding {
    directory: PathBuf,
    model: String,
    generation: u64,
}

#[derive(Debug, Default)]
struct AdapterState {
    models: Option<Vec<CodexModel>>,
    sessions: HashMap<String, SessionBinding>,
    confirmed: bool,
    active_turn: Option<String>,
    retired: bool,
}

struct SessionLaunchGuard {
    worker: crate::adapter::CleanupWorker,
    client: Option<Arc<CodexClient>>,
    env: Option<CodexSessionEnvironment>,
    transport: Option<Arc<dyn CodexTransport>>,
    cleanup: Option<CleanupContext>,
    armed: bool,
}

impl SessionLaunchGuard {
    fn new(env: &CodexSessionEnvironment, worker: crate::adapter::CleanupWorker) -> Self {
        Self {
            worker,
            client: None,
            env: Some(env.clone()),
            transport: None,
            cleanup: current_cleanup_context(),
            armed: true,
        }
    }

    fn set_transport(&mut self, transport: Arc<dyn CodexTransport>) {
        self.transport = Some(transport);
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.env = None;
        self.transport = None;
    }

    /// Normal launch-error path: the async client shutdown has already
    /// converged the child, so only the fast directory cleanup remains and can
    /// run synchronously before returning the error.
    fn cleanup_after_shutdown(&mut self) {
        self.armed = false;
        self.transport = None;
        if let Some(env) = self.env.take() {
            env.cleanup_on_failure();
        }
    }
}

impl Drop for SessionLaunchGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let transport = self.transport.take();
        let env = self.env.take();
        // Cancelled launch: never block the Tokio runtime thread on the
        // bounded child shutdown grace. A dedicated thread stops/reaps the
        // transport first, then cleans the isolated session directory; the
        // request/connection cleanup scope awaits this handle asynchronously.
        let handle = CleanupHandle::new();
        let thread_handle = Arc::clone(&handle);
        struct FinishGuard(Arc<CleanupHandle>);
        impl Drop for FinishGuard {
            fn drop(&mut self) {
                self.0
                    .complete_if_pending(CleanupOutcome::failed("codex_launch_cancel"));
            }
        }
        let client = self.client.take();
        self.worker.submit(move |runtime| {
            let _finish = FinishGuard(Arc::clone(&thread_handle));
            if let Some(client) = client {
                runtime.block_on(client.shutdown());
            } else if let Some(transport) = transport {
                transport.stop_blocking();
            }
            if let Some(env) = env {
                env.cleanup_on_failure();
            }
            thread_handle.complete(CleanupOutcome::ok("codex_launch_cancel"));
        });
        if let Some(context) = &self.cleanup {
            context.register(handle);
        } else {
            register_cleanup(handle);
        }
    }
}

/// Test-only deterministic barrier for paused/real-time race regressions.
/// Production never installs one; checks stay immediate no-ops.
#[doc(hidden)]
pub struct ProgressTestBarrier {
    state: Mutex<ProgressTestBarrierState>,
    arrived: tokio::sync::Notify,
    released: tokio::sync::Notify,
}

struct ProgressTestBarrierState {
    armed: bool,
    arrived: bool,
    released: bool,
}

impl ProgressTestBarrier {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(ProgressTestBarrierState {
                armed: true,
                arrived: false,
                released: false,
            }),
            arrived: tokio::sync::Notify::new(),
            released: tokio::sync::Notify::new(),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ProgressTestBarrierState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub async fn wait_arrived(&self) {
        loop {
            if self.lock_state().arrived {
                return;
            }
            let notified = self.arrived.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock_state().arrived {
                return;
            }
            notified.await;
        }
    }

    pub fn release(&self) {
        self.lock_state().released = true;
        self.released.notify_waiters();
    }

    async fn arrive_and_wait(&self) {
        {
            let mut state = self.lock_state();
            if !state.armed {
                return;
            }
            state.armed = false;
            state.arrived = true;
        }
        self.arrived.notify_waiters();
        loop {
            let notified = self.released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock_state().released {
                return;
            }
            notified.await;
        }
    }
}

impl Default for ProgressTestBarrier {
    fn default() -> Self {
        Self::new()
    }
}

struct FailClosedScope {
    worker: crate::adapter::CleanupWorker,
    client: Arc<CodexClient>,
    state: Arc<Mutex<AdapterState>>,
    env: Option<CodexSessionEnvironment>,
    interactions: Arc<InteractionRegistry>,
    interrupts: Arc<InterruptCoordinator>,
    lock: tokio::sync::Mutex<()>,
    // Serializes cleanup start/retirement markers with queued progress
    // commits. Cleanup transitions and progress delivery take this short
    // non-blocking gate, so a progress event is either committed before
    // cleanup starts or suppressed and replaced by the coordinator outcome.
    progress_gate: Arc<Mutex<()>>,
    progress_test_barrier: Mutex<Option<Arc<ProgressTestBarrier>>>,
    approval_test_barrier: Mutex<Option<Arc<ProgressTestBarrier>>>,
    cleanup_start_test_barrier: Mutex<Option<Arc<ProgressTestBarrier>>>,
    retire_test_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    cleanup_context: Option<CleanupContext>,
    shutdown_handle: Mutex<Option<Arc<CleanupHandle>>>,
}

impl FailClosedScope {
    fn state_lock(&self) -> std::sync::MutexGuard<'_, AdapterState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_progress_gate(&self) -> std::sync::MutexGuard<'_, ()> {
        self.progress_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn await_progress_test_barrier(&self) {
        let barrier = self
            .progress_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(barrier) = barrier {
            barrier.arrive_and_wait().await;
        }
    }

    async fn await_approval_test_barrier(&self) {
        let barrier = self
            .approval_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(barrier) = barrier {
            barrier.arrive_and_wait().await;
        }
    }

    async fn await_cleanup_start_test_barrier(&self) {
        let barrier = self
            .cleanup_start_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(barrier) = barrier {
            barrier.arrive_and_wait().await;
        }
    }

    fn mark_retired_parts(
        state: &Arc<Mutex<AdapterState>>,
        interactions: &Arc<InteractionRegistry>,
        interrupts: &Arc<InterruptCoordinator>,
        retire_test_hook: Option<Box<dyn FnOnce() + Send>>,
    ) {
        interrupts.mark_retired();
        interactions.clear_all();
        if let Some(hook) = retire_test_hook {
            hook();
        }
        let mut state = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.retired = true;
        state.models = None;
        state.confirmed = false;
        state.sessions.clear();
        state.active_turn = None;
    }

    pub(super) fn is_retired(&self) -> bool {
        self.state_lock().retired
    }

    fn clear_active_turn(&self, native_turn_id: &str) {
        let mut state = self.state_lock();
        if state.active_turn.as_deref() == Some(native_turn_id) {
            state.active_turn = None;
        }
    }

    fn shutdown_started(&self) -> bool {
        self.shutdown_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    /// Start (or reuse) the single background shutdown/reap owner. The
    /// completion handle is registered in the owning request/connection scope
    /// before any thread runs, so dropping an adapter on cancellation never
    /// blocks the runtime and still keeps permits until the child is reaped
    /// and the isolated session directory is removed.
    fn ensure_shutdown(&self) -> Arc<CleanupHandle> {
        // Publish shutdown under the delivery gate. The worker may not
        // have started retirement yet when the next event is polled.
        let progress = self.lock_progress_gate();
        let mut slot = self
            .shutdown_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(handle) = slot.as_ref() {
            return Arc::clone(handle);
        }
        let handle = CleanupHandle::new();
        *slot = Some(Arc::clone(&handle));
        drop(slot);
        self.client.mark_shutdown_requested();
        drop(progress);
        if let Some(context) = &self.cleanup_context {
            context.register(Arc::clone(&handle));
        }
        if let Some(context) = current_cleanup_context() {
            context.register(Arc::clone(&handle));
        }
        if self.cleanup_context.is_none() && current_cleanup_context().is_none() {
            register_cleanup(Arc::clone(&handle));
        }
        let client = Arc::clone(&self.client);
        let state = Arc::clone(&self.state);
        let env = self.env.clone();
        let interactions = Arc::clone(&self.interactions);
        let interrupts = Arc::clone(&self.interrupts);
        let progress_gate = Arc::clone(&self.progress_gate);
        let retire_test_hook = self
            .retire_test_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let thread_handle = Arc::clone(&handle);
        struct FinishGuard(Arc<CleanupHandle>);
        impl Drop for FinishGuard {
            fn drop(&mut self) {
                self.0
                    .complete_if_pending(CleanupOutcome::failed("codex_shutdown"));
            }
        }
        self.worker.submit(move |runtime| {
            let _finish = FinishGuard(Arc::clone(&thread_handle));
            {
                let _progress = progress_gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                FailClosedScope::mark_retired_parts(
                    &state,
                    &interactions,
                    &interrupts,
                    retire_test_hook,
                );
            }
            runtime.block_on(client.shutdown());
            if let Some(env) = env {
                env.cleanup_after_shutdown();
            }
            thread_handle.complete(CleanupOutcome::ok("codex_shutdown"));
        });
        handle
    }

    fn start_background_shutdown(&self) {
        let _ = self.ensure_shutdown();
    }

    pub(super) async fn shutdown_and_cleanup(&self) {
        let _guard = self.lock.lock().await;
        let handle = self.ensure_shutdown();
        let _outcome = handle.wait().await;
    }
}

struct PendingTurnGuard {
    cleanup: Arc<FailClosedScope>,
    armed: bool,
}

impl PendingTurnGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingTurnGuard {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            self.cleanup.start_background_shutdown();
        }
    }
}

fn fail_closed_caps() -> AdapterCapabilities {
    // #105/#109: the canonical helper in types.rs is the only capability
    // source of truth; do not patch a second matrix here. #104 delegation
    // stays false here until `capabilities()` sees state.confirmed.
    codex_capabilities()
}

/// The live Codex 0.179.0 adapter. One instance owns one controlled process
/// and one isolated per-session `CODEX_HOME`.
pub struct CodexAdapter {
    config: CodexInstanceConfig,
    env: CodexSessionEnvironment,
    client: Arc<CodexClient>,
    state: Arc<Mutex<AdapterState>>,
    capabilities: AdapterCapabilities,
    transport: Arc<dyn CodexTransport>,
    interactions: Arc<InteractionRegistry>,
    interrupts: Arc<InterruptCoordinator>,
    cleanup: Arc<FailClosedScope>,
}

impl Drop for CodexAdapter {
    fn drop(&mut self) {
        // Direct/cancelled drop starts the same async-owned shutdown owner;
        // it never blocks the single-threaded runtime on the child grace.
        self.cleanup.start_background_shutdown();
    }
}

impl std::fmt::Debug for CodexAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexAdapter")
            .field("instance_id", &self.config.instance_id)
            .field("session_root", &self.env.session_root)
            .field("exited", &self.client.process_exited())
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

impl CodexAdapter {
    /// Launch the real app-server binary in an isolated environment and
    /// complete `initialize` / `initialized`.
    pub async fn launch(config: CodexInstanceConfig) -> Result<Arc<Self>, AdapterError> {
        let worker = crate::adapter::CleanupWorker::reserve().await?;
        let env = prepare_environment(&config)?;
        let version_config = config.clone();
        let version_env = env.clone();
        let seams = version_check_seams(&config.binary);
        let version_deadline = Instant::now() + Duration::from_secs(5);
        let version_control = VersionCheckControl::new(version_deadline, seams.fail_cleanup_thread);
        // Completion responsibility and its cleanup-scope handle exist before
        // the blocking task is submitted, so queue cancellation and
        // never-executed drops still converge without waiting for a saturated
        // blocking pool.
        if let Some(context) = current_cleanup_context() {
            context.register(Arc::clone(&version_control.handle));
        } else {
            register_cleanup(Arc::clone(&version_control.handle));
        }
        let mut version_guard = VersionCheckCancelGuard::new(Arc::clone(&version_control), &env);
        let version_task_control = Arc::clone(&version_control);
        let finish_guard = VersionTaskFinishGuard {
            control: Arc::clone(&version_control),
            env: env.clone(),
        };
        let deadline = tokio::time::Instant::from_std(version_deadline);
        let timed_out = || AdapterError::StartFailed("codex version check timed out".into());
        let slot = tokio::time::timeout_at(deadline, VERSION_SLOTS.acquire())
            .await
            .map_err(|_| timed_out())?
            .expect("static semaphore remains open");
        let version_task = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let _finish = finish_guard;
            if !version_task_control.try_start() {
                return Err(AdapterError::StartFailed(
                    "codex version check cancelled".into(),
                ));
            }
            if let Some((delay, running)) = &seams.worker_delay {
                running.notify_one();
                std::thread::sleep(*delay);
            }
            verify_codex_version(&version_config, &version_env, &version_task_control, seams)
        });
        let version_result = tokio::time::timeout_at(deadline, version_task)
            .await
            .map_err(|_| timed_out())?;
        if Instant::now() >= version_deadline {
            return Err(timed_out());
        }
        // The awaited result means the worker already finished; cancellation
        // before this point dropped the future and armed the cleanup guard.
        version_guard.disarm();
        match version_result {
            Ok(Ok(())) => {
                version_guard.complete_normal(CleanupOutcome::ok("codex_version"));
            }
            Ok(Err(error)) => {
                env.cleanup_on_failure();
                version_guard.complete_normal(CleanupOutcome::ok("codex_version"));
                return Err(error);
            }
            Err(_) => {
                env.cleanup_on_failure();
                version_guard.complete_normal(CleanupOutcome::ok("codex_version"));
                return Err(AdapterError::StartFailed(
                    "codex version check task failed".into(),
                ));
            }
        }
        let mut guard = SessionLaunchGuard::new(&env, worker);
        let cmd = StdioTransport::command_for(&config.binary, &config.launch_args, &env);
        let mut policy = StdioShutdownPolicy::default();
        let temporary_turn = !config.probe && !env.persistent;
        if temporary_turn {
            // Keep temporary turns within the two-second cancellation
            // bound including EOF grace, escalation and directory cleanup.
            policy.term_grace = Duration::from_millis(1500);
        }
        let mut stdio_transport = match StdioTransport::spawn(cmd, policy) {
            Ok(transport) => transport,
            Err(error) => {
                guard.cleanup_after_shutdown();
                return Err(error);
            }
        };
        if temporary_turn {
            // Direct callers observe termination via the PID. Probe cleanup
            // stays on its reserved worker and persistent launch rollback
            // stays with the guard.
            stdio_transport
                .own_temporary_environment(guard.env.take().expect("launch environment"));
        }
        stdio_transport.set_probe_mode(config.probe);
        let transport: Arc<dyn CodexTransport> = Arc::new(stdio_transport);
        guard.set_transport(Arc::clone(&transport));
        Self::finish_launch(config, env, transport, guard).await
    }

    /// Test seam: use a fake transport while running the same environment
    /// preparation and initialize handshake.
    pub async fn with_transport(
        config: CodexInstanceConfig,
        transport: Arc<dyn CodexTransport>,
    ) -> Result<Arc<Self>, AdapterError> {
        let worker = crate::adapter::CleanupWorker::reserve().await?;
        let env = prepare_environment(&config)?;
        let mut guard = SessionLaunchGuard::new(&env, worker);
        guard.set_transport(Arc::clone(&transport));
        Self::finish_launch(config, env, transport, guard).await
    }

    async fn finish_launch(
        config: CodexInstanceConfig,
        env: CodexSessionEnvironment,
        transport: Arc<dyn CodexTransport>,
        mut guard: SessionLaunchGuard,
    ) -> Result<Arc<Self>, AdapterError> {
        let interactions = Arc::new(InteractionRegistry::new_with_probe_mode(
            Arc::clone(&transport),
            config.probe,
            config.request_timeout,
        ));
        let interaction_transport: Arc<dyn CodexTransport> = Arc::new(InteractionTransport::new(
            Arc::clone(&transport),
            Arc::clone(&interactions),
        ));
        // #105 owns interactive command approval at the transport seam. Every
        // other server request (including question and the nine unverified
        // server-request classes) stays fail-closed with `-32601`, regardless
        // of the legacy #96 policy setting kept in the frozen config DTO.
        let client = Arc::new(CodexClient::new_with_probe_mode(
            interaction_transport,
            config.request_timeout,
            ApprovalFailClosedPolicy::MethodNotFound,
            config.probe,
        ));
        guard.client = Some(client.clone());
        let init_params = json!({
            "clientInfo": {
                "name": CODEX_CLIENT_NAME,
                "version": CODEX_CLIENT_VERSION
            },
            "capabilities": {"experimentalApi": true}
        });
        let result = match client.request_result("initialize", Some(init_params)).await {
            Ok(result) => result,
            Err(error) => {
                client.shutdown().await;
                guard.cleanup_after_shutdown();
                return Err(error.into_adapter_error());
            }
        };
        let codex_home = result.get("codexHome").and_then(Value::as_str);
        if let Some(value) = codex_home {
            if !same_isolated_home(value, &env.codex_home) {
                client.shutdown().await;
                guard.cleanup_after_shutdown();
                return Err(AdapterError::LoginUnavailable(
                    "codex did not acknowledge the isolated CODEX_HOME".into(),
                ));
            }
        } else {
            client.shutdown().await;
            guard.cleanup_after_shutdown();
            return Err(AdapterError::Protocol(
                "codex initialize omitted codexHome".into(),
            ));
        }
        if let Err(error) = client
            .send_notification("initialized", Some(json!({})))
            .await
        {
            client.shutdown().await;
            guard.cleanup_after_shutdown();
            return Err(error.into_adapter_error());
        }
        let state = Arc::new(Mutex::new(AdapterState::default()));
        let interrupts = Arc::new(InterruptCoordinator::new(
            Arc::clone(&transport),
            env.session_root.clone(),
        ));
        let cleanup = Arc::new(FailClosedScope {
            worker: guard.worker.clone(),
            client: Arc::clone(&client),
            state: Arc::clone(&state),
            env: guard.env.take(),
            interactions: Arc::clone(&interactions),
            interrupts: Arc::clone(&interrupts),
            lock: tokio::sync::Mutex::new(()),
            progress_gate: Arc::new(Mutex::new(())),
            progress_test_barrier: Mutex::new(None),
            approval_test_barrier: Mutex::new(None),
            cleanup_start_test_barrier: Mutex::new(None),
            retire_test_hook: Mutex::new(None),
            cleanup_context: current_cleanup_context(),
            shutdown_handle: Mutex::new(None),
        });
        guard.disarm();
        Ok(Arc::new(Self {
            config,
            env,
            client,
            state,
            capabilities: fail_closed_caps(),
            transport,
            interactions,
            interrupts,
            cleanup,
        }))
    }

    pub fn session_environment(&self) -> &CodexSessionEnvironment {
        &self.env
    }

    pub fn child_pid(&self) -> Option<u32> {
        self.transport.pid()
    }

    pub fn capabilities(&self) -> AdapterCapabilities {
        if !self.state_lock().confirmed {
            return fail_closed_caps();
        }
        let mut capabilities = self.capabilities.clone();
        // OD-01: delegation is published only after a real, confirmed probe.
        capabilities.supports_delegation = true;
        capabilities.sanitized()
    }

    pub fn client(&self) -> Arc<CodexClient> {
        Arc::clone(&self.client)
    }

    /// Test-only seam: shorten private interrupt waits and optionally exempt a
    /// controlled residual pid from signal delivery so residual handling can
    /// be verified deterministically. Production never calls this method.
    #[doc(hidden)]
    pub fn configure_interrupt_test_seams(
        &self,
        post_ack_ms: u64,
        term_wait_ms: u64,
        kill_wait_ms: u64,
        rescan_ms: u64,
        skipped_pids: &[u32],
    ) {
        self.interrupts.configure_test_seams(
            post_ack_ms,
            term_wait_ms,
            kill_wait_ms,
            rescan_ms,
            skipped_pids,
        );
    }

    /// Test-only seam: pause the next queued-progress commit checkpoint so a
    /// regression can start shared cleanup in between the health read and the
    /// commit. Production never calls this method.
    #[doc(hidden)]
    pub fn install_progress_test_barrier(&self, barrier: Arc<ProgressTestBarrier>) {
        *self
            .cleanup
            .progress_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(barrier);
    }

    /// Test-only seam: pause approval admission after pending candidates were
    /// fetched and shared-state checks completed, before the admission clock
    /// sample. Production never calls this method.
    #[doc(hidden)]
    pub fn install_approval_test_barrier(&self, barrier: Arc<ProgressTestBarrier>) {
        *self
            .cleanup
            .approval_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(barrier);
    }

    /// Test-only seam: pause a stop-request cleanup after Cleaning was claimed
    /// and before its bounded cleanup runs or settles. Production never calls
    /// this method.
    #[doc(hidden)]
    pub fn install_cleanup_start_test_barrier(&self, barrier: Arc<ProgressTestBarrier>) {
        *self
            .cleanup
            .cleanup_start_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(barrier);
    }

    /// Test-only seam: pause retirement between the coordinator retirement
    /// marker and the shared AdapterState flag. Production never calls this
    /// method.
    #[doc(hidden)]
    pub fn set_retire_test_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .cleanup
            .retire_test_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Box::new(hook));
    }

    fn state_lock(&self) -> std::sync::MutexGuard<'_, AdapterState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn recovery_store(&self) -> Result<FileRecoveryExpectationStore, AdapterError> {
        FileRecoveryExpectationStore::new(self.env.session_root.join("recovery")).map_err(|_| {
            AdapterError::Protocol("codex recovery expectation store is unavailable".into())
        })
    }

    fn load_recovery_expectation(
        &self,
        native_session_id: &str,
    ) -> Result<RecoveryExpectation, AdapterError> {
        let store = self.recovery_store()?;
        match store.load(native_session_id) {
            Ok(Some(expectation)) => Ok(expectation),
            Ok(None) => Ok(RecoveryExpectation::new(Vec::new())),
            Err(_) => Err(AdapterError::Protocol(
                "codex recovery expectation could not be loaded".into(),
            )),
        }
    }

    fn record_expected_turn(
        &self,
        native_session_id: &str,
        turn_id: &str,
    ) -> Result<(), AdapterError> {
        if !valid_opaque_id(turn_id) {
            return Err(AdapterError::Protocol(
                "codex turn id is invalid for recovery expectation".into(),
            ));
        }
        let store = self.recovery_store()?;
        let mut expectation = match store.load(native_session_id) {
            Ok(Some(expectation)) => expectation,
            Ok(None) => RecoveryExpectation::new(Vec::new()),
            Err(_) => {
                return Err(AdapterError::Protocol(
                    "codex recovery expectation could not be loaded".into(),
                ));
            }
        };
        if !expectation.turn_ids.iter().any(|id| id == turn_id) {
            if expectation.turn_ids.len() >= RECOVERY_MAX_TURNS {
                return Err(AdapterError::Protocol(
                    "codex recovery expectation exceeded its bound".into(),
                ));
            }
            expectation.turn_ids.push(turn_id.to_owned());
            // A newly started turn changes the projected items revision; clear
            // the old revision so the next verified recovery records the new one.
            expectation.items_revision = None;
            store.save(native_session_id, &expectation).map_err(|_| {
                AdapterError::Protocol("codex recovery expectation could not be persisted".into())
            })?;
        }
        Ok(())
    }

    fn ensure_live(&self) -> Result<(), AdapterError> {
        if self.state_lock().retired {
            return Err(AdapterError::Unknown(
                "codex adapter was stopped after fail-closed cleanup".into(),
            ));
        }
        Ok(())
    }

    fn invalidate_capabilities(&self) {
        let mut state = self.state_lock();
        state.models = None;
        state.confirmed = false;
    }

    fn invalidate_all(&self) {
        self.interactions.clear_all();
        let mut state = self.state_lock();
        state.models = None;
        state.confirmed = false;
        state.sessions.clear();
        state.active_turn = None;
    }

    async fn protocol_failure(&self, detail: &'static str) -> AdapterError {
        self.cleanup.shutdown_and_cleanup().await;
        AdapterError::Protocol(detail.to_owned())
    }

    async fn client_failure(&self, error: CodexClientError, clear_sessions: bool) -> AdapterError {
        match error {
            CodexClientError::Timeout
            | CodexClientError::Closed
            | CodexClientError::Malformed
            | CodexClientError::WriteFailed
            | CodexClientError::Overflow => {
                self.cleanup.shutdown_and_cleanup().await;
            }
            CodexClientError::Protocol | CodexClientError::Stale => {
                if clear_sessions {
                    self.invalidate_all();
                } else {
                    self.invalidate_capabilities();
                }
            }
        }
        error.into_adapter_error()
    }

    async fn fetch_models(&self) -> Result<Vec<CodexModel>, AdapterError> {
        let mut models: Vec<CodexModel> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_CODEX_LIST_PAGES {
            let mut params = json!({"limit": 5});
            if let Some(cursor) = &cursor {
                params["cursor"] = json!(cursor);
            }
            let result = match self.client.request_result("model/list", Some(params)).await {
                Ok(result) => result,
                Err(error) => return Err(self.client_failure(error, false).await),
            };
            let (page, next_cursor) = match parse_models_page(&result) {
                Ok(page) => page,
                Err(()) => {
                    return Err(self
                        .protocol_failure("codex model/list response was malformed")
                        .await);
                }
            };
            for model in page {
                if !seen_ids.insert(model.id.clone()) {
                    return Err(self
                        .protocol_failure("codex model/list repeated a model id")
                        .await);
                }
                models.push(model);
                if models.len() > MAX_CODEX_TOTAL_MODELS {
                    return Err(self
                        .protocol_failure("codex model/list exceeded the model bound")
                        .await);
                }
            }
            match next_cursor {
                None => return Ok(models),
                Some(next) => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(self
                            .protocol_failure("codex model/list repeated a cursor")
                            .await);
                    }
                    cursor = Some(next);
                }
            }
        }
        Err(self
            .protocol_failure("codex model/list exceeded the page bound")
            .await)
    }

    async fn ensure_models(&self) -> Result<Vec<CodexModel>, AdapterError> {
        if let Some(models) = self.state_lock().models.clone() {
            return Ok(models);
        }
        let models = self.fetch_models().await?;
        self.state_lock().models = Some(models.clone());
        Ok(models)
    }

    async fn validate_model_selection(
        &self,
        model: &ModelSelection,
    ) -> Result<(CodexModel, Option<String>), AdapterError> {
        if model.provider_id != crate::adapter::PROVIDER_ID_CODEX {
            return Err(AdapterError::InvalidModelSelection {
                model: model.id.clone(),
                detail: "provider_id must be codex".into(),
            });
        }
        if !valid_label(&model.id, crate::adapter::MAX_MODEL_LABEL_CHARS) {
            return Err(AdapterError::InvalidModelSelection {
                model: "invalid".into(),
                detail: "model id is invalid".into(),
            });
        }
        if !valid_label(&model.variant, crate::adapter::MAX_MODEL_VARIANT_CHARS) {
            return Err(AdapterError::InvalidModelSelection {
                model: model.id.clone(),
                detail: "variant is invalid".into(),
            });
        }
        let models = self.ensure_models().await?;
        let found = models
            .into_iter()
            .find(|entry| entry.id == model.id && !entry.hidden)
            .ok_or_else(|| AdapterError::InvalidModelSelection {
                model: model.id.clone(),
                detail: "model is not advertised by model/list".into(),
            })?;
        let effort = if model.variant == CODEX_DEFAULT_VARIANT {
            None
        } else {
            if !found.supports_effort(&model.variant) {
                return Err(AdapterError::InvalidModelSelection {
                    model: model.id.clone(),
                    detail: "reasoning effort is not advertised by model/list".into(),
                });
            }
            Some(model.variant.clone())
        };
        Ok((found, effort))
    }

    /// Refuse active-turn steering before touching the wire.
    pub async fn steer(&self, _native_session_id: &str, _text: &str) -> Result<(), AdapterError> {
        Err(AdapterError::Unsupported(
            "codex active-turn steer is unsupported (supports_steer=false)".into(),
        ))
    }

    /// Real cursor pagination over `thread/turns/list` for an owned session.
    pub async fn list_thread_turns(
        &self,
        native_session_id: &str,
        params: ThreadTurnsListParams,
    ) -> Result<ThreadTurnsPage, AdapterError> {
        self.ensure_live()?;
        if !self.state_lock().sessions.contains_key(native_session_id) {
            return Err(AdapterError::SessionNotOwned(
                "codex session is not owned by this adapter".into(),
            ));
        }
        if params.limit == 0 || params.limit > 100 {
            return Err(AdapterError::Protocol(
                "codex pagination limit is out of bounds".into(),
            ));
        }
        if let Some(cursor) = &params.cursor
            && !valid_opaque_id(cursor)
        {
            return Err(AdapterError::Protocol(
                "codex pagination cursor is invalid".into(),
            ));
        }
        if let Some(view) = &params.items_view
            && !valid_label(view, 64)
        {
            return Err(AdapterError::Protocol(
                "codex pagination itemsView is invalid".into(),
            ));
        }
        let mut wire = json!({
            "threadId": native_session_id,
            "limit": params.limit,
            "sortDirection": params.sort_direction.as_str(),
        });
        if let Some(cursor) = &params.cursor {
            wire["cursor"] = json!(cursor);
        }
        if let Some(view) = &params.items_view {
            wire["itemsView"] = json!(view);
        }
        let result = match self
            .client
            .request_result("thread/turns/list", Some(wire))
            .await
        {
            Ok(result) => result,
            Err(error) => return Err(self.client_failure(error, false).await),
        };
        match parse_turns_page(&result, native_session_id) {
            Ok(page) => Ok(page),
            Err(()) => Err(self
                .protocol_failure("codex thread/turns/list response was malformed")
                .await),
        }
    }

    /// Failure path shared by `create_session` / `open_turn` after protocol
    /// errors from the client.
    async fn fail_closed_turn_request(&self, error: CodexClientError) -> AdapterError {
        self.client_failure(error, true).await
    }

    async fn finish_interrupt_ack_failure(
        &self,
        generation: u64,
        native_session_id: &str,
        turn_handle: &str,
        diagnostic: InterruptDiagnostic,
    ) -> Result<bool, AdapterError> {
        let trigger = match diagnostic {
            InterruptDiagnostic::InterruptTimeout => CleanupTrigger::AckTimeout,
            _ => CleanupTrigger::TransportFailed,
        };
        let outcome_result = |outcome: InterruptOutcome, context: &'static str| match outcome {
            InterruptOutcome::TerminalInterrupted => Ok(true),
            InterruptOutcome::NeedsVerification(diagnostic) => Err(AdapterError::Unknown(format!(
                "codex interrupt failed closed: {context}: {}",
                diagnostic.code()
            ))),
        };
        let decision = {
            let _gate = self.cleanup.lock_progress_gate();
            self.interrupts.begin_ack_failure_cleanup(
                generation,
                native_session_id,
                turn_handle,
                trigger,
            )
        };
        if matches!(decision, AckFailureDecision::RunCleanup) {
            self.cleanup.await_cleanup_start_test_barrier().await;
        }
        match decision {
            AckFailureDecision::NaturalSettled => Ok(true),
            AckFailureDecision::RunCleanup => {
                let outcome = self
                    .interrupts
                    .run_claimed_cleanup(
                        generation,
                        native_session_id,
                        turn_handle,
                        self.cleanup.as_ref(),
                    )
                    .await;
                outcome_result(outcome, "cleanup")
            }
            AckFailureDecision::WaitCleanup => {
                let outcome = self
                    .interrupts
                    .wait_for_cleanup_outcome(generation, native_session_id, turn_handle)
                    .await;
                match outcome {
                    Some(outcome) => outcome_result(outcome, "settled"),
                    None => Err(AdapterError::Unknown(
                        "codex interrupt acknowledgement state was unavailable".into(),
                    )),
                }
            }
            AckFailureDecision::Unavailable => Err(AdapterError::Unknown(
                "codex interrupt acknowledgement state was unavailable".into(),
            )),
        }
    }
}

fn parse_models_page(result: &Value) -> Result<(Vec<CodexModel>, Option<String>), ()> {
    let data = result.get("data").and_then(Value::as_array).ok_or(())?;
    if data.len() > MAX_CODEX_MODELS_PER_PAGE {
        return Err(());
    }
    let mut models = Vec::with_capacity(data.len());
    for item in data {
        let object = item.as_object().ok_or(())?;
        let id = object.get("id").and_then(Value::as_str).ok_or(())?;
        if !valid_label(id, crate::adapter::MAX_MODEL_LABEL_CHARS) {
            return Err(());
        }
        let display_name = match object.get("displayName") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => {
                if name.is_empty() {
                    None
                } else if valid_label(name, crate::adapter::MAX_MODEL_LABEL_CHARS) {
                    Some(name.clone())
                } else {
                    return Err(());
                }
            }
            Some(_) => return Err(()),
        };
        let hidden = match object.get("hidden") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(hidden)) => *hidden,
            Some(_) => return Err(()),
        };
        let is_default = match object.get("isDefault") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err(()),
        };
        let supported_reasoning_efforts = match object.get("supportedReasoningEfforts") {
            None => None,
            Some(Value::Array(entries)) => {
                // A present but empty list fails closed (NB01).
                if entries.is_empty() {
                    return Err(());
                }
                let mut efforts = Vec::with_capacity(entries.len());
                let mut seen = HashSet::new();
                for entry in entries {
                    let effort = entry
                        .as_object()
                        .and_then(|entry| entry.get("reasoningEffort"))
                        .and_then(Value::as_str)
                        .ok_or(())?;
                    if !valid_label(effort, crate::adapter::MAX_MODEL_VARIANT_CHARS)
                        || !seen.insert(effort.to_owned())
                    {
                        return Err(());
                    }
                    efforts.push(effort.to_owned());
                }
                Some(efforts)
            }
            Some(_) => return Err(()),
        };
        let default_reasoning_effort = match object.get("defaultReasoningEffort") {
            None | Some(Value::Null) => None,
            Some(Value::String(effort)) => {
                if !valid_label(effort, crate::adapter::MAX_MODEL_VARIANT_CHARS) {
                    return Err(());
                }
                if let Some(efforts) = &supported_reasoning_efforts
                    && !efforts.iter().any(|entry| entry == effort)
                {
                    return Err(());
                }
                Some(effort.clone())
            }
            Some(_) => return Err(()),
        };
        models.push(CodexModel {
            id: id.to_owned(),
            display_name,
            supported_reasoning_efforts,
            default_reasoning_effort,
            is_default,
            hidden,
        });
    }
    let next_cursor = parse_optional_cursor(result.get("nextCursor"))?;
    Ok((models, next_cursor))
}

fn parse_optional_cursor(value: Option<&Value>) -> Result<Option<String>, ()> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(cursor)) => {
            if valid_opaque_id(cursor) {
                Ok(Some(cursor.clone()))
            } else {
                Err(())
            }
        }
        Some(_) => Err(()),
    }
}

fn parse_turns_page(result: &Value, expected_thread_id: &str) -> Result<ThreadTurnsPage, ()> {
    let mut page_thread_id = None;
    if let Some(thread_value) = result.get("threadId") {
        let thread_id = thread_value.as_str().ok_or(())?;
        if !valid_opaque_id(thread_id) || thread_id != expected_thread_id {
            return Err(());
        }
        page_thread_id = Some(thread_id.to_owned());
    }
    let data = result.get("data").and_then(Value::as_array).ok_or(())?;
    if data.len() > MAX_CODEX_TURNS_PER_PAGE {
        return Err(());
    }
    let mut turns = Vec::with_capacity(data.len());
    for item in data {
        let object = item.as_object().ok_or(())?;
        let id = object.get("id").and_then(Value::as_str).ok_or(())?;
        if !valid_opaque_id(id) {
            return Err(());
        }
        let status = match object.get("status") {
            None | Some(Value::Null) => "unknown".to_owned(),
            Some(Value::String(status)) => {
                if !valid_label(status, 128) {
                    return Err(());
                }
                status.clone()
            }
            Some(_) => return Err(()),
        };
        turns.push(CodexTurnSummary {
            id: id.to_owned(),
            status,
        });
    }
    let next_cursor = parse_optional_cursor(result.get("nextCursor"))?;
    let backwards_cursor = parse_optional_cursor(result.get("backwardsCursor"))?;
    let items_revision = match result.get("itemsRevision") {
        None | Some(Value::Null) => None,
        Some(Value::String(revision)) if valid_opaque_id(revision) => Some(revision.clone()),
        Some(_) => return Err(()),
    };
    Ok(ThreadTurnsPage {
        turns,
        next_cursor,
        backwards_cursor,
        items_revision,
        thread_id: page_thread_id,
    })
}

impl AgentAdapter for CodexAdapter {
    fn process_exited(&self) -> bool {
        self.client.process_exited() || self.cleanup.is_retired()
    }

    fn probe_directory<'a>(
        &'a self,
        directory: &'a Path,
    ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>> {
        Box::pin(async move {
            self.ensure_live()?;
            let canonical =
                validate_allowed_directory(&self.config.allowed_directories, directory)?;
            let _ = canonical;
            let models = match self.fetch_models().await {
                Ok(models) => models,
                Err(error) => {
                    self.invalidate_capabilities();
                    return Err(error);
                }
            };
            let options: Vec<ModelOption> = models
                .iter()
                .filter_map(CodexModel::to_model_option)
                .collect();
            let has_visible = models
                .iter()
                .any(|model| model.to_model_option().is_some_and(|option| option.enabled));
            if options.is_empty() || !has_visible {
                self.invalidate_capabilities();
                return Ok(AdapterDirectoryProbe {
                    models: Vec::new(),
                    capabilities: None,
                });
            }
            {
                let mut state = self.state_lock();
                state.models = Some(models);
                state.confirmed = true;
            }
            Ok(AdapterDirectoryProbe {
                models: options,
                capabilities: Some(self.capabilities()),
            })
        })
    }

    fn create_session<'a>(
        &'a self,
        request: SessionCreateRequest,
    ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
        Box::pin(async move {
            self.ensure_live()?;
            if !request.config_options.is_empty() {
                return Err(AdapterError::Unsupported(
                    "codex config_options are not supported".into(),
                ));
            }
            if request.mcp_injection.is_some() {
                return Err(AdapterError::Unsupported(
                    "codex mcp injection is not supported".into(),
                ));
            }
            let canonical =
                validate_allowed_directory(&self.config.allowed_directories, &request.directory)?;
            let Some(cwd) = canonical.to_str().map(str::to_owned) else {
                return Err(AdapterError::InvalidDirectory(
                    "directory is not valid UTF-8".into(),
                ));
            };
            let (model, effort) = match self.validate_model_selection(&request.model).await {
                Ok(pair) => pair,
                Err(error) => {
                    self.invalidate_capabilities();
                    return Err(error);
                }
            };
            let wire = json!({
                "cwd": cwd,
                "model": model.id,
                "sandbox": CODEX_SANDBOX_READ_ONLY,
                "approvalPolicy": self.config.approval_policy,
            });
            let result = match self.client.request_result("thread/start", Some(wire)).await {
                Ok(result) => result,
                Err(error) => return Err(self.fail_closed_turn_request(error).await),
            };
            let thread_id = match result
                .pointer("/thread/id")
                .and_then(Value::as_str)
                .filter(|id| valid_opaque_id(id))
            {
                Some(id) => id.to_owned(),
                None => {
                    return Err(self
                        .protocol_failure("codex thread/start response omitted the thread id")
                        .await);
                }
            };
            {
                let mut state = self.state_lock();
                state.sessions.insert(
                    thread_id.clone(),
                    SessionBinding {
                        directory: canonical.clone(),
                        model: model.id.clone(),
                        generation: CODEX_RECOVERY_GENERATION,
                    },
                );
                state.confirmed = true;
            }
            let variant = effort.unwrap_or_else(|| CODEX_DEFAULT_VARIANT.to_owned());
            Ok(SessionCreateOutcome {
                info: SessionInfo {
                    id: thread_id,
                    model: Some(ModelRef {
                        provider_id: crate::adapter::PROVIDER_ID_CODEX.to_owned(),
                        id: model.id.clone(),
                        variant: Some(variant),
                    }),
                    location_directory: Some(cwd),
                    title: None,
                    outcome: Some("idle".to_owned()),
                },
                capabilities: Some(self.capabilities()),
            })
        })
    }

    fn adopt_session<'a>(
        &'a self,
        request: SessionAdoptRequest,
    ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
        Box::pin(async move {
            self.ensure_live()?;
            if !request.config_options.is_empty() {
                return Err(AdapterError::Unsupported(
                    "codex config_options are not supported".into(),
                ));
            }
            if request.mcp_injection.is_some() {
                return Err(AdapterError::Unsupported(
                    "codex mcp injection is not supported".into(),
                ));
            }
            let canonical =
                validate_allowed_directory(&self.config.allowed_directories, &request.directory)?;
            if !valid_label(&request.model.id, crate::adapter::MAX_MODEL_LABEL_CHARS) {
                self.invalidate_capabilities();
                return Err(AdapterError::InvalidModelSelection {
                    model: "invalid".into(),
                    detail: "model id is invalid".into(),
                });
            }
            if !valid_label(
                &request.model.variant,
                crate::adapter::MAX_MODEL_VARIANT_CHARS,
            ) {
                self.invalidate_capabilities();
                return Err(AdapterError::InvalidModelSelection {
                    model: request.model.id.clone(),
                    detail: "variant is invalid".into(),
                });
            }
            if request.model.provider_id != crate::adapter::PROVIDER_ID_CODEX {
                self.invalidate_capabilities();
                return Err(AdapterError::SessionBindingChanged(
                    "codex session model provider changed".into(),
                ));
            }
            let existing_binding = {
                self.state_lock()
                    .sessions
                    .get(&request.native_session_id)
                    .cloned()
            };
            if let Some(binding) = existing_binding {
                // Same-process ownership compatibility (#96). Cross-process
                // adoption takes the real resume/paged-history recovery path.
                if canonical != binding.directory {
                    self.invalidate_capabilities();
                    return Err(AdapterError::SessionBindingChanged(
                        "codex session directory binding changed".into(),
                    ));
                }
                if request.model.id != binding.model
                    || binding.generation != CODEX_RECOVERY_GENERATION
                {
                    self.invalidate_capabilities();
                    return Err(AdapterError::SessionBindingChanged(
                        "codex session model binding changed".into(),
                    ));
                }
                return Ok(Some(self.capabilities()));
            }
            let recovery_request = RecoveryRequest {
                native_session_id: request.native_session_id.clone(),
                binding: RecoveryBinding {
                    canonical_directory: canonical.clone(),
                    model: request.model.id.clone(),
                    generation: CODEX_RECOVERY_GENERATION,
                },
                current_generation: CODEX_RECOVERY_GENERATION,
                expectation: RecoveryExpectation::new(Vec::new()),
                page_size: RECOVERY_DEFAULT_PAGE_SIZE,
            };
            let outcome = RecoveryMachine::new(recovery_request)
                .verify_resume_only(&self.client)
                .await;
            if outcome.state != RecoveryState::Verified {
                self.invalidate_capabilities();
                let error = outcome.adapter_error().unwrap_or_else(|| {
                    AdapterError::Protocol("codex session recovery failed".into())
                });
                if outcome.state == RecoveryState::Failed {
                    self.cleanup.shutdown_and_cleanup().await;
                }
                return Err(error);
            }
            self.state_lock().sessions.insert(
                request.native_session_id.clone(),
                SessionBinding {
                    directory: canonical,
                    model: request.model.id.clone(),
                    generation: CODEX_RECOVERY_GENERATION,
                },
            );
            Ok(Some(self.capabilities()))
        })
    }

    fn open_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        request: TurnRequest,
    ) -> AdapterFuture<'a, Result<Box<dyn AdapterTurn>, AdapterError>> {
        Box::pin(async move {
            self.ensure_live()?;
            // A zero idle window expires on the first poll of a confirmed
            // turn. The start RPC and binding still need a finite budget.
            let start_budget = if self.config.turn_timeout.is_zero() {
                self.config.request_timeout
            } else {
                self.config.turn_timeout
            };
            let start_deadline = Instant::now() + start_budget;
            let bind_deadline = client::rpc_wait_deadline(start_deadline);
            if !request.config_options.is_empty() {
                return Err(AdapterError::Unsupported(
                    "codex config_options are not supported".into(),
                ));
            }
            if !self.state_lock().sessions.contains_key(native_session_id) {
                return Err(AdapterError::SessionNotOwned(
                    "codex session is not owned by this adapter".into(),
                ));
            }
            if self.state_lock().active_turn.is_some() {
                return Err(AdapterError::Unsupported(
                    "codex active-turn steer is unsupported (supports_steer=false)".into(),
                ));
            }
            let (model, effort) = match self.validate_model_selection(&request.model).await {
                Ok(pair) => pair,
                Err(error) => {
                    self.invalidate_capabilities();
                    return Err(error);
                }
            };
            let effort = match request.effort {
                Some(effort) => {
                    if !valid_label(&effort, crate::adapter::MAX_MODEL_VARIANT_CHARS)
                        || !model.supports_effort(&effort)
                    {
                        return Err(AdapterError::Unsupported(
                            "codex reasoning effort is not advertised by model/list".into(),
                        ));
                    }
                    Some(effort)
                }
                None => effort,
            };
            {
                let mut state = self.state_lock();
                if state.active_turn.is_some() {
                    return Err(AdapterError::Unsupported(
                        "codex active-turn steer is unsupported (supports_steer=false)".into(),
                    ));
                }
                state.active_turn = Some("pending".to_owned());
            }
            self.interactions
                .begin_turn_until(native_session_id, start_deadline);
            let mut pending_guard = PendingTurnGuard {
                cleanup: Arc::clone(&self.cleanup),
                armed: true,
            };
            let notifications = self.client.subscribe_notifications();
            let interaction_signals = self.interactions.subscribe();
            let mut wire = json!({
                "threadId": native_session_id,
                "input": [{"type": "text", "text": request.text}],
                "model": model.id,
            });
            if let Some(effort) = &effort {
                wire["effort"] = json!(effort);
            }
            let result = match self
                .client
                .request_result_until("turn/start", Some(wire), start_deadline)
                .await
            {
                Ok(result) => result,
                Err(error) => return Err(self.fail_closed_turn_request(error).await),
            };
            let turn_id = match result
                .pointer("/turn/id")
                .and_then(Value::as_str)
                .filter(|id| valid_opaque_id(id))
            {
                Some(id) => id.to_owned(),
                None => {
                    return Err(self
                        .protocol_failure("codex turn/start response omitted the turn id")
                        .await);
                }
            };
            if self
                .record_expected_turn(native_session_id, &turn_id)
                .is_err()
            {
                return Err(self
                    .protocol_failure("codex recovery expectation could not be recorded")
                    .await);
            }
            {
                let mut state = self.state_lock();
                state.active_turn = Some(turn_id.clone());
            }
            let bind_result = match tokio::time::timeout_at(
                bind_deadline,
                self.interactions
                    .bind_turn_async(native_session_id, &turn_id),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(CodexClientError::Timeout),
            };
            if let Err(error) = bind_result {
                return Err(self.client_failure(error, true).await);
            }
            let interrupt_generation = match self.interrupts.bind_turn(native_session_id, &turn_id)
            {
                Ok(generation) => generation,
                Err(error) => return Err(error),
            };
            let public_session_id = format!("codex-session-{}", short_hash(native_session_id));
            // #165 sliding idle window: the timeout is retained as an idle
            // interval and starts when the active turn is confirmed. Only a
            // non-terminal event actually delivered to the caller renews it.
            let idle_timeout = self.config.turn_timeout;
            let last_progress = tokio::time::Instant::now();
            self.interactions.set_idle_deadline(
                native_session_id,
                &turn_id,
                last_progress.into_std() + idle_timeout,
            );
            let coordinator_signals = self.interrupts.subscribe();
            pending_guard.disarm();
            Ok(Box::new(CodexTurn {
                cleanup: Arc::clone(&self.cleanup),
                interactions: Arc::clone(&self.interactions),
                interaction_signals,
                interrupt_coordinator: Arc::clone(&self.interrupts),
                interrupt_generation,
                coordinator_signals,
                notifications_closed: false,
                native_session_id: native_session_id.to_owned(),
                native_turn_id: turn_id.clone(),
                turn_handle: NativeTurnHandle::new(turn_id),
                public_session_id,
                idle_timeout,
                last_progress,
                notifications,
                pending_events: VecDeque::new(),
                emitted_permissions: HashSet::new(),
                item_ids: HashMap::new(),
                item_seq: 0,
                delta_ordinal: 0,
                text_ordinal: 0,
                final_texts: Vec::new(),
                deltas: Vec::new(),
                tools: Vec::new(),
                unknown_events: Vec::new(),
                terminal: None,
                started: false,
                last_message_id: None,
                cleaned_up: false,
                finished: false,
            }) as Box<dyn AdapterTurn>)
        })
    }

    fn interrupt<'a>(
        &'a self,
        native_session_id: &'a str,
        turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<bool, AdapterError>> {
        Box::pin(async move {
            if self.cleanup.is_retired() {
                return Ok(false);
            }
            if !self.state_lock().sessions.contains_key(native_session_id) {
                return Err(AdapterError::SessionNotOwned(
                    "codex session is not owned by this adapter".into(),
                ));
            }
            match self
                .interrupts
                .gate_interrupt(native_session_id, turn_handle.as_str())
            {
                InterruptGate::NotActive => Ok(false),
                InterruptGate::DuplicateAccepted => Ok(true),
                InterruptGate::AcceptedNew { generation } => {
                    // Winning `Running -> InterruptRequested` immediately drops
                    // this turn's pending approvals, independently of ChatService.
                    self.interactions
                        .clear_turn(native_session_id, turn_handle.as_str());
                    let params = json!({
                        "threadId": native_session_id,
                        "turnId": turn_handle.as_str(),
                    });
                    match self
                        .client
                        .request_result("turn/interrupt", Some(params))
                        .await
                    {
                        Ok(result)
                            if result.as_object().is_some_and(|object| object.is_empty()) =>
                        {
                            self.interrupts.ack_received(
                                generation,
                                native_session_id,
                                turn_handle.as_str(),
                            );
                            Ok(true)
                        }
                        Ok(_) => {
                            self.finish_interrupt_ack_failure(
                                generation,
                                native_session_id,
                                turn_handle.as_str(),
                                InterruptDiagnostic::TransportFailed,
                            )
                            .await
                        }
                        Err(CodexClientError::Timeout) => {
                            self.finish_interrupt_ack_failure(
                                generation,
                                native_session_id,
                                turn_handle.as_str(),
                                InterruptDiagnostic::InterruptTimeout,
                            )
                            .await
                        }
                        Err(_) => {
                            self.finish_interrupt_ack_failure(
                                generation,
                                native_session_id,
                                turn_handle.as_str(),
                                InterruptDiagnostic::TransportFailed,
                            )
                            .await
                        }
                    }
                }
            }
        })
    }

    fn get_permission<'a>(
        &'a self,
        native_session_id: &'a str,
        request_id: &'a str,
    ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
        Box::pin(async move {
            self.interactions
                .get_permission(native_session_id, request_id)
        })
    }

    fn reply_permission<'a>(
        &'a self,
        native_session_id: &'a str,
        request_id: &'a str,
        decision: PermissionDecision,
        message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.interactions
                .reply_permission_async(native_session_id, request_id, decision, message)
                .await
        })
    }

    fn get_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
    ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
        Box::pin(async move { Err(form_unavailable("codex question interaction is blocked")) })
    }

    fn reply_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
        _answer: serde_json::Map<String, Value>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move { Err(form_unavailable("codex question interaction is blocked")) })
    }

    fn cancel_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
        _message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move { Err(form_unavailable("codex question interaction is blocked")) })
    }

    fn recover_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
        Box::pin(async move {
            self.ensure_live()?;
            let Some(binding) = self.state_lock().sessions.get(native_session_id).cloned() else {
                self.invalidate_capabilities();
                return Err(AdapterError::SessionNotOwned(
                    "codex session is not owned by this adapter".into(),
                ));
            };
            let expectation = match self.load_recovery_expectation(native_session_id) {
                Ok(expectation) => expectation,
                Err(_) => {
                    self.invalidate_capabilities();
                    return Err(self
                        .protocol_failure("codex recovery expectation could not be loaded")
                        .await);
                }
            };
            let recovery_request = RecoveryRequest {
                native_session_id: native_session_id.to_owned(),
                binding: RecoveryBinding {
                    canonical_directory: binding.directory.clone(),
                    model: binding.model.clone(),
                    generation: binding.generation,
                },
                current_generation: binding.generation,
                expectation,
                page_size: RECOVERY_DEFAULT_PAGE_SIZE,
            };
            let mut outcome = RecoveryMachine::new(recovery_request)
                .run(&self.client)
                .await;
            if outcome.state != RecoveryState::Verified {
                self.invalidate_capabilities();
                let error = outcome
                    .adapter_error()
                    .unwrap_or_else(|| AdapterError::Protocol("codex turn recovery failed".into()));
                if outcome.state == RecoveryState::Failed {
                    self.cleanup.shutdown_and_cleanup().await;
                }
                return Err(error);
            }
            if let Some(history) = outcome.history.as_deref_mut()
                && let Err(failure) = hydrate_full_turn_items(
                    &self.client,
                    history,
                    native_session_id,
                    turn_handle.as_str(),
                )
                .await
            {
                self.invalidate_capabilities();
                let error = failure.adapter_error().unwrap_or_else(|| {
                    AdapterError::Protocol("codex turn recovery items failed".into())
                });
                if failure.state == RecoveryState::Failed {
                    self.cleanup.shutdown_and_cleanup().await;
                }
                return Err(error);
            }
            let Some(history) = outcome.history.as_ref() else {
                self.invalidate_capabilities();
                return Err(self
                    .protocol_failure("codex turn recovery verified without history")
                    .await);
            };
            let result = match recover_turn_from_history(history, native_session_id, turn_handle) {
                Ok(result) => result,
                Err(failure) => {
                    self.invalidate_capabilities();
                    let error = failure.adapter_error().unwrap_or_else(|| {
                        AdapterError::Protocol("codex turn recovery requires verification".into())
                    });
                    if failure.state == RecoveryState::Failed {
                        self.cleanup.shutdown_and_cleanup().await;
                    }
                    return Err(error);
                }
            };
            let store = match self.recovery_store() {
                Ok(store) => store,
                Err(_) => {
                    self.invalidate_capabilities();
                    return Err(self
                        .protocol_failure("codex recovery expectation store is unavailable")
                        .await);
                }
            };
            if persist_expectation(&store, native_session_id, history).is_err() {
                self.invalidate_capabilities();
                return Err(self
                    .protocol_failure("codex recovery expectation could not be persisted")
                    .await);
            }
            Ok(result)
        })
    }

    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async move {
            self.cleanup.shutdown_and_cleanup().await;
        })
    }
}

struct CodexTurn {
    cleanup: Arc<FailClosedScope>,
    interactions: Arc<InteractionRegistry>,
    interaction_signals: broadcast::Receiver<String>,
    interrupt_coordinator: Arc<InterruptCoordinator>,
    interrupt_generation: u64,
    coordinator_signals: broadcast::Receiver<()>,
    notifications_closed: bool,
    native_session_id: String,
    native_turn_id: String,
    turn_handle: NativeTurnHandle,
    public_session_id: String,
    idle_timeout: Duration,
    last_progress: tokio::time::Instant,
    notifications: broadcast::Receiver<Value>,
    pending_events: VecDeque<AdapterEvent>,
    emitted_permissions: HashSet<String>,
    item_ids: HashMap<String, String>,
    item_seq: u64,
    delta_ordinal: u64,
    text_ordinal: u64,
    final_texts: Vec<TextEnded>,
    deltas: Vec<TextDelta>,
    tools: Vec<ToolCall>,
    unknown_events: Vec<String>,
    terminal: Option<TurnStatus>,
    started: bool,
    last_message_id: Option<String>,
    cleaned_up: bool,
    finished: bool,
}

fn idle_expired_at(
    last_progress: tokio::time::Instant,
    idle_timeout: Duration,
    now: tokio::time::Instant,
) -> bool {
    now.saturating_duration_since(last_progress) >= idle_timeout
}

fn admit_pending_permissions_at(
    pending: Vec<PermissionRequest>,
    last_progress: tokio::time::Instant,
    idle_timeout: Duration,
    now: tokio::time::Instant,
    emitted_permissions: &mut HashSet<String>,
    pending_events: &mut VecDeque<AdapterEvent>,
) -> bool {
    if idle_expired_at(last_progress, idle_timeout, now) {
        return false;
    }
    let mut emitted = false;
    for request in pending {
        if emitted_permissions.insert(request.id.clone()) {
            pending_events.push_back(AdapterEvent::PermissionAsked(request));
            emitted = true;
        }
    }
    emitted
}

fn event_renews_idle(event: &AdapterEvent) -> bool {
    matches!(
        event,
        AdapterEvent::ExecutionStarted { .. }
            | AdapterEvent::TextDelta { .. }
            | AdapterEvent::TextEnded { .. }
            | AdapterEvent::ToolInputStarted { .. }
            | AdapterEvent::ToolCalled { .. }
            | AdapterEvent::ToolSuccess { .. }
            | AdapterEvent::ToolFailed { .. }
            | AdapterEvent::PermissionAsked(_)
            | AdapterEvent::PermissionReplied { .. }
    )
}

fn event_is_terminal(event: &AdapterEvent) -> bool {
    matches!(
        event,
        AdapterEvent::ExecutionSucceeded { .. }
            | AdapterEvent::ExecutionFailed { .. }
            | AdapterEvent::ExecutionInterrupted { .. }
    )
}

fn deliver_queued_event_with_clock(
    pending_events: &mut VecDeque<AdapterEvent>,
    last_progress: &mut tokio::time::Instant,
    idle_timeout: Duration,
    mut sample_now: impl FnMut() -> tokio::time::Instant,
) -> Option<AdapterEvent> {
    let event = pending_events.pop_front()?;
    // Renew once per event actually delivered while the window is still
    // valid. One monotonic sample decides both whether the event is inside the
    // window and the renewal timestamp; sampling again after preemption could
    // fall past the deadline and revive an already expired window. Queued
    // events taken after expiry stay FIFO but do not restart an expired
    // window; terminal events never renew.
    if event_renews_idle(&event) {
        let now = sample_now();
        if !idle_expired_at(*last_progress, idle_timeout, now) {
            *last_progress = now;
        }
    }
    Some(event)
}

impl CodexTurn {
    fn item_public_id(&mut self, native_id: &str, kind: &str) -> String {
        if let Some(existing) = self.item_ids.get(native_id) {
            return existing.clone();
        }
        self.item_seq += 1;
        let public = format!("codex-{kind}-{}", self.item_seq);
        self.item_ids.insert(native_id.to_owned(), public.clone());
        public
    }

    fn binding_matches(&self, method: &str, params: &Value) -> bool {
        if let Some(thread_id) = params.get("threadId").and_then(Value::as_str)
            && thread_id != self.native_session_id
        {
            return false;
        }
        if let Some(turn_id) = params.get("turnId").and_then(Value::as_str)
            && turn_id != self.native_turn_id
        {
            return false;
        }
        if matches!(method, "turn/started" | "turn/completed") {
            let turn = params.get("turn");
            let top_thread_id = params.get("threadId").and_then(Value::as_str);
            let turn_thread_id = turn
                .and_then(|turn| turn.get("threadId"))
                .and_then(Value::as_str);
            // A turn completion/start must carry a thread binding either on
            // params or inside params.turn and it must match this session; a
            // missing threadId may not pass on turn.id alone.
            if top_thread_id.is_none() && turn_thread_id.is_none() {
                return false;
            }
            if top_thread_id.is_some_and(|thread_id| thread_id != self.native_session_id)
                || turn_thread_id.is_some_and(|thread_id| thread_id != self.native_session_id)
            {
                return false;
            }
            let id = turn.and_then(|turn| turn.get("id")).and_then(Value::as_str);
            if id != Some(self.native_turn_id.as_str()) {
                return false;
            }
        }
        true
    }

    fn is_idle_expired(&self) -> bool {
        idle_expired_at(
            self.last_progress,
            self.idle_timeout,
            tokio::time::Instant::now(),
        )
    }

    fn idle_remaining(&self) -> Duration {
        self.idle_timeout
            .saturating_sub(self.last_progress.elapsed())
    }

    fn prune_pending_after_cleanup(&mut self) {
        if self.terminal.is_some() {
            // A confirmed terminal event is still delivered exactly once.
            self.pending_events.retain(event_is_terminal);
        } else {
            self.pending_events.clear();
        }
    }

    fn deliver_pending_event(&mut self) -> Option<AdapterEvent> {
        // Caller holds the shared progress gate; this check is ordered with
        // cleanup start/retirement markers.
        if self.cleaned_up || self.cleanup.shutdown_started() {
            // Once cleanup completed or retired the shared scope no stale
            // progress may be delivered; only a confirmed terminal event stays.
            self.prune_pending_after_cleanup();
        }
        let previous = self.last_progress;
        let event = deliver_queued_event_with_clock(
            &mut self.pending_events,
            &mut self.last_progress,
            self.idle_timeout,
            tokio::time::Instant::now,
        );
        if self.last_progress != previous {
            self.interactions.set_idle_deadline(
                &self.native_session_id,
                &self.native_turn_id,
                self.last_progress.into_std() + self.idle_timeout,
            );
        }
        event
    }

    async fn timeout_idle_turn(&mut self) -> Result<(), AdapterError> {
        let decision = {
            let _gate = self.cleanup.lock_progress_gate();
            self.interrupt_coordinator.begin_turn_timeout_cleanup(
                self.interrupt_generation,
                &self.native_session_id,
                &self.native_turn_id,
            )
        };
        match decision {
            TransportFailureDecision::RunCleanup => {
                let outcome = self
                    .interrupt_coordinator
                    .run_claimed_cleanup(
                        self.interrupt_generation,
                        &self.native_session_id,
                        &self.native_turn_id,
                        self.cleanup.as_ref(),
                    )
                    .await;
                self.apply_interrupt_outcome(outcome);
                Ok(())
            }
            TransportFailureDecision::WaitCleanup => Ok(()),
            TransportFailureDecision::NotInterruptRequested => {
                Err(self.cleanup_fail_closed("codex turn timed out").await)
            }
        }
    }

    fn ensure_tool(&mut self, public_id: &str, assistant_message_id: &str) -> usize {
        if let Some(index) = self.tools.iter().position(|tool| tool.id == public_id) {
            return index;
        }
        self.tools.push(ToolCall {
            id: public_id.to_owned(),
            assistant_message_id: assistant_message_id.to_owned(),
            name: Some("command".to_owned()),
            state: ToolState::Pending,
            input: None,
            input_text: None,
            executed: None,
            content: None,
            error: None,
        });
        self.tools.len() - 1
    }

    fn process_notification(&mut self, frame: Value) {
        let Some(method) = frame
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        let params = frame.get("params").cloned().unwrap_or(Value::Null);
        if method.starts_with("item/")
            && params.get("threadId").and_then(Value::as_str).is_none()
            && params.get("turnId").and_then(Value::as_str).is_none()
        {
            return;
        }
        if !self.binding_matches(&method, &params) {
            return;
        }
        match method.as_str() {
            "turn/started" => {
                if !self.started {
                    self.started = true;
                    self.pending_events
                        .push_back(AdapterEvent::ExecutionStarted {
                            session_id: self.public_session_id.clone(),
                        });
                }
            }
            "item/agentMessage/delta" => {
                let Some(item_id) = params.get("itemId").and_then(Value::as_str) else {
                    return;
                };
                let Some(delta) = params.get("delta").and_then(Value::as_str) else {
                    return;
                };
                let message_id = self.item_public_id(item_id, "msg");
                let ordinal = self.delta_ordinal;
                self.delta_ordinal += 1;
                self.last_message_id = Some(message_id.clone());
                let recorded = TextDelta {
                    session_id: self.public_session_id.clone(),
                    assistant_message_id: message_id.clone(),
                    ordinal,
                    delta: delta.to_owned(),
                };
                self.deltas.push(recorded);
                self.pending_events.push_back(AdapterEvent::TextDelta {
                    session_id: self.public_session_id.clone(),
                    assistant_message_id: message_id,
                    ordinal,
                    delta: delta.to_owned(),
                });
            }
            "item/started" => {
                let Some(item) = params.get("item") else {
                    return;
                };
                let Some(item_type) = item.get("type").and_then(Value::as_str) else {
                    return;
                };
                let Some(item_id) = item.get("id").and_then(Value::as_str) else {
                    return;
                };
                if item_type == "commandExecution" {
                    let tool_id = self.item_public_id(item_id, "tool");
                    let assistant_id = self
                        .last_message_id
                        .clone()
                        .unwrap_or_else(|| "codex-assistant".to_owned());
                    self.ensure_tool(&tool_id, &assistant_id);
                    self.pending_events
                        .push_back(AdapterEvent::ToolInputStarted {
                            session_id: self.public_session_id.clone(),
                            assistant_message_id: assistant_id.clone(),
                            tool_call_id: tool_id.clone(),
                            name: "command".to_owned(),
                        });
                    self.pending_events.push_back(AdapterEvent::ToolCalled {
                        session_id: self.public_session_id.clone(),
                        assistant_message_id: assistant_id,
                        tool_call_id: tool_id,
                        input: json!({"kind": "command"}),
                        executed: Some(true),
                    });
                } else {
                    let _ = self.item_public_id(item_id, "msg");
                }
            }
            "item/completed" => {
                let Some(item) = params.get("item") else {
                    return;
                };
                let Some(item_type) = item.get("type").and_then(Value::as_str) else {
                    return;
                };
                if item_type == "commandExecution"
                    && let Some(item_id) = item.get("id").and_then(Value::as_str)
                {
                    for public_id in self.interactions.resolve_item(
                        &self.native_session_id,
                        &self.native_turn_id,
                        item_id,
                    ) {
                        self.pending_events
                            .push_back(AdapterEvent::PermissionReplied {
                                session_id: self.public_session_id.clone(),
                                request_id: public_id,
                                reply: "resolved".to_owned(),
                            });
                    }
                }
                match item_type {
                    "agentMessage" => {
                        let Some(item_id) = item.get("id").and_then(Value::as_str) else {
                            return;
                        };
                        let text = item.get("text").and_then(Value::as_str);
                        let message_id = self.item_public_id(item_id, "msg");
                        self.last_message_id = Some(message_id.clone());
                        if let Some(text) = text {
                            let ordinal = self.text_ordinal;
                            self.text_ordinal += 1;
                            let ended = TextEnded {
                                session_id: self.public_session_id.clone(),
                                assistant_message_id: message_id.clone(),
                                ordinal,
                                text: text.to_owned(),
                            };
                            self.final_texts.push(ended);
                            self.pending_events.push_back(AdapterEvent::TextEnded {
                                session_id: self.public_session_id.clone(),
                                assistant_message_id: message_id,
                                ordinal,
                                text: text.to_owned(),
                            });
                        }
                    }
                    "commandExecution" => {
                        let Some(item_id) = item.get("id").and_then(Value::as_str) else {
                            return;
                        };
                        let tool_id = self.item_public_id(item_id, "tool");
                        let assistant_id = self
                            .last_message_id
                            .clone()
                            .unwrap_or_else(|| "codex-assistant".to_owned());
                        let index = self.ensure_tool(&tool_id, &assistant_id);
                        let status = item
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        if status == "completed" {
                            let content = json!({"status": "completed"});
                            self.tools[index].state = ToolState::Succeeded;
                            self.tools[index].content = Some(content.clone());
                            self.tools[index].error = None;
                            self.pending_events.push_back(AdapterEvent::ToolSuccess {
                                session_id: self.public_session_id.clone(),
                                assistant_message_id: self.tools[index]
                                    .assistant_message_id
                                    .clone(),
                                tool_call_id: tool_id,
                                content,
                            });
                        } else {
                            let category = if status == "declined" {
                                SafeErrorCategory::PermissionRejected
                            } else {
                                SafeErrorCategory::Tool
                            };
                            let error = SafeError::new(category, None);
                            self.tools[index].state = ToolState::Failed;
                            self.tools[index].error = Some(error.clone());
                            self.pending_events.push_back(AdapterEvent::ToolFailed {
                                session_id: self.public_session_id.clone(),
                                assistant_message_id: self.tools[index]
                                    .assistant_message_id
                                    .clone(),
                                tool_call_id: tool_id,
                                error,
                            });
                        }
                    }
                    other => {
                        if let Some(item_id) = item.get("id").and_then(Value::as_str) {
                            let _ = self.item_public_id(item_id, other);
                        }
                    }
                }
            }
            "turn/completed" => {
                if self.terminal.is_some() {
                    return;
                }
                let status = params
                    .get("turn")
                    .and_then(|turn| turn.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if status == "interrupted" {
                    // Matching interrupted completion only starts the private
                    // asynchronous InterruptedObserved -> Cleaning path. It
                    // never pushes a public terminal event directly.
                    if self.interrupt_coordinator.note_interrupted_observed(
                        self.interrupt_generation,
                        &self.native_session_id,
                        &self.native_turn_id,
                    ) {
                        self.interactions
                            .clear_turn(&self.native_session_id, &self.native_turn_id);
                    }
                    return;
                }
                // Natural completed/failed wins monotonically while Running
                // or InterruptRequested; late notifications are ignored.
                if !self.interrupt_coordinator.note_natural_terminal(
                    self.interrupt_generation,
                    &self.native_session_id,
                    &self.native_turn_id,
                ) {
                    return;
                }
                let (turn_status, event) = match status {
                    "completed" => (
                        TurnStatus::Succeeded,
                        AdapterEvent::ExecutionSucceeded {
                            session_id: self.public_session_id.clone(),
                        },
                    ),
                    "failed" => {
                        let error = SafeError::new(SafeErrorCategory::Unknown, None);
                        (
                            TurnStatus::Failed {
                                error: error.clone(),
                            },
                            AdapterEvent::ExecutionFailed {
                                session_id: self.public_session_id.clone(),
                                error,
                            },
                        )
                    }
                    _ => {
                        let error = SafeError::new(SafeErrorCategory::Unknown, None);
                        (
                            TurnStatus::Failed {
                                error: error.clone(),
                            },
                            AdapterEvent::ExecutionFailed {
                                session_id: self.public_session_id.clone(),
                                error,
                            },
                        )
                    }
                };
                self.terminal = Some(turn_status);
                self.cleanup.clear_active_turn(&self.native_turn_id);
                self.interactions
                    .clear_turn(&self.native_session_id, &self.native_turn_id);
                self.pending_events.push_back(event);
            }
            "serverRequest/resolved" => {
                if params.get("threadId").and_then(Value::as_str)
                    != Some(self.native_session_id.as_str())
                {
                    return;
                }
                let Some(request_id) = params.get("requestId") else {
                    return;
                };
                if let Some(public_id) = self
                    .interactions
                    .resolve_request(&self.native_session_id, request_id)
                {
                    self.pending_events
                        .push_back(AdapterEvent::PermissionReplied {
                            session_id: self.public_session_id.clone(),
                            request_id: public_id,
                            reply: "resolved".to_owned(),
                        });
                }
            }
            other => {
                // Routine or unknown notifications never count as success.
                if self.unknown_events.len() < 64 {
                    self.unknown_events
                        .push(other.chars().take(64).collect::<String>());
                }
            }
        }
    }

    async fn emit_pending_permissions(&mut self) -> bool {
        let pending = self
            .interactions
            .pending_for_turn(&self.native_session_id, &self.native_turn_id);
        if pending.is_empty() {
            return false;
        }
        // Finish every potentially blocking shared-state check before sampling
        // the monotonic clock at the enqueue decision point. One clock sample
        // decides expiry and admission together; waiting for a shared lock that
        // crosses the deadline may not admit a late approval with an older
        // pre-lock timestamp.
        if self.cleaned_up || self.cleanup.is_retired() {
            return false;
        }
        self.cleanup.await_approval_test_barrier().await;
        let _gate = self.cleanup.lock_progress_gate();
        if self.cleanup.shutdown_started() {
            return false;
        }
        let now = tokio::time::Instant::now();
        admit_pending_permissions_at(
            pending,
            self.last_progress,
            self.idle_timeout,
            now,
            &mut self.emitted_permissions,
            &mut self.pending_events,
        )
    }

    async fn process_turn_directive(
        &mut self,
        directive: TurnDirective,
    ) -> Result<DirectiveStep, AdapterError> {
        match directive {
            TurnDirective::RunCleanup => {
                let outcome = self
                    .interrupt_coordinator
                    .run_claimed_cleanup(
                        self.interrupt_generation,
                        &self.native_session_id,
                        &self.native_turn_id,
                        self.cleanup.as_ref(),
                    )
                    .await;
                self.apply_interrupt_outcome(outcome);
                Ok(DirectiveStep::Restarted)
            }
            TurnDirective::Settled(outcome) => {
                self.apply_interrupt_outcome(outcome);
                Ok(DirectiveStep::Restarted)
            }
            TurnDirective::WaitCleanup => {
                match self
                    .interrupt_coordinator
                    .wait_for_cleanup_outcome(
                        self.interrupt_generation,
                        &self.native_session_id,
                        &self.native_turn_id,
                    )
                    .await
                {
                    Some(outcome) => {
                        self.apply_interrupt_outcome(outcome);
                        Ok(DirectiveStep::Restarted)
                    }
                    None => Err(self.cleanup_fail_closed("codex turn timed out").await),
                }
            }
            TurnDirective::Wait(deadline) => Ok(DirectiveStep::Proceed(deadline)),
            TurnDirective::Continue => Ok(DirectiveStep::Proceed(None)),
        }
    }

    fn apply_interrupt_outcome(&mut self, outcome: InterruptOutcome) {
        if self.terminal.is_some() {
            return;
        }
        match outcome {
            InterruptOutcome::TerminalInterrupted => {
                // Only authoritative interrupted completion plus a verified
                // clean descendant tree may emit this event, exactly once.
                self.terminal = Some(TurnStatus::Interrupted {
                    reason: "user".to_owned(),
                });
                self.interactions
                    .clear_turn(&self.native_session_id, &self.native_turn_id);
                self.cleanup.clear_active_turn(&self.native_turn_id);
                self.pending_events
                    .push_back(AdapterEvent::ExecutionInterrupted {
                        session_id: self.public_session_id.clone(),
                        reason: "user".to_owned(),
                    });
            }
            InterruptOutcome::NeedsVerification(diagnostic) => {
                // Residual/timeout/transport/malformed/snapshot-unavailable
                // never emits ExecutionInterrupted. Frozen ChatService sees
                // TurnStatus::Incomplete and projects Terminal(incomplete).
                let reason = outcome
                    .public_verification_reason()
                    .unwrap_or("snapshot_unavailable")
                    .to_owned();
                let _ = diagnostic;
                self.terminal = Some(TurnStatus::Incomplete { reason });
                self.interactions
                    .clear_turn(&self.native_session_id, &self.native_turn_id);
                self.cleanup.clear_active_turn(&self.native_turn_id);
                if self.cleanup.is_retired() {
                    self.cleaned_up = true;
                }
            }
        }
    }

    async fn cleanup_fail_closed(&mut self, detail: &'static str) -> AdapterError {
        self.interactions
            .clear_turn(&self.native_session_id, &self.native_turn_id);
        if !self.cleaned_up {
            self.cleanup.shutdown_and_cleanup().await;
            self.cleaned_up = true;
        }
        AdapterError::Protocol(detail.to_owned())
    }

    fn finish_inner(mut self: Box<Self>, incomplete_reason: Option<String>) -> TurnResult {
        self.interactions
            .clear_turn(&self.native_session_id, &self.native_turn_id);
        self.interrupt_coordinator.release_turn(
            self.interrupt_generation,
            &self.native_session_id,
            &self.native_turn_id,
        );
        let missing_terminal = self.terminal.is_none() || incomplete_reason.is_some();
        if missing_terminal {
            if !self.cleaned_up {
                // finish() runs on the daemon runtime. The registered owner
                // retains the process and session until shutdown converges.
                self.cleanup.start_background_shutdown();
                self.cleaned_up = true;
            }
        } else {
            self.cleanup.clear_active_turn(&self.native_turn_id);
        }
        let status = match self.terminal.take() {
            Some(status) if incomplete_reason.is_none() => status,
            Some(_) => TurnStatus::Incomplete {
                reason: incomplete_reason.unwrap_or_else(|| "stream_closed".to_owned()),
            },
            None => TurnStatus::Incomplete {
                reason: incomplete_reason.unwrap_or_else(|| "stream_closed".to_owned()),
            },
        };
        self.finished = true;
        TurnResult {
            session_id: self.native_session_id.clone(),
            inbox_id: self.turn_handle.as_str().to_owned(),
            status,
            final_texts: std::mem::take(&mut self.final_texts),
            deltas: std::mem::take(&mut self.deltas),
            tools: std::mem::take(&mut self.tools),
            permissions: Vec::new(),
            forms: Vec::new(),
            unknown_events: std::mem::take(&mut self.unknown_events),
        }
    }
}

impl Drop for CodexTurn {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.interrupt_coordinator.release_turn(
            self.interrupt_generation,
            &self.native_session_id,
            &self.native_turn_id,
        );
        self.interactions
            .clear_turn(&self.native_session_id, &self.native_turn_id);
        if self.terminal.is_none() && !self.cleaned_up {
            self.cleaned_up = true;
            self.cleanup.start_background_shutdown();
        } else if self.terminal.is_some() {
            self.cleanup.clear_active_turn(&self.native_turn_id);
        }
    }
}

enum DirectiveStep {
    Restarted,
    Proceed(Option<Instant>),
}

impl AdapterTurn for CodexTurn {
    fn native_session_id(&self) -> &str {
        &self.native_session_id
    }

    fn turn_handle(&self) -> &NativeTurnHandle {
        &self.turn_handle
    }

    fn next_event(&mut self) -> AdapterFuture<'_, Result<Option<AdapterEvent>, AdapterError>> {
        Box::pin(async move {
            loop {
                // Shared cleanup state has priority over queued progress:
                // another task may have started or settled cleanup without
                // updating this turn's local cleanup flag yet. Confirmed
                // terminal or cleanup states still win before progress.
                let initial_directive = {
                    let cleanup = Arc::clone(&self.cleanup);
                    let _gate = cleanup.lock_progress_gate();
                    self.interrupt_coordinator.turn_directive(
                        self.interrupt_generation,
                        &self.native_session_id,
                        &self.native_turn_id,
                    )
                };
                if matches!(
                    self.process_turn_directive(initial_directive).await?,
                    DirectiveStep::Restarted
                ) {
                    continue;
                }
                // Test-only seam: allow another route to start shared cleanup
                // after this poll observed a healthy/wait directive but before
                // its queued-progress commit. Production returns immediately.
                if !self.pending_events.is_empty() {
                    let cleanup = Arc::clone(&self.cleanup);
                    cleanup.await_progress_test_barrier().await;
                }
                // Re-read the coordinator directive and commit any queued event
                // under the same shared gate that cleanup-start/retirement
                // markers take. Progress is therefore either committed before
                // cleanup starts or suppressed so the coordinator result wins.
                // Already queued events keep FIFO for a healthy turn even if
                // the caller polls after expiry; delivering them does not
                // restart the window. After cleanup only a confirmed terminal
                // event is still delivered exactly once; stale progress is
                // pruned inside delivery using the shared retired state.
                let mut gated_event = None;
                let mut gated_directive = None;
                let mut wait_at = None;
                {
                    let cleanup = Arc::clone(&self.cleanup);
                    let _gate = cleanup.lock_progress_gate();
                    let directive = self.interrupt_coordinator.turn_directive(
                        self.interrupt_generation,
                        &self.native_session_id,
                        &self.native_turn_id,
                    );
                    match directive {
                        TurnDirective::Wait(deadline) => {
                            gated_event = self.deliver_pending_event();
                            wait_at = deadline;
                        }
                        TurnDirective::Continue => {
                            gated_event = self.deliver_pending_event();
                        }
                        other => gated_directive = Some(other),
                    }
                }
                if let Some(event) = gated_event {
                    return Ok(Some(event));
                }
                let wait_at = if let Some(directive) = gated_directive {
                    match self.process_turn_directive(directive).await? {
                        DirectiveStep::Restarted => continue,
                        DirectiveStep::Proceed(deadline) => deadline,
                    }
                } else {
                    wait_at
                };
                if self.terminal.is_some() || self.cleaned_up {
                    return Ok(None);
                }
                // Expiry is checked before accepting new progress such as
                // frames or approvals, and before renewing the idle window.
                if self.is_idle_expired() {
                    self.timeout_idle_turn().await?;
                    continue;
                }
                if self.emit_pending_permissions().await {
                    // Newly admitted approvals go through the same gated
                    // progress commit on the next loop iteration.
                    continue;
                }
                let remaining_idle = self.idle_remaining();
                if remaining_idle.is_zero() {
                    self.timeout_idle_turn().await?;
                    continue;
                }
                let remaining = match wait_at {
                    Some(deadline) => {
                        let until = deadline.saturating_duration_since(Instant::now());
                        if until.is_zero() {
                            // Post-ACK deadline reached; let the directive run cleaning.
                            continue;
                        }
                        remaining_idle.min(until)
                    }
                    None => remaining_idle,
                };
                let notifications_open = !self.notifications_closed;
                tokio::select! {
                    biased;
                    // Ready frames win over an equally ready timer so a frame
                    // arriving at the exact deadline deterministically runs
                    // the post-receive expiry check instead of the timeout
                    // branch masking a missing check.
                    frame = self.notifications.recv(), if notifications_open => match frame {
                        Ok(frame) => {
                            // A late ready frame must not revive an expired
                            // window or be parsed after expiry.
                            if self.is_idle_expired() {
                                continue;
                            }
                            self.process_notification(frame);
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            let decision = {
                                let _gate = self.cleanup.lock_progress_gate();
                                self.interrupt_coordinator.begin_transport_failure_cleanup(
                                    self.interrupt_generation,
                                    &self.native_session_id,
                                    &self.native_turn_id,
                                )
                            };
                            match decision {
                                TransportFailureDecision::RunCleanup => {
                                    self.notifications_closed = true;
                                    let outcome = self
                                        .interrupt_coordinator
                                        .run_claimed_cleanup(
                                            self.interrupt_generation,
                                            &self.native_session_id,
                                            &self.native_turn_id,
                                            self.cleanup.as_ref(),
                                        )
                                        .await;
                                    self.apply_interrupt_outcome(outcome);
                                    continue;
                                }
                                TransportFailureDecision::WaitCleanup => {
                                    self.notifications_closed = true;
                                    continue;
                                }
                                TransportFailureDecision::NotInterruptRequested => {
                                    if self.interrupt_coordinator.is_cleaning_or_settled(
                                        self.interrupt_generation,
                                        &self.native_session_id,
                                        &self.native_turn_id,
                                    ) {
                                        self.notifications_closed = true;
                                    } else {
                                        return Err(self
                                            .cleanup_fail_closed(
                                                "codex notification stream closed",
                                            )
                                            .await);
                                    }
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let decision = {
                                let _gate = self.cleanup.lock_progress_gate();
                                self.interrupt_coordinator.begin_transport_failure_cleanup(
                                    self.interrupt_generation,
                                    &self.native_session_id,
                                    &self.native_turn_id,
                                )
                            };
                            match decision {
                                TransportFailureDecision::RunCleanup => {
                                    self.notifications_closed = true;
                                    let outcome = self
                                        .interrupt_coordinator
                                        .run_claimed_cleanup(
                                            self.interrupt_generation,
                                            &self.native_session_id,
                                            &self.native_turn_id,
                                            self.cleanup.as_ref(),
                                        )
                                        .await;
                                    self.apply_interrupt_outcome(outcome);
                                    continue;
                                }
                                TransportFailureDecision::WaitCleanup => {
                                    self.notifications_closed = true;
                                    continue;
                                }
                                TransportFailureDecision::NotInterruptRequested => {
                                    if self.interrupt_coordinator.is_cleaning_or_settled(
                                        self.interrupt_generation,
                                        &self.native_session_id,
                                        &self.native_turn_id,
                                    ) {
                                        self.notifications_closed = true;
                                    } else {
                                        return Err(self
                                            .cleanup_fail_closed(
                                                "codex notification stream lagged",
                                            )
                                            .await);
                                    }
                                }
                            }
                        }
                    },
                    _ = tokio::time::sleep(remaining) => {
                        // Re-evaluate idle/post-ACK deadlines on the next loop.
                    },
                    signal = self.coordinator_signals.recv() => {
                        let _ = signal;
                    },
                    signal = self.interaction_signals.recv() => match signal {
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            if self.interrupt_coordinator.is_cleaning_or_settled(
                                self.interrupt_generation,
                                &self.native_session_id,
                                &self.native_turn_id,
                            ) {
                                // Cleaning already retired the adapter; wait for outcome.
                            } else {
                                return Err(self
                                    .cleanup_fail_closed("codex interaction stream closed")
                                    .await);
                            }
                        }
                    },
                }
            }
        })
    }

    fn terminal(&self) -> Option<&TurnStatus> {
        self.terminal.as_ref()
    }

    fn finish(self: Box<Self>, incomplete_reason: Option<String>) -> TurnResult {
        self.finish_inner(incomplete_reason)
    }
}

#[cfg(test)]
mod launch_arg_tests {
    use super::*;

    #[test]
    fn codex_launch_args_reject_transport_and_sandbox_overrides() {
        for arg in [
            "--listen",
            "--listen=127.0.0.1:8080",
            "--config",
            "--config=/tmp/evil.toml",
            "-c",
            "-cevil",
            "--dangerously-bypass-approvals-and-sandbox",
            "--yolo",
            "--sandbox",
            "--sandbox=read-only",
            "--ask-for-approval",
            "--ask-for-approval=never",
        ] {
            assert!(rejected_codex_launch_arg(arg), "arg {arg} must be rejected");
        }
        for arg in [
            "--stdio",
            "app-server",
            "--tag=a b",
            "/etc/opencode/extra.json",
        ] {
            assert!(
                !rejected_codex_launch_arg(arg),
                "arg {arg} must stay allowed"
            );
        }
    }
}

#[cfg(test)]
mod idle_delivery_tests {
    use super::*;

    fn renewing_event() -> AdapterEvent {
        AdapterEvent::ExecutionStarted {
            session_id: "codex-session-test".into(),
        }
    }

    #[test]
    fn delivery_uses_one_clock_sample_at_expiry_boundary() {
        let timeout = Duration::from_secs(180);
        let zero = tokio::time::Instant::now();

        // Just before expiry, a second clock read would already be past the
        // deadline. The delivery decision and renewal timestamp must both use
        // the first sample.
        let mut last_progress = zero;
        let mut pending = VecDeque::from([renewing_event()]);
        let first_sample = zero + timeout - Duration::from_nanos(1);
        let second_sample = zero + timeout;
        let mut calls = 0;
        let delivered =
            deliver_queued_event_with_clock(&mut pending, &mut last_progress, timeout, || {
                calls += 1;
                if calls == 1 {
                    first_sample
                } else {
                    second_sample
                }
            })
            .expect("queued event");
        assert!(event_renews_idle(&delivered));
        assert_eq!(calls, 1, "delivery must sample the monotonic clock once");
        assert_eq!(
            last_progress, first_sample,
            "renewal must use the same sample as the delivery decision"
        );

        // Exactly at expiry the same sample rejects renewal while preserving
        // FIFO delivery of an already admitted event.
        let mut last_progress = zero;
        let mut pending = VecDeque::from([renewing_event()]);
        let mut calls = 0;
        let delivered =
            deliver_queued_event_with_clock(&mut pending, &mut last_progress, timeout, || {
                calls += 1;
                zero + timeout
            })
            .expect("expired backlog stays FIFO");
        assert!(event_renews_idle(&delivered));
        assert!(pending.is_empty());
        assert_eq!(calls, 1);
        assert_eq!(
            last_progress, zero,
            "an expired window must not be restarted"
        );

        // Terminal events never renew and never sample the clock.
        let mut last_progress = zero;
        let mut pending = VecDeque::from([AdapterEvent::ExecutionSucceeded {
            session_id: "codex-session-test".into(),
        }]);
        let delivered =
            deliver_queued_event_with_clock(&mut pending, &mut last_progress, timeout, || {
                panic!("terminal events must not sample the idle clock")
            })
            .expect("terminal event");
        assert!(event_is_terminal(&delivered));
        assert_eq!(last_progress, zero);
    }

    #[test]
    fn approval_admission_rejects_exact_expiry_without_registering() {
        let timeout = Duration::from_secs(180);
        let zero = tokio::time::Instant::now();
        let request = PermissionRequest {
            id: "approval-1".into(),
            session_id: "codex-session-test".into(),
            action: "commandExecution".into(),
            resources: Vec::new(),
            save: Vec::new(),
            metadata: None,
            source: None,
            message: None,
        };

        let mut emitted = HashSet::new();
        let mut pending = VecDeque::new();
        assert!(admit_pending_permissions_at(
            vec![request.clone()],
            zero,
            timeout,
            zero + timeout - Duration::from_nanos(1),
            &mut emitted,
            &mut pending,
        ));
        assert!(emitted.contains("approval-1"));
        assert_eq!(pending.len(), 1);

        let mut emitted = HashSet::new();
        let mut pending = VecDeque::new();
        assert!(!admit_pending_permissions_at(
            vec![request],
            zero,
            timeout,
            zero + timeout,
            &mut emitted,
            &mut pending,
        ));
        assert!(
            emitted.is_empty(),
            "expired approval must not be registered"
        );
        assert!(pending.is_empty(), "expired approval must not be queued");
    }
}
