//! ACP NDJSON transport core (#97).
//!
//! Owns one bounded stdio child process, enforces initialize-before-business,
//! binds request ids per connection generation, rejects unknown server
//! requests, ignores unknown notifications, and classifies malformed/oversize
//! frames as safe `Incomplete` failures. It never logs raw frames or stderr.

use std::io::Read as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use std::process::ChildStdout;
use tokio::sync::mpsc::{self, Receiver};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::adapter::{BoundedStdioProcess, ProcessShutdownReport};

use super::jsonrpc::{
    ACP_MAX_FRAME_PAYLOAD_BYTES, ACP_PROTOCOL_VERSION, AcpError, AcpIncompleteReason,
    RPC_METHOD_NOT_FOUND, RpcMessage, error_response_frame, notification_frame, parse_frame,
    parse_rpc_error, request_frame,
};

/// Methods the client is allowed to send as requests in #97. Anything else
/// fails closed locally without touching the child process.
const ALLOWED_REQUEST_METHODS: &[&str] = &[
    "session/new",
    "session/load",
    "session/list",
    "session/prompt",
    "session/set_config_option",
];

/// Bounded frame queue depth. A slow or idle consumer exerts backpressure
/// through the child's stdout pipe instead of allowing unbounded OOM growth.
pub const ACP_FRAME_CHANNEL_CAPACITY: usize = 128;

/// Notifications the client may send. `session/cancel` is a notification in
/// ACP; #97 never waits for a cancel ACK (#102 owns full cancellation).
const ALLOWED_NOTIFICATION_METHODS: &[&str] = &["session/cancel"];

/// Result of a successful `initialize` handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpInitialize {
    pub protocol_version: u32,
    pub load_session: bool,
}

/// Successful business reply plus non-sensitive replay counter observed while
/// waiting for the matching response.
#[derive(Debug, Clone, PartialEq)]
pub struct AcpReply {
    pub result: Value,
    /// Count of replay-shaped `session/update` notifications observed before
    /// the response (used by the basic session/load binding check).
    pub replay_updates: usize,
}

/// Frame delivered while a turn request is active.
#[derive(Debug, Clone, PartialEq)]
pub enum AcpTurnFrame {
    Update(Value),
    Response(Value),
}

enum FrameEvent {
    Value(Value),
    Incomplete(AcpIncompleteReason),
    Eof,
}

struct AcpClientInner {
    process: BoundedStdioProcess,
    frames: Mutex<Receiver<FrameEvent>>,
    request_gate: Arc<Mutex<()>>,
    initialized: AtomicBool,
    load_session: AtomicBool,
    next_id: AtomicU64,
    closed: AtomicBool,
    rejected_server_requests: AtomicU64,
}

/// Cloneable handle over one ACP connection generation.
#[derive(Clone)]
pub struct AcpClient {
    inner: Arc<AcpClientInner>,
}

impl std::fmt::Debug for AcpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpClient")
            .field(
                "initialized",
                &self.inner.initialized.load(Ordering::SeqCst),
            )
            .field("closed", &self.inner.closed.load(Ordering::SeqCst))
            .field("process_pid", &self.inner.process.pid())
            .finish()
    }
}

const MAX_CONSECUTIVE_EMPTY_FRAMES: usize = 64;

/// Linear-time bounded NDJSON line reader over the child's stdout. The shared
/// helper in `adapter.rs` is quadratic when a single frame approaches the ACP
/// limit (52,428,801 bytes), so this core keeps an O(n) byte-wise scanner with
/// the same frame-limit classification semantics.
struct AcpFrameReader {
    stdout: ChildStdout,
    buffer: Vec<u8>,
    scanned_len: usize,
    max_payload: usize,
}

impl AcpFrameReader {
    fn new(stdout: ChildStdout) -> Self {
        Self {
            stdout,
            buffer: Vec::new(),
            scanned_len: 0,
            max_payload: ACP_MAX_FRAME_PAYLOAD_BYTES,
        }
    }

    fn read_frame(&mut self) -> Result<Option<Vec<u8>>, AcpIncompleteReason> {
        let mut chunk = [0u8; 8192];
        loop {
            if self.scanned_len < self.buffer.len()
                && let Some(position) = self.buffer[self.scanned_len..]
                    .iter()
                    .position(|byte| *byte == b'\n')
            {
                let index = self.scanned_len + position;
                if index > self.max_payload {
                    return Err(AcpIncompleteReason::FrameTooLarge);
                }
                let mut frame: Vec<u8> = self.buffer.drain(..=index).collect();
                self.scanned_len = 0;
                frame.pop();
                if frame.last() == Some(&b'\r') {
                    frame.pop();
                }
                return Ok(Some(frame));
            }
            self.scanned_len = self.buffer.len();
            if self.buffer.len() > self.max_payload {
                return Err(AcpIncompleteReason::FrameTooLarge);
            }
            let read = self
                .stdout
                .read(&mut chunk)
                .map_err(|_| AcpIncompleteReason::MalformedFrame)?;
            if read == 0 {
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                let mut frame = std::mem::take(&mut self.buffer);
                self.scanned_len = 0;
                if frame.last() == Some(&b'\r') {
                    frame.pop();
                }
                return Ok(Some(frame));
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    fn next_json(&mut self) -> Result<Option<Value>, AcpIncompleteReason> {
        let mut empty_frames = 0usize;
        loop {
            let Some(frame) = self.read_frame()? else {
                return Ok(None);
            };
            if frame.is_empty() {
                empty_frames += 1;
                if empty_frames > MAX_CONSECUTIVE_EMPTY_FRAMES {
                    return Err(AcpIncompleteReason::MalformedFrame);
                }
                continue;
            }
            let text =
                std::str::from_utf8(&frame).map_err(|_| AcpIncompleteReason::MalformedFrame)?;
            let value: Value =
                serde_json::from_str(text).map_err(|_| AcpIncompleteReason::MalformedFrame)?;
            if !value.is_object() {
                return Err(AcpIncompleteReason::NonObjectFrame);
            }
            return Ok(Some(value));
        }
    }
}

fn is_replay_update(params: &Value) -> bool {
    let update = params.get("update");
    let kind = update
        .and_then(|update| update.get("sessionUpdate"))
        .and_then(Value::as_str);
    matches!(
        kind,
        Some(
            "user_message_chunk"
                | "agent_message_chunk"
                | "agent_thought_chunk"
                | "tool_call"
                | "tool_call_update"
        )
    )
}

impl AcpClient {
    /// Wrap an already spawned bounded stdio process and its stdout pipe.
    /// Starts the bounded NDJSON reader thread immediately with the default
    /// bounded frame queue depth.
    pub fn new(process: BoundedStdioProcess, stdout: ChildStdout) -> Self {
        Self::with_frame_channel_capacity(process, stdout, ACP_FRAME_CHANNEL_CAPACITY)
    }

    /// Test seam: wrap a process with an explicit bounded frame queue depth.
    pub fn with_frame_channel_capacity(
        process: BoundedStdioProcess,
        stdout: ChildStdout,
        capacity: usize,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<FrameEvent>(capacity.max(1));
        std::thread::spawn(move || {
            let mut reader = AcpFrameReader::new(stdout);
            loop {
                match reader.next_json() {
                    Ok(Some(value)) => {
                        if tx.blocking_send(FrameEvent::Value(value)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = tx.blocking_send(FrameEvent::Eof);
                        break;
                    }
                    Err(reason) => {
                        let _ = tx.blocking_send(FrameEvent::Incomplete(reason));
                        break;
                    }
                }
            }
        });
        Self {
            inner: Arc::new(AcpClientInner {
                process,
                frames: Mutex::new(rx),
                request_gate: Arc::new(Mutex::new(())),
                initialized: AtomicBool::new(false),
                load_session: AtomicBool::new(false),
                next_id: AtomicU64::new(1),
                closed: AtomicBool::new(false),
                rejected_server_requests: AtomicU64::new(0),
            }),
        }
    }

    pub fn process_exited(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst) || self.inner.process.has_exited()
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    pub fn load_session_supported(&self) -> bool {
        self.inner.load_session.load(Ordering::SeqCst)
    }

    pub fn rejected_server_requests(&self) -> u64 {
        self.inner.rejected_server_requests.load(Ordering::SeqCst)
    }

    pub fn close_stdin(&self) {
        self.inner.process.close_stdin();
    }

    pub async fn shutdown(&self) -> ProcessShutdownReport {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.process.shutdown().await
    }

    fn mark_closed(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
    }

    fn allocate_id(&self) -> Result<u64, AcpError> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        if id == 0 || id == u64::MAX {
            Err(AcpError::Protocol("request id space exhausted"))
        } else {
            Ok(id)
        }
    }

    fn write_bytes(&self, bytes: &[u8]) -> Result<(), AcpError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(AcpError::Closed);
        }
        self.inner.process.write_stdin(bytes).map_err(|_| {
            self.mark_closed();
            AcpError::Closed
        })
    }

    async fn send_request_bytes(&self, method: &str, params: Value) -> Result<u64, AcpError> {
        let id = self.allocate_id()?;
        let bytes = request_frame(id, method, Some(params))?;
        self.write_bytes(&bytes)?;
        Ok(id)
    }

    async fn read_event(&self, timeout: Duration) -> Result<FrameEvent, AcpError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(AcpError::Closed);
        }
        let mut frames = self.inner.frames.lock().await;
        match tokio::time::timeout(timeout, frames.recv()).await {
            Ok(Some(event)) => Ok(event),
            Ok(None) => {
                drop(frames);
                self.mark_closed();
                Err(AcpError::Closed)
            }
            Err(_) => {
                drop(frames);
                self.mark_closed();
                Err(AcpError::Timeout)
            }
        }
    }

    async fn read_message(&self, timeout: Duration) -> Result<RpcMessage, AcpError> {
        match self.read_event(timeout).await? {
            FrameEvent::Value(value) => match parse_frame(value) {
                Ok(message) => Ok(message),
                Err(reason) => {
                    self.mark_closed();
                    Err(AcpError::Incomplete(reason))
                }
            },
            FrameEvent::Incomplete(reason) => {
                self.mark_closed();
                Err(AcpError::Incomplete(reason))
            }
            FrameEvent::Eof => {
                self.mark_closed();
                Err(AcpError::Closed)
            }
        }
    }

    async fn reject_server_request(&self, id: &Value) -> Result<(), AcpError> {
        let frame = error_response_frame(id, RPC_METHOD_NOT_FOUND, "Method not found")?;
        self.write_bytes(&frame)?;
        self.inner
            .rejected_server_requests
            .fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Perform the ACP v1 handshake. A missing/wrong protocol version fails
    /// closed as `Incomplete(ProtocolVersion)` and marks the connection unusable.
    pub async fn initialize(&self) -> Result<AcpInitialize, AcpError> {
        if self.inner.initialized.load(Ordering::SeqCst) {
            return Err(AcpError::Protocol("already initialized"));
        }
        let _gate = self.inner.request_gate.clone().lock_owned().await;
        if self.inner.initialized.load(Ordering::SeqCst) {
            return Err(AcpError::Protocol("already initialized"));
        }
        let id = self.allocate_id()?;
        let params = json!({
            "protocolVersion": ACP_PROTOCOL_VERSION,
            "clientCapabilities": {
                "fs": {
                    "readTextFile": false,
                    "writeTextFile": false
                }
            },
            "clientInfo": {
                "name": "clowder-daemon",
                "version": env!("CARGO_PKG_VERSION")
            }
        });
        let bytes = request_frame(id, "initialize", Some(params))?;
        self.write_bytes(&bytes)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.mark_closed();
                return Err(AcpError::Timeout);
            }
            match self.read_message(remaining).await? {
                RpcMessage::Request { id: request_id, .. } => {
                    // No client-side interactions are supported in #97.
                    self.reject_server_request(&request_id).await?;
                }
                RpcMessage::Notification { .. } => {
                    // Unknown notifications before the handshake response are
                    // ignored without changing state.
                }
                RpcMessage::Response {
                    id: response_id,
                    result,
                    error,
                } => {
                    if response_id != json!(id) {
                        continue;
                    }
                    if let Some(error) = error {
                        return Err(parse_rpc_error(&error));
                    }
                    let Some(result) = result else {
                        self.mark_closed();
                        return Err(AcpError::Incomplete(AcpIncompleteReason::MalformedFrame));
                    };
                    let Some(object) = result.as_object() else {
                        self.mark_closed();
                        return Err(AcpError::Incomplete(AcpIncompleteReason::MalformedFrame));
                    };
                    let version = match object.get("protocolVersion") {
                        Some(Value::Number(number)) => number.as_u64(),
                        Some(Value::String(text)) => text.parse::<u64>().ok(),
                        _ => None,
                    };
                    if version != Some(u64::from(ACP_PROTOCOL_VERSION)) {
                        self.mark_closed();
                        return Err(AcpError::Incomplete(AcpIncompleteReason::ProtocolVersion));
                    }
                    let load_session = result
                        .pointer("/agentCapabilities/loadSession")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    self.inner
                        .load_session
                        .store(load_session, Ordering::SeqCst);
                    let initialized = notification_frame("initialized", None)?;
                    self.write_bytes(&initialized)?;
                    self.inner.initialized.store(true, Ordering::SeqCst);
                    return Ok(AcpInitialize {
                        protocol_version: ACP_PROTOCOL_VERSION,
                        load_session,
                    });
                }
            }
        }
    }

    fn ensure_initialized(&self) -> Result<(), AcpError> {
        if !self.inner.initialized.load(Ordering::SeqCst) {
            return Err(AcpError::NotInitialized);
        }
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(AcpError::Closed);
        }
        Ok(())
    }

    /// Send a request and wait for its matching response. Unknown methods and
    /// requests before `initialize` fail closed locally. Unknown notifications
    /// are ignored; unknown server requests are rejected with `-32601`.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<AcpReply, AcpError> {
        self.ensure_initialized()?;
        if !ALLOWED_REQUEST_METHODS.contains(&method) {
            return Err(AcpError::UnknownMethod);
        }
        let _gate = self.inner.request_gate.clone().lock_owned().await;
        let id = self.send_request_bytes(method, params).await?;
        let deadline = Instant::now() + timeout;
        let mut replay_updates = 0usize;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.mark_closed();
                return Err(AcpError::Timeout);
            }
            match self.read_message(remaining).await? {
                RpcMessage::Request { id: request_id, .. } => {
                    self.reject_server_request(&request_id).await?;
                }
                RpcMessage::Notification { method, params } => {
                    if method == "session/update" && params.as_ref().is_some_and(is_replay_update) {
                        replay_updates += 1;
                    }
                }
                RpcMessage::Response {
                    id: response_id,
                    result,
                    error,
                } => {
                    if response_id != json!(id) {
                        // Unknown/late response ids never complete a request.
                        continue;
                    }
                    if let Some(error) = error {
                        return Err(parse_rpc_error(&error));
                    }
                    let Some(result) = result else {
                        self.mark_closed();
                        return Err(AcpError::Incomplete(AcpIncompleteReason::MalformedFrame));
                    };
                    return Ok(AcpReply {
                        result,
                        replay_updates,
                    });
                }
            }
        }
    }

    /// Send a notification. `session/cancel` is a no-response notification;
    /// #97 never waits for a cancel ACK.
    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), AcpError> {
        self.ensure_initialized()?;
        if !ALLOWED_NOTIFICATION_METHODS.contains(&method) {
            return Err(AcpError::UnknownMethod);
        }
        let bytes = notification_frame(method, params)?;
        self.write_bytes(&bytes)
    }

    /// Begin a turn request while keeping exclusive ownership of the request
    /// gate until the matching response arrives. This lets an adapter turn
    /// stream notifications before the terminal response without allowing an
    /// overlapping request to steal its response id.
    pub async fn begin_turn(&self, method: &str, params: Value) -> Result<AcpTurnHandle, AcpError> {
        self.ensure_initialized()?;
        if method != "session/prompt" {
            return Err(AcpError::UnknownMethod);
        }
        let guard = self.inner.request_gate.clone().lock_owned().await;
        let id = self.send_request_bytes(method, params).await?;
        Ok(AcpTurnHandle {
            client: self.clone(),
            response_id: id,
            _gate: guard,
        })
    }
}

/// Exclusive turn request handle owning the request gate and response id.
pub struct AcpTurnHandle {
    client: AcpClient,
    response_id: u64,
    _gate: OwnedMutexGuard<()>,
}

impl AcpTurnHandle {
    pub fn response_id(&self) -> u64 {
        self.response_id
    }

    /// Read the next turn frame. Unknown notifications and mismatched
    /// responses are ignored; server requests are rejected fail-closed.
    pub async fn next_frame(&mut self, timeout: Duration) -> Result<AcpTurnFrame, AcpError> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.client.mark_closed();
                return Err(AcpError::Timeout);
            }
            match self.client.read_message(remaining).await? {
                RpcMessage::Request { id, .. } => {
                    self.client.reject_server_request(&id).await?;
                }
                RpcMessage::Notification { method, params } => {
                    if method == "session/update" {
                        return Ok(AcpTurnFrame::Update(params.unwrap_or(Value::Null)));
                    }
                    // Unknown notifications are ignored safely.
                }
                RpcMessage::Response { id, result, error } => {
                    if id != json!(self.response_id) {
                        continue;
                    }
                    if let Some(error) = error {
                        return Err(parse_rpc_error(&error));
                    }
                    let Some(result) = result else {
                        self.client.mark_closed();
                        return Err(AcpError::Incomplete(AcpIncompleteReason::MalformedFrame));
                    };
                    return Ok(AcpTurnFrame::Response(result));
                }
            }
        }
    }
}
