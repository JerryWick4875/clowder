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
#[cfg(target_os = "linux")]
pub mod patch;
pub mod recovery;
pub mod types;

pub use client::{CodexClient, StdioTransport, configure_controlled_env};
pub use types::*;

use self::interaction::{InteractionRegistry, InteractionTransport, form_unavailable};
use self::interrupt::{
    AckFailureDecision, CleanupTrigger, InterruptCoordinator, InterruptDiagnostic, InterruptGate,
    InterruptOutcome, TransportFailureDecision, TurnDirective,
};

use self::client::new_send_gate;
use std::collections::{HashMap, HashSet, VecDeque};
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
    AdapterLaunchRequest, AdapterPurpose, AdapterTurn, AgentAdapter, BoundedStdioProcess,
    CleanupContext, CleanupHandle, CleanupOutcome, NativeTurnHandle, ProcessLifecyclePolicy,
    ReclaimStatus, SessionAdoptRequest, SessionCreateOutcome, SessionCreateRequest,
    StdioShutdownPolicy, TurnRequest, current_cleanup_context, executable_present,
    register_cleanup, validate_allowed_directory,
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
    fn supports_bot_prompt(&self, def: &InstanceDef) -> bool {
        def.tool == self.tool_id()
    }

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

/// Upper bound on concurrent `clw-prepare` OS threads so repeated launch +
/// abort cycles while another session holds the directory ownership lock
/// cannot accumulate unbounded prepare threads. Excess launches await the
/// async semaphore and cancel cleanly without spawning an OS thread.
const MAX_CONCURRENT_PREPARE_THREADS: usize = 4;

fn prepare_concurrency_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEMAPHORE: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SEMAPHORE.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_PREPARE_THREADS)))
}

struct PreparedEnvironmentWait {
    slot: Arc<Mutex<Option<CodexSessionEnvironment>>>,
    cancelled: Arc<AtomicBool>,
    rx: Option<tokio::sync::oneshot::Receiver<Result<(), AdapterError>>>,
    armed: bool,
}

impl PreparedEnvironmentWait {
    async fn finish(mut self) -> Result<CodexSessionEnvironment, AdapterError> {
        let rx = self.rx.take().ok_or_else(|| {
            AdapterError::StartFailed("codex environment preparation is unavailable".into())
        })?;
        match rx.await {
            Ok(Ok(())) => {
                let env = self
                    .slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                match env {
                    Some(env) => {
                        self.armed = false;
                        Ok(env)
                    }
                    None => Err(AdapterError::StartFailed(
                        "codex environment preparation produced no environment".into(),
                    )),
                }
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(AdapterError::StartFailed(
                "codex environment preparation task failed".into(),
            )),
        }
    }
}

impl Drop for PreparedEnvironmentWait {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let env = {
            let mut guard = self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Mark cancelled under the slot lock so the prepare thread either
            // observes `cancelled == true` before claiming ownership / placing
            // the environment in the slot, or we take the already-produced
            // environment here and hand it to rollback.
            self.cancelled.store(true, Ordering::SeqCst);
            self.rx.take();
            guard.take()
        };
        if let Some(env) = env {
            // Cancellation after the prepare thread produced a directory owns
            // rollback responsibility; hand it to the independent executor
            // instead of doing filesystem work on the cancellation caller.
            submit_launch_rollback(env, None);
        }
    }
}

/// Establish the independent recovery executor and prepare the controlled
/// session directory on a bounded pool of dedicated prepare threads so the
/// global ownership lock and filesystem work can never block a Tokio worker or
/// accumulate unbounded threads under repeated launch/cancel cycles.
/// Cancellation before ownership claim aborts preparation without mutating or
/// claiming a newer launch's directory; cancellation after ownership claim
/// hands rollback responsibility to the independent executor.
async fn prepare_environment(
    config: &CodexInstanceConfig,
) -> Result<CodexSessionEnvironment, AdapterError> {
    let permit = Arc::clone(prepare_concurrency_semaphore())
        .acquire_owned()
        .await
        .map_err(|_| {
            AdapterError::StartFailed("codex environment preparation is unavailable".into())
        })?;
    let config = config.clone();
    let slot = Arc::new(Mutex::new(None::<CodexSessionEnvironment>));
    let thread_slot = Arc::clone(&slot);
    let cancelled = Arc::new(AtomicBool::new(false));
    let thread_cancelled = Arc::clone(&cancelled);
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), AdapterError>>();
    let spawned = std::thread::Builder::new()
        .name("clw-prepare".to_owned())
        .spawn(move || {
            let _permit = permit;
            let cancel_check = Arc::clone(&thread_cancelled);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if config.persistent_session {
                    CodexSessionEnvironment::prepare_or_reopen_cancellable(&config, || {
                        cancel_check.load(Ordering::SeqCst)
                    })
                } else {
                    CodexSessionEnvironment::prepare_cancellable(&config, || {
                        cancel_check.load(Ordering::SeqCst)
                    })
                }
            }));
            match result {
                Ok(Ok(env)) => {
                    let rollback_env = {
                        let mut guard = thread_slot
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if thread_cancelled.load(Ordering::SeqCst) {
                            Some(env)
                        } else {
                            *guard = Some(env);
                            None
                        }
                    };
                    if let Some(env) = rollback_env {
                        submit_launch_rollback(env, None);
                    } else if tx.send(Ok(())).is_err() {
                        let env = thread_slot
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .take();
                        if let Some(env) = env {
                            submit_launch_rollback(env, None);
                        }
                    }
                }
                Ok(Err(error)) => {
                    let _ = tx.send(Err(error));
                }
                Err(_) => {
                    let _ = tx.send(Err(AdapterError::StartFailed(
                        "codex environment preparation task failed".into(),
                    )));
                }
            }
        });
    if spawned.is_err() {
        return Err(AdapterError::StartFailed(
            "codex environment preparation could not start".into(),
        ));
    }
    PreparedEnvironmentWait {
        slot,
        cancelled,
        rx: Some(rx),
        armed: true,
    }
    .finish()
    .await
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
// Hold the slot inside the submitted closure, even when its waiter is
// cancelled. Saturation cannot accumulate more jobs in Tokio's blocking pool.
static VERSION_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);

fn kill_version_group(pid: i32) {
    #[cfg(unix)]
    {
        if pid > 0 {
            crate::adapter::audit_managed_signal(-pid);
            unsafe {
                let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

enum VersionPhase {
    Pending,
    Running(std::process::Child, Option<u64>),
    IdentityLost,
    /// The group was swept and the leader reaped after EOF. The reader
    /// still needs to be joined before cleanup can complete.
    Output,
    Draining,
    Reclaiming,
    Reaped,
}

struct VersionCheckShared {
    phase: AtomicU8,
    fail_cleanup_thread: bool,
    state: Mutex<VersionPhase>,
    ready: Condvar,
    cancelled: AtomicBool,
    task_done: AtomicBool,
    reader_drained: AtomicBool,
}

struct VersionStopLease<'a> {
    shared: &'a VersionCheckShared,
    start_time: Option<u64>,
    child: Option<std::process::Child>,
}

impl<'a> VersionStopLease<'a> {
    fn finish(mut self, lost: bool) {
        self.child.take();
        let mut guard = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = if lost {
            VersionPhase::IdentityLost
        } else if self.shared.reader_drained.load(Ordering::SeqCst) {
            VersionPhase::Reaped
        } else {
            VersionPhase::Draining
        };
        self.shared.ready.notify_all();
    }
}

impl Drop for VersionStopLease<'_> {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            let mut guard = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = VersionPhase::Running(child, self.start_time);
            self.shared.ready.notify_all();
        }
    }
}

impl VersionCheckShared {
    fn new(fail_cleanup_thread: bool) -> Self {
        Self {
            phase: AtomicU8::new(VERSION_PHASE_QUEUED),
            fail_cleanup_thread,
            state: Mutex::new(VersionPhase::Pending),
            ready: Condvar::new(),
            cancelled: AtomicBool::new(false),
            task_done: AtomicBool::new(false),
            reader_drained: AtomicBool::new(false),
        }
    }

    /// Mark the whole version-check resource safe only after the direct child
    /// is reaped, the process group has been killed, and the stdout reader has
    /// finished/drained. Never overwrite an in-progress reclamation owned by
    /// another path.
    fn mark_drained_reaped(&self) {
        {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if matches!(*guard, VersionPhase::Output | VersionPhase::Draining) {
                *guard = VersionPhase::Reaped;
            }
        }
        self.ready.notify_all();
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if self
            .phase
            .compare_exchange(
                VERSION_PHASE_QUEUED,
                VERSION_PHASE_CANCELLED_QUEUED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
        {
            self.task_done.store(true, Ordering::SeqCst);
        }
        self.ready.notify_all();
    }
    fn cancel_and_stop(&self) -> ReclaimStatus {
        self.cancel();
        let confirmed = self.stop_confirmed();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !confirmed && !matches!(*guard, VersionPhase::IdentityLost) {
            return ReclaimStatus::Failed;
        }
        while !self.task_done.load(Ordering::SeqCst) {
            guard = self.ready.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        match *guard {
            VersionPhase::IdentityLost => ReclaimStatus::IdentityLost,
            VersionPhase::Reaped => ReclaimStatus::Reclaimed,
            _ => ReclaimStatus::Incomplete,
        }
    }

    fn stop_confirmed(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while matches!(*guard, VersionPhase::Reclaiming) {
            guard = self.ready.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        match *guard {
            VersionPhase::Pending => {
                *guard = VersionPhase::Reaped;
                return true;
            }
            VersionPhase::IdentityLost => return false,
            // The resource guard owns descendant cleanup after a normal exit.
            VersionPhase::Reaped | VersionPhase::Output | VersionPhase::Draining => return true,
            VersionPhase::Running(..) | VersionPhase::Reclaiming => {}
        }
        let VersionPhase::Running(child, start_time) =
            std::mem::replace(&mut *guard, VersionPhase::Reclaiming)
        else {
            unreachable!()
        };
        drop(guard);
        let pid = child.id();
        let mut lease = VersionStopLease {
            shared: self,
            start_time,
            child: Some(child),
        };
        let child = lease.child.as_mut().expect("version lease owns child");
        let result = match crate::adapter::try_reap_group(child, true) {
            Ok(Some(status)) => Ok(status),
            Ok(None) => {
                kill_version_group(pid as i32);
                let _ = child.kill();
                child.wait()
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(_) => {
                lease.finish(false);
                true
            }
            Err(error) => {
                if crate::adapter::is_identity_lost_after_wait_error(&error, pid, start_time) {
                    lease.finish(true);
                }
                false
            }
        }
    }
}

struct VersionTaskGuard {
    version: Arc<VersionCheckShared>,
}

impl Drop for VersionTaskGuard {
    fn drop(&mut self) {
        let _guard = self
            .version
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.version.task_done.store(true, Ordering::SeqCst);
        self.version.ready.notify_all();
    }
}

/// Read bounded version stdout while remaining cancellable and bounded even
/// when a descendant that left the original process group keeps the write end
/// of the pipe open.
fn read_version_stdout(
    mut stdout: Option<std::process::ChildStdout>,
    cancel: Arc<AtomicBool>,
) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut stdout = stdout.take()?;
    #[cfg(unix)]
    {
        let fd = stdout.as_raw_fd();
        let mut buf = [0u8; 4096];
        while !cancel.load(Ordering::SeqCst) && bytes.len() <= MAX_VERSION_OUTPUT_BYTES {
            let mut poll_fd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut poll_fd, 1, 10) };
            if rc < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if rc == 0 {
                continue;
            }
            if poll_fd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
                continue;
            }
            match stdout.read(&mut buf) {
                Ok(0) => return Some(bytes),
                Ok(n) => {
                    let remaining = (MAX_VERSION_OUTPUT_BYTES + 1).saturating_sub(bytes.len());
                    if remaining > 0 {
                        bytes.extend_from_slice(&buf[..n.min(remaining)]);
                    }
                    if bytes.len() > MAX_VERSION_OUTPUT_BYTES {
                        break;
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = cancel;
        let mut limited = (&mut stdout).take((MAX_VERSION_OUTPUT_BYTES + 1) as u64);
        let _ = limited.read_to_end(&mut bytes);
    }
    (bytes.len() > MAX_VERSION_OUTPUT_BYTES).then_some(bytes)
}

fn verify_codex_version(
    version: &VersionCheckShared,
    config: &CodexInstanceConfig,
    env: &CodexSessionEnvironment,
    deadline: Instant,
    seams: &VersionCheckTestSeams,
) -> Result<(), AdapterError> {
    let mut cmd = std::process::Command::new(&config.binary);
    cmd.arg("--version");
    configure_controlled_env(&mut cmd, &config.binary, env);
    cmd.current_dir(&env.tmp);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    let _ = crate::adapter::configure_isolated_process_group(&mut cmd);

    // Spawn while holding the lifecycle slot lock so cancellation rollback can
    // never miss the child or delete its directory before ownership is known.
    let stdout = {
        let mut guard = version
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if Instant::now() >= deadline {
            return Err(AdapterError::StartFailed(
                "codex version check timed out".into(),
            ));
        }
        if version.cancelled.load(Ordering::SeqCst) || !matches!(*guard, VersionPhase::Pending) {
            return Err(AdapterError::StartFailed(
                "codex version check cancelled".into(),
            ));
        }
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) => {
                *guard = VersionPhase::Reaped;
                version.ready.notify_all();
                return Err(if error.kind() == std::io::ErrorKind::NotFound {
                    AdapterError::NotInstalled
                } else {
                    AdapterError::StartFailed("codex version check could not start".into())
                });
            }
        };
        if seams.publish_delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(seams.publish_delay_ms));
        }
        let pid = child.id() as i32;
        let stdout = child.stdout.take();
        *guard = VersionPhase::Running(
            child,
            crate::adapter::read_child_start_time_ticks(pid as u32),
        );
        stdout
    };
    let (output_tx, output_rx) = std::sync::mpsc::sync_channel::<Option<Vec<u8>>>(1);
    let reader_cancel = Arc::new(AtomicBool::new(false));
    let reader_cancel_thread = Arc::clone(&reader_cancel);
    let reader = std::thread::Builder::new()
        .name("clowder-vread".to_owned())
        .spawn(move || {
            let bytes = read_version_stdout(stdout, reader_cancel_thread);
            let _ = output_tx.send(bytes);
        });
    let reader = match reader {
        Ok(reader) => reader,
        Err(_) => {
            version.reader_drained.store(true, Ordering::SeqCst);
            let _ = version.stop_confirmed();
            return Err(AdapterError::StartFailed(
                "codex version check could not start".into(),
            ));
        }
    };
    // From this point every exit path (including cancellation and panics)
    // retains process-group cleanup and stdout reader join responsibility.
    // Reaching `Output` alone only means the direct child was reaped; the
    // whole version-check resource is not safe until this guard finishes.

    let resources = VersionResourceGuard {
        version,
        reader: Some(reader),
        reader_cancel,
    };
    // Never release the leader PID while a descendant still owns stdout.
    // Cancellation owns the very same child lease as normal completion.
    let output = loop {
        if version.cancelled.load(Ordering::SeqCst) {
            return Err(AdapterError::StartFailed(
                "codex version check cancelled".into(),
            ));
        }
        if Instant::now() >= deadline {
            let _ = version.stop_confirmed();
            return Err(AdapterError::StartFailed(
                "codex version output timed out".into(),
            ));
        }
        match output_rx.recv_timeout(Duration::from_millis(10)) {
            Ok(Some(bytes)) => break bytes,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            _ => {
                return Err(AdapterError::StartFailed(
                    "codex version output was unavailable".into(),
                ));
            }
        }
    };
    if output.len() > MAX_VERSION_OUTPUT_BYTES {
        return Err(AdapterError::StartFailed(
            "codex version output exceeded the bound".into(),
        ));
    }
    let exit = loop {
        if version.cancelled.load(Ordering::SeqCst) {
            return Err(AdapterError::StartFailed(
                "codex version check cancelled".into(),
            ));
        }
        enum Step {
            Exited(bool),
            Running,
            Failed,
            Aborted,
        }
        let step = {
            let mut guard = version
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let step = match &mut *guard {
                VersionPhase::Running(child, start_time) => {
                    match crate::adapter::try_reap_group(child, true) {
                        Ok(Some(status)) => Step::Exited(status.success()),
                        Ok(None) => Step::Running,
                        Err(error) => {
                            if crate::adapter::is_identity_lost_after_wait_error(
                                &error,
                                child.id(),
                                *start_time,
                            ) {
                                *guard = VersionPhase::IdentityLost;
                                version.ready.notify_all();
                            }
                            Step::Failed
                        }
                    }
                }
                VersionPhase::Pending
                | VersionPhase::Output
                | VersionPhase::Draining
                | VersionPhase::Reclaiming
                | VersionPhase::IdentityLost
                | VersionPhase::Reaped => Step::Aborted,
            };
            if let Step::Exited(_) = step {
                // The owned group was swept before wait. Join the reader next.
                *guard = VersionPhase::Output;
                version.ready.notify_all();
            }
            step
        };
        match step {
            Step::Exited(success) => break success,
            Step::Running => {
                if Instant::now() >= deadline {
                    let confirmed = version.stop_confirmed();
                    return Err(AdapterError::StartFailed(
                        if confirmed {
                            "codex version check timed out"
                        } else {
                            "codex version check failed"
                        }
                        .into(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Step::Failed => {
                let _ = version.stop_confirmed();
                return Err(AdapterError::StartFailed(
                    "codex version check failed".into(),
                ));
            }
            Step::Aborted => {
                return Err(AdapterError::StartFailed(
                    "codex version check cancelled".into(),
                ));
            }
        }
    };

    drop(resources);
    if Instant::now() >= deadline {
        return Err(AdapterError::StartFailed(
            "codex version check timed out".into(),
        ));
    }
    if !exit {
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

/// Join the bounded reader even on errors and cancellation.
struct VersionResourceGuard<'a> {
    version: &'a VersionCheckShared,
    reader: Option<std::thread::JoinHandle<()>>,
    reader_cancel: Arc<AtomicBool>,
}

impl Drop for VersionResourceGuard<'_> {
    fn drop(&mut self) {
        self.reader_cancel.store(true, Ordering::SeqCst);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        self.version.reader_drained.store(true, Ordering::SeqCst);
        self.version.mark_drained_reaped();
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
    context: Option<CleanupContext>,
    env: Option<CodexSessionEnvironment>,
    owner: Option<LaunchProcessOwner>,
}

enum LaunchProcessOwner {
    Version(Arc<VersionCheckShared>),
    Transport(Arc<dyn CodexTransport>),
    RawStdio(Arc<BoundedStdioProcess>),
    IdentityLost,
}

const BLOCKING_FALLBACK_STOP_BUDGET: Duration = Duration::from_millis(650);

impl LaunchProcessOwner {
    fn stop(&self) -> ReclaimStatus {
        match self {
            Self::Version(version) => version.cancel_and_stop(),
            Self::Transport(transport) => {
                if transport.stop_blocking_confirmed() {
                    ReclaimStatus::Reclaimed
                } else if transport.identity_lost() {
                    ReclaimStatus::IdentityLost
                } else {
                    ReclaimStatus::Failed
                }
            }
            Self::RawStdio(process) => process.force_kill_blocking_checked(),
            Self::IdentityLost => ReclaimStatus::IdentityLost,
        }
    }
}

struct RollbackJobState {
    running: bool,
    driver_active: bool,
    completed: bool,
    outcome: ReclaimStatus,
}

/// RAII reset for a single rollback attempt: a panic in stop/reap or cleanup
/// must never leave `running` stuck and hide the retained owner from retries.
struct RollbackRunGuard<'a> {
    state: &'a Mutex<RollbackJobState>,
}

impl Drop for RollbackRunGuard<'_> {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.running = false;
    }
}

/// Retryable launch rollback owner: process first (confirmed stop/reap), then
/// session directory cleanup. A failed attempt never drops the environment or
/// releases its directory while the process/cleanup outcome is unconfirmed.
struct LaunchRollbackJob {
    env: Option<CodexSessionEnvironment>,
    process: Option<LaunchProcessOwner>,
    state: Mutex<RollbackJobState>,
    not_before: Mutex<Instant>,
}

impl LaunchRollbackJob {
    fn new(env: Option<CodexSessionEnvironment>, process: Option<LaunchProcessOwner>) -> Self {
        Self {
            env,
            process,
            state: Mutex::new(RollbackJobState {
                running: false,
                driver_active: false,
                completed: false,
                outcome: ReclaimStatus::Incomplete,
            }),
            not_before: Mutex::new(Instant::now()),
        }
    }

    fn is_completed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .completed
    }

    fn is_driver_active(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .driver_active
    }

    fn is_due(&self) -> bool {
        Instant::now()
            >= *self
                .not_before
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn schedule_retry_after(&self, delay: Duration) {
        *self
            .not_before
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now() + delay;
    }

    fn begin_driver(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.completed || state.driver_active {
            return false;
        }
        state.driver_active = true;
        true
    }

    fn end_driver(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .driver_active = false;
    }

    fn try_attempt(&self, allow_directory_cleanup: bool) -> bool {
        let mut outcome = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.completed {
                return true;
            }
            if state.running {
                return false;
            }
            state.running = true;
            state.outcome
        };
        let _run_guard = RollbackRunGuard { state: &self.state };
        if !outcome.is_terminal() {
            outcome = self
                .process
                .as_ref()
                .map_or(ReclaimStatus::Reclaimed, LaunchProcessOwner::stop);
            if !outcome.is_terminal() {
                return false;
            }
            self.state.lock().unwrap_or_else(|e| e.into_inner()).outcome = outcome;
        }
        if !allow_directory_cleanup {
            return false;
        }
        let done = self.env.as_ref().is_none_or(|env| {
            if outcome.is_identity_lost() {
                env.preserve_after_identity_loss();
                true
            } else {
                env.cleanup_on_failure_status().is_done()
            }
        });
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.running = false;
        if done {
            state.completed = true;
        }
        done
    }
}

static PENDING_LAUNCH_ROLLBACKS: std::sync::OnceLock<Mutex<Vec<Arc<LaunchRollbackJob>>>> =
    std::sync::OnceLock::new();

fn pending_launch_rollbacks() -> &'static Mutex<Vec<Arc<LaunchRollbackJob>>> {
    PENDING_LAUNCH_ROLLBACKS.get_or_init(|| Mutex::new(Vec::new()))
}

fn prune_pending_launch_rollbacks() {
    pending_launch_rollbacks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|job| !job.is_completed());
}

fn register_launch_rollback(job: Arc<LaunchRollbackJob>) {
    pending_launch_rollbacks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(job);
}

struct RollbackDriverGuard {
    job: Arc<LaunchRollbackJob>,
}

impl Drop for RollbackDriverGuard {
    fn drop(&mut self) {
        self.job.end_driver();
        prune_pending_launch_rollbacks();
    }
}

fn drive_launch_rollback(job: Arc<LaunchRollbackJob>) {
    if !job.begin_driver() {
        return;
    }
    let _driver = RollbackDriverGuard {
        job: Arc::clone(&job),
    };
    let mut delay = Duration::from_millis(20);
    loop {
        if job.is_completed() {
            break;
        }
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.try_attempt(true)));
        if matches!(result, Ok(true)) {
            break;
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_millis(200));
    }
}

/// One bounded attempt executed on a Tokio blocking worker. The blocking task
/// must never loop: it releases the driver token and schedules a later retry
/// owned by the independent production recovery executor so caller runtime
/// shutdown is never bound to an active blocking task.
fn run_launch_rollback_blocking_once(job: Arc<LaunchRollbackJob>) {
    if !job.begin_driver() {
        return;
    }
    let _driver = RollbackDriverGuard {
        job: Arc::clone(&job),
    };
    let deadline = Instant::now() + BLOCKING_FALLBACK_STOP_BUDGET;
    let attempt = Arc::clone(&job);
    run_reap_until(deadline, move || {
        attempt.try_attempt(false);
    });
    if !job.is_completed() {
        job.schedule_retry_after(Duration::from_millis(150));
    }
}

fn schedule_launch_rollback(job: Arc<LaunchRollbackJob>) {
    if job.is_completed() || job.is_driver_active() || !job.is_due() {
        return;
    }
    let thread_job = Arc::clone(&job);
    let spawned = std::thread::Builder::new()
        .name("clowder-codex-launch-rollback".to_owned())
        .spawn(move || drive_launch_rollback(thread_job));
    if spawned.is_ok() {
        return;
    }
    let mut scheduled = false;
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        // Tokio may panic while creating a blocking worker after the task
        // was queued. The job stays registered as the durable owner; never
        // let a scheduling panic escape a Drop or cancel caller. The worker
        // holds only a weak reference so the durable pending list, not a
        // queued closure, owns the job's lifetime.
        let weak_job = Arc::downgrade(&job);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(handle.spawn_blocking(move || {
                if let Some(blocking_job) = weak_job.upgrade() {
                    run_launch_rollback_blocking_once(blocking_job);
                }
            }));
        }));
        scheduled = result.is_ok();
    }
    if !scheduled {
        // No executor accepted the job. Keep its ownership registered and
        // let the production recovery driver retry once scheduling succeeds.
        job.schedule_retry_after(Duration::from_millis(150));
    }
}

fn retry_pending_launch_rollbacks() {
    prune_pending_launch_rollbacks();
    let jobs = pending_launch_rollbacks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    for job in jobs {
        schedule_launch_rollback(job);
    }
}

fn submit_launch_rollback(env: CodexSessionEnvironment, process: Option<LaunchProcessOwner>) {
    let recovery_ready = ensure_recovery_driver();
    let job = Arc::new(LaunchRollbackJob::new(Some(env), process));
    register_launch_rollback(Arc::clone(&job));
    retry_pending_launch_rollbacks();
    if !recovery_ready {
        let scheduled = schedule_recovery_retry();
        if !scheduled {
            // The per-job dedicated rollback thread above still owns the job
            // when it could be created; keep the durable registration for any
            // future recovery attempt.
            schedule_launch_rollback(job);
        }
    }
}

static RECOVERY_DRIVER_STARTED: AtomicBool = AtomicBool::new(false);
static RECOVERY_RETRY_LEASE: AtomicU64 = AtomicU64::new(0);
static RECOVERY_RETRY_NEXT: AtomicU64 = AtomicU64::new(1);

fn recovery_driver_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct RecoveryRetryGuard {
    id: u64,
}

impl Drop for RecoveryRetryGuard {
    fn drop(&mut self) {
        let _ =
            RECOVERY_RETRY_LEASE.compare_exchange(self.id, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

type ReapTask = Box<dyn FnOnce() + Send>;
static REAP_QUEUE: std::sync::OnceLock<std::sync::mpsc::SyncSender<ReapTask>> =
    std::sync::OnceLock::new();

/// The calling runtime only waits for a result. Never execute a foreign
/// transport, acquire a child lock or call waitpid on its blocking pool.
/// A rejected or expired task drops its attempt guard, leaving the durable
/// job available for retry. An in-flight task owns the attempt until return.
fn run_reap_until(deadline: Instant, task: impl FnOnce() + Send + 'static) {
    let Some(queue) = REAP_QUEUE.get() else {
        return;
    };
    let (done, result) = std::sync::mpsc::channel();
    // A queued callback must not pin an attempt behind stalled workers.
    let pending = Arc::new(Mutex::new(Some(task)));
    let slot = Arc::downgrade(&pending);
    if queue
        .try_send(Box::new(move || {
            let task = slot
                .upgrade()
                .and_then(|pending| pending.lock().unwrap_or_else(|e| e.into_inner()).take());
            if let Some(task) = task
                && Instant::now() < deadline
            {
                task();
            }
            let _ = done.send(());
        }))
        .is_ok()
    {
        let _ = result.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
    drop(pending);
}

fn recovery_driver_loop() {
    // Prestart a small reserve while thread creation is still possible. The
    // scheduler never waits for a worker or a free queue slot.
    let (tx, rx) = std::sync::mpsc::sync_channel::<ReapTask>(2);
    let rx = Arc::new(Mutex::new(rx));
    let mut workers = 0;
    loop {
        while workers < 2 {
            let receiver = Arc::clone(&rx);
            if std::thread::Builder::new()
                .name("clw-reap".into())
                .spawn(move || {
                    loop {
                        let next = receiver.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        let Ok(task) = next else { return };
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
                    }
                })
                .is_err()
            {
                break;
            }
            workers += 1;
            if workers == 1 {
                let _ = REAP_QUEUE.set(tx.clone());
            }
        }
        std::thread::sleep(Duration::from_millis(50));
        let _ = std::panic::catch_unwind(retry_pending_launch_rollbacks);
        let _ = std::panic::catch_unwind(retry_pending_cleanups);
        let _ = std::panic::catch_unwind(self::client::retry_pending_stop_tasks);
    }
}

fn try_start_recovery_thread() -> bool {
    if RECOVERY_DRIVER_STARTED.load(Ordering::SeqCst) {
        return true;
    }
    let spawned = std::thread::Builder::new()
        .name("clw-recovery".to_owned())
        .spawn(recovery_driver_loop);
    if spawned.is_ok() {
        RECOVERY_DRIVER_STARTED.store(true, Ordering::SeqCst);
        return true;
    }
    false
}

/// Install a nonblocking retry task on the current Tokio runtime when the
/// dedicated recovery thread cannot be created right now. The guard is
/// constructed before submission and moved into the future so cancellation
/// before the first poll, runtime shutdown and submission failure all release
/// the lease. The lease id prevents a late-dropping task from clearing a newer
/// task's lease.
pub(super) fn schedule_recovery_retry() -> bool {
    if RECOVERY_DRIVER_STARTED.load(Ordering::SeqCst) {
        return true;
    }
    let _guard = recovery_driver_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if RECOVERY_DRIVER_STARTED.load(Ordering::SeqCst) {
        return true;
    }
    if RECOVERY_RETRY_LEASE.load(Ordering::SeqCst) != 0 {
        return true;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let id = RECOVERY_RETRY_NEXT.fetch_add(1, Ordering::SeqCst);
    if RECOVERY_RETRY_LEASE
        .compare_exchange(0, id, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return true;
    }
    let lease = RecoveryRetryGuard { id };
    let submitted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(handle.spawn(async move {
            let _lease = lease;
            loop {
                if RECOVERY_DRIVER_STARTED.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = std::panic::catch_unwind(ensure_recovery_driver);
            }
        }));
    }));
    if submitted.is_err() {
        let _ = RECOVERY_RETRY_LEASE.compare_exchange(id, 0, Ordering::SeqCst, Ordering::SeqCst);
        false
    } else {
        true
    }
}

/// Ensure a recovery executor exists. Returns false when the independent
/// recovery thread is not established yet; callers that are about to take
/// over durable cleanup ownership must wait for `RECOVERY_DRIVER_STARTED`
/// (async launch does this before preparing the environment), while existing
/// retained owners keep the retry task registered and rely on the per-job
/// dedicated threads plus the recovery retry task.
fn ensure_recovery_driver() -> bool {
    if RECOVERY_DRIVER_STARTED.load(Ordering::SeqCst) {
        return true;
    }
    {
        let _guard = recovery_driver_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if RECOVERY_DRIVER_STARTED.load(Ordering::SeqCst) {
            return true;
        }
        if try_start_recovery_thread() {
            return true;
        }
    }
    let _ = schedule_recovery_retry();
    false
}

pub(super) fn is_recovery_driver_started() -> bool {
    RECOVERY_DRIVER_STARTED.load(Ordering::SeqCst)
}

/// Async launch entry: establish the independent recovery thread (or its
/// runtime retry task) before accepting any session environment. Waiting is
/// bounded from function entry; a runtime that disappears takes the retry task
/// with it and the resource is never accepted.
async fn ensure_recovery_driver_for_launch() -> bool {
    let deadline = Instant::now() + Duration::from_millis(750);
    if RECOVERY_DRIVER_STARTED.load(Ordering::SeqCst) {
        return true;
    }
    {
        let _guard = recovery_driver_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if RECOVERY_DRIVER_STARTED.load(Ordering::SeqCst) {
            return true;
        }
        if try_start_recovery_thread() {
            return true;
        }
    }
    if !schedule_recovery_retry() {
        return false;
    }
    loop {
        if RECOVERY_DRIVER_STARTED.load(Ordering::SeqCst) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn reserve_cleanup_worker() -> Result<crate::adapter::CleanupWorker, AdapterError> {
    if !ensure_recovery_driver_for_launch().await {
        return Err(AdapterError::StartFailed(
            "codex cleanup recovery could not start".into(),
        ));
    }
    crate::adapter::CleanupWorker::reserve().await
}

impl SessionLaunchGuard {
    fn new(env: &CodexSessionEnvironment, worker: crate::adapter::CleanupWorker) -> Self {
        Self {
            worker,
            context: current_cleanup_context(),
            env: Some(env.clone()),
            owner: None,
        }
    }

    fn set_version(&mut self, version: Arc<VersionCheckShared>) {
        self.owner = Some(LaunchProcessOwner::Version(version));
    }

    fn clear_version(&mut self) {
        self.owner = None;
    }

    fn set_transport(&mut self, transport: Arc<dyn CodexTransport>) {
        self.owner = Some(LaunchProcessOwner::Transport(transport));
    }

    fn set_raw_process(&mut self, process: Arc<BoundedStdioProcess>) {
        self.owner = Some(LaunchProcessOwner::RawStdio(process));
    }

    fn disarm(&mut self) {
        self.env = None;
        self.owner = None;
    }
}

impl Drop for SessionLaunchGuard {
    fn drop(&mut self) {
        let Some(env) = self.env.take() else {
            return;
        };

        self.rollback(env);
    }
}

impl SessionLaunchGuard {
    fn rollback(&mut self, env: CodexSessionEnvironment) -> Arc<CleanupHandle> {
        let owner = self.owner.take();
        if let Some(LaunchProcessOwner::Version(v)) = &owner {
            // Prevent late spawn even when all rollback executors are busy.
            v.cancel();
        }
        let handle = CleanupHandle::new();
        if let Some(context) = &self.context {
            context.register(handle.clone());
        } else {
            register_cleanup(handle.clone());
        }
        let done = handle.clone();
        let version = matches!(owner, Some(LaunchProcessOwner::Version(_)));
        let scoped = self.context.is_some();
        let skip_thread =
            matches!(&owner, Some(LaunchProcessOwner::Version(v)) if v.fail_cleanup_thread);
        let job = Arc::new(LaunchRollbackJob::new(Some(env), owner));
        register_launch_rollback(job.clone());
        if !skip_thread {
            schedule_launch_rollback(job.clone());
        }
        // The pre-reserved worker backs up failed scheduling and retains
        // scope ownership throughout retries, including directory failures.
        self.worker.submit(move |_| {
            while !job.is_completed() {
                if (scoped || skip_thread) && job.is_due() {
                    drive_launch_rollback(job.clone());
                }
                if !job.is_completed() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let lost = job
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .outcome
                .is_identity_lost();
            let label = if version {
                "codex_version_cancel"
            } else {
                "codex_launch_cancel"
            };
            done.complete(if lost {
                CleanupOutcome::failed(label)
            } else {
                CleanupOutcome::ok(label)
            });
        });
        handle
    }

    async fn cleanup_reaped(&mut self) {
        self.owner = None;
        if let Some(env) = self.env.take() {
            let handle = self.rollback(env);
            let _ = tokio::time::timeout(client::BLOCKING_STOP_WAIT, handle.wait()).await;
        }
    }
}
#[derive(Clone, Copy)]
enum CleanupMode {
    Graceful,
    Force,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupPhase {
    Idle,
    Running,
    Completed,
    IdentityLost,
    Failed,
}

struct CleanupStatus {
    phase: CleanupPhase,
    generation: u64,
    requested: bool,
    reclaimed: bool,
    directory_pending: bool,
}

/// RAII completion marker for a cleanup executor. Any panic, dropped task, or
/// unconfirmed stop marks the current attempt failed (releasing it for retry)
/// instead of leaving waiters blocked forever; only verified reclamation and
/// directory cleanup completes the gate.
struct CleanupFinishGuard {
    gate: Arc<CleanupGate>,
    generation: u64,
    armed: bool,
}

impl CleanupFinishGuard {
    fn new(gate: Arc<CleanupGate>, generation: u64) -> Self {
        Self {
            gate,
            generation,
            armed: true,
        }
    }

    fn mark_reclaimed(&self) {
        self.gate.confirm_reclaimed(self.generation);
    }

    /// Hand the directory-cleanup stage to the independent driver while
    /// retaining the reclaimed publication and the Running generation.
    fn handoff_directory(self) {
        let mut this = self;
        this.armed = false;
        this.gate.open_directory_stage(this.generation);
    }

    fn finish(mut self, phase: CleanupPhase) {
        self.armed = false;
        self.gate.finish(self.generation, phase);
    }

    fn complete(self) {
        self.finish(CleanupPhase::Completed);
    }

    fn preserve(self, env: &CodexSessionEnvironment) {
        env.preserve_after_identity_loss();
        self.finish(CleanupPhase::IdentityLost);
    }

    fn fail(self) {
        self.finish(CleanupPhase::Failed);
    }
}

impl Drop for CleanupFinishGuard {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            self.gate.finish(self.generation, CleanupPhase::Failed);
        }
    }
}

/// Exclusive but retryable cleanup coordination shared by cancellation/Drop
/// and async fail-closed callers. One driver loop owns every attempt and the
/// retry lifecycle; concurrent waiters join the current attempt generation and
/// a failed attempt wakes them without waiting on later retries.
struct CleanupGate {
    status: Mutex<CleanupStatus>,
    condvar: Condvar,
    notify: tokio::sync::Notify,
    driver_active: AtomicBool,
}

struct CleanupDriverRegistration {
    gate: Arc<CleanupGate>,
}

impl Drop for CleanupDriverRegistration {
    fn drop(&mut self) {
        self.gate.driver_active.store(false, Ordering::SeqCst);
        self.gate.wake_all();
        // A completed attempt must release its durable job even when the
        // dedicated recovery thread has not started yet.
        prune_pending_cleanup_jobs();
    }
}

#[derive(Clone, Copy)]
enum CleanupWaitTarget {
    Completed,
    IdentityLost,
    Generation(u64),
}

impl CleanupGate {
    fn new() -> Self {
        Self {
            status: Mutex::new(CleanupStatus {
                phase: CleanupPhase::Idle,
                generation: 0,
                requested: false,
                reclaimed: false,
                directory_pending: false,
            }),
            condvar: Condvar::new(),
            notify: tokio::sync::Notify::new(),
            driver_active: AtomicBool::new(false),
        }
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self.status.lock().unwrap_or_else(|e| e.into_inner()).phase,
            CleanupPhase::Completed | CleanupPhase::IdentityLost
        )
    }

    fn is_driver_active(&self) -> bool {
        self.driver_active.load(Ordering::SeqCst)
    }

    fn try_claim_driver(self: &Arc<Self>) -> Option<Arc<CleanupDriverRegistration>> {
        if self.is_terminal() {
            return None;
        }
        if self
            .driver_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return None;
        }
        Some(Arc::new(CleanupDriverRegistration {
            gate: Arc::clone(self),
        }))
    }

    fn wake_all(&self) {
        self.condvar.notify_all();
        self.notify.notify_waiters();
    }

    /// Atomically record a cleanup request and determine the exact generation
    /// this caller observes. A request while idle/failed targets the definite
    /// next generation even before its executor starts; concurrent callers
    /// joining a running attempt all target that same generation.
    fn request_driver(&self) -> CleanupWaitTarget {
        let target = {
            let mut status = self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match status.phase {
                CleanupPhase::Completed => CleanupWaitTarget::Completed,
                CleanupPhase::IdentityLost => CleanupWaitTarget::IdentityLost,
                CleanupPhase::Running => CleanupWaitTarget::Generation(status.generation),
                CleanupPhase::Idle | CleanupPhase::Failed => {
                    status.requested = true;
                    CleanupWaitTarget::Generation(status.generation.wrapping_add(1))
                }
            }
        };
        self.wake_all();
        target
    }

    fn begin_attempt(&self) -> Option<u64> {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match status.phase {
            CleanupPhase::Completed | CleanupPhase::IdentityLost | CleanupPhase::Running => None,
            CleanupPhase::Idle | CleanupPhase::Failed => {
                status.phase = CleanupPhase::Running;
                status.generation = status.generation.wrapping_add(1);
                status.requested = false;
                status.reclaimed = false;
                status.directory_pending = false;
                let generation = status.generation;
                drop(status);
                self.wake_all();
                Some(generation)
            }
        }
    }

    fn open_directory_stage(&self, generation: u64) {
        {
            let mut status = self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if status.phase == CleanupPhase::Running && status.generation == generation {
                status.directory_pending = true;
            }
        }
        self.wake_all();
    }

    fn claim_directory_stage(&self) -> Option<u64> {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if status.phase == CleanupPhase::Running && status.directory_pending {
            status.directory_pending = false;
            Some(status.generation)
        } else {
            None
        }
    }

    fn confirm_reclaimed(&self, generation: u64) {
        {
            let mut status = self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if status.phase == CleanupPhase::Running && status.generation == generation {
                status.reclaimed = true;
            }
        }
        self.wake_all();
    }

    fn finish(&self, generation: u64, phase: CleanupPhase) {
        {
            let mut status = self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if status.phase == CleanupPhase::Running && status.generation == generation {
                status.phase = phase;
                status.requested = false;
                status.directory_pending = false;
            }
        }
        self.wake_all();
    }

    /// Outcome of waiting for a specific attempt generation. A waiter never
    /// observes a later generation: before its generation starts it waits,
    /// and once that generation ended in failure a later attempt reports false.
    fn attempt_outcome(status: &CleanupStatus, generation: u64) -> Option<bool> {
        if status.generation == generation {
            match status.phase {
                CleanupPhase::Completed => Some(true),
                CleanupPhase::Failed | CleanupPhase::IdentityLost => Some(false),
                CleanupPhase::Idle | CleanupPhase::Running => None,
            }
        } else if status.generation > generation {
            Some(false)
        } else {
            None
        }
    }

    fn wait_outcome_deadline(&self, generation: u64, deadline: Instant) -> bool {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(outcome) = Self::attempt_outcome(&status, generation) {
                return outcome;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .condvar
                .wait_timeout(status, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            status = next;
        }
    }

    async fn wait_outcome_async_until(&self, generation: u64, deadline: Option<Instant>) -> bool {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let status = self
                    .status
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(outcome) = Self::attempt_outcome(&status, generation) {
                    return outcome;
                }
            }
            match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    if tokio::time::timeout(remaining, notified).await.is_err() {
                        return false;
                    }
                }
                None => notified.await,
            }
        }
    }

    /// Async shutdown waits until the target attempt's process reclamation is
    /// confirmed (or the attempt reaches a terminal outcome), but not for a
    /// directory deletion that another session's ownership lock can stall.
    /// Allow a running graceful attempt to finish a long TERM grace, but
    /// never let a stalled stop slot block subsequent adapter shutdowns.
    async fn wait_reclaim_or_outcome_async(
        &self,
        generation: u64,
        start_deadline: Instant,
    ) -> bool {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (started, reclaimed, terminal) = {
                let status = self
                    .status
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if status.generation == generation {
                    match status.phase {
                        CleanupPhase::Completed
                        | CleanupPhase::IdentityLost
                        | CleanupPhase::Failed => (false, false, true),
                        CleanupPhase::Running => (true, status.reclaimed, false),
                        CleanupPhase::Idle => (false, false, false),
                    }
                } else if status.generation > generation {
                    (false, false, true)
                } else {
                    (false, false, false)
                }
            };
            if reclaimed || terminal {
                return reclaimed;
            }
            let deadline = if started {
                start_deadline + Duration::from_secs(2)
            } else {
                start_deadline
            };
            if tokio::time::timeout_at(client::rpc_wait_deadline(deadline), notified)
                .await
                .is_err()
            {
                return false;
            }
        }
    }

    /// Retry delay used by the sole cleanup driver loop. A caller explicitly
    /// requesting a new attempt wakes the delay early.
    fn wait_delay(&self, delay: Duration) -> bool {
        let deadline = Instant::now() + delay;
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if matches!(
                status.phase,
                CleanupPhase::Completed | CleanupPhase::IdentityLost
            ) {
                return false;
            }
            if status.requested {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .condvar
                .wait_timeout(status, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            status = next;
        }
    }
}

/// Durable cleanup ownership: keeps the client, environment and gate alive
/// after the last adapter drop until confirmed reclamation and directory
/// cleanup complete.
struct CleanupJob {
    retired: Arc<CleanupHandle>,
    gate: Arc<CleanupGate>,
    client: Arc<CodexClient>,
    env: CodexSessionEnvironment,
    initial_mode: Mutex<Option<CleanupMode>>,
    attempted: AtomicBool,
    registered: AtomicBool,
}

impl CleanupJob {
    fn new(gate: Arc<CleanupGate>, client: Arc<CodexClient>, env: CodexSessionEnvironment) -> Self {
        Self {
            gate,
            client,
            env,
            retired: CleanupHandle::new(),
            initial_mode: Mutex::new(None),
            attempted: AtomicBool::new(false),
            registered: AtomicBool::new(false),
        }
    }

    fn record_requested_mode(&self, mode: CleanupMode) {
        let mut initial = self
            .initial_mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if initial.is_none() && !self.attempted.load(Ordering::SeqCst) {
            *initial = Some(mode);
        }
    }

    fn next_mode(&self) -> CleanupMode {
        if self.attempted.swap(true, Ordering::SeqCst) {
            CleanupMode::Force
        } else {
            self.initial_mode
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
                .unwrap_or(CleanupMode::Force)
        }
    }
}

static PENDING_CLEANUP_JOBS: std::sync::OnceLock<Mutex<Vec<Arc<CleanupJob>>>> =
    std::sync::OnceLock::new();

fn pending_cleanup_jobs() -> &'static Mutex<Vec<Arc<CleanupJob>>> {
    PENDING_CLEANUP_JOBS.get_or_init(|| Mutex::new(Vec::new()))
}

fn prune_pending_cleanup_jobs() {
    pending_cleanup_jobs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|job| !job.gate.is_terminal());
}

fn register_cleanup_job(job: Arc<CleanupJob>) {
    if job.registered.swap(true, Ordering::SeqCst) {
        return;
    }
    pending_cleanup_jobs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(job);
}

fn retry_pending_cleanups() {
    prune_pending_cleanup_jobs();
    let jobs = pending_cleanup_jobs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    for job in jobs {
        start_cleanup_driver(job);
    }
}

// The async deadline also applies to dedicated cleanup attempts. The
// independent stop slot keeps the process if the graceful waiter times out.
fn stop_cleanup_process_bounded(
    client: &Arc<CodexClient>,
    mode: CleanupMode,
    deadline: Instant,
) -> bool {
    match mode {
        CleanupMode::Force => client.stop_and_finalize_blocking_until(deadline),
        CleanupMode::Graceful => match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => {
                let outcome = runtime.block_on(async {
                    tokio::time::timeout_at(
                        tokio::time::Instant::from_std(deadline),
                        client.shutdown_confirmed(),
                    )
                    .await
                });
                // Even a completed future may have left blocking work queued.
                runtime.shutdown_background();
                outcome.unwrap_or(false)
            }
            Err(_) => client.stop_and_finalize_blocking_until(deadline),
        },
    }
}

fn run_cleanup_attempt(
    client: Arc<CodexClient>,
    env: CodexSessionEnvironment,
    mode: CleanupMode,
    completion: CleanupFinishGuard,
) {
    let confirmed =
        stop_cleanup_process_bounded(&client, mode, Instant::now() + Duration::from_secs(5));
    if !confirmed && client.identity_lost() {
        completion.preserve(&env);
        return;
    }
    if !confirmed {
        // Unconfirmed stop/reap: retain the directory for a later retry and
        // notify waiters with a failure state instead of marking success.
        completion.fail();
        return;
    }
    // Process reclamation is confirmed before directory deletion. Async
    // waiters stop waiting for the filesystem work at this boundary while the
    // cleanup gate still only completes after the deletion succeeds.
    completion.mark_reclaimed();
    // Directory removal is strictly ordered after confirmed stop/reap. A
    // filesystem failure releases this attempt for a later retry instead of
    // falsely completing cleanup.
    if env.cleanup_after_shutdown_status().is_done() {
        completion.complete();
    } else {
        completion.fail();
    }
}

/// Sole background driver for one cleanup gate. Handoff to a retry thread is
/// serialized through the same driver registration token so at most one loop
/// exists for the whole executor lifecycle; if the handoff cannot be spawned,
/// the current thread becomes the retry loop and retains all ownership.
fn run_cleanup_driver(
    job: Arc<CleanupJob>,
    token: Arc<CleanupDriverRegistration>,
    allow_handoff: bool,
) {
    job.retired.wait_blocking();
    let mut delay = Duration::from_millis(150);
    let mut first_delay = if allow_handoff {
        Duration::ZERO
    } else {
        Duration::from_millis(150)
    };
    let mut handoff_allowed = allow_handoff;
    loop {
        if job.gate.is_terminal() {
            break;
        }
        if !first_delay.is_zero() {
            let _ = job.gate.wait_delay(first_delay);
            first_delay = Duration::ZERO;
        }
        if let Some(generation) = job.gate.claim_directory_stage() {
            // A blocking fallback already confirmed stop/reap and handed the
            // filesystem-only continuation here; never repeat process work.
            let completion = CleanupFinishGuard::new(Arc::clone(&job.gate), generation);
            let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if job.env.cleanup_after_shutdown_status().is_done() {
                    completion.complete();
                } else {
                    completion.fail();
                }
            }));
            let _ = attempt;
        } else {
            let Some(generation) = job.gate.begin_attempt() else {
                if job.gate.is_terminal() {
                    break;
                }
                let _ = job.gate.wait_delay(delay);
                delay = (delay * 2).min(Duration::from_millis(200));
                continue;
            };
            let mode = job.next_mode();
            let completion = CleanupFinishGuard::new(Arc::clone(&job.gate), generation);
            let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_cleanup_attempt(Arc::clone(&job.client), job.env.clone(), mode, completion);
            }));
            let _ = attempt;
        }
        if job.gate.is_terminal() {
            break;
        }
        if handoff_allowed {
            handoff_allowed = false;
            let retry_job = Arc::clone(&job);
            let retry_token = Arc::clone(&token);
            let spawned = std::thread::Builder::new()
                .name("clowder-codex-cleanup-retry".to_owned())
                .spawn(move || {
                    run_cleanup_driver(retry_job, retry_token, false);
                });
            if spawned.is_ok() {
                // The retry thread now owns the single driver registration;
                // this thread must exit without releasing it.
                return;
            }
        }
        let _ = job.gate.wait_delay(delay);
        delay = (delay * 2).min(Duration::from_millis(200));
    }
}

/// One bounded blocking-worker fallback: only confirm process stop/reap and
/// publish `reclaimed`, then release the driver token and hand the directory
/// stage (which may wait on the cross-session ownership lock) to the
/// independent recovery executor. It never touches the filesystem or ownership
/// lock, so runtime shutdown cannot wait behind another session's deletion.
fn run_cleanup_driver_once(job: Arc<CleanupJob>, token: Arc<CleanupDriverRegistration>) {
    let deadline = Instant::now() + BLOCKING_FALLBACK_STOP_BUDGET;
    while !job.retired.is_done() {
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let _token = token;
    if job.gate.is_terminal() {
        return;
    }
    let Some(generation) = job.gate.begin_attempt() else {
        return;
    };
    let mode = job.next_mode();
    let completion = CleanupFinishGuard::new(Arc::clone(&job.gate), generation);
    run_reap_until(deadline, move || {
        if stop_cleanup_process_bounded(&job.client, mode, deadline) {
            completion.mark_reclaimed();
            completion.handoff_directory();
        } else if job.client.identity_lost() {
            completion.preserve(&job.env);
        } else {
            completion.fail();
        }
    });
}

/// Start the single cleanup driver if no driver is active. If the dedicated
/// thread cannot be created, submit a best-effort finite Tokio blocking task
/// (which may only queue) and rely on the durable pending job plus production
/// recovery driver to start a dedicated thread once thread creation succeeds.
fn start_cleanup_driver(job: Arc<CleanupJob>) {
    if job.gate.is_terminal() || job.gate.is_driver_active() {
        return;
    }
    let Some(token) = job.gate.try_claim_driver() else {
        return;
    };
    let thread_job = Arc::clone(&job);
    let thread_token = Arc::clone(&token);
    let spawned = std::thread::Builder::new()
        .name("clowder-codex-cleanup".to_owned())
        .spawn(move || {
            run_cleanup_driver(thread_job, thread_token, true);
        });
    if spawned.is_ok() {
        drop(token);
        return;
    }
    // Failed to create the dedicated thread: release the claim so a queued
    // fallback or the recovery driver can take over without double loops.
    drop(token);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let weak_job = Arc::downgrade(&job);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(handle.spawn_blocking(move || {
                if let Some(blocking_job) = weak_job.upgrade()
                    && let Some(token) = blocking_job.gate.try_claim_driver()
                {
                    run_cleanup_driver_once(blocking_job, token);
                }
            }));
        }));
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
    cleanup_job: Arc<CleanupJob>,
    probe: bool,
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
    fn ensure_shutdown(&self, mode: CleanupMode) -> CleanupWaitTarget {
        // Publish shutdown under the delivery gate. The worker may not
        // have started retirement yet when the next event is polled.
        let progress = self.lock_progress_gate();
        let mut slot = self
            .shutdown_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.cleanup_job.record_requested_mode(mode);
        let target = self.cleanup_job.gate.request_driver();
        if slot.is_some() {
            return target;
        }
        let handle = CleanupHandle::new();
        *slot = Some(Arc::clone(&handle));
        drop(slot);
        self.client.publish_stop();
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
        let state = Arc::clone(&self.state);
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
        let job = self.cleanup_job.clone();
        let probe = self.probe;
        register_cleanup_job(job.clone());
        self.worker.submit(move |_| {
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

            job.retired.complete(CleanupOutcome::ok("codex_retired"));
            if probe && let Some(token) = job.gate.try_claim_driver() {
                run_cleanup_driver(job.clone(), token, true);
            }
            let mut status = job.gate.status.lock().unwrap_or_else(|e| e.into_inner());
            while !matches!(
                status.phase,
                CleanupPhase::Completed | CleanupPhase::IdentityLost
            ) {
                status = job
                    .gate
                    .condvar
                    .wait(status)
                    .unwrap_or_else(|e| e.into_inner());
            }
            thread_handle.complete(if status.phase == CleanupPhase::Completed {
                CleanupOutcome::ok("codex_shutdown")
            } else {
                CleanupOutcome::failed("codex_shutdown")
            });
        });
        if !self.probe {
            start_cleanup_driver(self.cleanup_job.clone());
        }
        target
    }

    fn start_background_shutdown(&self) {
        self.ensure_shutdown(CleanupMode::Force);
    }

    pub(super) async fn shutdown_and_cleanup(&self) {
        const CLEANUP_ASYNC_WAIT_BOUND: Duration = client::BLOCKING_STOP_WAIT;
        // After process reclamation is confirmed, give a healthy directory
        // deletion a short grace to finish; a blocked cross-session ownership
        // lock must not trap the async caller (the driver retains the job).
        const CLEANUP_ASYNC_DIRECTORY_GRACE: Duration = Duration::from_millis(500);
        let deadline = Instant::now() + CLEANUP_ASYNC_WAIT_BOUND;
        let target = {
            let _guard = self.lock.lock().await;
            self.ensure_shutdown(CleanupMode::Graceful)
        };
        match target {
            CleanupWaitTarget::Completed | CleanupWaitTarget::IdentityLost => {}
            CleanupWaitTarget::Generation(generation) => {
                if self
                    .cleanup_job
                    .gate
                    .wait_reclaim_or_outcome_async(generation, deadline)
                    .await
                {
                    let grace = Instant::now() + CLEANUP_ASYNC_DIRECTORY_GRACE;
                    let _ = self
                        .cleanup_job
                        .gate
                        .wait_outcome_async_until(generation, Some(grace))
                        .await;
                }
            }
        }
    }

    /// Synchronous finish path: bounded wait for the cleanup attempt. The
    /// budget starts at entry before any driver launch/fallback work; on
    /// expiry the durable driver keeps ownership and removes the directory
    /// only after confirmed reclamation.
    pub(super) fn shutdown_and_wait_bounded(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let target = self.ensure_shutdown(CleanupMode::Force);
        match target {
            CleanupWaitTarget::Completed => true,
            CleanupWaitTarget::IdentityLost => false,
            CleanupWaitTarget::Generation(generation) => self
                .cleanup_job
                .gate
                .wait_outcome_deadline(generation, deadline),
        }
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

/// Roll back a failed launch after `initialize`/`initialized`. Only a
/// confirmed transport stop/reap releases the guard and hands directory
/// cleanup to the dedicated executor; unconfirmed failures keep the guard
/// armed and retain retry responsibility through its rollback job.
async fn rollback_failed_launch(
    guard: &mut SessionLaunchGuard,
    client: &Arc<CodexClient>,
    error: AdapterError,
) -> AdapterError {
    if client.shutdown_confirmed().await {
        guard.cleanup_reaped().await;
    }
    error
}

impl CodexAdapter {
    /// Launch the real app-server binary in an isolated environment and
    /// complete `initialize` / `initialized`.
    pub async fn launch(config: CodexInstanceConfig) -> Result<Arc<Self>, AdapterError> {
        let worker = reserve_cleanup_worker().await?;
        let env = prepare_environment(&config).await?;
        let mut guard = SessionLaunchGuard::new(&env, worker);
        let deadline = Instant::now() + Duration::from_secs(5);
        let timed_out = || AdapterError::StartFailed("codex version check timed out".into());
        let seams = version_check_seams(&config.binary);
        let version = Arc::new(VersionCheckShared::new(seams.fail_cleanup_thread));
        guard.set_version(version.clone());
        let slot = tokio::time::timeout_at(deadline.into(), VERSION_SLOTS.acquire())
            .await
            .map_err(|_| timed_out())?
            .expect("static semaphore");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let thread_version = Arc::clone(&version);
        let version_config = config.clone();
        let version_env = env.clone();

        let check = move || {
            let _slot = slot;
            if thread_version
                .phase
                .compare_exchange(
                    VERSION_PHASE_QUEUED,
                    VERSION_PHASE_RUNNING,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_err()
            {
                return;
            }
            let _done = VersionTaskGuard {
                version: Arc::clone(&thread_version),
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some((delay, running)) = &seams.worker_delay {
                    running.notify_one();
                    std::thread::sleep(*delay);
                }
                verify_codex_version(
                    &thread_version,
                    &version_config,
                    &version_env,
                    deadline,
                    &seams,
                )
            }))
            .unwrap_or_else(|_| {
                Err(AdapterError::StartFailed(
                    "codex version check task failed".into(),
                ))
            });
            let _ = tx.send(result);
        };
        // Probe queue time counts against the deadline. Interactive launch
        // stays independent of the caller's blocking pool.
        let submitted = if config.probe {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(tokio::task::spawn_blocking(check))
            }))
            .is_ok()
        } else {
            std::thread::Builder::new()
                .name("clowder-vcheck".to_owned())
                .spawn(check)
                .is_ok()
        };
        if !submitted {
            return Err(AdapterError::StartFailed(
                "codex version check could not start".into(),
            ));
        }
        match tokio::time::timeout_at(deadline.into(), rx)
            .await
            .map_err(|_| timed_out())?
        {
            Ok(Ok(())) if Instant::now() < deadline => guard.clear_version(),
            Ok(Ok(())) => return Err(timed_out()),
            Ok(Err(error)) => {
                // Return within the version budget even if rollback must
                // retry a failed wait or blocked directory removal.
                if let Some(env) = guard.env.take() {
                    let handle = guard.rollback(env);
                    let _ =
                        tokio::time::timeout_at(client::rpc_wait_deadline(deadline), handle.wait())
                            .await;
                }
                return Err(error);
            }
            Err(_) => {
                return Err(AdapterError::StartFailed(
                    "codex version check task failed".into(),
                ));
            }
        }
        let mut policy = StdioShutdownPolicy::default();
        if !config.probe && !env.persistent {
            policy.term_grace = Duration::from_millis(1500);
        }
        let cmd = StdioTransport::command_for(&config.binary, &config.launch_args, &env);
        let transport: Arc<dyn CodexTransport> = match StdioTransport::spawn_for_launch(cmd, policy)
        {
            Ok(mut transport) => {
                transport.set_probe_mode(config.probe);
                if !config.probe && !env.persistent {
                    transport.own_temporary_environment(env.clone());
                }
                Arc::new(transport)
            }
            Err(failure) => {
                if failure.identity_lost {
                    guard.owner = Some(LaunchProcessOwner::IdentityLost);
                    return Err(failure.error);
                }
                if let Some(process) = failure.retained {
                    // Spawn succeeded but a post-spawn configuration/thread
                    // step failed without confirmed reclamation. Keep the
                    // process owner and environment guard armed so Drop hands
                    // both to the retryable launch rollback owner.
                    guard.set_raw_process(process);
                    return Err(failure.error);
                }
                guard.cleanup_reaped().await;
                return Err(failure.error);
            }
        };
        guard.set_transport(Arc::clone(&transport));
        Self::finish_launch(config, env, transport, guard).await
    }

    /// Test seam: use a fake transport while running the same environment
    /// preparation and initialize handshake.
    pub async fn with_transport(
        config: CodexInstanceConfig,
        transport: Arc<dyn CodexTransport>,
    ) -> Result<Arc<Self>, AdapterError> {
        let worker = reserve_cleanup_worker().await?;
        let env = prepare_environment(&config).await?;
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
        let send_gate = new_send_gate();
        let interactions = Arc::new(InteractionRegistry::new_with_probe_mode(
            Arc::clone(&transport),
            Arc::clone(&send_gate),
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
        let client = Arc::new(CodexClient::new_with_send_gate(
            interaction_transport,
            config.request_timeout,
            ApprovalFailClosedPolicy::MethodNotFound,
            send_gate,
            config.probe,
        ));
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
                return Err(rollback_failed_launch(
                    &mut guard,
                    &client,
                    error.into_adapter_error(),
                )
                .await);
            }
        };
        let codex_home = result.get("codexHome").and_then(Value::as_str);
        if let Some(value) = codex_home {
            if !same_isolated_home(value, &env.codex_home) {
                return Err(rollback_failed_launch(
                    &mut guard,
                    &client,
                    AdapterError::LoginUnavailable(
                        "codex did not acknowledge the isolated CODEX_HOME".into(),
                    ),
                )
                .await);
            }
        } else {
            return Err(rollback_failed_launch(
                &mut guard,
                &client,
                AdapterError::Protocol("codex initialize omitted codexHome".into()),
            )
            .await);
        }
        if let Err(error) = client
            .send_notification("initialized", Some(json!({})))
            .await
        {
            return Err(
                rollback_failed_launch(&mut guard, &client, error.into_adapter_error()).await,
            );
        }
        let state = Arc::new(Mutex::new(AdapterState::default()));
        let interrupts = Arc::new(InterruptCoordinator::new(
            Arc::clone(&transport),
            env.session_root.clone(),
        ));
        let cleanup_gate = Arc::new(CleanupGate::new());
        let cleanup_job = Arc::new(CleanupJob::new(
            Arc::clone(&cleanup_gate),
            Arc::clone(&client),
            env.clone(),
        ));
        let cleanup = Arc::new(FailClosedScope {
            worker: guard.worker.clone(),
            probe: config.probe,
            client: Arc::clone(&client),
            state: Arc::clone(&state),
            interactions: Arc::clone(&interactions),
            interrupts: Arc::clone(&interrupts),
            lock: tokio::sync::Mutex::new(()),
            cleanup_job,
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

    /// Test-only seam for exercising the synchronous bounded cleanup waiter
    /// path through the same gate as production finish paths.
    #[doc(hidden)]
    pub fn shutdown_and_wait_bounded_for_test(&self, timeout: Duration) -> bool {
        self.cleanup.shutdown_and_wait_bounded(timeout)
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
        if self.cleanup.shutdown_started() || self.state_lock().retired {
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
        self.client.process_exited()
            || (self.cleanup.shutdown_started()
                && self
                    .cleanup
                    .cleanup_job
                    .gate
                    .status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .phase
                    != CleanupPhase::Failed)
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
                // Never block the daemon runtime on a child grace period.
                // Synchronous callers off-runtime can join the exact attempt.
                if tokio::runtime::Handle::try_current().is_ok() {
                    self.cleanup.start_background_shutdown();
                } else {
                    self.cleanup
                        .shutdown_and_wait_bounded(client::BLOCKING_STOP_WAIT);
                }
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
