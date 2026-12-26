//! Bounded JSON-RPC stdio client for the Codex app-server.
//!
//! One reader thread converts NDJSON stdout frames into a dispatcher task that
//! binds responses by request id, broadcasts notifications, and answers every
//! server→client request fail-closed. Unknown response ids are ignored without
//! changing adapter state. Stderr is drained and discarded by
//! `BoundedStdioProcess` and never enters errors or logs.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::adapter::{
    BoundedFrameReader, BoundedStdioProcess, MAX_STDIO_RPC_FRAME_BYTES, StdioShutdownPolicy,
    StdioWriteErrorKind, StdioWritePolicy,
};

use super::types::{
    ApprovalFailClosedPolicy, CodexClientError, CodexSessionEnvironment, CodexTransport,
    MAX_INCOMING_FRAMES,
};

const NOTIFICATION_CHANNEL_CAPACITY: usize = 256;
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Anchor the timer before queueing or writing so both consume the wait
/// budget. A paused Tokio clock may have advanced independently of std time.
pub(super) fn rpc_wait_deadline(deadline: Instant) -> tokio::time::Instant {
    tokio::time::Instant::now() + deadline.saturating_duration_since(Instant::now())
}

#[derive(Debug)]
struct PendingResponse {
    deadline: Instant,
    tx: Mutex<Option<oneshot::Sender<Result<Value, CodexClientError>>>>,
}

impl PendingResponse {
    fn complete(&self, result: Result<Value, CodexClientError>) {
        if let Some(tx) = self
            .tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = tx.send(result);
        }
    }
}

/// Removes one in-flight RPC entry from the client pending table on every
/// exit path, including cancellation/drop of the awaiting future. Without
/// this guard a dropped `request()` future (e.g. a cancelled target probe)
/// would leave a zombie pending entry until process shutdown.
struct PendingRequestGuard {
    state: Arc<ClientState>,
    id: u64,
    pending: Arc<PendingResponse>,
    armed: bool,
}

impl PendingRequestGuard {
    fn new(state: Arc<ClientState>, id: u64, pending: Arc<PendingResponse>) -> Self {
        Self {
            state,
            id,
            pending,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn remove_with(&mut self, error: CodexClientError) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let removed = self
            .state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
        if removed.is_some() {
            self.pending.complete(Err(error));
        }
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        self.remove_with(CodexClientError::Closed);
    }
}

struct ClientState {
    request_timeout: Duration,
    transport: Arc<dyn CodexTransport>,
    pending: Mutex<HashMap<u64, Arc<PendingResponse>>>,
    next_id: AtomicU64,
    notifications: Mutex<Option<broadcast::Sender<Value>>>,
    closed: Mutex<Option<CodexClientError>>,
    reader_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    dispatcher: Mutex<Option<tokio::task::JoinHandle<()>>>,
    shutdown_lock: tokio::sync::Mutex<()>,
    ignored_responses: AtomicU64,
    server_requests_seen: AtomicU64,
    shutdown_done: AtomicBool,
    shutdown_requested: AtomicBool,
    overflowed: AtomicBool,
    probe_mode: AtomicBool,
}

/// Authenticated, id-bound Codex app-server client.
pub struct CodexClient {
    state: Arc<ClientState>,
    request_timeout: Duration,
}

impl std::fmt::Debug for CodexClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexClient")
            .field("exited", &self.process_exited())
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl Drop for CodexClient {
    fn drop(&mut self) {
        // Direct Drop must never block the single-threaded Daemon runtime on
        // an in-flight shutdown grace window. Any abandoned client (a
        // cancelled launch or adapter drop) hands its bounded stop to a
        // dedicated cleanup thread.
        if self.state.shutdown_done.load(Ordering::SeqCst) {
            return;
        }
        self.state.shutdown_requested.store(true, Ordering::SeqCst);
        let state = Arc::clone(&self.state);
        // The adapter retains the client through worker shutdown. Only
        // standalone clients can reach this fallback. Stdio stop uses
        // immediate termination, without the graceful wait.
        if std::thread::Builder::new()
            .name("clowder-codex-client-drop".to_owned())
            .spawn(move || shutdown_state_blocking(&state))
            .is_err()
        {
            shutdown_state_blocking(&self.state);
        }
    }
}

impl CodexClient {
    /// Start the reader/dispatcher pair. Must be called from a Tokio runtime.
    pub fn new(
        transport: Arc<dyn CodexTransport>,
        request_timeout: Duration,
        server_request_policy: ApprovalFailClosedPolicy,
    ) -> Self {
        Self::new_with_probe_mode(transport, request_timeout, server_request_policy, false)
    }

    pub fn new_with_probe_mode(
        transport: Arc<dyn CodexTransport>,
        request_timeout: Duration,
        server_request_policy: ApprovalFailClosedPolicy,
        probe_mode: bool,
    ) -> Self {
        let (notifications, _) = broadcast::channel(NOTIFICATION_CHANNEL_CAPACITY);
        let (raw_tx, raw_rx) =
            mpsc::channel::<Result<Value, CodexClientError>>(MAX_INCOMING_FRAMES);
        let state = Arc::new(ClientState {
            request_timeout,
            transport,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            notifications: Mutex::new(Some(notifications)),
            closed: Mutex::new(None),
            reader_thread: Mutex::new(None),
            dispatcher: Mutex::new(None),
            shutdown_lock: tokio::sync::Mutex::new(()),
            ignored_responses: AtomicU64::new(0),
            server_requests_seen: AtomicU64::new(0),
            shutdown_done: AtomicBool::new(false),
            shutdown_requested: AtomicBool::new(false),
            overflowed: AtomicBool::new(false),
            probe_mode: AtomicBool::new(probe_mode),
        });

        let reader_state = Arc::clone(&state);
        let reader = std::thread::Builder::new()
            .name(format!(
                "clv-r-{}",
                state.transport.pid().unwrap_or_default()
            ))
            .spawn(move || {
                loop {
                    match reader_state.transport.recv() {
                        Ok(Some(frame)) => match raw_tx.try_send(Ok(frame)) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                // Bounded queue saturated: stop the transport and
                                // let the dispatcher fail closed as Overflow.
                                reader_state.overflowed.store(true, Ordering::SeqCst);
                                reader_state.transport.stop_blocking();
                                break;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        },
                        Ok(None) => {
                            let _ = raw_tx.try_send(Err(CodexClientError::Closed));
                            break;
                        }
                        Err(error) => {
                            let _ = raw_tx.try_send(Err(error));
                            break;
                        }
                    }
                }
            })
            .ok();
        if let Some(handle) = reader {
            *state
                .reader_thread
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
        }

        let dispatcher_state = Arc::clone(&state);
        let dispatcher = tokio::spawn(async move {
            dispatcher_loop(dispatcher_state, raw_rx, server_request_policy).await;
        });
        *state
            .dispatcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(dispatcher);

        Self {
            state,
            request_timeout,
        }
    }

    pub fn process_exited(&self) -> bool {
        self.state.shutdown_requested.load(Ordering::SeqCst)
            || self.state.shutdown_done.load(Ordering::SeqCst)
            || self.state.transport.is_exited()
    }

    pub(crate) fn mark_shutdown_requested(&self) {
        self.state.shutdown_requested.store(true, Ordering::SeqCst);
    }

    pub fn pid(&self) -> Option<u32> {
        self.state.transport.pid()
    }

    pub fn subscribe_notifications(&self) -> broadcast::Receiver<Value> {
        let guard = self
            .state
            .notifications
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_ref() {
            Some(sender) => sender.subscribe(),
            None => {
                let (sender, receiver) = broadcast::channel(1);
                drop(sender);
                receiver
            }
        }
    }

    /// Number of commands used strictly for sanitized tests/diagnostics.
    pub fn ignored_responses(&self) -> u64 {
        self.state.ignored_responses.load(Ordering::SeqCst)
    }

    /// Current number of pending RPC entries. Exposed for deterministic
    /// cancellation cleanup tests; must return to zero after cancels.
    pub fn pending_len(&self) -> usize {
        self.state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub fn server_requests_seen(&self) -> u64 {
        self.state.server_requests_seen.load(Ordering::SeqCst)
    }

    pub async fn send_notification(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<(), CodexClientError> {
        if let Some(error) = *self
            .state
            .closed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            return Err(error);
        }
        let mut frame = json!({"jsonrpc": "2.0", "method": method});
        if let Some(params) = params {
            frame["params"] = params;
        }
        let deadline = Instant::now() + self.request_timeout;
        self.state
            .transport
            .send_with_policy_deadline(frame, self.write_policy(), Some(deadline))
            .await
    }

    fn write_policy(&self) -> StdioWritePolicy {
        if self.state.probe_mode.load(Ordering::SeqCst) {
            StdioWritePolicy::Probe
        } else {
            StdioWritePolicy::Chat
        }
    }

    /// Send one request and return the raw response frame (with `result` or
    /// `error`) after id binding. Callers must not copy raw frames into public
    /// events or logs.
    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, CodexClientError> {
        let deadline = Instant::now() + self.request_timeout;
        self.request_until(method, params, deadline).await
    }

    /// Send one request with an absolute deadline covering queue wait, pipe
    /// write and response wait.
    pub(crate) async fn request_until(
        &self,
        method: &str,
        params: Option<Value>,
        deadline: Instant,
    ) -> Result<Value, CodexClientError> {
        let deadline = deadline.min(Instant::now() + self.request_timeout);
        let wait_until = rpc_wait_deadline(deadline);
        let id = self.state.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        let pending = Arc::new(PendingResponse {
            deadline,
            tx: Mutex::new(Some(tx)),
        });
        {
            // Check closed and enqueue atomically with close_all, so a closed
            // connection fails immediately instead of writing a request that
            // waits for the full timeout.
            let closed = self
                .state
                .closed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(error) = *closed {
                return Err(error);
            }
            if self.state.overflowed.load(Ordering::SeqCst) {
                return Err(CodexClientError::Overflow);
            }
            self.state
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(id, Arc::clone(&pending));
        }
        let mut guard = PendingRequestGuard::new(Arc::clone(&self.state), id, Arc::clone(&pending));
        let mut frame = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            frame["params"] = params;
        }
        if Instant::now() >= deadline {
            guard.remove_with(CodexClientError::Timeout);
            return Err(CodexClientError::Timeout);
        }
        let send_result = self
            .state
            .transport
            .send_with_policy_deadline(frame, self.write_policy(), Some(deadline))
            .await;
        if let Err(error) = send_result {
            guard.remove_with(error);
            return Err(error);
        }
        match tokio::time::timeout_at(wait_until, rx).await {
            Ok(Ok(result)) => {
                guard.disarm();
                result
            }
            Ok(Err(_)) => {
                guard.disarm();
                Err(self.closed_reason())
            }
            Err(_) => {
                guard.remove_with(CodexClientError::Timeout);
                Err(CodexClientError::Timeout)
            }
        }
    }

    /// Send one request and return `result`, folding any JSON-RPC error into a
    /// sanitized protocol failure (raw upstream message is never propagated).
    pub async fn request_result(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, CodexClientError> {
        let deadline = Instant::now() + self.request_timeout;
        self.request_result_until(method, params, deadline).await
    }

    pub(crate) async fn request_result_until(
        &self,
        method: &str,
        params: Option<Value>,
        deadline: Instant,
    ) -> Result<Value, CodexClientError> {
        let frame = self.request_until(method, params, deadline).await?;
        if frame.get("error").is_some() {
            return Err(CodexClientError::Protocol);
        }
        frame
            .get("result")
            .cloned()
            .ok_or(CodexClientError::Protocol)
    }

    fn closed_reason(&self) -> CodexClientError {
        self.state
            .closed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .unwrap_or(CodexClientError::Closed)
    }

    /// Bounded shutdown: the transport performs EOF → SIGTERM → SIGKILL with
    /// deadlines, then pending requests fail closed. `shutdown_done` is only
    /// set after transport shutdown, close_all and dispatcher abort complete,
    /// so a cancelled call is completed by the next caller.
    pub async fn shutdown(&self) {
        self.state.shutdown_requested.store(true, Ordering::SeqCst);
        let _guard = self.state.shutdown_lock.lock().await;
        if self.state.shutdown_done.load(Ordering::SeqCst) {
            return;
        }
        let transport = Arc::clone(&self.state.transport);
        transport.shutdown().await;
        close_all(&self.state, CodexClientError::Closed);
        let dispatcher = self
            .state
            .dispatcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(dispatcher) = dispatcher {
            dispatcher.abort();
        }
        let reader = self
            .state
            .reader_thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(reader) = reader {
            let until = Instant::now() + SHUTDOWN_JOIN_TIMEOUT;
            while !reader.is_finished() && Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if reader.is_finished() {
                let _ = reader.join();
            }
        }
        self.state.shutdown_done.store(true, Ordering::SeqCst);
    }

    /// Synchronous bounded shutdown for Drop/cancellation/finish paths. The
    /// transport stops and reaps the process before `close_all` wakes pending
    /// requests and before callers remove the session directory.
    pub fn shutdown_blocking(&self) {
        shutdown_state_blocking(&self.state);
    }
}

fn shutdown_state_blocking(state: &Arc<ClientState>) {
    state.shutdown_requested.store(true, Ordering::SeqCst);
    state.transport.stop_blocking();
    close_all(state, CodexClientError::Closed);
    let dispatcher = state
        .dispatcher
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(dispatcher) = dispatcher {
        dispatcher.abort();
    }
    let reader = state
        .reader_thread
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    drop(reader);
    state.shutdown_done.store(true, Ordering::SeqCst);
}

fn close_all(state: &Arc<ClientState>, error: CodexClientError) {
    let mut closed = state
        .closed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if closed.is_none() {
        *closed = Some(error);
    }
    // Dropping the broadcast sender closes active turn notification streams.
    let sender = state
        .notifications
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    drop(sender);
    let pending = {
        let mut pending = state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *pending)
    };
    for entry in pending.values() {
        entry.complete(Err(error));
    }
}

fn fail_closed_server_request(frame: &Value, policy: ApprovalFailClosedPolicy) -> Value {
    let id = frame.get("id").cloned().unwrap_or(Value::Null);
    let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
    let decline_allowed = matches!(
        method,
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
    );
    match policy {
        ApprovalFailClosedPolicy::Decline if decline_allowed => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"decision": "decline"}
        }),
        ApprovalFailClosedPolicy::Decline | ApprovalFailClosedPolicy::MethodNotFound => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": "Method not found: unsupported server request"
            }
        }),
    }
}

async fn close_connection(state: &Arc<ClientState>, error: CodexClientError) {
    close_all(state, error);
    // A reader stopped by shutdown is not a second termination request.
    if state.shutdown_requested.load(Ordering::Acquire) {
        return;
    }
    let transport = Arc::clone(&state.transport);
    let _ = tokio::task::spawn_blocking(move || transport.stop_blocking()).await;
}

async fn dispatcher_loop(
    state: Arc<ClientState>,
    mut rx: mpsc::Receiver<Result<Value, CodexClientError>>,
    server_request_policy: ApprovalFailClosedPolicy,
) {
    while let Some(next) = rx.recv().await {
        if state.overflowed.load(Ordering::SeqCst) {
            close_connection(&state, CodexClientError::Overflow).await;
            return;
        }
        let frame = match next {
            Ok(frame) => frame,
            Err(error) => {
                close_connection(&state, error).await;
                return;
            }
        };
        let Some(object) = frame.as_object() else {
            close_connection(&state, CodexClientError::Malformed).await;
            return;
        };
        let has_method = object.get("method").is_some();
        let has_id = object.get("id").is_some();
        if has_method && has_id {
            state.server_requests_seen.fetch_add(1, Ordering::SeqCst);
            let response = fail_closed_server_request(&frame, server_request_policy);
            let policy = if state.probe_mode.load(Ordering::SeqCst) {
                StdioWritePolicy::Probe
            } else {
                StdioWritePolicy::Chat
            };
            let deadline = state
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .map(|p| p.deadline)
                .min()
                .unwrap_or_else(|| Instant::now() + state.request_timeout);
            if state
                .transport
                .send_with_policy_deadline(response, policy, Some(deadline))
                .await
                .is_err()
            {
                close_connection(&state, CodexClientError::WriteFailed).await;
                return;
            }
            continue;
        }
        if has_method {
            let sender = state
                .notifications
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(sender) = sender {
                let _ = sender.send(frame);
            }
            continue;
        }
        let Some(id) = object.get("id").and_then(Value::as_u64) else {
            close_connection(&state, CodexClientError::Malformed).await;
            return;
        };
        let pending = state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id);
        match pending {
            Some(pending) => pending.complete(Ok(frame)),
            None => {
                // Unknown/unsolicited response: ignore without state change.
                state.ignored_responses.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    let error = if state.overflowed.load(Ordering::SeqCst) {
        CodexClientError::Overflow
    } else {
        CodexClientError::Closed
    };
    close_connection(&state, error).await;
}

/// Real bounded stdio transport for `codex app-server --stdio`.
pub struct StdioTransport {
    process: Arc<BoundedStdioProcess>,
    stop_reader: Arc<AtomicBool>,
    reader: Mutex<BoundedFrameReader>,
    probe_mode: AtomicBool,
}

impl std::fmt::Debug for StdioTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioTransport")
            .field("pid", &self.pid())
            .finish()
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.stop_blocking();
    }
}

impl StdioTransport {
    /// Spawn the Codex app-server under the controlled environment produced by
    /// `CodexSessionEnvironment`. The caller constructs `cmd` with `env_clear`
    /// and only allowlisted/controlled values.
    pub fn spawn(
        cmd: Command,
        policy: StdioShutdownPolicy,
    ) -> Result<Self, crate::opencode::AdapterError> {
        let process = Arc::new(BoundedStdioProcess::spawn(cmd, policy)?);
        let stdout = process.take_stdout().ok_or_else(|| {
            crate::opencode::AdapterError::StartFailed("codex stdout pipe unavailable".into())
        })?;
        let stop_reader = Arc::new(AtomicBool::new(false));
        Ok(Self {
            process,
            reader: Mutex::new(
                BoundedFrameReader::new(stdout, MAX_STDIO_RPC_FRAME_BYTES)
                    .with_stop(stop_reader.clone()),
            ),
            stop_reader,
            probe_mode: AtomicBool::new(false),
        })
    }

    pub(super) fn own_temporary_environment(&self, env: CodexSessionEnvironment) {
        self.process
            .before_reap(move || env.cleanup_after_shutdown());
    }

    pub fn set_probe_mode(&mut self, probe_mode: bool) {
        self.probe_mode.store(probe_mode, Ordering::SeqCst);
    }

    pub fn command_for(
        binary: &Path,
        launch_args: &[String],
        env: &CodexSessionEnvironment,
    ) -> Command {
        let mut cmd = Command::new(binary);
        cmd.args(["app-server", "--stdio"]);
        cmd.args(launch_args.iter().map(String::as_str));
        configure_controlled_env(&mut cmd, binary, env);
        cmd.current_dir(&env.tmp);
        cmd
    }

    fn frame_bytes(frame: Value) -> Result<Vec<u8>, CodexClientError> {
        let mut bytes = serde_json::to_vec(&frame).map_err(|_| CodexClientError::Malformed)?;
        bytes.push(b'\n');
        if bytes.len() > MAX_STDIO_RPC_FRAME_BYTES {
            return Err(CodexClientError::Malformed);
        }
        Ok(bytes)
    }

    fn write_frame(
        &self,
        frame: Value,
        cancelled: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), CodexClientError> {
        let bytes = Self::frame_bytes(frame)?;
        let process = &self.process;
        if self.probe_mode.load(Ordering::SeqCst) {
            process
                .write_stdin_bounded(&bytes, Duration::from_millis(250), cancelled)
                .map_err(|_| CodexClientError::WriteFailed)
        } else {
            process
                .write_stdin(&bytes)
                .map_err(|_| CodexClientError::WriteFailed)
        }
    }

    async fn write_frame_async(
        &self,
        frame: Value,
        policy: StdioWritePolicy,
        deadline: Option<Instant>,
    ) -> Result<(), CodexClientError> {
        let bytes = Self::frame_bytes(frame)?;
        let process = &self.process;
        process
            .write_async_until(bytes, policy, deadline)
            .await
            .map_err(|error| match error.kind() {
                StdioWriteErrorKind::Closed | StdioWriteErrorKind::CancelledBeforeWrite => {
                    CodexClientError::Closed
                }
                StdioWriteErrorKind::TimedOut
                | StdioWriteErrorKind::WriteFailed
                | StdioWriteErrorKind::CancelledAfterPartial => CodexClientError::WriteFailed,
            })
    }
}

impl CodexTransport for StdioTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        self.write_frame(frame, &cancelled)
    }

    fn send_until(&self, frame: Value, deadline: Instant) -> Result<(), CodexClientError> {
        if self.probe_mode.load(Ordering::SeqCst) {
            return self.send(frame);
        }
        self.process
            .write_stdin_until(&Self::frame_bytes(frame)?, deadline)
            .map_err(|_| CodexClientError::WriteFailed)
    }

    fn send_cancellable(
        &self,
        frame: Value,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<(), CodexClientError> {
        self.write_frame(frame, cancelled)
    }

    fn send_with_policy<'a>(
        &'a self,
        frame: Value,
        policy: StdioWritePolicy,
    ) -> crate::adapter::AdapterFuture<'a, Result<(), CodexClientError>> {
        self.send_with_policy_deadline(
            frame,
            policy,
            Some(Instant::now() + Duration::from_secs(30)),
        )
    }

    fn send_with_policy_deadline<'a>(
        &'a self,
        frame: Value,
        policy: StdioWritePolicy,
        deadline: Option<Instant>,
    ) -> crate::adapter::AdapterFuture<'a, Result<(), CodexClientError>> {
        Box::pin(async move { self.write_frame_async(frame, policy, deadline).await })
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        let mut reader = self
            .reader
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match reader.next_json() {
            Ok(frame) => Ok(frame),
            Err(_) => Err(CodexClientError::Malformed),
        }
    }

    fn is_exited(&self) -> bool {
        self.process.has_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.process.pid()
    }

    fn shutdown<'a>(&'a self) -> crate::adapter::AdapterFuture<'a, ()> {
        Box::pin(async move {
            self.stop_reader.store(true, Ordering::Release);
            // The writer actor owns shutdown even if this await is dropped.
            self.process.shutdown().await;
        })
    }

    fn stop_blocking(&self) {
        self.stop_reader.store(true, Ordering::Release);
        self.process.terminate_now();
    }
}

const INHERITED_PROXY_NAMES: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

/// Explicit controlled environment: never inherit host HOME, credentials or
/// unrelated variables. Proxy names are inherited by name only so real turns
/// can reach the configured network; their values are never logged.
pub fn configure_controlled_env(cmd: &mut Command, binary: &Path, env: &CodexSessionEnvironment) {
    cmd.env_clear();
    cmd.env("HOME", &env.home);
    cmd.env("CODEX_HOME", &env.codex_home);
    cmd.env("TMPDIR", &env.tmp);
    cmd.env("XDG_CONFIG_HOME", env.home.join(".config"));
    cmd.env("XDG_CACHE_HOME", env.home.join(".cache"));
    cmd.env("XDG_DATA_HOME", env.home.join(".local/share"));
    cmd.env("XDG_STATE_HOME", env.home.join(".local/state"));
    cmd.env("LANG", "C.UTF-8");
    let mut path = std::ffi::OsString::new();
    if let Some(parent) = binary.parent() {
        path.push(parent);
        path.push(":");
    }
    path.push("/usr/local/bin:/usr/bin:/bin");
    cmd.env("PATH", path);
    for name in INHERITED_PROXY_NAMES {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    #[tokio::test]
    async fn turn_start_keeps_short_request_timeout_under_long_turn_deadline() {
        let (transport, handle) = crate::codex::fake_transport::FakeTransport::new();
        let client = CodexClient::new(
            transport,
            Duration::from_millis(100),
            ApprovalFailClosedPolicy::MethodNotFound,
        );
        let start = Instant::now();
        let result = client
            .request_result_until("turn/start", None, start + Duration::from_secs(2))
            .await;
        assert!(matches!(result, Err(CodexClientError::Timeout)));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "request timeout lost: {:?}",
            start.elapsed()
        );
        assert_eq!(handle.sent_frames().len(), 1);
        assert_eq!(client.pending_len(), 0);
        client.shutdown().await;
    }
}
