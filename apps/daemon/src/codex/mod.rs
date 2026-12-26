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

use self::client::{BLOCKING_STOP_WAIT, new_send_gate};
use self::interaction::{InteractionRegistry, InteractionTransport, form_unavailable};
use self::interrupt::{
    AckFailureDecision, CleanupTrigger, InterruptCoordinator, InterruptDiagnostic, InterruptGate,
    InterruptOutcome, TransportFailureDecision, TurnDirective,
};

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::fd::AsRawFd;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use crate::adapter::{
    AdapterCapabilities, AdapterDirectoryProbe, AdapterFactory, AdapterFuture,
    AdapterLaunchRequest, AdapterPurpose, AdapterTurn, AgentAdapter, BoundedStdioProcess,
    NativeTurnHandle, ProcessLifecyclePolicy, SessionAdoptRequest, SessionCreateOutcome,
    SessionCreateRequest, TurnRequest, executable_present, validate_allowed_directory,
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
    if !ensure_recovery_driver_for_launch().await {
        return Err(AdapterError::StartFailed(
            "codex cleanup recovery could not start".into(),
        ));
    }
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

fn kill_version_group(pid: i32) {
    #[cfg(unix)]
    {
        if pid > 0 {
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
    Running(std::process::Child),
    /// The direct child was reaped by `try_wait`, but the process group and
    /// stdout reader may still hold resources (descendants that inherited
    /// stdout or the session working directory). This is not terminal cleanup.
    Output {
        pid: i32,
    },
    Reclaiming,
    Reaped,
}

struct VersionCheckShared {
    state: Mutex<VersionPhase>,
    ready: Condvar,
    cancelled: AtomicBool,
    task_done: AtomicBool,
    reader_drained: AtomicBool,
}

struct VersionStopLease<'a> {
    shared: &'a VersionCheckShared,
    pid: i32,
    child: Option<std::process::Child>,
}

impl<'a> VersionStopLease<'a> {
    fn mark_stopped(mut self) {
        self.child.take();
        let mut guard = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = if self.shared.reader_drained.load(Ordering::SeqCst) {
            VersionPhase::Reaped
        } else {
            VersionPhase::Output { pid: self.pid }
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
            *guard = VersionPhase::Running(child);
            self.shared.ready.notify_all();
        }
    }
}

impl VersionCheckShared {
    fn new() -> Self {
        Self {
            state: Mutex::new(VersionPhase::Pending),
            ready: Condvar::new(),
            cancelled: AtomicBool::new(false),
            task_done: AtomicBool::new(false),
            reader_drained: AtomicBool::new(false),
        }
    }

    fn is_reaped(&self) -> bool {
        matches!(
            &*self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            VersionPhase::Reaped
        )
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
            if matches!(*guard, VersionPhase::Output { .. }) {
                *guard = VersionPhase::Reaped;
            }
        }
        self.ready.notify_all();
    }

    fn cancel_and_stop_confirmed(&self) -> bool {
        self.cancel_and_stop_confirmed_until(None)
    }

    fn cancel_and_stop_confirmed_until(&self, deadline: Option<Instant>) -> bool {
        self.cancelled.store(true, Ordering::SeqCst);
        self.ready.notify_all();
        self.stop_confirmed_until(deadline)
    }

    fn stop_confirmed(&self) -> bool {
        self.stop_confirmed_until(None)
    }

    fn stop_confirmed_until(&self, deadline: Option<Instant>) -> bool {
        loop {
            let mut reclaim = None;
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &mut *guard {
                VersionPhase::Pending => {
                    *guard = VersionPhase::Reaped;
                    self.ready.notify_all();
                    return true;
                }
                VersionPhase::Reaped => {
                    self.ready.notify_all();
                    return true;
                }
                VersionPhase::Output { pid, .. } => {
                    // The direct child was already reaped; descendants in the
                    // same process group may still hold stdout or the session
                    // directory. Kill the whole group before releasing the
                    // launch directory to cleanup. Publication of `Reaped`
                    // still waits for the stdout reader to finish.
                    let pid = *pid;
                    drop(guard);
                    kill_version_group(pid);
                    let mut guard = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if matches!(*guard, VersionPhase::Output { .. })
                        && self.reader_drained.load(Ordering::SeqCst)
                    {
                        *guard = VersionPhase::Reaped;
                    }
                    self.ready.notify_all();
                    return true;
                }
                VersionPhase::Reclaiming => {
                    if let Some(deadline) = deadline {
                        let now = Instant::now();
                        if now >= deadline {
                            return false;
                        }
                        let wait =
                            Duration::from_millis(50).min(deadline.saturating_duration_since(now));
                        let (next, _) = self
                            .ready
                            .wait_timeout(guard, wait)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        drop(next);
                        continue;
                    }
                    let (next, _) = self
                        .ready
                        .wait_timeout(guard, Duration::from_millis(50))
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    drop(next);
                    continue;
                }
                VersionPhase::Running(_) => {
                    let previous = std::mem::replace(&mut *guard, VersionPhase::Reclaiming);
                    if let VersionPhase::Running(child) = previous {
                        reclaim = Some(child);
                    }
                }
            }
            drop(guard);
            let Some(mut child) = reclaim else {
                continue;
            };
            let pid = child.id() as i32;
            kill_version_group(pid);
            let _ = child.kill();
            let mut lease = VersionStopLease {
                shared: self,
                pid,
                child: Some(child),
            };
            let wait_result = lease
                .child
                .as_mut()
                .expect("version lease owns child")
                .wait();
            match wait_result {
                Ok(status) => {
                    let _ = status.success();
                    lease.mark_stopped();
                    return true;
                }
                Err(_) => {
                    // Dropping the lease restores `Running(child)` so a later
                    // caller can retry reaping; never delete directories yet.
                    drop(lease);
                    return false;
                }
            }
        }
    }

    fn wait_task_done(&self) {
        let _ = self.wait_task_done_until(None);
    }

    fn wait_task_done_until(&self, deadline: Option<Instant>) -> bool {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !self.task_done.load(Ordering::SeqCst) {
            let wait = if let Some(deadline) = deadline {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                Duration::from_millis(50).min(deadline.saturating_duration_since(now))
            } else {
                Duration::from_millis(50)
            };
            let (next, _) = self
                .ready
                .wait_timeout(guard, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next;
        }
        true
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
) -> Vec<u8> {
    let mut bytes = Vec::new();
    let Some(mut stdout) = stdout.take() else {
        return bytes;
    };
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
                Ok(0) => break,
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
    let _ = &mut stdout;
    bytes
}

fn verify_codex_version(
    version: &VersionCheckShared,
    config: &CodexInstanceConfig,
    env: &CodexSessionEnvironment,
) -> Result<(), AdapterError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut cmd = std::process::Command::new(&config.binary);
    cmd.arg("--version");
    configure_controlled_env(&mut cmd, &config.binary, env);
    cmd.current_dir(&env.tmp);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    let _ = crate::adapter::configure_isolated_process_group(&mut cmd);

    // Spawn while holding the lifecycle slot lock so cancellation rollback can
    // never miss the child or delete its directory before ownership is known.
    let (child_pid, stdout) = {
        let mut guard = version
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        let pid = child.id() as i32;
        let stdout = child.stdout.take();
        *guard = VersionPhase::Running(child);
        (pid, stdout)
    };
    let (output_tx, output_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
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
        pid: child_pid,
        reader: Some(reader),
        reader_cancel,
    };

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
                VersionPhase::Running(child) => match child.try_wait() {
                    Ok(Some(status)) => Step::Exited(status.success()),
                    Ok(None) => Step::Running,
                    Err(_) => Step::Failed,
                },
                VersionPhase::Pending
                | VersionPhase::Output { .. }
                | VersionPhase::Reclaiming
                | VersionPhase::Reaped => Step::Aborted,
            };
            if let Step::Exited(_) = step {
                // Direct child is reaped here, but descendants may still hold
                // stdout/session resources. Keep group cleanup pending until
                // output collection and reader join complete.
                *guard = VersionPhase::Output { pid: child_pid };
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

    let output = loop {
        if version.cancelled.load(Ordering::SeqCst) {
            return Err(AdapterError::StartFailed(
                "codex version check cancelled".into(),
            ));
        }
        match output_rx.try_recv() {
            Ok(output) => break output,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if Instant::now() >= deadline {
                    return Err(AdapterError::StartFailed(
                        "codex version output timed out".into(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return Err(AdapterError::StartFailed(
                    "codex version output was unavailable".into(),
                ));
            }
        }
    };
    drop(resources);
    if output.len() > MAX_VERSION_OUTPUT_BYTES {
        return Err(AdapterError::StartFailed(
            "codex version output exceeded the bound".into(),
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

/// Owns process-group cleanup and the cancellable stdout reader after version
/// spawn. Dropping it kills the whole process group, cancels and joins the
/// reader with a bounded poll loop, and only once both are done may an
/// already-reaped direct child transition from `Output` to `Reaped`.
struct VersionResourceGuard<'a> {
    version: &'a VersionCheckShared,
    pid: i32,
    reader: Option<std::thread::JoinHandle<()>>,
    reader_cancel: Arc<AtomicBool>,
}

impl Drop for VersionResourceGuard<'_> {
    fn drop(&mut self) {
        kill_version_group(self.pid);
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
    env: Option<CodexSessionEnvironment>,
    owner: Option<LaunchProcessOwner>,
}

enum LaunchProcessOwner {
    Version(Arc<VersionCheckShared>),
    Transport(Arc<dyn CodexTransport>),
    RawStdio(Arc<BoundedStdioProcess>),
}

#[derive(Clone)]
enum RollbackProcess {
    Version(Arc<VersionCheckShared>),
    Transport(Arc<dyn CodexTransport>),
    RawStdio(Arc<BoundedStdioProcess>),
}

/// Bounded stop budget for a single Tokio blocking-worker fallback attempt.
/// Covers both graceful shutdown waits (including when background shutdown /
/// stop scheduling failed) and force Condvar waits when another stop task is
/// pending, so a blocking worker never stalls runtime shutdown indefinitely.
const BLOCKING_FALLBACK_STOP_BUDGET: Duration = Duration::from_millis(650);

impl RollbackProcess {
    fn stop_confirmed(&self) -> bool {
        match self {
            Self::Version(version) => {
                let stopped = version.cancel_and_stop_confirmed();
                if stopped {
                    version.wait_task_done();
                }
                stopped
            }
            Self::Transport(transport) => transport.stop_blocking_confirmed(),
            Self::RawStdio(process) => process.force_kill_blocking_checked().is_reclaimed(),
        }
    }

    fn stop_confirmed_until(&self, deadline: Instant) -> bool {
        match self {
            Self::Version(version) => {
                let stopped = version.cancel_and_stop_confirmed_until(Some(deadline));
                if stopped {
                    version.wait_task_done_until(Some(deadline))
                } else {
                    false
                }
            }
            Self::Transport(transport) => transport.stop_blocking_confirmed_until(deadline),
            Self::RawStdio(process) => process.force_kill_blocking_checked().is_reclaimed(),
        }
    }
}

struct RollbackJobState {
    running: bool,
    driver_active: bool,
    completed: bool,
    process_confirmed: bool,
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
    process: Option<RollbackProcess>,
    state: Mutex<RollbackJobState>,
    not_before: Mutex<Instant>,
}

impl LaunchRollbackJob {
    fn new(env: Option<CodexSessionEnvironment>, process: Option<RollbackProcess>) -> Self {
        Self {
            env,
            process,
            state: Mutex::new(RollbackJobState {
                running: false,
                driver_active: false,
                completed: false,
                process_confirmed: false,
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

    fn try_once(&self) -> bool {
        self.try_attempt(true, None)
    }

    /// Bounded blocking-worker fallback: only confirm process stop/reap within
    /// `deadline`. The session directory cleanup (which can wait on another
    /// session's global ownership lock) is always handed to the independent
    /// rollback executor.
    fn try_process_once_bounded(&self, deadline: Instant) -> bool {
        self.try_attempt(false, Some(deadline))
    }

    fn try_attempt(
        &self,
        allow_directory_cleanup: bool,
        process_deadline: Option<Instant>,
    ) -> bool {
        let process_already_confirmed = {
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
            state.process_confirmed
        };
        let _run_guard = RollbackRunGuard { state: &self.state };
        // Protect execution exceptions: a panicking stop/reap or filesystem
        // step must release `running` and retain the job for a later attempt.
        let confirmed = if process_already_confirmed {
            true
        } else {
            let confirmed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.process
                    .as_ref()
                    .is_none_or(|process| match process_deadline {
                        Some(deadline) => process.stop_confirmed_until(deadline),
                        None => process.stop_confirmed(),
                    })
            }))
            .unwrap_or(false);
            if confirmed {
                self.state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .process_confirmed = true;
            }
            confirmed
        };
        if !confirmed {
            return false;
        }
        if !allow_directory_cleanup {
            return false;
        }
        let done = match &self.env {
            Some(env) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                env.cleanup_on_failure_status().is_done()
            }))
            .unwrap_or(false),
            None => true,
        };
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
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.try_once()));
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
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        job.try_process_once_bounded(deadline)
    }));
    if !matches!(result, Ok(true)) && !job.is_completed() {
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
    let job = Arc::new(LaunchRollbackJob::new(
        Some(env),
        process.map(|owner| match owner {
            LaunchProcessOwner::Version(version) => RollbackProcess::Version(version),
            LaunchProcessOwner::Transport(transport) => RollbackProcess::Transport(transport),
            LaunchProcessOwner::RawStdio(process) => RollbackProcess::RawStdio(process),
        }),
    ));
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

fn recovery_driver_loop() {
    loop {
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

/// Run one cleanup attempt off the Tokio worker and retain retry
/// responsibility if deletion fails. Used by launch failure paths that already
/// confirmed process reclamation and can await the first cleanup result.
async fn cleanup_reaped_env_async(env: CodexSessionEnvironment) -> bool {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let thread_env = env.clone();
    let spawned = std::thread::Builder::new()
        .name("clowder-codex-failed-launch-cleanup".to_owned())
        .spawn(move || {
            let first = thread_env.cleanup_on_failure_status().is_done();
            let _ = tx.send(first);
            if first {
                return;
            }
            let mut delay = Duration::from_millis(20);
            loop {
                if thread_env.cleanup_on_failure_status().is_done() {
                    break;
                }
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(200));
            }
        });
    if spawned.is_err() {
        submit_launch_rollback(env, None);
        return false;
    }
    rx.await.unwrap_or(false)
}

impl SessionLaunchGuard {
    fn new(env: &CodexSessionEnvironment) -> Self {
        Self {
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
        let owner = self.owner.take();
        // Process first, directory second, off the caller's thread: cancellation
        // on a Tokio worker only hands off rollback responsibility and never
        // waits for process stop/reap or another session's filesystem cleanup.
        submit_launch_rollback(env, owner);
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

    fn complete(mut self) {
        self.armed = false;
        self.gate.complete(self.generation);
    }

    fn fail(mut self) {
        self.armed = false;
        self.gate.fail(self.generation);
    }
}

impl Drop for CleanupFinishGuard {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            self.gate.fail(self.generation);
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

    fn is_completed(&self) -> bool {
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .phase
            == CleanupPhase::Completed
    }

    fn is_driver_active(&self) -> bool {
        self.driver_active.load(Ordering::SeqCst)
    }

    fn try_claim_driver(self: &Arc<Self>) -> Option<Arc<CleanupDriverRegistration>> {
        if self.is_completed() {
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
            CleanupPhase::Completed | CleanupPhase::Running => None,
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

    fn complete(&self, generation: u64) {
        {
            let mut status = self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if status.phase == CleanupPhase::Running && status.generation == generation {
                status.phase = CleanupPhase::Completed;
                status.requested = false;
                status.directory_pending = false;
            }
        }
        self.wake_all();
    }

    fn fail(&self, generation: u64) {
        {
            let mut status = self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if status.phase == CleanupPhase::Running && status.generation == generation {
                status.phase = CleanupPhase::Failed;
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
                CleanupPhase::Failed => Some(false),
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
    /// Only waiting for an executor that has not yet started is bounded.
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
                        CleanupPhase::Completed | CleanupPhase::Failed => (false, false, true),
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
            if started {
                notified.await;
            } else {
                let now = Instant::now();
                if now >= start_deadline {
                    return false;
                }
                let remaining = start_deadline.saturating_duration_since(now);
                if tokio::time::timeout(remaining, notified).await.is_err() {
                    return false;
                }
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
            if status.phase == CleanupPhase::Completed {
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
        .retain(|job| !job.gate.is_completed());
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

fn stop_cleanup_process(client: &Arc<CodexClient>, mode: CleanupMode) -> bool {
    match mode {
        CleanupMode::Force => client.stop_and_finalize_blocking(),
        CleanupMode::Graceful => match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime.block_on(async move { client.shutdown_confirmed().await }),
            Err(_) => client.stop_and_finalize_blocking(),
        },
    }
}

/// Bounded process-stop stage used by the single-shot Tokio blocking fallback
/// (`run_cleanup_driver_once`). Covers both graceful async shutdown waits (for
/// example when background shutdown/stop scheduling all failed) and force
/// Condvar waits on an already-`Stopping` transport. If the budget expires
/// without confirmed reclamation, the fallback cancels its wait, returns
/// `false`, releases the driver token, and leaves ownership with the durable
/// cleanup job / pending stop slot for the independent recovery executor.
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
                match outcome {
                    Ok(confirmed) => confirmed,
                    Err(_) => {
                        // Budget expired while waiting for a stop executor
                        // that has not completed/started: do not stall drop of
                        // this ephemeral runtime on any queued blocking task.
                        runtime.shutdown_background();
                        false
                    }
                }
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
    let confirmed = stop_cleanup_process(&client, mode);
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
    let mut delay = Duration::from_millis(150);
    let mut first_delay = if allow_handoff {
        Duration::ZERO
    } else {
        Duration::from_millis(150)
    };
    let mut handoff_allowed = allow_handoff;
    loop {
        if job.gate.is_completed() {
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
                if job.gate.is_completed() {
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
        if job.gate.is_completed() {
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
    let _token = token;
    if job.gate.is_completed() {
        return;
    }
    let Some(generation) = job.gate.begin_attempt() else {
        return;
    };
    let mode = job.next_mode();
    let deadline = Instant::now() + BLOCKING_FALLBACK_STOP_BUDGET;
    let completion = CleanupFinishGuard::new(Arc::clone(&job.gate), generation);
    let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let confirmed = stop_cleanup_process_bounded(&job.client, mode, deadline);
        if !confirmed {
            completion.fail();
            return;
        }
        completion.mark_reclaimed();
        completion.handoff_directory();
    }));
    let _ = attempt;
}

/// Start the single cleanup driver if no driver is active. If the dedicated
/// thread cannot be created, submit a best-effort finite Tokio blocking task
/// (which may only queue) and rely on the durable pending job plus production
/// recovery driver to start a dedicated thread once thread creation succeeds.
fn start_cleanup_driver(job: Arc<CleanupJob>) {
    if job.gate.is_completed() || job.gate.is_driver_active() {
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

struct FailClosedScope {
    client: Arc<CodexClient>,
    state: Arc<Mutex<AdapterState>>,
    interactions: Arc<InteractionRegistry>,
    interrupts: Arc<InterruptCoordinator>,
    lock: tokio::sync::Mutex<()>,
    cleanup_job: Arc<CleanupJob>,
}

impl FailClosedScope {
    fn state_lock(&self) -> std::sync::MutexGuard<'_, AdapterState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mark_retired(&self) {
        self.interrupts.mark_retired();
        self.interactions.clear_all();
        let mut state = self.state_lock();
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

    fn request_cleanup_driver(&self, mode: CleanupMode) -> CleanupWaitTarget {
        self.cleanup_job.record_requested_mode(mode);
        // Determine the exact target generation before any executor can start.
        let target = self.cleanup_job.gate.request_driver();
        if matches!(target, CleanupWaitTarget::Completed) {
            return target;
        }
        register_cleanup_job(Arc::clone(&self.cleanup_job));
        let recovery_ready = ensure_recovery_driver();
        start_cleanup_driver(Arc::clone(&self.cleanup_job));
        if !recovery_ready {
            // The per-job dedicated cleanup thread is itself an independent
            // executor with a retry loop. If even the global recovery thread
            // could not start, keep its retry task registered so a queued
            // blocking process-stage handoff always has a future driver.
            let _ = schedule_recovery_retry();
        }
        target
    }

    pub(super) async fn shutdown_and_cleanup(&self) {
        const CLEANUP_ASYNC_WAIT_BOUND: Duration = Duration::from_secs(3);
        // After process reclamation is confirmed, give a healthy directory
        // deletion a short grace to finish; a blocked cross-session ownership
        // lock must not trap the async caller (the driver retains the job).
        const CLEANUP_ASYNC_DIRECTORY_GRACE: Duration = Duration::from_millis(500);
        let deadline = Instant::now() + CLEANUP_ASYNC_WAIT_BOUND;
        let target = {
            let _guard = self.lock.lock().await;
            self.mark_retired();
            // Publish the stop state immediately, then hand the actual
            // stop/wait/reap/directory cleanup to the durable cleanup driver.
            // Do not hold the serialization lock across the wait.
            self.client.publish_stop();
            self.request_cleanup_driver(CleanupMode::Graceful)
        };
        match target {
            CleanupWaitTarget::Completed => {}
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

    /// Cancellation/Drop path: synchronously publish the stop state and start
    /// the durable cleanup driver without blocking the calling thread. The job
    /// retains client/environment ownership until confirmed cleanup completes.
    pub(super) fn shutdown_nonblocking(&self) {
        self.mark_retired();
        self.client.publish_stop();
        let _ = self.request_cleanup_driver(CleanupMode::Force);
    }

    /// Synchronous finish path: bounded wait for the cleanup attempt. The
    /// budget starts at entry before any driver launch/fallback work; on
    /// expiry the durable driver keeps ownership and removes the directory
    /// only after confirmed reclamation.
    pub(super) fn shutdown_and_wait_bounded(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        self.mark_retired();
        self.client.publish_stop();
        let target = self.request_cleanup_driver(CleanupMode::Force);
        match target {
            CleanupWaitTarget::Completed => true,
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
            self.cleanup.shutdown_nonblocking();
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
        // Direct drop without shutdown must publish stop immediately and let
        // the dedicated executor stop/reap the child before deleting the
        // controlled session directory; never block a Tokio worker.
        self.cleanup.shutdown_nonblocking();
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
    env: &CodexSessionEnvironment,
    error: AdapterError,
) -> AdapterError {
    if client.shutdown_confirmed().await {
        guard.disarm();
        let _ = cleanup_reaped_env_async(env.clone()).await;
    }
    error
}

impl CodexAdapter {
    /// Launch the real app-server binary in an isolated environment and
    /// complete `initialize` / `initialized`.
    pub async fn launch(config: CodexInstanceConfig) -> Result<Arc<Self>, AdapterError> {
        let env = prepare_environment(&config).await?;
        let mut guard = SessionLaunchGuard::new(&env);
        let version = Arc::new(VersionCheckShared::new());
        guard.set_version(Arc::clone(&version));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let thread_version = Arc::clone(&version);
        let version_config = config.clone();
        let version_env = env.clone();
        let spawned = std::thread::Builder::new()
            .name("clowder-vcheck".to_owned())
            .spawn(move || {
                let _done = VersionTaskGuard {
                    version: Arc::clone(&thread_version),
                };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    verify_codex_version(&thread_version, &version_config, &version_env)
                }))
                .unwrap_or_else(|_| {
                    Err(AdapterError::StartFailed(
                        "codex version check task failed".into(),
                    ))
                });
                let _ = tx.send(result);
            });
        if spawned.is_err() {
            guard.disarm();
            let _ = cleanup_reaped_env_async(env.clone()).await;
            return Err(AdapterError::StartFailed(
                "codex version check could not start".into(),
            ));
        }
        match rx.await {
            Ok(Ok(())) => {
                guard.clear_version();
            }
            Ok(Err(error)) => {
                if version.is_reaped() {
                    guard.clear_version();
                    guard.disarm();
                    let _ = cleanup_reaped_env_async(env.clone()).await;
                }
                return Err(error);
            }
            Err(_) => {
                return Err(AdapterError::StartFailed(
                    "codex version check task failed".into(),
                ));
            }
        }
        let cmd = StdioTransport::command_for(&config.binary, &config.launch_args, &env);
        let transport: Arc<dyn CodexTransport> = match StdioTransport::spawn_for_launch(cmd) {
            Ok(transport) => Arc::new(transport),
            Err(failure) => {
                if let Some(process) = failure.retained {
                    // Spawn succeeded but a post-spawn configuration/thread
                    // step failed without confirmed reclamation. Keep the
                    // process owner and environment guard armed so Drop hands
                    // both to the retryable launch rollback owner.
                    guard.set_raw_process(process);
                    return Err(failure.error);
                }
                guard.disarm();
                let _ = cleanup_reaped_env_async(env.clone()).await;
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
        let env = prepare_environment(&config).await?;
        let mut guard = SessionLaunchGuard::new(&env);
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
        let interactions = Arc::new(InteractionRegistry::with_gate(
            Arc::clone(&transport),
            Arc::clone(&send_gate),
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
                    &env,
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
                    &env,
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
                &env,
                AdapterError::Protocol("codex initialize omitted codexHome".into()),
            )
            .await);
        }
        if let Err(error) = client
            .send_notification("initialized", Some(json!({})))
            .await
        {
            return Err(rollback_failed_launch(
                &mut guard,
                &client,
                &env,
                error.into_adapter_error(),
            )
            .await);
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
            client: Arc::clone(&client),
            state: Arc::clone(&state),
            interactions: Arc::clone(&interactions),
            interrupts: Arc::clone(&interrupts),
            lock: tokio::sync::Mutex::new(()),
            cleanup_job,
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
        match self.interrupts.begin_ack_failure_cleanup(
            generation,
            native_session_id,
            turn_handle,
            trigger,
        ) {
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
        // Retirement is an adapter-policy state; process_exited reports only
        // the backing child process's observed exit/reap contract.
        self.client.process_exited()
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
            self.interactions.begin_turn(native_session_id);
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
            let result = match self.client.request_result("turn/start", Some(wire)).await {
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
            if let Err(error) = self.interactions.bind_turn(native_session_id, &turn_id) {
                return Err(self.client_failure(error, true).await);
            }
            let interrupt_generation = match self.interrupts.bind_turn(native_session_id, &turn_id)
            {
                Ok(generation) => generation,
                Err(error) => return Err(error),
            };
            let public_session_id = format!("codex-session-{}", short_hash(native_session_id));
            let turn_deadline = Instant::now() + self.config.turn_timeout;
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
                turn_deadline,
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
                .reply_permission(native_session_id, request_id, decision, message)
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
    turn_deadline: Instant,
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

    fn emit_pending_permissions(&mut self) -> bool {
        let pending = self
            .interactions
            .pending_for_turn(&self.native_session_id, &self.native_turn_id);
        let mut emitted = false;
        for request in pending {
            if self.emitted_permissions.insert(request.id.clone()) {
                self.pending_events
                    .push_back(AdapterEvent::PermissionAsked(request));
                emitted = true;
            }
        }
        emitted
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
                // Synchronous bounded wait covers ChatService outer timeouts
                // that call finish(None) after publishing incomplete. If the
                // budget expires, the cleanup executor keeps awaiting the real
                // reap and removes the directory only afterwards.
                let _ = self.cleanup.shutdown_and_wait_bounded(BLOCKING_STOP_WAIT);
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
            self.cleanup.shutdown_nonblocking();
        } else if self.terminal.is_some() {
            self.cleanup.clear_active_turn(&self.native_turn_id);
        }
    }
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
                if let Some(event) = self.pending_events.pop_front() {
                    return Ok(Some(event));
                }
                self.emit_pending_permissions();
                if let Some(event) = self.pending_events.pop_front() {
                    return Ok(Some(event));
                }
                if self.terminal.is_some() || self.cleaned_up {
                    return Ok(None);
                }
                let directive = self.interrupt_coordinator.turn_directive(
                    self.interrupt_generation,
                    &self.native_session_id,
                    &self.native_turn_id,
                );
                let wait_at = match directive {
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
                        continue;
                    }
                    TurnDirective::Settled(outcome) => {
                        self.apply_interrupt_outcome(outcome);
                        continue;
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
                                continue;
                            }
                            None => {
                                return Err(self.cleanup_fail_closed("codex turn timed out").await);
                            }
                        }
                    }
                    TurnDirective::Wait(deadline) => deadline,
                    TurnDirective::Continue => None,
                };
                let now = Instant::now();
                let remaining_turn = self.turn_deadline.saturating_duration_since(now);
                if remaining_turn.is_zero() {
                    match self.interrupt_coordinator.begin_turn_timeout_cleanup(
                        self.interrupt_generation,
                        &self.native_session_id,
                        &self.native_turn_id,
                    ) {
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
                            continue;
                        }
                        TransportFailureDecision::WaitCleanup => continue,
                        TransportFailureDecision::NotInterruptRequested => {
                            return Err(self.cleanup_fail_closed("codex turn timed out").await);
                        }
                    }
                }
                let remaining = match wait_at {
                    Some(deadline) => {
                        let until = deadline.saturating_duration_since(now);
                        if until.is_zero() {
                            // Post-ACK deadline reached; let the directive run cleaning.
                            continue;
                        }
                        remaining_turn.min(until)
                    }
                    None => remaining_turn,
                };
                let notifications_open = !self.notifications_closed;
                tokio::select! {
                    _ = tokio::time::sleep(remaining) => {
                        // Re-evaluate post-ACK/turn deadlines on the next loop.
                    }
                    frame = self.notifications.recv(), if notifications_open => match frame {
                        Ok(frame) => self.process_notification(frame),
                        Err(broadcast::error::RecvError::Closed) => {
                            match self.interrupt_coordinator.begin_transport_failure_cleanup(
                                self.interrupt_generation,
                                &self.native_session_id,
                                &self.native_turn_id,
                            ) {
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
                            match self.interrupt_coordinator.begin_transport_failure_cleanup(
                                self.interrupt_generation,
                                &self.native_session_id,
                                &self.native_turn_id,
                            ) {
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
