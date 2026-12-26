//! Bounded JSON-RPC stdio client for the Codex app-server.
//!
//! One reader thread converts NDJSON stdout frames into a dispatcher task that
//! binds responses by request id, broadcasts notifications, and answers every
//! server→client request fail-closed. Unknown response ids are ignored without
//! changing adapter state. Stderr is drained and discarded by
//! `BoundedStdioProcess` and never enters errors or logs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

use crate::adapter::{
    BoundedFrameReader, BoundedStdioProcess, MAX_STDIO_RPC_FRAME_BYTES, ReclaimStatus,
    StdioShutdownPolicy, StdioWriteErrorKind, StdioWritePolicy,
};

use super::types::{
    ApprovalFailClosedPolicy, CodexClientError, CodexSessionEnvironment, CodexTransport,
    MAX_INCOMING_FRAMES,
};

const NOTIFICATION_CHANNEL_CAPACITY: usize = 256;
/// Bounded wait used by synchronous finish paths for an in-progress cleanup
/// executor. Exhausting the budget never marks shutdown/reclamation complete;
/// the dedicated cleanup executor keeps waiting for the real reap and removes
/// the session directory only afterwards.
pub(super) const BLOCKING_STOP_WAIT: Duration = Duration::from_secs(3);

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

struct PendingRegistration {
    state: Arc<ClientState>,
    id: u64,
    pending: Arc<PendingResponse>,
    registered: bool,
}

impl PendingRegistration {
    fn new(state: Arc<ClientState>, id: u64, pending: Arc<PendingResponse>) -> Self {
        Self {
            state,
            id,
            pending,
            registered: false,
        }
    }

    fn arm(&mut self) {
        self.registered = true;
    }

    fn rollback(&mut self, error: CodexClientError) {
        if self.registered {
            self.state
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.id);
            self.pending.complete(Err(error));
            self.registered = false;
        }
    }
}

impl Drop for PendingRegistration {
    fn drop(&mut self) {
        if self.registered {
            self.state
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.id);
            self.pending.complete(Err(CodexClientError::Closed));
            self.registered = false;
        }
    }
}

struct ClientState {
    shutdown_requested: AtomicBool,
    probe_mode: bool,
    transport: Arc<dyn CodexTransport>,
    request_timeout: Duration,
    pending: Mutex<HashMap<u64, Arc<PendingResponse>>>,
    next_id: AtomicU64,
    notifications: Mutex<Option<broadcast::Sender<Value>>>,
    closed: Mutex<Option<CodexClientError>>,
    send_gate: Arc<SendGate>,
    reader_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    dispatcher: Mutex<Option<tokio::task::JoinHandle<()>>>,
    shutdown_lock: tokio::sync::Mutex<()>,
    ignored_responses: AtomicU64,
    server_requests_seen: AtomicU64,
    shutdown_done: AtomicBool,
    identity_lost: AtomicBool,
    overflowed: AtomicBool,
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
        // Cancellation/drop path: publish the stop state immediately and hand
        // the potentially blocking stop/reap to the shared stop scheduler so
        // dropping on a Tokio worker or without a runtime never waits for
        // process exit or another stop task.
        close_all(&self.state, CodexClientError::Closed);
        if self.state.shutdown_done.load(Ordering::SeqCst)
            || self.state.identity_lost.load(Ordering::SeqCst)
        {
            return;
        }
        let state = Arc::clone(&self.state);
        schedule_blocking_stop_task(move || {
            run_client_drop_stop(state);
        });
    }
}

impl CodexClient {
    /// Start the reader/dispatcher pair. Must be called from a Tokio runtime.
    /// If both independent executors are unavailable, reject the connection
    /// and synchronously stop the supplied transport. Use `try_new` to get
    /// ownership back without invoking the transport on the calling thread.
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
        match Self::try_start(
            transport,
            request_timeout,
            server_request_policy,
            probe_mode,
        ) {
            Ok(client) => client,
            Err(transport) => {
                // The legacy constructor cannot return ownership. Reject the
                // connection before starting its reader or dispatcher.
                let state =
                    Self::unstarted(transport, request_timeout, new_send_gate(), probe_mode);
                close_all(&state, CodexClientError::Closed);
                // No executor exists to retry a conditional stop. Require
                // the transport's synchronous stop-and-reap contract here.
                if !state.transport.identity_lost() {
                    state.transport.stop_blocking();
                }
                if state.transport.identity_lost() {
                    state.identity_lost.store(true, Ordering::SeqCst);
                } else {
                    finalize_shutdown_state(&state);
                }
                Self {
                    state,
                    request_timeout,
                }
            }
        }
    }

    /// Return the untouched transport outside a Tokio runtime or if neither
    /// independent executor can start. A retry future on the caller runtime is not a durable owner.
    pub fn try_new(
        transport: Arc<dyn CodexTransport>,
        request_timeout: Duration,
        server_request_policy: ApprovalFailClosedPolicy,
    ) -> Result<Self, Arc<dyn CodexTransport>> {
        Self::try_start(transport, request_timeout, server_request_policy, false)
    }

    fn try_start(
        transport: Arc<dyn CodexTransport>,
        request_timeout: Duration,
        server_request_policy: ApprovalFailClosedPolicy,
        probe_mode: bool,
    ) -> Result<Self, Arc<dyn CodexTransport>> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(transport);
        }
        crate::adapter::register_orphan_fallback_hook(
            retry_pending_stop_tasks_when_recovery_absent,
        );
        if !super::ensure_recovery_driver() && !crate::adapter::ensure_orphan_recovery_driver() {
            return Err(transport);
        }
        Ok(Self::new_with_send_gate(
            transport,
            request_timeout,
            server_request_policy,
            new_send_gate(),
            probe_mode,
        ))
    }

    fn unstarted(
        transport: Arc<dyn CodexTransport>,
        request_timeout: Duration,
        send_gate: Arc<SendGate>,
        probe_mode: bool,
    ) -> Arc<ClientState> {
        let (notifications, _) = broadcast::channel(NOTIFICATION_CHANNEL_CAPACITY);
        Arc::new(ClientState {
            shutdown_requested: AtomicBool::new(false),
            probe_mode,
            transport,
            request_timeout,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            notifications: Mutex::new(Some(notifications)),
            closed: Mutex::new(None),
            send_gate,
            reader_thread: Mutex::new(None),
            dispatcher: Mutex::new(None),
            shutdown_lock: tokio::sync::Mutex::new(()),
            ignored_responses: AtomicU64::new(0),
            server_requests_seen: AtomicU64::new(0),
            shutdown_done: AtomicBool::new(false),
            identity_lost: AtomicBool::new(false),
            overflowed: AtomicBool::new(false),
        })
    }

    /// Shared-boundary constructor used by the adapter so every production send
    /// entry (client requests/notifications and direct approval responses)
    /// observes the same connection send gate.
    pub(super) fn new_with_send_gate(
        transport: Arc<dyn CodexTransport>,
        request_timeout: Duration,
        server_request_policy: ApprovalFailClosedPolicy,
        send_gate: Arc<SendGate>,
        probe_mode: bool,
    ) -> Self {
        let (raw_tx, raw_rx) =
            mpsc::channel::<Result<Value, CodexClientError>>(MAX_INCOMING_FRAMES);
        let state = Self::unstarted(transport, request_timeout, send_gate, probe_mode);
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

    pub(super) fn identity_lost(&self) -> bool {
        self.state.identity_lost.load(Ordering::SeqCst)
    }

    pub fn process_exited(&self) -> bool {
        self.state.transport.is_exited()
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

    pub fn server_requests_seen(&self) -> u64 {
        self.state.server_requests_seen.load(Ordering::SeqCst)
    }

    /// Number of pending request registrations; diagnostic for cancellation
    /// and timeout cleanup tests.
    #[doc(hidden)]
    pub fn pending_request_count(&self) -> usize {
        self.pending_len()
    }

    pub fn pending_len(&self) -> usize {
        self.state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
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
        let transport = Arc::clone(&self.state.transport);
        let deadline = Instant::now() + self.request_timeout;
        send_transport_blocking(
            transport,
            frame,
            deadline,
            Arc::clone(&self.state.send_gate),
            self.state.probe_mode,
        )
        .await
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
        let mut pending_guard =
            PendingRegistration::new(Arc::clone(&self.state), id, Arc::clone(&pending));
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
            pending_guard.arm();
        }
        let mut frame = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            frame["params"] = params;
        }
        let transport = Arc::clone(&self.state.transport);
        if let Err(error) = send_transport_blocking(
            transport,
            frame,
            deadline,
            Arc::clone(&self.state.send_gate),
            self.state.probe_mode,
        )
        .await
        {
            pending_guard.rollback(error);
            return Err(error);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let outcome = if remaining.is_zero() {
            None
        } else {
            tokio::time::timeout_at(wait_until, rx).await.ok()
        };
        match outcome {
            Some(Ok(result)) => result,
            Some(Err(_)) => Err(self.closed_reason()),
            None => {
                pending_guard.rollback(CodexClientError::Timeout);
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
    /// set after transport shutdown confirmed stop/reap, close_all and
    /// dispatcher abort complete, so a cancelled or failed call is completed
    /// by the next caller.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_confirmed().await;
    }

    pub(super) async fn shutdown_confirmed(&self) -> bool {
        let _guard = self.state.shutdown_lock.lock().await;
        if self.state.shutdown_done.load(Ordering::SeqCst) {
            return true;
        }
        if self.identity_lost() {
            return false;
        }
        let transport = Arc::clone(&self.state.transport);
        let confirmed = transport.shutdown_confirmed().await;
        self.record_stop(confirmed)
    }

    /// Publish the connection stop state synchronously without waiting for the
    /// actual process stop/reap. Closes the send gate, fails pending requests
    /// and closes notification streams so no new work can enter the transport.
    pub(super) fn publish_stop(&self) {
        // Stop ownership has transferred to the adapter. A reader EOF
        // during reap must not enqueue a second blocking stop on Tokio.
        self.state.shutdown_requested.store(true, Ordering::Release);
        close_all(&self.state, CodexClientError::Closed);
    }

    /// Only called on independent cleanup/reap threads. The transport
    /// deadline bounds contention with another stop, not a kernel wait.
    pub(super) fn stop_and_finalize_blocking_until(&self, deadline: Instant) -> bool {
        if self.identity_lost() {
            return false;
        }
        self.record_stop(self.state.transport.stop_blocking_confirmed_until(deadline))
    }

    pub fn shutdown_blocking(&self) {
        self.publish_stop();
        stop_and_finalize_state(&self.state);
    }
    fn record_stop(&self, confirmed: bool) -> bool {
        if confirmed {
            finalize_shutdown_state(&self.state);
        } else {
            if self.state.transport.identity_lost() {
                self.state.identity_lost.store(true, Ordering::SeqCst);
            }
            close_all(&self.state, CodexClientError::Closed);
        }
        confirmed
    }
}

fn finalize_shutdown_state(state: &Arc<ClientState>) {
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

fn stop_and_finalize_state(state: &Arc<ClientState>) -> bool {
    // Trait contract: the confirmed stop only returns true after the child is
    // stopped and reaped, so `shutdown_done` and any following directory
    // cleanup are ordered after confirmed process termination.
    let confirmed = state.transport.stop_blocking_confirmed();
    if confirmed {
        finalize_shutdown_state(state);
    } else {
        close_all(state, CodexClientError::Closed);
    }
    confirmed
}

fn close_all(state: &Arc<ClientState>, error: CodexClientError) {
    let mut closed = state
        .closed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if closed.is_none() {
        *closed = Some(error);
    }
    let reason = closed.unwrap_or(error);
    // Close the send permission gate under the same connection state lock so
    // no queued send can pass begin_write after close_all publishes the reason.
    state.send_gate.close(reason);
    drop(closed);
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
        entry.complete(Err(reason));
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

struct SendState {
    cancelled: bool,
    writing: bool,
}

struct SendGateState {
    closed: Option<CodexClientError>,
    active: Vec<Weak<SendControl>>,
    stop_scheduled: bool,
}

pub(super) struct SendGate {
    state: Mutex<SendGateState>,
    /// Serializes connection close/cancellation against the final single
    /// nonblocking stdin write syscall. Never held while waiting for pipe
    /// writability; only the immediate decision+syscall section takes it.
    write_commit: crate::adapter::StdioWriteGate,
    closed_flag: AtomicBool,
}

pub(super) fn new_send_gate() -> Arc<SendGate> {
    Arc::new(SendGate::new())
}

impl SendGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(SendGateState {
                closed: None,
                active: Vec::new(),
                stop_scheduled: false,
            }),
            write_commit: Arc::new(Mutex::new(false)),
            closed_flag: AtomicBool::new(false),
        }
    }

    fn begin(&self, control: &Arc<SendControl>) -> Result<(), CodexClientError> {
        let mut gate = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(error) = gate.closed {
            return Err(error);
        }
        let mut state = control
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.cancelled {
            return Err(CodexClientError::Closed);
        }
        if Instant::now() >= control.deadline {
            state.cancelled = true;
            control.cancelled_flag.store(true, Ordering::Release);
            return Err(CodexClientError::Timeout);
        }
        state.writing = true;
        gate.active.push(Arc::downgrade(control));
        Ok(())
    }

    fn finish(&self, control: &Arc<SendControl>) {
        {
            let mut state = control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.writing = false;
        }
        let mut gate = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        gate.active.retain(|weak| {
            weak.upgrade()
                .is_some_and(|active| !Arc::ptr_eq(&active, control))
        });
    }

    /// Claim the single connection-stop schedule for this gate. Multiple
    /// cancelled sends on the same connection must not spawn duplicate stop
    /// workers.
    fn claim_stop_schedule(&self) -> bool {
        let mut gate = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if gate.stop_scheduled {
            false
        } else {
            gate.stop_scheduled = true;
            true
        }
    }

    fn close(&self, error: CodexClientError) {
        // Hold the write-commit lock across publishing closed state and
        // cancelling every active control. A concurrent writer either finished
        // its single nonblocking syscall before this lock (linearized before
        // cancel returns) or observes the closed/cancelled state before it can
        // start another syscall.
        let mut commit = self
            .write_commit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *commit = true;
        self.closed_flag.store(true, Ordering::SeqCst);
        let active = {
            let mut gate = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if gate.closed.is_none() {
                gate.closed = Some(error);
            }
            std::mem::take(&mut gate.active)
        };
        for weak in active {
            if let Some(control) = weak.upgrade() {
                let mut state = control
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.cancelled = true;
                control.cancelled_flag.store(true, Ordering::Release);
            }
        }
    }
}

struct SendControl {
    state: Mutex<SendState>,
    cancelled_flag: AtomicBool,
    deadline: Instant,
    gate: Arc<SendGate>,
    transport: Arc<dyn CodexTransport>,
}

impl SendControl {
    fn is_cancelled(&self) -> bool {
        self.cancelled_flag.load(Ordering::Acquire)
    }

    fn failure_reason(&self) -> Option<CodexClientError> {
        {
            let gate = self
                .gate
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(error) = gate.closed {
                return Some(error);
            }
        }
        if Instant::now() >= self.deadline {
            return Some(CodexClientError::Timeout);
        }
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.cancelled.then_some(CodexClientError::Closed)
    }

    fn write_ordered(
        &self,
        stdin: &mut std::process::ChildStdin,
        bytes: &[u8],
    ) -> std::io::Result<usize> {
        // Only one nonblocking write syscall is covered by the commit lock;
        // a full pipe is waited on outside this section by the adapter write
        // loop, so cancellation never waits for POLLOUT.
        let _commit = self
            .gate
            .write_commit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let gate_closed = self
            .gate
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed
            .is_some();
        if self.is_cancelled() || self.gate.closed_flag.load(Ordering::SeqCst) || gate_closed {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "stdin write cancelled",
            ));
        }
        // Final absolute-deadline decision inside the commit lock: a sender
        // that passed the outer pre-lock check can be delayed behind
        // write_commit/gate.state or descheduled past its deadline. It must
        // not issue another syscall after expiry.
        if Instant::now() >= self.deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "stdin write deadline elapsed",
            ));
        }
        std::io::Write::write(stdin, bytes)
    }

    fn cancel(self: &Arc<Self>) {
        // Do not hold control.state while acquiring the shared gate: keep the
        // existing lock order gate -> control.state everywhere.
        let poison_connection = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.cancelled {
                state.cancelled = true;
                self.cancelled_flag.store(true, Ordering::Release);
            }
            // An in-flight write means the stream can contain a partial or
            // cancelled frame, so the whole connection must stop accepting
            // send permission synchronously before cancel returns. A queued
            // send that never obtained the permit only cancels itself and
            // leaves the healthy transport usable.
            state.writing
        };
        if !poison_connection {
            return;
        }
        // Synchronously close the shared send gate so another sender cannot
        // acquire permission while the stop worker is still pending.
        self.gate.close(CodexClientError::Closed);
        let schedule_stop = self.gate.claim_stop_schedule();
        if schedule_stop {
            // Publish cancellation immediately, then move the potentially
            // blocking stop/reap into an independent blocking thread so the
            // Tokio worker never waits on stdin locks or process exit.
            schedule_blocking_stop(Arc::clone(&self.transport));
        }
    }
}

/// Durable stop task slot: multiple dispatch attempts (dedicated thread, Tokio
/// blocking submission, recovery drain) all race through the mutex, so the
/// stop operation is executed at most once even when a submission panics after
/// queueing. Stop implementations themselves also remain idempotent.
struct StopSlot {
    task: Mutex<Option<Box<dyn FnOnce() + Send + 'static>>>,
    not_before: Option<Instant>,
}

impl StopSlot {
    fn new<F>(task: F, not_before: Option<Instant>) -> Arc<Self>
    where
        F: FnOnce() + Send + 'static,
    {
        Arc::new(Self {
            task: Mutex::new(Some(Box::new(task))),
            not_before,
        })
    }

    fn is_done(&self) -> bool {
        self.task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_none()
    }

    fn is_due(&self) -> bool {
        self.not_before.is_none_or(|when| Instant::now() >= when)
    }
}

fn pending_stop_slots() -> &'static Mutex<std::collections::VecDeque<Arc<StopSlot>>> {
    static QUEUE: std::sync::OnceLock<Mutex<std::collections::VecDeque<Arc<StopSlot>>>> =
        std::sync::OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(std::collections::VecDeque::new()))
}

fn prune_pending_stop_slots() {
    pending_stop_slots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|slot| !slot.is_done());
}

fn run_stop_slot(slot: Arc<StopSlot>) {
    let task = slot
        .task
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(task) = task {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
    }
    prune_pending_stop_slots();
}

fn spawn_stop_task_thread(slot: &Arc<StopSlot>, name: &str) -> bool {
    let worker = Arc::clone(slot);
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || run_stop_slot(worker))
        .is_ok()
}

fn submit_stop_task_blocking(slot: &Arc<StopSlot>) -> bool {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let worker = Arc::clone(slot);
    let submitted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(handle.spawn_blocking(move || run_stop_slot(worker)));
    }));
    submitted.is_ok()
}

/// Schedule an already-constructed `StopSlot`. Returns `true` when an executor
/// (dedicated thread, Tokio blocking submission, or running `clw-recovery`
/// driver) has accepted responsibility for the slot.
fn schedule_existing_stop_slot_checked(slot: Arc<StopSlot>) -> bool {
    if slot.is_done() {
        return true;
    }
    pending_stop_slots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push_back(Arc::clone(&slot));
    if spawn_stop_task_thread(&slot, "clowder-codex-stop") {
        return true;
    }
    if submit_stop_task_blocking(&slot) {
        return true;
    }
    let recovery_ready = super::ensure_recovery_driver();
    if !recovery_ready {
        let _ = super::schedule_recovery_retry();
    }
    recovery_ready
}

fn schedule_existing_stop_slot(slot: Arc<StopSlot>) {
    let _ = schedule_existing_stop_slot_checked(slot);
}

/// Schedule a potentially blocking stop operation without ever executing it
/// synchronously on the caller (Tokio worker or destructor). A dedicated
/// thread is preferred; a Tokio blocking submission is the next attempt; if
/// both fail (including submission panic after queueing), the durable slot is
/// drained by the independent recovery executor once thread resources recover.
fn schedule_blocking_stop_task<F>(task: F)
where
    F: FnOnce() + Send + 'static,
{
    schedule_existing_stop_slot(StopSlot::new(task, None));
}

fn schedule_delayed_stop_task<F>(delay: Duration, task: F)
where
    F: FnOnce() + Send + 'static,
{
    let slot = StopSlot::new(task, Some(Instant::now() + delay));
    pending_stop_slots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push_back(slot);
    if !super::ensure_recovery_driver() {
        let _ = super::schedule_recovery_retry();
    }
}

fn run_client_drop_stop(state: Arc<ClientState>) {
    if state.transport.identity_lost() || stop_and_finalize_state(&state) {
        return;
    }
    if !state.transport.identity_lost() && !state.transport.is_exited() {
        schedule_delayed_stop_task(Duration::from_millis(50), move || {
            run_client_drop_stop(state);
        });
    }
}

/// Called by the production recovery driver; retries due pending stop slots
/// and prunes completed ones so queued closures do not retain state forever.
pub(super) fn retry_pending_stop_tasks() {
    prune_pending_stop_slots();
    let slots: Vec<Arc<StopSlot>> = pending_stop_slots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter(|slot| !slot.is_done() && slot.is_due())
        .cloned()
        .collect();
    for slot in slots {
        if !spawn_stop_task_thread(&slot, "clowder-codex-stop") {
            break;
        }
    }
}

/// Fallback invoked from `clowder-stdio-orphan` ONLY when `clw-recovery` has
/// not been established, ensuring standalone `StdioTransport`/`CodexClient`
/// stop slots still converge without interfering with `clw-recovery`-managed
/// adapter sessions.
fn retry_pending_stop_tasks_when_recovery_absent() {
    if super::is_recovery_driver_started() {
        return;
    }
    retry_pending_stop_tasks();
}

fn schedule_blocking_stop(transport: Arc<dyn CodexTransport>) {
    schedule_blocking_stop_task(move || transport.stop_blocking());
}

struct SendAttempt {
    control: Arc<SendControl>,
    armed: bool,
}

impl SendAttempt {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SendAttempt {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            self.control.cancel();
        }
    }
}

thread_local! {
    static ACTIVE_SEND_CONTROL: RefCell<Option<Arc<SendControl>>> = const { RefCell::new(None) };
}

struct SendContextGuard {
    previous: Option<Arc<SendControl>>,
}

impl SendContextGuard {
    fn enter(control: Arc<SendControl>) -> Self {
        let previous = ACTIVE_SEND_CONTROL.with(|slot| slot.borrow_mut().replace(control));
        Self { previous }
    }
}

impl Drop for SendContextGuard {
    fn drop(&mut self) {
        ACTIVE_SEND_CONTROL.with(|slot| {
            *slot.borrow_mut() = self.previous.take();
        });
    }
}

fn active_send_control() -> Option<Arc<SendControl>> {
    ACTIVE_SEND_CONTROL.with(|slot| slot.borrow().clone())
}

/// Synchronous send path for production entries that cannot await a Tokio
/// task (approval responses answered by `InteractionRegistry`). It enters the
/// same shared send gate and thread-local send context as async client sends,
/// so a closed/cancelled connection rejects the frame before transport and an
/// in-flight write observes the same cancellation predicate and absolute
/// deadline.
pub(super) fn send_direct_blocking(
    transport: Arc<dyn CodexTransport>,
    frame: Value,
    deadline: Instant,
    gate: Arc<SendGate>,
) -> Result<(), CodexClientError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(CodexClientError::Timeout);
    }
    let control = Arc::new(SendControl {
        state: Mutex::new(SendState {
            cancelled: false,
            writing: false,
        }),
        cancelled_flag: AtomicBool::new(false),
        deadline,
        gate,
        transport,
    });
    control.gate.begin(&control)?;
    let mut attempt = SendAttempt {
        control: Arc::clone(&control),
        armed: true,
    };
    let _context = SendContextGuard::enter(Arc::clone(&control));
    let result = control.transport.send_until(frame, deadline);
    control.gate.finish(&control);
    attempt.disarm();
    result
}

tokio::task_local! {
    // Propagate the admission gate through transport wrappers to queued jobs.
    static PROBE_GATE: crate::adapter::StdioWriteGate;
}

pub(super) async fn send_transport_blocking(
    transport: Arc<dyn CodexTransport>,
    frame: Value,
    deadline: Instant,
    gate: Arc<SendGate>,
    probe_mode: bool,
) -> Result<(), CodexClientError> {
    if probe_mode {
        if gate.closed_flag.load(Ordering::Acquire) {
            return Err(CodexClientError::Closed);
        }
        let deadline = deadline.min(Instant::now() + Duration::from_millis(250));
        return PROBE_GATE
            .scope(
                gate.write_commit.clone(),
                transport.send_with_policy_deadline(frame, StdioWritePolicy::Probe, Some(deadline)),
            )
            .await;
    }
    let wait_until = rpc_wait_deadline(deadline);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(CodexClientError::Timeout);
    }
    let control = Arc::new(SendControl {
        state: Mutex::new(SendState {
            cancelled: false,
            writing: false,
        }),
        cancelled_flag: AtomicBool::new(false),
        deadline,
        gate,
        transport,
    });
    let mut attempt = SendAttempt {
        control: Arc::clone(&control),
        armed: true,
    };
    // Execution permit + payload delivery: neither `frame` nor `SendControl`
    // (which strongly holds `transport`) is captured by the blocking closure.
    // Tokio queues the closure before possibly panicking while creating its
    // first worker; delivering `(control, frame)` only after submission
    // returns guarantees both zero late writes and immediate release of the
    // frame and transport references on submission failure even if the runtime
    // stays alive without ever creating a blocking worker.
    let (delivery_tx, delivery_rx) = std::sync::mpsc::channel::<(Arc<SendControl>, Value)>();
    // Tokio can panic inside `spawn_blocking` when creating the first blocking
    // worker fails (after the task may already have been queued). Catch that
    // submission panic, drop the sender/frame/control immediately so any
    // queued closure retains only a disconnected receiver, and map it to the
    // same sanitized business error.
    let submitted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tokio::task::spawn_blocking(move || {
            let Ok((closure_control, frame)) = delivery_rx.recv() else {
                return Err(CodexClientError::Closed);
            };
            // Confirm validity against connection close, cancellation and the
            // original deadline atomically before the actual transport write.
            closure_control.gate.begin(&closure_control)?;
            let _context = SendContextGuard::enter(Arc::clone(&closure_control));
            let result = tokio::runtime::Handle::current().block_on(
                closure_control.transport.send_with_policy_deadline(
                    frame,
                    StdioWritePolicy::Chat,
                    Some(closure_control.deadline),
                ),
            );
            closure_control.gate.finish(&closure_control);
            result
        })
    }));
    let task = match submitted {
        Ok(task) => {
            // Submission succeeded: delivering `(control, frame)` is the
            // linearization point after which the closure owns the payload and
            // may obtain send permission.
            let _ = delivery_tx.send((Arc::clone(&control), frame));
            task
        }
        Err(_) => {
            drop(delivery_tx);
            drop(frame);
            attempt.disarm();
            control.cancel();
            return Err(CodexClientError::Closed);
        }
    };
    match tokio::time::timeout_at(wait_until, task).await {
        Ok(Ok(result)) => {
            attempt.disarm();
            result
        }
        Ok(Err(_)) => {
            attempt.disarm();
            // A panicked send closure may have left a partial frame in the
            // stream: run cancellation cleanup before reporting closed.
            control.cancel();
            Err(CodexClientError::Closed)
        }
        Err(_) => {
            attempt.disarm();
            control.cancel();
            Err(CodexClientError::Timeout)
        }
    }
}

async fn close_connection(state: &Arc<ClientState>, error: CodexClientError) {
    close_all(state, error);
    if state.shutdown_requested.load(Ordering::Acquire) {
        return;
    }
    let transport = Arc::clone(&state.transport);
    // Share a single idempotent `StopSlot` across the first Tokio blocking
    // submission, fallback scheduling, and recovery retries so a late closure
    // drained later from the original runtime's blocking queue cannot execute
    // a duplicate stop after another executor already claimed the slot.
    let slot = StopSlot::new(move || transport.stop_blocking(), None);
    let worker = Arc::clone(&slot);
    let submitted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tokio::task::spawn_blocking(move || run_stop_slot(worker))
    }));
    match submitted {
        Ok(task) => {
            if task.await.is_err() && !slot.is_done() {
                // An aborted/cancelled blocking task before claiming the slot
                // did not run the stop; hand the same slot to the durable
                // scheduler.
                schedule_existing_stop_slot(slot);
            }
        }
        Err(_) => {
            // Worker creation failed after the queue may already have accepted
            // the task; hand the same slot to the durable scheduler so the
            // stop executes at most once across recovery and any late worker.
            schedule_existing_stop_slot(slot);
        }
    }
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
            let transport = Arc::clone(&state.transport);
            let deadline = state
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .map(|p| p.deadline)
                .min()
                .unwrap_or_else(|| Instant::now() + state.request_timeout);

            if send_transport_blocking(
                transport,
                response,
                deadline,
                Arc::clone(&state.send_gate),
                state.probe_mode,
            )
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopPhase {
    Running,
    Stopping,
    Stopped,
    Failed,
    IdentityLost,
}

struct StdioProcessState {
    process: Option<Arc<BoundedStdioProcess>>,
    phase: StopPhase,
    shutdown_task: Option<std::thread::JoinHandle<()>>,
    notify: Arc<Notify>,
}

struct StdioShared {
    stop_reader: Arc<AtomicBool>,
    state: Mutex<StdioProcessState>,
    ready: Condvar,
}

impl Drop for StdioShared {
    fn drop(&mut self) {
        // When the very last `Arc<StdioShared>` is dropped with an unconfirmed
        // child still present (for example after a standalone transport drop's
        // stop attempt hit a persistent `wait` failure), hand the retained
        // `BoundedStdioProcess` to the orphan recovery driver instead of
        // losing ownership.
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !matches!(state.phase, StopPhase::Stopped | StopPhase::IdentityLost)
            && let Some(process) = state.process.take()
        {
            crate::adapter::retain_orphaned_stdio_process(process);
        }
    }
}

fn finalize_stdio_stop_state(
    shared: &Arc<StdioShared>,
    status: ReclaimStatus,
    process: Option<Arc<BoundedStdioProcess>>,
) -> Arc<Notify> {
    shared.stop_reader.store(true, Ordering::Release);
    let mut guard = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if status.is_reclaimed() {
        guard.phase = StopPhase::Stopped;
        guard.process = None;
    } else if status.is_identity_lost() {
        // Child identity confirmed gone/reaped externally: drop the stale
        // handle so we never signal the old numeric PID again, without
        // publishing confirmed `Stopped`.
        guard.phase = StopPhase::IdentityLost;
        guard.process = None;
    } else {
        // Unconfirmed reclamation: retain ownership for a retry and never
        // publish stopped.
        guard.phase = StopPhase::Failed;
        guard.process = process;
    }
    Arc::clone(&guard.notify)
}

fn wake_stdio_stop_waiters(shared: &Arc<StdioShared>, notify: &Notify) {
    shared.ready.notify_all();
    notify.notify_waiters();
}

/// Recovery guard for the dedicated shutdown thread. If scheduling, runtime
/// creation, execution or notification panics/unwinds, restore `Failed` while
/// retaining the process and wake both Condvar and Notify waiters.
struct StdioStopThreadGuard {
    shared: Arc<StdioShared>,
    process: Option<Arc<BoundedStdioProcess>>,
    armed: bool,
}

impl StdioStopThreadGuard {
    fn complete(mut self, status: ReclaimStatus) {
        self.armed = false;
        let process = self.process.take();
        let notify = finalize_stdio_stop_state(&self.shared, status, process);
        wake_stdio_stop_waiters(&self.shared, &notify);
    }
}

impl Drop for StdioStopThreadGuard {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            let process = self.process.take();
            let notify = finalize_stdio_stop_state(&self.shared, ReclaimStatus::Failed, process);
            wake_stdio_stop_waiters(&self.shared, &notify);
        }
    }
}

/// Real bounded stdio transport for `codex app-server --stdio`.
pub struct StdioTransport {
    shared: Arc<StdioShared>,
    probe_mode: AtomicBool,
    reader: Mutex<BoundedFrameReader>,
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
        self.shared.stop_reader.store(true, Ordering::Release);
        let shared = Arc::clone(&self.shared);
        let should_spawn = {
            let guard = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            matches!(guard.phase, StopPhase::Running | StopPhase::Failed)
        };
        if !should_spawn {
            // An already-started graceful/force stop worker owns the process
            // and will mark a confirmed stop; never wait for another stop task
            // here.
            return;
        }
        let slot = StopSlot::new(
            move || {
                let _ = stop_stdio_blocking_checked(&shared);
            },
            None,
        );
        if schedule_existing_stop_slot_checked(Arc::clone(&slot)) {
            return;
        }
        // Dedicated stop thread, Tokio blocking submission, and `clw-recovery`
        // are all unavailable (e.g. standalone transport dropped on a thread
        // with no runtime while thread creation is failing). Disarm the slot
        // and hand the process directly to `clowder-stdio-orphan`, which
        // `StdioTransport::spawn` guaranteed was already started before the
        // child was created.
        if slot
            .task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .is_some()
        {
            prune_pending_stop_slots();
            let process = {
                let mut guard = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if matches!(guard.phase, StopPhase::Running | StopPhase::Failed) {
                    guard.phase = StopPhase::Failed;
                    guard.process.take()
                } else {
                    None
                }
            };
            if let Some(process) = process {
                crate::adapter::retain_orphaned_stdio_process(process);
            }
        }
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
        // Establish the independent process-level recovery thread BEFORE
        // spawning any child so mid-spawn retention or no-runtime standalone
        // drop can always converge even without a Tokio runtime or future
        // spawns.
        crate::adapter::register_orphan_fallback_hook(
            retry_pending_stop_tasks_when_recovery_absent,
        );
        if !crate::adapter::ensure_orphan_recovery_driver() {
            return Err(crate::opencode::AdapterError::StartFailed(
                "shared stdio process recovery could not start".into(),
            ));
        }
        match Self::spawn_recoverable_with(cmd, policy) {
            Ok(transport) => Ok(transport),
            Err(failure) => {
                if let Some(process) = failure.retained {
                    crate::adapter::retain_orphaned_stdio_process(process);
                }
                Err(failure.error)
            }
        }
    }

    pub(crate) fn spawn_for_launch(
        cmd: Command,
        policy: StdioShutdownPolicy,
    ) -> Result<Self, crate::adapter::StdioSpawnFailure> {
        Self::spawn_recoverable_with(cmd, policy)
    }

    fn spawn_recoverable_with(
        cmd: Command,
        policy: StdioShutdownPolicy,
    ) -> Result<Self, crate::adapter::StdioSpawnFailure> {
        let process = BoundedStdioProcess::spawn_recoverable(cmd, policy)?;
        let Some(stdout) = process.take_stdout() else {
            let error =
                crate::opencode::AdapterError::StartFailed("codex stdout pipe unavailable".into());
            let status = process.force_kill_blocking_checked();
            if status.is_reclaimed() {
                return Err(crate::adapter::StdioSpawnFailure::confirmed_for(error));
            }
            return Err(crate::adapter::StdioSpawnFailure::retained_for(
                error,
                Arc::new(process),
            ));
        };
        let process = Arc::new(process);
        let stop_reader = Arc::new(AtomicBool::new(false));
        Ok(Self {
            probe_mode: AtomicBool::new(false),
            shared: Arc::new(StdioShared {
                stop_reader: stop_reader.clone(),
                state: Mutex::new(StdioProcessState {
                    process: Some(process),
                    phase: StopPhase::Running,
                    shutdown_task: None,
                    notify: Arc::new(Notify::new()),
                }),
                ready: Condvar::new(),
            }),
            reader: Mutex::new(
                BoundedFrameReader::new(stdout, MAX_STDIO_RPC_FRAME_BYTES).with_stop(stop_reader),
            ),
        })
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

    fn spawn_background_shutdown(
        &self,
        process: Option<Arc<BoundedStdioProcess>>,
    ) -> Option<Arc<StopSlot>> {
        let shared = Arc::clone(&self.shared);
        let thread_shared = Arc::clone(&shared);
        let fallback_process = process.clone();
        // A persistent std thread (an equivalent non-cancellible boundary)
        // performs the bounded shutdown with its own current-thread runtime.
        // It keeps running even if the async caller is dropped, and it can
        // finish while a synchronous stop_blocking/current-thread runtime
        // waits for the real reap result.
        let spawned = std::thread::Builder::new()
            .name("clowder-codex-shutdown".to_owned())
            .spawn(move || {
                let guard = StdioStopThreadGuard {
                    shared: Arc::clone(&thread_shared),
                    process,
                    armed: true,
                };
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        match guard.process.as_ref() {
                            Some(process) => match tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                            {
                                Ok(runtime) => runtime.block_on(process.shutdown_with_status()).1,
                                Err(_) => process.force_kill_blocking_checked(),
                            },
                            None => ReclaimStatus::Reclaimed,
                        }
                    }));
                match outcome {
                    Ok(status) => guard.complete(status),
                    Err(_) => drop(guard),
                }
            });
        match spawned {
            Ok(handle) => {
                let mut guard = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.shutdown_task = Some(handle);
                None
            }
            Err(_) => {
                // Thread creation failed: hand the bounded force-kill to the
                // shared stop scheduler so an async shutdown on a Tokio
                // worker never blocks on process reclamation. The guard keeps
                // the retained process ownership recoverable.
                let shared = Arc::clone(&self.shared);
                let slot =
                    StopSlot::new(
                        move || {
                            let guard = StdioStopThreadGuard {
                                shared: Arc::clone(&shared),
                                process: fallback_process,
                                armed: true,
                            };
                            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                || match guard.process.as_ref() {
                                    Some(process) => process.force_kill_blocking_checked(),
                                    None => ReclaimStatus::Reclaimed,
                                },
                            ));
                            match outcome {
                                Ok(status) => guard.complete(status),
                                Err(_) => drop(guard),
                            }
                        },
                        None,
                    );
                schedule_existing_stop_slot(Arc::clone(&slot));
                Some(slot)
            }
        }
    }

    async fn shutdown_confirmed_inner(&self) -> bool {
        // A standalone transport can still be draining replies during its
        // EOF grace. Do not synthesize a peer EOF before the stop completes.
        if self.probe_mode.load(Ordering::Acquire) {
            self.shared.stop_reader.store(true, Ordering::Release);
        }
        let mut waiting_for_attempt = false;
        let mut fallback: Option<Arc<StopSlot>> = None;
        loop {
            let notify = {
                let mut guard = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match guard.phase {
                    StopPhase::Stopped => return true,
                    StopPhase::IdentityLost => return false,
                    StopPhase::Failed if waiting_for_attempt => return false,
                    StopPhase::Stopping => {
                        waiting_for_attempt = true;
                        Arc::clone(&guard.notify)
                    }
                    StopPhase::Running | StopPhase::Failed => {
                        // A fresh call may retry a previously failed attempt;
                        // exhausted ownership is retained in `guard.process`.
                        guard.phase = StopPhase::Stopping;
                        let process = guard.process.take();
                        let notify = Arc::clone(&guard.notify);
                        drop(guard);
                        fallback = self.spawn_background_shutdown(process);
                        waiting_for_attempt = true;
                        notify
                    }
                }
            };
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let guard = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match guard.phase {
                    StopPhase::Stopped => return true,
                    StopPhase::Failed | StopPhase::IdentityLost => return false,
                    StopPhase::Running | StopPhase::Stopping => {}
                }
            }
            if let Some(slot) = fallback.take() {
                // A submitted stop may still be queued on a runtime without
                // workers. Leave it registered and release the waiter if no
                // executor has claimed it within the fallback budget.
                if tokio::time::timeout(super::BLOCKING_FALLBACK_STOP_BUDGET, &mut notified)
                    .await
                    .is_err()
                    && !slot.is_done()
                {
                    return false;
                }
            } else {
                notified.await;
            }
        }
    }
}

impl StdioTransport {
    fn running_process(&self) -> Result<Arc<BoundedStdioProcess>, CodexClientError> {
        let guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.phase != StopPhase::Running {
            return Err(CodexClientError::Closed);
        }
        guard.process.clone().ok_or(CodexClientError::Closed)
    }
    pub(super) fn own_temporary_environment(&self, env: CodexSessionEnvironment) {
        if let Ok(process) = self.running_process() {
            process.before_reap(move || env.detach_temporary_root());
        }
    }
    pub fn set_probe_mode(&mut self, probe_mode: bool) {
        self.probe_mode.store(probe_mode, Ordering::SeqCst);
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
        let process = self.running_process()?;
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
        let process = self.running_process()?;
        process
            .write_async_guarded(
                bytes,
                policy,
                deadline,
                PROBE_GATE.try_with(Arc::clone).ok(),
            )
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
        self.send_until(
            frame,
            Instant::now() + crate::adapter::DEFAULT_STDIN_WRITE_TIMEOUT,
        )
    }

    fn send_until(&self, frame: Value, deadline: Instant) -> Result<(), CodexClientError> {
        let bytes = Self::frame_bytes(frame)?;
        let process = self.running_process()?;
        let send_control = active_send_control();
        if self.probe_mode.load(Ordering::SeqCst) {
            let deadline = deadline.min(Instant::now() + Duration::from_millis(250));
            let never = AtomicBool::new(false);
            let cancelled = send_control
                .as_ref()
                .map_or(&never, |control| &control.cancelled_flag);
            let gate = send_control
                .as_ref()
                .map(|control| control.gate.write_commit.clone());
            return process
                .write_probe_until(&bytes, deadline, cancelled, gate)
                .map_err(|_| CodexClientError::WriteFailed);
        }
        let write_result = match send_control.as_ref() {
            Some(control) => process.write_stdin_until_ordered(
                &bytes,
                control.deadline.min(deadline),
                || control.is_cancelled(),
                |stdin, data| control.write_ordered(stdin, data),
            ),
            None => process.write_stdin_until(&bytes, deadline, || false),
        };
        if write_result
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
            && send_control.is_none()
        {
            let shared = self.shared.clone();
            schedule_blocking_stop_task(move || {
                stop_stdio_blocking_checked(&shared);
            });
        }
        write_result.map_err(|err| {
            if let Some(control) = send_control.as_ref()
                && let Some(error) = control.failure_reason()
            {
                return error;
            }
            if err.kind() == std::io::ErrorKind::TimedOut {
                CodexClientError::Timeout
            } else {
                CodexClientError::WriteFailed
            }
        })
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
        Box::pin(async move {
            if policy == StdioWritePolicy::Chat && active_send_control().is_some() {
                return self.send_until(
                    frame,
                    deadline.unwrap_or_else(|| {
                        Instant::now() + crate::adapter::DEFAULT_STDIN_WRITE_TIMEOUT
                    }),
                );
            }
            self.write_frame_async(frame, policy, deadline).await
        })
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

    fn identity_lost(&self) -> bool {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .phase
            == StopPhase::IdentityLost
    }

    fn is_exited(&self) -> bool {
        let guard = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.phase {
            StopPhase::Stopped | StopPhase::IdentityLost => true,
            StopPhase::Stopping => false,
            StopPhase::Failed | StopPhase::Running => guard
                .process
                .as_ref()
                .is_some_and(|process| process.has_exited()),
        }
    }

    fn pid(&self) -> Option<u32> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .process
            .as_ref()
            .and_then(|process| process.pid())
    }

    fn shutdown<'a>(&'a self) -> crate::adapter::AdapterFuture<'a, ()> {
        Box::pin(async move {
            let _ = self.shutdown_confirmed_inner().await;
        })
    }

    fn shutdown_confirmed<'a>(&'a self) -> crate::adapter::AdapterFuture<'a, bool> {
        Box::pin(async move { self.shutdown_confirmed_inner().await })
    }

    fn stop_blocking(&self) {
        let _ = stop_stdio_blocking_checked(&self.shared);
    }

    fn stop_blocking_confirmed(&self) -> bool {
        stop_stdio_blocking_checked(&self.shared).is_reclaimed()
    }

    fn stop_blocking_confirmed_until(&self, deadline: Instant) -> bool {
        stop_stdio_blocking_checked_until(&self.shared, Some(deadline)).is_reclaimed()
    }
}

/// Stop/reap the stdio child before returning. If a graceful or force stop
/// worker already owns the process, wait until it finishes; only confirmed
/// reclamation returns `Reclaimed`/`ReclaimedAfterFailure`. Unconfirmed states
/// retain child ownership for a later retry and never mark stopped.
fn stop_stdio_blocking_checked(shared: &Arc<StdioShared>) -> ReclaimStatus {
    stop_stdio_blocking_checked_until(shared, None)
}

fn stop_stdio_blocking_checked_until(
    shared: &Arc<StdioShared>,
    deadline: Option<Instant>,
) -> ReclaimStatus {
    shared.stop_reader.store(true, Ordering::Release);
    let mut guard = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    loop {
        match guard.phase {
            StopPhase::Stopped => return ReclaimStatus::Reclaimed,
            StopPhase::IdentityLost => return ReclaimStatus::IdentityLost,
            StopPhase::Running | StopPhase::Failed => {
                guard.phase = StopPhase::Stopping;
                let process = guard.process.take();
                drop(guard);
                let status = match process.as_ref() {
                    Some(process) => {
                        // Explicitly force-kill and reap synchronously so an
                        // in-flight send holding an Arc clone cannot delay stop.
                        process.force_kill_blocking_checked()
                    }
                    None => ReclaimStatus::Reclaimed,
                };
                let notify = finalize_stdio_stop_state(shared, status, process);
                wake_stdio_stop_waiters(shared, &notify);
                return status;
            }
            StopPhase::Stopping => {
                if let Some(deadline) = deadline {
                    let now = Instant::now();
                    if now >= deadline {
                        return ReclaimStatus::Incomplete;
                    }
                    let (next, _) = shared
                        .ready
                        .wait_timeout(guard, deadline.saturating_duration_since(now))
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard = next;
                } else {
                    guard = shared
                        .ready
                        .wait(guard)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
        }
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
mod tests {
    use super::*;

    #[test]
    fn try_new_without_runtime_returns_untouched_transport() {
        let (transport, _) = crate::codex::fake_transport::FakeTransport::new();
        let owner: Arc<dyn CodexTransport> = transport;
        let returned = CodexClient::try_new(
            Arc::clone(&owner),
            Duration::from_secs(1),
            ApprovalFailClosedPolicy::Decline,
        )
        .unwrap_err();
        assert!(Arc::ptr_eq(&returned, &owner));
        assert!(!owner.is_exited());
        drop(returned);
        assert_eq!(Arc::strong_count(&owner), 1);
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    #[tokio::test]
    async fn probe_writer_rechecks_connection_after_admission() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("frames");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", r#"cat > "$1""#, "record"]).arg(&out);
        let mut transport = StdioTransport::spawn(cmd, StdioShutdownPolicy::default()).unwrap();
        transport.set_probe_mode(true);
        let gate = new_send_gate();
        let frame = json!({"id":1,"result":{}});
        let deadline = Instant::now() + Duration::from_secs(1);
        // Model a queued frame whose connection is closed after admission.
        let pending = PROBE_GATE.scope(
            gate.write_commit.clone(),
            transport.send_with_policy_deadline(frame, StdioWritePolicy::Probe, Some(deadline)),
        );
        gate.close(CodexClientError::Closed);
        assert_eq!(pending.await, Err(CodexClientError::Closed));
        assert!(!transport.is_exited());
        let next = json!({"id":2,"result":{}});
        transport.send_until(next.clone(), deadline).unwrap();
        transport.shutdown().await;
        assert!(transport.is_exited());
        assert_eq!(std::fs::read_to_string(out).unwrap(), format!("{next}\n"));
    }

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
