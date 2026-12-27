//! Clowder-owned Mode A MCP bridge executable, authenticated local IPC, and
//! process lifecycle ownership (ADR-0029, `#194`).
//!
//! Wire protocol v1 is private to `apps/daemon` and does not modify
//! `packages/protocol`. Only Linux `>= 5.3` is supported at runtime; all other
//! platforms compile cleanly and fail closed with `BridgeError::UnsupportedPlatform`.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, TryLockError, mpsc};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::sync::{Semaphore, oneshot, watch};

// ---------------------------------------------------------------------------
// Frozen protocol, FD, scanner, quota, and timeout constants (§3.1–§3.7)
// ---------------------------------------------------------------------------

pub const FIXED_BRIDGE_IPC_FD: u32 = 3;
pub const FIXED_BRIDGE_BOOTSTRAP_FD: u32 = 4;

pub const BRIDGE_IPC_PROTOCOL_VERSION: u32 = 1;
pub const MAX_BRIDGE_TOOLS: usize = 8;

pub const MAX_IPC_FRAME_BYTES: usize = 65_536;
pub const MAX_STDIO_LINE_BYTES: usize = 65_536;
pub const MAX_STDIO_MALFORMED_LINES: usize = 8;
pub const MAX_BOOTSTRAP_BYTES: usize = 1_024;

pub const MAX_SCANNER_STACK_DEPTH: usize = 24;
pub const MAX_OPEN_KEY_SPANS: usize = 1_024;
pub const MAX_PROTOCOL_KEY_BYTES: usize = 32;
pub const MAX_JSON_NUMBER_BYTES: usize = 64;
pub const MAX_JSON_EXPONENT_ABS: u32 = 308;

pub const MAX_TOOL_PAYLOAD_BYTES: usize = 32_768;
pub const MAX_TOOL_PAYLOAD_DEPTH: usize = 16;

pub const MAX_ACTIVE_BRIDGES_PER_HOST: usize = 32;
pub const MAX_BRIDGES_PER_PARENT_SESSION: usize = 2;
pub const MAX_PENDING_HANDSHAKES_PER_HOST: usize = 4;
pub const MAX_PENDING_HANDSHAKES_PER_PARENT_SESSION: usize = 1;
pub const MAX_SPAWN_ATTEMPTS_PER_PARENT_WINDOW: usize = 8;
pub const SPAWN_RATE_WINDOW: Duration = Duration::from_secs(10);

pub const MAX_IN_FLIGHT_REQUESTS_PER_BRIDGE: usize = 4;
pub const MAX_IN_FLIGHT_REQUESTS_PER_HOST: usize = 32;

pub const IPC_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
pub const IPC_RUNTIME_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
pub const BRIDGE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
pub const BRIDGE_LIVENESS_TIMEOUT: Duration = Duration::from_secs(30);

pub const MAX_CONTROL_FRAMES_PER_SEC: usize = 10;
pub const MAX_HOST_WRITE_QUEUE: usize = 16;
pub const IPC_WRITE_QUEUE_TIMEOUT: Duration = Duration::from_millis(500);
pub const IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(3);
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 65_000;

pub const SWEEP_SIGTERM_TIMEOUT: Duration = Duration::from_millis(500);
pub const SWEEP_SIGKILL_CONFIRM_TIMEOUT: Duration = Duration::from_millis(500);

const MAX_CLOSE_PASSES: usize = 1_024;
const REAPER_CHANNEL_CAPACITY: usize = 128;
const REAPER_FAST_POLL: Duration = Duration::from_millis(20);
const REAPER_IDLE_STOP_POLL: Duration = Duration::from_millis(25);
const REAPER_SLOW_POLL: Duration = Duration::from_millis(500);
const REAPER_FAST_WINDOW: Duration = Duration::from_secs(5);
const BEST_EFFORT_CLOSE_TIMEOUT: Duration = Duration::from_millis(100);
const SHUTDOWN_CONCURRENCY: usize = 8;

const PHASE_AWAITING_HANDSHAKE: u8 = 0;
const PHASE_ACTIVE: u8 = 1;
const PHASE_REVOKING: u8 = 2;
const PHASE_CLOSED: u8 = 3;

const RESERVED_SENSITIVE_KEYS: &[&str] = &[
    "raw_stderr",
    "credential",
    "token",
    "cookie",
    "authorization",
    "native_session_id",
    "native_turn_handle",
    "host_env",
];

/// Exact, ASCII case-insensitive match of a decoded object key against the
/// reserved sensitive-key set. No substring / prefix matching, so legitimate
/// keys such as `tokens` or `credential_count` are never rejected.
#[inline]
fn is_reserved_sensitive_key(decoded: &[u8]) -> bool {
    RESERVED_SENSITIVE_KEYS
        .iter()
        .any(|reserved| decoded.eq_ignore_ascii_case(reserved.as_bytes()))
}

// ---------------------------------------------------------------------------
// Stable `#107` seam types & private IPC v1 wire types (§3.3, §4.3)
// ---------------------------------------------------------------------------

pub type BridgeFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeSessionContext {
    pub bridge_id: String,
    pub parent_session_id: String,
    pub environment_id: String,
    pub system_account: String,
    pub connection_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeToolErrorCode {
    ToolUnavailable,
    InvalidArguments,
    LimitExceeded,
    Timeout,
    Cancelled,
    ExecutionFailed,
}

impl BridgeToolErrorCode {
    pub const MAX_WIRE_LEN: usize = 32;

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolUnavailable => "tool_unavailable",
            Self::InvalidArguments => "invalid_arguments",
            Self::LimitExceeded => "limit_exceeded",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::ExecutionFailed => "execution_failed",
        }
    }

    pub const fn static_message(self) -> &'static str {
        match self {
            Self::ToolUnavailable => "tool unavailable",
            Self::InvalidArguments => "invalid arguments",
            Self::LimitExceeded => "limit exceeded",
            Self::Timeout => "request timed out",
            Self::Cancelled => "request cancelled",
            Self::ExecutionFailed => "tool execution failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeHandshakeErrorCode {
    BindingMismatch,
    ProtocolMismatch,
    Expired,
    SecurityViolation,
    HostClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeRevokeReason {
    BridgeClosed,
    GenerationChanged,
    DaemonShutdown,
    SecurityViolation,
    IdleTimeout,
    SlowConsumer,
    ProtocolViolation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeCloseReason {
    StdinEof,
    Signal,
    ProtocolError,
    HeartbeatTimeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpRequestId {
    String(String),
    Int(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeToolOutcome {
    Ok(Value),
    Err(BridgeToolErrorCode),
}

pub trait BridgeRequestHandler: Send + Sync {
    fn tools(&self, ctx: &BridgeSessionContext) -> Vec<BridgeToolSpec>;

    fn invoke<'a>(
        &'a self,
        ctx: &'a BridgeSessionContext,
        tool_name: &'a str,
        arguments: Value,
        cancel: watch::Receiver<bool>,
    ) -> BridgeFuture<'a, BridgeToolOutcome>;
}

#[derive(Debug, Default)]
pub struct FailClosedBridgeHandler;

impl BridgeRequestHandler for FailClosedBridgeHandler {
    fn tools(&self, _ctx: &BridgeSessionContext) -> Vec<BridgeToolSpec> {
        Vec::new()
    }

    fn invoke<'a>(
        &'a self,
        _ctx: &'a BridgeSessionContext,
        _tool_name: &'a str,
        _arguments: Value,
        _cancel: watch::Receiver<bool>,
    ) -> BridgeFuture<'a, BridgeToolOutcome> {
        Box::pin(async { BridgeToolOutcome::Err(BridgeToolErrorCode::ToolUnavailable) })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BridgeIpcRequest {
    Hello {
        ipc_protocol_version: u32,
        bridge_id: String,
        parent_session_id: String,
        environment_id: String,
        connection_generation: u64,
        capability: String,
    },
    Ping {
        seq: u64,
    },
    InvokeTool {
        request_seq: u64,
        mcp_request_id: McpRequestId,
        tool_name: String,
        arguments: Value,
    },
    CancelRequest {
        target_request_seq: u64,
    },
    Close {
        reason: BridgeCloseReason,
    },
}

/// Redacted `Debug` ensures capability secrets never leak into logs or panics.
impl fmt::Debug for BridgeIpcRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hello {
                ipc_protocol_version,
                bridge_id,
                parent_session_id,
                environment_id,
                connection_generation,
                capability: _,
            } => f
                .debug_struct("Hello")
                .field("ipc_protocol_version", ipc_protocol_version)
                .field("bridge_id", bridge_id)
                .field("parent_session_id", parent_session_id)
                .field("environment_id", environment_id)
                .field("connection_generation", connection_generation)
                .field("capability", &"[REDACTED]")
                .finish(),
            Self::Ping { seq } => f.debug_struct("Ping").field("seq", seq).finish(),
            Self::InvokeTool {
                request_seq,
                mcp_request_id,
                tool_name,
                arguments: _,
            } => f
                .debug_struct("InvokeTool")
                .field("request_seq", request_seq)
                .field("mcp_request_id", mcp_request_id)
                .field("tool_name", tool_name)
                .field("arguments", &"[REDACTED]")
                .finish(),
            Self::CancelRequest { target_request_seq } => f
                .debug_struct("CancelRequest")
                .field("target_request_seq", target_request_seq)
                .finish(),
            Self::Close { reason } => f.debug_struct("Close").field("reason", reason).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BridgeIpcResponse {
    HelloAck {
        ok: bool,
        #[serde(default)]
        tools: Vec<BridgeToolSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<BridgeHandshakeErrorCode>,
    },
    Pong {
        seq: u64,
    },
    ToolResult {
        request_seq: u64,
        ok: bool,
        payload: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<BridgeToolErrorCode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
    },
    Revoked {
        reason: BridgeRevokeReason,
    },
}

impl fmt::Debug for BridgeIpcResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HelloAck {
                ok,
                tools,
                error_code,
            } => f
                .debug_struct("HelloAck")
                .field("ok", ok)
                .field("tools_count", &tools.len())
                .field("error_code", error_code)
                .finish(),
            Self::Pong { seq } => f.debug_struct("Pong").field("seq", seq).finish(),
            Self::ToolResult {
                request_seq,
                ok,
                payload: _,
                error_code,
                error_message,
            } => f
                .debug_struct("ToolResult")
                .field("request_seq", request_seq)
                .field("ok", ok)
                .field("payload", &"[REDACTED]")
                .field("error_code", error_code)
                .field("error_message", error_message)
                .finish(),
            Self::Revoked { reason } => f.debug_struct("Revoked").field("reason", reason).finish(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolViolation {
    ExpectedHelloAck,
    InvalidHelloAckContract,
    InvalidToolSpec,
    ControlFrameLimitsExceeded,
    InvalidToolResultContract,
    MissingErrorCode,
    InvalidErrorCode,
    MissingErrorMessage,
    InvalidErrorMessage,
    UnexpectedHandshakeFrame,
    InvalidRequestContract,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeError {
    UnsupportedPlatform,
    InvalidConfig,
    InsecurePath,
    PathValidationFailed,
    BinaryValidationFailed,
    SystemCallFailed,
    CapacityExceeded,
    RateLimited,
    HostClosed,
    HandshakeFailed,
    ProtocolViolation,
    LedgerInconsistent,
    IoFailed,
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = match self {
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::InvalidConfig => "invalid_config",
            Self::InsecurePath => "insecure_path",
            Self::PathValidationFailed => "path_validation_failed",
            Self::BinaryValidationFailed => "binary_validation_failed",
            Self::SystemCallFailed => "system_call_failed",
            Self::CapacityExceeded => "capacity_exceeded",
            Self::RateLimited => "rate_limited",
            Self::HostClosed => "host_closed",
            Self::HandshakeFailed => "handshake_failed",
            Self::ProtocolViolation => "protocol_violation",
            Self::LedgerInconsistent => "ledger_inconsistent",
            Self::IoFailed => "io_failed",
        };
        f.write_str(code)
    }
}

impl std::error::Error for BridgeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeShutdownPolicy {
    pub eof_grace: Duration,
    pub term_grace: Duration,
    pub reap_drain: Duration,
}

impl Default for BridgeShutdownPolicy {
    fn default() -> Self {
        Self {
            eof_grace: Duration::from_millis(300),
            term_grace: Duration::from_millis(500),
            reap_drain: Duration::from_millis(500),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResidualReason {
    UnreapedAfterSigkill,
    EchildStillAlive,
    WaitpidError,
    ReaperHandoffFailed,
    SignalFailed,
    AcquireRollbackFailed,
    RuntimeCleanupFailed,
}

impl ResidualReason {
    #[cfg(target_os = "linux")]
    pub(crate) const fn to_tag(self) -> u32 {
        match self {
            Self::UnreapedAfterSigkill => 1,
            Self::EchildStillAlive => 2,
            Self::WaitpidError => 3,
            Self::ReaperHandoffFailed => 4,
            Self::SignalFailed => 5,
            Self::AcquireRollbackFailed => 6,
            Self::RuntimeCleanupFailed => 7,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) const fn from_tag(tag: u32) -> Option<Self> {
        match tag {
            1 => Some(Self::UnreapedAfterSigkill),
            2 => Some(Self::EchildStillAlive),
            3 => Some(Self::WaitpidError),
            4 => Some(Self::ReaperHandoffFailed),
            5 => Some(Self::SignalFailed),
            6 => Some(Self::AcquireRollbackFailed),
            7 => Some(Self::RuntimeCleanupFailed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidualProcess {
    pub pid: u32,
    pub reason: ResidualReason,
}

/// Result of `BridgeRuntimeCleanupWorker::stop_and_join` (B1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeReaperStopOutcome {
    /// The dedicated reaper observed the stop signal, exited, and was joined
    /// (or had already been joined by an earlier call). Idempotent.
    Joined,
    /// The reaper did not exit within `RUNTIME_REAPER_JOIN_BUDGET` (e.g. it is
    /// wedged inside `safe_unlinkat` / `safe_rmdir_child` / another blocking
    /// path). The caller was NOT blocked: `ResidualReason::ReaperHandoffFailed`
    /// was recorded lock-free, on-disk ledgers are left untouched for the next
    /// startup sweep, and the still-live thread stays owned by this worker
    /// (a later call joins it; `Drop` detaches it) instead of being reported
    /// as completed.
    TimedOut,
}

/// Bounded wait budget for `BridgeRuntimeCleanupWorker::stop_and_join` (B1).
/// Mirrors the worst-case bounded join budget of `McpBridgeHost::shutdown`
/// (`reap_drain` 500ms + 250ms join slack with the default
/// `BridgeShutdownPolicy`); a healthy idle reaper normally exits within one
/// `REAPER_IDLE_STOP_POLL` (25ms).
pub const RUNTIME_REAPER_JOIN_BUDGET: Duration = Duration::from_millis(750);
/// Drain deadline `stop_and_join` hands to the dedicated reaper (B1): a
/// queued `ShutdownRuntime` handoff or pending `Reap` ticket is completed
/// before the thread exits, mirroring `McpBridgeHost::shutdown`'s
/// `DrainAndStop` deadline. An idle reaper with an empty channel still exits
/// immediately.
const RUNTIME_REAPER_DRAIN_GRACE: Duration = Duration::from_millis(250);
const RUNTIME_REAPER_JOIN_POLL: Duration = Duration::from_millis(5);

/// Fast-path slot count of the bounded lock-free handoff residual table
/// (`LockFreeHandoffResiduals`): a fixed `[AtomicU64; 64]` slab with zero
/// heap allocation.
pub(super) const HANDOFF_FALLBACK_SLOTS: usize = 64;
/// Default overflow slot count of the bounded lock-free handoff residual
/// table: a fixed 8 KiB `Box<[AtomicU64]>` allocated once at construction
/// (tests inject smaller capacities via `with_overflow_capacity`). Together
/// with the fast path this yields the provable hard bound `64 + 1024`
/// unconsumed residual entries (#204).
pub(super) const HANDOFF_OVERFLOW_SLOTS: usize = 1024;

/// Capacity / overflow observability of the bounded lock-free handoff
/// residual table (#204). Pure capacities and counters: it never carries a
/// path, pid list, capability or any other sensitive value, so its `Debug`
/// output and the sanitized test-only warning formatter are safe to display.
/// Shutdown paths export this struct in their reports and do NOT write a
/// best-effort warning to stderr: a zero-timeout `poll` cannot guarantee that
/// a subsequent write to a shared blocking fd 2 will not block under
/// backpressure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandoffResidualMetrics {
    /// Fixed fast-path slot count (`64`).
    pub fast_capacity: usize,
    /// Fixed overflow slot count (default `1024`; smaller in tests).
    pub overflow_capacity: usize,
    /// Slots currently holding an entry, including at most one credit
    /// reserved by each concurrent `record` call still probing (plus, for a
    /// single instruction window, a cleared slot whose `drain_into` caller
    /// has swapped it out but not yet released its credit). Quiescent and
    /// single-threaded snapshots are exact; under concurrency the metric is
    /// a point-in-time count bounded by `stored entries + concurrent record
    /// callers + transient concurrent drain callers`, and stored entries are
    /// structurally capped at `fast_capacity + overflow_capacity`.
    pub current_occupied: usize,
    /// Monotonic high-water mark of `current_occupied` sampled at the end of
    /// confirmation. Each sample raises the mark to at least the lesser of
    /// its value and the table capacity. Competing updates can drop the
    /// portion of a sample above capacity. The mark can miss entries drained
    /// before sampling or include in-flight credits. Its upper bound is
    /// capacity plus the historical maximum numbers of concurrent record and
    /// drain callers (at most one in-flight credit each).
    pub peak_occupied: usize,
    /// Cumulative number of entries that claimed a slot in the overflow
    /// table (never reset by draining). A rare concurrent duplicate that is
    /// rolled back by the deterministic lowest-index rule may still be
    /// counted here, while occupancy/capacity bounds remain exact.
    pub overflow_entries_recorded: u64,
    /// Cumulative number of `record` calls whose bounded full-table scan
    /// proved a common-time-point saturated table of distinct keys that
    /// excludes the requested key (never reset). Each event latches
    /// `overflow_active` until the next `drain_into`, which surfaces it as
    /// `ResidualReason::ReaperHandoffFailed`.
    pub overflow_saturated_events: u64,
    /// Cumulative number of `record` calls that exhausted the fixed eight
    /// bounded attempts under sustained adversarial churn without proving a
    /// saturated table (never reset). A contention bailout is an explicit
    /// degradation, NOT a saturated event: it latches `overflow_active` so
    /// the dropped entry is never silent.
    pub overflow_contention_bailouts: u64,
    /// Cumulative number of `record` calls that could not publish a record
    /// safely because the 29-bit ownership-token reuse budget was exhausted
    /// (never reset). A token-exhausted bailout is independent of saturation
    /// and contention: it latches `overflow_active` to keep the dropped entry
    /// observable until a safe full drain restores the token budget.
    pub overflow_token_exhausted_events: u64,
    /// Sticky failure latch: `true` from the first saturated, contention or
    /// token-exhausted `record` until `drain_into` converts it into a
    /// `ReaperHandoffFailed` residual.
    pub overflow_active: bool,
}

impl Default for HandoffResidualMetrics {
    fn default() -> Self {
        Self {
            fast_capacity: HANDOFF_FALLBACK_SLOTS,
            overflow_capacity: HANDOFF_OVERFLOW_SLOTS,
            current_occupied: 0,
            peak_occupied: 0,
            overflow_entries_recorded: 0,
            overflow_saturated_events: 0,
            overflow_contention_bailouts: 0,
            overflow_token_exhausted_events: 0,
            overflow_active: false,
        }
    }
}

impl HandoffResidualMetrics {
    /// `true` once the table ever had to use its overflow region or
    /// explicitly degraded a record to a saturation, contention or
    /// token-exhausted failure. Observers (such as shutdown report consumers)
    /// can surface this alongside `ReaperHandoffFailed`; shutdown paths only
    /// export the metrics and never perform best-effort stderr writes.
    pub fn overflow_observed(&self) -> bool {
        self.overflow_entries_recorded > 0
            || self.overflow_saturated_events > 0
            || self.overflow_contention_bailouts > 0
            || self.overflow_token_exhausted_events > 0
    }
}

/// One-line sanitized test-only diagnostic text for handoff overflow (#204):
/// numeric capacities / occupancy / overflow counters only, never a path, pid
/// list, capability or token. Pure formatting: performs no I/O and is not
/// written to stderr by shutdown paths; it exists only for unit test
/// assertions about sanitized renderings of the metrics.
#[cfg(test)]
fn format_handoff_overflow_warning(metrics: &HandoffResidualMetrics) -> String {
    format!(
        "警告：本地 MCP bridge 无锁交接残量槽表发生过溢出（快路径容量={} 溢出容量={} 峰值占用={} 当前占用={} 溢出条目累计={} 饱和次数累计={} 竞争退让累计={} token 耗尽累计={} 溢出标记={}）。",
        metrics.fast_capacity,
        metrics.overflow_capacity,
        metrics.peak_occupied,
        metrics.current_occupied,
        metrics.overflow_entries_recorded,
        metrics.overflow_saturated_events,
        metrics.overflow_contention_bailouts,
        metrics.overflow_token_exhausted_events,
        metrics.overflow_active
    )
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BridgeShutdownReport {
    pub residual_pids: Vec<ResidualProcess>,
    pub runtime_cleanup_inconsistent: bool,
    /// Capacity / overflow metrics of the host's bounded lock-free handoff
    /// residual table (#204): counters only, never paths or credentials.
    pub handoff_metrics: HandoffResidualMetrics,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StaleSweepReport {
    pub residual_pids: Vec<ResidualProcess>,
    pub skipped_active_instances: usize,
    pub skipped_inconsistent_ledger: usize,
    pub skipped_pid_reused: usize,
    pub skipped_live_parent_bridge: usize,
    pub skipped_residual_orphans: usize,
    pub terminated_orphans: usize,
    pub removed_stale_dirs: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub starttime_ticks: u64,
    pub boot_id: String,
    pub exe_dev: u64,
    pub exe_ino: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerLedger {
    pub dir_dev: u64,
    pub dir_ino: u64,
    pub lock_dev: u64,
    pub lock_ino: u64,
    pub instance_nonce: String,
    pub owner: ProcessIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeLedger {
    pub dir_dev: u64,
    pub dir_ino: u64,
    pub owner_pid: u32,
    pub owner_starttime_ticks: u64,
    pub owner_boot_id: String,
    pub bridge: ProcessIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    Exited(i32),
    StillRunning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    Absent,
    Alive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeUnlinkOutcome {
    Removed,
    AlreadyAbsent,
    InodeMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeGrantRequest {
    pub parent_session_id: String,
}

#[derive(Clone)]
pub struct BridgeHostConfig {
    pub environment_id: String,
    pub system_account: String,
    pub connection_generation: u64,
    pub bridge_binary: PathBuf,
    pub runtime_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub runtime_instance: Option<Arc<BridgeRuntimeInstance>>,
    pub max_active_bridges: usize,
    pub max_bridges_per_parent_session: usize,
    pub max_pending_handshakes: usize,
    pub max_pending_handshakes_per_parent_session: usize,
    pub max_spawn_attempts_per_parent_window: usize,
    pub spawn_rate_window: Duration,
    pub max_in_flight_requests_per_bridge: usize,
    pub max_in_flight_requests_per_host: usize,
    pub handshake_timeout: Duration,
    pub runtime_read_idle_timeout: Duration,
    pub write_timeout: Duration,
    pub write_queue_timeout: Duration,
    pub request_timeout: Duration,
    pub max_control_frames_per_sec: usize,
    pub shutdown_policy: BridgeShutdownPolicy,
}

impl fmt::Debug for BridgeHostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeHostConfig")
            .field("environment_id", &self.environment_id)
            .field("system_account", &self.system_account)
            .field("connection_generation", &self.connection_generation)
            .field("max_active_bridges", &self.max_active_bridges)
            .field(
                "max_in_flight_requests_per_bridge",
                &self.max_in_flight_requests_per_bridge,
            )
            .field("handshake_timeout", &self.handshake_timeout)
            .finish()
    }
}

impl BridgeHostConfig {
    pub fn new(
        environment_id: impl Into<String>,
        system_account: impl Into<String>,
        connection_generation: u64,
        bridge_binary: PathBuf,
    ) -> Self {
        Self {
            environment_id: environment_id.into(),
            system_account: system_account.into(),
            connection_generation,
            bridge_binary,
            runtime_dir: None,
            state_dir: None,
            runtime_instance: None,
            max_active_bridges: MAX_ACTIVE_BRIDGES_PER_HOST,
            max_bridges_per_parent_session: MAX_BRIDGES_PER_PARENT_SESSION,
            max_pending_handshakes: MAX_PENDING_HANDSHAKES_PER_HOST,
            max_pending_handshakes_per_parent_session: MAX_PENDING_HANDSHAKES_PER_PARENT_SESSION,
            max_spawn_attempts_per_parent_window: MAX_SPAWN_ATTEMPTS_PER_PARENT_WINDOW,
            spawn_rate_window: SPAWN_RATE_WINDOW,
            max_in_flight_requests_per_bridge: MAX_IN_FLIGHT_REQUESTS_PER_BRIDGE,
            max_in_flight_requests_per_host: MAX_IN_FLIGHT_REQUESTS_PER_HOST,
            handshake_timeout: IPC_HANDSHAKE_TIMEOUT,
            runtime_read_idle_timeout: IPC_RUNTIME_READ_IDLE_TIMEOUT,
            write_timeout: IPC_WRITE_TIMEOUT,
            write_queue_timeout: IPC_WRITE_QUEUE_TIMEOUT,
            request_timeout: Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
            max_control_frames_per_sec: MAX_CONTROL_FRAMES_PER_SEC,
            shutdown_policy: BridgeShutdownPolicy::default(),
        }
    }

    fn validate(&self) -> Result<(), BridgeError> {
        if self.environment_id.is_empty()
            || self.environment_id.len() > 128
            || self.system_account.is_empty()
            || self.system_account.len() > 128
            || self.connection_generation == 0
            || self.max_active_bridges == 0
            || self.max_active_bridges > MAX_ACTIVE_BRIDGES_PER_HOST
            || self.max_bridges_per_parent_session == 0
            || self.max_bridges_per_parent_session > 8
            || self.max_pending_handshakes == 0
            || self.max_pending_handshakes > 8
            || self.max_pending_handshakes_per_parent_session == 0
            || self.max_pending_handshakes_per_parent_session > 2
            || self.max_in_flight_requests_per_bridge == 0
            || self.max_in_flight_requests_per_bridge > MAX_IN_FLIGHT_REQUESTS_PER_BRIDGE
            || self.max_in_flight_requests_per_host == 0
            || self.max_in_flight_requests_per_host > MAX_IN_FLIGHT_REQUESTS_PER_HOST
            || self.handshake_timeout < Duration::from_millis(50)
            || self.handshake_timeout > Duration::from_secs(10)
            || self.runtime_read_idle_timeout < Duration::from_millis(100)
            || self.runtime_read_idle_timeout > Duration::from_secs(120)
            || self.write_timeout < Duration::from_millis(50)
            || self.write_timeout > Duration::from_secs(10)
            || self.request_timeout < Duration::from_millis(50)
            || self.request_timeout > Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS)
            || self.max_control_frames_per_sec == 0
        {
            return Err(BridgeError::InvalidConfig);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Best-effort secret residency minimization & constant-time SHA-256 helpers
// ---------------------------------------------------------------------------

pub fn capability_digest(capability: &[u8]) -> [u8; 32] {
    Sha256::digest(capability).into()
}

pub fn constant_time_capability_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn wipe_bytes(buf: &mut [u8]) {
    for byte in buf.iter_mut() {
        // SAFETY: `byte` is a valid, aligned, exclusively borrowed `&mut u8`.
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    bytes_to_hex(&digest)
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

// ---------------------------------------------------------------------------
// Zero-allocation, zero-recursion, fixed-stack pre-parse JSON scanner (§3.3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonLimitError {
    MaxBytesExceeded,
    InvalidConfig,
    InvalidUtf8,
    RootMustBeObject,
    UnexpectedEof,
    ExpectedObjectKeyOrEnd,
    ExpectedObjectKey,
    ExpectedColon,
    ExpectedCommaOrEnd,
    TrailingComma,
    MismatchedDelimiter,
    UnexpectedToken,
    TrailingCharacters,
    DuplicateKey,
    MaxDepthExceeded,
    MaxObjectKeysExceeded,
    MaxArrayItemsExceeded,
    MaxStringBytesExceeded,
    MaxTotalNodesExceeded,
    SubtreeMustBeObject,
    SubtreeMaxBytesExceeded,
    UnescapedControlChar,
    TruncatedEscape,
    InvalidEscape,
    InvalidUnicodeEscape,
    InvalidSurrogatePair,
    DisallowedControlChar,
    TruncatedString,
    InvalidNumber,
    NumberTooLong,
    NumberOutOfRange,
    InvalidLiteral,
    /// An object key at some nesting depth (inside objects AND arrays), after
    /// escape / `\uXXXX` decoding and ASCII case folding, equals one of the
    /// reserved sensitive keys (§3.5, B2). Only produced by
    /// `validate_json_limits_rejecting_sensitive_keys`.
    ReservedSensitiveKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubtreeRule {
    pub path: &'static [&'static str],
    pub allow_null: bool,
    pub max_bytes: usize,
    pub max_depth: usize,
    pub max_object_keys: usize,
    pub max_array_items: usize,
    pub max_string_bytes: usize,
    pub max_total_nodes: usize,
    pub allow_ws_escapes: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonLimits {
    pub max_bytes: usize,
    pub max_depth: usize,
    pub max_object_keys: usize,
    pub max_array_items: usize,
    pub max_string_bytes: usize,
    pub max_total_nodes: usize,
    pub require_object_root: bool,
    pub allow_ws_escapes: bool,
    pub subtree: Option<SubtreeRule>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JsonScanStats {
    pub max_depth: usize,
    pub total_nodes: usize,
    pub has_array: bool,
    pub saw_subtree_object: bool,
    pub saw_subtree_null: bool,
}

pub const IPC_HELLO_LIMITS: JsonLimits = JsonLimits {
    max_bytes: 4_096,
    max_depth: 2,
    max_object_keys: 8,
    max_array_items: 0,
    max_string_bytes: 256,
    max_total_nodes: 16,
    require_object_root: true,
    allow_ws_escapes: false,
    subtree: None,
};

pub const IPC_CONTROL_LIMITS: JsonLimits = JsonLimits {
    max_bytes: 1_024,
    max_depth: 2,
    max_object_keys: 8,
    max_array_items: 0,
    max_string_bytes: 256,
    max_total_nodes: 16,
    require_object_root: true,
    allow_ws_escapes: false,
    subtree: None,
};

pub const IPC_HELLO_ACK_LIMITS: JsonLimits = JsonLimits {
    max_bytes: MAX_IPC_FRAME_BYTES,
    max_depth: 12,
    max_object_keys: 64,
    max_array_items: 64,
    max_string_bytes: 8_192,
    max_total_nodes: 512,
    require_object_root: true,
    allow_ws_escapes: true,
    subtree: None,
};

pub const IPC_INVOKE_TOOL_LIMITS: JsonLimits = JsonLimits {
    max_bytes: MAX_IPC_FRAME_BYTES,
    max_depth: 18,
    max_object_keys: 64,
    max_array_items: 128,
    max_string_bytes: 128,
    max_total_nodes: 1_024,
    require_object_root: true,
    allow_ws_escapes: false,
    subtree: Some(SubtreeRule {
        path: &["arguments"],
        allow_null: false,
        max_bytes: MAX_TOOL_PAYLOAD_BYTES,
        max_depth: MAX_TOOL_PAYLOAD_DEPTH,
        max_object_keys: 64,
        max_array_items: 128,
        max_string_bytes: 16_384,
        max_total_nodes: 1_024,
        allow_ws_escapes: true,
    }),
};

pub const IPC_TOOL_RESULT_LIMITS: JsonLimits = JsonLimits {
    max_bytes: MAX_IPC_FRAME_BYTES,
    max_depth: 18,
    max_object_keys: 64,
    max_array_items: 128,
    max_string_bytes: 256,
    max_total_nodes: 1_024,
    require_object_root: true,
    allow_ws_escapes: false,
    subtree: Some(SubtreeRule {
        path: &["payload"],
        allow_null: true,
        max_bytes: MAX_TOOL_PAYLOAD_BYTES,
        max_depth: MAX_TOOL_PAYLOAD_DEPTH,
        max_object_keys: 64,
        max_array_items: 128,
        max_string_bytes: 16_384,
        max_total_nodes: 1_024,
        allow_ws_escapes: true,
    }),
};

pub const STDIO_MCP_LIMITS: JsonLimits = JsonLimits {
    max_bytes: MAX_STDIO_LINE_BYTES,
    max_depth: 20,
    max_object_keys: 64,
    max_array_items: 128,
    max_string_bytes: 16_384,
    max_total_nodes: 1_024,
    require_object_root: true,
    allow_ws_escapes: true,
    subtree: Some(SubtreeRule {
        path: &["params", "arguments"],
        allow_null: false,
        max_bytes: MAX_TOOL_PAYLOAD_BYTES,
        max_depth: MAX_TOOL_PAYLOAD_DEPTH,
        max_object_keys: 64,
        max_array_items: 128,
        max_string_bytes: 16_384,
        max_total_nodes: 1_024,
        allow_ws_escapes: true,
    }),
};

pub const TOOL_PAYLOAD_ONLY_LIMITS: JsonLimits = JsonLimits {
    max_bytes: MAX_TOOL_PAYLOAD_BYTES,
    max_depth: MAX_TOOL_PAYLOAD_DEPTH,
    max_object_keys: 64,
    max_array_items: 128,
    max_string_bytes: 16_384,
    max_total_nodes: 1_024,
    require_object_root: true,
    allow_ws_escapes: true,
    subtree: None,
};

pub const LEDGER_JSON_LIMITS: JsonLimits = JsonLimits {
    max_bytes: 4_096,
    max_depth: 3,
    max_object_keys: 16,
    max_array_items: 0,
    max_string_bytes: 256,
    max_total_nodes: 32,
    require_object_root: true,
    allow_ws_escapes: false,
    subtree: None,
};

/// Maps all 30 frozen protocol fields to unique bit positions (`0..30`) with
/// zero heap allocation and zero collisions (§3.3(2)(e)).
const fn protocol_key_bit(decoded: &[u8]) -> Option<u64> {
    match decoded {
        b"type" => Some(1u64 << 0),
        b"ipc_protocol_version" => Some(1u64 << 1),
        b"bridge_id" => Some(1u64 << 2),
        b"parent_session_id" => Some(1u64 << 3),
        b"environment_id" => Some(1u64 << 4),
        b"connection_generation" => Some(1u64 << 5),
        b"capability" => Some(1u64 << 6),
        b"seq" => Some(1u64 << 7),
        b"request_seq" => Some(1u64 << 8),
        b"mcp_request_id" => Some(1u64 << 9),
        b"tool_name" => Some(1u64 << 10),
        b"arguments" => Some(1u64 << 11),
        b"target_request_seq" => Some(1u64 << 12),
        b"reason" => Some(1u64 << 13),
        b"ok" => Some(1u64 << 14),
        b"tools" => Some(1u64 << 15),
        b"name" => Some(1u64 << 16),
        b"description" => Some(1u64 << 17),
        b"input_schema" => Some(1u64 << 18),
        b"payload" => Some(1u64 << 19),
        b"error_code" => Some(1u64 << 20),
        b"error_message" => Some(1u64 << 21),
        b"jsonrpc" => Some(1u64 << 22),
        b"id" => Some(1u64 << 23),
        b"method" => Some(1u64 << 24),
        b"params" => Some(1u64 << 25),
        b"protocolVersion" => Some(1u64 << 26),
        b"capabilities" => Some(1u64 << 27),
        b"clientInfo" => Some(1u64 << 28),
        b"requestId" => Some(1u64 << 29),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct KeySpan {
    start: u32,
    len: u16,
    decoded_hash16: u16,
}

impl KeySpan {
    const EMPTY: Self = Self {
        start: 0,
        len: 0,
        decoded_hash16: 0,
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContainerKind {
    Object,
    Array,
}

#[derive(Clone, Copy)]
struct ContainerFrame {
    kind: ContainerKind,
    count: usize,
    keys_base: usize,
    seen_protocol_keys: u64,
    matched_prefix_step: bool,
    is_subtree_root: bool,
}

impl ContainerFrame {
    const EMPTY: Self = Self {
        kind: ContainerKind::Object,
        count: 0,
        keys_base: 0,
        seen_protocol_keys: 0,
        matched_prefix_step: false,
        is_subtree_root: false,
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    RootValue,
    ObjectKeyOrEnd,
    ObjectKey,
    ObjectColon,
    ArrayValueOrEnd,
    Value,
    ObjectCommaOrEnd,
    ArrayCommaOrEnd,
    Eof,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingSubtreeMatch {
    None,
    Prefix,
    Leaf,
}

#[derive(Clone, Copy)]
struct SubtreeActive {
    base_depth: usize,
    start_offset: usize,
    nodes: usize,
    rule: SubtreeRule,
}

/// Zero-allocation streaming UTF-8 decoder over already-validated JSON string
/// content bytes (without surrounding quotes).
struct DecodedJsonBytes<'a> {
    raw: &'a [u8],
    pos: usize,
    utf8_buf: [u8; 4],
    utf8_idx: u8,
    utf8_len: u8,
}

impl<'a> DecodedJsonBytes<'a> {
    fn new(raw: &'a [u8]) -> Self {
        Self {
            raw,
            pos: 0,
            utf8_buf: [0; 4],
            utf8_idx: 0,
            utf8_len: 0,
        }
    }
}

fn parse_hex4(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 {
        return None;
    }
    let mut val = 0u16;
    for &b in &bytes[..4] {
        let digit = match b {
            b'0'..=b'9' => (b - b'0') as u16,
            b'a'..=b'f' => (b - b'a' + 10) as u16,
            b'A'..=b'F' => (b - b'A' + 10) as u16,
            _ => return None,
        };
        val = (val << 4) | digit;
    }
    Some(val)
}

impl Iterator for DecodedJsonBytes<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<u8> {
        if self.utf8_idx < self.utf8_len {
            let b = self.utf8_buf[self.utf8_idx as usize];
            self.utf8_idx += 1;
            return Some(b);
        }
        if self.pos >= self.raw.len() {
            return None;
        }
        let b = self.raw[self.pos];
        if b != b'\\' {
            self.pos += 1;
            return Some(b);
        }
        if self.pos + 1 >= self.raw.len() {
            return None;
        }
        let esc = self.raw[self.pos + 1];
        match esc {
            b'"' | b'\\' | b'/' => {
                self.pos += 2;
                Some(esc)
            }
            b't' => {
                self.pos += 2;
                Some(b'\t')
            }
            b'n' => {
                self.pos += 2;
                Some(b'\n')
            }
            b'r' => {
                self.pos += 2;
                Some(b'\r')
            }
            b'u' => {
                let cu = parse_hex4(&self.raw[self.pos + 2..])?;
                let ch = if (0xD800..=0xDBFF).contains(&cu) {
                    let low = parse_hex4(&self.raw[self.pos + 8..])?;
                    self.pos += 12;
                    let scalar = 0x1_0000 + (((cu as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                    char::from_u32(scalar)?
                } else {
                    self.pos += 6;
                    char::from_u32(cu as u32)?
                };
                let encoded = ch.encode_utf8(&mut self.utf8_buf);
                self.utf8_len = encoded.len() as u8;
                self.utf8_idx = 1;
                Some(self.utf8_buf[0])
            }
            _ => None,
        }
    }
}

#[inline]
fn is_json_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

#[inline]
fn is_json_delimiter(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}')
}

#[inline]
fn fnv1a_step(hash: u32, byte: u8) -> u32 {
    (hash ^ (byte as u32)).wrapping_mul(16_777_619)
}

#[inline]
fn fold_hash16(hash: u32) -> u16 {
    ((hash ^ (hash >> 16)) & 0xffff) as u16
}

struct KeyDecodeCapture {
    buf: [u8; MAX_PROTOCOL_KEY_BYTES],
    len: usize,
    overflow: bool,
    fnv: u32,
}

impl KeyDecodeCapture {
    fn new() -> Self {
        Self {
            buf: [0; MAX_PROTOCOL_KEY_BYTES],
            len: 0,
            overflow: false,
            fnv: 2_166_136_261,
        }
    }

    #[inline]
    fn push_byte(&mut self, b: u8) {
        self.fnv = fnv1a_step(self.fnv, b);
        if self.len < MAX_PROTOCOL_KEY_BYTES {
            self.buf[self.len] = b;
            self.len += 1;
        } else {
            self.overflow = true;
        }
    }

    #[inline]
    fn push_char(&mut self, ch: char) {
        let mut tmp = [0u8; 4];
        for &b in ch.encode_utf8(&mut tmp).as_bytes() {
            self.push_byte(b);
        }
    }
}

/// Scans a JSON string starting at opening `"` (`input[*pos] == b'"'`).
/// Returns `(raw_content_start, raw_content_end)` excluding quotes, and
/// optionally populates `KeyDecodeCapture` without any heap allocation.
fn scan_json_string(
    input: &[u8],
    pos: &mut usize,
    max_raw_bytes: usize,
    allow_ws_escapes: bool,
    mut key_capture: Option<&mut KeyDecodeCapture>,
) -> Result<(usize, usize), JsonLimitError> {
    debug_assert_eq!(input[*pos], b'"');
    *pos += 1;
    let content_start = *pos;
    let mut raw_len: usize = 0;

    while *pos < input.len() {
        let b = input[*pos];
        if b == b'"' {
            let content_end = *pos;
            *pos += 1;
            return Ok((content_start, content_end));
        }
        if b < 0x20 {
            return Err(JsonLimitError::UnescapedControlChar);
        }
        if b == b'\\' {
            if *pos + 1 >= input.len() {
                return Err(JsonLimitError::TruncatedEscape);
            }
            let esc = input[*pos + 1];
            match esc {
                b'"' | b'\\' | b'/' => {
                    raw_len = raw_len.saturating_add(2);
                    if raw_len > max_raw_bytes {
                        return Err(JsonLimitError::MaxStringBytesExceeded);
                    }
                    if let Some(cap) = key_capture.as_deref_mut() {
                        cap.push_byte(esc);
                    }
                    *pos += 2;
                }
                b't' | b'n' | b'r' => {
                    if !allow_ws_escapes {
                        return Err(JsonLimitError::DisallowedControlChar);
                    }
                    raw_len = raw_len.saturating_add(2);
                    if raw_len > max_raw_bytes {
                        return Err(JsonLimitError::MaxStringBytesExceeded);
                    }
                    if let Some(cap) = key_capture.as_deref_mut() {
                        let decoded = match esc {
                            b't' => b'\t',
                            b'n' => b'\n',
                            _ => b'\r',
                        };
                        cap.push_byte(decoded);
                    }
                    *pos += 2;
                }
                b'b' | b'f' => {
                    return Err(JsonLimitError::DisallowedControlChar);
                }
                b'u' => {
                    if *pos + 6 > input.len() {
                        return Err(JsonLimitError::InvalidUnicodeEscape);
                    }
                    let cu = parse_hex4(&input[*pos + 2..*pos + 6])
                        .ok_or(JsonLimitError::InvalidUnicodeEscape)?;
                    if cu == 0x0000 || cu == 0x007F {
                        return Err(JsonLimitError::DisallowedControlChar);
                    }
                    if (0x0001..=0x001F).contains(&cu) {
                        if matches!(cu, 0x0009 | 0x000A | 0x000D) && allow_ws_escapes {
                            raw_len = raw_len.saturating_add(6);
                            if raw_len > max_raw_bytes {
                                return Err(JsonLimitError::MaxStringBytesExceeded);
                            }
                            if let Some(cap) = key_capture.as_deref_mut() {
                                cap.push_byte(cu as u8);
                            }
                            *pos += 6;
                        } else {
                            return Err(JsonLimitError::DisallowedControlChar);
                        }
                    } else if (0xDC00..=0xDFFF).contains(&cu) {
                        return Err(JsonLimitError::InvalidSurrogatePair);
                    } else if (0xD800..=0xDBFF).contains(&cu) {
                        if *pos + 12 > input.len()
                            || input[*pos + 6] != b'\\'
                            || input[*pos + 7] != b'u'
                        {
                            return Err(JsonLimitError::InvalidSurrogatePair);
                        }
                        let low = parse_hex4(&input[*pos + 8..*pos + 12])
                            .ok_or(JsonLimitError::InvalidSurrogatePair)?;
                        if !(0xDC00..=0xDFFF).contains(&low) {
                            return Err(JsonLimitError::InvalidSurrogatePair);
                        }
                        raw_len = raw_len.saturating_add(12);
                        if raw_len > max_raw_bytes {
                            return Err(JsonLimitError::MaxStringBytesExceeded);
                        }
                        if let Some(cap) = key_capture.as_deref_mut() {
                            let scalar =
                                0x1_0000 + (((cu as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            let ch = char::from_u32(scalar)
                                .ok_or(JsonLimitError::InvalidSurrogatePair)?;
                            cap.push_char(ch);
                        }
                        *pos += 12;
                    } else {
                        raw_len = raw_len.saturating_add(6);
                        if raw_len > max_raw_bytes {
                            return Err(JsonLimitError::MaxStringBytesExceeded);
                        }
                        if let Some(cap) = key_capture.as_deref_mut() {
                            let ch = char::from_u32(cu as u32)
                                .ok_or(JsonLimitError::InvalidUnicodeEscape)?;
                            cap.push_char(ch);
                        }
                        *pos += 6;
                    }
                }
                _ => return Err(JsonLimitError::InvalidEscape),
            }
        } else {
            if b == 0x7F {
                return Err(JsonLimitError::DisallowedControlChar);
            }
            raw_len = raw_len.saturating_add(1);
            if raw_len > max_raw_bytes {
                return Err(JsonLimitError::MaxStringBytesExceeded);
            }
            if let Some(cap) = key_capture.as_deref_mut() {
                cap.push_byte(b);
            }
            *pos += 1;
        }
    }

    Err(JsonLimitError::TruncatedString)
}

fn scan_json_number(input: &[u8], pos: &mut usize) -> Result<(), JsonLimitError> {
    let start = *pos;
    let mut num_len = 0usize;

    let advance = |p: &mut usize, nlen: &mut usize| -> Result<u8, JsonLimitError> {
        if *nlen >= MAX_JSON_NUMBER_BYTES {
            return Err(JsonLimitError::NumberTooLong);
        }
        let b = input[*p];
        *p += 1;
        *nlen += 1;
        Ok(b)
    };

    let mut is_neg = false;
    let mut is_float = false;

    if *pos < input.len() && input[*pos] == b'-' {
        advance(pos, &mut num_len)?;
        is_neg = true;
        if *pos >= input.len() || !input[*pos].is_ascii_digit() {
            return Err(JsonLimitError::InvalidNumber);
        }
    }

    if *pos >= input.len() || !input[*pos].is_ascii_digit() {
        return Err(JsonLimitError::InvalidNumber);
    }

    if input[*pos] == b'0' {
        advance(pos, &mut num_len)?;
        if *pos < input.len() && input[*pos].is_ascii_digit() {
            return Err(JsonLimitError::InvalidNumber);
        }
    } else {
        advance(pos, &mut num_len)?;
        while *pos < input.len() && input[*pos].is_ascii_digit() {
            advance(pos, &mut num_len)?;
        }
    }

    if *pos < input.len() && input[*pos] == b'.' {
        is_float = true;
        advance(pos, &mut num_len)?;
        if *pos >= input.len() || !input[*pos].is_ascii_digit() {
            return Err(JsonLimitError::InvalidNumber);
        }
        while *pos < input.len() && input[*pos].is_ascii_digit() {
            advance(pos, &mut num_len)?;
        }
    }

    if *pos < input.len() && matches!(input[*pos], b'e' | b'E') {
        is_float = true;
        advance(pos, &mut num_len)?;
        if *pos < input.len() && matches!(input[*pos], b'+' | b'-') {
            advance(pos, &mut num_len)?;
        }
        if *pos >= input.len() || !input[*pos].is_ascii_digit() {
            return Err(JsonLimitError::InvalidNumber);
        }
        let mut exp_abs = 0u32;
        while *pos < input.len() && input[*pos].is_ascii_digit() {
            let d = advance(pos, &mut num_len)?;
            exp_abs = exp_abs.saturating_mul(10).saturating_add((d - b'0') as u32);
            if exp_abs > MAX_JSON_EXPONENT_ABS {
                return Err(JsonLimitError::NumberOutOfRange);
            }
        }
    }

    if *pos < input.len() && !is_json_delimiter(input[*pos]) {
        return Err(JsonLimitError::InvalidNumber);
    }

    let slice =
        std::str::from_utf8(&input[start..*pos]).map_err(|_| JsonLimitError::InvalidNumber)?;
    if is_float {
        let v = slice
            .parse::<f64>()
            .map_err(|_| JsonLimitError::NumberOutOfRange)?;
        if !v.is_finite() {
            return Err(JsonLimitError::NumberOutOfRange);
        }
    } else if is_neg {
        slice
            .parse::<i64>()
            .map_err(|_| JsonLimitError::NumberOutOfRange)?;
    } else {
        slice
            .parse::<u64>()
            .map_err(|_| JsonLimitError::NumberOutOfRange)?;
    }
    Ok(())
}

fn scan_literal(input: &[u8], pos: &mut usize, expected: &[u8]) -> Result<(), JsonLimitError> {
    if input.get(*pos..*pos + expected.len()) != Some(expected) {
        return Err(JsonLimitError::InvalidLiteral);
    }
    *pos += expected.len();
    if *pos < input.len() && !is_json_delimiter(input[*pos]) {
        return Err(JsonLimitError::InvalidLiteral);
    }
    Ok(())
}

/// Key policy applied by the fixed-stack scanner to every object key it
/// decodes, at every nesting depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SensitiveKeyPolicy {
    /// Structural / duplicate-key / subtree limits only (wire paths).
    Allow,
    /// Additionally fail closed on any key equal (ASCII case-insensitive,
    /// after escape decoding) to a reserved sensitive key (§3.5, B2).
    RejectReserved,
}

/// Zero-recursion, zero-heap-allocation, fixed-stack single-pass JSON lexical,
/// structural, duplicate-key (decoded UTF-8 normalized across all 30 protocol
/// fields and all JSON objects), and subtree limit scanner (§3.3(2)).
pub fn validate_json_limits_before_parse(
    input: &[u8],
    limits: &JsonLimits,
) -> Result<JsonScanStats, JsonLimitError> {
    scan_json_with_policy(input, limits, SensitiveKeyPolicy::Allow)
}

/// Strict variant used for tool payload sanitization (§3.5, B2): enforces all
/// `limits` AND rejects any object key at ANY nesting depth (inside nested
/// objects and inside arrays, to arbitrary depth within the fixed limits)
/// that equals a reserved sensitive key after escape / `\uXXXX` decoding and
/// ASCII case folding. Depth / node / byte overflows remain fail-closed via
/// the same fixed stack (`MAX_SCANNER_STACK_DEPTH`), never unbounded recursion.
pub fn validate_json_limits_rejecting_sensitive_keys(
    input: &[u8],
    limits: &JsonLimits,
) -> Result<JsonScanStats, JsonLimitError> {
    scan_json_with_policy(input, limits, SensitiveKeyPolicy::RejectReserved)
}

fn scan_json_with_policy(
    input: &[u8],
    limits: &JsonLimits,
    sensitive_keys: SensitiveKeyPolicy,
) -> Result<JsonScanStats, JsonLimitError> {
    if input.len() > limits.max_bytes {
        return Err(JsonLimitError::MaxBytesExceeded);
    }
    if limits.max_depth == 0
        || limits.max_depth > MAX_SCANNER_STACK_DEPTH
        || limits.max_total_nodes == 0
        || limits.max_total_nodes > MAX_OPEN_KEY_SPANS
    {
        return Err(JsonLimitError::InvalidConfig);
    }
    if let Some(rule) = limits.subtree
        && (rule.path.is_empty()
            || rule.path.len() > 2
            || rule.max_depth == 0
            || rule.max_depth > MAX_SCANNER_STACK_DEPTH
            || rule.max_total_nodes == 0
            || rule.max_total_nodes > MAX_OPEN_KEY_SPANS)
    {
        return Err(JsonLimitError::InvalidConfig);
    }
    if std::str::from_utf8(input).is_err() {
        return Err(JsonLimitError::InvalidUtf8);
    }

    let mut stack = [ContainerFrame::EMPTY; MAX_SCANNER_STACK_DEPTH];
    let mut depth: usize = 0;

    let mut open_key_spans = [KeySpan::EMPTY; MAX_OPEN_KEY_SPANS];
    let mut keys_len: usize = 0;

    let mut stats = JsonScanStats::default();
    let mut expect = Expect::RootValue;
    let mut pos: usize = 0;

    let mut path_matched_len: usize = 0;
    let mut pending_match = PendingSubtreeMatch::None;
    let mut subtree: Option<SubtreeActive> = None;

    let check_subtree_bytes =
        |cur_pos: usize, st: &Option<SubtreeActive>| -> Result<(), JsonLimitError> {
            if let Some(active) = st
                && cur_pos.saturating_sub(active.start_offset) > active.rule.max_bytes
            {
                return Err(JsonLimitError::SubtreeMaxBytesExceeded);
            }
            Ok(())
        };

    loop {
        while pos < input.len() && is_json_ws(input[pos]) {
            pos += 1;
        }
        check_subtree_bytes(pos, &subtree)?;

        if expect == Expect::Eof {
            if pos < input.len() {
                return Err(JsonLimitError::TrailingCharacters);
            }
            return Ok(stats);
        }

        if pos >= input.len() {
            return Err(JsonLimitError::UnexpectedEof);
        }

        let b = input[pos];
        let active_max_object_keys = subtree
            .as_ref()
            .map_or(limits.max_object_keys, |s| s.rule.max_object_keys);
        let active_max_array_items = subtree
            .as_ref()
            .map_or(limits.max_array_items, |s| s.rule.max_array_items);
        let active_max_string_bytes = subtree
            .as_ref()
            .map_or(limits.max_string_bytes, |s| s.rule.max_string_bytes);
        let active_allow_ws = subtree
            .as_ref()
            .map_or(limits.allow_ws_escapes, |s| s.rule.allow_ws_escapes);

        match expect {
            Expect::RootValue => {
                if limits.require_object_root && b != b'{' {
                    return Err(JsonLimitError::RootMustBeObject);
                }
                expect = Expect::Value;
                continue;
            }
            Expect::ObjectKeyOrEnd => {
                if b == b'}' {
                    pos += 1;
                    debug_assert!(depth > 0);
                    depth -= 1;
                    let popped = stack[depth];
                    if popped.kind != ContainerKind::Object {
                        return Err(JsonLimitError::MismatchedDelimiter);
                    }
                    keys_len = popped.keys_base;
                    if popped.matched_prefix_step {
                        path_matched_len -= 1;
                    }
                    if popped.is_subtree_root {
                        check_subtree_bytes(pos, &subtree)?;
                        subtree = None;
                    }
                    expect = if depth == 0 {
                        Expect::Eof
                    } else if stack[depth - 1].kind == ContainerKind::Object {
                        Expect::ObjectCommaOrEnd
                    } else {
                        Expect::ArrayCommaOrEnd
                    };
                } else if b == b'"' {
                    expect = Expect::ObjectKey;
                    continue;
                } else {
                    return Err(JsonLimitError::ExpectedObjectKeyOrEnd);
                }
            }
            Expect::ObjectKey => {
                if b == b'}' {
                    return Err(JsonLimitError::TrailingComma);
                }
                if b != b'"' {
                    return Err(JsonLimitError::ExpectedObjectKey);
                }
                debug_assert!(depth > 0);
                let frame = &mut stack[depth - 1];
                if frame.count >= active_max_object_keys {
                    return Err(JsonLimitError::MaxObjectKeysExceeded);
                }
                if stats.total_nodes >= limits.max_total_nodes || keys_len >= MAX_OPEN_KEY_SPANS {
                    return Err(JsonLimitError::MaxTotalNodesExceeded);
                }
                if let Some(ref st) = subtree
                    && st.nodes >= st.rule.max_total_nodes
                {
                    return Err(JsonLimitError::MaxTotalNodesExceeded);
                }

                let mut cap = KeyDecodeCapture::new();
                let (key_start, key_end) = scan_json_string(
                    input,
                    &mut pos,
                    active_max_string_bytes,
                    active_allow_ws,
                    Some(&mut cap),
                )?;
                check_subtree_bytes(pos, &subtree)?;

                // Reserved sensitive-key rejection at EVERY depth (B2). The
                // key is already escape / `\uXXXX` decoded into `cap.buf`;
                // keys longer than the capture buffer (every reserved key is
                // far shorter) can never equal one, so `cap.overflow` is safe
                // to skip.
                if sensitive_keys == SensitiveKeyPolicy::RejectReserved
                    && !cap.overflow
                    && is_reserved_sensitive_key(&cap.buf[..cap.len])
                {
                    return Err(JsonLimitError::ReservedSensitiveKey);
                }

                let cur_raw = &input[key_start..key_end];
                let cur_hash16 = fold_hash16(cap.fnv);

                // 1. O(1) protocol field bitmask check (30 frozen protocol fields).
                if !cap.overflow
                    && let Some(bit) = protocol_key_bit(&cap.buf[..cap.len])
                {
                    if frame.seen_protocol_keys & bit != 0 {
                        return Err(JsonLimitError::DuplicateKey);
                    }
                    frame.seen_protocol_keys |= bit;
                }

                // 2. Full-object exact decoded duplicate-key check across all spans in this object.
                for prev in &open_key_spans[frame.keys_base..keys_len] {
                    if prev.decoded_hash16 == cur_hash16 {
                        let prev_start = prev.start as usize;
                        let prev_end = prev_start + prev.len as usize;
                        if DecodedJsonBytes::new(&input[prev_start..prev_end])
                            .eq(DecodedJsonBytes::new(cur_raw))
                        {
                            return Err(JsonLimitError::DuplicateKey);
                        }
                    }
                }

                if keys_len >= MAX_OPEN_KEY_SPANS {
                    return Err(JsonLimitError::MaxTotalNodesExceeded);
                }
                open_key_spans[keys_len] = KeySpan {
                    start: key_start as u32,
                    len: (key_end - key_start) as u16,
                    decoded_hash16: cur_hash16,
                };
                keys_len += 1;
                frame.count += 1;

                // Check subtree rule matching using decoded key bytes.
                pending_match = PendingSubtreeMatch::None;
                if subtree.is_none()
                    && let Some(rule) = limits.subtree
                    && depth == path_matched_len + 1
                    && !cap.overflow
                    && &cap.buf[..cap.len] == rule.path[path_matched_len].as_bytes()
                {
                    if path_matched_len + 1 == rule.path.len() {
                        pending_match = PendingSubtreeMatch::Leaf;
                    } else {
                        pending_match = PendingSubtreeMatch::Prefix;
                    }
                }

                expect = Expect::ObjectColon;
            }
            Expect::ObjectColon => {
                if b != b':' {
                    return Err(JsonLimitError::ExpectedColon);
                }
                pos += 1;
                expect = Expect::Value;
            }
            Expect::ArrayValueOrEnd => {
                if b == b']' {
                    pos += 1;
                    debug_assert!(depth > 0);
                    depth -= 1;
                    let popped = stack[depth];
                    if popped.kind != ContainerKind::Array {
                        return Err(JsonLimitError::MismatchedDelimiter);
                    }
                    expect = if depth == 0 {
                        Expect::Eof
                    } else if stack[depth - 1].kind == ContainerKind::Object {
                        Expect::ObjectCommaOrEnd
                    } else {
                        Expect::ArrayCommaOrEnd
                    };
                } else if b == b',' {
                    return Err(JsonLimitError::UnexpectedToken);
                } else {
                    debug_assert!(depth > 0);
                    if stack[depth - 1].count >= active_max_array_items {
                        return Err(JsonLimitError::MaxArrayItemsExceeded);
                    }
                    stack[depth - 1].count += 1;
                    expect = Expect::Value;
                    continue;
                }
            }
            Expect::Value => {
                if b == b']' || b == b'}' {
                    return Err(JsonLimitError::TrailingComma);
                }
                let matched = pending_match;
                pending_match = PendingSubtreeMatch::None;

                // Handle subtree leaf constraints before consuming the value.
                let mut activate_subtree_root = false;
                if matched == PendingSubtreeMatch::Leaf {
                    let rule = limits.subtree.expect("leaf match requires subtree rule");
                    if b == b'n' {
                        if !rule.allow_null {
                            return Err(JsonLimitError::SubtreeMustBeObject);
                        }
                        if stats.total_nodes >= limits.max_total_nodes {
                            return Err(JsonLimitError::MaxTotalNodesExceeded);
                        }
                        stats.total_nodes += 1;
                        scan_literal(input, &mut pos, b"null")?;
                        stats.saw_subtree_null = true;
                        expect = if depth == 0 {
                            Expect::Eof
                        } else if stack[depth - 1].kind == ContainerKind::Object {
                            Expect::ObjectCommaOrEnd
                        } else {
                            Expect::ArrayCommaOrEnd
                        };
                        continue;
                    } else if b == b'{' {
                        stats.saw_subtree_object = true;
                        subtree = Some(SubtreeActive {
                            base_depth: depth,
                            start_offset: pos,
                            nodes: 0,
                            rule,
                        });
                        activate_subtree_root = true;
                    } else {
                        return Err(JsonLimitError::SubtreeMustBeObject);
                    }
                }

                // Count value node against global and active subtree limits.
                if stats.total_nodes >= limits.max_total_nodes {
                    return Err(JsonLimitError::MaxTotalNodesExceeded);
                }
                if let Some(ref mut st) = subtree {
                    if st.nodes >= st.rule.max_total_nodes {
                        return Err(JsonLimitError::MaxTotalNodesExceeded);
                    }
                    st.nodes += 1;
                }
                stats.total_nodes += 1;

                match b {
                    b'{' => {
                        let next_depth = depth + 1;
                        let within_outer =
                            next_depth <= limits.max_depth && next_depth <= MAX_SCANNER_STACK_DEPTH;
                        let within_subtree = match subtree {
                            Some(ref st) => (next_depth - st.base_depth) <= st.rule.max_depth,
                            None => true,
                        };
                        if !within_outer || !within_subtree {
                            return Err(JsonLimitError::MaxDepthExceeded);
                        }
                        let matched_prefix_step = matched == PendingSubtreeMatch::Prefix;
                        if matched_prefix_step {
                            path_matched_len += 1;
                        }
                        stack[depth] = ContainerFrame {
                            kind: ContainerKind::Object,
                            count: 0,
                            keys_base: keys_len,
                            seen_protocol_keys: 0,
                            matched_prefix_step,
                            is_subtree_root: activate_subtree_root,
                        };
                        depth = next_depth;
                        if depth > stats.max_depth {
                            stats.max_depth = depth;
                        }
                        pos += 1;
                        expect = Expect::ObjectKeyOrEnd;
                    }
                    b'[' => {
                        let active_arr_limit = subtree
                            .as_ref()
                            .map_or(limits.max_array_items, |s| s.rule.max_array_items);
                        if active_arr_limit == 0 {
                            return Err(JsonLimitError::MaxArrayItemsExceeded);
                        }
                        let next_depth = depth + 1;
                        let within_outer =
                            next_depth <= limits.max_depth && next_depth <= MAX_SCANNER_STACK_DEPTH;
                        let within_subtree = match subtree {
                            Some(ref st) => (next_depth - st.base_depth) <= st.rule.max_depth,
                            None => true,
                        };
                        if !within_outer || !within_subtree {
                            return Err(JsonLimitError::MaxDepthExceeded);
                        }
                        stats.has_array = true;
                        stack[depth] = ContainerFrame {
                            kind: ContainerKind::Array,
                            count: 0,
                            keys_base: keys_len,
                            seen_protocol_keys: 0,
                            matched_prefix_step: false,
                            is_subtree_root: false,
                        };
                        depth = next_depth;
                        if depth > stats.max_depth {
                            stats.max_depth = depth;
                        }
                        pos += 1;
                        expect = Expect::ArrayValueOrEnd;
                    }
                    b'"' => {
                        let active_str_limit = subtree
                            .as_ref()
                            .map_or(limits.max_string_bytes, |s| s.rule.max_string_bytes);
                        let active_ws = subtree
                            .as_ref()
                            .map_or(limits.allow_ws_escapes, |s| s.rule.allow_ws_escapes);
                        scan_json_string(input, &mut pos, active_str_limit, active_ws, None)?;
                        check_subtree_bytes(pos, &subtree)?;
                        expect = if depth == 0 {
                            Expect::Eof
                        } else if stack[depth - 1].kind == ContainerKind::Object {
                            Expect::ObjectCommaOrEnd
                        } else {
                            Expect::ArrayCommaOrEnd
                        };
                    }
                    b'-' | b'0'..=b'9' => {
                        scan_json_number(input, &mut pos)?;
                        check_subtree_bytes(pos, &subtree)?;
                        expect = if depth == 0 {
                            Expect::Eof
                        } else if stack[depth - 1].kind == ContainerKind::Object {
                            Expect::ObjectCommaOrEnd
                        } else {
                            Expect::ArrayCommaOrEnd
                        };
                    }
                    b't' => {
                        scan_literal(input, &mut pos, b"true")?;
                        check_subtree_bytes(pos, &subtree)?;
                        expect = if depth == 0 {
                            Expect::Eof
                        } else if stack[depth - 1].kind == ContainerKind::Object {
                            Expect::ObjectCommaOrEnd
                        } else {
                            Expect::ArrayCommaOrEnd
                        };
                    }
                    b'f' => {
                        scan_literal(input, &mut pos, b"false")?;
                        check_subtree_bytes(pos, &subtree)?;
                        expect = if depth == 0 {
                            Expect::Eof
                        } else if stack[depth - 1].kind == ContainerKind::Object {
                            Expect::ObjectCommaOrEnd
                        } else {
                            Expect::ArrayCommaOrEnd
                        };
                    }
                    b'n' => {
                        scan_literal(input, &mut pos, b"null")?;
                        check_subtree_bytes(pos, &subtree)?;
                        expect = if depth == 0 {
                            Expect::Eof
                        } else if stack[depth - 1].kind == ContainerKind::Object {
                            Expect::ObjectCommaOrEnd
                        } else {
                            Expect::ArrayCommaOrEnd
                        };
                    }
                    _ => return Err(JsonLimitError::UnexpectedToken),
                }
            }
            Expect::ObjectCommaOrEnd => {
                if b == b',' {
                    pos += 1;
                    expect = Expect::ObjectKey;
                } else if b == b'}' {
                    pos += 1;
                    debug_assert!(depth > 0);
                    depth -= 1;
                    let popped = stack[depth];
                    if popped.kind != ContainerKind::Object {
                        return Err(JsonLimitError::MismatchedDelimiter);
                    }
                    keys_len = popped.keys_base;
                    if popped.matched_prefix_step {
                        path_matched_len -= 1;
                    }
                    if popped.is_subtree_root {
                        check_subtree_bytes(pos, &subtree)?;
                        subtree = None;
                    }
                    expect = if depth == 0 {
                        Expect::Eof
                    } else if stack[depth - 1].kind == ContainerKind::Object {
                        Expect::ObjectCommaOrEnd
                    } else {
                        Expect::ArrayCommaOrEnd
                    };
                } else if b == b']' {
                    return Err(JsonLimitError::MismatchedDelimiter);
                } else {
                    return Err(JsonLimitError::ExpectedCommaOrEnd);
                }
            }
            Expect::ArrayCommaOrEnd => {
                if b == b',' {
                    debug_assert!(depth > 0);
                    if stack[depth - 1].count >= active_max_array_items {
                        return Err(JsonLimitError::MaxArrayItemsExceeded);
                    }
                    stack[depth - 1].count += 1;
                    pos += 1;
                    expect = Expect::Value;
                } else if b == b']' {
                    pos += 1;
                    debug_assert!(depth > 0);
                    depth -= 1;
                    let popped = stack[depth];
                    if popped.kind != ContainerKind::Array {
                        return Err(JsonLimitError::MismatchedDelimiter);
                    }
                    expect = if depth == 0 {
                        Expect::Eof
                    } else if stack[depth - 1].kind == ContainerKind::Object {
                        Expect::ObjectCommaOrEnd
                    } else {
                        Expect::ArrayCommaOrEnd
                    };
                } else if b == b'}' {
                    return Err(JsonLimitError::MismatchedDelimiter);
                } else {
                    return Err(JsonLimitError::ExpectedCommaOrEnd);
                }
            }
            Expect::Eof => unreachable!(),
        }
    }
}

// ---------------------------------------------------------------------------
// Post-deserialize mandatory protocol validators & payload sanitization (§3.3/§3.5)
// ---------------------------------------------------------------------------

pub fn validate_hello_ack_invariants(ack: &BridgeIpcResponse) -> Result<(), ProtocolViolation> {
    let BridgeIpcResponse::HelloAck {
        ok,
        tools,
        error_code,
    } = ack
    else {
        return Err(ProtocolViolation::ExpectedHelloAck);
    };
    if *ok {
        if error_code.is_some() || tools.len() > MAX_BRIDGE_TOOLS {
            return Err(ProtocolViolation::InvalidHelloAckContract);
        }
        for tool in tools {
            if tool.name.is_empty() || tool.name.len() > 64 || !tool.input_schema.is_object() {
                return Err(ProtocolViolation::InvalidToolSpec);
            }
        }
    } else if !tools.is_empty() || error_code.is_none() {
        return Err(ProtocolViolation::InvalidHelloAckContract);
    }
    Ok(())
}

pub fn validate_ipc_response_invariants(
    resp: &BridgeIpcResponse,
    raw_len: usize,
    stats: &JsonScanStats,
) -> Result<(), ProtocolViolation> {
    match resp {
        BridgeIpcResponse::Pong { .. } | BridgeIpcResponse::Revoked { .. } => {
            if raw_len > 1_024 || stats.max_depth > 2 || stats.has_array || stats.total_nodes > 16 {
                return Err(ProtocolViolation::ControlFrameLimitsExceeded);
            }
            Ok(())
        }
        BridgeIpcResponse::ToolResult {
            ok,
            payload,
            error_code,
            error_message,
            ..
        } => {
            if *ok {
                if !payload.is_object() || error_code.is_some() || error_message.is_some() {
                    return Err(ProtocolViolation::InvalidToolResultContract);
                }
            } else {
                if !payload.is_null() {
                    return Err(ProtocolViolation::InvalidToolResultContract);
                }
                let Some(code) = error_code else {
                    return Err(ProtocolViolation::MissingErrorCode);
                };
                let code_str = code.as_str();
                if code_str.is_empty() || code_str.len() > BridgeToolErrorCode::MAX_WIRE_LEN {
                    return Err(ProtocolViolation::InvalidErrorCode);
                }
                let Some(msg) = error_message.as_deref() else {
                    return Err(ProtocolViolation::MissingErrorMessage);
                };
                if msg.is_empty() || msg.trim().is_empty() || msg.len() > 256 {
                    return Err(ProtocolViolation::InvalidErrorMessage);
                }
            }
            Ok(())
        }
        BridgeIpcResponse::HelloAck { .. } => Err(ProtocolViolation::UnexpectedHandshakeFrame),
    }
}

pub fn validate_ipc_request_invariants(
    req: &BridgeIpcRequest,
    raw_len: usize,
    stats: &JsonScanStats,
    last_request_seq: u64,
) -> Result<(), ProtocolViolation> {
    match req {
        BridgeIpcRequest::Ping { .. }
        | BridgeIpcRequest::CancelRequest { .. }
        | BridgeIpcRequest::Close { .. } => {
            if raw_len > 1_024 || stats.max_depth > 2 || stats.has_array || stats.total_nodes > 16 {
                return Err(ProtocolViolation::ControlFrameLimitsExceeded);
            }
            Ok(())
        }
        BridgeIpcRequest::InvokeTool {
            request_seq,
            tool_name,
            arguments,
            ..
        } => {
            if !arguments.is_object()
                || tool_name.is_empty()
                || tool_name.len() > 64
                || *request_seq <= last_request_seq
            {
                return Err(ProtocolViolation::InvalidRequestContract);
            }
            Ok(())
        }
        BridgeIpcRequest::Hello { .. } => Err(ProtocolViolation::UnexpectedHandshakeFrame),
    }
}

/// Validates a handler-produced tool payload before it is ever serialized to
/// IPC / stdio (§3.5): must be a JSON object, `<= MAX_TOOL_PAYLOAD_BYTES`,
/// within the fixed depth / node / string limits, and must not contain any
/// reserved sensitive key at ANY nesting depth (B2). The value is re-serialized
/// and scanned by the zero-recursion fixed-stack scanner with the strict key
/// policy, so nested objects, arrays, objects inside arrays and mixed
/// nesting are all covered with the same escape / case normalization, and any
/// limit overflow fails closed. The returned value is the unchanged input.
pub fn sanitize_tool_payload(value: Value) -> Result<Value, BridgeToolErrorCode> {
    let Value::Object(_) = value else {
        return Err(BridgeToolErrorCode::ExecutionFailed);
    };
    let bytes = serde_json::to_vec(&value).map_err(|_| BridgeToolErrorCode::ExecutionFailed)?;
    if bytes.len() > MAX_TOOL_PAYLOAD_BYTES {
        return Err(BridgeToolErrorCode::ExecutionFailed);
    }
    validate_json_limits_rejecting_sensitive_keys(&bytes, &TOOL_PAYLOAD_ONLY_LIMITS)
        .map_err(|_| BridgeToolErrorCode::ExecutionFailed)?;
    Ok(value)
}

pub fn sanitize_tool_outcome(request_seq: u64, outcome: BridgeToolOutcome) -> BridgeIpcResponse {
    match outcome {
        BridgeToolOutcome::Ok(value) => match sanitize_tool_payload(value) {
            Ok(sanitized) => BridgeIpcResponse::ToolResult {
                request_seq,
                ok: true,
                payload: sanitized,
                error_code: None,
                error_message: None,
            },
            Err(code) => BridgeIpcResponse::ToolResult {
                request_seq,
                ok: false,
                payload: Value::Null,
                error_code: Some(code),
                error_message: Some(code.static_message().to_owned()),
            },
        },
        BridgeToolOutcome::Err(code) => BridgeIpcResponse::ToolResult {
            request_seq,
            ok: false,
            payload: Value::Null,
            error_code: Some(code),
            error_message: Some(code.static_message().to_owned()),
        },
    }
}

// ---------------------------------------------------------------------------
// Bounded incremental stdio line reader (never calls read_line / lines, §3.5)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub enum BoundedStdioLine {
    Line(Vec<u8>),
    TooLong,
    Eof,
}

/// Reads at most `MAX_STDIO_LINE_BYTES + 1` bytes looking for `\n`.
/// Never uses `read_line`/`lines`, bounding memory and CPU on unterminated
/// streams. Strips optional trailing `\r`.
pub async fn read_bounded_stdio_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> io::Result<BoundedStdioLine> {
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(BoundedStdioLine::Eof);
            }
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(BoundedStdioLine::Line(std::mem::take(buf)));
        }

        if let Some(nl_idx) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + nl_idx > MAX_STDIO_LINE_BYTES {
                reader.consume(nl_idx + 1);
                buf.clear();
                return Ok(BoundedStdioLine::TooLong);
            }
            buf.extend_from_slice(&available[..nl_idx]);
            reader.consume(nl_idx + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(BoundedStdioLine::Line(std::mem::take(buf)));
        }

        let remaining_cap = (MAX_STDIO_LINE_BYTES + 1).saturating_sub(buf.len());
        if available.len() >= remaining_cap {
            reader.consume(remaining_cap);
            buf.clear();
            return Ok(BoundedStdioLine::TooLong);
        }
        buf.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
}

// ---------------------------------------------------------------------------
// Strict string-level path validation (§2.1 T3, §3.7)
// ---------------------------------------------------------------------------

pub fn validate_strict_absolute_path(path: &Path) -> Result<Vec<String>, BridgeError> {
    let raw = path.to_str().ok_or(BridgeError::PathValidationFailed)?;
    if raw.is_empty()
        || raw.len() > 4_096
        || !raw.starts_with('/')
        || raw.contains("//")
        || (raw.len() > 1 && raw.ends_with('/'))
        || raw.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return Err(BridgeError::PathValidationFailed);
    }
    let mut segments = Vec::new();
    for seg in raw[1..].split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(BridgeError::PathValidationFailed);
        }
        segments.push(seg.to_owned());
    }
    if segments.is_empty() {
        return Err(BridgeError::PathValidationFailed);
    }
    Ok(segments)
}

// ---------------------------------------------------------------------------
// Syscall traits (zero-escape ZST in prod; fake/procfs backends in #[cfg(test)])
// ---------------------------------------------------------------------------

trait FdCloseSyscalls {
    fn close_range(&self, first: u32, last: u32, flags: u32) -> Result<(), i32>;
    fn open_proc_self_fd(&self) -> Result<i32, i32>;
    fn lseek_zero(&self, dir_fd: i32) -> Result<(), i32>;
    fn getdents64(&self, dir_fd: i32, buf: &mut [u8]) -> Result<usize, i32>;
    fn close_fd(&self, fd: i32) -> Result<(), i32>;
}

trait FdAuditSyscalls {
    fn open_proc_self_fd(&self) -> Result<i32, i32>;
    fn getdents64(&self, dir_fd: i32, buf: &mut [u8]) -> Result<usize, i32>;
    fn close_fd(&self, fd: i32) -> Result<(), i32>;
    fn fcntl_getfd(&self, fd: i32) -> Result<i32, i32>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupAuditError {
    InvalidFixedFds,
    OpenProcSelfFdFailed(i32),
    GetdentsFailed(i32),
    InvalidFdEntry,
    UnexpectedInheritedFd(i32),
    MissingRequiredFd(i32),
    ScanDirCloseFailed(i32),
    ScanDirStillOpen,
    ScanDirVerifyFailed(i32),
}

trait ReaperBackend: Send + 'static {
    fn kill_process_group(&self, pgid: u32, sig: i32) -> Result<(), i32>;
    fn kill_pid(&self, pid: u32, sig: i32) -> Result<(), i32>;
    fn waitpid_nohang(&self, pid: u32) -> Result<WaitOutcome, i32>;
    fn probe_alive(&self, pid: u32, expected_starttime: u64) -> ProbeOutcome;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollExitOutcome {
    Exited,
    TimedOut,
    Error(i32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveProcStat {
    state: u8,
    ppid: u32,
    starttime_ticks: u64,
}

trait SweepProcessBackend {
    fn check_pidfd_supported(&self) -> Result<(), BridgeError>;
    fn current_boot_id(&self) -> Result<String, BridgeError>;
    fn current_euid(&self) -> u32;
    fn read_proc_stat(&self, pid: u32) -> Result<Option<LiveProcStat>, BridgeError>;
    fn read_proc_exe_dev_ino(&self, pid: u32) -> Result<Option<(u64, u64)>, BridgeError>;
    fn read_proc_uid(&self, pid: u32) -> Result<Option<u32>, BridgeError>;
    fn read_proc_cmdline(&self, pid: u32) -> Result<Option<Vec<Vec<u8>>>, BridgeError>;
    fn pidfd_open(&self, pid: u32) -> Result<Option<i32>, BridgeError>;
    fn pidfd_send_signal(&self, pidfd: i32, sig: i32) -> Result<bool, BridgeError>;
    fn poll_pidfd_exit(&self, pidfd: i32, timeout: Duration) -> PollExitOutcome;
    fn close_pidfd(&self, pidfd: i32);
}

/// Strictly parses a NUL-terminated ASCII decimal FD name from `linux_dirent64`.
fn parse_ascii_fd_name(name: &[u8]) -> Option<i32> {
    if name.is_empty() {
        return None;
    }
    let mut acc: i32 = 0;
    for &b in name {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as i32)?;
    }
    Some(acc)
}

/// Parses `linux_dirent64` entries in `buf[..nread]`, calling `on_fd` for each
/// non-`.`/`..` entry. Zero heap allocation, async-signal-safe.
fn parse_dirents64<F>(buf: &[u8], nread: usize, mut on_fd: F) -> Result<(), i32>
where
    F: FnMut(i32) -> Result<bool, i32>,
{
    let mut offset = 0usize;
    while offset < nread {
        if offset + 20 > nread {
            return Err(libc::EINVAL);
        }
        let reclen = u16::from_ne_bytes([buf[offset + 16], buf[offset + 17]]) as usize;
        if reclen < 20 || offset + reclen > nread {
            return Err(libc::EINVAL);
        }
        let name_area = &buf[offset + 19..offset + reclen];
        let Some(nul_pos) = name_area.iter().position(|&b| b == 0) else {
            return Err(libc::EINVAL);
        };
        let name = &name_area[..nul_pos];
        if name != b"." && name != b".." {
            let Some(fd) = parse_ascii_fd_name(name) else {
                return Err(libc::EINVAL);
            };
            if !on_fd(fd)? {
                return Ok(());
            }
        }
        offset += reclen;
    }
    Ok(())
}

/// Provably closes all file descriptors `>= 5` (100% async-signal-safe, zero
/// heap allocation). Uses `SYS_close_range(5, u32::MAX, 0)` first, falling back
/// ONLY on `ENOSYS` to `/proc/self/fd` `getdents64` + `lseek(0)` rewind.
/// Any failure (including non-`ENOSYS` `close_range` or closing `dir_fd`) fails closed.
fn close_fds_ge_5_with<S: FdCloseSyscalls>(sys: &S) -> Result<(), i32> {
    match sys.close_range(5, u32::MAX, 0) {
        Ok(()) => return Ok(()),
        Err(errno) if errno != libc::ENOSYS => return Err(errno),
        Err(_) => {}
    }

    let dir_fd = sys.open_proc_self_fd()?;
    let mut buf = [0u8; 4_096];
    let mut batch = [0i32; 64];

    let mut loop_res: Result<(), i32> = Err(libc::ELOOP);
    for _pass in 0..MAX_CLOSE_PASSES {
        if let Err(e) = sys.lseek_zero(dir_fd) {
            loop_res = Err(e);
            break;
        }
        let mut batch_len = 0usize;
        let mut scan_err: Option<i32> = None;

        loop {
            match sys.getdents64(dir_fd, &mut buf) {
                Ok(0) => break,
                Ok(nread) => {
                    if let Err(e) = parse_dirents64(&buf, nread, |fd| {
                        if fd >= 5 && fd != dir_fd {
                            batch[batch_len] = fd;
                            batch_len += 1;
                            if batch_len >= batch.len() {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    }) {
                        scan_err = Some(e);
                        break;
                    }
                    if batch_len >= batch.len() {
                        break;
                    }
                }
                Err(e) => {
                    scan_err = Some(e);
                    break;
                }
            }
        }

        if let Some(e) = scan_err {
            loop_res = Err(e);
            break;
        }
        if batch_len == 0 {
            loop_res = Ok(());
            break;
        }

        let mut close_err: Option<i32> = None;
        for &fd in &batch[..batch_len] {
            if let Err(e) = sys.close_fd(fd)
                && e != libc::EBADF
            {
                close_err = Some(e);
                break;
            }
        }
        if let Some(e) = close_err {
            loop_res = Err(e);
            break;
        }
    }

    let close_dir_res = sys.close_fd(dir_fd);
    loop_res.and(close_dir_res)
}

fn scan_proc_self_fd_entries<S: FdAuditSyscalls>(
    sys: &S,
    scan_dir_fd: i32,
    expected_ipc_fd: i32,
    expected_bootstrap_fd: i32,
) -> Result<(), StartupAuditError> {
    let mut buf = [0u8; 4_096];
    let mut saw_ipc = false;
    let mut saw_bootstrap = false;

    loop {
        let nread = sys
            .getdents64(scan_dir_fd, &mut buf)
            .map_err(StartupAuditError::GetdentsFailed)?;
        if nread == 0 {
            break;
        }
        let mut offset = 0usize;
        while offset < nread {
            if offset + 20 > nread {
                return Err(StartupAuditError::InvalidFdEntry);
            }
            let reclen = u16::from_ne_bytes([buf[offset + 16], buf[offset + 17]]) as usize;
            if reclen < 20 || offset + reclen > nread {
                return Err(StartupAuditError::InvalidFdEntry);
            }
            let name_area = &buf[offset + 19..offset + reclen];
            let Some(nul_pos) = name_area.iter().position(|&b| b == 0) else {
                return Err(StartupAuditError::InvalidFdEntry);
            };
            let name = &name_area[..nul_pos];
            if name != b"." && name != b".." {
                let fd = parse_ascii_fd_name(name).ok_or(StartupAuditError::InvalidFdEntry)?;
                if fd == expected_ipc_fd {
                    saw_ipc = true;
                } else if fd == expected_bootstrap_fd {
                    saw_bootstrap = true;
                } else if !(fd == 0 || fd == 1 || fd == 2 || fd == scan_dir_fd) {
                    return Err(StartupAuditError::UnexpectedInheritedFd(fd));
                }
            }
            offset += reclen;
        }
    }

    if !saw_ipc {
        return Err(StartupAuditError::MissingRequiredFd(expected_ipc_fd));
    }
    if !saw_bootstrap {
        return Err(StartupAuditError::MissingRequiredFd(expected_bootstrap_fd));
    }
    Ok(())
}

/// Stage-1 synchronous FD audit (§3.2(3), B7): unconditionally closes
/// `scan_dir_fd` and verifies `fcntl(scan_dir_fd, F_GETFD) == Err(EBADF)` on
/// ALL paths (both `Ok` and every `audit_err` path) before returning.
fn audit_startup_fds_with<S: FdAuditSyscalls>(
    sys: &S,
    ipc_fd: u32,
    bootstrap_fd: u32,
) -> Result<(), StartupAuditError> {
    if ipc_fd != FIXED_BRIDGE_IPC_FD || bootstrap_fd != FIXED_BRIDGE_BOOTSTRAP_FD {
        return Err(StartupAuditError::InvalidFixedFds);
    }
    let scan_dir_fd = sys
        .open_proc_self_fd()
        .map_err(StartupAuditError::OpenProcSelfFdFailed)?;

    let audit_res = scan_proc_self_fd_entries(
        sys,
        scan_dir_fd,
        FIXED_BRIDGE_IPC_FD as i32,
        FIXED_BRIDGE_BOOTSTRAP_FD as i32,
    );

    let close_res = sys.close_fd(scan_dir_fd);
    let ebadf_res = match sys.fcntl_getfd(scan_dir_fd) {
        Err(e) if e == libc::EBADF => Ok(()),
        Ok(_) => Err(StartupAuditError::ScanDirStillOpen),
        Err(e) => Err(StartupAuditError::ScanDirVerifyFailed(e)),
    };

    if let Err(e) = close_res {
        return Err(StartupAuditError::ScanDirCloseFailed(e));
    }
    ebadf_res?;
    audit_res?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Bootstrap payload codec (6 exact NUL-terminated segments, §3.1/§3.2)
// ---------------------------------------------------------------------------

struct ParsedBootstrap {
    bridge_id: String,
    parent_session_id: String,
    environment_id: String,
    connection_generation: u64,
    capability: String,
}

impl Drop for ParsedBootstrap {
    fn drop(&mut self) {
        // SAFETY: zeroing UTF-8 ASCII bytes in place before dropping `String`.
        unsafe {
            wipe_bytes(self.capability.as_bytes_mut());
        }
    }
}

fn encode_bootstrap_payload(
    bridge_id: &str,
    parent_session_id: &str,
    environment_id: &str,
    connection_generation: u64,
    capability_b64url: &str,
) -> Result<Vec<u8>, BridgeError> {
    let gen_str = connection_generation.to_string();
    for field in [
        bridge_id,
        parent_session_id,
        environment_id,
        gen_str.as_str(),
        capability_b64url,
    ] {
        if field.is_empty() || field.as_bytes().contains(&0) {
            return Err(BridgeError::InvalidConfig);
        }
    }
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(b"v1\0");
    out.extend_from_slice(bridge_id.as_bytes());
    out.push(0);
    out.extend_from_slice(parent_session_id.as_bytes());
    out.push(0);
    out.extend_from_slice(environment_id.as_bytes());
    out.push(0);
    out.extend_from_slice(gen_str.as_bytes());
    out.push(0);
    out.extend_from_slice(capability_b64url.as_bytes());
    out.push(0);
    if out.len() > MAX_BOOTSTRAP_BYTES {
        wipe_bytes(&mut out);
        return Err(BridgeError::InvalidConfig);
    }
    Ok(out)
}

fn parse_bootstrap_payload(bytes: &[u8]) -> Result<ParsedBootstrap, BridgeError> {
    if bytes.is_empty() || bytes.len() > MAX_BOOTSTRAP_BYTES || bytes.last() != Some(&0) {
        return Err(BridgeError::HandshakeFailed);
    }
    let body = &bytes[..bytes.len() - 1];
    let parts: Vec<&[u8]> = body.split(|&b| b == 0).collect();
    if parts.len() != 6 {
        return Err(BridgeError::HandshakeFailed);
    }
    if parts[0] != b"v1" {
        return Err(BridgeError::HandshakeFailed);
    }
    let bridge_id = std::str::from_utf8(parts[1])
        .map_err(|_| BridgeError::HandshakeFailed)?
        .to_owned();
    let parent_session_id = std::str::from_utf8(parts[2])
        .map_err(|_| BridgeError::HandshakeFailed)?
        .to_owned();
    let environment_id = std::str::from_utf8(parts[3])
        .map_err(|_| BridgeError::HandshakeFailed)?
        .to_owned();
    let gen_str = std::str::from_utf8(parts[4]).map_err(|_| BridgeError::HandshakeFailed)?;
    let connection_generation = gen_str
        .parse::<u64>()
        .map_err(|_| BridgeError::HandshakeFailed)?;
    let capability = std::str::from_utf8(parts[5])
        .map_err(|_| BridgeError::HandshakeFailed)?
        .to_owned();

    if bridge_id.is_empty()
        || bridge_id.len() > 128
        || parent_session_id.is_empty()
        || parent_session_id.len() > 128
        || environment_id.is_empty()
        || environment_id.len() > 128
        || connection_generation == 0
        || capability.is_empty()
        || capability.len() > 128
    {
        return Err(BridgeError::HandshakeFailed);
    }

    Ok(ParsedBootstrap {
        bridge_id,
        parent_session_id,
        environment_id,
        connection_generation,
        capability,
    })
}

/// Parses `/proc/<pid>/stat` safely even when `comm` contains spaces or `)`.
fn parse_proc_stat_bytes(data: &[u8]) -> Option<LiveProcStat> {
    let text = std::str::from_utf8(data).ok()?;
    let (_, after_comm) = text.rsplit_once(')')?;
    let mut iter = after_comm.split_ascii_whitespace();
    let state_str = iter.next()?;
    let state = *state_str.as_bytes().first()?;
    let ppid = iter.next()?.parse::<u32>().ok()?;
    // After ')': index 0 = field 3 (state), index 1 = field 4 (ppid), ..., index 19 = field 22 (starttime).
    let starttime_str = iter.nth(17)?;
    let starttime_ticks = starttime_str.parse::<u64>().ok()?;
    Some(LiveProcStat {
        state,
        ppid,
        starttime_ticks,
    })
}

/// Verifies `/proc/<pid>/cmdline` exact 6-segment Mode A invocation (§3.7, B6).
fn is_exact_bridge_cmdline(segments: &[Vec<u8>]) -> bool {
    segments.len() == 6
        && !segments[0].is_empty()
        && segments[1].as_slice() == b"mcp-bridge"
        && segments[2].as_slice() == b"--ipc-fd"
        && segments[3].as_slice() == b"3"
        && segments[4].as_slice() == b"--bootstrap-fd"
        && segments[5].as_slice() == b"4"
}

fn parse_proc_cmdline_bytes(raw: &[u8]) -> Vec<Vec<u8>> {
    if raw.is_empty() {
        return Vec::new();
    }
    let trimmed = raw.strip_suffix(b"\0").unwrap_or(raw);
    trimmed.split(|&b| b == 0).map(|s| s.to_vec()).collect()
}

// ---------------------------------------------------------------------------
// Linux-specific implementation (FD ops, PinnedRuntimeDir, IPC, Reaper, Sweep)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux_impl {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    /// RAII buffer wrapper that best-effort wipes its backing bytes via
    /// `wipe_bytes` on drop (including all early returns and error paths).
    pub(super) struct WipeVecGuard(pub(super) Vec<u8>);

    impl WipeVecGuard {
        pub(super) fn as_slice(&self) -> &[u8] {
            &self.0
        }
    }

    impl Drop for WipeVecGuard {
        fn drop(&mut self) {
            wipe_bytes(&mut self.0);
        }
    }

    /// Result of claiming one slot in a fixed table range (stable probing
    /// order, lowest global index first).
    enum HandoffSlotClaim {
        Inserted(usize),
        Existing,
        Full,
    }

    /// Outcome of the bounded full-table scan and duplicate reclamation
    /// (Astra revised plan B). The caller holds no reserved credit on entry;
    /// the variants encode the exact post-call credit state.
    enum HandoffFullScan {
        /// The requested key was already stored; caller holds 0 credit.
        Existing,
        /// A higher-index duplicate slot was cleared with an exact-token CAS;
        /// the cleared slot's credit was transferred directly to the caller
        /// (caller now holds 1 credit). Carries the reclaimed slot index so
        /// the final bounded wrap-up can preferably reuse it.
        ClearedWithCredit(usize),
        /// No admission: empty slot / changed low slot / failed CAS / failed
        /// second collection. Caller holds 0 credit and must reserve one
        /// before another normal attempt; carries an observed empty slot for
        /// the final bounded wrap-up.
        RetryNeedCredit { empty_slot: Option<usize> },
        /// Two-pass collection proved a common time point with all scanned
        /// slots occupied by distinct keys excluding the requested key; the
        /// caller has re-reserved 1 credit and must publish a real saturation
        /// event before releasing it.
        FullDistinctWithCredit,
    }

    /// Internal failure classification for the mutually exclusive
    /// cumulative counters in `HandoffResidualMetrics`.
    enum HandoffFailureKind {
        Saturated,
        Contention,
        TokenExhausted,
    }

    /// Packed slot layout: low 32 bits = pid, next 3 bits = reason tag
    /// (1..=7), top 29 bits = per-record ownership token. The token is the
    /// low 29 bits of the record's unique 64-bit `records_started` id. The
    /// token lets a claimant only clear the exact record it observed; token
    /// reuse is gated by the safe-token budget documented on the type.
    const HANDOFF_KEY_BITS: u32 = 35;
    const HANDOFF_KEY_MASK: u64 = (1u64 << HANDOFF_KEY_BITS) - 1;
    const HANDOFF_TOKEN_BITS: u32 = 29;
    const HANDOFF_TOKEN_MASK: u64 = (1u64 << HANDOFF_TOKEN_BITS) - 1;
    /// 29-bit ownership-token reuse period (`2^29`). A publication whose id
    /// is not within this period of the last safely drained id must not
    /// reuse a low-29-bit token that a stale observer could still compare.
    pub(super) const HANDOFF_TOKEN_PERIOD: u64 = 1u64 << HANDOFF_TOKEN_BITS;
    /// Maximum supported fixed-table size used by the stack scratch space of
    /// the full-table duplicate scan (production default is `64 + 1024`).
    const HANDOFF_MAX_SLOTS: usize = HANDOFF_FALLBACK_SLOTS + HANDOFF_OVERFLOW_SLOTS;
    /// Fixed stack hash-table size for full-table duplicate detection: 4096
    /// buckets, all 12 bits used via `>> HANDOFF_DUP_HASH_SHIFT`.
    pub(super) const HANDOFF_DUP_HASH_SLOTS: usize = 4096;
    /// `64 - 12 = 52`: maps the top 12 bits of the 64-bit mixed key onto the
    /// full `0..4096` bucket range (load factor `<= 1088 / 4096 = 26.56%`).
    pub(super) const HANDOFF_DUP_HASH_SHIFT: u32 = 52;
    /// Fixed upper bound on the bounded record main loop (plan B).
    pub(super) const MAX_RECORD_ATTEMPTS: usize = 8;

    // Test-only pause stages (all pause logic is `#[cfg(test)]`; production
    // calls compile to empty inline no-ops with no allocation or waiting).
    #[cfg(test)]
    pub(super) const HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT: u8 = 0;
    pub(super) const HANDOFF_STAGE_BEFORE_CONFIRM: u8 = 1;
    pub(super) const HANDOFF_STAGE_BEFORE_FAILURE_PUBLISH: u8 = 2;
    pub(super) const HANDOFF_STAGE_AFTER_RECLAIM_LOW_SLOT: u8 = 3;
    pub(super) const HANDOFF_STAGE_BEFORE_RECLAIM_LAST_SLOT: u8 = 4;
    pub(super) const HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN: u8 = 5;
    pub(super) const HANDOFF_STAGE_BEFORE_LAST_SLOT_CAS: u8 = 6;
    pub(super) const HANDOFF_STAGE_AFTER_LOW_SLOT_VERIFY_BEFORE_CLEAR: u8 = 7;
    pub(super) const HANDOFF_STAGE_BETWEEN_PASS1_AND_PASS2: u8 = 8;
    pub(super) const HANDOFF_STAGE_AFTER_RECLAIM_CREDIT_RELEASE: u8 = 9;
    pub(super) const HANDOFF_STAGE_BEFORE_FINAL_WRAPUP: u8 = 10;
    pub(super) const HANDOFF_STAGE_DRAIN_PROGRESS: u8 = 11;
    pub(super) const HANDOFF_STAGE_AFTER_RECLAIM_TRANSFER: u8 = 12;
    pub(super) const HANDOFF_STAGE_BEFORE_PEAK_UPDATE: u8 = 13;
    #[cfg(test)]
    pub(super) const HANDOFF_STAGE_BEFORE_PROBE_CAS: u8 = 14;
    pub(super) const HANDOFF_STAGE_FIRST_FINAL_REVIEW_SLOT: u8 = 15;
    pub(super) const HANDOFF_STAGE_SECOND_FINAL_REVIEW_SLOT: u8 = 16;
    #[cfg(test)]
    pub(super) const HANDOFF_STAGE_BEFORE_FINAL_ADMISSION: u8 = 17;

    #[cfg(test)]
    pub(super) const HANDOFF_STAGE_REAPER_POLL: u8 = 18;

    #[cfg(test)]
    mod handoff_test_pause {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Condvar, Mutex};
        use std::time::{Duration, Instant};

        /// One armed pause request: matched by stage, optional occurrence
        /// (attempt round / drain processed count), and optional thread tag.
        /// Each request triggers at most once and is released independently,
        /// so multiple writers and drains can be held at distinct points.
        pub(crate) struct PauseRequest {
            stage: u8,
            occurrence: Option<u64>,
            target_tag: Option<u32>,
            triggered: AtomicBool,
            gate: Mutex<bool>,
            cvar: Condvar,
        }

        impl PauseRequest {
            fn new(stage: u8, occurrence: Option<u64>, target_tag: Option<u32>) -> Self {
                Self {
                    stage,
                    occurrence,
                    target_tag,
                    triggered: AtomicBool::new(false),
                    gate: Mutex::new(false),
                    cvar: Condvar::new(),
                }
            }

            pub(crate) fn wait_reached(&self, timeout: Duration) -> bool {
                let deadline = Instant::now() + timeout;
                loop {
                    if self.triggered.load(Ordering::Acquire) {
                        return true;
                    }
                    if Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::yield_now();
                }
            }

            pub(crate) fn release(&self) {
                let mut released = self
                    .gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *released = true;
                self.cvar.notify_all();
            }

            fn wait_until_released(&self) {
                let mut released = self
                    .gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                while !*released {
                    released = self
                        .cvar
                        .wait(released)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
        }

        /// Test-only independent pause handle. Dropping a handle releases its
        /// request so a panicking test cannot leave a worker thread parked.
        pub(crate) struct TestPauseHandle {
            request: Arc<PauseRequest>,
        }

        impl TestPauseHandle {
            pub(crate) fn wait_reached(&self, timeout: Duration) -> bool {
                self.request.wait_reached(timeout)
            }

            pub(crate) fn release(&self) {
                self.request.release();
            }
        }

        impl Drop for TestPauseHandle {
            fn drop(&mut self) {
                self.request.release();
            }
        }

        /// Test-only controller: per-request independent handshake supporting
        /// repeated rounds of the same stage, multiple concurrently paused
        /// writers, same-key writers distinguished by thread tag, and
        /// per-slot single-stepped drains. Never registered globally.
        #[derive(Default)]
        pub(crate) struct PauseController {
            requests: Mutex<Vec<Arc<PauseRequest>>>,
        }

        impl PauseController {
            pub(crate) fn arm(
                &self,
                stage: u8,
                occurrence: Option<u64>,
                target_tag: Option<u32>,
            ) -> TestPauseHandle {
                let request = Arc::new(PauseRequest::new(stage, occurrence, target_tag));
                let mut requests = self
                    .requests
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                requests.push(Arc::clone(&request));
                TestPauseHandle { request }
            }

            pub(crate) fn trigger(&self, stage: u8, occurrence: u64, tag: u32) {
                let request = {
                    let requests = self
                        .requests
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    requests.iter().find_map(|request| {
                        if request.stage != stage
                            || request.triggered.load(Ordering::Acquire)
                            || request
                                .occurrence
                                .is_some_and(|expected| expected != occurrence)
                            || request.target_tag.is_some_and(|expected| expected != tag)
                        {
                            return None;
                        }
                        if request
                            .triggered
                            .compare_exchange(false, true, Ordering::SeqCst, Ordering::Acquire)
                            .is_ok()
                        {
                            Some(Arc::clone(request))
                        } else {
                            None
                        }
                    })
                };
                if let Some(request) = request {
                    request.wait_until_released();
                }
            }

            pub(crate) fn release_all(&self) {
                let requests = self
                    .requests
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for request in requests.iter() {
                    request.release();
                }
            }
        }
    }

    #[cfg(test)]
    std::thread_local! {
        static HANDOFF_TEST_PAUSE_TAG: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    #[cfg(test)]
    pub(super) fn set_handoff_test_pause_tag(tag: u32) {
        HANDOFF_TEST_PAUSE_TAG.with(|current| current.set(tag));
    }

    /// RAII guard that increments `records_finished` exactly once on every
    /// normal or early return of `record` (fixed-size, allocation-free and
    /// non-blocking; also covers unwinding, though `record` never panics).
    struct HandoffRecordFinishedGuard<'a>(&'a AtomicU64);

    impl Drop for HandoffRecordFinishedGuard<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Bounded lock-free fallback residual sink for strictly non-blocking
    /// `Drop` paths when the shared `residuals` mutex is contended
    /// (`TryLockError::WouldBlock`) — #204 hard memory bound.
    ///
    /// Two fixed-capacity pure-atomic tables with a provable hard memory
    /// bound (zero heap allocation and zero blocking locks after construction;
    /// no unbounded channel, no growing `retained` buffer):
    /// - Fast path (first 64 distinct entries): fixed `[AtomicU64; 64]` slab.
    /// - Overflow path: fixed `Box<[AtomicU64]>` of `overflow_capacity` slots
    ///   (default `1024`, 8 KiB) allocated once in `with_overflow_capacity`.
    /// - Zero overwriting: every claim is `CAS(0 -> packed, SeqCst)` in stable
    ///   global order (`0..64`, then `64..64 + overflow_capacity`); a
    ///   non-zero slot is never overwritten with another non-zero value.
    /// - Unified clearing: every real clear goes through `clear_slot_cas`
    ///   (exact non-zero `expected -> 0` CAS) or `drain_slot_swap`
    ///   (`swap(0, SeqCst)` in ascending global slot order). `drain_into` is a
    ///   per-slot delivery, not an atomic whole-table clear.
    /// - Ownership identity: each slot carries the full 64-bit `packed`
    ///   `(pid, reason, 29-bit token)`; all clearance/reclaim paths compare
    ///   the complete packed value, so a stale writer cannot clear a later
    ///   round's same-key record that carries a different token.
    /// - Same-key concurrency: publish, confirmation scans and clearing CAS
    ///   operations are `SeqCst` (one single total order). Two concurrent
    ///   same-key candidates cannot both miss each other; the lowest global
    ///   slot index wins, higher copies self-rollback or are cleared by exact
    ///   packed CAS. The replication dependency is acyclic by strictly
    ///   decreasing slot index: a high copy is only removed while an observed
    ///   lower same-key copy still exists (or was already delivered by a
    ///   drain); a drain always visits slots in ascending global order and
    ///   never caches an unverified lower-slot observation for deletion.
    /// - Full-table duplicate reclamation: when a bounded probe finds every
    ///   slot occupied, a fixed stack scan (`hash_indices[4096]` +
    ///   `packed_vals[1088]`) looks for a higher-index duplicate, re-verifies
    ///   the lower slot's complete packed value, and clears only the observed
    ///   higher packed value via `clear_slot_cas`, transferring that slot's
    ///   credit directly to the caller. `my_key` found during the scan is
    ///   normal dedup (`Existing`), never saturation.
    /// - True saturation (plan B): only when a full-table scan observes all
    ///   scanned slots non-zero with distinct keys excluding `my_key`, and a
    ///   second pass over the same slots observes the exact same complete
    ///   packed values (common-time-point proof gated by the token budget),
    ///   is `FullDistinctWithCredit` returned. That increments
    ///   `overflow_saturated_events`, publishes the sticky `overflowed` latch
    ///   before releasing the reserved credit, and surfaces later as
    ///   `ReaperHandoffFailed`.
    /// - Bounded progress (plan B): a `record` call executes at most
    ///   `MAX_RECORD_ATTEMPTS = 8` bounded main rounds (each with bounded
    ///   probes, at most one hash scan, and bounded confirmation), plus one
    ///   fixed bounded final wrap-up. Including peak sampling, the production
    ///   path uses at most `38C + 48` single-word atomic operations for `C`
    ///   slots. Under continuous adversarial churn the
    ///   call explicitly degrades: a contention bailout increments the
    ///   independent `overflow_contention_bailouts` counter and latches the
    ///   sticky marker. It is never reported as a real saturation event.
    ///   `record` never waits for other writers/drains, never yields/sleeps
    ///   and never recurses.
    /// - Token safety budget: `records_started` supplies each record's unique
    ///   64-bit id (low 29 bits = slot token); `records_finished` counts
    ///   completed calls. Publication (and clearing with a possibly stale
    ///   identity) is only allowed while `id - safe_token_base < 2^29`. A
    ///   complete `drain_into` may advance `safe_token_base` to
    ///   `records_started` only when `records_finished` read before draining
    ///   equals `records_started` read after draining (no overlapping writer).
    ///   When the token budget is exhausted, a bailout increments the
    ///   independent `overflow_token_exhausted_events` counter and latches
    ///   the sticky marker instead of risking token reuse; existing same-key
    ///   records still deduplicate normally. The 64-bit counters still have a
    ///   theoretical wrap boundary, disclosed in README/ADR/report.
    /// - In-flight visibility: `has_any_nonblocking` reads
    ///   `records_finished` before its observations and `records_started`
    ///   after them; unequal counters conservatively return `true` even if a
    ///   writer temporarily holds no credit during scan/reclaim, closing the
    ///   released-credit visibility gap without waiting.
    /// - Occupancy credit: `record` reserves one credit on entry; a claimed
    ///   slot owns it; clearing releases or transfers it directly. Every call
    ///   has at most one unassigned credit at a time, so
    ///   `S <= current_occupied <= S + W + D` holds at every instruction
    ///   boundary under non-wrapping counters (`S` physical slots, `W`
    ///   active records, `D` active drains); `peak_occupied` is a historical
    ///   maximum of published samples (can include in-flight credits, miss
    ///   entries drained before sampling, or drop the contested portion of a
    ///   sample above capacity).
    /// - Fixed memory/progress boundary: slot data is 8704 B; the full-scan
    ///   stack arrays total 16896 B (the whole compiled stack frame may be
    ///   larger); worst-case hash collision probing is `1 + ... + C` =
    ///   `C(C+1)/2` bucket probes per scan (592,416 at C=1088). `record`
    ///   performs no heap allocation, no blocking lock and no I/O after
    ///   construction; host/snapshot `Vec`s and existing `Drop` mutex-success
    ///   paths are outside this fixed-table proof.
    pub(super) struct LockFreeHandoffResiduals {
        entries: [AtomicU64; HANDOFF_FALLBACK_SLOTS],
        overflow_entries: Box<[AtomicU64]>,
        /// Test-only switch that makes the overflow table behave as
        /// unavailable (fast path only), exercising the saturation branch
        /// without filling `HANDOFF_OVERFLOW_SLOTS` slots.
        #[cfg(test)]
        overflow_closed_for_test: AtomicBool,
        /// Test-only independent pause control (fully `#[cfg(test)]`).
        #[cfg(test)]
        pause_controller: handoff_test_pause::PauseController,
        /// Monotonic unique 64-bit record id allocator; also the low-29-bit
        /// slot ownership token source and in-flight start counter.
        records_started: AtomicU64,
        /// Monotonic count of completed `record` calls (in-flight guard).
        records_finished: AtomicU64,
        /// Safe token reuse base: only ids within `2^29` of this base may
        /// publish; advanced only by a verified no-writer-overlap full drain.
        safe_token_base: AtomicU64,
        occupied_count: AtomicUsize,
        peak_occupied: AtomicUsize,
        overflow_entries_recorded: AtomicU64,
        overflow_saturated_events: AtomicU64,
        overflow_contention_bailouts: AtomicU64,
        overflow_token_exhausted_events: AtomicU64,
        overflowed: AtomicBool,
    }

    impl LockFreeHandoffResiduals {
        pub(super) fn new() -> Self {
            Self::with_overflow_capacity(HANDOFF_OVERFLOW_SLOTS)
        }

        /// Constructs the table with an explicit overflow capacity (tests
        /// inject small values such as `0` / `16` / `64` to exercise the
        /// hard bound). This is the only allocation of this type's lifetime.
        pub(super) fn with_overflow_capacity(overflow_capacity: usize) -> Self {
            assert!(
                overflow_capacity <= HANDOFF_OVERFLOW_SLOTS,
                "overflow capacity must fit the fixed 1088-slot stack scan limit"
            );
            Self {
                entries: std::array::from_fn(|_| AtomicU64::new(0)),
                overflow_entries: std::iter::repeat_with(|| AtomicU64::new(0))
                    .take(overflow_capacity)
                    .collect(),
                #[cfg(test)]
                overflow_closed_for_test: AtomicBool::new(false),
                #[cfg(test)]
                pause_controller: handoff_test_pause::PauseController::default(),
                records_started: AtomicU64::new(0),
                records_finished: AtomicU64::new(0),
                safe_token_base: AtomicU64::new(0),
                occupied_count: AtomicUsize::new(0),
                peak_occupied: AtomicUsize::new(0),
                overflow_entries_recorded: AtomicU64::new(0),
                overflow_saturated_events: AtomicU64::new(0),
                overflow_contention_bailouts: AtomicU64::new(0),
                overflow_token_exhausted_events: AtomicU64::new(0),
                overflowed: AtomicBool::new(false),
            }
        }

        fn pack_key(pid: u32, reason: ResidualReason) -> u64 {
            ((reason.to_tag() as u64) << 32) | (pid as u64)
        }

        fn key_of(packed: u64) -> u64 {
            packed & HANDOFF_KEY_MASK
        }

        fn pack_with_token(key: u64, id: u64) -> u64 {
            ((id & HANDOFF_TOKEN_MASK) << HANDOFF_KEY_BITS) | key
        }

        fn unpack(packed: u64) -> Option<ResidualProcess> {
            if packed == 0 {
                return None;
            }
            let tag = ((packed >> 32) & 0x7) as u32;
            let pid = (packed & 0xffff_ffff) as u32;
            ResidualReason::from_tag(tag).map(|reason| ResidualProcess { pid, reason })
        }

        fn push_unique(out: &mut Vec<ResidualProcess>, item: ResidualProcess) {
            if !out
                .iter()
                .any(|r| r.pid == item.pid && r.reason == item.reason)
            {
                out.push(item);
            }
        }

        #[inline(always)]
        fn total_slots(&self) -> usize {
            HANDOFF_FALLBACK_SLOTS + self.overflow_entries.len()
        }

        #[inline(always)]
        fn slot(&self, global_index: usize) -> &AtomicU64 {
            if global_index < HANDOFF_FALLBACK_SLOTS {
                &self.entries[global_index]
            } else {
                &self.overflow_entries[global_index - HANDOFF_FALLBACK_SLOTS]
            }
        }

        /// Confirms the packed key is absent across BOTH fixed tables. Uses
        /// `SeqCst` loads so it participates in the same single total order as
        /// the `SeqCst` publish/confirm operations.
        fn contains_key(&self, key: u64) -> bool {
            (0..self.total_slots())
                .any(|index| Self::key_of(self.slot(index).load(Ordering::SeqCst)) == key)
        }

        #[inline(always)]
        fn token_id_is_safe(&self, id: u64) -> bool {
            id.wrapping_sub(self.safe_token_base.load(Ordering::SeqCst)) < HANDOFF_TOKEN_PERIOD
        }

        #[inline(always)]
        fn maybe_pause_record_for_test(&self, stage: u8, occurrence: u64) {
            #[cfg(test)]
            {
                let tag = HANDOFF_TEST_PAUSE_TAG.with(|current| current.get());
                self.pause_controller.trigger(stage, occurrence, tag);
            }
            #[cfg(not(test))]
            {
                let _ = (stage, occurrence);
            }
        }

        #[inline(always)]
        fn maybe_pause_drain_for_test(&self, processed: usize) {
            #[cfg(test)]
            {
                self.pause_controller
                    .trigger(HANDOFF_STAGE_DRAIN_PROGRESS, processed as u64, 0);
            }
            #[cfg(not(test))]
            {
                let _ = (processed, HANDOFF_STAGE_DRAIN_PROGRESS);
            }
        }

        /// Claims the first free slot in `[start, end)` using the stable global
        /// order. A CAS failure that exposes the same key means the entry
        /// already exists; any other occupied slot is skipped. Publish is
        /// `SeqCst` and never overwrites a non-zero slot.
        fn try_claim_range(
            &self,
            start: usize,
            end: usize,
            packed: u64,
            attempt: u8,
        ) -> HandoffSlotClaim {
            let key = Self::key_of(packed);
            let last_slot = self.total_slots().saturating_sub(1);
            #[cfg(test)]
            let mut skipped = 0usize;
            for index in start..end {
                #[cfg(test)]
                self.maybe_pause_record_for_test(HANDOFF_STAGE_BEFORE_PROBE_CAS, index as u64);
                if index == last_slot {
                    self.maybe_pause_record_for_test(
                        HANDOFF_STAGE_BEFORE_LAST_SLOT_CAS,
                        attempt as u64,
                    );
                }
                match self.slot(index).compare_exchange(
                    0,
                    packed,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => return HandoffSlotClaim::Inserted(index),
                    Err(existing) if Self::key_of(existing) == key => {
                        return HandoffSlotClaim::Existing;
                    }
                    Err(_) => {
                        #[cfg(test)]
                        {
                            skipped += 1;
                            if skipped == 1 {
                                self.maybe_pause_record_for_test(
                                    HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT,
                                    attempt as u64,
                                );
                            }
                        }
                    }
                }
            }
            HandoffSlotClaim::Full
        }

        /// The ONLY exact-CAS clear primitive: clears a non-zero expected
        /// complete packed value to zero with `SeqCst` success/failure.
        /// Returns the observed value on failure so reclamation can retain
        /// an empty-slot candidate. All CAS clears go through here.
        #[inline(always)]
        fn clear_slot_cas(&self, index: usize, expected: u64) -> Result<u64, u64> {
            debug_assert!(expected != 0);
            self.slot(index)
                .compare_exchange(expected, 0, Ordering::SeqCst, Ordering::SeqCst)
        }

        /// The ONLY drain clear primitive: an ascending-order per-slot
        /// `swap(0, SeqCst)`, with an empty-slot fast load skip that does not
        /// disturb the non-zero path. `drain_into` visits slots in ascending
        /// global order (required by the replication-dependency proof).
        #[inline(always)]
        fn drain_slot_swap(&self, index: usize) -> u64 {
            if self.slot(index).load(Ordering::SeqCst) == 0 {
                return 0;
            }
            self.slot(index).swap(0, Ordering::SeqCst)
        }

        /// Post-insert duplicate resolution across the whole global order. The
        /// lowest slot index wins: a claimant that sees a lower same-key record
        /// rolls itself back with `CAS(own exact packed -> 0)`, and a claimant
        /// that is the lowest removes higher same-key records with
        /// `CAS(observed exact packed -> 0)`. The expected value includes the
        /// record's ownership token, so a stale writer can only ever remove the
        /// exact slot content it observed, never a later drain-and-rewrite of
        /// the same key (whose token differs). Every successful CAS clearing a
        /// slot releases exactly one credit; if our own slot is already gone,
        /// whoever cleared it already released its credit and we return without
        /// releasing again. No token-age early return: every successfully
        /// published candidate must complete dedup responsibility.
        ///
        /// Ordering: publish in `try_claim_range`, every scan load here, and
        /// every clearing CAS are `Ordering::SeqCst`. Suppose two concurrent
        /// same-key candidates A (slot x) and B (slot y) both publish and then
        /// scan. If neither scan observed the other's publication, in the
        /// single `SeqCst` total order S we would have:
        /// A.publish < A.scan < B.publish < B.scan < A.publish, a cycle.
        /// Therefore at least one observes the other (unless the other was
        /// already drained/cleared, in which case its credit was released and
        /// one copy remains or was delivered).
        fn confirm_claimed_slot(&self, index: usize, packed: u64, attempt: u8) {
            // Count every successful overflow claim, even if another caller
            // clears the candidate before confirmation begins.
            if index >= HANDOFF_FALLBACK_SLOTS {
                self.overflow_entries_recorded
                    .fetch_add(1, Ordering::Relaxed);
            }
            self.maybe_pause_record_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, attempt as u64);
            let my_key = Self::key_of(packed);
            if self.slot(index).load(Ordering::SeqCst) != packed {
                return;
            }
            for other in 0..self.total_slots() {
                if other == index {
                    continue;
                }
                let observed = self.slot(other).load(Ordering::SeqCst);
                if observed == 0 || Self::key_of(observed) != my_key {
                    continue;
                }
                if other < index {
                    if self.clear_slot_cas(index, packed).is_ok() {
                        self.release_credit();
                    }
                    return;
                }
                // Only clear a higher duplicate while our own exact record is
                // still present; the CAS then removes only the exact observed
                // record (same token), never a later rewrite.
                if self.slot(index).load(Ordering::SeqCst) != packed {
                    return;
                }
                if self.clear_slot_cas(other, observed).is_ok() {
                    self.release_credit();
                }
            }
            self.refresh_peak();
        }

        /// Bounded full-table scan: seek `my_key`, reclaim one higher-index
        /// duplicate with a complete-packed low-slot re-verification, or prove
        /// a common-time-point saturated table of distinct keys excluding
        /// `my_key` with a mandatory second pass over the complete packed
        /// values. Caller holds 0 credit on entry. Uses only fixed stack
        /// arrays; no heap allocation and no unbounded loop.
        fn scan_and_reclaim_or_verify_full(
            &self,
            my_key: u64,
            scan_limit: usize,
            attempt: u8,
        ) -> HandoffFullScan {
            debug_assert!(scan_limit <= HANDOFF_MAX_SLOTS);
            debug_assert!(scan_limit <= self.total_slots());
            let mut hash_indices = [0u16; HANDOFF_DUP_HASH_SLOTS];
            let mut packed_vals = [0u64; HANDOFF_MAX_SLOTS];
            for index in 0..scan_limit {
                if index + 1 == scan_limit {
                    self.maybe_pause_record_for_test(
                        HANDOFF_STAGE_BEFORE_RECLAIM_LAST_SLOT,
                        attempt as u64,
                    );
                }
                let observed = self.slot(index).load(Ordering::SeqCst);
                if index == 0 {
                    self.maybe_pause_record_for_test(
                        HANDOFF_STAGE_AFTER_RECLAIM_LOW_SLOT,
                        attempt as u64,
                    );
                }
                if observed == 0 {
                    return HandoffFullScan::RetryNeedCredit {
                        empty_slot: Some(index),
                    };
                }
                let key = Self::key_of(observed);
                if key == my_key {
                    return HandoffFullScan::Existing;
                }
                packed_vals[index] = observed;
                let mut bucket = ((key.wrapping_mul(0x9E37_79B9_7F4A_7C15))
                    >> HANDOFF_DUP_HASH_SHIFT) as usize
                    & (HANDOFF_DUP_HASH_SLOTS - 1);
                loop {
                    let entry = hash_indices[bucket];
                    if entry == 0 {
                        hash_indices[bucket] = (index + 1) as u16;
                        break;
                    }
                    let earlier = (entry - 1) as usize;
                    debug_assert!(earlier < index);
                    if Self::key_of(packed_vals[earlier]) == key {
                        // Complete packed re-check of the lower slot before
                        // clearing the higher observed duplicate: never use an
                        // unverified cached lower-slot key/token.
                        let earlier_now = self.slot(earlier).load(Ordering::SeqCst);
                        if earlier_now != packed_vals[earlier] {
                            return HandoffFullScan::RetryNeedCredit {
                                empty_slot: (earlier_now == 0).then_some(earlier),
                            };
                        }
                        self.maybe_pause_record_for_test(
                            HANDOFF_STAGE_AFTER_LOW_SLOT_VERIFY_BEFORE_CLEAR,
                            attempt as u64,
                        );
                        return match self.clear_slot_cas(index, observed) {
                            Ok(_) => HandoffFullScan::ClearedWithCredit(index),
                            Err(actual) => HandoffFullScan::RetryNeedCredit {
                                empty_slot: (actual == 0).then_some(index),
                            },
                        };
                    }
                    bucket = (bucket + 1) & (HANDOFF_DUP_HASH_SLOTS - 1);
                }
            }
            // Pass 1 saw a full scan range of distinct keys all != my_key.
            // Reserve credit to escort visibility, then ALWAYS verify with a
            // second pass of the complete packed values (Astra simplification:
            // no clear_started/finished fast path counters).
            self.occupied_count.fetch_add(1, Ordering::SeqCst);
            self.maybe_pause_record_for_test(HANDOFF_STAGE_BETWEEN_PASS1_AND_PASS2, attempt as u64);
            for (index, expected) in packed_vals.iter().take(scan_limit).enumerate() {
                let observed = self.slot(index).load(Ordering::SeqCst);
                if observed != *expected {
                    self.release_credit();
                    return HandoffFullScan::RetryNeedCredit {
                        empty_slot: (observed == 0).then_some(index),
                    };
                }
            }
            HandoffFullScan::FullDistinctWithCredit
        }

        /// Follow duplicate removal toward lower slots. If a copy is cleared
        /// before its load, its exact identity depended on a lower copy that
        /// coexisted with it. That slot has yet to be read. Repeat down the
        /// dependency chain until the review finds a copy or a drain has taken
        /// one. Draining other keys does not affect this argument. A drain of
        /// the target (even before the review, if a pending clear relied on
        /// that copy) can end the chain in delivery instead of a table hit.
        fn final_review_contains_key(&self, key: u64, stage: u8) -> bool {
            (0..self.total_slots()).rev().any(|index| {
                self.maybe_pause_record_for_test(stage, index as u64);
                Self::key_of(self.slot(index).load(Ordering::SeqCst)) == key
            })
        }

        /// Fixed bounded final wrap-up after the eighth main loop attempt
        /// (never a ninth full reclaim/verify/retry round). Complete one
        /// cross-table same-key review, use at most one observed empty /
        /// reclaimed slot for one exact `0 -> packed` admission CAS, perform at
        /// most one fixed same-key review after a failed CAS, and otherwise
        /// explicitly bail out as contention.
        fn finalize_record(
            &self,
            key: u64,
            packed: u64,
            mut credit_held: bool,
            candidate_slot: Option<usize>,
            attempt: u8,
        ) {
            self.maybe_pause_record_for_test(HANDOFF_STAGE_BEFORE_FINAL_WRAPUP, attempt as u64);
            if self.final_review_contains_key(key, HANDOFF_STAGE_FIRST_FINAL_REVIEW_SLOT) {
                if credit_held {
                    self.release_credit();
                }
                return;
            }
            let Some(index) = candidate_slot else {
                self.finish_record_failure(HandoffFailureKind::Contention, attempt, credit_held);
                return;
            };
            #[cfg(test)]
            self.maybe_pause_record_for_test(HANDOFF_STAGE_BEFORE_FINAL_ADMISSION, index as u64);
            if !credit_held {
                self.occupied_count.fetch_add(1, Ordering::SeqCst);
                credit_held = true;
            }
            match self
                .slot(index)
                .compare_exchange(0, packed, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => {
                    // Reserved/inherited credit transferred to the claimed slot.
                    self.confirm_claimed_slot(index, packed, attempt);
                }
                Err(observed) if Self::key_of(observed) == key => {
                    if credit_held {
                        self.release_credit();
                    }
                }
                Err(_) => {
                    if self.final_review_contains_key(key, HANDOFF_STAGE_SECOND_FINAL_REVIEW_SLOT) {
                        if credit_held {
                            self.release_credit();
                        }
                        return;
                    }
                    self.finish_record_failure(
                        HandoffFailureKind::Contention,
                        attempt,
                        credit_held,
                    );
                }
            }
        }

        /// Publishes one mutually exclusive failure event in the mandated
        /// order: cumulative counter update -> `overflowed.store(true, SeqCst)`
        /// -> release any remaining reserved credit. `records_finished` is
        /// incremented by the RAII guard after this returns.
        #[inline(always)]
        fn finish_record_failure(&self, kind: HandoffFailureKind, attempt: u8, credit_held: bool) {
            self.maybe_pause_record_for_test(HANDOFF_STAGE_BEFORE_FAILURE_PUBLISH, attempt as u64);
            match kind {
                HandoffFailureKind::Saturated => {
                    self.overflow_saturated_events
                        .fetch_add(1, Ordering::Relaxed);
                }
                HandoffFailureKind::Contention => {
                    self.overflow_contention_bailouts
                        .fetch_add(1, Ordering::Relaxed);
                }
                HandoffFailureKind::TokenExhausted => {
                    self.overflow_token_exhausted_events
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            self.overflowed.store(true, Ordering::SeqCst);
            if credit_held {
                self.release_credit();
            }
        }

        /// Bounded record path (plan B): fixed at most `MAX_RECORD_ATTEMPTS`
        /// main rounds plus one fixed bounded final wrap-up. Never waits,
        /// never yields/sleeps, never recurses, never allocates.
        pub(super) fn record(&self, pid: u32, reason: ResidualReason) {
            let id = self.records_started.fetch_add(1, Ordering::SeqCst);
            let _finished = HandoffRecordFinishedGuard(&self.records_finished);
            self.record_with_id(pid, reason, id);
        }

        fn record_with_id(&self, pid: u32, reason: ResidualReason, id: u64) {
            let key = Self::pack_key(pid, reason);
            let packed = Self::pack_with_token(key, id);
            self.occupied_count.fetch_add(1, Ordering::SeqCst);
            if !self.token_id_is_safe(id) {
                if self.contains_key(key) {
                    self.release_credit();
                    return;
                }
                self.finish_record_failure(HandoffFailureKind::TokenExhausted, 0, true);
                return;
            }
            for attempt in 1..=MAX_RECORD_ATTEMPTS as u8 {
                if self.contains_key(key) {
                    self.release_credit();
                    return;
                }
                match self.try_claim_range(0, HANDOFF_FALLBACK_SLOTS, packed, attempt) {
                    HandoffSlotClaim::Inserted(index) => {
                        self.confirm_claimed_slot(index, packed, attempt);
                        return;
                    }
                    HandoffSlotClaim::Existing => {
                        self.release_credit();
                        return;
                    }
                    HandoffSlotClaim::Full => {}
                }
                let overflow_open = self.overflow_accepts_entries();
                if overflow_open {
                    match self.try_claim_range(
                        HANDOFF_FALLBACK_SLOTS,
                        self.total_slots(),
                        packed,
                        attempt,
                    ) {
                        HandoffSlotClaim::Inserted(index) => {
                            self.confirm_claimed_slot(index, packed, attempt);
                            return;
                        }
                        HandoffSlotClaim::Existing => {
                            self.release_credit();
                            return;
                        }
                        HandoffSlotClaim::Full => {}
                    }
                }
                self.maybe_pause_record_for_test(
                    HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
                    attempt as u64,
                );
                self.release_credit();
                self.maybe_pause_record_for_test(
                    HANDOFF_STAGE_AFTER_RECLAIM_CREDIT_RELEASE,
                    attempt as u64,
                );
                let scan_limit = if overflow_open {
                    self.total_slots()
                } else {
                    HANDOFF_FALLBACK_SLOTS
                };
                match self.scan_and_reclaim_or_verify_full(key, scan_limit, attempt) {
                    HandoffFullScan::Existing => return,
                    HandoffFullScan::FullDistinctWithCredit => {
                        self.finish_record_failure(HandoffFailureKind::Saturated, attempt, true);
                        return;
                    }
                    HandoffFullScan::ClearedWithCredit(index) => {
                        self.maybe_pause_record_for_test(
                            HANDOFF_STAGE_AFTER_RECLAIM_TRANSFER,
                            attempt as u64,
                        );
                        if attempt == MAX_RECORD_ATTEMPTS as u8 {
                            self.finalize_record(key, packed, true, Some(index), attempt);
                            return;
                        }
                        // Credit inherited directly from the cleared slot.
                        continue;
                    }
                    HandoffFullScan::RetryNeedCredit { empty_slot } => {
                        if attempt == MAX_RECORD_ATTEMPTS as u8 {
                            self.finalize_record(key, packed, false, empty_slot, attempt);
                            return;
                        }
                        self.occupied_count.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                }
            }
            // Unreachable: every arm of the final (eighth) attempt returns.
            // Kept as a defensive bounded bailout rather than a panic path.
            self.finish_record_failure(
                HandoffFailureKind::Contention,
                MAX_RECORD_ATTEMPTS as u8,
                false,
            );
        }

        #[inline(always)]
        fn release_credit(&self) {
            self.occupied_count.fetch_sub(1, Ordering::SeqCst);
        }

        #[inline(always)]
        fn refresh_peak(&self) {
            let now = self.occupied_count.load(Ordering::SeqCst);
            let mut previous = self.peak_occupied.load(Ordering::SeqCst);
            let capacity = self.total_slots();
            // Every failed strong CAS observes a strictly higher peak. At
            // most `capacity` attempts suffice to publish the sample or
            // observe a peak at least as high as min(now, capacity).
            for attempt in 1..=capacity {
                if now <= previous {
                    return;
                }
                self.maybe_pause_record_for_test(HANDOFF_STAGE_BEFORE_PEAK_UPDATE, attempt as u64);
                match self.peak_occupied.compare_exchange(
                    previous,
                    now,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => return,
                    Err(observed) if observed >= capacity => return,
                    Err(observed) => previous = observed,
                }
            }
        }

        /// `true` when the overflow table may accept entries: it has at
        /// least one slot and is not closed by a test.
        #[inline(always)]
        fn overflow_accepts_entries(&self) -> bool {
            #[cfg(not(test))]
            {
                !self.overflow_entries.is_empty()
            }
            #[cfg(test)]
            {
                !self.overflow_entries.is_empty()
                    && !self.overflow_closed_for_test.load(Ordering::Acquire)
            }
        }

        pub(super) fn has_any_nonblocking(&self) -> bool {
            // Read completed count BEFORE all observations and started count
            // AFTER them: if they differ, a writer was in flight or entered
            // and completed during observation, so conservatively report true
            // even if occupancy credits were temporarily released during a
            // scan/reclaim or all slots were drained meanwhile.
            let finished_before = self.records_finished.load(Ordering::SeqCst);
            if self.occupied_count.load(Ordering::SeqCst) > 0
                || self.overflowed.load(Ordering::SeqCst)
            {
                return true;
            }
            if self.entries.iter().any(|s| s.load(Ordering::SeqCst) != 0)
                || self
                    .overflow_entries
                    .iter()
                    .any(|s| s.load(Ordering::SeqCst) != 0)
            {
                return true;
            }
            if self.overflowed.load(Ordering::SeqCst)
                || self.occupied_count.load(Ordering::SeqCst) > 0
            {
                return true;
            }
            let started_after = self.records_started.load(Ordering::SeqCst);
            finished_before != started_after
        }

        // Only a complete drain with no overlapping writers advances the base.
        // A new or concurrent writer therefore keeps polling enabled until
        // its record has been covered by such a drain (assuming no u64 wrap).
        fn needs_periodic_drain(&self) -> bool {
            self.safe_token_base.load(Ordering::SeqCst)
                != self.records_started.load(Ordering::SeqCst)
        }

        pub(super) fn drain_into(&self, out: &mut Vec<ResidualProcess>) {
            // `safe_token_base` may advance only when a complete full drain
            // proves zero writer overlap: completed count read before draining
            // equals started count read after draining all slots and the
            // sticky marker. Snapshot never advances it.
            let finished_before = self.records_finished.load(Ordering::SeqCst);
            let mut processed = 0usize;
            for index in 0..self.total_slots() {
                let val = self.drain_slot_swap(index);
                if let Some(item) = Self::unpack(val) {
                    self.release_credit();
                    Self::push_unique(out, item);
                }
                processed += 1;
                self.maybe_pause_drain_for_test(processed);
            }
            if self.overflowed.swap(false, Ordering::SeqCst) {
                Self::push_unique(out, Self::handoff_failed_marker());
            }
            let started_after = self.records_started.load(Ordering::SeqCst);
            if finished_before == started_after {
                self.safe_token_base
                    .fetch_max(started_after, Ordering::SeqCst);
            }
        }

        pub(super) fn snapshot_into(&self, out: &mut Vec<ResidualProcess>) {
            for slot in &self.entries {
                if let Some(item) = Self::unpack(slot.load(Ordering::Acquire)) {
                    Self::push_unique(out, item);
                }
            }
            for slot in &self.overflow_entries {
                if let Some(item) = Self::unpack(slot.load(Ordering::Acquire)) {
                    Self::push_unique(out, item);
                }
            }
            if self.overflowed.load(Ordering::Acquire) {
                Self::push_unique(out, Self::handoff_failed_marker());
            }
        }

        /// Non-blocking capacity / overflow observability (#204).
        pub(super) fn metrics(&self) -> HandoffResidualMetrics {
            HandoffResidualMetrics {
                fast_capacity: HANDOFF_FALLBACK_SLOTS,
                overflow_capacity: self.overflow_entries.len(),
                current_occupied: self.occupied_count.load(Ordering::Acquire),
                peak_occupied: self.peak_occupied.load(Ordering::Acquire),
                overflow_entries_recorded: self.overflow_entries_recorded.load(Ordering::Acquire),
                overflow_saturated_events: self.overflow_saturated_events.load(Ordering::Acquire),
                overflow_contention_bailouts: self
                    .overflow_contention_bailouts
                    .load(Ordering::Acquire),
                overflow_token_exhausted_events: self
                    .overflow_token_exhausted_events
                    .load(Ordering::Acquire),
                overflow_active: self.overflowed.load(Ordering::Acquire),
            }
        }

        #[inline(always)]
        fn handoff_failed_marker() -> ResidualProcess {
            ResidualProcess {
                pid: std::process::id(),
                reason: ResidualReason::ReaperHandoffFailed,
            }
        }

        #[cfg(test)]
        pub(super) fn close_overflow_for_test(&self) {
            self.overflow_closed_for_test.store(true, Ordering::Release);
        }

        #[cfg(test)]
        pub(super) fn arm_record_pause_for_test(
            &self,
            stage: u8,
            occurrence: Option<u64>,
            target_tag: Option<u32>,
        ) -> handoff_test_pause::TestPauseHandle {
            self.pause_controller.arm(stage, occurrence, target_tag)
        }

        #[cfg(test)]
        pub(super) fn arm_drain_pause_for_test(
            &self,
            processed: usize,
        ) -> handoff_test_pause::TestPauseHandle {
            self.pause_controller
                .arm(HANDOFF_STAGE_DRAIN_PROGRESS, Some(processed as u64), None)
        }

        #[cfg(test)]
        pub(super) fn release_all_test_pauses(&self) {
            self.pause_controller.release_all();
        }

        #[cfg(test)]
        pub(super) fn records_started_for_test(&self) -> u64 {
            self.records_started.load(Ordering::SeqCst)
        }

        #[cfg(test)]
        pub(super) fn safe_token_base_for_test(&self) -> u64 {
            self.safe_token_base.load(Ordering::SeqCst)
        }

        /// Test-only counter fast-forward preserving the reachable start >=
        /// finish invariant: adds the same delta to both counters, simulating
        /// `delta` completed calls without touching slots or the safe base.
        #[cfg(test)]
        pub(super) fn advance_completed_records_for_test(&self, delta: u64) {
            debug_assert!(
                self.records_started.load(Ordering::SeqCst)
                    >= self.records_finished.load(Ordering::SeqCst)
            );
            self.records_started.fetch_add(delta, Ordering::SeqCst);
            self.records_finished.fetch_add(delta, Ordering::SeqCst);
        }
    }

    /// Wait-free out-of-band stop deadline shared between `McpBridgeHost` /
    /// `BridgeRuntimeCleanupWorker` and `run_reaper_loop` (B3-2).
    /// Guarantees a live reaper observes shutdown even if its bounded command
    /// channel is 100% saturated with non-stopping commands and senders stay alive.
    pub(super) struct ReaperStopSignal {
        base: Instant,
        /// `0` = not requested; non-zero = `(millis since base) + 1`.
        deadline_ms_plus_one: AtomicU64,
    }

    impl ReaperStopSignal {
        pub(super) fn new() -> Self {
            Self {
                base: Instant::now(),
                deadline_ms_plus_one: AtomicU64::new(0),
            }
        }

        pub(super) fn request_stop(&self, deadline: Instant) {
            let delta_ms = deadline
                .saturating_duration_since(self.base)
                .as_millis()
                .min((u64::MAX - 1) as u128) as u64;
            let encoded = delta_ms + 1;
            let mut current = self.deadline_ms_plus_one.load(Ordering::Acquire);
            loop {
                if current != 0 && current <= encoded {
                    return;
                }
                match self.deadline_ms_plus_one.compare_exchange_weak(
                    current,
                    encoded,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return,
                    Err(actual) => current = actual,
                }
            }
        }

        pub(super) fn deadline(&self) -> Option<Instant> {
            let encoded = self.deadline_ms_plus_one.load(Ordering::Acquire);
            if encoded == 0 {
                None
            } else {
                Some(self.base + Duration::from_millis(encoded - 1))
            }
        }
    }

    /// Strictly non-blocking O(1) residual recording for `Drop` paths (B3-1 / B3-2):
    /// NEVER calls `Mutex::lock()`. Uses `try_lock()`, recovers poisoned mutexes
    /// without blocking or panicking, and falls back to wait-free
    /// `LockFreeHandoffResiduals` on `WouldBlock`.
    pub(super) fn record_residual_nonblocking(
        residuals: &Mutex<Vec<ResidualProcess>>,
        fallback: &LockFreeHandoffResiduals,
        pid: u32,
        reason: ResidualReason,
    ) {
        match residuals.try_lock() {
            Ok(mut guard) => {
                if !guard.iter().any(|r| r.pid == pid && r.reason == reason) {
                    guard.push(ResidualProcess { pid, reason });
                }
            }
            Err(TryLockError::Poisoned(poison)) => {
                let mut guard = poison.into_inner();
                if !guard.iter().any(|r| r.pid == pid && r.reason == reason) {
                    guard.push(ResidualProcess { pid, reason });
                }
            }
            Err(TryLockError::WouldBlock) => {
                fallback.record(pid, reason);
            }
        }
    }

    use tokio::io::unix::AsyncFd;
    use tokio::io::{AsyncRead, ReadBuf};

    // --- ZST Production Syscall Implementations (zero test escape hatches) ---

    pub(super) struct LinuxFdCloseSyscalls;

    impl FdCloseSyscalls for LinuxFdCloseSyscalls {
        fn close_range(&self, first: u32, last: u32, flags: u32) -> Result<(), i32> {
            // SAFETY: Direct Linux `close_range` syscall; async-signal-safe.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_close_range,
                    first as libc::c_uint,
                    last as libc::c_uint,
                    flags as libc::c_uint,
                )
            };
            if rc == 0 { Ok(()) } else { Err(last_errno()) }
        }

        fn open_proc_self_fd(&self) -> Result<i32, i32> {
            open_proc_self_fd_raw()
        }

        fn lseek_zero(&self, dir_fd: i32) -> Result<(), i32> {
            // SAFETY: Async-signal-safe lseek on open directory FD.
            let rc = unsafe { libc::lseek(dir_fd, 0, libc::SEEK_SET) };
            if rc < 0 { Err(last_errno()) } else { Ok(()) }
        }

        fn getdents64(&self, dir_fd: i32, buf: &mut [u8]) -> Result<usize, i32> {
            getdents64_raw(dir_fd, buf)
        }

        fn close_fd(&self, fd: i32) -> Result<(), i32> {
            // SAFETY: Async-signal-safe close syscall.
            let rc = unsafe { libc::close(fd) };
            if rc == 0 { Ok(()) } else { Err(last_errno()) }
        }
    }

    pub(super) struct LinuxFdAuditSyscalls;

    impl FdAuditSyscalls for LinuxFdAuditSyscalls {
        fn open_proc_self_fd(&self) -> Result<i32, i32> {
            open_proc_self_fd_raw()
        }

        fn getdents64(&self, dir_fd: i32, buf: &mut [u8]) -> Result<usize, i32> {
            getdents64_raw(dir_fd, buf)
        }

        fn close_fd(&self, fd: i32) -> Result<(), i32> {
            // SAFETY: Direct close syscall.
            let rc = unsafe { libc::close(fd) };
            if rc == 0 { Ok(()) } else { Err(last_errno()) }
        }

        fn fcntl_getfd(&self, fd: i32) -> Result<i32, i32> {
            // SAFETY: Direct fcntl(F_GETFD) syscall.
            let rc = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if rc < 0 { Err(last_errno()) } else { Ok(rc) }
        }
    }

    pub(super) struct LinuxReaperBackend;

    impl ReaperBackend for LinuxReaperBackend {
        fn kill_process_group(&self, pgid: u32, sig: i32) -> Result<(), i32> {
            if pgid == 0 || pgid > i32::MAX as u32 {
                return Err(libc::EINVAL);
            }
            // SAFETY: Sending signal to isolated child process group `-pgid`.
            let rc = unsafe { libc::kill(-(pgid as libc::pid_t), sig) };
            if rc == 0 { Ok(()) } else { Err(last_errno()) }
        }

        fn kill_pid(&self, pid: u32, sig: i32) -> Result<(), i32> {
            if pid == 0 || pid > i32::MAX as u32 {
                return Err(libc::EINVAL);
            }
            // SAFETY: Sending signal to child PID.
            let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
            if rc == 0 { Ok(()) } else { Err(last_errno()) }
        }

        fn waitpid_nohang(&self, pid: u32) -> Result<WaitOutcome, i32> {
            if pid == 0 || pid > i32::MAX as u32 {
                return Err(libc::EINVAL);
            }
            let mut status: libc::c_int = 0;
            // SAFETY: Single non-blocking waitpid(WNOHANG) call.
            let rc = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
            if rc > 0 {
                Ok(WaitOutcome::Exited(status))
            } else if rc == 0 {
                Ok(WaitOutcome::StillRunning)
            } else {
                Err(last_errno())
            }
        }

        fn probe_alive(&self, pid: u32, expected_starttime: u64) -> ProbeOutcome {
            match pidfd_open_raw(pid) {
                Ok(Some(fd)) => {
                    // Close test pidfd unconditionally after inspecting `/proc/<pid>/stat`.
                    // Fail closed (`ProbeOutcome::Alive`) on `/proc` read errors, missing stat,
                    // or zombie state while `pidfd` is open; only return `Absent` when
                    // `starttime_ticks` proves PID reuse by a different process.
                    let outcome = match read_proc_stat_raw(pid) {
                        Ok(Some(st)) if st.starttime_ticks != expected_starttime => {
                            ProbeOutcome::Absent
                        }
                        Ok(Some(_)) | Ok(None) | Err(_) => ProbeOutcome::Alive,
                    };
                    // SAFETY: `fd` was returned by `pidfd_open`.
                    unsafe {
                        let _ = libc::close(fd);
                    }
                    outcome
                }
                Ok(None) => ProbeOutcome::Absent,
                Err(_) => ProbeOutcome::Alive,
            }
        }
    }

    pub(super) struct LinuxSweepProcessBackend;

    impl SweepProcessBackend for LinuxSweepProcessBackend {
        fn check_pidfd_supported(&self) -> Result<(), BridgeError> {
            check_pidfd_self_support()
        }

        fn current_boot_id(&self) -> Result<String, BridgeError> {
            read_boot_id_raw()
        }

        fn current_euid(&self) -> u32 {
            // SAFETY: `geteuid` has no preconditions.
            unsafe { libc::geteuid() }
        }

        fn read_proc_stat(&self, pid: u32) -> Result<Option<LiveProcStat>, BridgeError> {
            read_proc_stat_raw(pid)
        }

        fn read_proc_exe_dev_ino(&self, pid: u32) -> Result<Option<(u64, u64)>, BridgeError> {
            read_proc_exe_dev_ino_raw(pid)
        }

        fn read_proc_uid(&self, pid: u32) -> Result<Option<u32>, BridgeError> {
            read_proc_uid_raw(pid)
        }

        fn read_proc_cmdline(&self, pid: u32) -> Result<Option<Vec<Vec<u8>>>, BridgeError> {
            read_proc_cmdline_raw(pid)
        }

        fn pidfd_open(&self, pid: u32) -> Result<Option<i32>, BridgeError> {
            pidfd_open_raw(pid)
        }

        fn pidfd_send_signal(&self, pidfd: i32, sig: i32) -> Result<bool, BridgeError> {
            pidfd_send_signal_raw(pidfd, sig)
        }

        fn poll_pidfd_exit(&self, pidfd: i32, timeout: Duration) -> PollExitOutcome {
            poll_pidfd_exit_raw(pidfd, timeout)
        }

        fn close_pidfd(&self, pidfd: i32) {
            // SAFETY: `pidfd` is exclusively owned by the caller.
            unsafe {
                let _ = libc::close(pidfd);
            }
        }
    }

    #[inline]
    fn last_errno() -> i32 {
        io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO)
    }

    fn open_proc_self_fd_raw() -> Result<i32, i32> {
        const PATH: &[u8] = b"/proc/self/fd\0";
        // SAFETY: Static NUL-terminated path; async-signal-safe `open`.
        let fd = unsafe {
            libc::open(
                PATH.as_ptr().cast(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 { Err(last_errno()) } else { Ok(fd) }
    }

    fn getdents64_raw(dir_fd: i32, buf: &mut [u8]) -> Result<usize, i32> {
        // SAFETY: Valid mutable buffer passed to Linux `getdents64`; async-signal-safe.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                dir_fd as libc::c_uint,
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        if rc < 0 {
            Err(last_errno())
        } else {
            Ok(rc as usize)
        }
    }

    pub(super) fn getrandom_bytes<const N: usize>() -> Result<[u8; N], BridgeError> {
        let mut buf = [0u8; N];
        let mut filled = 0usize;
        while filled < N {
            // SAFETY: Writing into valid unaliased slice of `buf`.
            let rc = unsafe { libc::getrandom(buf[filled..].as_mut_ptr().cast(), N - filled, 0) };
            if rc < 0 {
                let err = last_errno();
                if err == libc::EINTR {
                    continue;
                }
                return Err(BridgeError::SystemCallFailed);
            }
            if rc == 0 {
                return Err(BridgeError::SystemCallFailed);
            }
            filled += rc as usize;
        }
        Ok(buf)
    }

    pub(super) fn check_pidfd_self_support() -> Result<(), BridgeError> {
        // SAFETY: `getpid` is always safe.
        let pid = unsafe { libc::getpid() } as u32;
        match pidfd_open_raw(pid)? {
            Some(fd) => {
                // SAFETY: Valid FD returned by `pidfd_open`.
                unsafe {
                    let _ = libc::close(fd);
                }
                Ok(())
            }
            None => Err(BridgeError::SystemCallFailed),
        }
    }

    fn pidfd_open_raw(pid: u32) -> Result<Option<i32>, BridgeError> {
        if pid == 0 || pid > i32::MAX as u32 {
            return Ok(None);
        }
        // SAFETY: Linux `pidfd_open(pid, 0)`.
        let rc =
            unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0 as libc::c_uint) };
        if rc >= 0 {
            Ok(Some(rc as i32))
        } else {
            match last_errno() {
                libc::ESRCH => Ok(None),
                libc::ENOSYS => Err(BridgeError::UnsupportedPlatform),
                _ => Err(BridgeError::SystemCallFailed),
            }
        }
    }

    /// Returns `Ok(true)` if signal was delivered, `Ok(false)` if `ESRCH` (already dead).
    fn pidfd_send_signal_raw(pidfd: i32, sig: i32) -> Result<bool, BridgeError> {
        // SAFETY: Linux `pidfd_send_signal(pidfd, sig, NULL, 0)`.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd as libc::c_int,
                sig as libc::c_int,
                std::ptr::null::<libc::siginfo_t>(),
                0 as libc::c_uint,
            )
        };
        if rc == 0 {
            Ok(true)
        } else {
            match last_errno() {
                libc::ESRCH => Ok(false),
                libc::ENOSYS => Err(BridgeError::UnsupportedPlatform),
                _ => Err(BridgeError::SystemCallFailed),
            }
        }
    }

    fn poll_pidfd_exit_raw(pidfd: i32, timeout: Duration) -> PollExitOutcome {
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            let remaining_ms = if now >= deadline {
                0
            } else {
                let rem = deadline.saturating_duration_since(now);
                rem.as_millis().clamp(1, i32::MAX as u128) as i32
            };
            let mut pfd = libc::pollfd {
                fd: pidfd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: Valid single-element `pollfd`.
            let rc = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
            if rc > 0 {
                if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
                    return PollExitOutcome::Exited;
                }
                return PollExitOutcome::Error(libc::EIO);
            } else if rc == 0 {
                return PollExitOutcome::TimedOut;
            } else {
                let err = last_errno();
                if err == libc::EINTR {
                    if Instant::now() >= deadline {
                        return PollExitOutcome::TimedOut;
                    }
                    continue;
                }
                return PollExitOutcome::Error(err);
            }
        }
    }

    pub(super) fn read_boot_id_raw() -> Result<String, BridgeError> {
        let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map_err(|_| BridgeError::UnsupportedPlatform)?;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return Err(BridgeError::UnsupportedPlatform);
        }
        Ok(trimmed.to_owned())
    }

    pub(super) fn read_proc_stat_raw(pid: u32) -> Result<Option<LiveProcStat>, BridgeError> {
        let path = format!("/proc/{pid}/stat");
        match std::fs::read(&path) {
            Ok(bytes) => parse_proc_stat_bytes(&bytes)
                .map(Some)
                .ok_or(BridgeError::IoFailed),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(None),
            Err(_) => Err(BridgeError::IoFailed),
        }
    }

    pub(super) fn read_proc_exe_dev_ino_raw(pid: u32) -> Result<Option<(u64, u64)>, BridgeError> {
        let cpath = CString::new(format!("/proc/{pid}/exe"))
            .map_err(|_| BridgeError::PathValidationFailed)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `stat` follows the magic `/proc/<pid>/exe` link to target inode.
        let rc = unsafe { libc::stat(cpath.as_ptr(), &mut st) };
        if rc == 0 {
            Ok(Some((st.st_dev, st.st_ino)))
        } else {
            let err = last_errno();
            if matches!(err, libc::ENOENT | libc::ESRCH) {
                Ok(None)
            } else {
                Err(BridgeError::IoFailed)
            }
        }
    }

    fn read_proc_uid_raw(pid: u32) -> Result<Option<u32>, BridgeError> {
        let cpath =
            CString::new(format!("/proc/{pid}")).map_err(|_| BridgeError::PathValidationFailed)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `stat` on `/proc/<pid>` directory.
        let rc = unsafe { libc::stat(cpath.as_ptr(), &mut st) };
        if rc == 0 {
            Ok(Some(st.st_uid))
        } else {
            let err = last_errno();
            if err == libc::ENOENT || err == libc::ESRCH {
                Ok(None)
            } else {
                Err(BridgeError::IoFailed)
            }
        }
    }

    fn read_proc_cmdline_raw(pid: u32) -> Result<Option<Vec<Vec<u8>>>, BridgeError> {
        let path = format!("/proc/{pid}/cmdline");
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(parse_proc_cmdline_bytes(&bytes))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(None),
            Err(_) => Err(BridgeError::IoFailed),
        }
    }

    pub(super) fn fstat_raw(fd: RawFd) -> Result<libc::stat, i32> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: Valid pointer to `libc::stat`.
        let rc = unsafe { libc::fstat(fd, &mut st) };
        if rc == 0 { Ok(st) } else { Err(last_errno()) }
    }

    pub(super) fn fstatat_nofollow_raw(dir_fd: RawFd, name: &CStr) -> Result<libc::stat, i32> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: Valid dirfd, NUL-terminated name, and stat pointer.
        let rc =
            unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if rc == 0 { Ok(st) } else { Err(last_errno()) }
    }

    fn validate_c_segment(name: &str) -> Result<CString, BridgeError> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7F)
        {
            return Err(BridgeError::PathValidationFailed);
        }
        CString::new(name).map_err(|_| BridgeError::PathValidationFailed)
    }

    // --- LockedBinary (§2.1 T3) ---

    pub struct LockedBinary {
        canonical_path: PathBuf,
        _fd: OwnedFd,
        dev: u64,
        ino: u64,
    }

    impl LockedBinary {
        pub fn lock(path: &Path) -> Result<Self, BridgeError> {
            let _ = validate_strict_absolute_path(path)?;
            let canonical_path =
                std::fs::canonicalize(path).map_err(|_| BridgeError::BinaryValidationFailed)?;
            let _ = validate_strict_absolute_path(&canonical_path)?;
            let cpath = CString::new(
                canonical_path
                    .to_str()
                    .ok_or(BridgeError::BinaryValidationFailed)?,
            )
            .map_err(|_| BridgeError::BinaryValidationFailed)?;
            // SAFETY: Valid NUL-terminated canonical path.
            let raw_fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
            if raw_fd < 0 {
                return Err(BridgeError::BinaryValidationFailed);
            }
            // SAFETY: `raw_fd` is newly opened and uniquely owned.
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            let st = fstat_raw(fd.as_raw_fd()).map_err(|_| BridgeError::BinaryValidationFailed)?;
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(BridgeError::BinaryValidationFailed);
            }
            Ok(Self {
                canonical_path,
                _fd: fd,
                dev: st.st_dev,
                ino: st.st_ino,
            })
        }

        pub fn current_exe() -> Result<Self, BridgeError> {
            let exe = std::env::current_exe().map_err(|_| BridgeError::BinaryValidationFailed)?;
            Self::lock(&exe)
        }

        pub fn path(&self) -> &Path {
            &self.canonical_path
        }

        pub fn dev_ino(&self) -> (u64, u64) {
            (self.dev, self.ino)
        }
    }

    // --- PinnedRuntimeDir (§3.7, B6) ---

    pub struct LockedFileHandle {
        pub(super) _fd: OwnedFd,
        pub(super) dev_ino: (u64, u64),
    }

    pub struct PinnedRuntimeDir {
        fd: OwnedFd,
        dev: u64,
        ino: u64,
    }

    impl fmt::Debug for PinnedRuntimeDir {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("PinnedRuntimeDir")
                .field("dev", &self.dev)
                .field("ino", &self.ino)
                .finish()
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct DirStatMeta {
        pub(super) mode: u32,
        pub(super) uid: u32,
    }

    pub(super) trait PathWalkBackend {
        type Handle;

        fn current_euid(&self) -> u32;
        fn open_root(&self) -> Result<Self::Handle, BridgeError>;
        fn open_child_nofollow(
            &self,
            parent: &Self::Handle,
            segment: &CStr,
        ) -> Result<Self::Handle, BridgeError>;
        fn stat_handle(&self, handle: &Self::Handle) -> Result<DirStatMeta, BridgeError>;
    }

    pub(super) struct LinuxPathWalkBackend;

    impl PathWalkBackend for LinuxPathWalkBackend {
        type Handle = OwnedFd;

        fn current_euid(&self) -> u32 {
            // SAFETY: `geteuid` has no preconditions.
            unsafe { libc::geteuid() }
        }

        fn open_root(&self) -> Result<OwnedFd, BridgeError> {
            let root_c = CString::new("/").expect("static slash");
            // SAFETY: Opening `/` with `O_DIRECTORY | O_CLOEXEC`.
            let raw = unsafe {
                libc::open(
                    root_c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(BridgeError::IoFailed);
            }
            // SAFETY: `raw` is newly opened.
            Ok(unsafe { OwnedFd::from_raw_fd(raw) })
        }

        fn open_child_nofollow(
            &self,
            parent: &OwnedFd,
            segment: &CStr,
        ) -> Result<OwnedFd, BridgeError> {
            let next_raw = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    segment.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_raw < 0 {
                let err = last_errno();
                return Err(match err {
                    libc::ELOOP | libc::ENOTDIR | libc::EACCES | libc::EPERM => {
                        BridgeError::InsecurePath
                    }
                    _ => BridgeError::IoFailed,
                });
            }
            // SAFETY: `next_raw` is newly opened.
            Ok(unsafe { OwnedFd::from_raw_fd(next_raw) })
        }

        fn stat_handle(&self, handle: &OwnedFd) -> Result<DirStatMeta, BridgeError> {
            let st = fstat_raw(handle.as_raw_fd()).map_err(|_| BridgeError::InsecurePath)?;
            Ok(DirStatMeta {
                mode: st.st_mode,
                uid: st.st_uid,
            })
        }
    }

    /// Verifies a parent directory component opened during `walk_parents_nofollow`:
    /// - Must be a real directory (`S_ISDIR`).
    /// - Must be owned by `euid` or `root` (`0`); foreign non-root UIDs are rejected.
    /// - Must NOT be group-writable or world-writable (`mode & 0o022 == 0`), except
    ///   for root-owned sticky system directories (`uid == 0 && S_ISVTX`, e.g. `/tmp`),
    ///   where POSIX sticky bit prevents non-root users from renaming or unlinking
    ///   `euid`-owned entries. Non-root sticky directories and non-sticky writable
    ///   root directories are rejected fail-closed.
    pub(super) fn verify_parent_dir_meta(meta: DirStatMeta, euid: u32) -> Result<(), BridgeError> {
        if (meta.mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(BridgeError::InsecurePath);
        }
        let is_owner = meta.uid == euid;
        let is_root = meta.uid == 0;
        if !is_owner && !is_root {
            return Err(BridgeError::InsecurePath);
        }
        if (meta.mode & 0o022) != 0 {
            let is_root_sticky = is_root && (meta.mode & libc::S_ISVTX) != 0;
            if !is_root_sticky {
                return Err(BridgeError::InsecurePath);
            }
        }
        Ok(())
    }

    pub(super) fn walk_parents_nofollow_with<B: PathWalkBackend>(
        backend: &B,
        segments: &[String],
    ) -> Result<B::Handle, BridgeError> {
        let euid = backend.current_euid();
        let mut cur = backend.open_root()?;
        let root_meta = backend.stat_handle(&cur)?;
        verify_parent_dir_meta(root_meta, euid)?;

        for seg in segments {
            let cseg = validate_c_segment(seg)?;
            let next = backend.open_child_nofollow(&cur, &cseg)?;
            let meta = backend.stat_handle(&next)?;
            verify_parent_dir_meta(meta, euid)?;
            cur = next;
        }
        Ok(cur)
    }

    impl PinnedRuntimeDir {
        pub fn dev_ino(&self) -> (u64, u64) {
            (self.dev, self.ino)
        }

        pub fn as_raw_fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }

        fn from_verified_fd(fd: OwnedFd) -> Result<Self, BridgeError> {
            let st = fstat_raw(fd.as_raw_fd()).map_err(|_| BridgeError::InsecurePath)?;
            // SAFETY: `geteuid` has no preconditions.
            let euid = unsafe { libc::geteuid() };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                || st.st_uid != euid
                || (st.st_mode & 0o077) != 0
            {
                return Err(BridgeError::InsecurePath);
            }
            Ok(Self {
                fd,
                dev: st.st_dev,
                ino: st.st_ino,
            })
        }

        fn walk_parents_nofollow(segments: &[String]) -> Result<OwnedFd, BridgeError> {
            walk_parents_nofollow_with(&LinuxPathWalkBackend, segments)
        }

        /// Opens an existing directory strictly without following any symlink
        /// component and verifies `S_ISDIR && uid == euid && mode & 0o077 == 0`.
        /// Never auto-chmods.
        pub fn open_existing(path: &Path) -> Result<Self, BridgeError> {
            let segments = validate_strict_absolute_path(path)?;
            let parent = Self::walk_parents_nofollow(&segments[..segments.len() - 1])?;
            let last = validate_c_segment(&segments[segments.len() - 1])?;
            let raw = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    last.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                let err = last_errno();
                return Err(match err {
                    libc::ELOOP | libc::ENOTDIR | libc::EACCES | libc::EPERM => {
                        BridgeError::InsecurePath
                    }
                    _ => BridgeError::IoFailed,
                });
            }
            // SAFETY: `raw` is newly opened.
            Self::from_verified_fd(unsafe { OwnedFd::from_raw_fd(raw) })
        }

        /// Opens or creates the final component as `0700` without following
        /// symlinks and never auto-chmods an existing loose directory.
        pub fn open_or_create_0700(path: &Path) -> Result<Self, BridgeError> {
            let segments = validate_strict_absolute_path(path)?;
            let parent = Self::walk_parents_nofollow(&segments[..segments.len() - 1])?;
            let last = validate_c_segment(&segments[segments.len() - 1])?;
            let raw = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    last.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            let fd = if raw >= 0 {
                // SAFETY: `raw` is newly opened.
                unsafe { OwnedFd::from_raw_fd(raw) }
            } else {
                let err = last_errno();
                if err != libc::ENOENT {
                    return Err(match err {
                        libc::ELOOP | libc::ENOTDIR | libc::EACCES | libc::EPERM => {
                            BridgeError::InsecurePath
                        }
                        _ => BridgeError::IoFailed,
                    });
                }
                // Create 0700 directory; if racing `EEXIST`, open & verify strictly.
                let mk_rc = unsafe { libc::mkdirat(parent.as_raw_fd(), last.as_ptr(), 0o700) };
                if mk_rc != 0 && last_errno() != libc::EEXIST {
                    return Err(BridgeError::IoFailed);
                }
                let raw2 = unsafe {
                    libc::openat(
                        parent.as_raw_fd(),
                        last.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if raw2 < 0 {
                    return Err(BridgeError::InsecurePath);
                }
                // SAFETY: `raw2` is newly opened.
                unsafe { OwnedFd::from_raw_fd(raw2) }
            };
            Self::from_verified_fd(fd)
        }

        pub fn open_or_create_subdir_0700(&self, name: &str) -> Result<Self, BridgeError> {
            let cname = validate_c_segment(name)?;
            let raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    cname.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            let fd = if raw >= 0 {
                // SAFETY: `raw` is newly opened.
                unsafe { OwnedFd::from_raw_fd(raw) }
            } else {
                let err = last_errno();
                if err != libc::ENOENT {
                    return Err(match err {
                        libc::ELOOP | libc::ENOTDIR | libc::EACCES | libc::EPERM => {
                            BridgeError::InsecurePath
                        }
                        _ => BridgeError::IoFailed,
                    });
                }
                let mk_rc = unsafe { libc::mkdirat(self.fd.as_raw_fd(), cname.as_ptr(), 0o700) };
                if mk_rc != 0 && last_errno() != libc::EEXIST {
                    return Err(BridgeError::IoFailed);
                }
                let raw2 = unsafe {
                    libc::openat(
                        self.fd.as_raw_fd(),
                        cname.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if raw2 < 0 {
                    return Err(BridgeError::InsecurePath);
                }
                // SAFETY: `raw2` is newly opened.
                unsafe { OwnedFd::from_raw_fd(raw2) }
            };
            Self::from_verified_fd(fd)
        }

        pub fn create_exclusive_subdir_0700(&self, name: &str) -> Result<Self, BridgeError> {
            let cname = validate_c_segment(name)?;
            let mk_rc = unsafe { libc::mkdirat(self.fd.as_raw_fd(), cname.as_ptr(), 0o700) };
            if mk_rc != 0 {
                return Err(BridgeError::IoFailed);
            }
            let raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    cname.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(BridgeError::InsecurePath);
            }
            // SAFETY: `raw` is newly opened.
            Self::from_verified_fd(unsafe { OwnedFd::from_raw_fd(raw) })
        }

        pub fn open_existing_subdir_verified(&self, name: &str) -> Result<Self, BridgeError> {
            let cname = validate_c_segment(name)?;
            let raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    cname.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(BridgeError::InsecurePath);
            }
            // SAFETY: `raw` is newly opened.
            let pinned = Self::from_verified_fd(unsafe { OwnedFd::from_raw_fd(raw) })?;
            let at_st = fstatat_nofollow_raw(self.fd.as_raw_fd(), &cname)
                .map_err(|_| BridgeError::LedgerInconsistent)?;
            if (at_st.st_dev, at_st.st_ino) != (pinned.dev, pinned.ino) {
                return Err(BridgeError::LedgerInconsistent);
            }
            Ok(pinned)
        }

        pub fn try_flock_exclusive(&self) -> Result<bool, BridgeError> {
            // SAFETY: Non-blocking `flock` on pinned directory FD.
            let rc = unsafe { libc::flock(self.fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                Ok(true)
            } else {
                let err = last_errno();
                if err == libc::EWOULDBLOCK || err == libc::EAGAIN {
                    Ok(false)
                } else {
                    Err(BridgeError::SystemCallFailed)
                }
            }
        }

        pub fn create_exclusive_lock_file(
            &self,
            name: &str,
        ) -> Result<(OwnedFd, (u64, u64)), BridgeError> {
            let cname = validate_c_segment(name)?;
            let raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    cname.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if raw < 0 {
                return Err(BridgeError::IoFailed);
            }
            // SAFETY: `raw` is newly opened.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let st = match fstat_raw(fd.as_raw_fd()) {
                Ok(st) => st,
                Err(_) => {
                    drop(fd);
                    unsafe {
                        let _ = libc::unlinkat(self.fd.as_raw_fd(), cname.as_ptr(), 0);
                    }
                    return Err(BridgeError::InsecurePath);
                }
            };
            let dev_ino = (st.st_dev, st.st_ino);
            // SAFETY: `geteuid` has no preconditions.
            let euid = unsafe { libc::geteuid() };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
                || st.st_uid != euid
                || (st.st_mode & 0o077) != 0
                || st.st_nlink != 1
            {
                let _ = self.safe_unlinkat(name, dev_ino);
                drop(fd);
                return Err(BridgeError::InsecurePath);
            }
            let rc = unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let _ = self.safe_unlinkat(name, dev_ino);
                drop(fd);
                return Err(BridgeError::SystemCallFailed);
            }
            Ok((fd, dev_ino))
        }

        /// Opens existing `instance.lock` WITHOUT `O_CREAT`, verifies attributes,
        /// acquires `flock(LOCK_EX | LOCK_NB)`, and verifies inode consistency.
        pub fn open_and_try_lock_existing_file(
            &self,
            name: &str,
        ) -> Result<Option<LockedFileHandle>, BridgeError> {
            let cname = validate_c_segment(name)?;
            let raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    cname.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(BridgeError::LedgerInconsistent);
            }
            // SAFETY: `raw` is newly opened.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let st = fstat_raw(fd.as_raw_fd()).map_err(|_| BridgeError::LedgerInconsistent)?;
            // SAFETY: `geteuid` has no preconditions.
            let euid = unsafe { libc::geteuid() };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
                || st.st_uid != euid
                || (st.st_mode & 0o077) != 0
                || st.st_nlink != 1
            {
                return Err(BridgeError::LedgerInconsistent);
            }
            let rc = unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = last_errno();
                if err == libc::EWOULDBLOCK || err == libc::EAGAIN {
                    return Ok(None);
                }
                return Err(BridgeError::SystemCallFailed);
            }
            let at_st = fstatat_nofollow_raw(self.fd.as_raw_fd(), &cname)
                .map_err(|_| BridgeError::LedgerInconsistent)?;
            if (at_st.st_dev, at_st.st_ino) != (st.st_dev, st.st_ino) {
                return Err(BridgeError::LedgerInconsistent);
            }
            Ok(Some(LockedFileHandle {
                _fd: fd,
                dev_ino: (st.st_dev, st.st_ino),
            }))
        }

        /// Atomically creates and publishes a regular `0600` file via `O_EXCL`
        /// temporary file + `fstat` + `renameat` + `fstatat` inode verification.
        pub fn write_atomic_ledger(
            &self,
            final_name: &str,
            contents: &[u8],
        ) -> Result<(u64, u64), BridgeError> {
            self.write_atomic_ledger_with_residuals(final_name, contents, None)
        }

        /// Production variant that forwards a real residual sink so any
        /// post-rename `fstatat` cleanup failure records
        /// `ResidualReason::RuntimeCleanupFailed` observably.
        pub fn write_atomic_ledger_with_residuals(
            &self,
            final_name: &str,
            contents: &[u8],
            residuals: Option<&Mutex<Vec<ResidualProcess>>>,
        ) -> Result<(u64, u64), BridgeError> {
            self.write_atomic_ledger_with_post_stat(
                final_name,
                contents,
                fstatat_nofollow_raw,
                residuals,
            )
        }

        /// Internal implementation with injectable post-rename `fstatat` hook.
        /// If post-rename verification fails, attempts verified cleanup of the
        /// final file by our known `dev_ino` (never unlinking a foreign inode),
        /// and records `ResidualReason::RuntimeCleanupFailed` if cleanup cannot
        /// safely remove or confirm absence of the final file.
        pub(super) fn write_atomic_ledger_with_post_stat<F>(
            &self,
            final_name: &str,
            contents: &[u8],
            post_stat: F,
            residuals: Option<&Mutex<Vec<ResidualProcess>>>,
        ) -> Result<(u64, u64), BridgeError>
        where
            F: FnOnce(RawFd, &CStr) -> Result<libc::stat, i32>,
        {
            let cfinal = validate_c_segment(final_name)?;
            let nonce = bytes_to_hex(&getrandom_bytes::<8>()?);
            let tmp_name = format!(".tmp-{nonce}");
            let ctmp = validate_c_segment(&tmp_name)?;

            let raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    ctmp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if raw < 0 {
                return Err(BridgeError::IoFailed);
            }
            // SAFETY: `raw` is newly opened.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };

            let mut written = 0usize;
            while written < contents.len() {
                // SAFETY: Valid slice passed to `write`.
                let rc = unsafe {
                    libc::write(
                        fd.as_raw_fd(),
                        contents[written..].as_ptr().cast(),
                        contents.len() - written,
                    )
                };
                if rc < 0 {
                    let err = last_errno();
                    if err == libc::EINTR {
                        continue;
                    }
                    drop(fd);
                    unsafe {
                        let _ = libc::unlinkat(self.fd.as_raw_fd(), ctmp.as_ptr(), 0);
                    }
                    return Err(BridgeError::IoFailed);
                }
                written += rc as usize;
            }

            let st = match fstat_raw(fd.as_raw_fd()) {
                Ok(st) => st,
                Err(_) => {
                    drop(fd);
                    unsafe {
                        let _ = libc::unlinkat(self.fd.as_raw_fd(), ctmp.as_ptr(), 0);
                    }
                    return Err(BridgeError::IoFailed);
                }
            };
            // SAFETY: `geteuid` has no preconditions.
            let euid = unsafe { libc::geteuid() };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
                || st.st_uid != euid
                || (st.st_mode & 0o077) != 0
                || st.st_nlink != 1
            {
                drop(fd);
                unsafe {
                    let _ = libc::unlinkat(self.fd.as_raw_fd(), ctmp.as_ptr(), 0);
                }
                return Err(BridgeError::LedgerInconsistent);
            }
            let dev_ino = (st.st_dev, st.st_ino);
            drop(fd);

            // SAFETY: Atomic rename within the same pinned directory FD.
            let ren = unsafe {
                libc::renameat(
                    self.fd.as_raw_fd(),
                    ctmp.as_ptr(),
                    self.fd.as_raw_fd(),
                    cfinal.as_ptr(),
                )
            };
            if ren != 0 {
                unsafe {
                    let _ = libc::unlinkat(self.fd.as_raw_fd(), ctmp.as_ptr(), 0);
                }
                return Err(BridgeError::IoFailed);
            }

            let post_ok = match post_stat(self.fd.as_raw_fd(), &cfinal) {
                Ok(post) => {
                    (post.st_dev, post.st_ino) == dev_ino
                        && (post.st_mode & libc::S_IFMT) == libc::S_IFREG
                        && post.st_nlink == 1
                }
                Err(_) => false,
            };
            if !post_ok {
                match self.safe_unlinkat(final_name, dev_ino) {
                    Ok(SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent) => {}
                    Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                        if let Some(res) = residuals {
                            let pid = std::process::id();
                            let mut guard = res.lock().unwrap_or_else(|p| p.into_inner());
                            if !guard.iter().any(|r| {
                                r.pid == pid && r.reason == ResidualReason::RuntimeCleanupFailed
                            }) {
                                guard.push(ResidualProcess {
                                    pid,
                                    reason: ResidualReason::RuntimeCleanupFailed,
                                });
                            }
                        }
                    }
                }
                return Err(BridgeError::LedgerInconsistent);
            }
            Ok(dev_ino)
        }

        pub fn read_regular_file_verified(
            &self,
            name: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, (u64, u64)), BridgeError> {
            let cname = validate_c_segment(name)?;
            let raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    cname.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(BridgeError::LedgerInconsistent);
            }
            // SAFETY: `raw` is newly opened.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let st = fstat_raw(fd.as_raw_fd()).map_err(|_| BridgeError::LedgerInconsistent)?;
            // SAFETY: `geteuid` has no preconditions.
            let euid = unsafe { libc::geteuid() };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
                || st.st_uid != euid
                || (st.st_mode & 0o077) != 0
                || st.st_nlink != 1
            {
                return Err(BridgeError::LedgerInconsistent);
            }
            let mut out = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                // SAFETY: Reading into valid local stack buffer.
                let rc =
                    unsafe { libc::read(fd.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) };
                if rc < 0 {
                    let err = last_errno();
                    if err == libc::EINTR {
                        continue;
                    }
                    return Err(BridgeError::IoFailed);
                }
                if rc == 0 {
                    break;
                }
                let n = rc as usize;
                if out.len() + n > max_bytes {
                    return Err(BridgeError::LedgerInconsistent);
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Ok((out, (st.st_dev, st.st_ino)))
        }

        pub fn safe_unlinkat(
            &self,
            name: &str,
            expected_dev_ino: (u64, u64),
        ) -> Result<SafeUnlinkOutcome, BridgeError> {
            let cname = validate_c_segment(name)?;
            let st = match fstatat_nofollow_raw(self.fd.as_raw_fd(), &cname) {
                Ok(st) => st,
                Err(libc::ENOENT) => return Ok(SafeUnlinkOutcome::AlreadyAbsent),
                Err(_) => return Err(BridgeError::IoFailed),
            };
            // SAFETY: `geteuid` has no preconditions.
            let euid = unsafe { libc::geteuid() };
            if (st.st_dev, st.st_ino) != expected_dev_ino
                || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
                || st.st_uid != euid
            {
                return Ok(SafeUnlinkOutcome::InodeMismatch);
            }
            // SAFETY: Unlinking verified inode in pinned directory.
            let rc = unsafe { libc::unlinkat(self.fd.as_raw_fd(), cname.as_ptr(), 0) };
            if rc == 0 {
                Ok(SafeUnlinkOutcome::Removed)
            } else if last_errno() == libc::ENOENT {
                Ok(SafeUnlinkOutcome::AlreadyAbsent)
            } else {
                Err(BridgeError::IoFailed)
            }
        }

        pub fn safe_rmdir_child(
            &self,
            name: &str,
            expected_dev_ino: (u64, u64),
        ) -> Result<SafeUnlinkOutcome, BridgeError> {
            let cname = validate_c_segment(name)?;
            let st = match fstatat_nofollow_raw(self.fd.as_raw_fd(), &cname) {
                Ok(st) => st,
                Err(libc::ENOENT) => return Ok(SafeUnlinkOutcome::AlreadyAbsent),
                Err(_) => return Err(BridgeError::IoFailed),
            };
            // SAFETY: `geteuid` has no preconditions.
            let euid = unsafe { libc::geteuid() };
            if (st.st_dev, st.st_ino) != expected_dev_ino
                || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                || st.st_uid != euid
            {
                return Ok(SafeUnlinkOutcome::InodeMismatch);
            }
            // SAFETY: Removing verified empty child directory.
            let rc =
                unsafe { libc::unlinkat(self.fd.as_raw_fd(), cname.as_ptr(), libc::AT_REMOVEDIR) };
            if rc == 0 {
                Ok(SafeUnlinkOutcome::Removed)
            } else if last_errno() == libc::ENOENT {
                Ok(SafeUnlinkOutcome::AlreadyAbsent)
            } else {
                Err(BridgeError::IoFailed)
            }
        }

        pub fn list_entry_names(&self) -> Result<Vec<String>, BridgeError> {
            // Duplicate the directory FD so `fdopendir` + `closedir` does not
            // disturb `self.fd` or its `flock`.
            // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` on valid pinned dirfd.
            let dup = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if dup < 0 {
                return Err(BridgeError::IoFailed);
            }
            // SAFETY: `fdopendir` takes ownership of `dup` on non-null return.
            let dir = unsafe { libc::fdopendir(dup) };
            if dir.is_null() {
                unsafe {
                    let _ = libc::close(dup);
                }
                return Err(BridgeError::IoFailed);
            }
            // Rewind to beginning since duplicated FD shares file offset.
            // SAFETY: `dir` is non-null.
            unsafe {
                libc::rewinddir(dir);
            }
            let mut names = Vec::new();
            let mut read_err = false;
            loop {
                unsafe {
                    *libc::__errno_location() = 0;
                }
                let ent = unsafe { libc::readdir(dir) };
                if ent.is_null() {
                    let err = unsafe { *libc::__errno_location() };
                    if err != 0 {
                        read_err = true;
                    }
                    break;
                }
                // SAFETY: `d_name` is NUL-terminated.
                let bytes = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes() };
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                if let Ok(name) = std::str::from_utf8(bytes) {
                    names.push(name.to_owned());
                }
            }
            // SAFETY: `dir` is uniquely owned here.
            unsafe {
                libc::closedir(dir);
            }
            if read_err {
                return Err(BridgeError::IoFailed);
            }
            names.sort();
            Ok(names)
        }
    }

    pub(super) fn resolve_bridge_runtime_root(
        explicit_runtime_dir: Option<&Path>,
        state_dir: Option<&Path>,
    ) -> Result<PinnedRuntimeDir, BridgeError> {
        if let Some(dir) = explicit_runtime_dir {
            return PinnedRuntimeDir::open_or_create_0700(dir);
        }
        if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
            && !xdg.is_empty()
        {
            let xdg_path = PathBuf::from(xdg);
            if let Ok(pinned_xdg) = PinnedRuntimeDir::open_existing(&xdg_path)
                && let Ok(sub) = pinned_xdg.open_or_create_subdir_0700("clowder-mcp")
            {
                return Ok(sub);
            }
        }
        if let Some(state) = state_dir {
            let pinned_state = PinnedRuntimeDir::open_or_create_0700(state)?;
            return pinned_state.open_or_create_subdir_0700("ipc");
        }
        Err(BridgeError::InsecurePath)
    }

    // --- BridgeRuntimeInstance (dual flock + owner.json inode binding + B5 RAII rollback) ---

    pub(super) trait AcquireBackend {
        fn check_pidfd_supported(&self) -> Result<(), BridgeError>;
        fn host_pid(&self) -> u32;
        fn random_nonce(&self) -> Result<String, BridgeError>;
        fn try_flock_inst_dir(&self, inst_dir: &PinnedRuntimeDir) -> Result<bool, BridgeError>;
        fn create_lock_file(
            &self,
            inst_dir: &PinnedRuntimeDir,
            name: &str,
        ) -> Result<(OwnedFd, (u64, u64)), BridgeError>;
        fn read_host_proc_stat(&self, pid: u32) -> Result<Option<LiveProcStat>, BridgeError>;
        fn read_boot_id(&self) -> Result<String, BridgeError>;
        fn serialize_owner_ledger(&self, ledger: &OwnerLedger) -> Result<Vec<u8>, BridgeError>;
        fn write_owner_ledger(
            &self,
            inst_dir: &PinnedRuntimeDir,
            name: &str,
            bytes: &[u8],
            residuals: Option<&Mutex<Vec<ResidualProcess>>>,
        ) -> Result<(u64, u64), BridgeError>;
        fn post_owner_write_hook(&self, _inst_dir: &PinnedRuntimeDir) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    pub(super) struct LinuxAcquireBackend;

    impl AcquireBackend for LinuxAcquireBackend {
        fn check_pidfd_supported(&self) -> Result<(), BridgeError> {
            check_pidfd_self_support()
        }

        fn host_pid(&self) -> u32 {
            // SAFETY: `getpid` is always safe.
            (unsafe { libc::getpid() }) as u32
        }

        fn random_nonce(&self) -> Result<String, BridgeError> {
            Ok(bytes_to_hex(&getrandom_bytes::<4>()?))
        }

        fn try_flock_inst_dir(&self, inst_dir: &PinnedRuntimeDir) -> Result<bool, BridgeError> {
            inst_dir.try_flock_exclusive()
        }

        fn create_lock_file(
            &self,
            inst_dir: &PinnedRuntimeDir,
            name: &str,
        ) -> Result<(OwnedFd, (u64, u64)), BridgeError> {
            inst_dir.create_exclusive_lock_file(name)
        }

        fn read_host_proc_stat(&self, pid: u32) -> Result<Option<LiveProcStat>, BridgeError> {
            read_proc_stat_raw(pid)
        }

        fn read_boot_id(&self) -> Result<String, BridgeError> {
            read_boot_id_raw()
        }

        fn serialize_owner_ledger(&self, ledger: &OwnerLedger) -> Result<Vec<u8>, BridgeError> {
            serde_json::to_vec(ledger).map_err(|_| BridgeError::IoFailed)
        }

        fn write_owner_ledger(
            &self,
            inst_dir: &PinnedRuntimeDir,
            name: &str,
            bytes: &[u8],
            residuals: Option<&Mutex<Vec<ResidualProcess>>>,
        ) -> Result<(u64, u64), BridgeError> {
            inst_dir.write_atomic_ledger_with_residuals(name, bytes, residuals)
        }
    }

    /// Executes synchronous acquire rollback (unlink verified `owner.json` /
    /// `instance.lock`, release both `flock` FDs, remove empty instance dir).
    /// ONLY invoked from explicit non-Drop error handling or off-thread on the
    /// `bridge-spawner-reaper` thread — NEVER from any `Drop` impl (B3-1 / B5).
    fn execute_acquire_rollback(
        env_dir: Option<PinnedRuntimeDir>,
        inst_dir_name: &str,
        inst_dir: Option<Arc<PinnedRuntimeDir>>,
        lock_fd: Option<OwnedFd>,
        lock_dev_ino: Option<(u64, u64)>,
        owner_ledger_dev_ino: Option<(u64, u64)>,
    ) -> bool {
        let mut inconsistent = false;

        if let Some(dir) = inst_dir.as_ref() {
            if let Some(owner_di) = owner_ledger_dev_ino {
                match dir.safe_unlinkat("owner.json", owner_di) {
                    Ok(SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent) => {}
                    Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                        inconsistent = true;
                    }
                }
            }
            if let Some(lock_di) = lock_dev_ino {
                match dir.safe_unlinkat("instance.lock", lock_di) {
                    Ok(SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent) => {}
                    Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                        inconsistent = true;
                    }
                }
            }
        }

        // Release `instance.lock` flock and close FD before dropping `inst_dir`.
        drop(lock_fd);

        // Record `(dev, ino)` and drop `inst_dir` to release `inst_dirfd` flock.
        let inst_dir_dev_ino = inst_dir.map(|d| d.dev_ino());

        if let (Some(env_dir), Some(dir_di)) = (env_dir, inst_dir_dev_ino) {
            match env_dir.safe_rmdir_child(inst_dir_name, dir_di) {
                Ok(SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent) => {}
                Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                    inconsistent = true;
                }
            }
        }

        inconsistent
    }

    /// Rollback guard for `BridgeRuntimeInstance::acquire` (B3-1 / B5).
    /// - On normal `acquire_with` error paths, `acquire_with` explicitly calls
    ///   `rollback_now()` (outside `Drop`) to clean up verified inodes and
    ///   surface `ResidualReason::AcquireRollbackFailed`.
    /// - `Drop` is STRICTLY O(1) non-blocking (B3-1): ZERO `Mutex::lock()`,
    ///   ZERO `safe_unlinkat`, ZERO `safe_rmdir_child`. If dropped without
    ///   `commit()` or explicit `rollback_now()` (e.g., unwind), it either
    ///   hands off cleanup via `try_send(SpawnerCommand::RollbackAcquire)` or
    ///   releases FDs lock-free and records residuals without blocking.
    pub(super) struct InstanceAcquireRollbackGuard<'a> {
        pub(super) env_dir: Option<PinnedRuntimeDir>,
        pub(super) inst_dir_name: String,
        pub(super) inst_dir: Option<Arc<PinnedRuntimeDir>>,
        pub(super) lock_fd: Option<OwnedFd>,
        pub(super) lock_dev_ino: Option<(u64, u64)>,
        pub(super) owner_ledger_dev_ino: Option<(u64, u64)>,
        pub(super) host_pid: u32,
        pub(super) rollback_residuals: Option<&'a Mutex<Vec<ResidualProcess>>>,
        pub(super) handoff_residuals: Option<Arc<Mutex<Vec<ResidualProcess>>>>,
        pub(super) handoff_fallback: Option<Arc<LockFreeHandoffResiduals>>,
        pub(super) reaper_tx: Option<mpsc::SyncSender<SpawnerCommand>>,
        pub(super) rollback_failed: &'a mut bool,
        pub(super) committed: bool,
    }

    impl<'a> InstanceAcquireRollbackGuard<'a> {
        /// Explicit non-Drop synchronous rollback called on normal `acquire_with`
        /// error returns (B5).
        pub(super) fn rollback_now(&mut self) {
            if self.committed {
                return;
            }
            self.committed = true;

            let inconsistent = execute_acquire_rollback(
                self.env_dir.take(),
                &self.inst_dir_name,
                self.inst_dir.take(),
                self.lock_fd.take(),
                self.lock_dev_ino.take(),
                self.owner_ledger_dev_ino.take(),
            );

            if inconsistent {
                *self.rollback_failed = true;
                if let Some(residuals) = self.rollback_residuals {
                    let mut guard = residuals.lock().unwrap_or_else(|p| p.into_inner());
                    if !guard.iter().any(|r| {
                        r.pid == self.host_pid && r.reason == ResidualReason::AcquireRollbackFailed
                    }) {
                        guard.push(ResidualProcess {
                            pid: self.host_pid,
                            reason: ResidualReason::AcquireRollbackFailed,
                        });
                    }
                }
            }
        }

        fn record_drop_residual_nonblocking(&self, reason: ResidualReason) {
            let mut recorded_in_mutex = false;
            if let Some(residuals) = self.rollback_residuals {
                match residuals.try_lock() {
                    Ok(mut guard) => {
                        if !guard
                            .iter()
                            .any(|r| r.pid == self.host_pid && r.reason == reason)
                        {
                            guard.push(ResidualProcess {
                                pid: self.host_pid,
                                reason,
                            });
                        }
                        recorded_in_mutex = true;
                    }
                    Err(TryLockError::Poisoned(poison)) => {
                        let mut guard = poison.into_inner();
                        if !guard
                            .iter()
                            .any(|r| r.pid == self.host_pid && r.reason == reason)
                        {
                            guard.push(ResidualProcess {
                                pid: self.host_pid,
                                reason,
                            });
                        }
                        recorded_in_mutex = true;
                    }
                    Err(TryLockError::WouldBlock) => {}
                }
            } else if let Some(residuals) = self.handoff_residuals.as_ref() {
                match residuals.try_lock() {
                    Ok(mut guard) => {
                        if !guard
                            .iter()
                            .any(|r| r.pid == self.host_pid && r.reason == reason)
                        {
                            guard.push(ResidualProcess {
                                pid: self.host_pid,
                                reason,
                            });
                        }
                        recorded_in_mutex = true;
                    }
                    Err(TryLockError::Poisoned(poison)) => {
                        let mut guard = poison.into_inner();
                        if !guard
                            .iter()
                            .any(|r| r.pid == self.host_pid && r.reason == reason)
                        {
                            guard.push(ResidualProcess {
                                pid: self.host_pid,
                                reason,
                            });
                        }
                        recorded_in_mutex = true;
                    }
                    Err(TryLockError::WouldBlock) => {}
                }
            }
            if !recorded_in_mutex && let Some(fallback) = self.handoff_fallback.as_ref() {
                fallback.record(self.host_pid, reason);
            }
        }

        fn commit(
            mut self,
            owner_identity: ProcessIdentity,
        ) -> Result<BridgeRuntimeInstance, BridgeError> {
            let env_dir = self.env_dir.take().ok_or(BridgeError::SystemCallFailed)?;
            let inst_dir = self.inst_dir.take().ok_or(BridgeError::SystemCallFailed)?;
            let lock_fd = self.lock_fd.take().ok_or(BridgeError::SystemCallFailed)?;
            let lock_dev_ino = self
                .lock_dev_ino
                .take()
                .ok_or(BridgeError::SystemCallFailed)?;
            let owner_ledger_dev_ino = self
                .owner_ledger_dev_ino
                .take()
                .ok_or(BridgeError::SystemCallFailed)?;
            self.committed = true;

            Ok(BridgeRuntimeInstance {
                env_dir,
                inst_dir_name: std::mem::take(&mut self.inst_dir_name),
                inst_dir,
                lock_fd: AtomicI32::new(lock_fd.into_raw_fd()),
                lock_dev_ino,
                owner_ledger_dev_ino,
                owner_identity,
                shutdown_done: AtomicBool::new(false),
            })
        }
    }

    impl Drop for InstanceAcquireRollbackGuard<'_> {
        fn drop(&mut self) {
            // Strictly O(1) non-blocking Drop (B3-1): NEVER call `Mutex::lock()`,
            // `safe_unlinkat`, or `safe_rmdir_child` inside Drop.
            if self.committed {
                return;
            }
            self.committed = true;

            let env_dir = self.env_dir.take();
            let inst_dir = self.inst_dir.take();
            let lock_fd = self.lock_fd.take();
            let lock_dev_ino = self.lock_dev_ino.take();
            let owner_ledger_dev_ino = self.owner_ledger_dev_ino.take();

            if let Some(tx) = self.reaper_tx.take() {
                let cmd = SpawnerCommand::RollbackAcquire {
                    env_dir,
                    inst_dir_name: std::mem::take(&mut self.inst_dir_name),
                    inst_dir,
                    lock_fd,
                    lock_dev_ino,
                    owner_ledger_dev_ino,
                    host_pid: self.host_pid,
                    rollback_residuals: self.handoff_residuals.clone(),
                };
                if let Err(mpsc::TrySendError::Full(cmd) | mpsc::TrySendError::Disconnected(cmd)) =
                    tx.try_send(cmd)
                {
                    // Drop `cmd` (releases FDs only; retains ledgers on disk for startup sweep).
                    drop(cmd);
                    *self.rollback_failed = true;
                    self.record_drop_residual_nonblocking(ResidualReason::ReaperHandoffFailed);
                    self.record_drop_residual_nonblocking(ResidualReason::AcquireRollbackFailed);
                }
            } else {
                // No reaper handoff attached: release FDs only (zero unlink/rmdir I/O),
                // retain files conservatively for next startup sweep, and record
                // residual strictly lock-free.
                drop(lock_fd);
                drop(inst_dir);
                drop(env_dir);
                *self.rollback_failed = true;
                self.record_drop_residual_nonblocking(ResidualReason::AcquireRollbackFailed);
            }
        }
    }

    pub struct BridgeRuntimeInstance {
        env_dir: PinnedRuntimeDir,
        inst_dir_name: String,
        inst_dir: Arc<PinnedRuntimeDir>,
        lock_fd: AtomicI32,
        lock_dev_ino: (u64, u64),
        owner_ledger_dev_ino: (u64, u64),
        owner_identity: ProcessIdentity,
        shutdown_done: AtomicBool,
    }

    impl BridgeRuntimeInstance {
        pub fn acquire(
            runtime_dir: Option<&Path>,
            state_dir: Option<&Path>,
            environment_id: &str,
            locked_exe: &LockedBinary,
        ) -> Result<Self, BridgeError> {
            Self::acquire_with_residuals(runtime_dir, state_dir, environment_id, locked_exe, None)
        }

        /// Production acquisition entry point that forwards a real residual sink
        /// so `owner.json` post-rename cleanup failures and acquire rollback
        /// failures are recorded observably (`RuntimeCleanupFailed` /
        /// `AcquireRollbackFailed`).
        pub fn acquire_with_residuals(
            runtime_dir: Option<&Path>,
            state_dir: Option<&Path>,
            environment_id: &str,
            locked_exe: &LockedBinary,
            residuals: Option<&Mutex<Vec<ResidualProcess>>>,
        ) -> Result<Self, BridgeError> {
            Self::acquire_with(
                &LinuxAcquireBackend,
                runtime_dir,
                state_dir,
                environment_id,
                locked_exe.dev_ino(),
                residuals,
            )
        }

        pub(super) fn acquire_with<A: AcquireBackend>(
            backend: &A,
            runtime_dir: Option<&Path>,
            state_dir: Option<&Path>,
            environment_id: &str,
            locked_exe_dev_ino: (u64, u64),
            rollback_residuals: Option<&Mutex<Vec<ResidualProcess>>>,
        ) -> Result<Self, BridgeError> {
            backend.check_pidfd_supported()?;
            if environment_id.is_empty() || environment_id.len() > 128 {
                return Err(BridgeError::InvalidConfig);
            }
            let root = resolve_bridge_runtime_root(runtime_dir, state_dir)?;
            let env_hash = &sha256_hex(environment_id.as_bytes())[..12];
            let env_dir = root.open_or_create_subdir_0700(env_hash)?;

            let host_pid = backend.host_pid();
            let nonce = backend.random_nonce()?;
            let inst_dir_name = format!("d{host_pid}-{nonce}");
            let inst_dir = Arc::new(env_dir.create_exclusive_subdir_0700(&inst_dir_name)?);

            let mut rollback_failed = false;
            let mut guard = InstanceAcquireRollbackGuard {
                env_dir: Some(env_dir),
                inst_dir_name,
                inst_dir: Some(inst_dir),
                lock_fd: None,
                lock_dev_ino: None,
                owner_ledger_dev_ino: None,
                host_pid,
                rollback_residuals,
                handoff_residuals: None,
                handoff_fallback: None,
                reaper_tx: None,
                rollback_failed: &mut rollback_failed,
                committed: false,
            };

            let setup_res = (|guard: &mut InstanceAcquireRollbackGuard<'_>| -> Result<ProcessIdentity, BridgeError> {
                // Dual lock #1: flock on `inst_dirfd`.
                let dir_locked = {
                    let d = guard.inst_dir.as_ref().expect("inst_dir armed");
                    backend.try_flock_inst_dir(d)?
                };
                if !dir_locked {
                    return Err(BridgeError::SystemCallFailed);
                }

                // Dual lock #2: exclusive `instance.lock` FD + flock.
                let (lock_fd, lock_dev_ino) = {
                    let d = guard.inst_dir.as_ref().expect("inst_dir armed");
                    backend.create_lock_file(d, "instance.lock")?
                };
                guard.lock_fd = Some(lock_fd);
                guard.lock_dev_ino = Some(lock_dev_ino);

                let stat = backend
                    .read_host_proc_stat(host_pid)?
                    .ok_or(BridgeError::SystemCallFailed)?;
                let boot_id = backend.read_boot_id()?;
                let (exe_dev, exe_ino) = locked_exe_dev_ino;
                let owner_identity = ProcessIdentity {
                    pid: host_pid,
                    starttime_ticks: stat.starttime_ticks,
                    boot_id,
                    exe_dev,
                    exe_ino,
                };

                let (dir_dev, dir_ino) = guard.inst_dir.as_ref().expect("inst_dir armed").dev_ino();
                let owner_ledger = OwnerLedger {
                    dir_dev,
                    dir_ino,
                    lock_dev: lock_dev_ino.0,
                    lock_ino: lock_dev_ino.1,
                    instance_nonce: nonce,
                    owner: owner_identity.clone(),
                };
                let json_bytes = backend.serialize_owner_ledger(&owner_ledger)?;
                let owner_ledger_dev_ino = {
                    let d = guard.inst_dir.as_ref().expect("inst_dir armed");
                    backend.write_owner_ledger(d, "owner.json", &json_bytes, rollback_residuals)?
                };
                guard.owner_ledger_dev_ino = Some(owner_ledger_dev_ino);

                {
                    let d = guard.inst_dir.as_ref().expect("inst_dir armed");
                    backend.post_owner_write_hook(d)?;
                }

                Ok(owner_identity)
            })(&mut guard);

            match setup_res {
                Ok(owner_identity) => guard.commit(owner_identity),
                Err(err) => {
                    // Explicit non-Drop rollback on normal acquire failure (B3-1 / B5).
                    guard.rollback_now();
                    drop(guard);
                    if rollback_failed {
                        Err(BridgeError::LedgerInconsistent)
                    } else {
                        Err(err)
                    }
                }
            }
        }

        fn release_lock_fd(&self) {
            let raw = self.lock_fd.swap(-1, Ordering::AcqRel);
            if raw >= 0 {
                // SAFETY: `raw` was exclusively owned by `self.lock_fd` and swapped to `-1`.
                unsafe {
                    let _ = libc::close(raw);
                }
            }
        }

        pub fn inst_dir(&self) -> Arc<PinnedRuntimeDir> {
            Arc::clone(&self.inst_dir)
        }

        pub fn inst_dir_name(&self) -> &str {
            &self.inst_dir_name
        }

        pub fn owner_identity(&self) -> &ProcessIdentity {
            &self.owner_identity
        }

        pub fn write_bridge_ledger(
            &self,
            bridge_id: &str,
            child_pid: u32,
            child_starttime_ticks: u64,
            exe_dev_ino: (u64, u64),
        ) -> Result<(String, (u64, u64)), BridgeError> {
            self.write_bridge_ledger_with_residuals(
                bridge_id,
                child_pid,
                child_starttime_ticks,
                exe_dev_ino,
                None,
            )
        }

        /// Production bridge ledger writer that forwards the host's residual
        /// sink so any post-rename `fstatat` cleanup failure records
        /// `ResidualReason::RuntimeCleanupFailed`.
        pub fn write_bridge_ledger_with_residuals(
            &self,
            bridge_id: &str,
            child_pid: u32,
            child_starttime_ticks: u64,
            exe_dev_ino: (u64, u64),
            residuals: Option<&Mutex<Vec<ResidualProcess>>>,
        ) -> Result<(String, (u64, u64)), BridgeError> {
            self.write_bridge_ledger_with_post_stat(
                bridge_id,
                child_pid,
                child_starttime_ticks,
                exe_dev_ino,
                fstatat_nofollow_raw,
                residuals,
            )
        }

        pub(super) fn write_bridge_ledger_with_post_stat<F>(
            &self,
            bridge_id: &str,
            child_pid: u32,
            child_starttime_ticks: u64,
            exe_dev_ino: (u64, u64),
            post_stat: F,
            residuals: Option<&Mutex<Vec<ResidualProcess>>>,
        ) -> Result<(String, (u64, u64)), BridgeError>
        where
            F: FnOnce(RawFd, &CStr) -> Result<libc::stat, i32>,
        {
            let short = bridge_id.strip_prefix("brg_").unwrap_or(bridge_id);
            let b8: String = short.chars().take(8).collect();
            let ledger_name = format!("b{b8}.pid.json");
            let (dir_dev, dir_ino) = self.inst_dir.dev_ino();
            let ledger = BridgeLedger {
                dir_dev,
                dir_ino,
                owner_pid: self.owner_identity.pid,
                owner_starttime_ticks: self.owner_identity.starttime_ticks,
                owner_boot_id: self.owner_identity.boot_id.clone(),
                bridge: ProcessIdentity {
                    pid: child_pid,
                    starttime_ticks: child_starttime_ticks,
                    boot_id: self.owner_identity.boot_id.clone(),
                    exe_dev: exe_dev_ino.0,
                    exe_ino: exe_dev_ino.1,
                },
            };
            let bytes = serde_json::to_vec(&ledger).map_err(|_| BridgeError::IoFailed)?;
            let dev_ino = self.inst_dir.write_atomic_ledger_with_post_stat(
                &ledger_name,
                &bytes,
                post_stat,
                residuals,
            )?;
            Ok((ledger_name, dev_ino))
        }

        /// Releases locks and removes `owner.json`, `instance.lock`, and the
        /// empty instance directory ONLY when `has_residuals == false`.
        /// When `has_residuals == true`, retains all ledger files & directory
        /// intact for the next startup sweep (§3.6(2), B9).
        /// Surfaces any `safe_unlinkat` / `safe_rmdir_child` inconsistency or
        /// I/O error as `Err(BridgeError::LedgerInconsistent)` instead of
        /// silently ignoring it.
        pub fn shutdown(&self, has_residuals: bool) -> Result<(), BridgeError> {
            if self.shutdown_done.swap(true, Ordering::AcqRel) {
                return Ok(());
            }
            let mut inconsistent = false;
            if !has_residuals {
                match self
                    .inst_dir
                    .safe_unlinkat("owner.json", self.owner_ledger_dev_ino)
                {
                    Ok(SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent) => {}
                    Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                        inconsistent = true;
                    }
                }
                if !inconsistent {
                    match self
                        .inst_dir
                        .safe_unlinkat("instance.lock", self.lock_dev_ino)
                    {
                        Ok(SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent) => {}
                        Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                            inconsistent = true;
                        }
                    }
                }
            }
            // Always release `lock_fd` lock-free to avoid leaking FD/flock.
            self.release_lock_fd();

            if !has_residuals && !inconsistent {
                match self
                    .env_dir
                    .safe_rmdir_child(&self.inst_dir_name, self.inst_dir.dev_ino())
                {
                    Ok(SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent) => {}
                    Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                        inconsistent = true;
                    }
                }
            }

            if inconsistent {
                Err(BridgeError::LedgerInconsistent)
            } else {
                Ok(())
            }
        }
        /// Strictly O(1) non-blocking lock release for `Drop` paths (B3-1):
        /// marks shutdown done and closes `lock_fd` atomically without any
        /// Mutex locks or unlink/rmdir filesystem I/O. Ledgers stay intact on
        /// disk for the next startup sweep once locks release.
        pub fn release_locks_nonblocking(&self) {
            self.shutdown_done.store(true, Ordering::Release);
            self.release_lock_fd();
        }
    }

    impl Drop for BridgeRuntimeInstance {
        fn drop(&mut self) {
            // Strictly O(1) non-blocking Drop (B3-1): release lock FD lock-free
            // without Mutex locks or directory scanning/unlink I/O. If explicit
            // `shutdown()` was never called, ledgers are conservatively retained
            // for the next startup sweep once locks close.
            self.release_locks_nonblocking();
        }
    }

    /// Owns the dedicated `"bridge-runtime-reaper"` background thread spawned
    /// for production connection-level `BridgeRuntimeInstance` cleanup handoff
    /// (B3-1).
    ///
    /// - Normal exit: drop the paired `BridgeRuntimeCleanupHandoff` first, then
    ///   call `stop_and_join()` (outside `Drop`) so the idle thread exits cleanly.
    ///   The join is BOUNDED (B1): a reaper wedged in a blocking path never
    ///   blocks daemon exit; see `RuntimeReaperStopOutcome::TimedOut`.
    /// - Cancellation / `Drop` path: the guard hands the worker to the
    ///   process-wide lingering owner without joining (strictly non-blocking,
    ///   `retain_lingering_nonblocking`); the thread finishes the handed-off
    ///   `ShutdownRuntime` command, observes channel disconnect, and exits on
    ///   its own; `reap_lingering()` later joins it and exports its residuals.
    pub struct BridgeRuntimeCleanupWorker {
        pub(super) thread: Option<std::thread::JoinHandle<()>>,
        pub(super) residuals: Arc<Mutex<Vec<ResidualProcess>>>,
        pub(super) handoff_fallback: Arc<LockFreeHandoffResiduals>,
        pub(super) stop_signal: Arc<ReaperStopSignal>,
    }

    impl BridgeRuntimeCleanupWorker {
        pub fn residual_snapshot(&self) -> Vec<ResidualProcess> {
            let mut out = self
                .residuals
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            self.handoff_fallback.snapshot_into(&mut out);
            out
        }

        /// Best-effort residual snapshot that never waits on the residuals
        /// mutex (`try_lock`): whatever the mutex does not yield right now is
        /// read from the wait-free fallback table instead. Used on bounded
        /// exit paths right after a `ReaperHandoffFailed` was recorded via
        /// `record_residual_nonblocking`, which stores into exactly one of the
        /// two sinks, so the record is always observable here.
        pub fn try_residual_snapshot(&self) -> Vec<ResidualProcess> {
            let mut out = match self.residuals.try_lock() {
                Ok(guard) => guard.clone(),
                Err(TryLockError::Poisoned(poison)) => poison.into_inner().clone(),
                Err(TryLockError::WouldBlock) => Vec::new(),
            };
            self.handoff_fallback.snapshot_into(&mut out);
            out
        }

        /// Non-blocking capacity / overflow metrics of the bounded lock-free
        /// handoff residual table shared with this worker's reaper (#204):
        /// counters only, never paths or credentials.
        pub fn handoff_residual_metrics(&self) -> HandoffResidualMetrics {
            self.handoff_fallback.metrics()
        }

        /// `true` once the dedicated reaper thread has exited (or was already
        /// joined); never blocks.
        pub(super) fn reaper_finished(&self) -> bool {
            self.thread
                .as_ref()
                .is_none_or(|handle| handle.is_finished())
        }

        /// Explicitly stops and joins the dedicated runtime-cleanup reaper on
        /// normal (non-Drop) exit paths after the paired handoff has been dropped.
        ///
        /// BOUNDED (B1): arms the wait-free stop signal (with a short drain
        /// grace so a queued handoff completes first), then waits at most
        /// `RUNTIME_REAPER_JOIN_BUDGET` for the thread to finish. `join()` is
        /// only called after `is_finished()` so it returns immediately. On
        /// timeout the reaper may be wedged anywhere (e.g. `safe_unlinkat`,
        /// `safe_rmdir_child`); the caller is never blocked and a
        /// `ReaperHandoffFailed` residual is recorded lock-free (the reaper may
        /// itself be blocked on the residuals mutex). The live `JoinHandle`
        /// stays owned by this worker (never reported completed, never a double
        /// join); the production owner then transfers it to the process-wide
        /// lingering owner (`retain_lingering`) so it is never lost, and
        /// `reap_lingering` joins it once it exits and exports its residuals.
        /// All shared state is `Arc`-held by the thread (no UAF).
        pub fn stop_and_join(&mut self) -> RuntimeReaperStopOutcome {
            self.stop_signal
                .request_stop(Instant::now() + RUNTIME_REAPER_DRAIN_GRACE);
            let deadline = Instant::now() + RUNTIME_REAPER_JOIN_BUDGET;
            loop {
                let Some(handle) = self.thread.as_ref() else {
                    return RuntimeReaperStopOutcome::Joined;
                };
                if handle.is_finished() {
                    // `is_finished()` guarantees this `join()` does not block;
                    // `take()` guarantees the handle is joined at most once.
                    if let Some(finished) = self.thread.take() {
                        let _ = finished.join();
                    }
                    return RuntimeReaperStopOutcome::Joined;
                }
                if Instant::now() >= deadline {
                    record_residual_nonblocking(
                        &self.residuals,
                        &self.handoff_fallback,
                        std::process::id(),
                        ResidualReason::ReaperHandoffFailed,
                    );
                    return RuntimeReaperStopOutcome::TimedOut;
                }
                std::thread::sleep(RUNTIME_REAPER_JOIN_POLL);
            }
        }
    }

    /// Lock-free handoff handle that transfers `BridgeRuntimeInstance::shutdown`
    /// filesystem cleanup from `Drop` (e.g., `connection.rs`) onto a dedicated
    /// reaper thread via a single bounded `try_send` (B3-1 / B3-2).
    #[derive(Clone)]
    pub struct BridgeRuntimeCleanupHandoff {
        pub(super) reaper_tx: mpsc::SyncSender<SpawnerCommand>,
        residuals: Arc<Mutex<Vec<ResidualProcess>>>,
        handoff_fallback: Arc<LockFreeHandoffResiduals>,
    }

    impl BridgeRuntimeCleanupHandoff {
        pub(super) fn new(
            reaper_tx: mpsc::SyncSender<SpawnerCommand>,
            residuals: Arc<Mutex<Vec<ResidualProcess>>>,
            handoff_fallback: Arc<LockFreeHandoffResiduals>,
        ) -> Self {
            Self {
                reaper_tx,
                residuals,
                handoff_fallback,
            }
        }

        /// Spawns a dedicated `"bridge-runtime-reaper"` thread and returns the
        /// paired `(BridgeRuntimeCleanupHandoff, BridgeRuntimeCleanupWorker)`
        /// for production `BridgeRuntimeCleanupGuard` wiring in `connection.rs`.
        /// Production always uses the zero-escape-hatch `LinuxReaperBackend`.
        pub fn spawn_dedicated() -> Result<(Self, BridgeRuntimeCleanupWorker), BridgeError> {
            Self::spawn_with_backend(LinuxReaperBackend)
        }

        /// Shared constructor: identical thread / channel / residual wiring for
        /// any `ReaperBackend` (production `LinuxReaperBackend`; deterministic
        /// gated fakes in `#[cfg(test)]` regression tests of `stop_and_join`).
        pub(super) fn spawn_with_backend<B: ReaperBackend>(
            backend: B,
        ) -> Result<(Self, BridgeRuntimeCleanupWorker), BridgeError> {
            let (reaper_tx, reaper_rx) = mpsc::sync_channel(REAPER_CHANNEL_CAPACITY);
            let residuals = Arc::new(Mutex::new(Vec::new()));
            let handoff_fallback = Arc::new(LockFreeHandoffResiduals::new());
            let stop_signal = Arc::new(ReaperStopSignal::new());
            let residuals_for_thread = Arc::clone(&residuals);
            let fallback_for_thread = Arc::clone(&handoff_fallback);
            let stop_for_thread = Arc::clone(&stop_signal);

            let thread = std::thread::Builder::new()
                .name("bridge-runtime-reaper".to_owned())
                .spawn(move || {
                    run_reaper_loop(
                        reaper_rx,
                        backend,
                        residuals_for_thread,
                        fallback_for_thread,
                        stop_for_thread,
                    );
                })
                .map_err(|_| BridgeError::SystemCallFailed)?;

            let handoff = Self::new(
                reaper_tx,
                Arc::clone(&residuals),
                Arc::clone(&handoff_fallback),
            );
            let worker = BridgeRuntimeCleanupWorker {
                thread: Some(thread),
                residuals,
                handoff_fallback,
                stop_signal,
            };
            Ok((handoff, worker))
        }

        pub fn residual_snapshot(&self) -> Vec<ResidualProcess> {
            let mut out = self
                .residuals
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            self.handoff_fallback.snapshot_into(&mut out);
            out
        }

        /// Strictly O(1) non-blocking handoff of runtime directory cleanup.
        /// Never locks any `Mutex` or performs unlink/rmdir I/O on the calling
        /// thread. On channel `Full` or `Disconnected`, releases `lock_fd`
        /// lock-free (retaining ledgers on disk for the next startup sweep),
        /// records `ResidualReason::ReaperHandoffFailed` lock-free, and returns
        /// `Err(BridgeError::IoFailed)`.
        pub fn try_handoff_shutdown(
            &self,
            runtime: Arc<BridgeRuntimeInstance>,
            has_residuals: bool,
        ) -> Result<(), BridgeError> {
            let owner_pid = runtime.owner_identity().pid;
            match self.reaper_tx.try_send(SpawnerCommand::ShutdownRuntime {
                runtime,
                has_residuals,
            }) {
                Ok(()) => Ok(()),
                Err(mpsc::TrySendError::Full(cmd) | mpsc::TrySendError::Disconnected(cmd)) => {
                    if let SpawnerCommand::ShutdownRuntime { runtime, .. } = cmd {
                        runtime.release_locks_nonblocking();
                    }
                    record_residual_nonblocking(
                        &self.residuals,
                        &self.handoff_fallback,
                        owner_pid,
                        ResidualReason::ReaperHandoffFailed,
                    );
                    Err(BridgeError::IoFailed)
                }
            }
        }
    }

    // --- Startup Sweep (§3.7, B1, B2, B6 & B9) ---

    /// RAII guard guaranteeing `backend.close_pidfd(fd)` runs on every return,
    /// `continue`, error, or panic path (B2).
    struct PidfdGuard<'a, B: SweepProcessBackend> {
        backend: &'a B,
        fd: i32,
    }

    impl<'a, B: SweepProcessBackend> PidfdGuard<'a, B> {
        fn new(backend: &'a B, fd: i32) -> Self {
            Self { backend, fd }
        }

        fn fd(&self) -> i32 {
            self.fd
        }
    }

    impl<B: SweepProcessBackend> Drop for PidfdGuard<'_, B> {
        fn drop(&mut self) {
            self.backend.close_pidfd(self.fd);
        }
    }

    pub(super) fn sweep_stale_bridge_runtimes_with<B: SweepProcessBackend>(
        backend: &B,
        runtime_root: &PinnedRuntimeDir,
        environment_id: &str,
        locked_exe: (u64, u64),
        current_instance_dir_name: Option<&str>,
    ) -> Result<StaleSweepReport, BridgeError> {
        backend.check_pidfd_supported()?;
        let current_boot_id = backend.current_boot_id()?;
        let euid = backend.current_euid();

        let env_hash = &sha256_hex(environment_id.as_bytes())[..12];
        let env_dir = match runtime_root.open_existing_subdir_verified(env_hash) {
            Ok(dir) => dir,
            Err(_) => return Ok(StaleSweepReport::default()),
        };

        let mut report = StaleSweepReport::default();
        let entries = env_dir.list_entry_names()?;

        for dir_name in entries {
            if !dir_name.starts_with('d') {
                continue;
            }
            if current_instance_dir_name == Some(dir_name.as_str()) {
                continue;
            }
            let Ok(stale_dir) = env_dir.open_existing_subdir_verified(&dir_name) else {
                report.skipped_inconsistent_ledger += 1;
                continue;
            };
            let stale_dir_dev_ino = stale_dir.dev_ino();

            // Step 1: flock on `stale_dirfd`.
            match stale_dir.try_flock_exclusive() {
                Ok(false) => {
                    report.skipped_active_instances += 1;
                    continue;
                }
                Ok(true) => {}
                Err(_) => {
                    report.skipped_inconsistent_ledger += 1;
                    continue;
                }
            }

            // Step 2: verify `instance.lock` (no O_CREAT!) + flock + `owner.json` inode consistency.
            let lock_handle = match stale_dir.open_and_try_lock_existing_file("instance.lock") {
                Ok(Some(handle)) => handle,
                Ok(None) => {
                    report.skipped_active_instances += 1;
                    continue;
                }
                Err(_) => {
                    report.skipped_inconsistent_ledger += 1;
                    continue;
                }
            };
            let lock_dev_ino = lock_handle.dev_ino;

            let (owner_bytes, owner_dev_ino) = match stale_dir
                .read_regular_file_verified("owner.json", LEDGER_JSON_LIMITS.max_bytes)
            {
                Ok(pair) => pair,
                Err(_) => {
                    report.skipped_inconsistent_ledger += 1;
                    continue;
                }
            };
            if validate_json_limits_before_parse(&owner_bytes, &LEDGER_JSON_LIMITS).is_err() {
                report.skipped_inconsistent_ledger += 1;
                continue;
            }
            let Ok(owner_ledger) = serde_json::from_slice::<OwnerLedger>(&owner_bytes) else {
                report.skipped_inconsistent_ledger += 1;
                continue;
            };
            if (owner_ledger.dir_dev, owner_ledger.dir_ino) != stale_dir_dev_ino
                || (owner_ledger.lock_dev, owner_ledger.lock_ino) != lock_dev_ino
            {
                report.skipped_inconsistent_ledger += 1;
                continue;
            }

            // Step 3: verify owner liveness (B1: strictly fail-closed on any `/proc` read error,
            // zombie owner with matching starttime, or missing `/proc/<owner>/exe`).
            if owner_ledger.owner.boot_id == current_boot_id {
                match backend.read_proc_stat(owner_ledger.owner.pid) {
                    Ok(Some(st)) => {
                        if st.starttime_ticks == owner_ledger.owner.starttime_ticks {
                            if st.state == b'Z' {
                                report.skipped_inconsistent_ledger += 1;
                                continue;
                            }
                            match backend.read_proc_exe_dev_ino(owner_ledger.owner.pid) {
                                Ok(Some(exe))
                                    if exe
                                        == (
                                            owner_ledger.owner.exe_dev,
                                            owner_ledger.owner.exe_ino,
                                        ) =>
                                {
                                    report.skipped_active_instances += 1;
                                    continue;
                                }
                                Ok(Some(_)) => {}
                                Ok(None) | Err(_) => {
                                    report.skipped_inconsistent_ledger += 1;
                                    continue;
                                }
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        report.skipped_inconsistent_ledger += 1;
                        continue;
                    }
                }
            }

            // Step 4: iterate `b*.pid.json` records.
            let mut dir_inconsistent = 0usize;
            let mut dir_live_parent = 0usize;
            let mut dir_residual = 0usize;
            let mut dir_pid_reused = 0usize;

            let files = match stale_dir.list_entry_names() {
                Ok(f) => f,
                Err(_) => {
                    report.skipped_inconsistent_ledger += 1;
                    continue;
                }
            };

            for fname in files {
                if !(fname.starts_with('b') && fname.ends_with(".pid.json")) {
                    continue;
                }
                let (rec_bytes, rec_dev_ino) = match stale_dir
                    .read_regular_file_verified(&fname, LEDGER_JSON_LIMITS.max_bytes)
                {
                    Ok(pair) => pair,
                    Err(_) => {
                        dir_inconsistent += 1;
                        continue;
                    }
                };
                if validate_json_limits_before_parse(&rec_bytes, &LEDGER_JSON_LIMITS).is_err() {
                    dir_inconsistent += 1;
                    continue;
                }
                let Ok(rec) = serde_json::from_slice::<BridgeLedger>(&rec_bytes) else {
                    dir_inconsistent += 1;
                    continue;
                };
                if (rec.dir_dev, rec.dir_ino) != stale_dir_dev_ino
                    || rec.owner_pid != owner_ledger.owner.pid
                    || rec.owner_starttime_ticks != owner_ledger.owner.starttime_ticks
                    || rec.owner_boot_id != owner_ledger.owner.boot_id
                {
                    dir_inconsistent += 1;
                    continue;
                }

                if rec.bridge.boot_id != current_boot_id {
                    match stale_dir.safe_unlinkat(&fname, rec_dev_ino) {
                        Ok(SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent) => {}
                        Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                            dir_inconsistent += 1;
                        }
                    }
                    continue;
                }

                let raw_pidfd = match backend.pidfd_open(rec.bridge.pid) {
                    Ok(Some(fd)) => fd,
                    Ok(None) => {
                        match stale_dir.safe_unlinkat(&fname, rec_dev_ino) {
                            Ok(SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent) => {}
                            Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                                dir_inconsistent += 1;
                            }
                        }
                        continue;
                    }
                    Err(BridgeError::UnsupportedPlatform) => {
                        return Err(BridgeError::UnsupportedPlatform);
                    }
                    Err(_) => {
                        dir_inconsistent += 1;
                        continue;
                    }
                };

                // RAII guard guarantees `close_pidfd` runs on EVERY exit path (B2).
                let pidfd = PidfdGuard::new(backend, raw_pidfd);

                // B1: 6-point verification while holding `pidfd`. NEVER flatten `/proc`
                // errors into absence, NEVER signal on uncertain identity, and NEVER
                // unlink a current-kernel process's ledger without `pidfd` exit
                // confirmation (`poll_pidfd_exit == Exited`).
                let live_stat = match backend.read_proc_stat(rec.bridge.pid) {
                    Ok(Some(st)) => st,
                    Ok(None) | Err(_) => {
                        dir_inconsistent += 1;
                        continue;
                    }
                };
                if live_stat.state == b'Z' {
                    dir_inconsistent += 1;
                    continue;
                }

                let live_exe = match backend.read_proc_exe_dev_ino(rec.bridge.pid) {
                    Ok(Some(exe)) => exe,
                    Ok(None) | Err(_) => {
                        dir_inconsistent += 1;
                        continue;
                    }
                };
                let live_uid = match backend.read_proc_uid(rec.bridge.pid) {
                    Ok(Some(uid)) => uid,
                    Ok(None) | Err(_) => {
                        dir_inconsistent += 1;
                        continue;
                    }
                };
                let live_cmdline = match backend.read_proc_cmdline(rec.bridge.pid) {
                    Ok(Some(cmd)) => cmd,
                    Ok(None) | Err(_) => {
                        dir_inconsistent += 1;
                        continue;
                    }
                };

                if (rec.bridge.exe_dev, rec.bridge.exe_ino) != locked_exe {
                    dir_inconsistent += 1;
                    continue;
                }

                let identity_matches = live_stat.starttime_ticks == rec.bridge.starttime_ticks
                    && live_exe == (rec.bridge.exe_dev, rec.bridge.exe_ino)
                    && live_uid == euid;

                if !identity_matches {
                    // PID reuse / identity mismatch: never signal, and retain ledger
                    // fail-closed until `pidfd` is absent (`ESRCH`) on a future sweep.
                    dir_pid_reused += 1;
                    continue;
                }

                // Exact 6-segment cmdline check (blocks forged ledgers targeting `clowder-daemon connect`).
                if !is_exact_bridge_cmdline(&live_cmdline) {
                    dir_live_parent += 1;
                    continue;
                }

                // Live parent daemon check (blocks forged ledgers targeting another live daemon's bridge).
                if live_stat.ppid > 1 {
                    match backend.read_proc_exe_dev_ino(live_stat.ppid) {
                        Ok(Some(parent_exe)) if parent_exe == locked_exe => {
                            dir_live_parent += 1;
                            continue;
                        }
                        Ok(Some(_)) | Ok(None) => {}
                        Err(_) => {
                            dir_inconsistent += 1;
                            continue;
                        }
                    }
                }

                // Signal and verify exit via `poll(pidfd, POLLIN)` BEFORE unlinking ledger!
                // Any `pidfd_send_signal` error drops `PidfdGuard` (closing `pidfd`),
                // retains the ledger, and records a residual (B2).
                let confirmed_exit = match backend.pidfd_send_signal(pidfd.fd(), libc::SIGTERM) {
                    Ok(false) => {
                        backend.poll_pidfd_exit(pidfd.fd(), SWEEP_SIGTERM_TIMEOUT)
                            == PollExitOutcome::Exited
                    }
                    Ok(true) => {
                        if backend.poll_pidfd_exit(pidfd.fd(), SWEEP_SIGTERM_TIMEOUT)
                            == PollExitOutcome::Exited
                        {
                            true
                        } else {
                            match backend.pidfd_send_signal(pidfd.fd(), libc::SIGKILL) {
                                Ok(_) => {
                                    backend
                                        .poll_pidfd_exit(pidfd.fd(), SWEEP_SIGKILL_CONFIRM_TIMEOUT)
                                        == PollExitOutcome::Exited
                                }
                                Err(BridgeError::UnsupportedPlatform) => {
                                    return Err(BridgeError::UnsupportedPlatform);
                                }
                                Err(_) => {
                                    dir_residual += 1;
                                    report.residual_pids.push(ResidualProcess {
                                        pid: rec.bridge.pid,
                                        reason: ResidualReason::SignalFailed,
                                    });
                                    continue;
                                }
                            }
                        }
                    }
                    Err(BridgeError::UnsupportedPlatform) => {
                        return Err(BridgeError::UnsupportedPlatform);
                    }
                    Err(_) => {
                        dir_residual += 1;
                        report.residual_pids.push(ResidualProcess {
                            pid: rec.bridge.pid,
                            reason: ResidualReason::SignalFailed,
                        });
                        continue;
                    }
                };

                drop(pidfd);

                if confirmed_exit {
                    match stale_dir.safe_unlinkat(&fname, rec_dev_ino) {
                        Ok(SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent) => {
                            report.terminated_orphans += 1;
                        }
                        Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                            dir_inconsistent += 1;
                        }
                    }
                } else {
                    // MUST retain `b*.pid.json`, `owner.json`, `instance.lock`, and directory.
                    dir_residual += 1;
                    report.residual_pids.push(ResidualProcess {
                        pid: rec.bridge.pid,
                        reason: ResidualReason::UnreapedAfterSigkill,
                    });
                }
            }

            report.skipped_inconsistent_ledger += dir_inconsistent;
            report.skipped_live_parent_bridge += dir_live_parent;
            report.skipped_residual_orphans += dir_residual;
            report.skipped_pid_reused += dir_pid_reused;

            if dir_inconsistent == 0
                && dir_live_parent == 0
                && dir_residual == 0
                && dir_pid_reused == 0
            {
                let remaining_bridge_ledgers = stale_dir
                    .list_entry_names()
                    .map(|names| {
                        names
                            .iter()
                            .any(|n| n.starts_with('b') && n.ends_with(".pid.json"))
                    })
                    .unwrap_or(true);
                if !remaining_bridge_ledgers {
                    let _ = stale_dir.safe_unlinkat("owner.json", owner_dev_ino);
                    let _ = stale_dir.safe_unlinkat("instance.lock", lock_dev_ino);
                    drop(lock_handle);
                    drop(stale_dir);
                    if matches!(
                        env_dir.safe_rmdir_child(&dir_name, stale_dir_dev_ino),
                        Ok(SafeUnlinkOutcome::Removed)
                    ) {
                        report.removed_stale_dirs += 1;
                    }
                }
            }
        }

        Ok(report)
    }

    pub fn sweep_stale_bridge_runtimes(
        runtime_dir: Option<&Path>,
        state_dir: Option<&Path>,
        environment_id: &str,
        locked_exe: &LockedBinary,
    ) -> Result<StaleSweepReport, BridgeError> {
        let root = resolve_bridge_runtime_root(runtime_dir, state_dir)?;
        sweep_stale_bridge_runtimes_with(
            &LinuxSweepProcessBackend,
            &root,
            environment_id,
            locked_exe.dev_ino(),
            None,
        )
    }

    // --- SOCK_SEQPACKET + SCM_CREDENTIALS async IPC helpers ---

    pub(super) struct SeqpacketSocket {
        fd: AsyncFd<OwnedFd>,
    }

    #[derive(Debug)]
    pub(super) enum RecvOutcome {
        Packet { data: Vec<u8>, cred: libc::ucred },
        Eof,
        Truncated,
        ProtocolError,
    }

    #[repr(C)]
    union CmsgAlignedBuf {
        _align: libc::cmsghdr,
        buf: [u8; 256],
    }

    impl SeqpacketSocket {
        pub(super) fn from_owned_fd(fd: OwnedFd) -> Result<Self, BridgeError> {
            enable_passcred(fd.as_raw_fd())?;
            set_nonblocking(fd.as_raw_fd())?;
            // SAFETY: `fd` is an exclusively owned valid `OwnedFd` whose lifetime
            // is moved into and owned by `AsyncFd`.
            let async_fd = unsafe { AsyncFd::register(fd) }.map_err(|_| BridgeError::IoFailed)?;
            Ok(Self { fd: async_fd })
        }

        pub(super) async fn send_packet(&self, payload: &[u8]) -> Result<(), BridgeError> {
            if payload.len() > MAX_IPC_FRAME_BYTES {
                return Err(BridgeError::ProtocolViolation);
            }
            loop {
                let mut guard = self
                    .fd
                    .writable()
                    .await
                    .map_err(|_| BridgeError::IoFailed)?;
                let res = guard.try_io(|inner| {
                    let rc = unsafe {
                        libc::send(
                            inner.as_raw_fd(),
                            payload.as_ptr().cast(),
                            payload.len(),
                            libc::MSG_NOSIGNAL,
                        )
                    };
                    if rc < 0 {
                        Err(io::Error::last_os_error())
                    } else if rc as usize != payload.len() {
                        Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "partial seqpacket",
                        ))
                    } else {
                        Ok(())
                    }
                });
                match res {
                    Ok(Ok(())) => return Ok(()),
                    Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Ok(Err(_)) => return Err(BridgeError::IoFailed),
                    Err(_would_block) => continue,
                }
            }
        }

        pub(super) async fn recv_packet(&self) -> Result<RecvOutcome, BridgeError> {
            let mut buf = vec![0u8; MAX_IPC_FRAME_BYTES];
            loop {
                let mut guard = self
                    .fd
                    .readable()
                    .await
                    .map_err(|_| BridgeError::IoFailed)?;
                let res =
                    guard.try_io(|inner| recv_seqpacket_nonblocking(inner.as_raw_fd(), &mut buf));
                match res {
                    Ok(Ok(outcome)) => return Ok(outcome),
                    Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Ok(Err(_)) => return Err(BridgeError::IoFailed),
                    Err(_would_block) => continue,
                }
            }
        }
    }

    fn recv_seqpacket_nonblocking(fd: RawFd, buf: &mut [u8]) -> io::Result<RecvOutcome> {
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        let mut cmsg_storage = CmsgAlignedBuf { buf: [0u8; 256] };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = unsafe { cmsg_storage.buf.as_mut_ptr().cast() };
        msg.msg_controllen = std::mem::size_of::<[u8; 256]>();

        // SAFETY: Valid `msghdr` with aligned `cmsg_storage`.
        let rc = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut cred: Option<libc::ucred> = None;
        let mut received_unexpected_fds = false;

        // Walk all ancillary messages: extract SCM_CREDENTIALS and close any unexpected SCM_RIGHTS FDs.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET
                    && (*cmsg).cmsg_type == libc::SCM_CREDENTIALS
                    && (*cmsg).cmsg_len as usize
                        >= libc::CMSG_LEN(std::mem::size_of::<libc::ucred>() as u32) as usize
                {
                    let data_ptr = libc::CMSG_DATA(cmsg) as *const libc::ucred;
                    cred = Some(std::ptr::read_unaligned(data_ptr));
                } else if (*cmsg).cmsg_level == libc::SOL_SOCKET
                    && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                {
                    received_unexpected_fds = true;
                    let hdr_len = libc::CMSG_LEN(0) as usize;
                    if ((*cmsg).cmsg_len as usize) > hdr_len {
                        let data_len = (*cmsg).cmsg_len as usize - hdr_len;
                        let fd_count = data_len / std::mem::size_of::<RawFd>();
                        let ptr = libc::CMSG_DATA(cmsg) as *const RawFd;
                        for idx in 0..fd_count {
                            let leaked_fd = std::ptr::read_unaligned(ptr.add(idx));
                            let _ = libc::close(leaked_fd);
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }

        if received_unexpected_fds || (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
            return Ok(RecvOutcome::ProtocolError);
        }
        if (msg.msg_flags & libc::MSG_TRUNC) != 0 || (rc as usize) > MAX_IPC_FRAME_BYTES {
            return Ok(RecvOutcome::Truncated);
        }
        if rc == 0 {
            return Ok(RecvOutcome::Eof);
        }
        let Some(cred) = cred else {
            return Ok(RecvOutcome::ProtocolError);
        };
        Ok(RecvOutcome::Packet {
            data: buf[..rc as usize].to_vec(),
            cred,
        })
    }

    pub(super) fn create_seqpacket_pair() -> Result<(OwnedFd, OwnedFd), BridgeError> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: Valid 2-element array for `socketpair`.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return Err(BridgeError::SystemCallFailed);
        }
        // SAFETY: Both FDs are newly created and uniquely owned.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    pub(super) fn create_pipe_cloexec() -> Result<(OwnedFd, OwnedFd), BridgeError> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: Valid 2-element array for `pipe2`.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(BridgeError::SystemCallFailed);
        }
        // SAFETY: Both FDs are newly created and uniquely owned.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    pub(super) fn enable_passcred(fd: RawFd) -> Result<(), BridgeError> {
        let enable: libc::c_int = 1;
        // SAFETY: Setting `SO_PASSCRED` on a Unix domain socket FD.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PASSCRED,
                (&enable as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(BridgeError::SystemCallFailed)
        }
    }

    pub(super) fn set_nonblocking(fd: RawFd) -> Result<(), BridgeError> {
        // SAFETY: Standard `fcntl(F_GETFL/F_SETFL)` to enable `O_NONBLOCK`.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(BridgeError::SystemCallFailed);
        }
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(BridgeError::SystemCallFailed);
        }
        Ok(())
    }

    fn write_all_fd(fd: RawFd, data: &[u8]) -> Result<(), BridgeError> {
        let mut off = 0usize;
        while off < data.len() {
            // SAFETY: Valid slice passed to `write`.
            let rc = unsafe { libc::write(fd, data[off..].as_ptr().cast(), data.len() - off) };
            if rc < 0 {
                let err = last_errno();
                if err == libc::EINTR {
                    continue;
                }
                return Err(BridgeError::IoFailed);
            }
            if rc == 0 {
                return Err(BridgeError::IoFailed);
            }
            off += rc as usize;
        }
        Ok(())
    }

    pub(super) fn read_all_bounded_fd(fd: RawFd, max_bytes: usize) -> Result<Vec<u8>, BridgeError> {
        let mut out = Vec::with_capacity(256);
        let mut chunk = [0u8; 256];
        loop {
            // SAFETY: Valid stack buffer passed to `read`.
            let rc = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if rc < 0 {
                let err = last_errno();
                if err == libc::EINTR {
                    continue;
                }
                wipe_bytes(&mut out);
                wipe_bytes(&mut chunk);
                return Err(BridgeError::HandshakeFailed);
            }
            if rc == 0 {
                wipe_bytes(&mut chunk);
                return Ok(out);
            }
            let n = rc as usize;
            if out.len() + n > max_bytes {
                wipe_bytes(&mut out);
                wipe_bytes(&mut chunk);
                return Err(BridgeError::HandshakeFailed);
            }
            out.extend_from_slice(&chunk[..n]);
        }
    }

    // --- Mode A Spawner-Reaper OS Thread & OwnedBridgeProcess (§3.6, B9) ---

    pub(super) struct ReapTicket {
        pub(super) pid: u32,
        pub(super) expected_starttime_ticks: u64,
        pub(super) inst_dir: Arc<PinnedRuntimeDir>,
        pub(super) ledger_name: String,
        pub(super) ledger_dev_ino: (u64, u64),
        pub(super) reaped_by_host: Arc<AtomicBool>,
        pub(super) ledger_claimed: Arc<AtomicBool>,
        pub(super) retain_ledger: Arc<AtomicBool>,
        pub(super) enqueued_at: Instant,
        pub(super) consecutive_wait_errors: u8,
        pub(super) slow_notified: bool,
    }

    pub(super) enum SpawnerCommand {
        Spawn {
            binary_path: PathBuf,
            child_ipc_fd: RawFd,
            boot_read_fd: RawFd,
            reply_tx: mpsc::SyncSender<Result<Child, io::Error>>,
        },
        Reap(ReapTicket),
        UnlinkLedger {
            pid: u32,
            inst_dir: Arc<PinnedRuntimeDir>,
            ledger_name: String,
            ledger_dev_ino: (u64, u64),
            ledger_claimed: Arc<AtomicBool>,
            retain_ledger: Arc<AtomicBool>,
        },
        CleanupGrant {
            grant: Arc<BridgeGrantState>,
            grants_map: Arc<Mutex<HashMap<String, Arc<BridgeGrantState>>>>,
            quotas: Arc<Mutex<HostQuotaState>>,
        },
        CleanupHost {
            grants_map: Arc<Mutex<HashMap<String, Arc<BridgeGrantState>>>>,
            quotas: Arc<Mutex<HostQuotaState>>,
            deadline: Instant,
            owned_runtime: Option<Arc<BridgeRuntimeInstance>>,
        },
        ShutdownRuntime {
            runtime: Arc<BridgeRuntimeInstance>,
            has_residuals: bool,
        },
        RollbackAcquire {
            env_dir: Option<PinnedRuntimeDir>,
            inst_dir_name: String,
            inst_dir: Option<Arc<PinnedRuntimeDir>>,
            lock_fd: Option<OwnedFd>,
            lock_dev_ino: Option<(u64, u64)>,
            owner_ledger_dev_ino: Option<(u64, u64)>,
            host_pid: u32,
            rollback_residuals: Option<Arc<Mutex<Vec<ResidualProcess>>>>,
        },
        DrainAndStop {
            deadline: Instant,
            reply_tx: oneshot::Sender<BridgeShutdownReport>,
        },
        StopNonBlocking {
            deadline: Instant,
            owned_runtime: Option<Arc<BridgeRuntimeInstance>>,
        },
    }

    fn spawn_bridge_child_on_spawner_thread(
        binary_path: &Path,
        child_ipc_fd: RawFd,
        boot_read_fd: RawFd,
    ) -> Result<Child, io::Error> {
        // SAFETY: `getpid` is always safe.
        let expected_parent_pid = unsafe { libc::getpid() };

        let mut cmd = Command::new(binary_path);
        cmd.env_clear()
            .args(["mcp-bridge", "--ipc-fd", "3", "--bootstrap-fd", "4"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // SAFETY: Every operation inside `pre_exec` is strictly async-signal-safe
        // with zero heap allocation.
        unsafe {
            cmd.pre_exec(move || {
                // 1. Bind parent-death signal to this long-lived spawner thread.
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // 2. Close fork-to-prctl parent-death race window.
                if libc::getppid() != expected_parent_pid {
                    libc::_exit(1);
                }
                // 3. Isolate child process group.
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // 4. Safely remap child_ipc_fd -> 3 and boot_read_fd -> 4 without overlap clobber.
                let mut ipc_src = child_ipc_fd;
                let mut boot_src = boot_read_fd;
                if ipc_src == 4 {
                    let tmp = libc::fcntl(ipc_src, libc::F_DUPFD_CLOEXEC, 5);
                    if tmp < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    ipc_src = tmp;
                }
                if boot_src == 3 {
                    let tmp = libc::fcntl(boot_src, libc::F_DUPFD_CLOEXEC, 5);
                    if tmp < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    boot_src = tmp;
                }
                if ipc_src == 3 {
                    if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(ipc_src, 3) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if boot_src == 4 {
                    if libc::fcntl(4, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(boot_src, 4) < 0 {
                    return Err(io::Error::last_os_error());
                }
                // 5. Provably close all FDs >= 5 (fail-closed on any non-ENOSYS or fallback error).
                if let Err(errno) = close_fds_ge_5_with(&LinuxFdCloseSyscalls) {
                    return Err(io::Error::from_raw_os_error(errno));
                }
                Ok(())
            });
        }

        cmd.spawn()
    }

    pub(super) fn run_reaper_loop<B: ReaperBackend>(
        rx: mpsc::Receiver<SpawnerCommand>,
        backend: B,
        residuals: Arc<Mutex<Vec<ResidualProcess>>>,
        handoff_fallback: Arc<LockFreeHandoffResiduals>,
        stop_signal: Arc<ReaperStopSignal>,
    ) {
        let mut pending: Vec<ReapTicket> = Vec::new();
        let mut drain_deadline: Option<Instant> = None;
        let mut drain_reply: Option<oneshot::Sender<BridgeShutdownReport>> = None;
        let mut deferred_runtime_shutdown: Option<Arc<BridgeRuntimeInstance>> = None;

        let record_residual = |pid: u32, reason: ResidualReason| {
            let mut guard = residuals
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !guard.iter().any(|r| r.pid == pid && r.reason == reason) {
                guard.push(ResidualProcess { pid, reason });
            }
        };
        let remove_residual = |pid: u32| {
            let mut guard = residuals
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            guard.retain(|r| r.pid != pid);
        };
        let handle_cmd =
            |cmd: SpawnerCommand,
             pending: &mut Vec<ReapTicket>,
             drain_deadline: &mut Option<Instant>,
             drain_reply: &mut Option<oneshot::Sender<BridgeShutdownReport>>,
             deferred_runtime_shutdown: &mut Option<Arc<BridgeRuntimeInstance>>| {
                match cmd {
                    SpawnerCommand::Spawn {
                        binary_path,
                        child_ipc_fd,
                        boot_read_fd,
                        reply_tx,
                    } => {
                        let res = spawn_bridge_child_on_spawner_thread(
                            &binary_path,
                            child_ipc_fd,
                            boot_read_fd,
                        );
                        let _ = reply_tx.send(res);
                    }
                    SpawnerCommand::Reap(ticket) => {
                        pending.push(ticket);
                    }
                    SpawnerCommand::UnlinkLedger {
                        pid,
                        inst_dir,
                        ledger_name,
                        ledger_dev_ino,
                        ledger_claimed,
                        retain_ledger,
                    } => {
                        if !retain_ledger.load(Ordering::Acquire)
                            && !ledger_claimed.swap(true, Ordering::AcqRel)
                        {
                            match inst_dir.safe_unlinkat(&ledger_name, ledger_dev_ino) {
                                Ok(
                                    SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent,
                                ) => {
                                    remove_residual(pid);
                                }
                                Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                                    record_residual(pid, ResidualReason::RuntimeCleanupFailed);
                                }
                            }
                        }
                    }
                    SpawnerCommand::CleanupGrant {
                        grant,
                        grants_map,
                        quotas,
                    } => {
                        if let Some(task) = grant
                            .session_task
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take()
                        {
                            task.abort();
                        }
                        grant.release_active_quota(&quotas);
                        let mut map = grants_map.lock().unwrap_or_else(|p| p.into_inner());
                        map.remove(&grant.context.bridge_id);
                    }
                    SpawnerCommand::CleanupHost {
                        grants_map,
                        quotas,
                        deadline,
                        owned_runtime,
                    } => {
                        let remaining: Vec<Arc<BridgeGrantState>> = {
                            let mut map = grants_map.lock().unwrap_or_else(|p| p.into_inner());
                            map.drain().map(|(_, v)| v).collect()
                        };
                        for grant in remaining {
                            grant.phase.store(PHASE_CLOSED, Ordering::Release);
                            if let Some(ah) = grant.session_abort.get() {
                                ah.abort();
                            }
                            if let Some(task) = grant
                                .session_task
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .take()
                            {
                                task.abort();
                            }
                            grant.process.close_stdio();
                            let _ = backend.kill_process_group(grant.process.pgid, libc::SIGKILL);
                            let _ = backend.kill_pid(grant.process.pid, libc::SIGKILL);
                            if !grant.process.reaped_by_host.load(Ordering::Acquire) {
                                pending.push(grant.process.make_reap_ticket());
                            } else if !grant.process.retain_ledger.load(Ordering::Acquire)
                                && !grant.process.ledger_name.is_empty()
                                && !grant.process.ledger_claimed.swap(true, Ordering::AcqRel)
                            {
                                match grant.process.inst_dir.safe_unlinkat(
                                    &grant.process.ledger_name,
                                    grant.process.ledger_dev_ino,
                                ) {
                                    Ok(
                                        SafeUnlinkOutcome::Removed
                                        | SafeUnlinkOutcome::AlreadyAbsent,
                                    ) => {}
                                    Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                                        record_residual(
                                            grant.process.pid,
                                            ResidualReason::RuntimeCleanupFailed,
                                        );
                                    }
                                }
                            }
                            grant.release_active_quota(&quotas);
                        }
                        if owned_runtime.is_some() {
                            *deferred_runtime_shutdown = owned_runtime;
                        }
                        if drain_deadline.is_none() {
                            *drain_deadline = Some(deadline);
                        }
                    }
                    SpawnerCommand::ShutdownRuntime {
                        runtime,
                        has_residuals,
                    } => {
                        let effective_has_residuals = {
                            let mut guard = residuals
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner());
                            handoff_fallback.drain_into(&mut guard);
                            has_residuals || !guard.is_empty()
                        };
                        if runtime.shutdown(effective_has_residuals).is_err() {
                            record_residual(
                                runtime.owner_identity().pid,
                                ResidualReason::RuntimeCleanupFailed,
                            );
                        }
                    }
                    SpawnerCommand::RollbackAcquire {
                        env_dir,
                        inst_dir_name,
                        inst_dir,
                        lock_fd,
                        lock_dev_ino,
                        owner_ledger_dev_ino,
                        host_pid,
                        rollback_residuals,
                    } => {
                        let inconsistent = execute_acquire_rollback(
                            env_dir,
                            &inst_dir_name,
                            inst_dir,
                            lock_fd,
                            lock_dev_ino,
                            owner_ledger_dev_ino,
                        );
                        if inconsistent {
                            record_residual(host_pid, ResidualReason::AcquireRollbackFailed);
                            if let Some(extra) = rollback_residuals {
                                let mut guard = extra.lock().unwrap_or_else(|p| p.into_inner());
                                if !guard.iter().any(|r| {
                                    r.pid == host_pid
                                        && r.reason == ResidualReason::AcquireRollbackFailed
                                }) {
                                    guard.push(ResidualProcess {
                                        pid: host_pid,
                                        reason: ResidualReason::AcquireRollbackFailed,
                                    });
                                }
                            }
                        }
                    }
                    SpawnerCommand::DrainAndStop { deadline, reply_tx } => {
                        *drain_deadline = Some(deadline);
                        *drain_reply = Some(reply_tx);
                    }
                    SpawnerCommand::StopNonBlocking {
                        deadline,
                        owned_runtime,
                    } => {
                        if owned_runtime.is_some() {
                            *deferred_runtime_shutdown = owned_runtime;
                        }
                        if drain_deadline.is_none() {
                            *drain_deadline = Some(deadline);
                        }
                    }
                }
            };

        let mut last_poll = Instant::now();

        loop {
            // Taking the mutex for an idle poll makes cancellation conservatively
            // retain an empty runtime. Shutdown and final drains stay unconditional.
            if handoff_fallback.needs_periodic_drain() {
                let mut guard = residuals
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                handoff_fallback.drain_into(&mut guard);
            }

            if let Some(sig_deadline) = stop_signal.deadline() {
                drain_deadline = Some(match drain_deadline {
                    Some(existing) => existing.min(sig_deadline),
                    None => sig_deadline,
                });
            }

            // When draining with an empty pending list before deadline, first
            // process up to one channel-capacity batch of already-queued
            // commands so queued `CleanupGrant`/`ShutdownRuntime`/`Reap`/
            // `DrainAndStop` items are not abandoned before exit.
            if let Some(deadline) = drain_deadline
                && pending.is_empty()
                && Instant::now() < deadline
            {
                for _ in 0..REAPER_CHANNEL_CAPACITY {
                    match rx.try_recv() {
                        Ok(more) => {
                            handle_cmd(
                                more,
                                &mut pending,
                                &mut drain_deadline,
                                &mut drain_reply,
                                &mut deferred_runtime_shutdown,
                            );
                        }
                        Err(_) => break,
                    }
                }
                if let Some(sig_deadline) = stop_signal.deadline() {
                    drain_deadline = Some(match drain_deadline {
                        Some(existing) => existing.min(sig_deadline),
                        None => sig_deadline,
                    });
                }
            }

            // If draining and either empty or deadline reached, finish!
            if let Some(deadline) = drain_deadline
                && (pending.is_empty() || Instant::now() >= deadline)
            {
                for ticket in &pending {
                    record_residual(ticket.pid, ResidualReason::UnreapedAfterSigkill);
                }
                {
                    let mut guard = residuals
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    handoff_fallback.drain_into(&mut guard);
                }
                if let Some(rt) = deferred_runtime_shutdown.take() {
                    let has_res = !residuals
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .is_empty();
                    if rt.shutdown(has_res).is_err() {
                        record_residual(
                            rt.owner_identity().pid,
                            ResidualReason::RuntimeCleanupFailed,
                        );
                    }
                }
                let report = BridgeShutdownReport {
                    residual_pids: residuals
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .clone(),
                    runtime_cleanup_inconsistent: false,
                    handoff_metrics: handoff_fallback.metrics(),
                };
                if let Some(tx) = drain_reply.take() {
                    let _ = tx.send(report);
                }
                return;
            }

            let wait_timeout = if pending.is_empty() && drain_deadline.is_none() {
                REAPER_IDLE_STOP_POLL
            } else {
                let all_slow = !pending.is_empty()
                    && pending
                        .iter()
                        .all(|t| t.enqueued_at.elapsed() >= REAPER_FAST_WINDOW);
                let interval = if drain_deadline.is_some() || !all_slow {
                    REAPER_FAST_POLL
                } else {
                    REAPER_SLOW_POLL
                };
                let mut wait = interval.saturating_sub(last_poll.elapsed());
                if let Some(deadline) = drain_deadline {
                    wait = wait.min(deadline.saturating_duration_since(Instant::now()));
                }
                wait
            };

            #[cfg(test)]
            handoff_fallback
                .pause_controller
                .trigger(HANDOFF_STAGE_REAPER_POLL, 0, 0);
            let cmd_opt = match rx.recv_timeout(wait_timeout) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if pending.is_empty() && deferred_runtime_shutdown.is_none() {
                        let mut guard = residuals
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner());
                        handoff_fallback.drain_into(&mut guard);
                        return;
                    }
                    if drain_deadline.is_none() {
                        drain_deadline = Some(Instant::now() + Duration::from_millis(500));
                    }
                    None
                }
            };

            if let Some(cmd) = cmd_opt {
                handle_cmd(
                    cmd,
                    &mut pending,
                    &mut drain_deadline,
                    &mut drain_reply,
                    &mut deferred_runtime_shutdown,
                );
                // Drain up to one channel-capacity batch of immediately queued
                // commands before polling so continuous floods cannot starve
                // deadline or reaping checks.
                for _ in 0..REAPER_CHANNEL_CAPACITY {
                    match rx.try_recv() {
                        Ok(more) => {
                            handle_cmd(
                                more,
                                &mut pending,
                                &mut drain_deadline,
                                &mut drain_reply,
                                &mut deferred_runtime_shutdown,
                            );
                        }
                        Err(_) => break,
                    }
                }
            }

            // Poll every pending reap ticket once.
            // EINTR retry semantics (reaper thread only; Drop NEVER retries EINTR):
            // - On `Err(EINTR)`, perform at most ONE immediate retry in the current
            //   poll cycle so transient signal interruption does not delay reaping.
            // - If the second call also returns `Err(EINTR)`, do NOT hot-loop and do
            //   NOT increment `consecutive_wait_errors`; defer to the next 20ms cycle.
            last_poll = Instant::now();
            let mut idx = 0usize;
            while idx < pending.len() {
                let ticket = &mut pending[idx];
                let mut wait_res = backend.waitpid_nohang(ticket.pid);
                if wait_res == Err(libc::EINTR) {
                    wait_res = backend.waitpid_nohang(ticket.pid);
                }

                match wait_res {
                    Ok(WaitOutcome::Exited(_)) => {
                        ticket.reaped_by_host.store(true, Ordering::Release);
                        let retain = ticket.retain_ledger.load(Ordering::Acquire);
                        if !retain && !ticket.ledger_claimed.swap(true, Ordering::AcqRel) {
                            match ticket
                                .inst_dir
                                .safe_unlinkat(&ticket.ledger_name, ticket.ledger_dev_ino)
                            {
                                Ok(
                                    SafeUnlinkOutcome::Removed | SafeUnlinkOutcome::AlreadyAbsent,
                                ) => {}
                                Ok(SafeUnlinkOutcome::InodeMismatch) | Err(_) => {
                                    record_residual(
                                        ticket.pid,
                                        ResidualReason::RuntimeCleanupFailed,
                                    );
                                }
                            }
                        }
                        if !retain {
                            remove_residual(ticket.pid);
                        }
                        pending.swap_remove(idx);
                    }
                    Ok(WaitOutcome::StillRunning) => {
                        if !ticket.slow_notified
                            && ticket.enqueued_at.elapsed() >= REAPER_FAST_WINDOW
                        {
                            ticket.slow_notified = true;
                            record_residual(ticket.pid, ResidualReason::UnreapedAfterSigkill);
                        }
                        idx += 1;
                    }
                    Err(libc::EINTR) => {
                        // Leave for next 20ms cycle.
                        idx += 1;
                    }
                    Err(libc::ECHILD) => {
                        if ticket.reaped_by_host.load(Ordering::Acquire) {
                            let retain = ticket.retain_ledger.load(Ordering::Acquire);
                            if !retain && !ticket.ledger_claimed.swap(true, Ordering::AcqRel) {
                                let _ = ticket
                                    .inst_dir
                                    .safe_unlinkat(&ticket.ledger_name, ticket.ledger_dev_ino);
                            }
                            if !retain {
                                remove_residual(ticket.pid);
                            }
                            pending.swap_remove(idx);
                        } else {
                            match backend.probe_alive(ticket.pid, ticket.expected_starttime_ticks) {
                                ProbeOutcome::Absent => {
                                    ticket.reaped_by_host.store(true, Ordering::Release);
                                    let retain = ticket.retain_ledger.load(Ordering::Acquire);
                                    if !retain
                                        && !ticket.ledger_claimed.swap(true, Ordering::AcqRel)
                                    {
                                        let _ = ticket.inst_dir.safe_unlinkat(
                                            &ticket.ledger_name,
                                            ticket.ledger_dev_ino,
                                        );
                                    }
                                    if !retain {
                                        remove_residual(ticket.pid);
                                    }
                                    pending.swap_remove(idx);
                                }
                                ProbeOutcome::Alive => {
                                    // MUST retain ledger and record residual.
                                    record_residual(ticket.pid, ResidualReason::EchildStillAlive);
                                    pending.swap_remove(idx);
                                }
                            }
                        }
                    }
                    Err(_) => {
                        ticket.consecutive_wait_errors =
                            ticket.consecutive_wait_errors.saturating_add(1);
                        if ticket.consecutive_wait_errors >= 3 {
                            // Retain ledger, archive residual, never block other tickets.
                            record_residual(ticket.pid, ResidualReason::WaitpidError);
                            pending.swap_remove(idx);
                        } else {
                            idx += 1;
                        }
                    }
                }
            }
        }
    }

    pub struct OwnedBridgeProcess {
        pid: u32,
        pgid: u32,
        expected_starttime_ticks: u64,
        inst_dir: Arc<PinnedRuntimeDir>,
        ledger_name: String,
        ledger_dev_ino: (u64, u64),
        reaped_by_host: Arc<AtomicBool>,
        ledger_claimed: Arc<AtomicBool>,
        retain_ledger: Arc<AtomicBool>,
        unlink_handoff_sent: AtomicBool,
        reap_handoff_sent: AtomicBool,
        pub(super) reaper_tx: mpsc::SyncSender<SpawnerCommand>,
        residuals: Arc<Mutex<Vec<ResidualProcess>>>,
        handoff_fallback: Arc<LockFreeHandoffResiduals>,
        // Raw FDs stored atomically (`-1` = absent/taken/closed) so Drop and
        // `close_stdio` are strictly lock-free O(1) with ZERO Mutex locks (B3).
        stdin_fd: AtomicI32,
        stdout_fd: AtomicI32,
        // Keep `Child` handle dropped only after reaping (or we reap via raw pid
        // using `waitpid`, so we avoid `std::process::Child` double-wait issues
        // by never calling `Child::wait` once raw pid is managed!).
        _child_reaped_manually: (),
    }

    impl OwnedBridgeProcess {
        #[allow(clippy::too_many_arguments)]
        pub(super) fn new(
            pid: u32,
            expected_starttime_ticks: u64,
            inst_dir: Arc<PinnedRuntimeDir>,
            ledger_name: String,
            ledger_dev_ino: (u64, u64),
            reaper_tx: mpsc::SyncSender<SpawnerCommand>,
            residuals: Arc<Mutex<Vec<ResidualProcess>>>,
            handoff_fallback: Arc<LockFreeHandoffResiduals>,
            stdin: Option<ChildStdin>,
            stdout: Option<ChildStdout>,
        ) -> Self {
            let stdin_raw = stdin.map(|s| OwnedFd::from(s).into_raw_fd()).unwrap_or(-1);
            let stdout_raw = stdout.map(|s| OwnedFd::from(s).into_raw_fd()).unwrap_or(-1);
            Self {
                pid,
                pgid: pid,
                expected_starttime_ticks,
                inst_dir,
                ledger_name,
                ledger_dev_ino,
                reaped_by_host: Arc::new(AtomicBool::new(false)),
                ledger_claimed: Arc::new(AtomicBool::new(false)),
                retain_ledger: Arc::new(AtomicBool::new(false)),
                unlink_handoff_sent: AtomicBool::new(false),
                reap_handoff_sent: AtomicBool::new(false),
                reaper_tx,
                residuals,
                handoff_fallback,
                stdin_fd: AtomicI32::new(stdin_raw),
                stdout_fd: AtomicI32::new(stdout_raw),
                _child_reaped_manually: (),
            }
        }

        pub fn pid(&self) -> u32 {
            self.pid
        }

        pub fn ledger_name(&self) -> &str {
            &self.ledger_name
        }

        pub fn take_stdio(&self) -> Option<(ChildStdin, ChildStdout)> {
            let stdin_raw = self.stdin_fd.swap(-1, Ordering::AcqRel);
            let stdout_raw = self.stdout_fd.swap(-1, Ordering::AcqRel);
            match (stdin_raw >= 0, stdout_raw >= 0) {
                (true, true) => {
                    // SAFETY: Both FDs were exclusively owned by `stdin_fd`/`stdout_fd`
                    // and atomically swapped to `-1`.
                    let stdin = ChildStdin::from(unsafe { OwnedFd::from_raw_fd(stdin_raw) });
                    let stdout = ChildStdout::from(unsafe { OwnedFd::from_raw_fd(stdout_raw) });
                    Some((stdin, stdout))
                }
                (true, false) => {
                    unsafe {
                        let _ = libc::close(stdin_raw);
                    }
                    None
                }
                (false, true) => {
                    unsafe {
                        let _ = libc::close(stdout_raw);
                    }
                    None
                }
                (false, false) => None,
            }
        }

        pub fn close_stdin(&self) {
            let raw = self.stdin_fd.swap(-1, Ordering::AcqRel);
            if raw >= 0 {
                // SAFETY: `raw` was exclusively owned by `self.stdin_fd` and swapped to `-1`.
                unsafe {
                    let _ = libc::close(raw);
                }
            }
        }

        pub fn close_stdio(&self) {
            self.close_stdin();
            let raw = self.stdout_fd.swap(-1, Ordering::AcqRel);
            if raw >= 0 {
                // SAFETY: `raw` was exclusively owned by `self.stdout_fd` and swapped to `-1`.
                unsafe {
                    let _ = libc::close(raw);
                }
            }
        }

        fn make_reap_ticket(&self) -> ReapTicket {
            ReapTicket {
                pid: self.pid,
                expected_starttime_ticks: self.expected_starttime_ticks,
                inst_dir: Arc::clone(&self.inst_dir),
                ledger_name: self.ledger_name.clone(),
                ledger_dev_ino: self.ledger_dev_ino,
                reaped_by_host: Arc::clone(&self.reaped_by_host),
                ledger_claimed: Arc::clone(&self.ledger_claimed),
                retain_ledger: Arc::clone(&self.retain_ledger),
                enqueued_at: Instant::now(),
                consecutive_wait_errors: 0,
                slow_notified: false,
            }
        }

        pub(super) fn mark_retain_ledger(&self) {
            self.retain_ledger.store(true, Ordering::Release);
        }

        /// Strictly non-blocking O(1) residual recording (B3-1 / B3-2):
        /// NEVER calls `Mutex::lock()`. Uses `try_lock()`, recovers poisoned
        /// locks without blocking or panicking, and falls back to the wait-free
        /// `LockFreeHandoffResiduals` ring on `WouldBlock`.
        pub(super) fn record_handoff_failed(&self) {
            record_residual_nonblocking(
                &self.residuals,
                &self.handoff_fallback,
                self.pid,
                ResidualReason::ReaperHandoffFailed,
            );
        }

        /// Hands off ledger `safe_unlinkat` to `bridge-spawner-reaper` via a
        /// single non-blocking `try_send` so `Drop` / `emergency_teardown_with`
        /// NEVER performs synchronous filesystem unlink I/O (B3-1 / B3-2).
        fn try_handoff_unlink_ledger(&self) {
            if self.retain_ledger.load(Ordering::Acquire)
                || self.ledger_claimed.load(Ordering::Acquire)
                || self.ledger_name.is_empty()
            {
                return;
            }
            if self.unlink_handoff_sent.swap(true, Ordering::AcqRel) {
                return;
            }
            if self
                .reaper_tx
                .try_send(SpawnerCommand::UnlinkLedger {
                    pid: self.pid,
                    inst_dir: Arc::clone(&self.inst_dir),
                    ledger_name: self.ledger_name.clone(),
                    ledger_dev_ino: self.ledger_dev_ino,
                    ledger_claimed: Arc::clone(&self.ledger_claimed),
                    retain_ledger: Arc::clone(&self.retain_ledger),
                })
                .is_err()
            {
                self.unlink_handoff_sent.store(false, Ordering::Release);
                self.mark_retain_ledger();
                self.record_handoff_failed();
            }
        }

        /// Path A / Path B bounded asynchronous shutdown (§3.6(3)).
        pub async fn shutdown_async(&self, policy: BridgeShutdownPolicy) {
            if self.reaped_by_host.load(Ordering::Acquire) {
                return;
            }
            // Step 1: Close stdin (EOF) and wait up to `eof_grace` (300ms).
            self.close_stdin();
            if self
                .wait_async_until(&LinuxReaperBackend, policy.eof_grace)
                .await
            {
                return;
            }

            // Step 2: Send SIGTERM to `-pgid` and wait up to `term_grace` (500ms).
            let _ = LinuxReaperBackend.kill_process_group(self.pgid, libc::SIGTERM);
            if self
                .wait_async_until(&LinuxReaperBackend, policy.term_grace)
                .await
            {
                return;
            }

            // Step 3: Escalate to SIGKILL on `-pgid` and `pid`, hand off to reaper if needed.
            self.close_stdio();
            self.emergency_teardown_with(&LinuxReaperBackend);
            // Give reaper a brief non-blocking window to collect fast SIGKILL exits
            // and finish off-thread ledger unlinking.
            let deadline = Instant::now() + policy.reap_drain;
            while (!self.reaped_by_host.load(Ordering::Acquire)
                || (!self.ledger_claimed.load(Ordering::Acquire)
                    && !self.retain_ledger.load(Ordering::Acquire)
                    && !self.ledger_name.is_empty()))
                && Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        async fn wait_async_until<B: ReaperBackend>(&self, backend: &B, grace: Duration) -> bool {
            let deadline = Instant::now() + grace;
            loop {
                if self.reaped_by_host.load(Ordering::Acquire) {
                    return true;
                }
                match backend.waitpid_nohang(self.pid) {
                    Ok(WaitOutcome::Exited(_)) => {
                        self.reaped_by_host.store(true, Ordering::Release);
                        if !self.retain_ledger.load(Ordering::Acquire)
                            && !self.ledger_claimed.swap(true, Ordering::AcqRel)
                        {
                            let _ = self
                                .inst_dir
                                .safe_unlinkat(&self.ledger_name, self.ledger_dev_ino);
                        }
                        return true;
                    }
                    Err(libc::ECHILD) if self.reaped_by_host.load(Ordering::Acquire) => {
                        if !self.retain_ledger.load(Ordering::Acquire)
                            && !self.ledger_claimed.swap(true, Ordering::AcqRel)
                        {
                            let _ = self
                                .inst_dir
                                .safe_unlinkat(&self.ledger_name, self.ledger_dev_ino);
                        }
                        return true;
                    }
                    _ => {}
                }
                if Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        /// Path C strict O(1) non-blocking teardown (§3.6(2), B3-1, B9):
        /// closes stdio, sends SIGKILL(-pgid/pid), runs AT MOST ONE
        /// `waitpid(WNOHANG)` (NEVER retries EINTR synchronously and NEVER
        /// performs synchronous `safe_unlinkat` I/O in Drop!), and hands off
        /// ledger unlink (`UnlinkLedger`) or process reaping (`Reap`) to
        /// `bridge-spawner-reaper` via `try_send`. Any handoff failure records
        /// `ResidualReason::ReaperHandoffFailed` lock-free and retains ledger.
        pub(super) fn emergency_teardown_with<B: ReaperBackend>(&self, backend: &B) {
            if self.reaped_by_host.load(Ordering::Acquire) {
                return;
            }
            self.close_stdio();

            let _ = backend.kill_process_group(self.pgid, libc::SIGKILL);
            let _ = backend.kill_pid(self.pid, libc::SIGKILL);

            match backend.waitpid_nohang(self.pid) {
                Ok(WaitOutcome::Exited(_)) => {
                    self.reaped_by_host.store(true, Ordering::Release);
                    self.try_handoff_unlink_ledger();
                }
                Err(libc::ECHILD) if self.reaped_by_host.load(Ordering::Acquire) => {
                    self.try_handoff_unlink_ledger();
                }
                // StillRunning, EINTR (do NOT retry in Drop!), unknown ECHILD, or other errno:
                // NEVER unlink ledger; hand off to permanent reaper.
                Ok(WaitOutcome::StillRunning) | Err(_) => {
                    if !self.reap_handoff_sent.swap(true, Ordering::AcqRel) {
                        let ticket = self.make_reap_ticket();
                        if self
                            .reaper_tx
                            .try_send(SpawnerCommand::Reap(ticket))
                            .is_err()
                        {
                            self.reap_handoff_sent.store(false, Ordering::Release);
                            self.mark_retain_ledger();
                            self.record_handoff_failed();
                        }
                    }
                }
            }
        }
    }

    impl Drop for OwnedBridgeProcess {
        fn drop(&mut self) {
            self.emergency_teardown_with(&LinuxReaperBackend);
        }
    }

    // --- McpBridgeHost & BridgeGrantHandle (§3.3–§3.6) ---

    pub(super) struct HostQuotaState {
        pub(super) active_total: usize,
        pub(super) active_per_parent: HashMap<String, usize>,
        pub(super) pending_total: usize,
        pub(super) pending_per_parent: HashMap<String, usize>,
        pub(super) spawn_history: HashMap<String, VecDeque<Instant>>,
    }

    impl HostQuotaState {
        pub(super) fn new() -> Self {
            Self {
                active_total: 0,
                active_per_parent: HashMap::new(),
                pending_total: 0,
                pending_per_parent: HashMap::new(),
                spawn_history: HashMap::new(),
            }
        }
    }

    pub(super) struct BridgeGrantState {
        pub(super) context: BridgeSessionContext,
        pub(super) expected_pid: u32,
        pub(super) expected_starttime_ticks: u64,
        pub(super) capability_hash: [u8; 32],
        pub(super) handshake_deadline: Instant,
        pub(super) phase: AtomicU8,
        pub(super) pending_quota_released: AtomicBool,
        pub(super) active_quota_released: AtomicBool,
        pub(super) cleanup_handoff_failed: AtomicBool,
        pub(super) revoke_tx: watch::Sender<Option<BridgeRevokeReason>>,
        pub(super) process: Arc<OwnedBridgeProcess>,
        pub(super) session_abort: OnceLock<tokio::task::AbortHandle>,
        pub(super) session_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    }

    impl BridgeGrantState {
        pub(super) fn release_pending_quota(&self, quotas: &Mutex<HostQuotaState>) {
            if !self.pending_quota_released.swap(true, Ordering::AcqRel) {
                let mut q = quotas.lock().unwrap_or_else(|p| p.into_inner());
                q.pending_total = q.pending_total.saturating_sub(1);
                if let Some(cnt) = q
                    .pending_per_parent
                    .get_mut(&self.context.parent_session_id)
                {
                    *cnt = cnt.saturating_sub(1);
                    if *cnt == 0 {
                        q.pending_per_parent.remove(&self.context.parent_session_id);
                    }
                }
            }
        }

        pub(super) fn release_active_quota(&self, quotas: &Mutex<HostQuotaState>) {
            self.release_pending_quota(quotas);
            if !self.active_quota_released.swap(true, Ordering::AcqRel) {
                let mut q = quotas.lock().unwrap_or_else(|p| p.into_inner());
                q.active_total = q.active_total.saturating_sub(1);
                if let Some(cnt) = q.active_per_parent.get_mut(&self.context.parent_session_id) {
                    *cnt = cnt.saturating_sub(1);
                    if *cnt == 0 {
                        q.active_per_parent.remove(&self.context.parent_session_id);
                    }
                }
            }
        }

        /// Strictly non-blocking best-effort cleanup using ONLY `try_lock()` (B3).
        /// Returns `true` if all mutex-guarded state (session task handle, quotas,
        /// grants map entry) was cleaned up without blocking, or `false` if any
        /// mutex returned `WouldBlock` and must be completed off-thread by reaper.
        pub(super) fn try_cleanup_nonblocking(
            &self,
            grants_map: &Mutex<HashMap<String, Arc<BridgeGrantState>>>,
            quotas: &Mutex<HostQuotaState>,
        ) -> bool {
            let mut complete = true;

            match self.session_task.try_lock() {
                Ok(mut guard) => {
                    if let Some(task) = guard.take() {
                        task.abort();
                    }
                }
                Err(TryLockError::Poisoned(poison)) => {
                    if let Some(task) = poison.into_inner().take() {
                        task.abort();
                    }
                }
                Err(TryLockError::WouldBlock) => {
                    complete = false;
                }
            }

            let pending_needed = !self.pending_quota_released.load(Ordering::Acquire);
            let active_needed = !self.active_quota_released.load(Ordering::Acquire);
            if pending_needed || active_needed {
                let quota_guard = match quotas.try_lock() {
                    Ok(g) => Some(g),
                    Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
                    Err(TryLockError::WouldBlock) => {
                        complete = false;
                        None
                    }
                };
                if let Some(mut q) = quota_guard {
                    if !self.pending_quota_released.swap(true, Ordering::AcqRel) {
                        q.pending_total = q.pending_total.saturating_sub(1);
                        if let Some(cnt) = q
                            .pending_per_parent
                            .get_mut(&self.context.parent_session_id)
                        {
                            *cnt = cnt.saturating_sub(1);
                            if *cnt == 0 {
                                q.pending_per_parent.remove(&self.context.parent_session_id);
                            }
                        }
                    }
                    if !self.active_quota_released.swap(true, Ordering::AcqRel) {
                        q.active_total = q.active_total.saturating_sub(1);
                        if let Some(cnt) =
                            q.active_per_parent.get_mut(&self.context.parent_session_id)
                        {
                            *cnt = cnt.saturating_sub(1);
                            if *cnt == 0 {
                                q.active_per_parent.remove(&self.context.parent_session_id);
                            }
                        }
                    }
                }
            }

            match grants_map.try_lock() {
                Ok(mut map) => {
                    map.remove(&self.context.bridge_id);
                }
                Err(TryLockError::Poisoned(poison)) => {
                    poison.into_inner().remove(&self.context.bridge_id);
                }
                Err(TryLockError::WouldBlock) => {
                    complete = false;
                }
            }

            complete
        }
    }

    pub struct BridgeGrantHandle {
        pub(super) grant: Arc<BridgeGrantState>,
        pub(super) grants_map: Arc<Mutex<HashMap<String, Arc<BridgeGrantState>>>>,
        pub(super) quotas: Arc<Mutex<HostQuotaState>>,
    }

    impl fmt::Debug for BridgeGrantHandle {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("BridgeGrantHandle")
                .field("bridge_id", &self.grant.context.bridge_id)
                .field("parent_session_id", &self.grant.context.parent_session_id)
                .field("child_pid", &self.grant.expected_pid)
                .finish()
        }
    }

    impl BridgeGrantHandle {
        pub fn bridge_id(&self) -> &str {
            &self.grant.context.bridge_id
        }

        pub fn context(&self) -> &BridgeSessionContext {
            &self.grant.context
        }

        pub fn child_pid(&self) -> u32 {
            self.grant.expected_pid
        }

        pub fn ledger_name(&self) -> &str {
            self.grant.process.ledger_name()
        }

        pub fn take_stdio(&self) -> Option<(ChildStdin, ChildStdout)> {
            self.grant.process.take_stdio()
        }

        pub fn is_active(&self) -> bool {
            self.grant.phase.load(Ordering::Acquire) == PHASE_ACTIVE
        }
    }

    impl Drop for BridgeGrantHandle {
        fn drop(&mut self) {
            // Strict O(1) non-blocking emergency teardown (B3-1 / B3-2):
            // ZERO `Mutex::lock()`, ZERO `watch::Sender::send()`, ZERO blocking
            // wait, ZERO synchronous unlink I/O, ZERO silent handoff drops.
            let prev = self.grant.phase.swap(PHASE_CLOSED, Ordering::AcqRel);
            if prev != PHASE_CLOSED {
                if let Some(ah) = self.grant.session_abort.get() {
                    ah.abort();
                }
                if !self
                    .grant
                    .try_cleanup_nonblocking(&self.grants_map, &self.quotas)
                    && self
                        .grant
                        .process
                        .reaper_tx
                        .try_send(SpawnerCommand::CleanupGrant {
                            grant: Arc::clone(&self.grant),
                            grants_map: Arc::clone(&self.grants_map),
                            quotas: Arc::clone(&self.quotas),
                        })
                        .is_err()
                {
                    self.grant
                        .cleanup_handoff_failed
                        .store(true, Ordering::Release);
                    self.grant.process.mark_retain_ledger();
                    self.grant.process.record_handoff_failed();
                }
                self.grant
                    .process
                    .emergency_teardown_with(&LinuxReaperBackend);
            }
        }
    }

    pub struct McpBridgeHost {
        config: BridgeHostConfig,
        locked_binary: LockedBinary,
        runtime_instance: Arc<BridgeRuntimeInstance>,
        owns_runtime_instance: bool,
        handler: Arc<dyn BridgeRequestHandler>,
        pub(super) grants: Arc<Mutex<HashMap<String, Arc<BridgeGrantState>>>>,
        pub(super) quotas: Arc<Mutex<HostQuotaState>>,
        host_in_flight_sem: Arc<Semaphore>,
        pub(super) reaper_tx: mpsc::SyncSender<SpawnerCommand>,
        pub(super) reaper_residuals: Arc<Mutex<Vec<ResidualProcess>>>,
        pub(super) handoff_fallback: Arc<LockFreeHandoffResiduals>,
        pub(super) reaper_stop_signal: Arc<ReaperStopSignal>,
        pub(super) reaper_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
        closed: Arc<AtomicBool>,
        shutdown_completed: AtomicBool,
        pub(super) handoff_failed: Arc<AtomicBool>,
    }

    impl McpBridgeHost {
        pub fn new(
            config: BridgeHostConfig,
            handler: Arc<dyn BridgeRequestHandler>,
        ) -> Result<Self, BridgeError> {
            config.validate()?;
            check_pidfd_self_support()?;
            let locked_binary = LockedBinary::lock(&config.bridge_binary)?;

            let reaper_residuals = Arc::new(Mutex::new(Vec::new()));
            let (runtime_instance, owns_runtime_instance) = match &config.runtime_instance {
                Some(inst) => (Arc::clone(inst), false),
                None => (
                    Arc::new(BridgeRuntimeInstance::acquire_with_residuals(
                        config.runtime_dir.as_deref(),
                        config.state_dir.as_deref(),
                        &config.environment_id,
                        &locked_binary,
                        Some(&reaper_residuals),
                    )?),
                    true,
                ),
            };

            let (reaper_tx, reaper_rx) = mpsc::sync_channel(REAPER_CHANNEL_CAPACITY);
            let handoff_fallback = Arc::new(LockFreeHandoffResiduals::new());
            let reaper_stop_signal = Arc::new(ReaperStopSignal::new());
            let residuals_for_thread = Arc::clone(&reaper_residuals);
            let fallback_for_thread = Arc::clone(&handoff_fallback);
            let stop_for_thread = Arc::clone(&reaper_stop_signal);

            let reaper_handle = std::thread::Builder::new()
                .name("bridge-spawner-reaper".to_owned())
                .spawn(move || {
                    run_reaper_loop(
                        reaper_rx,
                        LinuxReaperBackend,
                        residuals_for_thread,
                        fallback_for_thread,
                        stop_for_thread,
                    );
                })
                .map_err(|_| BridgeError::SystemCallFailed)?;

            let host_in_flight_sem =
                Arc::new(Semaphore::new(config.max_in_flight_requests_per_host));

            Ok(Self {
                config,
                locked_binary,
                runtime_instance,
                owns_runtime_instance,
                handler,
                grants: Arc::new(Mutex::new(HashMap::new())),
                quotas: Arc::new(Mutex::new(HostQuotaState::new())),
                host_in_flight_sem,
                reaper_tx,
                reaper_residuals,
                handoff_fallback,
                reaper_stop_signal,
                reaper_thread: Mutex::new(Some(reaper_handle)),
                closed: Arc::new(AtomicBool::new(false)),
                shutdown_completed: AtomicBool::new(false),
                handoff_failed: Arc::new(AtomicBool::new(false)),
            })
        }

        /// Strictly O(1) non-blocking check used on cancellation paths before
        /// `shutdown().await` could run: returns `true` if any active grant or
        /// residual exists (or conservatively `true` when locks are contended).
        pub fn has_pending_work_or_residuals_nonblocking(&self) -> bool {
            if self.handoff_failed.load(Ordering::Acquire)
                || self.handoff_fallback.has_any_nonblocking()
            {
                return true;
            }
            let grants_busy = match self.grants.try_lock() {
                Ok(g) => !g.is_empty(),
                Err(TryLockError::Poisoned(p)) => !p.into_inner().is_empty(),
                Err(TryLockError::WouldBlock) => true,
            };
            if grants_busy {
                return true;
            }
            match self.reaper_residuals.try_lock() {
                Ok(r) => !r.is_empty(),
                Err(TryLockError::Poisoned(p)) => !p.into_inner().is_empty(),
                Err(TryLockError::WouldBlock) => true,
            }
        }

        pub fn runtime_instance(&self) -> &Arc<BridgeRuntimeInstance> {
            &self.runtime_instance
        }

        pub fn runtime_cleanup_handoff(&self) -> BridgeRuntimeCleanupHandoff {
            BridgeRuntimeCleanupHandoff::new(
                self.reaper_tx.clone(),
                Arc::clone(&self.reaper_residuals),
                Arc::clone(&self.handoff_fallback),
            )
        }

        /// Returns a non-destructive snapshot of all currently recorded
        /// residuals (merging the bounded lock-free Drop fallback table).
        pub fn residual_snapshot(&self) -> Vec<ResidualProcess> {
            let mut out = self
                .reaper_residuals
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            self.handoff_fallback.snapshot_into(&mut out);
            out
        }

        /// Non-blocking capacity / overflow metrics of the bounded lock-free
        /// handoff residual table shared with the `bridge-spawner-reaper`
        /// (#204): counters only, never paths or credentials.
        pub fn handoff_residual_metrics(&self) -> HandoffResidualMetrics {
            self.handoff_fallback.metrics()
        }

        pub fn locked_binary_dev_ino(&self) -> (u64, u64) {
            self.locked_binary.dev_ino()
        }

        fn record_host_handoff_failed(&self, pid: u32) {
            self.handoff_failed.store(true, Ordering::Release);
            record_residual_nonblocking(
                &self.reaper_residuals,
                &self.handoff_fallback,
                pid,
                ResidualReason::ReaperHandoffFailed,
            );
        }

        /// Reconciles any `PHASE_CLOSED` grants that remained in `self.grants`
        /// after a failed non-blocking `CleanupGrant` handoff (B3-2), ensuring
        /// neither `grants` nor `quotas` can silently leak entries and every
        /// handoff failure remains observable in `reaper_residuals`.
        pub(super) fn reconcile_closed_grants(&self) {
            let stale: Vec<Arc<BridgeGrantState>> = {
                let mut map = self.grants.lock().unwrap_or_else(|p| p.into_inner());
                let closed_ids: Vec<String> = map
                    .iter()
                    .filter(|(_, grant)| grant.phase.load(Ordering::Acquire) == PHASE_CLOSED)
                    .map(|(id, _)| id.clone())
                    .collect();
                let mut removed = Vec::with_capacity(closed_ids.len());
                for id in closed_ids {
                    if let Some(grant) = map.remove(&id) {
                        removed.push(grant);
                    }
                }
                removed
            };
            for grant in stale {
                if let Some(task) = grant
                    .session_task
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
                {
                    task.abort();
                }
                grant.release_active_quota(&self.quotas);
                if grant.cleanup_handoff_failed.load(Ordering::Acquire) {
                    let mut guard = self
                        .reaper_residuals
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if !guard.iter().any(|r| {
                        r.pid == grant.expected_pid
                            && r.reason == ResidualReason::ReaperHandoffFailed
                    }) {
                        guard.push(ResidualProcess {
                            pid: grant.expected_pid,
                            reason: ResidualReason::ReaperHandoffFailed,
                        });
                    }
                }
            }
            let mut guard = self
                .reaper_residuals
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.handoff_fallback.drain_into(&mut guard);
        }

        /// Mode A: spawns a Clowder-owned `clowder-daemon mcp-bridge --ipc-fd 3 --bootstrap-fd 4`
        /// child process via the dedicated `bridge-spawner-reaper` OS thread.
        pub fn spawn_owned_bridge(
            &self,
            request: BridgeGrantRequest,
        ) -> Result<BridgeGrantHandle, BridgeError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(BridgeError::HostClosed);
            }
            if request.parent_session_id.is_empty() || request.parent_session_id.len() > 128 {
                return Err(BridgeError::InvalidConfig);
            }
            // Fail closed if `grants` or `quotas` mutex was poisoned.
            let _check_grants = self.grants.lock().map_err(|_| BridgeError::HostClosed)?;
            drop(_check_grants);
            self.reconcile_closed_grants();

            // Reserve quotas & rate limits atomically (never held across I/O or `.await`).
            {
                let mut q = self.quotas.lock().map_err(|_| BridgeError::HostClosed)?;
                let now = Instant::now();
                let recent_attempts = {
                    let history = q
                        .spawn_history
                        .entry(request.parent_session_id.clone())
                        .or_default();
                    while let Some(&front) = history.front() {
                        if now.saturating_duration_since(front) >= self.config.spawn_rate_window {
                            history.pop_front();
                        } else {
                            break;
                        }
                    }
                    history.len()
                };
                if recent_attempts >= self.config.max_spawn_attempts_per_parent_window {
                    return Err(BridgeError::RateLimited);
                }
                let parent_active = q
                    .active_per_parent
                    .get(&request.parent_session_id)
                    .copied()
                    .unwrap_or(0);
                let parent_pending = q
                    .pending_per_parent
                    .get(&request.parent_session_id)
                    .copied()
                    .unwrap_or(0);
                if q.active_total >= self.config.max_active_bridges
                    || parent_active >= self.config.max_bridges_per_parent_session
                    || q.pending_total >= self.config.max_pending_handshakes
                    || parent_pending >= self.config.max_pending_handshakes_per_parent_session
                {
                    return Err(BridgeError::CapacityExceeded);
                }
                q.spawn_history
                    .entry(request.parent_session_id.clone())
                    .or_default()
                    .push_back(now);
                q.active_total += 1;
                *q.active_per_parent
                    .entry(request.parent_session_id.clone())
                    .or_insert(0) += 1;
                q.pending_total += 1;
                *q.pending_per_parent
                    .entry(request.parent_session_id.clone())
                    .or_insert(0) += 1;
            }

            let rollback_quota = || {
                let mut q = self.quotas.lock().unwrap_or_else(|p| p.into_inner());
                q.active_total = q.active_total.saturating_sub(1);
                if let Some(c) = q.active_per_parent.get_mut(&request.parent_session_id) {
                    *c = c.saturating_sub(1);
                    if *c == 0 {
                        q.active_per_parent.remove(&request.parent_session_id);
                    }
                }
                q.pending_total = q.pending_total.saturating_sub(1);
                if let Some(c) = q.pending_per_parent.get_mut(&request.parent_session_id) {
                    *c = c.saturating_sub(1);
                    if *c == 0 {
                        q.pending_per_parent.remove(&request.parent_session_id);
                    }
                }
            };

            let result = self.spawn_owned_bridge_inner(&request);
            match result {
                Ok(handle) => Ok(handle),
                Err(err) => {
                    rollback_quota();
                    Err(err)
                }
            }
        }

        fn spawn_owned_bridge_inner(
            &self,
            request: &BridgeGrantRequest,
        ) -> Result<BridgeGrantHandle, BridgeError> {
            let (host_ipc_fd, child_ipc_fd) = create_seqpacket_pair()?;
            enable_passcred(host_ipc_fd.as_raw_fd())?;
            let (boot_read_fd, boot_write_fd) = create_pipe_cloexec()?;

            let bridge_id_bytes = getrandom_bytes::<16>()?;
            let bridge_id = format!("brg_{}", bytes_to_hex(&bridge_id_bytes));
            let mut cap_raw = getrandom_bytes::<32>()?;
            let mut capability_b64 = URL_SAFE_NO_PAD.encode(cap_raw);
            wipe_bytes(&mut cap_raw);
            let capability_hash = capability_digest(capability_b64.as_bytes());

            let mut boot_payload = match encode_bootstrap_payload(
                &bridge_id,
                &request.parent_session_id,
                &self.config.environment_id,
                self.config.connection_generation,
                &capability_b64,
            ) {
                Ok(p) => p,
                Err(e) => {
                    unsafe { wipe_bytes(capability_b64.as_bytes_mut()) };
                    return Err(e);
                }
            };
            unsafe { wipe_bytes(capability_b64.as_bytes_mut()) };
            drop(capability_b64);

            // Dispatch fork/pre_exec/execve onto the dedicated `bridge-spawner-reaper` thread.
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            if self
                .reaper_tx
                .send(SpawnerCommand::Spawn {
                    binary_path: self.locked_binary.path().to_path_buf(),
                    child_ipc_fd: child_ipc_fd.as_raw_fd(),
                    boot_read_fd: boot_read_fd.as_raw_fd(),
                    reply_tx,
                })
                .is_err()
            {
                wipe_bytes(&mut boot_payload);
                return Err(BridgeError::HostClosed);
            }

            let spawn_res = reply_rx.recv().map_err(|_| BridgeError::HostClosed)?;
            // Immediately close parent copies of child_ipc_fd and boot_read_fd.
            drop(child_ipc_fd);
            drop(boot_read_fd);

            let mut child = match spawn_res {
                Ok(c) => c,
                Err(_) => {
                    wipe_bytes(&mut boot_payload);
                    return Err(BridgeError::SystemCallFailed);
                }
            };

            let child_pid = child.id();
            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            // Drain stderr in a fixed 4 KiB background buffer and discard (§2.1 T7).
            if let Some(mut stderr) = child.stderr.take() {
                let _ = std::thread::Builder::new()
                    .name("bridge-stderr-drain".to_owned())
                    .spawn(move || {
                        use std::io::Read;
                        let mut sink = [0u8; 4_096];
                        while let Ok(n) = stderr.read(&mut sink) {
                            if n == 0 {
                                break;
                            }
                        }
                    });
            }
            // Drop `Child` handle without calling `wait()` (we own reaping via `waitpid(child_pid)`).
            drop(child);

            let cleanup_spawned_on_err = |ledger_opt: Option<(String, (u64, u64))>| {
                let _ = LinuxReaperBackend.kill_process_group(child_pid, libc::SIGKILL);
                let _ = LinuxReaperBackend.kill_pid(child_pid, libc::SIGKILL);
                let (lname, ldi) = ledger_opt.unwrap_or_else(|| (String::new(), (0, 0)));
                let reaped = Arc::new(AtomicBool::new(false));
                let claimed = Arc::new(AtomicBool::new(lname.is_empty()));
                match LinuxReaperBackend.waitpid_nohang(child_pid) {
                    Ok(WaitOutcome::Exited(_)) => {
                        reaped.store(true, Ordering::Release);
                        if !claimed.swap(true, Ordering::AcqRel) {
                            let _ = self.runtime_instance.inst_dir().safe_unlinkat(&lname, ldi);
                        }
                    }
                    _ => {
                        let ticket = ReapTicket {
                            pid: child_pid,
                            expected_starttime_ticks: 0,
                            inst_dir: self.runtime_instance.inst_dir(),
                            ledger_name: lname,
                            ledger_dev_ino: ldi,
                            reaped_by_host: reaped,
                            ledger_claimed: claimed,
                            retain_ledger: Arc::new(AtomicBool::new(false)),
                            enqueued_at: Instant::now(),
                            consecutive_wait_errors: 0,
                            slow_notified: false,
                        };
                        if self
                            .reaper_tx
                            .try_send(SpawnerCommand::Reap(ticket))
                            .is_err()
                        {
                            let mut guard = self
                                .reaper_residuals
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            guard.push(ResidualProcess {
                                pid: child_pid,
                                reason: ResidualReason::ReaperHandoffFailed,
                            });
                        }
                    }
                }
            };

            // Read child's starttime from `/proc/<child_pid>/stat`.
            let child_starttime = match read_proc_stat_raw(child_pid) {
                Ok(Some(st)) => st.starttime_ticks,
                _ => {
                    wipe_bytes(&mut boot_payload);
                    cleanup_spawned_on_err(None);
                    return Err(BridgeError::HandshakeFailed);
                }
            };

            // Atomically write & inode-bind `b<b8>.pid.json` with production
            // residual sink so post-rename cleanup failures record
            // `ResidualReason::RuntimeCleanupFailed`.
            let (ledger_name, ledger_dev_ino) =
                match self.runtime_instance.write_bridge_ledger_with_residuals(
                    &bridge_id,
                    child_pid,
                    child_starttime,
                    self.locked_binary.dev_ino(),
                    Some(&self.reaper_residuals),
                ) {
                    Ok(pair) => pair,
                    Err(e) => {
                        wipe_bytes(&mut boot_payload);
                        cleanup_spawned_on_err(None);
                        return Err(e);
                    }
                };

            // Write 6-segment NUL-terminated bootstrap payload and close `boot_write_fd` immediately.
            let write_res = write_all_fd(boot_write_fd.as_raw_fd(), &boot_payload);
            drop(boot_write_fd);
            wipe_bytes(&mut boot_payload);
            if write_res.is_err() {
                cleanup_spawned_on_err(Some((ledger_name, ledger_dev_ino)));
                return Err(BridgeError::IoFailed);
            }

            let process = Arc::new(OwnedBridgeProcess::new(
                child_pid,
                child_starttime,
                self.runtime_instance.inst_dir(),
                ledger_name,
                ledger_dev_ino,
                self.reaper_tx.clone(),
                Arc::clone(&self.reaper_residuals),
                Arc::clone(&self.handoff_fallback),
                stdin,
                stdout,
            ));

            let context = BridgeSessionContext {
                bridge_id: bridge_id.clone(),
                parent_session_id: request.parent_session_id.clone(),
                environment_id: self.config.environment_id.clone(),
                system_account: self.config.system_account.clone(),
                connection_generation: self.config.connection_generation,
            };

            let (revoke_tx, revoke_rx) = watch::channel(None);
            let grant = Arc::new(BridgeGrantState {
                context,
                expected_pid: child_pid,
                expected_starttime_ticks: child_starttime,
                capability_hash,
                handshake_deadline: Instant::now() + self.config.handshake_timeout,
                phase: AtomicU8::new(PHASE_AWAITING_HANDSHAKE),
                pending_quota_released: AtomicBool::new(false),
                active_quota_released: AtomicBool::new(false),
                cleanup_handoff_failed: AtomicBool::new(false),
                revoke_tx,
                process,
                session_abort: OnceLock::new(),
                session_task: Mutex::new(None),
            });

            {
                let mut map = self.grants.lock().map_err(|_| BridgeError::HostClosed)?;
                map.insert(bridge_id.clone(), Arc::clone(&grant));
            }

            let socket = match SeqpacketSocket::from_owned_fd(host_ipc_fd) {
                Ok(s) => s,
                Err(e) => {
                    let mut map = self.grants.lock().unwrap_or_else(|p| p.into_inner());
                    map.remove(&bridge_id);
                    grant.process.emergency_teardown_with(&LinuxReaperBackend);
                    return Err(e);
                }
            };

            let session_params = HostSessionParams {
                grant: Arc::clone(&grant),
                socket,
                revoke_rx,
                locked_exe_dev_ino: self.locked_binary.dev_ino(),
                handler: Arc::clone(&self.handler),
                grants_map: Arc::clone(&self.grants),
                quotas: Arc::clone(&self.quotas),
                host_in_flight_sem: Arc::clone(&self.host_in_flight_sem),
                config: self.config.clone(),
            };

            let task = tokio::spawn(run_host_ipc_session(session_params));
            let _ = grant.session_abort.set(task.abort_handle());
            *grant.session_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(task);

            Ok(BridgeGrantHandle {
                grant,
                grants_map: Arc::clone(&self.grants),
                quotas: Arc::clone(&self.quotas),
            })
        }

        pub async fn revoke_bridge(&self, bridge_id: &str) -> Result<(), BridgeError> {
            let grant = {
                let mut map = self.grants.lock().unwrap_or_else(|p| p.into_inner());
                map.remove(bridge_id)
            };
            let Some(grant) = grant else {
                return Ok(());
            };
            self.teardown_grant_graceful(grant, BridgeRevokeReason::BridgeClosed)
                .await;
            Ok(())
        }

        async fn teardown_grant_graceful(
            &self,
            grant: Arc<BridgeGrantState>,
            reason: BridgeRevokeReason,
        ) {
            let prev = grant.phase.swap(PHASE_REVOKING, Ordering::AcqRel);
            if prev != PHASE_CLOSED {
                let _ = grant.revoke_tx.send(Some(reason));
            }
            // Wait briefly for session task to deliver best-effort `Revoked` frame and close socket.
            let task = grant
                .session_task
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some(handle) = task {
                let _ = tokio::time::timeout(Duration::from_millis(150), handle).await;
            }
            grant
                .process
                .shutdown_async(self.config.shutdown_policy)
                .await;
            grant.phase.store(PHASE_CLOSED, Ordering::Release);
            grant.release_active_quota(&self.quotas);
        }

        /// Bounded asynchronous host shutdown (§3.6(2)-(3)):
        /// tears down all active bridges concurrently (bounded concurrency 8),
        /// drains `bridge-spawner-reaper` up to `reap_drain`, and shuts down
        /// owned `BridgeRuntimeInstance` (retaining ledgers if any residuals).
        pub async fn shutdown(&self) -> BridgeShutdownReport {
            self.closed.store(true, Ordering::Release);
            if self.shutdown_completed.swap(true, Ordering::AcqRel) {
                // Idempotent re-entry: return the current residual snapshot
                // and the cumulative handoff metrics without repeating work.
                return BridgeShutdownReport {
                    residual_pids: self.residual_snapshot(),
                    runtime_cleanup_inconsistent: false,
                    handoff_metrics: self.handoff_fallback.metrics(),
                };
            }
            self.reconcile_closed_grants();
            let active_grants: Vec<Arc<BridgeGrantState>> = {
                let mut map = self.grants.lock().unwrap_or_else(|p| p.into_inner());
                map.drain().map(|(_, v)| v).collect()
            };

            let conc = Arc::new(Semaphore::new(SHUTDOWN_CONCURRENCY));
            let mut join_set = tokio::task::JoinSet::new();
            let policy = self.config.shutdown_policy;
            let quotas = Arc::clone(&self.quotas);

            for grant in active_grants {
                let permit_sem = Arc::clone(&conc);
                let quotas = Arc::clone(&quotas);
                join_set.spawn(async move {
                    let _permit = permit_sem.acquire_owned().await;
                    let prev = grant.phase.swap(PHASE_REVOKING, Ordering::AcqRel);
                    if prev != PHASE_CLOSED {
                        let _ = grant
                            .revoke_tx
                            .send(Some(BridgeRevokeReason::DaemonShutdown));
                    }
                    let task = grant
                        .session_task
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take();
                    if let Some(handle) = task {
                        let _ = tokio::time::timeout(Duration::from_millis(150), handle).await;
                    }
                    grant.process.shutdown_async(policy).await;
                    grant.phase.store(PHASE_CLOSED, Ordering::Release);
                    grant.release_active_quota(&quotas);
                });
            }
            while join_set.join_next().await.is_some() {}

            let owner_pid = self.runtime_instance.owner_identity().pid;
            let deadline = Instant::now() + self.config.shutdown_policy.reap_drain;
            let (reply_tx, reply_rx) = oneshot::channel();

            // Bounded delivery of `DrainAndStop` (B3-2): if the channel is
            // transiently `Full`, retry briefly while the live reaper drains
            // queued commands. If still `Full` after the retry budget or
            // `Disconnected`, arm the wait-free out-of-band `reaper_stop_signal`
            // and record `ReaperHandoffFailed` so the live reaper is guaranteed
            // to stop even when the queue contains non-stopping commands and
            // senders remain alive.
            let send_deadline = Instant::now()
                + (self.config.shutdown_policy.reap_drain / 2).min(Duration::from_millis(100));
            let mut pending_cmd = Some(SpawnerCommand::DrainAndStop { deadline, reply_tx });
            let mut drain_cmd_sent = false;
            while let Some(cmd) = pending_cmd.take() {
                match self.reaper_tx.try_send(cmd) {
                    Ok(()) => {
                        drain_cmd_sent = true;
                    }
                    Err(mpsc::TrySendError::Full(returned)) => {
                        if Instant::now() >= send_deadline {
                            self.reaper_stop_signal.request_stop(deadline);
                            self.record_host_handoff_failed(owner_pid);
                            break;
                        }
                        pending_cmd = Some(returned);
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        self.reaper_stop_signal.request_stop(deadline);
                        self.record_host_handoff_failed(owner_pid);
                        break;
                    }
                }
            }

            let mut report = if drain_cmd_sent {
                let wait_budget = deadline
                    .saturating_duration_since(Instant::now())
                    .saturating_add(Duration::from_millis(200));
                match tokio::time::timeout(wait_budget, reply_rx).await {
                    Ok(Ok(rep)) => rep,
                    _ => {
                        self.reaper_stop_signal.request_stop(deadline);
                        self.record_host_handoff_failed(owner_pid);
                        BridgeShutdownReport::default()
                    }
                }
            } else {
                BridgeShutdownReport::default()
            };

            // Always arm out-of-band stop signal before bounded join so the
            // reaper thread cannot block forever waiting on `rx.recv()`.
            self.reaper_stop_signal.request_stop(deadline);

            let handle = self
                .reaper_thread
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some(handle) = handle {
                let (done_tx, done_rx) = oneshot::channel::<()>();
                let join_task = tokio::task::spawn_blocking(move || {
                    let _ = handle.join();
                    let _ = done_tx.send(());
                });
                drop(join_task);
                let join_budget = deadline
                    .saturating_duration_since(Instant::now())
                    .saturating_add(Duration::from_millis(250));
                if tokio::time::timeout(join_budget, done_rx).await.is_err() {
                    self.record_host_handoff_failed(owner_pid);
                }
            }

            // Merge all residuals (including any recorded by the reaper during
            // its final exit steps or by a bounded join timeout) BEFORE
            // deciding whether `runtime_instance.shutdown(...)` retains ledgers.
            // Handoff-table metrics are captured right before this final
            // drain so the report reflects the occupancy that produced the
            // residuals; cumulative counters survive the drain anyway.
            let handoff_metrics = self.handoff_fallback.metrics();
            {
                let mut guard = self
                    .reaper_residuals
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                self.handoff_fallback.drain_into(&mut guard);
                for item in guard.iter() {
                    if !report.residual_pids.contains(item) {
                        report.residual_pids.push(item.clone());
                    }
                }
            }
            if self.handoff_failed.load(Ordering::Acquire)
                && !report
                    .residual_pids
                    .iter()
                    .any(|r| r.reason == ResidualReason::ReaperHandoffFailed)
            {
                report.residual_pids.push(ResidualProcess {
                    pid: owner_pid,
                    reason: ResidualReason::ReaperHandoffFailed,
                });
            }

            if self.owns_runtime_instance
                && self
                    .runtime_instance
                    .shutdown(!report.residual_pids.is_empty())
                    .is_err()
            {
                report.runtime_cleanup_inconsistent = true;
                if !report
                    .residual_pids
                    .iter()
                    .any(|r| r.pid == owner_pid && r.reason == ResidualReason::RuntimeCleanupFailed)
                {
                    report.residual_pids.push(ResidualProcess {
                        pid: owner_pid,
                        reason: ResidualReason::RuntimeCleanupFailed,
                    });
                }
            }
            report.handoff_metrics = handoff_metrics;
            report
        }
    }

    impl Drop for McpBridgeHost {
        fn drop(&mut self) {
            // Strict O(1) non-blocking Drop (B3-1 / B3-2): ZERO `Mutex::lock()`,
            // ZERO `join()`, ZERO synchronous unlink/rmdir I/O, ZERO silent
            // handoff drops.
            self.closed.store(true, Ordering::Release);
            if self.shutdown_completed.load(Ordering::Acquire) {
                let _ = self
                    .reaper_thread
                    .get_mut()
                    .unwrap_or_else(|p| p.into_inner())
                    .take();
                return;
            }
            let deadline = Instant::now() + self.config.shutdown_policy.reap_drain;
            let owner_pid = self.runtime_instance.owner_identity().pid;
            let owned_runtime = self
                .owns_runtime_instance
                .then(|| Arc::clone(&self.runtime_instance));

            let drained = match self.grants.try_lock() {
                Ok(mut map) => Some(map.drain().map(|(_, v)| v).collect::<Vec<_>>()),
                Err(TryLockError::Poisoned(poison)) => Some(
                    poison
                        .into_inner()
                        .drain()
                        .map(|(_, v)| v)
                        .collect::<Vec<_>>(),
                ),
                Err(TryLockError::WouldBlock) => None,
            };

            match drained {
                Some(remaining) => {
                    for grant in remaining {
                        grant.phase.store(PHASE_CLOSED, Ordering::Release);
                        if let Some(ah) = grant.session_abort.get() {
                            ah.abort();
                        }
                        if !grant.try_cleanup_nonblocking(&self.grants, &self.quotas)
                            && self
                                .reaper_tx
                                .try_send(SpawnerCommand::CleanupGrant {
                                    grant: Arc::clone(&grant),
                                    grants_map: Arc::clone(&self.grants),
                                    quotas: Arc::clone(&self.quotas),
                                })
                                .is_err()
                        {
                            grant.cleanup_handoff_failed.store(true, Ordering::Release);
                            grant.process.mark_retain_ledger();
                            grant.process.record_handoff_failed();
                            self.record_host_handoff_failed(grant.expected_pid);
                        }
                        grant.process.emergency_teardown_with(&LinuxReaperBackend);
                    }
                    // Non-blocking handoff: instruct reaper thread to drain, shut down
                    // owned runtime off-thread, and exit on its own.
                    if let Err(
                        mpsc::TrySendError::Full(cmd) | mpsc::TrySendError::Disconnected(cmd),
                    ) = self.reaper_tx.try_send(SpawnerCommand::StopNonBlocking {
                        deadline,
                        owned_runtime,
                    }) {
                        if let SpawnerCommand::StopNonBlocking {
                            owned_runtime: Some(rt),
                            ..
                        } = cmd
                        {
                            // Release lock FD only; retain ledgers on disk for next startup sweep.
                            rt.release_locks_nonblocking();
                        }
                        self.reaper_stop_signal.request_stop(deadline);
                        self.record_host_handoff_failed(owner_pid);
                    }
                }
                None => {
                    // `self.grants` is contended: offload draining, teardown, owned runtime
                    // shutdown, and drain-stop to the dedicated reaper thread without blocking Drop!
                    if let Err(
                        mpsc::TrySendError::Full(cmd) | mpsc::TrySendError::Disconnected(cmd),
                    ) = self.reaper_tx.try_send(SpawnerCommand::CleanupHost {
                        grants_map: Arc::clone(&self.grants),
                        quotas: Arc::clone(&self.quotas),
                        deadline,
                        owned_runtime,
                    }) {
                        if let SpawnerCommand::CleanupHost {
                            owned_runtime: Some(rt),
                            ..
                        } = cmd
                        {
                            rt.release_locks_nonblocking();
                        }
                        self.reaper_stop_signal.request_stop(deadline);
                        self.record_host_handoff_failed(owner_pid);
                    }
                }
            }

            // `&mut self` grants lock-free access to `reaper_thread` (never joins in Drop!).
            let _ = self
                .reaper_thread
                .get_mut()
                .unwrap_or_else(|p| p.into_inner())
                .take();
        }
    }

    // --- Host IPC Session Loop (Handshake + Active Runtime) ---

    pub(super) struct HostSessionParams {
        pub(super) grant: Arc<BridgeGrantState>,
        pub(super) socket: SeqpacketSocket,
        pub(super) revoke_rx: watch::Receiver<Option<BridgeRevokeReason>>,
        pub(super) locked_exe_dev_ino: (u64, u64),
        pub(super) handler: Arc<dyn BridgeRequestHandler>,
        pub(super) grants_map: Arc<Mutex<HashMap<String, Arc<BridgeGrantState>>>>,
        pub(super) quotas: Arc<Mutex<HostQuotaState>>,
        pub(super) host_in_flight_sem: Arc<Semaphore>,
        pub(super) config: BridgeHostConfig,
    }

    async fn send_response_bounded(
        socket: &SeqpacketSocket,
        resp: &BridgeIpcResponse,
        timeout: Duration,
    ) -> Result<(), BridgeError> {
        let bytes = serde_json::to_vec(resp).map_err(|_| BridgeError::ProtocolViolation)?;
        if bytes.len() > MAX_IPC_FRAME_BYTES {
            return Err(BridgeError::ProtocolViolation);
        }
        tokio::time::timeout(timeout, socket.send_packet(&bytes))
            .await
            .map_err(|_| BridgeError::IoFailed)?
    }

    /// Handshake-path `/proc` identity verification (§3.3(4)).
    /// Both `.ok().flatten()` conversions below are strictly fail-closed handshake
    /// rejections (any `/proc` read error, `ENOENT`, zombie state, or identity
    /// mismatch returns `false`, closing the socket silently with zero `HelloAck`
    /// and NEVER deleting an unconfirmed process ledger — unlike stale-sweep
    /// deletion paths where `/proc` errors must not be conflated with absence).
    pub(super) fn verify_handshake_peer_proc_identity(
        exe_res: Result<Option<(u64, u64)>, BridgeError>,
        stat_res: Result<Option<LiveProcStat>, BridgeError>,
        expected_exe: (u64, u64),
        expected_ppid: u32,
        expected_starttime_ticks: u64,
    ) -> bool {
        if exe_res.ok().flatten() != Some(expected_exe) {
            return false;
        }
        let Some(peer_stat) = stat_res.ok().flatten() else {
            return false;
        };
        peer_stat.state != b'Z'
            && peer_stat.ppid == expected_ppid
            && peer_stat.starttime_ticks == expected_starttime_ticks
    }

    pub(super) async fn run_host_ipc_session(mut params: HostSessionParams) {
        // SAFETY: `geteuid`, `getegid`, `getpid` have no preconditions.
        let host_euid = unsafe { libc::geteuid() };
        let host_egid = unsafe { libc::getegid() };
        let host_pid = unsafe { libc::getpid() } as u32;

        // 1. Handshake phase (monotonic clock `handshake_deadline`).
        let now = Instant::now();
        let remaining = params
            .grant
            .handshake_deadline
            .saturating_duration_since(now);

        let first_frame = tokio::select! {
            biased;
            _ = wait_revoked(&mut params.revoke_rx) => {
                // Revoked before handshake completed; NEVER send HelloAck { ok: true }.
                cleanup_session_exit(&params, None).await;
                return;
            }
            res = tokio::time::timeout(remaining, params.socket.recv_packet()) => res,
        };

        let (raw_bytes, cred) = match first_frame {
            Ok(Ok(RecvOutcome::Packet { data, cred })) => (WipeVecGuard(data), cred),
            Err(_elapsed) => {
                // Handshake timed out (monotonic clock).
                let _ = send_response_bounded(
                    &params.socket,
                    &BridgeIpcResponse::HelloAck {
                        ok: false,
                        tools: Vec::new(),
                        error_code: Some(BridgeHandshakeErrorCode::Expired),
                    },
                    BEST_EFFORT_CLOSE_TIMEOUT,
                )
                .await;
                cleanup_session_exit(&params, None).await;
                return;
            }
            _ => {
                cleanup_session_exit(&params, None).await;
                return;
            }
        };

        // Kernel & /proc depth verification BEFORE JSON scan/parse (§3.3(4)):
        // any mismatch closes silently (zero bytes written).
        // `raw_bytes` (`WipeVecGuard`) is best-effort zeroed on every exit path.
        let peer_pid = cred.pid as u32;
        if cred.uid != host_euid || cred.gid != host_egid || peer_pid != params.grant.expected_pid {
            drop(raw_bytes);
            cleanup_session_exit(&params, None).await;
            return;
        }
        if !verify_handshake_peer_proc_identity(
            read_proc_exe_dev_ino_raw(peer_pid),
            read_proc_stat_raw(peer_pid),
            params.locked_exe_dev_ino,
            host_pid,
            params.grant.expected_starttime_ticks,
        ) {
            drop(raw_bytes);
            cleanup_session_exit(&params, None).await;
            return;
        }

        // Pre-parse scanner on Hello frame (`IPC_HELLO_LIMITS`).
        if validate_json_limits_before_parse(raw_bytes.as_slice(), &IPC_HELLO_LIMITS).is_err() {
            drop(raw_bytes);
            cleanup_session_exit(&params, None).await;
            return;
        }
        let req_res = serde_json::from_slice::<BridgeIpcRequest>(raw_bytes.as_slice());
        // Explicitly wipe raw Hello wire bytes immediately after parsing (best-effort).
        drop(raw_bytes);
        let Ok(req) = req_res else {
            cleanup_session_exit(&params, None).await;
            return;
        };
        let BridgeIpcRequest::Hello {
            ipc_protocol_version,
            bridge_id,
            parent_session_id,
            environment_id,
            connection_generation,
            mut capability,
        } = req
        else {
            cleanup_session_exit(&params, None).await;
            return;
        };

        // Monotonic deadline re-check after parse.
        if Instant::now() > params.grant.handshake_deadline {
            unsafe { wipe_bytes(capability.as_bytes_mut()) };
            let _ = send_response_bounded(
                &params.socket,
                &BridgeIpcResponse::HelloAck {
                    ok: false,
                    tools: Vec::new(),
                    error_code: Some(BridgeHandshakeErrorCode::Expired),
                },
                BEST_EFFORT_CLOSE_TIMEOUT,
            )
            .await;
            cleanup_session_exit(&params, None).await;
            return;
        }

        if ipc_protocol_version != BRIDGE_IPC_PROTOCOL_VERSION {
            unsafe { wipe_bytes(capability.as_bytes_mut()) };
            let _ = send_response_bounded(
                &params.socket,
                &BridgeIpcResponse::HelloAck {
                    ok: false,
                    tools: Vec::new(),
                    error_code: Some(BridgeHandshakeErrorCode::ProtocolMismatch),
                },
                BEST_EFFORT_CLOSE_TIMEOUT,
            )
            .await;
            cleanup_session_exit(&params, None).await;
            return;
        }

        let got_digest = capability_digest(capability.as_bytes());
        unsafe { wipe_bytes(capability.as_bytes_mut()) };
        drop(capability);

        let cap_ok = constant_time_capability_eq(&got_digest, &params.grant.capability_hash);
        let ctx = &params.grant.context;
        let binding_ok = bridge_id == ctx.bridge_id
            && parent_session_id == ctx.parent_session_id
            && environment_id == ctx.environment_id
            && connection_generation == ctx.connection_generation;

        if !cap_ok || !binding_ok {
            let _ = send_response_bounded(
                &params.socket,
                &BridgeIpcResponse::HelloAck {
                    ok: false,
                    tools: Vec::new(),
                    error_code: Some(BridgeHandshakeErrorCode::BindingMismatch),
                },
                BEST_EFFORT_CLOSE_TIMEOUT,
            )
            .await;
            cleanup_session_exit(&params, None).await;
            return;
        }

        // AtomicU8 CAS: AwaitingHandshake -> Active (at most once!).
        match params.grant.phase.compare_exchange(
            PHASE_AWAITING_HANDSHAKE,
            PHASE_ACTIVE,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                params.grant.release_pending_quota(&params.quotas);
            }
            Err(_) => {
                // Already revoked/closed or concurrent handshake race: NEVER send HelloAck { ok: true }.
                cleanup_session_exit(&params, None).await;
                return;
            }
        }

        let mut tools = params.handler.tools(&params.grant.context);
        tools.truncate(MAX_BRIDGE_TOOLS);
        tools.retain(|t| !t.name.is_empty() && t.name.len() <= 64 && t.input_schema.is_object());

        // Re-check phase right before emitting HelloAck { ok: true } to close revoke race (§3.3(4)).
        if params.grant.phase.load(Ordering::Acquire) != PHASE_ACTIVE
            || params.revoke_rx.borrow().is_some()
        {
            let reason = (*params.revoke_rx.borrow()).unwrap_or(BridgeRevokeReason::BridgeClosed);
            let _ = send_response_bounded(
                &params.socket,
                &BridgeIpcResponse::Revoked { reason },
                BEST_EFFORT_CLOSE_TIMEOUT,
            )
            .await;
            cleanup_session_exit(&params, None).await;
            return;
        }

        let ack = BridgeIpcResponse::HelloAck {
            ok: true,
            tools,
            error_code: None,
        };
        if send_response_bounded(&params.socket, &ack, params.config.write_timeout)
            .await
            .is_err()
        {
            cleanup_session_exit(&params, None).await;
            return;
        }

        // 2. Active runtime phase with bounded write queue (`MAX_HOST_WRITE_QUEUE = 16`).
        let socket = Arc::new(params.socket);
        let (write_tx, mut write_rx) =
            tokio::sync::mpsc::channel::<BridgeIpcResponse>(MAX_HOST_WRITE_QUEUE);
        let (slow_tx, mut slow_rx) = watch::channel(false);

        let writer_socket = Arc::clone(&socket);
        let write_timeout = params.config.write_timeout;
        let writer_slow_tx = slow_tx.clone();
        let writer_task = tokio::spawn(async move {
            while let Some(resp) = write_rx.recv().await {
                if send_response_bounded(&writer_socket, &resp, write_timeout)
                    .await
                    .is_err()
                {
                    let _ = writer_slow_tx.send(true);
                    break;
                }
            }
        });

        let bridge_in_flight_sem = Arc::new(Semaphore::new(
            params.config.max_in_flight_requests_per_bridge,
        ));
        let in_flight_cancels: Arc<Mutex<HashMap<u64, watch::Sender<bool>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut tool_tasks = tokio::task::JoinSet::new();

        let mut last_request_seq: u64 = 0;
        let mut control_window_start = Instant::now();
        let mut control_count: usize = 0;

        let mut final_revoke_reason: Option<BridgeRevokeReason> = None;

        loop {
            let idle_timeout = params.config.runtime_read_idle_timeout;
            let recv_res = tokio::select! {
                biased;
                reason = wait_revoked(&mut params.revoke_rx) => {
                    final_revoke_reason = Some(reason);
                    break;
                }
                _ = wait_true(&mut slow_rx) => {
                    final_revoke_reason = Some(BridgeRevokeReason::SlowConsumer);
                    break;
                }
                Some(_) = tool_tasks.join_next(), if !tool_tasks.is_empty() => continue,
                res = tokio::time::timeout(idle_timeout, socket.recv_packet()) => res,
            };

            let (mut data, cred) = match recv_res {
                Ok(Ok(RecvOutcome::Packet { data, cred })) => (data, cred),
                Ok(Ok(RecvOutcome::Eof)) => break,
                Ok(Ok(RecvOutcome::Truncated)) | Ok(Ok(RecvOutcome::ProtocolError)) => {
                    final_revoke_reason = Some(BridgeRevokeReason::ProtocolViolation);
                    break;
                }
                Ok(Err(_)) => break,
                Err(_idle_elapsed) => {
                    final_revoke_reason = Some(BridgeRevokeReason::IdleTimeout);
                    break;
                }
            };

            // Verify peer SCM_CREDENTIALS on every runtime frame too.
            if cred.uid != host_euid
                || cred.gid != host_egid
                || (cred.pid as u32) != params.grant.expected_pid
            {
                wipe_bytes(&mut data);
                final_revoke_reason = Some(BridgeRevokeReason::SecurityViolation);
                break;
            }

            let stats = match validate_json_limits_before_parse(&data, &IPC_INVOKE_TOOL_LIMITS) {
                Ok(s) => s,
                Err(_) => {
                    wipe_bytes(&mut data);
                    final_revoke_reason = Some(BridgeRevokeReason::ProtocolViolation);
                    break;
                }
            };

            let req = match serde_json::from_slice::<BridgeIpcRequest>(&data) {
                Ok(r) => r,
                Err(_) => {
                    wipe_bytes(&mut data);
                    final_revoke_reason = Some(BridgeRevokeReason::ProtocolViolation);
                    break;
                }
            };

            // Runtime Hello replay detection (§3.3(4), T06).
            if let BridgeIpcRequest::Hello { mut capability, .. } = req {
                wipe_bytes(&mut data);
                let digest = capability_digest(capability.as_bytes());
                unsafe { wipe_bytes(capability.as_bytes_mut()) };
                if constant_time_capability_eq(&digest, &params.grant.capability_hash) {
                    params.grant.phase.store(PHASE_REVOKING, Ordering::Release);
                    final_revoke_reason = Some(BridgeRevokeReason::SecurityViolation);
                } else {
                    final_revoke_reason = Some(BridgeRevokeReason::ProtocolViolation);
                }
                break;
            }

            if validate_ipc_request_invariants(&req, data.len(), &stats, last_request_seq).is_err()
            {
                final_revoke_reason = Some(BridgeRevokeReason::ProtocolViolation);
                break;
            }

            match req {
                BridgeIpcRequest::Ping { seq } => {
                    if control_window_start.elapsed() >= Duration::from_secs(1) {
                        control_window_start = Instant::now();
                        control_count = 0;
                    }
                    control_count += 1;
                    if control_count > params.config.max_control_frames_per_sec {
                        final_revoke_reason = Some(BridgeRevokeReason::ProtocolViolation);
                        break;
                    }
                    if enqueue_response(
                        &write_tx,
                        BridgeIpcResponse::Pong { seq },
                        params.config.write_queue_timeout,
                    )
                    .await
                    .is_err()
                    {
                        final_revoke_reason = Some(BridgeRevokeReason::SlowConsumer);
                        break;
                    }
                }
                BridgeIpcRequest::Close { reason: _ } => {
                    break;
                }
                BridgeIpcRequest::CancelRequest { target_request_seq } => {
                    let cancels = in_flight_cancels.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(tx) = cancels.get(&target_request_seq) {
                        let _ = tx.send(true);
                    }
                }
                BridgeIpcRequest::InvokeTool {
                    request_seq,
                    mcp_request_id: _,
                    tool_name,
                    arguments,
                } => {
                    last_request_seq = request_seq;

                    let bridge_permit = match Arc::clone(&bridge_in_flight_sem).try_acquire_owned()
                    {
                        Ok(p) => p,
                        Err(_) => {
                            let resp = sanitize_tool_outcome(
                                request_seq,
                                BridgeToolOutcome::Err(BridgeToolErrorCode::LimitExceeded),
                            );
                            if enqueue_response(&write_tx, resp, params.config.write_queue_timeout)
                                .await
                                .is_err()
                            {
                                final_revoke_reason = Some(BridgeRevokeReason::SlowConsumer);
                                break;
                            }
                            continue;
                        }
                    };
                    let host_permit = match Arc::clone(&params.host_in_flight_sem)
                        .try_acquire_owned()
                    {
                        Ok(p) => p,
                        Err(_) => {
                            drop(bridge_permit);
                            let resp = sanitize_tool_outcome(
                                request_seq,
                                BridgeToolOutcome::Err(BridgeToolErrorCode::LimitExceeded),
                            );
                            if enqueue_response(&write_tx, resp, params.config.write_queue_timeout)
                                .await
                                .is_err()
                            {
                                final_revoke_reason = Some(BridgeRevokeReason::SlowConsumer);
                                break;
                            }
                            continue;
                        }
                    };

                    let (cancel_tx, cancel_rx) = watch::channel(false);
                    in_flight_cancels
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(request_seq, cancel_tx);

                    let handler = Arc::clone(&params.handler);
                    // Host-authoritative immutable context: NEVER derived from `arguments`.
                    let ctx = params.grant.context.clone();
                    let wtx = write_tx.clone();
                    let req_timeout = params.config.request_timeout;
                    let wq_timeout = params.config.write_queue_timeout;
                    let cancels_map = Arc::clone(&in_flight_cancels);
                    let task_slow_tx = slow_tx.clone();

                    tool_tasks.spawn(async move {
                        let _bp = bridge_permit;
                        let _hp = host_permit;
                        let outcome = match tokio::time::timeout(
                            req_timeout,
                            handler.invoke(&ctx, &tool_name, arguments, cancel_rx),
                        )
                        .await
                        {
                            Ok(o) => o,
                            Err(_) => BridgeToolOutcome::Err(BridgeToolErrorCode::Timeout),
                        };
                        cancels_map
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&request_seq);
                        let resp = sanitize_tool_outcome(request_seq, outcome);
                        if enqueue_response(&wtx, resp, wq_timeout).await.is_err() {
                            let _ = task_slow_tx.send(true);
                        }
                    });
                }
                BridgeIpcRequest::Hello { .. } => unreachable!(),
            }
        }

        // Cancel all in-flight tool tasks on session exit.
        {
            let cancels = in_flight_cancels.lock().unwrap_or_else(|p| p.into_inner());
            for tx in cancels.values() {
                let _ = tx.send(true);
            }
        }
        tool_tasks.abort_all();
        while tool_tasks.join_next().await.is_some() {}

        drop(write_tx);
        writer_task.abort();
        let _ = writer_task.await;

        if let Some(reason) = final_revoke_reason {
            let _ = send_response_bounded(
                &socket,
                &BridgeIpcResponse::Revoked { reason },
                BEST_EFFORT_CLOSE_TIMEOUT,
            )
            .await;
        }
        drop(socket);

        // Close grant and ensure process teardown if session ended autonomously.
        let prev = params.grant.phase.swap(PHASE_CLOSED, Ordering::AcqRel);
        if prev != PHASE_CLOSED {
            params
                .grant
                .process
                .emergency_teardown_with(&LinuxReaperBackend);
            params.grant.release_active_quota(&params.quotas);
            let mut map = params.grants_map.lock().unwrap_or_else(|p| p.into_inner());
            map.remove(&params.grant.context.bridge_id);
        }
    }

    async fn cleanup_session_exit(params: &HostSessionParams, revoke: Option<BridgeRevokeReason>) {
        if let Some(reason) = revoke {
            let _ = send_response_bounded(
                &params.socket,
                &BridgeIpcResponse::Revoked { reason },
                BEST_EFFORT_CLOSE_TIMEOUT,
            )
            .await;
        }
        let prev = params.grant.phase.swap(PHASE_CLOSED, Ordering::AcqRel);
        if prev != PHASE_CLOSED {
            params
                .grant
                .process
                .emergency_teardown_with(&LinuxReaperBackend);
            params.grant.release_active_quota(&params.quotas);
            let mut map = params.grants_map.lock().unwrap_or_else(|p| p.into_inner());
            map.remove(&params.grant.context.bridge_id);
        }
    }

    async fn enqueue_response(
        tx: &tokio::sync::mpsc::Sender<BridgeIpcResponse>,
        resp: BridgeIpcResponse,
        queue_timeout: Duration,
    ) -> Result<(), ()> {
        tokio::time::timeout(queue_timeout, tx.send(resp))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())
    }

    async fn wait_revoked(
        rx: &mut watch::Receiver<Option<BridgeRevokeReason>>,
    ) -> BridgeRevokeReason {
        loop {
            if let Some(reason) = *rx.borrow() {
                return reason;
            }
            if rx.changed().await.is_err() {
                return BridgeRevokeReason::DaemonShutdown;
            }
        }
    }

    async fn wait_true(rx: &mut watch::Receiver<bool>) {
        loop {
            if *rx.borrow() {
                return;
            }
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    // --- Child Process (`clowder-daemon mcp-bridge --ipc-fd 3 --bootstrap-fd 4`) ---

    /// Async non-blocking reader over Linux FD 0 when stdin is a pipe/socket,
    /// allowing instant cancellation on SIGTERM / Revoked / IPC EOF without
    /// waiting on a stuck blocking thread.
    struct AsyncFdStdin {
        fd: AsyncFd<OwnedFd>,
    }

    impl AsyncRead for AsyncFdStdin {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            loop {
                let mut guard = match self.fd.poll_read_ready(cx) {
                    std::task::Poll::Ready(Ok(g)) => g,
                    std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Err(e)),
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                };
                match guard.try_io(|inner| {
                    let unfilled = buf.initialize_unfilled();
                    // SAFETY: Reading into initialized slice of `buf`.
                    let rc = unsafe {
                        libc::read(
                            inner.as_raw_fd(),
                            unfilled.as_mut_ptr().cast(),
                            unfilled.len(),
                        )
                    };
                    if rc < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(rc as usize)
                    }
                }) {
                    Ok(Ok(n)) => {
                        buf.advance(n);
                        return std::task::Poll::Ready(Ok(()));
                    }
                    Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Ok(Err(e)) => return std::task::Poll::Ready(Err(e)),
                    Err(_would_block) => continue,
                }
            }
        }
    }

    fn validate_child_ipc_fd(ipc_fd: RawFd, expected_parent_pid: u32) -> Result<(), BridgeError> {
        let st = fstat_raw(ipc_fd).map_err(|_| BridgeError::HandshakeFailed)?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
            return Err(BridgeError::HandshakeFailed);
        }
        let mut domain: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                ipc_fd,
                libc::SOL_SOCKET,
                libc::SO_DOMAIN,
                (&mut domain as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        if rc != 0 || domain != libc::AF_UNIX {
            return Err(BridgeError::HandshakeFailed);
        }

        let mut sock_type: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                ipc_fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&mut sock_type as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        if rc != 0 || sock_type != libc::SOCK_SEQPACKET {
            return Err(BridgeError::HandshakeFailed);
        }

        let mut peer_cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut cred_len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                ipc_fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut peer_cred as *mut libc::ucred).cast(),
                &mut cred_len,
            )
        };
        // SAFETY: `geteuid` and `getegid` have no preconditions.
        let euid = unsafe { libc::geteuid() };
        let egid = unsafe { libc::getegid() };
        if rc != 0
            || peer_cred.uid != euid
            || peer_cred.gid != egid
            || (peer_cred.pid as u32) != expected_parent_pid
        {
            return Err(BridgeError::HandshakeFailed);
        }

        set_nonblocking(ipc_fd)?;
        enable_passcred(ipc_fd)?;
        Ok(())
    }

    pub fn run_bridge_cli(ipc_fd: u32, bootstrap_fd: u32) -> ExitCode {
        if ipc_fd != FIXED_BRIDGE_IPC_FD || bootstrap_fd != FIXED_BRIDGE_BOOTSTRAP_FD {
            return ExitCode::from(1);
        }

        // Stage 1: synchronous FD audit before anything else (closes scan_dir_fd & checks EBADF on ALL paths).
        if audit_startup_fds_with(&LinuxFdAuditSyscalls, ipc_fd, bootstrap_fd).is_err() {
            return ExitCode::from(1);
        }
        // Proven: FD table is strictly {0, 1, 2, 3, 4}.

        // Stage 2: synchronous bootstrap read on FD 4 (S_ISFIFO) + immediate close(4).
        let boot_fd = FIXED_BRIDGE_BOOTSTRAP_FD as RawFd;
        let boot_st = match fstat_raw(boot_fd) {
            Ok(st) => st,
            Err(_) => {
                unsafe {
                    let _ = libc::close(boot_fd);
                }
                return ExitCode::from(1);
            }
        };
        if (boot_st.st_mode & libc::S_IFMT) != libc::S_IFIFO {
            unsafe {
                let _ = libc::close(boot_fd);
            }
            return ExitCode::from(1);
        }
        let mut raw_bootstrap = match read_all_bounded_fd(boot_fd, MAX_BOOTSTRAP_BYTES) {
            Ok(b) => b,
            Err(_) => {
                unsafe {
                    let _ = libc::close(boot_fd);
                }
                return ExitCode::from(1);
            }
        };
        // Unconditionally close FD 4 and fail closed if `close(4)` fails.
        // SAFETY: FD 4 is exclusively owned by this process and not wrapped in OwnedFd.
        let close_rc = unsafe { libc::close(boot_fd) };
        if close_rc != 0 {
            wipe_bytes(&mut raw_bootstrap);
            return ExitCode::from(1);
        }
        let bootstrap = match parse_bootstrap_payload(&raw_bootstrap) {
            Ok(p) => {
                wipe_bytes(&mut raw_bootstrap);
                p
            }
            Err(_) => {
                wipe_bytes(&mut raw_bootstrap);
                return ExitCode::from(1);
            }
        };
        // Proven: FD table is strictly {0, 1, 2, 3}.

        // Stage 3: synchronous validation of FD 3 (S_ISSOCK, AF_UNIX, SOCK_SEQPACKET, SO_PEERCRED).
        // SAFETY: `getppid` has no preconditions.
        let expected_parent_pid = unsafe { libc::getppid() } as u32;
        if expected_parent_pid <= 1 {
            return ExitCode::from(1);
        }
        let raw_ipc_fd = FIXED_BRIDGE_IPC_FD as RawFd;
        if validate_child_ipc_fd(raw_ipc_fd, expected_parent_pid).is_err() {
            return ExitCode::from(1);
        }
        // SAFETY: FD 3 is verified valid and exclusively owned from here on.
        let owned_ipc_fd = unsafe { OwnedFd::from_raw_fd(raw_ipc_fd) };

        // Stage 4: start single-threaded Tokio runtime ONLY after Stages 1–3 pass.
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(_) => return ExitCode::from(1),
        };

        let code = runtime.block_on(run_bridge_child_async(
            owned_ipc_fd,
            bootstrap,
            expected_parent_pid,
        ));
        runtime.shutdown_timeout(Duration::from_millis(50));
        ExitCode::from(code)
    }

    async fn run_bridge_child_async(
        ipc_fd: OwnedFd,
        mut bootstrap: ParsedBootstrap,
        expected_parent_pid: u32,
    ) -> u8 {
        let Ok(socket) = SeqpacketSocket::from_owned_fd(ipc_fd) else {
            return 1;
        };

        // SAFETY: `geteuid` and `getegid` have no preconditions.
        let euid = unsafe { libc::geteuid() };
        let egid = unsafe { libc::getegid() };

        // Send Hello frame and wipe local plaintext capability immediately.
        let hello = BridgeIpcRequest::Hello {
            ipc_protocol_version: BRIDGE_IPC_PROTOCOL_VERSION,
            bridge_id: bootstrap.bridge_id.clone(),
            parent_session_id: bootstrap.parent_session_id.clone(),
            environment_id: bootstrap.environment_id.clone(),
            connection_generation: bootstrap.connection_generation,
            capability: std::mem::take(&mut bootstrap.capability),
        };
        let Ok(mut hello_bytes) = serde_json::to_vec(&hello) else {
            return 1;
        };
        // Best-effort wipe of the Hello struct capability string.
        if let BridgeIpcRequest::Hello { mut capability, .. } = hello {
            unsafe { wipe_bytes(capability.as_bytes_mut()) };
        }
        let send_res =
            tokio::time::timeout(IPC_HANDSHAKE_TIMEOUT, socket.send_packet(&hello_bytes)).await;
        wipe_bytes(&mut hello_bytes);
        if !matches!(send_res, Ok(Ok(()))) {
            return 1;
        }

        // Wait for HelloAck and verify SCM_CREDENTIALS + pre-parse scanner + invariants.
        let ack_pkt = match tokio::time::timeout(IPC_HANDSHAKE_TIMEOUT, socket.recv_packet()).await
        {
            Ok(Ok(RecvOutcome::Packet { data, cred })) => (data, cred),
            _ => return 1,
        };
        let (ack_bytes, ack_cred) = ack_pkt;
        if ack_cred.uid != euid
            || ack_cred.gid != egid
            || (ack_cred.pid as u32) != expected_parent_pid
        {
            return 1;
        }
        if validate_json_limits_before_parse(&ack_bytes, &IPC_HELLO_ACK_LIMITS).is_err() {
            return 1;
        }
        let Ok(ack_resp) = serde_json::from_slice::<BridgeIpcResponse>(&ack_bytes) else {
            return 1;
        };
        if validate_hello_ack_invariants(&ack_resp).is_err() {
            return 1;
        }
        let BridgeIpcResponse::HelloAck {
            ok: true, tools, ..
        } = ack_resp
        else {
            return 1;
        };

        // Check if FD 0 is a pipe or socket for non-blocking AsyncFd reading (instant cancel on SIGTERM/Revoked).
        let stdin_is_async_pollable = fstat_raw(0)
            .map(|st| matches!(st.st_mode & libc::S_IFMT, libc::S_IFIFO | libc::S_IFSOCK))
            .unwrap_or(false);

        if stdin_is_async_pollable && set_nonblocking(0).is_ok() {
            // SAFETY: Taking ownership of FD 0 for the remainder of this child's lifetime.
            let owned_stdin = unsafe { OwnedFd::from_raw_fd(0) };
            // SAFETY: `owned_stdin` is an exclusively owned `OwnedFd` moved into `AsyncFd`.
            if let Ok(afd) = unsafe { AsyncFd::register(owned_stdin) } {
                let mut reader = tokio::io::BufReader::new(AsyncFdStdin { fd: afd });
                return run_mcp_stdio_loop(
                    &socket,
                    &tools,
                    expected_parent_pid,
                    euid,
                    egid,
                    &mut reader,
                )
                .await;
            }
        }

        // Fallback for non-epollable stdin (e.g. regular file or `/dev/null`).
        let mut reader = tokio::io::BufReader::new(ChannelStdin::spawn());
        run_mcp_stdio_loop(
            &socket,
            &tools,
            expected_parent_pid,
            euid,
            egid,
            &mut reader,
        )
        .await
    }

    struct ChannelStdin {
        rx: tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>,
        pending: Vec<u8>,
        offset: usize,
    }

    impl ChannelStdin {
        fn spawn() -> Self {
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            let _ = std::thread::Builder::new()
                .name("bridge-stdin-reader".to_owned())
                .spawn(move || {
                    use std::io::Read;
                    let mut stdin = std::io::stdin().lock();
                    let mut buf = [0u8; 4_096];
                    loop {
                        match stdin.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                if tx.blocking_send(Ok(buf[..n].to_vec())).is_err() {
                                    break;
                                }
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) => {
                                let _ = tx.blocking_send(Err(e));
                                break;
                            }
                        }
                    }
                });
            Self {
                rx,
                pending: Vec::new(),
                offset: 0,
            }
        }
    }

    impl AsyncRead for ChannelStdin {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            if self.offset < self.pending.len() {
                let avail = &self.pending[self.offset..];
                let n = avail.len().min(buf.remaining());
                buf.put_slice(&avail[..n]);
                self.offset += n;
                if self.offset >= self.pending.len() {
                    self.pending.clear();
                    self.offset = 0;
                }
                return std::task::Poll::Ready(Ok(()));
            }
            match self.rx.poll_recv(cx) {
                std::task::Poll::Pending => std::task::Poll::Pending,
                std::task::Poll::Ready(None) => std::task::Poll::Ready(Ok(())),
                std::task::Poll::Ready(Some(Err(e))) => std::task::Poll::Ready(Err(e)),
                std::task::Poll::Ready(Some(Ok(chunk))) => {
                    let n = chunk.len().min(buf.remaining());
                    buf.put_slice(&chunk[..n]);
                    if n < chunk.len() {
                        self.pending = chunk;
                        self.offset = n;
                    }
                    std::task::Poll::Ready(Ok(()))
                }
            }
        }
    }

    async fn send_child_close_best_effort(socket: &SeqpacketSocket, reason: BridgeCloseReason) {
        let req = BridgeIpcRequest::Close { reason };
        if let Ok(bytes) = serde_json::to_vec(&req) {
            let _ =
                tokio::time::timeout(BEST_EFFORT_CLOSE_TIMEOUT, socket.send_packet(&bytes)).await;
        }
    }

    fn write_stdout_line(line: &str) -> io::Result<()> {
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(line.as_bytes())?;
        stdout.write_all(b"\n")?;
        stdout.flush()
    }

    async fn run_mcp_stdio_loop<R: AsyncBufRead + Unpin>(
        socket: &SeqpacketSocket,
        tools: &[BridgeToolSpec],
        expected_parent_pid: u32,
        euid: u32,
        egid: u32,
        stdin_reader: &mut R,
    ) -> u8 {
        let mut line_buf = Vec::with_capacity(4_096);
        let mut malformed_count: usize = 0;
        let mut next_request_seq: u64 = 1;
        let mut next_ping_seq: u64 = 1;
        let mut in_flight: HashMap<u64, McpRequestId> = HashMap::new();
        let mut mcp_id_to_seq: HashMap<McpRequestId, u64> = HashMap::new();

        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + BRIDGE_HEARTBEAT_INTERVAL,
            BRIDGE_HEARTBEAT_INTERVAL,
        );
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_ipc_rx = Instant::now();

        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        let mut sigint =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();

        let wait_term = async {
            if let Some(ref mut s) = sigterm {
                s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let wait_int = async {
            if let Some(ref mut s) = sigint {
                s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(wait_term);
        tokio::pin!(wait_int);

        loop {
            tokio::select! {
                biased;
                _ = &mut wait_term => {
                    send_child_close_best_effort(socket, BridgeCloseReason::Signal).await;
                    return 0;
                }
                _ = &mut wait_int => {
                    send_child_close_best_effort(socket, BridgeCloseReason::Signal).await;
                    return 0;
                }
                _ = heartbeat.tick() => {
                    if last_ipc_rx.elapsed() >= BRIDGE_LIVENESS_TIMEOUT {
                        send_child_close_best_effort(socket, BridgeCloseReason::HeartbeatTimeout).await;
                        return 1;
                    }
                    let ping = BridgeIpcRequest::Ping { seq: next_ping_seq };
                    next_ping_seq = next_ping_seq.saturating_add(1);
                    if let Ok(bytes) = serde_json::to_vec(&ping)
                        && tokio::time::timeout(IPC_WRITE_TIMEOUT, socket.send_packet(&bytes))
                            .await
                            .is_err()
                    {
                        return 1;
                    }
                }
                ipc_res = socket.recv_packet() => {
                    let (data, cred) = match ipc_res {
                        Ok(RecvOutcome::Packet { data, cred }) => (data, cred),
                        _ => return 1,
                    };
                    if cred.uid != euid
                        || cred.gid != egid
                        || (cred.pid as u32) != expected_parent_pid
                    {
                        return 1;
                    }
                    let Ok(stats) = validate_json_limits_before_parse(&data, &IPC_TOOL_RESULT_LIMITS)
                    else {
                        return 1;
                    };
                    let Ok(resp) = serde_json::from_slice::<BridgeIpcResponse>(&data) else {
                        return 1;
                    };
                    if validate_ipc_response_invariants(&resp, data.len(), &stats).is_err() {
                        return 1;
                    }
                    last_ipc_rx = Instant::now();
                    match resp {
                        BridgeIpcResponse::Pong { .. } => {}
                        BridgeIpcResponse::Revoked { .. } => {
                            return 1;
                        }
                        BridgeIpcResponse::ToolResult {
                            request_seq,
                            ok,
                            payload,
                            error_code,
                            error_message,
                        } => {
                            let Some(mcp_id) = in_flight.remove(&request_seq) else {
                                return 1;
                            };
                            mcp_id_to_seq.remove(&mcp_id);
                            let text = if ok {
                                match serde_json::to_string(&payload) {
                                    Ok(s) => s,
                                    Err(_) => return 1,
                                }
                            } else {
                                let code_str = error_code
                                    .map(BridgeToolErrorCode::as_str)
                                    .unwrap_or("execution_failed");
                                let msg = error_message.as_deref().unwrap_or("tool execution failed");
                                json!({ "error": code_str, "message": msg }).to_string()
                            };
                            let mcp_resp = json!({
                                "jsonrpc": "2.0",
                                "id": mcp_id,
                                "result": {
                                    "content": [{ "type": "text", "text": text }],
                                    "isError": !ok,
                                }
                            });
                            if write_stdout_line(&mcp_resp.to_string()).is_err() {
                                return 1;
                            }
                        }
                        BridgeIpcResponse::HelloAck { .. } => return 1,
                    }
                }
                stdio_res = read_bounded_stdio_line(stdin_reader, &mut line_buf) => {
                    match stdio_res {
                        Ok(BoundedStdioLine::Eof) => {
                            send_child_close_best_effort(socket, BridgeCloseReason::StdinEof).await;
                            return 0;
                        }
                        Ok(BoundedStdioLine::TooLong) => {
                            let _ = write_stdout_line(
                                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"request too large"}}"#,
                            );
                            send_child_close_best_effort(socket, BridgeCloseReason::ProtocolError).await;
                            return 1;
                        }
                        Err(_) => {
                            send_child_close_best_effort(socket, BridgeCloseReason::ProtocolError).await;
                            return 1;
                        }
                        Ok(BoundedStdioLine::Line(line)) => {
                            if validate_json_limits_before_parse(&line, &STDIO_MCP_LIMITS).is_err() {
                                let _ = write_stdout_line(
                                    r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request"}}"#,
                                );
                                malformed_count += 1;
                                if malformed_count >= MAX_STDIO_MALFORMED_LINES {
                                    send_child_close_best_effort(socket, BridgeCloseReason::ProtocolError).await;
                                    return 1;
                                }
                                continue;
                            }
                            let Ok(val) = serde_json::from_slice::<Value>(&line) else {
                                let _ = write_stdout_line(
                                    r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request"}}"#,
                                );
                                malformed_count += 1;
                                if malformed_count >= MAX_STDIO_MALFORMED_LINES {
                                    send_child_close_best_effort(socket, BridgeCloseReason::ProtocolError).await;
                                    return 1;
                                }
                                continue;
                            };

                            let Some(obj) = val.as_object() else {
                                let _ = write_stdout_line(
                                    r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request"}}"#,
                                );
                                malformed_count += 1;
                                if malformed_count >= MAX_STDIO_MALFORMED_LINES {
                                    send_child_close_best_effort(socket, BridgeCloseReason::ProtocolError).await;
                                    return 1;
                                }
                                continue;
                            };

                            let jsonrpc_ok = obj
                                .get("jsonrpc")
                                .and_then(Value::as_str)
                                == Some("2.0");
                            let method = obj.get("method").and_then(Value::as_str);
                            let parsed_id: Result<Option<McpRequestId>, ()> = match obj.get("id") {
                                None => Ok(None),
                                Some(Value::String(s)) => Ok(Some(McpRequestId::String(s.clone()))),
                                Some(Value::Number(n)) => n
                                    .as_i64()
                                    .map(|i| Some(McpRequestId::Int(i)))
                                    .ok_or(()),
                                Some(_) => Err(()),
                            };

                            let (Some(method), Ok(id)) = (method, parsed_id) else {
                                let _ = write_stdout_line(
                                    r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request"}}"#,
                                );
                                malformed_count += 1;
                                if malformed_count >= MAX_STDIO_MALFORMED_LINES {
                                    send_child_close_best_effort(socket, BridgeCloseReason::ProtocolError).await;
                                    return 1;
                                }
                                continue;
                            };
                            if !jsonrpc_ok {
                                let _ = write_stdout_line(
                                    r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request"}}"#,
                                );
                                malformed_count += 1;
                                if malformed_count >= MAX_STDIO_MALFORMED_LINES {
                                    send_child_close_best_effort(socket, BridgeCloseReason::ProtocolError).await;
                                    return 1;
                                }
                                continue;
                            }

                            let params = obj.get("params");
                            match method {
                                "initialize" => {
                                    let Some(req_id) = id else { continue };
                                    let proto = params
                                        .and_then(Value::as_object)
                                        .and_then(|p| p.get("protocolVersion"))
                                        .and_then(Value::as_str);
                                    let chosen = match proto {
                                        Some("2024-11-05") => "2024-11-05",
                                        Some("2025-03-26") => "2025-03-26",
                                        None => "2024-11-05",
                                        Some(_) => {
                                            let err = json!({
                                                "jsonrpc": "2.0",
                                                "id": req_id,
                                                "error": { "code": -32602, "message": "unsupported protocol version" }
                                            });
                                            if write_stdout_line(&err.to_string()).is_err() {
                                                return 1;
                                            }
                                            continue;
                                        }
                                    };
                                    let resp = json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "protocolVersion": chosen,
                                            "capabilities": { "tools": { "listChanged": false } },
                                            "serverInfo": {
                                                "name": "clowder-mcp-bridge",
                                                "version": env!("CARGO_PKG_VERSION"),
                                            }
                                        }
                                    });
                                    if write_stdout_line(&resp.to_string()).is_err() {
                                        return 1;
                                    }
                                }
                                "notifications/initialized" => {}
                                "ping" => {
                                    let Some(req_id) = id else { continue };
                                    let resp = json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {}
                                    });
                                    if write_stdout_line(&resp.to_string()).is_err() {
                                        return 1;
                                    }
                                }
                                "tools/list" => {
                                    let Some(req_id) = id else { continue };
                                    let tools_json: Vec<Value> = tools
                                        .iter()
                                        .map(|t| {
                                            json!({
                                                "name": t.name,
                                                "description": t.description,
                                                "inputSchema": t.input_schema,
                                            })
                                        })
                                        .collect();
                                    let resp = json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": { "tools": tools_json }
                                    });
                                    if write_stdout_line(&resp.to_string()).is_err() {
                                        return 1;
                                    }
                                }
                                "tools/call" => {
                                    let Some(req_id) = id else {
                                        malformed_count += 1;
                                        if malformed_count >= MAX_STDIO_MALFORMED_LINES {
                                            send_child_close_best_effort(socket, BridgeCloseReason::ProtocolError).await;
                                            return 1;
                                        }
                                        continue;
                                    };
                                    let Some(pobj) = params.and_then(Value::as_object) else {
                                        let err = json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "error": { "code": -32602, "message": "invalid params" }
                                        });
                                        if write_stdout_line(&err.to_string()).is_err() {
                                            return 1;
                                        }
                                        continue;
                                    };
                                    let Some(tool_name) = pobj.get("name").and_then(Value::as_str) else {
                                        let err = json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "error": { "code": -32602, "message": "invalid params" }
                                        });
                                        if write_stdout_line(&err.to_string()).is_err() {
                                            return 1;
                                        }
                                        continue;
                                    };
                                    let arguments = match pobj.get("arguments") {
                                        None => Value::Object(serde_json::Map::new()),
                                        Some(v) if v.is_object() => v.clone(),
                                        Some(_) => {
                                            let err = json!({
                                                "jsonrpc": "2.0",
                                                "id": req_id,
                                                "error": { "code": -32602, "message": "invalid params" }
                                            });
                                            if write_stdout_line(&err.to_string()).is_err() {
                                                return 1;
                                            }
                                            continue;
                                        }
                                    };
                                    if !tools.iter().any(|t| t.name == tool_name) {
                                        let resp = json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "result": {
                                                "content": [{ "type": "text", "text": r#"{"error":"tool_unavailable"}"# }],
                                                "isError": true,
                                            }
                                        });
                                        if write_stdout_line(&resp.to_string()).is_err() {
                                            return 1;
                                        }
                                        continue;
                                    }

                                    let seq = next_request_seq;
                                    next_request_seq = next_request_seq.saturating_add(1);
                                    in_flight.insert(seq, req_id.clone());
                                    mcp_id_to_seq.insert(req_id.clone(), seq);

                                    let ipc_req = BridgeIpcRequest::InvokeTool {
                                        request_seq: seq,
                                        mcp_request_id: req_id,
                                        tool_name: tool_name.to_owned(),
                                        arguments,
                                    };
                                    let Ok(bytes) = serde_json::to_vec(&ipc_req) else {
                                        return 1;
                                    };
                                    if !matches!(
                                        tokio::time::timeout(IPC_WRITE_TIMEOUT, socket.send_packet(&bytes)).await,
                                        Ok(Ok(()))
                                    ) {
                                        return 1;
                                    }
                                }
                                "notifications/cancelled" => {
                                    if let Some(pobj) = params.and_then(Value::as_object)
                                        && let Some(raw_rid) = pobj.get("requestId")
                                    {
                                        let rid = match raw_rid {
                                            Value::String(s) => Some(McpRequestId::String(s.clone())),
                                            Value::Number(n) => n.as_i64().map(McpRequestId::Int),
                                            _ => None,
                                        };
                                        if let Some(rid) = rid
                                            && let Some(&target_seq) = mcp_id_to_seq.get(&rid)
                                        {
                                            let cancel = BridgeIpcRequest::CancelRequest {
                                                target_request_seq: target_seq,
                                            };
                                            if let Ok(bytes) = serde_json::to_vec(&cancel) {
                                                let _ = tokio::time::timeout(
                                                    IPC_WRITE_TIMEOUT,
                                                    socket.send_packet(&bytes),
                                                )
                                                .await;
                                            }
                                        }
                                    }
                                }
                                _ => {
                                    if let Some(req_id) = id {
                                        let err = json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "error": { "code": -32601, "message": "method not found" }
                                        });
                                        if write_stdout_line(&err.to_string()).is_err() {
                                            return 1;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Non-Linux fail-closed stubs (compile cleanly with zero unused warnings, §2.3)
// ---------------------------------------------------------------------------

#[cfg(not(target_os = "linux"))]
mod non_linux_impl {
    use super::*;

    pub struct LockedBinary;

    impl LockedBinary {
        pub fn lock(_path: &Path) -> Result<Self, BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }

        pub fn current_exe() -> Result<Self, BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }

        pub fn dev_ino(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    #[derive(Debug)]
    pub struct PinnedRuntimeDir;

    impl PinnedRuntimeDir {
        pub fn open_existing(_path: &Path) -> Result<Self, BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }

        pub fn open_or_create_0700(_path: &Path) -> Result<Self, BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }

        pub fn safe_unlinkat(
            &self,
            _name: &str,
            _expected_dev_ino: (u64, u64),
        ) -> Result<SafeUnlinkOutcome, BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }
    }

    pub struct BridgeRuntimeInstance;

    impl BridgeRuntimeInstance {
        pub fn acquire(
            _runtime_dir: Option<&Path>,
            _state_dir: Option<&Path>,
            _environment_id: &str,
            _locked_exe: &LockedBinary,
        ) -> Result<Self, BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }

        pub fn acquire_with_residuals(
            _runtime_dir: Option<&Path>,
            _state_dir: Option<&Path>,
            _environment_id: &str,
            _locked_exe: &LockedBinary,
            _residuals: Option<&Mutex<Vec<ResidualProcess>>>,
        ) -> Result<Self, BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }

        pub fn shutdown(&self, _has_residuals: bool) -> Result<(), BridgeError> {
            Ok(())
        }

        pub fn inst_dir_name(&self) -> &str {
            ""
        }

        pub fn owner_identity(&self) -> &ProcessIdentity {
            static STUB_OWNER: std::sync::LazyLock<ProcessIdentity> =
                std::sync::LazyLock::new(|| ProcessIdentity {
                    pid: 0,
                    starttime_ticks: 0,
                    boot_id: String::new(),
                    exe_dev: 0,
                    exe_ino: 0,
                });
            &STUB_OWNER
        }

        pub fn release_locks_nonblocking(&self) {}
    }

    pub struct BridgeRuntimeCleanupWorker;

    impl BridgeRuntimeCleanupWorker {
        pub fn residual_snapshot(&self) -> Vec<ResidualProcess> {
            Vec::new()
        }

        pub fn try_residual_snapshot(&self) -> Vec<ResidualProcess> {
            Vec::new()
        }

        pub fn handoff_residual_metrics(&self) -> HandoffResidualMetrics {
            HandoffResidualMetrics::default()
        }

        pub(super) fn reaper_finished(&self) -> bool {
            true
        }

        pub fn stop_and_join(&mut self) -> RuntimeReaperStopOutcome {
            RuntimeReaperStopOutcome::Joined
        }
    }

    #[derive(Clone)]
    pub struct BridgeRuntimeCleanupHandoff;

    impl BridgeRuntimeCleanupHandoff {
        pub fn spawn_dedicated() -> Result<(Self, BridgeRuntimeCleanupWorker), BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }

        pub fn residual_snapshot(&self) -> Vec<ResidualProcess> {
            Vec::new()
        }

        pub fn try_handoff_shutdown(
            &self,
            _runtime: Arc<BridgeRuntimeInstance>,
            _has_residuals: bool,
        ) -> Result<(), BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }
    }

    pub fn sweep_stale_bridge_runtimes(
        _runtime_dir: Option<&Path>,
        _state_dir: Option<&Path>,
        _environment_id: &str,
        _locked_exe: &LockedBinary,
    ) -> Result<StaleSweepReport, BridgeError> {
        Err(BridgeError::UnsupportedPlatform)
    }

    #[derive(Debug)]
    pub struct BridgeGrantHandle;

    pub struct McpBridgeHost;

    impl McpBridgeHost {
        pub fn new(
            _config: BridgeHostConfig,
            _handler: Arc<dyn BridgeRequestHandler>,
        ) -> Result<Self, BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }

        pub fn runtime_cleanup_handoff(&self) -> BridgeRuntimeCleanupHandoff {
            BridgeRuntimeCleanupHandoff
        }

        pub fn has_pending_work_or_residuals_nonblocking(&self) -> bool {
            false
        }

        pub fn residual_snapshot(&self) -> Vec<ResidualProcess> {
            Vec::new()
        }

        pub fn handoff_residual_metrics(&self) -> HandoffResidualMetrics {
            HandoffResidualMetrics::default()
        }

        pub fn spawn_owned_bridge(
            &self,
            _request: BridgeGrantRequest,
        ) -> Result<BridgeGrantHandle, BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }

        pub async fn revoke_bridge(&self, _bridge_id: &str) -> Result<(), BridgeError> {
            Err(BridgeError::UnsupportedPlatform)
        }

        pub async fn shutdown(&self) -> BridgeShutdownReport {
            BridgeShutdownReport::default()
        }
    }

    pub fn run_bridge_cli(_ipc_fd: u32, _bootstrap_fd: u32) -> ExitCode {
        ExitCode::from(1)
    }
}

#[cfg(target_os = "linux")]
pub use linux_impl::{
    BridgeGrantHandle, BridgeRuntimeCleanupHandoff, BridgeRuntimeCleanupWorker,
    BridgeRuntimeInstance, LockedBinary, McpBridgeHost, OwnedBridgeProcess, PinnedRuntimeDir,
    run_bridge_cli, sweep_stale_bridge_runtimes,
};

#[cfg(not(target_os = "linux"))]
pub use non_linux_impl::{
    BridgeGrantHandle, BridgeRuntimeCleanupHandoff, BridgeRuntimeCleanupWorker,
    BridgeRuntimeInstance, LockedBinary, McpBridgeHost, PinnedRuntimeDir, run_bridge_cli,
    sweep_stale_bridge_runtimes,
};

// ---------------------------------------------------------------------------
// Process-wide lingering owner for still-alive dedicated reapers (B1)
// ---------------------------------------------------------------------------

/// A dedicated runtime-cleanup reaper that was still alive when its
/// `BridgeRuntimeCleanupGuard` finished the bounded normal exit, together with
/// the runtime instance whose ledgers were retained on disk. Owned by the
/// process-wide registry below so the production side never loses the thread
/// handle or the residual sinks; `reap_lingering` joins it once it exits.
struct LingeringRuntimeReaper {
    worker: BridgeRuntimeCleanupWorker,
    runtime: Option<Arc<BridgeRuntimeInstance>>,
    inst_dir_name: Option<String>,
}

/// Observable snapshot of one lingering reaper (B1 residual exit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LingeringRuntimeReaperInfo {
    /// Instance directory name of the retained runtime ledger, if any.
    pub inst_dir_name: Option<String>,
    /// The reaper thread has not exited yet (it is still owned, never lost).
    pub reaper_alive: bool,
    /// Residuals recorded so far (best-effort, never blocks on a live reaper).
    pub residuals: Vec<ResidualProcess>,
}

struct LingeringRegistry {
    entries: Vec<LingeringRuntimeReaper>,
    /// Cumulative, deduplicated residuals exported so far. `reap_lingering`
    /// appends everything it observes (reaped now + still-alive snapshots), so a
    /// residual is never lost when another consumer reaped the entry first.
    exported: Vec<ResidualProcess>,
}

static LINGERING_RUNTIME_REAPERS: OnceLock<Mutex<LingeringRegistry>> = OnceLock::new();

fn lingering_registry() -> &'static Mutex<LingeringRegistry> {
    LINGERING_RUNTIME_REAPERS.get_or_init(|| {
        Mutex::new(LingeringRegistry {
            entries: Vec::new(),
            exported: Vec::new(),
        })
    })
}

fn push_unique_residuals(
    out: &mut Vec<ResidualProcess>,
    items: impl IntoIterator<Item = ResidualProcess>,
) {
    for item in items {
        if !out
            .iter()
            .any(|r| r.pid == item.pid && r.reason == item.reason)
        {
            out.push(item);
        }
    }
}

impl BridgeRuntimeCleanupWorker {
    /// Transfers a still-alive worker (and the runtime instance whose ledgers
    /// were retained) to the process-wide lingering owner (B1). The registry's
    /// critical sections only perform in-memory operations and `join()` on
    /// threads that already finished, so this never waits on a live reaper.
    pub fn retain_lingering(worker: Self, runtime: Option<Arc<BridgeRuntimeInstance>>) {
        let inst_dir_name = runtime.as_ref().map(|rt| rt.inst_dir_name().to_owned());
        lingering_registry()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entries
            .push(LingeringRuntimeReaper {
                worker,
                runtime,
                inst_dir_name,
            });
    }

    /// Strictly non-blocking variant for `Drop` paths (B3-1 / B1): `try_lock`
    /// only. Returns `false` (and detaches the worker exactly like the
    /// pre-registry behaviour) if the registry is contended at that instant;
    /// the thread still finishes its handed-off work and exits on its own.
    pub fn retain_lingering_nonblocking(worker: Self) -> bool {
        let entry = LingeringRuntimeReaper {
            worker,
            runtime: None,
            inst_dir_name: None,
        };
        match lingering_registry().try_lock() {
            Ok(mut registry) => {
                registry.entries.push(entry);
                true
            }
            Err(TryLockError::Poisoned(poison)) => {
                poison.into_inner().entries.push(entry);
                true
            }
            Err(TryLockError::WouldBlock) => false,
        }
    }

    /// Joins every lingering reaper that has exited since, drops the runtime
    /// instance it kept alive, and returns the cumulative, deduplicated set of
    /// residuals observed across all lingering reapers (reaped now, reaped by
    /// earlier calls, and best-effort snapshots of still-alive ones), so no
    /// residual is ever lost regardless of which consumer reaped first. Never
    /// blocks on a live thread: alive entries are only inspected via
    /// `try_residual_snapshot`.
    pub fn reap_lingering() -> Vec<ResidualProcess> {
        let mut registry = lingering_registry()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut idx = 0;
        while idx < registry.entries.len() {
            if registry.entries[idx].worker.reaper_finished() {
                let mut entry = registry.entries.swap_remove(idx);
                let _ = entry.worker.stop_and_join();
                push_unique_residuals(&mut registry.exported, entry.worker.residual_snapshot());
                drop(entry.runtime);
            } else {
                let alive_snapshot = registry.entries[idx].worker.try_residual_snapshot();
                push_unique_residuals(&mut registry.exported, alive_snapshot);
                idx += 1;
            }
        }
        registry.exported.clone()
    }

    /// Observable snapshot of every reaper still owned by the process.
    pub fn lingering_snapshot() -> Vec<LingeringRuntimeReaperInfo> {
        lingering_registry()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entries
            .iter()
            .map(|entry| LingeringRuntimeReaperInfo {
                inst_dir_name: entry.inst_dir_name.clone(),
                reaper_alive: !entry.worker.reaper_finished(),
                residuals: entry.worker.try_residual_snapshot(),
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Connection-level runtime cleanup guard (production owner of the dedicated
// `bridge-runtime-reaper`), platform-independent (B1 / B3-1)
// ---------------------------------------------------------------------------

/// Outcome of `BridgeRuntimeCleanupGuard::shutdown_now` (B1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCleanupExitReport {
    /// The dedicated reaper was confirmed stopped and joined within the budget.
    pub reaper_stopped: bool,
    /// Ledger files and the instance directory were retained on disk for the
    /// next startup sweep (any residual, or a reaper not confirmed stopped).
    pub ledger_retained: bool,
    /// Residuals observed at exit: `ReaperHandoffFailed` (bounded join
    /// timeout), `RuntimeCleanupFailed` (ledger cleanup error), or anything
    /// the reaper recorded. Never empty when `!reaper_stopped`.
    pub residuals: Vec<ResidualProcess>,
    /// Capacity / overflow metrics of the dedicated reaper's bounded
    /// lock-free handoff residual table (#204): counters only, never paths
    /// or credentials. Default capacities when no reaper was spawned.
    pub handoff_metrics: HandoffResidualMetrics,
}

/// Owns the connection-level `BridgeRuntimeInstance` plus its dedicated
/// `"bridge-runtime-reaper"` thread for the lifetime of one `run_connect`.
///
/// - Normal exit (`shutdown_now`): strictly ordered and bounded (B1): drop the
///   handoff sender, bounded-stop the reaper FIRST, only then decide ledger
///   retention (a reaper not confirmed stopped may still be using the instance
///   directory, so ledgers are retained), and transfer a still-alive reaper
///   together with the retained runtime instance to the process-wide lingering
///   owner. Nothing is ever detached or lost, nothing is reported completed
///   prematurely, and the caller is never blocked.
/// - Cancellation / `Drop` (B3-1): strictly O(1) non-blocking; hands off
///   `ShutdownRuntime` lock-free and moves the worker to the lingering owner
///   via `try_lock` (falls back to plain detach only under registry contention).
pub struct BridgeRuntimeCleanupGuard {
    runtime: Option<Arc<BridgeRuntimeInstance>>,
    has_residuals: Arc<AtomicBool>,
    handoff: Option<BridgeRuntimeCleanupHandoff>,
    worker: Option<BridgeRuntimeCleanupWorker>,
}

impl BridgeRuntimeCleanupGuard {
    pub fn new(
        runtime: Option<Arc<BridgeRuntimeInstance>>,
        has_residuals: Arc<AtomicBool>,
    ) -> Self {
        let (handoff, worker) = if runtime.is_some() {
            match BridgeRuntimeCleanupHandoff::spawn_dedicated() {
                Ok((handoff, worker)) => (Some(handoff), Some(worker)),
                Err(BridgeError::UnsupportedPlatform) => (None, None),
                Err(error) => {
                    eprintln!(
                        "警告：本地 MCP bridge 运行目录后台清理线程启动失败（{}），异常取消时将保守保留账本供下次启动清扫。",
                        error
                    );
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        Self {
            runtime,
            has_residuals,
            handoff,
            worker,
        }
    }

    /// Explicit non-Drop cleanup on normal `run_connect` exit. Bounded and
    /// ordered (B1):
    ///
    /// 1. Drop the handoff sender so the dedicated reaper can finish queued work
    ///    and observe disconnect.
    /// 2. Bounded-stop the reaper FIRST (`stop_and_join`, <= 750ms). Ledgers are
    ///    not touched while the reaper may still be using the instance directory.
    /// 3. Decide ledger retention only now: any residual flag or a reaper that
    ///    is not confirmed stopped => `shutdown(true)` keeps `owner.json`,
    ///    `instance.lock` and the directory for the next startup sweep.
    /// 4. A still-alive reaper is transferred, together with the retained runtime
    ///    instance, to the process-wide lingering owner (`retain_lingering`):
    ///    the thread handle and residual sinks stay owned by the process, the
    ///    residual is exported in the returned report, and `reap_lingering()`
    ///    joins the thread once it exits. Idempotent (`BridgeRuntimeInstance::
    ///    shutdown` is CAS-guarded), so the reaper's own queued `ShutdownRuntime`
    ///    can never double-clean.
    pub fn shutdown_now(&mut self) -> RuntimeCleanupExitReport {
        drop(self.handoff.take());
        // The worker leaves the guard here: it is either joined (healthy path,
        // nothing left to own) or transferred to the lingering owner below.
        let mut worker = self.worker.take();
        let reaper_stopped = match worker.as_mut() {
            Some(worker) => worker.stop_and_join() == RuntimeReaperStopOutcome::Joined,
            None => true,
        };
        // Healthy path: export whatever the reaper recorded (e.g. a queued
        // handoff that completed during the drain grace); any such residual
        // also forces ledger retention below.
        let mut residuals = match worker.as_ref() {
            Some(joined) if reaper_stopped => joined.residual_snapshot(),
            _ => Vec::new(),
        };
        // Captured while the worker (and its residual sinks) is still owned
        // here, i.e. before a still-alive reaper moves to the lingering owner.
        let handoff_metrics = worker
            .as_ref()
            .map(BridgeRuntimeCleanupWorker::handoff_residual_metrics)
            .unwrap_or_default();
        let mut has_residuals =
            self.has_residuals.load(Ordering::Acquire) || !reaper_stopped || !residuals.is_empty();
        let runtime = self.runtime.take();
        if let Some(rt) = runtime.as_ref()
            && let Err(error) = rt.shutdown(has_residuals)
        {
            has_residuals = true;
            residuals.push(ResidualProcess {
                pid: rt.owner_identity().pid,
                reason: ResidualReason::RuntimeCleanupFailed,
            });
            eprintln!(
                "警告：本地 MCP bridge 运行目录清理未完全完成（{}）。",
                error
            );
        }
        self.has_residuals.store(has_residuals, Ordering::Release);
        let ledger_retained = runtime.is_some() && has_residuals;
        if !reaper_stopped {
            if let Some(worker) = worker.take() {
                push_unique_residuals(&mut residuals, worker.try_residual_snapshot());
                BridgeRuntimeCleanupWorker::retain_lingering(worker, runtime);
            }
            eprintln!(
                "警告：本地 MCP bridge 运行目录后台清理线程未在限定时间内退出，已保留账本供下次启动清扫（残留={}）。",
                residuals.len()
            );
        }
        RuntimeCleanupExitReport {
            reaper_stopped,
            ledger_retained,
            residuals,
            handoff_metrics,
        }
    }
}

impl Drop for BridgeRuntimeCleanupGuard {
    fn drop(&mut self) {
        // Strictly O(1) non-blocking Drop (B3-1): NEVER call synchronous
        // `BridgeRuntimeInstance::shutdown`, unlink/rmdir I/O, Mutex::lock(),
        // thread::join(), or stderr writes inside Drop.
        if let Some(rt) = self.runtime.take() {
            let has_residuals = self.has_residuals.load(Ordering::Acquire);
            if let Some(handoff) = self.handoff.take() {
                if handoff.try_handoff_shutdown(rt, has_residuals).is_err() {
                    self.has_residuals.store(true, Ordering::Release);
                }
                // Drop `handoff` immediately after enqueueing `ShutdownRuntime`
                // so the dedicated reaper sees `Disconnected` after completing
                // cleanup and exits cleanly without leaking a thread.
                drop(handoff);
            } else {
                // Defensive fallback ONLY reachable when OS thread spawn fails
                // (`EAGAIN`/`ENOMEM`) during `BridgeRuntimeCleanupGuard::new()`
                // (or on non-Linux platforms where `runtime` is already `None`).
                // Normal Linux production always attaches a dedicated handoff.
                self.has_residuals.store(true, Ordering::Release);
                rt.release_locks_nonblocking();
            }
        } else {
            drop(self.handoff.take());
        }
        // Keep the still-owned worker owned by the process (B1) without
        // joining: `try_lock` only; under registry contention this falls back
        // to the plain detach, after which the reaper still finishes its
        // handed-off `ShutdownRuntime` and exits on its own.
        if let Some(worker) = self.worker.take() {
            let _ = BridgeRuntimeCleanupWorker::retain_lingering_nonblocking(worker);
        }
    }
}

// ---------------------------------------------------------------------------
// Comprehensive #[cfg(test)] unit tests (zero production escape hatches)
// ---------------------------------------------------------------------------

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod tests {
    use super::linux_impl::*;
    use super::*;
    use std::collections::VecDeque;
    use std::ffi::CStr;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::{ChildStdin, ChildStdout};
    use std::sync::atomic::AtomicUsize;

    /// Serializes every test that is sensitive to process-wide state during
    /// parallel `cargo test`:
    ///
    /// - tests that `fork()` (a child inherits every FD of this process, so a
    ///   concurrent `flock`ed FD stays locked in the child until it exits, and
    ///   the owning test would never see its lock released);
    /// - tests that take or re-acquire production `flock`s (`instance.lock`,
    ///   instance dir) or assert `assert_flocks_reacquirable`;
    /// - tests that compare the `/proc/self/fd` count before/after (any other
    ///   test opening or closing an FD in between would skew the count);
    /// - tests that touch the process-wide `LINGERING_RUNTIME_REAPERS` registry
    ///   (`retain_lingering*`, `reap_lingering`, `lingering_snapshot`, and the
    ///   `BridgeRuntimeCleanupGuard` Drop path that feeds it).
    ///
    /// Every other test in this module that opens any FD at all (sockets, pipes,
    /// pinned directories, tokio runtimes, `McpBridgeHost`) MUST also take this
    /// lock so the FD-count assertions above stay deterministic. Pure in-memory
    /// tests (scanner, fake syscalls) run outside the lock.
    ///
    /// Sync `#[test]`s take it with `blocking_lock()` (never from inside a
    /// runtime), async tests with `.lock().await`; helpers never re-acquire it
    /// (tokio's mutex is not reentrant).
    ///
    /// The same lock is also acquired by `git.rs` unit tests that spawn
    /// `git` via `Command` + `pre_exec` and by `acp/gateway.rs` tests that
    /// spawn `/bin/sleep` or `/bin/sh` (whose forked child inherits every FD
    /// of this process, including an `flock`ed instance lock). Sharing this
    /// test lock closes those cross-module fork windows, so the flock
    /// assertions below can require immediate re-acquisition without retry.
    /// It is not a crate-wide guarantee: other modules with process-spawning
    /// tests are outside this coverage.
    pub(crate) static PROCESS_ISOLATED_TEST_LOCK: tokio::sync::Mutex<()> =
        tokio::sync::Mutex::const_new(());

    fn make_secure_tempdir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .expect("create 0700 tempdir in /tmp");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    /// Auto-resuming guard for a controlled paused `drain_into` thread:
    /// assertions may panic, but Drop releases all armed pause requests and
    /// joins the thread so a failed test cannot leak a parked/spinning thread.
    struct DrainPauseGuard {
        fb: Arc<LockFreeHandoffResiduals>,
        handle: Option<std::thread::JoinHandle<Vec<ResidualProcess>>>,
    }

    impl DrainPauseGuard {
        fn spawn(fb: Arc<LockFreeHandoffResiduals>) -> Self {
            let drain_fb = Arc::clone(&fb);
            let handle = std::thread::spawn(move || {
                let mut out = Vec::new();
                drain_fb.drain_into(&mut out);
                out
            });
            Self {
                fb,
                handle: Some(handle),
            }
        }

        fn join(mut self) -> Vec<ResidualProcess> {
            self.handle
                .take()
                .expect("drain guard already joined")
                .join()
                .expect("drain thread must not panic")
        }
    }

    impl Drop for DrainPauseGuard {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                self.fb.release_all_test_pauses();
                let _ = handle.join();
            }
        }
    }

    /// Auto-resuming guard for a controlled paused `record` thread. The
    /// optional test-only thread tag gives same-key writers independent pause
    /// identities.
    struct RecordPauseGuard {
        fb: Arc<LockFreeHandoffResiduals>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl RecordPauseGuard {
        fn spawn_tagged(
            fb: Arc<LockFreeHandoffResiduals>,
            pid: u32,
            reason: ResidualReason,
            tag: u32,
        ) -> Self {
            let record_fb = Arc::clone(&fb);
            let handle = std::thread::spawn(move || {
                set_handoff_test_pause_tag(tag);
                record_fb.record(pid, reason);
            });
            Self {
                fb,
                handle: Some(handle),
            }
        }

        fn join(mut self) {
            self.handle
                .take()
                .expect("record guard already joined")
                .join()
                .expect("record thread must not panic");
        }
    }

    impl Drop for RecordPauseGuard {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                self.fb.release_all_test_pauses();
                let _ = handle.join();
            }
        }
    }

    fn make_dirent64_buf(names: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for (idx, name) in names.iter().enumerate() {
            let base_len = 19 + name.len() + 1;
            let reclen = (base_len + 7) & !7;
            let ino = (idx as u64) + 1;
            let off = (idx as i64) + 1;
            out.extend_from_slice(&ino.to_ne_bytes());
            out.extend_from_slice(&off.to_ne_bytes());
            out.extend_from_slice(&(reclen as u16).to_ne_bytes());
            out.push(0); // d_type
            out.extend_from_slice(name);
            out.push(0);
            while out.len() % 8 != 0 {
                out.push(0);
            }
        }
        out
    }

    // ---- T02 / B7: Procfs-only real FD close + FakeFdCloseSyscalls + FakeFdAuditSyscalls ----

    struct ProcfsOnlySyscalls;

    impl FdCloseSyscalls for ProcfsOnlySyscalls {
        fn close_range(&self, _first: u32, _last: u32, _flags: u32) -> Result<(), i32> {
            Err(libc::ENOSYS)
        }

        fn open_proc_self_fd(&self) -> Result<i32, i32> {
            LinuxFdCloseSyscalls.open_proc_self_fd()
        }

        fn lseek_zero(&self, dir_fd: i32) -> Result<(), i32> {
            LinuxFdCloseSyscalls.lseek_zero(dir_fd)
        }

        fn getdents64(&self, dir_fd: i32, buf: &mut [u8]) -> Result<usize, i32> {
            LinuxFdCloseSyscalls.getdents64(dir_fd, buf)
        }

        fn close_fd(&self, fd: i32) -> Result<(), i32> {
            LinuxFdCloseSyscalls.close_fd(fd)
        }
    }

    #[test]
    fn t02_procfs_only_close_fds_ge_5_closes_real_non_cloexec_fds_and_dir_fd() {
        // The forked child inherits every FD of this process until it closes
        // them, so hold the process-isolation lock for its whole lifetime.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        // Test in a forked child so we never touch the test runner's own FDs,
        // and simultaneously prove `close_fds_ge_5_with(&ProcfsOnlySyscalls)` is
        // 100% async-signal-safe after `fork()`.
        let tmp = make_secure_tempdir();
        let file_path =
            std::ffi::CString::new(tmp.path().join("leaked.txt").to_str().unwrap()).unwrap();

        // SAFETY: Forking a short-lived child that only runs async-signal-safe syscalls and `_exit`.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork must succeed");
        if pid == 0 {
            unsafe {
                // Ensure FDs 3 and 4 exist (pipes) so startup audit can verify {0..=4}.
                let mut p_req = [0i32; 2];
                if libc::pipe(p_req.as_mut_ptr()) != 0 {
                    libc::_exit(10);
                }
                if libc::dup2(p_req[0], 3) < 0 || libc::dup2(p_req[1], 4) < 0 {
                    libc::_exit(11);
                }

                // Open 3 distinct NON-CLOEXEC FDs >= 5: regular file, socket, pipe.
                let file_fd = libc::open(
                    file_path.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT,
                    0o600 as libc::c_uint,
                );
                if file_fd < 5 {
                    libc::_exit(12);
                }
                let sock_fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0);
                if sock_fd < 5 {
                    libc::_exit(13);
                }
                let mut extra_pipe = [0i32; 2];
                if libc::pipe(extra_pipe.as_mut_ptr()) != 0
                    || extra_pipe[0] < 5
                    || extra_pipe[1] < 5
                {
                    libc::_exit(14);
                }

                // Confirm FD_CLOEXEC == 0 on all leaked FDs.
                for fd in [file_fd, sock_fd, extra_pipe[0], extra_pipe[1]] {
                    if libc::fcntl(fd, libc::F_GETFD) != 0 {
                        libc::_exit(15);
                    }
                }

                // Force ENOSYS fallback -> real `/proc/self/fd` getdents64 + lseek(0) rewind.
                if close_fds_ge_5_with(&ProcfsOnlySyscalls).is_err() {
                    libc::_exit(16);
                }

                // Every pre-held FD >= 5 MUST now return EBADF.
                for fd in [file_fd, sock_fd, extra_pipe[0], extra_pipe[1]] {
                    let rc = libc::fcntl(fd, libc::F_GETFD);
                    if rc != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::EBADF) {
                        libc::_exit(17);
                    }
                }

                // Startup audit must prove ONLY {0, 1, 2, 3, 4} remain (dir_fd closed too!).
                if audit_startup_fds_with(&LinuxFdAuditSyscalls, 3, 4).is_err() {
                    libc::_exit(18);
                }
                libc::_exit(0);
            }
        }

        let mut status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(rc, pid);
        assert!(libc::WIFEXITED(status), "child must exit normally");
        assert_eq!(
            libc::WEXITSTATUS(status),
            0,
            "procfs-only fallback child exited with error code {}",
            libc::WEXITSTATUS(status)
        );
    }

    struct FakeFdCloseSyscalls {
        close_range_res: Result<(), i32>,
        open_res: Result<i32, i32>,
        lseek_res: Result<(), i32>,
        passes: Mutex<VecDeque<Result<Vec<u8>, i32>>>,
        close_fd_err: Option<(i32, i32)>,
        close_dir_err: Option<i32>,
        closed_fds: Mutex<Vec<i32>>,
        open_called: AtomicBool,
    }

    impl FakeFdCloseSyscalls {
        fn new(close_range_res: Result<(), i32>) -> Self {
            Self {
                close_range_res,
                open_res: Ok(99),
                lseek_res: Ok(()),
                passes: Mutex::new(VecDeque::new()),
                close_fd_err: None,
                close_dir_err: None,
                closed_fds: Mutex::new(Vec::new()),
                open_called: AtomicBool::new(false),
            }
        }
    }

    impl FdCloseSyscalls for FakeFdCloseSyscalls {
        fn close_range(&self, _first: u32, _last: u32, _flags: u32) -> Result<(), i32> {
            self.close_range_res
        }

        fn open_proc_self_fd(&self) -> Result<i32, i32> {
            self.open_called.store(true, Ordering::SeqCst);
            self.open_res
        }

        fn lseek_zero(&self, _dir_fd: i32) -> Result<(), i32> {
            self.lseek_res
        }

        fn getdents64(&self, _dir_fd: i32, buf: &mut [u8]) -> Result<usize, i32> {
            let mut q = self.passes.lock().unwrap();
            match q.pop_front() {
                Some(Ok(data)) => {
                    buf[..data.len()].copy_from_slice(&data);
                    Ok(data.len())
                }
                Some(Err(e)) => Err(e),
                None => Ok(0),
            }
        }

        fn close_fd(&self, fd: i32) -> Result<(), i32> {
            self.closed_fds.lock().unwrap().push(fd);
            if fd == 99
                && let Some(e) = self.close_dir_err
            {
                return Err(e);
            }
            if let Some((target, e)) = self.close_fd_err
                && target == fd
            {
                return Err(e);
            }
            Ok(())
        }
    }

    #[test]
    fn t02_fake_fd_close_syscalls_covers_all_fail_closed_branches() {
        // 1. close_range succeeds -> never opens /proc/self/fd.
        let ok_sys = FakeFdCloseSyscalls::new(Ok(()));
        assert_eq!(close_fds_ge_5_with(&ok_sys), Ok(()));
        assert!(!ok_sys.open_called.load(Ordering::SeqCst));

        // 2. Non-ENOSYS errors (EPERM, EINVAL, ENOMEM) fail closed without fallback.
        for errno in [libc::EPERM, libc::EINVAL, libc::ENOMEM] {
            let sys = FakeFdCloseSyscalls::new(Err(errno));
            assert_eq!(close_fds_ge_5_with(&sys), Err(errno));
            assert!(!sys.open_called.load(Ordering::SeqCst));
        }

        // 3. ENOSYS + open_proc_self_fd fails.
        let mut sys = FakeFdCloseSyscalls::new(Err(libc::ENOSYS));
        sys.open_res = Err(libc::ENOENT);
        assert_eq!(close_fds_ge_5_with(&sys), Err(libc::ENOENT));

        // 4. ENOSYS + lseek fails -> dir_fd still closed!
        let mut sys = FakeFdCloseSyscalls::new(Err(libc::ENOSYS));
        sys.lseek_res = Err(libc::ESPIPE);
        assert_eq!(close_fds_ge_5_with(&sys), Err(libc::ESPIPE));
        assert!(sys.closed_fds.lock().unwrap().contains(&99));

        // 5. ENOSYS + getdents64 fails -> dir_fd still closed!
        let sys = FakeFdCloseSyscalls::new(Err(libc::ENOSYS));
        sys.passes.lock().unwrap().push_back(Err(libc::EIO));
        assert_eq!(close_fds_ge_5_with(&sys), Err(libc::EIO));
        assert!(sys.closed_fds.lock().unwrap().contains(&99));

        // 6. ENOSYS + close_fd non-EBADF error -> fails closed & closes dir_fd!
        let mut sys = FakeFdCloseSyscalls::new(Err(libc::ENOSYS));
        sys.close_fd_err = Some((7, libc::EIO));
        sys.passes.lock().unwrap().push_back(Ok(make_dirent64_buf(&[
            b".", b"..", b"0", b"3", b"4", b"7", b"99",
        ])));
        sys.passes.lock().unwrap().push_back(Ok(Vec::new()));
        assert_eq!(close_fds_ge_5_with(&sys), Err(libc::EIO));
        assert!(sys.closed_fds.lock().unwrap().contains(&99));

        // 7. ENOSYS + EBADF on fd 7 is tolerated, rescans to empty, succeeds, closes dir_fd!
        let mut sys = FakeFdCloseSyscalls::new(Err(libc::ENOSYS));
        sys.close_fd_err = Some((7, libc::EBADF));
        sys.passes.lock().unwrap().push_back(Ok(make_dirent64_buf(&[
            b"0", b"1", b"2", b"3", b"4", b"7", b"99",
        ])));
        sys.passes.lock().unwrap().push_back(Ok(Vec::new()));
        sys.passes.lock().unwrap().push_back(Ok(make_dirent64_buf(&[
            b"0", b"1", b"2", b"3", b"4", b"99",
        ])));
        sys.passes.lock().unwrap().push_back(Ok(Vec::new()));
        assert_eq!(close_fds_ge_5_with(&sys), Ok(()));
        assert!(sys.closed_fds.lock().unwrap().contains(&99));

        // 8. ENOSYS + close(dir_fd) fails -> fail-closed!
        let mut sys = FakeFdCloseSyscalls::new(Err(libc::ENOSYS));
        sys.close_dir_err = Some(libc::EIO);
        sys.passes.lock().unwrap().push_back(Ok(make_dirent64_buf(&[
            b"0", b"1", b"2", b"3", b"4", b"99",
        ])));
        sys.passes.lock().unwrap().push_back(Ok(Vec::new()));
        assert_eq!(close_fds_ge_5_with(&sys), Err(libc::EIO));

        // 9. ENOSYS + exceeding MAX_CLOSE_PASSES -> ELOOP and dir_fd still closed!
        struct InfiniteFdSyscalls {
            closed_dir: AtomicBool,
        }
        impl FdCloseSyscalls for InfiniteFdSyscalls {
            fn close_range(&self, _: u32, _: u32, _: u32) -> Result<(), i32> {
                Err(libc::ENOSYS)
            }
            fn open_proc_self_fd(&self) -> Result<i32, i32> {
                Ok(99)
            }
            fn lseek_zero(&self, _: i32) -> Result<(), i32> {
                Ok(())
            }
            fn getdents64(&self, _: i32, buf: &mut [u8]) -> Result<usize, i32> {
                let d = make_dirent64_buf(&[b"7", b"99"]);
                buf[..d.len()].copy_from_slice(&d);
                Ok(d.len())
            }
            fn close_fd(&self, fd: i32) -> Result<(), i32> {
                if fd == 99 {
                    self.closed_dir.store(true, Ordering::SeqCst);
                }
                Ok(())
            }
        }
        let inf = InfiniteFdSyscalls {
            closed_dir: AtomicBool::new(false),
        };
        assert_eq!(close_fds_ge_5_with(&inf), Err(libc::ELOOP));
        assert!(inf.closed_dir.load(Ordering::SeqCst));
    }

    struct FakeFdAuditSyscalls {
        open_res: Result<i32, i32>,
        dents: Mutex<VecDeque<Result<Vec<u8>, i32>>>,
        close_res: Result<(), i32>,
        fcntl_res: Result<i32, i32>,
        close_called: AtomicBool,
        fcntl_called: AtomicBool,
    }

    impl FakeFdAuditSyscalls {
        fn with_entries(entries: &[&[u8]]) -> Self {
            let mut q = VecDeque::new();
            q.push_back(Ok(make_dirent64_buf(entries)));
            q.push_back(Ok(Vec::new()));
            Self {
                open_res: Ok(42),
                dents: Mutex::new(q),
                close_res: Ok(()),
                fcntl_res: Err(libc::EBADF),
                close_called: AtomicBool::new(false),
                fcntl_called: AtomicBool::new(false),
            }
        }
    }

    impl FdAuditSyscalls for FakeFdAuditSyscalls {
        fn open_proc_self_fd(&self) -> Result<i32, i32> {
            self.open_res
        }
        fn getdents64(&self, _dir_fd: i32, buf: &mut [u8]) -> Result<usize, i32> {
            match self.dents.lock().unwrap().pop_front() {
                Some(Ok(d)) => {
                    buf[..d.len()].copy_from_slice(&d);
                    Ok(d.len())
                }
                Some(Err(e)) => Err(e),
                None => Ok(0),
            }
        }
        fn close_fd(&self, fd: i32) -> Result<(), i32> {
            assert_eq!(fd, 42);
            self.close_called.store(true, Ordering::SeqCst);
            self.close_res
        }
        fn fcntl_getfd(&self, fd: i32) -> Result<i32, i32> {
            assert_eq!(fd, 42);
            self.fcntl_called.store(true, Ordering::SeqCst);
            self.fcntl_res
        }
    }

    #[test]
    fn t02_fake_fd_audit_closes_and_verifies_ebadf_on_ok_and_all_error_paths() {
        // Invalid fixed FD args fail immediately.
        let s = FakeFdAuditSyscalls::with_entries(&[b"0", b"1", b"2", b"3", b"4", b"42"]);
        assert_eq!(
            audit_startup_fds_with(&s, 4, 3),
            Err(StartupAuditError::InvalidFixedFds)
        );
        assert_eq!(
            audit_startup_fds_with(&s, 3, 5),
            Err(StartupAuditError::InvalidFixedFds)
        );
        assert!(!s.close_called.load(Ordering::SeqCst));

        // Normal path passes and calls both close + fcntl(F_GETFD)==EBADF.
        let s =
            FakeFdAuditSyscalls::with_entries(&[b".", b"..", b"0", b"1", b"2", b"3", b"4", b"42"]);
        assert_eq!(audit_startup_fds_with(&s, 3, 4), Ok(()));
        assert!(s.close_called.load(Ordering::SeqCst));
        assert!(s.fcntl_called.load(Ordering::SeqCst));

        // All `audit_err` paths MUST unconditionally close(scan_dir_fd) AND verify EBADF!
        let err_cases: Vec<(FakeFdAuditSyscalls, StartupAuditError)> = vec![
            (
                FakeFdAuditSyscalls::with_entries(&[b"0", b"1", b"2", b"3", b"4", b"7", b"42"]),
                StartupAuditError::UnexpectedInheritedFd(7),
            ),
            (
                FakeFdAuditSyscalls::with_entries(&[b"0", b"1", b"2", b"4", b"42"]),
                StartupAuditError::MissingRequiredFd(3),
            ),
            (
                FakeFdAuditSyscalls::with_entries(&[b"0", b"1", b"2", b"3", b"42"]),
                StartupAuditError::MissingRequiredFd(4),
            ),
            (
                FakeFdAuditSyscalls::with_entries(&[b"0", b"1", b"2", b"3", b"4", b"badfd", b"42"]),
                StartupAuditError::InvalidFdEntry,
            ),
            (
                {
                    let f = FakeFdAuditSyscalls::with_entries(&[]);
                    f.dents.lock().unwrap().clear();
                    f.dents.lock().unwrap().push_back(Err(libc::EIO));
                    f
                },
                StartupAuditError::GetdentsFailed(libc::EIO),
            ),
        ];

        for (case, expected_err) in err_cases {
            assert_eq!(audit_startup_fds_with(&case, 3, 4), Err(expected_err));
            assert!(
                case.close_called.load(Ordering::SeqCst),
                "must close scan_dir_fd on {expected_err:?}"
            );
            assert!(
                case.fcntl_called.load(Ordering::SeqCst),
                "must verify EBADF on {expected_err:?}"
            );
        }

        // close_fd failure / fcntl still open / fcntl non-EBADF on BOTH ok and audit_err paths.
        for entries in [
            &[b"0".as_slice(), b"1", b"2", b"3", b"4", b"42"][..],
            &[b"0".as_slice(), b"1", b"2", b"3", b"4", b"9", b"42"][..],
        ] {
            let mut s1 = FakeFdAuditSyscalls::with_entries(entries);
            s1.close_res = Err(libc::EIO);
            assert_eq!(
                audit_startup_fds_with(&s1, 3, 4),
                Err(StartupAuditError::ScanDirCloseFailed(libc::EIO))
            );

            let mut s2 = FakeFdAuditSyscalls::with_entries(entries);
            s2.fcntl_res = Ok(0);
            assert_eq!(
                audit_startup_fds_with(&s2, 3, 4),
                Err(StartupAuditError::ScanDirStillOpen)
            );

            let mut s3 = FakeFdAuditSyscalls::with_entries(entries);
            s3.fcntl_res = Err(libc::EINVAL);
            assert_eq!(
                audit_startup_fds_with(&s3, 3, 4),
                Err(StartupAuditError::ScanDirVerifyFailed(libc::EINVAL))
            );
        }
    }

    // ---- T10 / B8: Scanner lexer, depth, ALL 30 protocol fields duplicate keys, subtree, numbers, strings ----

    #[test]
    fn t10_scanner_depth_and_fixed_stack_boundaries() {
        // Root {} has depth 1.
        let stats = validate_json_limits_before_parse(b"{}", &IPC_HELLO_LIMITS).unwrap();
        assert_eq!(stats.max_depth, 1);

        // Exact max_depth == 20 passes; 21 fails; 5000 nested fails without stack overflow or panic.
        let make_nested = |d: usize| -> Vec<u8> {
            let mut s = String::new();
            for _ in 0..d {
                s.push_str(r#"{"a":"#);
            }
            s.push('1');
            for _ in 0..d {
                s.push('}');
            }
            s.into_bytes()
        };

        let limits20 = JsonLimits {
            max_bytes: 65_536,
            max_depth: 20,
            max_object_keys: 64,
            max_array_items: 64,
            max_string_bytes: 1024,
            max_total_nodes: 1024,
            require_object_root: true,
            allow_ws_escapes: true,
            subtree: None,
        };
        assert_eq!(
            validate_json_limits_before_parse(&make_nested(20), &limits20)
                .unwrap()
                .max_depth,
            20
        );
        assert_eq!(
            validate_json_limits_before_parse(&make_nested(21), &limits20),
            Err(JsonLimitError::MaxDepthExceeded)
        );
        assert_eq!(
            validate_json_limits_before_parse(&make_nested(25), &limits20),
            Err(JsonLimitError::MaxDepthExceeded)
        );
        let deep_arr = format!("{}{}", "[".repeat(5_000), "]".repeat(5_000));
        let mut arr_limits = limits20;
        arr_limits.require_object_root = false;
        assert_eq!(
            validate_json_limits_before_parse(deep_arr.as_bytes(), &arr_limits),
            Err(JsonLimitError::MaxDepthExceeded)
        );

        // InvalidConfig when max_depth > MAX_SCANNER_STACK_DEPTH (24).
        let mut bad_cfg = limits20;
        bad_cfg.max_depth = 25;
        assert_eq!(
            validate_json_limits_before_parse(b"{}", &bad_cfg),
            Err(JsonLimitError::InvalidConfig)
        );
    }

    #[test]
    fn t10_scanner_rejects_duplicate_keys_across_all_30_protocol_fields_and_nested_objects() {
        const ALL_30_PROTOCOL_FIELDS: [&str; 30] = [
            "type",
            "ipc_protocol_version",
            "bridge_id",
            "parent_session_id",
            "environment_id",
            "connection_generation",
            "capability",
            "seq",
            "request_seq",
            "mcp_request_id",
            "tool_name",
            "arguments",
            "target_request_seq",
            "reason",
            "ok",
            "tools",
            "name",
            "description",
            "input_schema",
            "payload",
            "error_code",
            "error_message",
            "jsonrpc",
            "id",
            "method",
            "params",
            "protocolVersion",
            "capabilities",
            "clientInfo",
            "requestId",
        ];

        // Verify all 30 map to distinct bits.
        let mut mask = 0u64;
        for field in ALL_30_PROTOCOL_FIELDS {
            let bit = protocol_key_bit(field.as_bytes()).expect("must have protocol bit");
            assert_eq!(mask & bit, 0, "duplicate bit for {field}");
            mask |= bit;
        }
        assert_eq!(mask.count_ones(), 30);

        let generic = JsonLimits {
            max_bytes: 65_536,
            max_depth: 16,
            max_object_keys: 64,
            max_array_items: 64,
            max_string_bytes: 1024,
            max_total_nodes: 512,
            require_object_root: true,
            allow_ws_escapes: true,
            subtree: None,
        };

        for field in ALL_30_PROTOCOL_FIELDS {
            let first_ch = field.as_bytes()[0];
            let escaped = format!("\\u{:04x}{}", first_ch, &field[1..]);
            // Plain + plain
            let p1 = format!(r#"{{"{field}":1,"{field}":2}}"#);
            assert_eq!(
                validate_json_limits_before_parse(p1.as_bytes(), &generic),
                Err(JsonLimitError::DuplicateKey),
                "plain duplicate failed for {field}"
            );
            // Escaped + plain
            let p2 = format!(r#"{{"{escaped}":1,"{field}":2}}"#);
            assert_eq!(
                validate_json_limits_before_parse(p2.as_bytes(), &generic),
                Err(JsonLimitError::DuplicateKey),
                "escaped+plain duplicate failed for {field}"
            );
            // Plain + escaped
            let p3 = format!(r#"{{"{field}":1,"{escaped}":2}}"#);
            assert_eq!(
                validate_json_limits_before_parse(p3.as_bytes(), &generic),
                Err(JsonLimitError::DuplicateKey),
                "plain+escaped duplicate failed for {field}"
            );
        }

        // Explicit combinations: ok/error_code/error_message/payload/arguments in both orders.
        for bad in [
            r#"{"type":"tool_result","request_seq":1,"ok":false,"ok":true,"payload":{}}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"ok":false,"payload":null}"#,
            r#"{"type":"tool_result","request_seq":1,"\u006f\u006b":false,"ok":true,"payload":{}}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"\u0065rror_code":"tool_unavailable","error_code":"","payload":null,"error_message":"x"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"error_code":"","\u0065rror_code":"tool_unavailable","payload":null,"error_message":"x"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"error_code":"tool_unavailable","error_message":"a","\u0065rror_message":"b","payload":null}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":null,"\u0070ayload":{"a":1}}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"\u0070ayload":{"a":1},"payload":null}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":{"nested":{"x":1,"\u0078":2}}}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":{"\uD83D\uDE00":1,"😀":2}}"#,
        ] {
            assert_eq!(
                validate_json_limits_before_parse(bad.as_bytes(), &IPC_TOOL_RESULT_LIMITS),
                Err(JsonLimitError::DuplicateKey),
                "expected DuplicateKey for {bad}"
            );
        }

        // Duplicate `arguments` in InvokeTool & stdio `params.arguments` (both orders).
        for bad in [
            r#"{"type":"invoke_tool","request_seq":1,"mcp_request_id":1,"tool_name":"t","arguments":{},"arguments":{"a":1}}"#,
            r#"{"type":"invoke_tool","request_seq":1,"mcp_request_id":1,"tool_name":"t","\u0061rguments":{},"arguments":{"a":1}}"#,
        ] {
            assert_eq!(
                validate_json_limits_before_parse(bad.as_bytes(), &IPC_INVOKE_TOOL_LIMITS),
                Err(JsonLimitError::DuplicateKey)
            );
        }
        assert_eq!(
            validate_json_limits_before_parse(
                br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"t","\u0061rguments":{},"arguments":{}}}"#,
                &STDIO_MCP_LIMITS
            ),
            Err(JsonLimitError::DuplicateKey)
        );

        // Single non-duplicate escaped protocol keys normalize cleanly and respect post-deserialize invariants.
        let ok_escaped = br#"{"type":"tool_result","request_seq":1,"\u006f\u006b":true,"\u0070ayload":{"k":"v"}}"#;
        let stats = validate_json_limits_before_parse(ok_escaped, &IPC_TOOL_RESULT_LIMITS).unwrap();
        assert!(stats.saw_subtree_object);
        let parsed: BridgeIpcResponse = serde_json::from_slice(ok_escaped).unwrap();
        assert_eq!(
            validate_ipc_response_invariants(&parsed, ok_escaped.len(), &stats),
            Ok(())
        );

        let bad_null_escaped =
            br#"{"type":"tool_result","request_seq":1,"\u006f\u006b":true,"\u0070ayload":null}"#;
        let stats2 =
            validate_json_limits_before_parse(bad_null_escaped, &IPC_TOOL_RESULT_LIMITS).unwrap();
        assert!(stats2.saw_subtree_null);
        let parsed2: BridgeIpcResponse = serde_json::from_slice(bad_null_escaped).unwrap();
        assert_eq!(
            validate_ipc_response_invariants(&parsed2, bad_null_escaped.len(), &stats2),
            Err(ProtocolViolation::InvalidToolResultContract)
        );
    }

    #[test]
    fn t10_scanner_subtree_strings_surrogates_utf8_numbers_and_delimiters() {
        // Subtree byte limit (32 KiB + 1 inside < 64 KiB frame) rejected.
        let big_str = "a".repeat(16_384);
        let over_32k_args = format!(
            r#"{{"type":"invoke_tool","request_seq":1,"mcp_request_id":1,"tool_name":"t","arguments":{{"a":"{big_str}","b":"{big_str}"}}}}"#
        );
        assert!(over_32k_args.len() < 65_536);
        assert_eq!(
            validate_json_limits_before_parse(over_32k_args.as_bytes(), &IPC_INVOKE_TOOL_LIMITS),
            Err(JsonLimitError::SubtreeMaxBytesExceeded)
        );

        // Escaped `\u0061rguments` also enforces 32 KiB limit & relative depth 16.
        let over_32k_esc = over_32k_args.replacen("\"arguments\"", "\"\\u0061rguments\"", 1);
        assert_eq!(
            validate_json_limits_before_parse(over_32k_esc.as_bytes(), &IPC_INVOKE_TOOL_LIMITS),
            Err(JsonLimitError::SubtreeMaxBytesExceeded)
        );

        // Relative depth 16 passes, 17 fails for `arguments` and `payload`.
        let make_sub = |d: usize| -> String {
            let mut s = String::new();
            for _ in 0..d {
                s.push_str(r#"{"a":"#);
            }
            s.push('1');
            for _ in 0..d {
                s.push('}');
            }
            s
        };
        let d16 = format!(
            r#"{{"type":"invoke_tool","request_seq":1,"mcp_request_id":1,"tool_name":"t","arguments":{}}}"#,
            make_sub(16)
        );
        assert!(validate_json_limits_before_parse(d16.as_bytes(), &IPC_INVOKE_TOOL_LIMITS).is_ok());
        let d17 = format!(
            r#"{{"type":"invoke_tool","request_seq":1,"mcp_request_id":1,"tool_name":"t","arguments":{}}}"#,
            make_sub(17)
        );
        assert_eq!(
            validate_json_limits_before_parse(d17.as_bytes(), &IPC_INVOKE_TOOL_LIMITS),
            Err(JsonLimitError::MaxDepthExceeded)
        );

        // Outer string > 128 B in InvokeTool rejected.
        let long_name = "x".repeat(129);
        let bad_outer = format!(
            r#"{{"type":"invoke_tool","request_seq":1,"mcp_request_id":1,"tool_name":"{long_name}","arguments":{{}}}}"#
        );
        assert_eq!(
            validate_json_limits_before_parse(bad_outer.as_bytes(), &IPC_INVOKE_TOOL_LIMITS),
            Err(JsonLimitError::MaxStringBytesExceeded)
        );

        // `arguments: null` / `arguments: []` rejected; `payload: []` / `payload: 123` rejected.
        assert_eq!(
            validate_json_limits_before_parse(
                br#"{"type":"invoke_tool","request_seq":1,"mcp_request_id":1,"tool_name":"t","arguments":null}"#,
                &IPC_INVOKE_TOOL_LIMITS
            ),
            Err(JsonLimitError::SubtreeMustBeObject)
        );
        assert_eq!(
            validate_json_limits_before_parse(
                br#"{"type":"tool_result","request_seq":1,"ok":true,"payload":[]}"#,
                &IPC_TOOL_RESULT_LIMITS
            ),
            Err(JsonLimitError::SubtreeMustBeObject)
        );

        // Raw-bytes string limit blocks 6x `\u0041` expansion (16 KiB + 1 raw bytes).
        let huge_esc = "\\u0041".repeat(2_731); // 16_386 raw bytes > 16_384
        let raw_over = format!(r#"{{"a":"{huge_esc}"}}"#);
        assert_eq!(
            validate_json_limits_before_parse(raw_over.as_bytes(), &STDIO_MCP_LIMITS),
            Err(JsonLimitError::MaxStringBytesExceeded)
        );

        // Valid surrogate pair passes; lone high/low/truncated rejected.
        assert!(
            validate_json_limits_before_parse(br#"{"a":"\uD83D\uDE00"}"#, &STDIO_MCP_LIMITS)
                .is_ok()
        );
        for bad_sur in [
            br#"{"a":"\uD83D"}"#.as_slice(),
            br#"{"a":"\uDE00"}"#.as_slice(),
            br#"{"a":"\uD83D\uD8"}"#.as_slice(),
            br#"{"a":"\uD83D\u0041"}"#.as_slice(),
        ] {
            assert_eq!(
                validate_json_limits_before_parse(bad_sur, &STDIO_MCP_LIMITS),
                Err(JsonLimitError::InvalidSurrogatePair)
            );
        }

        // Invalid UTF-8 sequences.
        for bad_utf8 in [
            b"{\"a\":\"\xff\"}".as_slice(),
            b"{\"a\":\"\xc0\xaf\"}".as_slice(),
            b"{\"a\":\"\xe2\x82\"}".as_slice(),
        ] {
            assert_eq!(
                validate_json_limits_before_parse(bad_utf8, &STDIO_MCP_LIMITS),
                Err(JsonLimitError::InvalidUtf8)
            );
        }

        // Control chars & Hello ws disallow.
        assert_eq!(
            validate_json_limits_before_parse(b"{\"a\":\"\x00\"}", &STDIO_MCP_LIMITS),
            Err(JsonLimitError::UnescapedControlChar)
        );
        assert_eq!(
            validate_json_limits_before_parse(b"{\"a\":\"\n\"}", &STDIO_MCP_LIMITS),
            Err(JsonLimitError::UnescapedControlChar)
        );
        for bad_ctrl in [
            br#"{"a":"\u0000"}"#.as_slice(),
            br#"{"a":"\u0007"}"#.as_slice(),
            br#"{"a":"\u007F"}"#.as_slice(),
            br#"{"a":"\b"}"#.as_slice(),
            br#"{"a":"\f"}"#.as_slice(),
        ] {
            assert_eq!(
                validate_json_limits_before_parse(bad_ctrl, &STDIO_MCP_LIMITS),
                Err(JsonLimitError::DisallowedControlChar)
            );
        }
        assert_eq!(
            validate_json_limits_before_parse(br#"{"a":"\n"}"#, &IPC_HELLO_LIMITS),
            Err(JsonLimitError::DisallowedControlChar)
        );
        assert_eq!(
            validate_json_limits_before_parse(br#"{"a":[]}"#, &IPC_HELLO_LIMITS),
            Err(JsonLimitError::MaxArrayItemsExceeded)
        );

        // Numbers.
        let num65 = format!(r#"{{"n":{}}}"#, "1".repeat(65));
        assert_eq!(
            validate_json_limits_before_parse(num65.as_bytes(), &STDIO_MCP_LIMITS),
            Err(JsonLimitError::NumberTooLong)
        );
        for bad_num in [
            br#"{"n":01}"#.as_slice(),
            br#"{"n":-01}"#.as_slice(),
            br#"{"n":+1}"#.as_slice(),
            br#"{"n":1.}"#.as_slice(),
            br#"{"n":1.e2}"#.as_slice(),
            br#"{"n":1e}"#.as_slice(),
            br#"{"n":1e+}"#.as_slice(),
            br#"{"n":123abc}"#.as_slice(),
        ] {
            assert!(
                validate_json_limits_before_parse(bad_num, &STDIO_MCP_LIMITS).is_err(),
                "must reject invalid number {:?}",
                std::str::from_utf8(bad_num)
            );
        }
        for oor_num in [
            br#"{"n":1e309}"#.as_slice(),
            br#"{"n":18446744073709551616}"#.as_slice(),
            br#"{"n":-9223372036854775809}"#.as_slice(),
        ] {
            assert_eq!(
                validate_json_limits_before_parse(oor_num, &STDIO_MCP_LIMITS),
                Err(JsonLimitError::NumberOutOfRange)
            );
        }

        // Partial boundaries & trailing characters.
        for bad_syntax in [
            b"".as_slice(),
            br#"{"a":"abc"#.as_slice(),
            br#"{"a":"abc\"#.as_slice(),
            br#"{"a":"\u12"#.as_slice(),
            br#"{"a":-"#.as_slice(),
            br#"{"a":1"#.as_slice(),
            br#"{"a":1,}"#.as_slice(),
            br#"{"a":[1,]}"#.as_slice(),
            br#"{"a":1]"#.as_slice(),
            br#"{"a":1}{"b":2}"#.as_slice(),
        ] {
            assert!(
                validate_json_limits_before_parse(bad_syntax, &STDIO_MCP_LIMITS).is_err(),
                "must reject malformed JSON {:?}",
                std::str::from_utf8(bad_syntax)
            );
        }
    }

    /// B2 regression (scanner level): the strict key policy must reject every
    /// reserved sensitive key at ANY nesting depth — nested objects, arrays,
    /// objects inside arrays, mixed nesting — after escape / `\uXXXX` decoding
    /// and ASCII case folding, while the default wire policy still accepts the
    /// same bytes (proving the policy flag is exactly what gates rejection).
    /// Legit keys (substrings / prefixes / long keys / lookalikes) pass, and
    /// depth / node / byte overflows fail closed under the strict policy.
    #[test]
    fn b2_scanner_rejects_reserved_sensitive_keys_at_any_depth_and_fails_closed() {
        let strict = validate_json_limits_rejecting_sensitive_keys;
        let lenient = validate_json_limits_before_parse;
        let limits = TOOL_PAYLOAD_ONLY_LIMITS;

        // Every reserved key, upper / lower / mixed case, at depth 1, 2, 3 and
        // inside arrays (incl. objects inside arrays inside objects).
        for reserved in RESERVED_SENSITIVE_KEYS {
            for variant in [
                reserved.to_string(),
                reserved.to_ascii_uppercase(),
                format!("{}{}", reserved[..1].to_ascii_uppercase(), &reserved[1..]),
            ] {
                for depth in 1..=4 {
                    let mut raw = format!(r#"{{"{variant}":"CANARY"}}"#);
                    for _ in 1..depth {
                        raw = format!(r#"{{"n":{raw}}}"#);
                    }
                    assert_eq!(
                        strict(raw.as_bytes(), &limits),
                        Err(JsonLimitError::ReservedSensitiveKey),
                        "depth {depth} key {variant:?} must be rejected"
                    );
                    assert!(
                        lenient(raw.as_bytes(), &limits).is_ok(),
                        "wire policy must not change for {raw}"
                    );
                }
                let in_array = format!(r#"{{"items":[{{"{variant}":"CANARY"}}]}}"#);
                assert_eq!(
                    strict(in_array.as_bytes(), &limits),
                    Err(JsonLimitError::ReservedSensitiveKey)
                );
                assert!(lenient(in_array.as_bytes(), &limits).is_ok());
            }
        }

        // Mixed nesting: object -> array -> object -> array -> object.
        let mixed = br#"{"a":[1,{"b":[{"host_env":{"x":1}}]}],"ok":true}"#;
        assert_eq!(
            strict(mixed, &limits),
            Err(JsonLimitError::ReservedSensitiveKey)
        );
        assert!(lenient(mixed, &limits).is_ok());
        let nested_obj = br#"{"meta":{"inner":{"native_turn_handle":null}}}"#;
        assert_eq!(
            strict(nested_obj, &limits),
            Err(JsonLimitError::ReservedSensitiveKey)
        );
        assert!(lenient(nested_obj, &limits).is_ok());

        // Escape / `\uXXXX` normalization is applied BEFORE matching: raw
        // `"\u0074oken"` decodes to `token`, `"raw\r_stderr"`... is NOT a
        // reserved key (different decoded key) and stays allowed.
        let escaped = br#"{"meta":{"\u0074oken":"CANARY"}}"#;
        assert_eq!(
            strict(escaped, &limits),
            Err(JsonLimitError::ReservedSensitiveKey)
        );
        assert!(lenient(escaped, &limits).is_ok());
        let escaped_all =
            br#"{"x":[{"\u0063\u0072\u0065\u0064\u0065\u006e\u0074\u0069\u0061\u006c":"CANARY"}]}"#;
        assert_eq!(
            strict(escaped_all, &limits),
            Err(JsonLimitError::ReservedSensitiveKey)
        );
        let ws_escape_key = br#"{"a":"ok","raw\r_stderr":"not-reserved"}"#;
        assert!(strict(ws_escape_key, &limits).is_ok());
        // A `\uXXXX` escape in the middle that decodes to a non-reserved key.
        let escaped_benign = br#"{"metadata":{"tok\u0065n_count":3}}"#;
        assert!(strict(escaped_benign, &limits).is_ok());

        // No false positives: substrings / prefixes / suffixes / long keys /
        // non-ASCII keys (folding is ASCII-only, exactly as the previous
        // top-level check) / sensitive words inside VALUES are all allowed.
        for benign in [
            r#"{"tokens":1}"#.as_bytes(),
            r#"{"credential_count":0}"#.as_bytes(),
            r#"{"my_token_box":{"cookie_jar":[]}}"#.as_bytes(),
            r#"{"host_environment":"x"}"#.as_bytes(),
            r#"{"t\u043eken":"x"}"#.as_bytes(),
            r#"{"note":"token cookie authorization raw_stderr only inside a VALUE"}"#.as_bytes(),
            br#"{"abcdefghijklmnopqrstuvwxyz012345":"x"}"#.as_slice(),
            br#"{"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa":"x"}"#.as_slice(),
        ] {
            assert!(
                strict(benign, &limits).is_ok(),
                "benign key must pass: {:?}",
                std::str::from_utf8(benign)
            );
            assert!(lenient(benign, &limits).is_ok());
        }

        // Fail closed on depth / node / byte overflow under the strict policy
        // (fixed stack, no unbounded recursion), and still require object root.
        let mut depth16 = String::from(r#"{"leaf":1}"#);
        for _ in 0..15 {
            depth16 = format!(r#"{{"n":{depth16}}}"#);
        }
        assert!(strict(depth16.as_bytes(), &limits).is_ok());
        let depth17 = format!(r#"{{"n":{depth16}}}"#);
        assert_eq!(
            strict(depth17.as_bytes(), &limits),
            Err(JsonLimitError::MaxDepthExceeded)
        );
        // Reserved key buried at the maximum allowed depth is still rejected.
        let mut deep_reserved = String::from(r#"{"token":1}"#);
        for _ in 0..15 {
            deep_reserved = format!(r#"{{"n":{deep_reserved}}}"#);
        }
        assert_eq!(
            strict(deep_reserved.as_bytes(), &limits),
            Err(JsonLimitError::ReservedSensitiveKey)
        );
        // > 1024 value nodes (9 keys x (1 array + 128 items) = 1161).
        let mut nodes = String::from("{");
        for k in 0..9 {
            if k > 0 {
                nodes.push(',');
            }
            nodes.push_str(&format!(r#""k{k}":[{}]"#, vec!["1"; 128].join(",")));
        }
        nodes.push('}');
        assert_eq!(
            strict(nodes.as_bytes(), &limits),
            Err(JsonLimitError::MaxTotalNodesExceeded)
        );
        assert_eq!(
            lenient(nodes.as_bytes(), &limits),
            Err(JsonLimitError::MaxTotalNodesExceeded)
        );
        let oversized = format!(r#"{{"a":"{}"}}"#, "x".repeat(MAX_TOOL_PAYLOAD_BYTES));
        assert_eq!(
            strict(oversized.as_bytes(), &limits),
            Err(JsonLimitError::MaxBytesExceeded)
        );
        assert_eq!(
            strict(br#"["token"]"#, &limits),
            Err(JsonLimitError::RootMustBeObject)
        );
        assert_eq!(
            strict(br#"{"a":"\u0000"}"#, &limits),
            Err(JsonLimitError::DisallowedControlChar)
        );
        // The structural scanner never recurses: a pathological deep array is
        // rejected by the fixed stack regardless of policy.
        let deep_array = format!("{{\"a\":{}{}}}", "[".repeat(64), "]".repeat(64));
        assert_eq!(
            strict(deep_array.as_bytes(), &limits),
            Err(JsonLimitError::MaxDepthExceeded)
        );
    }

    /// B2 regression (sanitize entry): `sanitize_tool_payload` rejects the
    /// exact leak shapes from the security review (`{"meta":{"token":...}}`,
    /// `{"items":[{"credential":...}]}`) and every reserved key at any depth,
    /// while legitimate nested output is returned unchanged.
    #[test]
    fn b2_sanitize_tool_payload_rejects_nested_sensitive_keys_and_keeps_legit_output() {
        let reject = |v: Value| {
            assert_eq!(
                sanitize_tool_payload(v.clone()),
                Err(BridgeToolErrorCode::ExecutionFailed),
                "must reject nested sensitive key in {v}"
            );
        };
        // Exact shapes reported by the security review.
        reject(json!({"meta": {"token": "CANARY_NESTED"}}));
        reject(json!({"items": [{"credential": "CANARY_ARRAY"}]}));
        reject(json!({"items": [{"name": "ok"}, {"authorization": "CANARY_2"}]}));
        // Every reserved key at depth 3 (object), inside an array, and mixed.
        for reserved in RESERVED_SENSITIVE_KEYS {
            for variant in [
                reserved.to_string(),
                reserved.to_ascii_uppercase(),
                format!("{}{}", reserved[..1].to_ascii_uppercase(), &reserved[1..]),
            ] {
                let key = variant.as_str();
                reject(json!({"a": {"b": {key: "CANARY"}}}));
                reject(json!({"a": {"b": [{key: "CANARY"}]}}));
                reject(json!({"a": [{"b": [{"c": {key: Value::Null}}]}]}));
            }
        }
        // Escaped keys are already decoded into the `Value` key by serde_json;
        // sanitization must still match after re-serialization.
        let escaped: Value =
            serde_json::from_str(r#"{"meta":{"tok\u0065n":"CANARY_ESC"}}"#).unwrap();
        reject(escaped);
        let escaped_arr: Value =
            serde_json::from_str(r#"{"items":[{"\u0063redential":"CANARY_ESC"}]}"#).unwrap();
        reject(escaped_arr);
        // `sanitize_tool_outcome` maps the rejection to a fail-closed result
        // whose payload is null and whose message is static (no CANARY echo).
        let outcome = sanitize_tool_outcome(
            7,
            BridgeToolOutcome::Ok(json!({"meta": {"token": "CANARY_OUTCOME"}})),
        );
        match outcome {
            BridgeIpcResponse::ToolResult {
                ok,
                payload,
                error_code,
                error_message,
                ..
            } => {
                assert!(!ok);
                assert!(payload.is_null());
                assert_eq!(error_code, Some(BridgeToolErrorCode::ExecutionFailed));
                let msg = error_message.unwrap();
                assert!(!msg.contains("CANARY_OUTCOME"));
                assert_eq!(msg, BridgeToolErrorCode::ExecutionFailed.static_message());
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
        // Fail closed on depth-17 and node overflow even with benign keys.
        let mut depth16 = json!(1);
        for _ in 0..16 {
            depth16 = json!({"k": depth16});
        }
        assert!(sanitize_tool_payload(depth16.clone()).is_ok());
        let depth17 = json!({"k": depth16});
        assert_eq!(
            sanitize_tool_payload(depth17),
            Err(BridgeToolErrorCode::ExecutionFailed)
        );
        let mut nodes = serde_json::Map::new();
        for k in 0..9 {
            nodes.insert(
                format!("k{k}"),
                Value::from((0u8..128).collect::<Vec<u8>>()),
            );
        }
        assert_eq!(
            sanitize_tool_payload(Value::Object(nodes)),
            Err(BridgeToolErrorCode::ExecutionFailed)
        );

        // Legitimate nested output passes through UNCHANGED (no rewriting of
        // non-sensitive keys, values, ordering semantics or types).
        let legit = json!({
            "meta": {"items": [{"name": "a", "value": [1, 2.5, {"ok": true, "n": null}]}], "count": 2},
            "tokens": 1,
            "credential_count": 0,
            "host_environment": {"cookie_jar": []},
            "text": "token cookie authorization appear only as values",
            "unicode": "tоken"
        });
        let sanitized =
            sanitize_tool_payload(legit.clone()).expect("legit nested output must pass");
        assert_eq!(sanitized, legit);
        assert_eq!(
            sanitize_tool_outcome(8, BridgeToolOutcome::Ok(legit.clone())),
            BridgeIpcResponse::ToolResult {
                request_seq: 8,
                ok: true,
                payload: legit,
                error_code: None,
                error_message: None,
            }
        );
    }

    #[test]
    fn t10_ipc_response_and_hello_ack_protocol_invariants_full_matrix() {
        // All 6 valid BridgeToolErrorCode variants succeed when ok == false & payload == null.
        for code in [
            BridgeToolErrorCode::ToolUnavailable,
            BridgeToolErrorCode::InvalidArguments,
            BridgeToolErrorCode::LimitExceeded,
            BridgeToolErrorCode::Timeout,
            BridgeToolErrorCode::Cancelled,
            BridgeToolErrorCode::ExecutionFailed,
        ] {
            let wire = format!(
                r#"{{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"{}","error_message":"{}"}}"#,
                code.as_str(),
                code.static_message()
            );
            let stats = validate_json_limits_before_parse(wire.as_bytes(), &IPC_TOOL_RESULT_LIMITS)
                .unwrap();
            let resp: BridgeIpcResponse = serde_json::from_slice(wire.as_bytes()).unwrap();
            assert_eq!(
                validate_ipc_response_invariants(&resp, wire.len(), &stats),
                Ok(())
            );
        }

        // Invalid error_code wire values rejected at serde_json::from_slice (closed enum).
        for bad_wire in [
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"","error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"   ","error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"unknown_code","error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"ToolUnavailable","error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":123,"error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":true,"error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":{},"error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":[],"error_message":"m"}"#,
            // Missing payload field rejected at serde_json::from_slice.
            r#"{"type":"tool_result","request_seq":1,"ok":true}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"error_code":"timeout","error_message":"m"}"#,
        ] {
            assert!(
                serde_json::from_slice::<BridgeIpcResponse>(bad_wire.as_bytes()).is_err(),
                "serde must reject {bad_wire}"
            );
        }

        // Post-deserialize invariant rejections for ok: false & ok: true & runtime HelloAck.
        let long_msg = "m".repeat(257);
        let invariant_rejects = [
            // ok: false missing/null error_code
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_message":"m"}"#.to_owned(),
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":null,"error_message":"m"}"#.to_owned(),
            // ok: false missing/empty/whitespace/too-long error_message
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"timeout"}"#.to_owned(),
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"timeout","error_message":""}"#.to_owned(),
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"timeout","error_message":"   "}"#.to_owned(),
            format!(r#"{{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"timeout","error_message":"{long_msg}"}}"#),
            // ok: false non-null payload
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":{"a":1},"error_code":"timeout","error_message":"m"}"#.to_owned(),
            // ok: true payload: null (both orders)
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":null}"#.to_owned(),
            r#"{"type":"tool_result","request_seq":1,"payload":null,"ok":true}"#.to_owned(),
            // ok: true with error_code / error_message
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":{"a":1},"error_code":"timeout"}"#.to_owned(),
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":{"a":1},"error_message":"err"}"#.to_owned(),
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":{"a":1},"error_message":""}"#.to_owned(),
            // Runtime HelloAck rejected
            r#"{"type":"hello_ack","ok":true,"tools":[]}"#.to_owned(),
        ];
        for wire in &invariant_rejects {
            let resp: BridgeIpcResponse = serde_json::from_slice(wire.as_bytes()).unwrap();
            let stats = JsonScanStats::default();
            assert!(
                validate_ipc_response_invariants(&resp, wire.len(), &stats).is_err(),
                "invariant check must reject {wire}"
            );
        }

        // Handshake HelloAck invariants.
        assert_eq!(
            validate_hello_ack_invariants(&BridgeIpcResponse::HelloAck {
                ok: true,
                tools: vec![],
                error_code: None,
            }),
            Ok(())
        );
        assert_eq!(
            validate_hello_ack_invariants(&BridgeIpcResponse::HelloAck {
                ok: true,
                tools: vec![],
                error_code: Some(BridgeHandshakeErrorCode::Expired),
            }),
            Err(ProtocolViolation::InvalidHelloAckContract)
        );
        assert_eq!(
            validate_hello_ack_invariants(&BridgeIpcResponse::HelloAck {
                ok: false,
                tools: vec![],
                error_code: None,
            }),
            Err(ProtocolViolation::InvalidHelloAckContract)
        );
        assert_eq!(
            validate_hello_ack_invariants(&BridgeIpcResponse::HelloAck {
                ok: false,
                tools: vec![],
                error_code: Some(BridgeHandshakeErrorCode::BindingMismatch),
            }),
            Ok(())
        );
        assert!(
            serde_json::from_slice::<BridgeIpcResponse>(
                br#"{"type":"hello_ack","ok":false,"error_code":""}"#
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn t10_bounded_stdio_line_reader_enforces_exact_cap() {
        // The tokio runtime owned by this test keeps driver FDs open for its
        // whole lifetime; serialize it against the `/proc/self/fd` count tests.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.lock().await;
        let exact = format!("{}\n", "a".repeat(MAX_STDIO_LINE_BYTES));
        let mut cursor = tokio::io::BufReader::new(std::io::Cursor::new(exact.into_bytes()));
        let mut buf = Vec::new();
        match read_bounded_stdio_line(&mut cursor, &mut buf)
            .await
            .unwrap()
        {
            BoundedStdioLine::Line(line) => assert_eq!(line.len(), MAX_STDIO_LINE_BYTES),
            other => panic!("expected exact line, got {other:?}"),
        }
        assert_eq!(
            read_bounded_stdio_line(&mut cursor, &mut buf)
                .await
                .unwrap(),
            BoundedStdioLine::Eof
        );

        let too_long = vec![b'x'; 1_048_576]; // 1 MiB without '\n'
        let mut cursor2 = tokio::io::BufReader::new(std::io::Cursor::new(too_long));
        assert_eq!(
            read_bounded_stdio_line(&mut cursor2, &mut buf)
                .await
                .unwrap(),
            BoundedStdioLine::TooLong
        );
        // Must have stopped after consuming at most MAX_STDIO_LINE_BYTES + 1 bytes!
        assert!(cursor2.get_ref().position() <= (MAX_STDIO_LINE_BYTES + 1 + 8192) as u64);
    }

    // ---- T11 / B9: FakeReaperBackend error & residual branches ----

    type WaitScriptMap = Arc<Mutex<HashMap<u32, VecDeque<Result<WaitOutcome, i32>>>>>;

    struct FakeReaperBackend {
        wait_script: WaitScriptMap,
        probe_results: Arc<Mutex<HashMap<u32, ProbeOutcome>>>,
        wait_calls: Arc<AtomicUsize>,
    }

    impl FakeReaperBackend {
        fn new() -> Self {
            Self {
                wait_script: Arc::new(Mutex::new(HashMap::new())),
                probe_results: Arc::new(Mutex::new(HashMap::new())),
                wait_calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl ReaperBackend for FakeReaperBackend {
        fn kill_process_group(&self, _pgid: u32, _sig: i32) -> Result<(), i32> {
            Ok(())
        }
        fn kill_pid(&self, _pid: u32, _sig: i32) -> Result<(), i32> {
            Ok(())
        }
        fn waitpid_nohang(&self, pid: u32) -> Result<WaitOutcome, i32> {
            self.wait_calls.fetch_add(1, Ordering::SeqCst);
            let mut map = self.wait_script.lock().unwrap();
            let q = map.entry(pid).or_default();
            if q.len() > 1 {
                q.pop_front().unwrap()
            } else {
                q.front().copied().unwrap_or(Ok(WaitOutcome::StillRunning))
            }
        }
        fn probe_alive(&self, pid: u32, _expected_starttime: u64) -> ProbeOutcome {
            self.probe_results
                .lock()
                .unwrap()
                .get(&pid)
                .copied()
                .unwrap_or(ProbeOutcome::Absent)
        }
    }

    #[test]
    fn t11_fake_reaper_covers_d_state_eintr_echild_einval_foreign_inode_and_handoff_fail() {
        // Holds pinned directory FDs and writes ledgers: serialize against the
        // fork / flock / FD-count tests.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let tmp = make_secure_tempdir();
        let rt_root = tmp.path().join("rt");
        let pinned_root = PinnedRuntimeDir::open_or_create_0700(&rt_root).unwrap();
        let inst_dir = Arc::new(
            pinned_root
                .create_exclusive_subdir_0700("d100-test01")
                .unwrap(),
        );

        // 1. Drop on EINTR does at most ONE waitpid_nohang (no sync retry!), hands off to reaper,
        //    and reaper cleans ledger on next Exited cycle.
        let l1_di = inst_dir
            .write_atomic_ledger("b11111111.pid.json", b"{}")
            .unwrap();
        let (tx, rx) = mpsc::sync_channel(16);
        let residuals = Arc::new(Mutex::new(Vec::new()));
        let handoff_fallback = Arc::new(LockFreeHandoffResiduals::new());

        let drop_backend = FakeReaperBackend::new();
        drop_backend
            .wait_script
            .lock()
            .unwrap()
            .insert(1001, VecDeque::from([Err(libc::EINTR)]));
        let proc1 = OwnedBridgeProcess::new(
            1001,
            55,
            Arc::clone(&inst_dir),
            "b11111111.pid.json".into(),
            l1_di,
            tx.clone(),
            Arc::clone(&residuals),
            Arc::clone(&handoff_fallback),
            None,
            None,
        );
        proc1.emergency_teardown_with(&drop_backend);
        assert_eq!(
            drop_backend.wait_calls.load(Ordering::SeqCst),
            1,
            "Drop must NOT retry EINTR"
        );
        assert!(
            rt_root.join("d100-test01/b11111111.pid.json").exists(),
            "ledger retained until reaped"
        );

        // Now run reaper backend covering:
        // - 1001 (from Drop EINTR): Exited -> unlinks ledger
        // - 1002 (D-state simulation): StillRunning past drain -> residual UnreapedAfterSigkill, ledger RETAINED
        // - 1003 (ECHILD + reaped_by_host=true) -> unlinks ledger
        // - 1004 (ECHILD + reaped_by_host=false + Absent) -> unlinks ledger
        // - 1005 (ECHILD + reaped_by_host=false + Alive) -> residual EchildStillAlive, ledger RETAINED
        // - 1006 (EINVAL x3) -> residual WaitpidError, ledger RETAINED, does NOT block 1007
        // - 1007 (normal Exited alongside 1006) -> unlinks ledger
        let l2 = inst_dir
            .write_atomic_ledger("b22222222.pid.json", b"{}")
            .unwrap();
        let l3 = inst_dir
            .write_atomic_ledger("b33333333.pid.json", b"{}")
            .unwrap();
        let l4 = inst_dir
            .write_atomic_ledger("b44444444.pid.json", b"{}")
            .unwrap();
        let l5 = inst_dir
            .write_atomic_ledger("b55555555.pid.json", b"{}")
            .unwrap();
        let l6 = inst_dir
            .write_atomic_ledger("b66666666.pid.json", b"{}")
            .unwrap();
        let l7 = inst_dir
            .write_atomic_ledger("b77777777.pid.json", b"{}")
            .unwrap();

        let rb = FakeReaperBackend::new();
        {
            let mut ws = rb.wait_script.lock().unwrap();
            ws.insert(1001, VecDeque::from([Ok(WaitOutcome::Exited(0))]));
            ws.insert(1002, VecDeque::from([Ok(WaitOutcome::StillRunning)]));
            ws.insert(1003, VecDeque::from([Err(libc::ECHILD)]));
            ws.insert(1004, VecDeque::from([Err(libc::ECHILD)]));
            ws.insert(1005, VecDeque::from([Err(libc::ECHILD)]));
            ws.insert(1006, VecDeque::from([Err(libc::EINVAL)]));
            ws.insert(1007, VecDeque::from([Ok(WaitOutcome::Exited(0))]));
        }
        {
            let mut pr = rb.probe_results.lock().unwrap();
            pr.insert(1004, ProbeOutcome::Absent);
            pr.insert(1005, ProbeOutcome::Alive);
        }

        let mk_ticket = |pid: u32, name: &str, di: (u64, u64), reaped: bool| ReapTicket {
            pid,
            expected_starttime_ticks: 99,
            inst_dir: Arc::clone(&inst_dir),
            ledger_name: name.into(),
            ledger_dev_ino: di,
            reaped_by_host: Arc::new(AtomicBool::new(reaped)),
            ledger_claimed: Arc::new(AtomicBool::new(false)),
            retain_ledger: Arc::new(AtomicBool::new(false)),
            enqueued_at: Instant::now(),
            consecutive_wait_errors: 0,
            slow_notified: false,
        };
        tx.send(SpawnerCommand::Reap(mk_ticket(
            1002,
            "b22222222.pid.json",
            l2,
            false,
        )))
        .unwrap();
        tx.send(SpawnerCommand::Reap(mk_ticket(
            1003,
            "b33333333.pid.json",
            l3,
            true,
        )))
        .unwrap();
        tx.send(SpawnerCommand::Reap(mk_ticket(
            1004,
            "b44444444.pid.json",
            l4,
            false,
        )))
        .unwrap();
        tx.send(SpawnerCommand::Reap(mk_ticket(
            1005,
            "b55555555.pid.json",
            l5,
            false,
        )))
        .unwrap();
        tx.send(SpawnerCommand::Reap(mk_ticket(
            1006,
            "b66666666.pid.json",
            l6,
            false,
        )))
        .unwrap();
        tx.send(SpawnerCommand::Reap(mk_ticket(
            1007,
            "b77777777.pid.json",
            l7,
            false,
        )))
        .unwrap();

        let (reply_tx, mut reply_rx) = oneshot::channel();
        tx.send(SpawnerCommand::DrainAndStop {
            deadline: Instant::now() + Duration::from_millis(120),
            reply_tx,
        })
        .unwrap();

        run_reaper_loop(
            rx,
            rb,
            Arc::clone(&residuals),
            Arc::clone(&handoff_fallback),
            Arc::new(ReaperStopSignal::new()),
        );
        let report = reply_rx
            .try_recv()
            .expect("reaper must return shutdown report");

        assert!(!rt_root.join("d100-test01/b11111111.pid.json").exists());
        assert!(
            rt_root.join("d100-test01/b22222222.pid.json").exists(),
            "D-state ledger MUST stay"
        );
        assert!(!rt_root.join("d100-test01/b33333333.pid.json").exists());
        assert!(!rt_root.join("d100-test01/b44444444.pid.json").exists());
        assert!(
            rt_root.join("d100-test01/b55555555.pid.json").exists(),
            "ECHILD+Alive ledger MUST stay"
        );
        assert!(
            rt_root.join("d100-test01/b66666666.pid.json").exists(),
            "WaitpidError ledger MUST stay"
        );
        assert!(
            !rt_root.join("d100-test01/b77777777.pid.json").exists(),
            "peer ticket 1007 must not be blocked"
        );

        assert!(report.residual_pids.contains(&ResidualProcess {
            pid: 1002,
            reason: ResidualReason::UnreapedAfterSigkill
        }));
        assert!(report.residual_pids.contains(&ResidualProcess {
            pid: 1005,
            reason: ResidualReason::EchildStillAlive
        }));
        assert!(report.residual_pids.contains(&ResidualProcess {
            pid: 1006,
            reason: ResidualReason::WaitpidError
        }));

        // 2. Foreign inode replacement refusal on safe_unlinkat (create new inode first, then rename over).
        let orig_di = inst_dir
            .write_atomic_ledger("b88888888.pid.json", b"orig")
            .unwrap();
        let foreign_tmp = rt_root.join("d100-test01/foreign.tmp");
        std::fs::write(&foreign_tmp, b"foreign").unwrap();
        std::fs::rename(&foreign_tmp, rt_root.join("d100-test01/b88888888.pid.json")).unwrap();
        assert_eq!(
            inst_dir
                .safe_unlinkat("b88888888.pid.json", orig_di)
                .unwrap(),
            SafeUnlinkOutcome::InodeMismatch
        );
        assert!(
            rt_root.join("d100-test01/b88888888.pid.json").exists(),
            "foreign inode must NOT be unlinked"
        );

        // 3. Handoff failure (disconnected reaper channel) records ReaperHandoffFailed and keeps ledger.
        let (dead_tx, dead_rx) = mpsc::sync_channel(1);
        drop(dead_rx);
        let l9 = inst_dir
            .write_atomic_ledger("b99999999.pid.json", b"{}")
            .unwrap();
        let res_fail = Arc::new(Mutex::new(Vec::new()));
        let still_backend = FakeReaperBackend::new();
        let proc9 = OwnedBridgeProcess::new(
            1009,
            77,
            Arc::clone(&inst_dir),
            "b99999999.pid.json".into(),
            l9,
            dead_tx,
            Arc::clone(&res_fail),
            Arc::new(LockFreeHandoffResiduals::new()),
            None,
            None,
        );
        proc9.emergency_teardown_with(&still_backend);
        assert!(rt_root.join("d100-test01/b99999999.pid.json").exists());
        assert_eq!(
            *res_fail.lock().unwrap(),
            vec![ResidualProcess {
                pid: 1009,
                reason: ResidualReason::ReaperHandoffFailed,
            }]
        );
    }

    // ---- T12 / B9: FakeSweepProcessBackend SIGKILL poll(pidfd) confirmation ----

    struct FakeSweepBackend {
        pidfd_supported: bool,
        boot_id: String,
        euid: u32,
        orphan_pid: u32,
        orphan_ppid: u32,
        live_parent_exe: Option<(u64, u64)>,
        orphan_starttime: u64,
        exe_dev_ino: (u64, u64),
        poll_outcome: PollExitOutcome,
        signal_count: AtomicUsize,
    }

    impl SweepProcessBackend for FakeSweepBackend {
        fn check_pidfd_supported(&self) -> Result<(), BridgeError> {
            if self.pidfd_supported {
                Ok(())
            } else {
                Err(BridgeError::UnsupportedPlatform)
            }
        }
        fn current_boot_id(&self) -> Result<String, BridgeError> {
            Ok(self.boot_id.clone())
        }
        fn current_euid(&self) -> u32 {
            self.euid
        }
        fn read_proc_stat(&self, pid: u32) -> Result<Option<LiveProcStat>, BridgeError> {
            if pid == self.orphan_pid {
                Ok(Some(LiveProcStat {
                    state: b'D',
                    ppid: self.orphan_ppid,
                    starttime_ticks: self.orphan_starttime,
                }))
            } else {
                Ok(None)
            }
        }
        fn read_proc_exe_dev_ino(&self, pid: u32) -> Result<Option<(u64, u64)>, BridgeError> {
            if pid == self.orphan_pid {
                Ok(Some(self.exe_dev_ino))
            } else if pid == self.orphan_ppid {
                Ok(self.live_parent_exe)
            } else {
                Ok(None)
            }
        }
        fn read_proc_uid(&self, pid: u32) -> Result<Option<u32>, BridgeError> {
            if pid == self.orphan_pid {
                Ok(Some(self.euid))
            } else {
                Ok(None)
            }
        }
        fn read_proc_cmdline(&self, pid: u32) -> Result<Option<Vec<Vec<u8>>>, BridgeError> {
            if pid == self.orphan_pid {
                Ok(Some(vec![
                    b"/usr/bin/clowder-daemon".to_vec(),
                    b"mcp-bridge".to_vec(),
                    b"--ipc-fd".to_vec(),
                    b"3".to_vec(),
                    b"--bootstrap-fd".to_vec(),
                    b"4".to_vec(),
                ]))
            } else {
                Ok(None)
            }
        }
        fn pidfd_open(&self, pid: u32) -> Result<Option<i32>, BridgeError> {
            if pid == self.orphan_pid {
                Ok(Some(777))
            } else {
                Ok(None)
            }
        }
        fn pidfd_send_signal(&self, _pidfd: i32, _sig: i32) -> Result<bool, BridgeError> {
            self.signal_count.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
        fn poll_pidfd_exit(&self, _pidfd: i32, _timeout: Duration) -> PollExitOutcome {
            self.poll_outcome
        }
        fn close_pidfd(&self, _pidfd: i32) {}
    }

    #[test]
    fn t12_fake_sweep_retains_ledger_on_sigkill_poll_timeout_and_cleans_on_pollin() {
        // Every sweep iteration takes and releases BOTH production flocks of the
        // stale instance dir; a concurrently forked child inheriting that FD
        // would keep the lock and turn the next sweep into a "live" skip.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let tmp = make_secure_tempdir();
        let rt_path = tmp.path().join("rt");
        let root = PinnedRuntimeDir::open_or_create_0700(&rt_path).unwrap();
        let env_id = "env_sweep_unit";
        let env_hash = &sha256_hex(env_id.as_bytes())[..12];
        let env_dir = root.open_or_create_subdir_0700(env_hash).unwrap();
        let stale = env_dir
            .create_exclusive_subdir_0700("d55555-deadbeef")
            .unwrap();
        let (_lock_fd, lock_di) = stale.create_exclusive_lock_file("instance.lock").unwrap();
        drop(_lock_fd); // release lock to simulate dead daemon

        let boot_id = "boot-test-123".to_owned();
        let exe_di = (42u64, 9001u64);
        let owner_ledger = OwnerLedger {
            dir_dev: stale.dev_ino().0,
            dir_ino: stale.dev_ino().1,
            lock_dev: lock_di.0,
            lock_ino: lock_di.1,
            instance_nonce: "deadbeef".into(),
            owner: ProcessIdentity {
                pid: 55555,
                starttime_ticks: 100,
                boot_id: boot_id.clone(),
                exe_dev: exe_di.0,
                exe_ino: exe_di.1,
            },
        };
        stale
            .write_atomic_ledger("owner.json", &serde_json::to_vec(&owner_ledger).unwrap())
            .unwrap();
        let bridge_ledger = BridgeLedger {
            dir_dev: stale.dev_ino().0,
            dir_ino: stale.dev_ino().1,
            owner_pid: 55555,
            owner_starttime_ticks: 100,
            owner_boot_id: boot_id.clone(),
            bridge: ProcessIdentity {
                pid: 66666,
                starttime_ticks: 200,
                boot_id: boot_id.clone(),
                exe_dev: exe_di.0,
                exe_ino: exe_di.1,
            },
        };
        stale
            .write_atomic_ledger(
                "b12345678.pid.json",
                &serde_json::to_vec(&bridge_ledger).unwrap(),
            )
            .unwrap();
        drop(stale);

        // 0. pidfd unsupported -> fail-closed!
        let unsupported = FakeSweepBackend {
            pidfd_supported: false,
            boot_id: boot_id.clone(),
            euid: unsafe { libc::geteuid() },
            orphan_pid: 66666,
            orphan_ppid: 1,
            live_parent_exe: None,
            orphan_starttime: 200,
            exe_dev_ino: exe_di,
            poll_outcome: PollExitOutcome::TimedOut,
            signal_count: AtomicUsize::new(0),
        };
        assert_eq!(
            sweep_stale_bridge_runtimes_with(&unsupported, &root, env_id, exe_di, None),
            Err(BridgeError::UnsupportedPlatform)
        );
        assert_eq!(unsupported.signal_count.load(Ordering::SeqCst), 0);

        // 0b. Forged ledger targeting live bridge under live parent Daemon (`live_ppid > 1` with matching exe)
        //     -> skipped_live_parent_bridge == 1, ZERO signals sent, ledger & dir retained!
        let live_parent = FakeSweepBackend {
            pidfd_supported: true,
            boot_id: boot_id.clone(),
            euid: unsafe { libc::geteuid() },
            orphan_pid: 66666,
            orphan_ppid: 4242,
            live_parent_exe: Some(exe_di),
            orphan_starttime: 200,
            exe_dev_ino: exe_di,
            poll_outcome: PollExitOutcome::Exited,
            signal_count: AtomicUsize::new(0),
        };
        let rep0 =
            sweep_stale_bridge_runtimes_with(&live_parent, &root, env_id, exe_di, None).unwrap();
        assert_eq!(rep0.skipped_live_parent_bridge, 1);
        assert_eq!(rep0.terminated_orphans, 0);
        assert_eq!(live_parent.signal_count.load(Ordering::SeqCst), 0);

        // 1. SIGKILL followed by poll(pidfd) TimedOut (D-state) -> retain ALL ledger files & dir!
        let d_state = FakeSweepBackend {
            pidfd_supported: true,
            boot_id: boot_id.clone(),
            euid: unsafe { libc::geteuid() },
            orphan_pid: 66666,
            orphan_ppid: 1,
            live_parent_exe: None,
            orphan_starttime: 200,
            exe_dev_ino: exe_di,
            poll_outcome: PollExitOutcome::TimedOut,
            signal_count: AtomicUsize::new(0),
        };
        let rep1 = sweep_stale_bridge_runtimes_with(&d_state, &root, env_id, exe_di, None).unwrap();
        assert_eq!(rep1.skipped_residual_orphans, 1);
        assert_eq!(rep1.terminated_orphans, 0);
        assert_eq!(
            rep1.residual_pids,
            vec![ResidualProcess {
                pid: 66666,
                reason: ResidualReason::UnreapedAfterSigkill,
            }]
        );
        let stale_path = rt_path.join(env_hash).join("d55555-deadbeef");
        assert!(stale_path.join("b12345678.pid.json").exists());
        assert!(stale_path.join("owner.json").exists());
        assert!(stale_path.join("instance.lock").exists());

        // 2. Subsequent sweep when poll(pidfd) returns Exited (POLLIN) -> cleans ledger & dir!
        let exited = FakeSweepBackend {
            pidfd_supported: true,
            boot_id,
            euid: unsafe { libc::geteuid() },
            orphan_pid: 66666,
            orphan_ppid: 1,
            live_parent_exe: None,
            orphan_starttime: 200,
            exe_dev_ino: exe_di,
            poll_outcome: PollExitOutcome::Exited,
            signal_count: AtomicUsize::new(0),
        };
        let rep2 = sweep_stale_bridge_runtimes_with(&exited, &root, env_id, exe_di, None).unwrap();
        assert_eq!(rep2.terminated_orphans, 1);
        assert_eq!(rep2.removed_stale_dirs, 1);
        assert!(rep2.residual_pids.is_empty());
        assert!(!stale_path.exists());
    }

    // ---- T04/T05/T06/T10: Host IPC session raw SOCK_SEQPACKET security tests ----

    #[tokio::test]
    async fn t04_t05_t06_t10_host_session_handshake_cas_replay_revoke_and_dos_matrix() {
        // Real SOCK_SEQPACKET pairs + pinned directory FDs: serialize against the
        // fork / flock / FD-count tests.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.lock().await;
        let tmp = make_secure_tempdir();
        let rt_dir = tmp.path().join("rt");
        let pinned_root = PinnedRuntimeDir::open_or_create_0700(&rt_dir).unwrap();
        let inst_dir = Arc::new(pinned_root.create_exclusive_subdir_0700("d1-unit").unwrap());

        let self_pid = unsafe { libc::getpid() } as u32;
        let self_stat = read_proc_stat_raw(self_pid).unwrap().unwrap();
        let self_exe = read_proc_exe_dev_ino_raw(self_pid).unwrap().unwrap();

        // Helper to run `run_host_ipc_session` against a real local SOCK_SEQPACKET peer.
        // Because `peer_stat.ppid == host_pid` is checked in production, we test
        // parent-child pairing by checking `expected_pid` mismatch (silent close)
        // and by spawning a tiny helper via `fork()` for positive/binding/replay cases!
        // First: verify wrong `expected_pid` closes silently with 0 bytes!
        {
            let (host_fd, peer_fd) = create_seqpacket_pair().unwrap();
            let host_sock = SeqpacketSocket::from_owned_fd(host_fd).unwrap();
            let peer_sock = SeqpacketSocket::from_owned_fd(peer_fd).unwrap();
            let (rtx, _rrx) = mpsc::sync_channel(8);
            let residuals = Arc::new(Mutex::new(Vec::new()));
            let ledger_di = inst_dir
                .write_atomic_ledger("b00000001.pid.json", b"{}")
                .unwrap();
            let proc = Arc::new(OwnedBridgeProcess::new(
                999_999,
                1,
                Arc::clone(&inst_dir),
                "b00000001.pid.json".into(),
                ledger_di,
                rtx,
                residuals,
                Arc::new(LockFreeHandoffResiduals::new()),
                None,
                None,
            ));
            // Mark already reaped so cleanup does not send SIGKILL to dummy pid.
            proc.emergency_teardown_with(&FakeReaperBackend::new());

            let (revoke_tx, revoke_rx) = watch::channel(None);
            let grant = Arc::new(BridgeGrantState {
                context: BridgeSessionContext {
                    bridge_id: "brg_test01".into(),
                    parent_session_id: "ses_1".into(),
                    environment_id: "env_1".into(),
                    system_account: "acct".into(),
                    connection_generation: 7,
                },
                expected_pid: self_pid.wrapping_add(1), // mismatch!
                expected_starttime_ticks: self_stat.starttime_ticks,
                capability_hash: capability_digest(b"cap_secret"),
                handshake_deadline: Instant::now() + Duration::from_secs(2),
                phase: AtomicU8::new(PHASE_AWAITING_HANDSHAKE),
                pending_quota_released: AtomicBool::new(true),
                active_quota_released: AtomicBool::new(true),
                cleanup_handoff_failed: AtomicBool::new(false),
                revoke_tx,
                process: proc,
                session_abort: OnceLock::new(),
                session_task: Mutex::new(None),
            });
            let mut cfg =
                BridgeHostConfig::new("env_1", "acct", 7, std::env::current_exe().unwrap());
            cfg.handshake_timeout = Duration::from_millis(200);

            let task = tokio::spawn(run_host_ipc_session(HostSessionParams {
                grant,
                socket: host_sock,
                revoke_rx,
                locked_exe_dev_ino: self_exe,
                handler: Arc::new(FailClosedBridgeHandler),
                grants_map: Arc::new(Mutex::new(HashMap::new())),
                quotas: Arc::new(Mutex::new(HostQuotaState::new())),
                host_in_flight_sem: Arc::new(Semaphore::new(4)),
                config: cfg,
            }));

            let hello = serde_json::to_vec(&BridgeIpcRequest::Hello {
                ipc_protocol_version: 1,
                bridge_id: "brg_test01".into(),
                parent_session_id: "ses_1".into(),
                environment_id: "env_1".into(),
                connection_generation: 7,
                capability: "cap_secret".into(),
            })
            .unwrap();
            peer_sock.send_packet(&hello).await.unwrap();
            // Silent close: peer must receive EOF (zero bytes written).
            assert!(matches!(
                peer_sock.recv_packet().await.unwrap(),
                RecvOutcome::Eof
            ));
            task.await.unwrap();
        }

        // Second: verify handshake timeout (monotonic 100ms) emits HelloAck(Expired) and closes.
        {
            let (host_fd, peer_fd) = create_seqpacket_pair().unwrap();
            let host_sock = SeqpacketSocket::from_owned_fd(host_fd).unwrap();
            let peer_sock = SeqpacketSocket::from_owned_fd(peer_fd).unwrap();
            let (rtx, _rrx) = mpsc::sync_channel(8);
            let residuals = Arc::new(Mutex::new(Vec::new()));
            let ledger_di = inst_dir
                .write_atomic_ledger("b00000002.pid.json", b"{}")
                .unwrap();
            let proc = Arc::new(OwnedBridgeProcess::new(
                999_998,
                1,
                Arc::clone(&inst_dir),
                "b00000002.pid.json".into(),
                ledger_di,
                rtx,
                residuals,
                Arc::new(LockFreeHandoffResiduals::new()),
                None,
                None,
            ));
            proc.emergency_teardown_with(&FakeReaperBackend::new());

            let (revoke_tx, revoke_rx) = watch::channel(None);
            let grant = Arc::new(BridgeGrantState {
                context: BridgeSessionContext {
                    bridge_id: "brg_test02".into(),
                    parent_session_id: "ses_1".into(),
                    environment_id: "env_1".into(),
                    system_account: "acct".into(),
                    connection_generation: 7,
                },
                expected_pid: self_pid,
                expected_starttime_ticks: self_stat.starttime_ticks,
                capability_hash: capability_digest(b"cap_secret"),
                handshake_deadline: Instant::now() + Duration::from_millis(80),
                phase: AtomicU8::new(PHASE_AWAITING_HANDSHAKE),
                pending_quota_released: AtomicBool::new(true),
                active_quota_released: AtomicBool::new(true),
                cleanup_handoff_failed: AtomicBool::new(false),
                revoke_tx,
                process: proc,
                session_abort: OnceLock::new(),
                session_task: Mutex::new(None),
            });
            let mut cfg =
                BridgeHostConfig::new("env_1", "acct", 7, std::env::current_exe().unwrap());
            cfg.handshake_timeout = Duration::from_millis(80);

            let task = tokio::spawn(run_host_ipc_session(HostSessionParams {
                grant,
                socket: host_sock,
                revoke_rx,
                locked_exe_dev_ino: self_exe,
                handler: Arc::new(FailClosedBridgeHandler),
                grants_map: Arc::new(Mutex::new(HashMap::new())),
                quotas: Arc::new(Mutex::new(HostQuotaState::new())),
                host_in_flight_sem: Arc::new(Semaphore::new(4)),
                config: cfg,
            }));

            match peer_sock.recv_packet().await.unwrap() {
                RecvOutcome::Packet { data, .. } => {
                    let ack: BridgeIpcResponse = serde_json::from_slice(&data).unwrap();
                    assert_eq!(
                        ack,
                        BridgeIpcResponse::HelloAck {
                            ok: false,
                            tools: vec![],
                            error_code: Some(BridgeHandshakeErrorCode::Expired),
                        }
                    );
                }
                other => panic!("expected Expired HelloAck, got {other:?}"),
            }
            task.await.unwrap();
        }

        // Third: revoke() before handshake MUST NEVER emit HelloAck { ok: true }.
        {
            let (host_fd, peer_fd) = create_seqpacket_pair().unwrap();
            let host_sock = SeqpacketSocket::from_owned_fd(host_fd).unwrap();
            let peer_sock = SeqpacketSocket::from_owned_fd(peer_fd).unwrap();
            let (rtx, _rrx) = mpsc::sync_channel(8);
            let residuals = Arc::new(Mutex::new(Vec::new()));
            let ledger_di = inst_dir
                .write_atomic_ledger("b00000003.pid.json", b"{}")
                .unwrap();
            let proc = Arc::new(OwnedBridgeProcess::new(
                999_997,
                1,
                Arc::clone(&inst_dir),
                "b00000003.pid.json".into(),
                ledger_di,
                rtx,
                residuals,
                Arc::new(LockFreeHandoffResiduals::new()),
                None,
                None,
            ));
            proc.emergency_teardown_with(&FakeReaperBackend::new());

            let (revoke_tx, revoke_rx) = watch::channel(Some(BridgeRevokeReason::BridgeClosed));
            let grant = Arc::new(BridgeGrantState {
                context: BridgeSessionContext {
                    bridge_id: "brg_test03".into(),
                    parent_session_id: "ses_1".into(),
                    environment_id: "env_1".into(),
                    system_account: "acct".into(),
                    connection_generation: 7,
                },
                expected_pid: self_pid,
                expected_starttime_ticks: self_stat.starttime_ticks,
                capability_hash: capability_digest(b"cap_secret"),
                handshake_deadline: Instant::now() + Duration::from_secs(2),
                phase: AtomicU8::new(PHASE_REVOKING),
                pending_quota_released: AtomicBool::new(true),
                active_quota_released: AtomicBool::new(true),
                cleanup_handoff_failed: AtomicBool::new(false),
                revoke_tx,
                process: proc,
                session_abort: OnceLock::new(),
                session_task: Mutex::new(None),
            });
            let cfg = BridgeHostConfig::new("env_1", "acct", 7, std::env::current_exe().unwrap());

            let task = tokio::spawn(run_host_ipc_session(HostSessionParams {
                grant,
                socket: host_sock,
                revoke_rx,
                locked_exe_dev_ino: self_exe,
                handler: Arc::new(FailClosedBridgeHandler),
                grants_map: Arc::new(Mutex::new(HashMap::new())),
                quotas: Arc::new(Mutex::new(HostQuotaState::new())),
                host_in_flight_sem: Arc::new(Semaphore::new(4)),
                config: cfg,
            }));

            // Must receive EOF (never HelloAck { ok: true }).
            assert!(matches!(
                peer_sock.recv_packet().await.unwrap(),
                RecvOutcome::Eof
            ));
            task.await.unwrap();
        }
    }

    #[test]
    fn t05_proc_stat_parser_and_exact_6_segment_cmdline() {
        // `read_proc_stat_raw(self)` opens `/proc/self/stat` (transient FD):
        // keep it out of the FD-count tests' measurement windows.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        // Real `/proc/self/stat` parses cleanly.
        let pid = unsafe { libc::getpid() } as u32;
        let st = read_proc_stat_raw(pid).unwrap().expect("self stat");
        assert!(st.starttime_ticks > 0);
        assert_eq!(st.ppid, unsafe { libc::getppid() } as u32);

        // Comm containing spaces and closing parens parses accurately.
        let tricky = b"1234 (weird (comm) name) S 42 1234 1234 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 987654 0 0";
        let parsed = parse_proc_stat_bytes(tricky).expect("tricky stat");
        assert_eq!(parsed.state, b'S');
        assert_eq!(parsed.ppid, 42);
        assert_eq!(parsed.starttime_ticks, 987654);

        // Exact 6-segment cmdline check.
        assert!(is_exact_bridge_cmdline(&parse_proc_cmdline_bytes(
            b"/usr/local/bin/clowder-daemon\x00mcp-bridge\x00--ipc-fd\x003\x00--bootstrap-fd\x004\x00"
        )));
        assert!(!is_exact_bridge_cmdline(&parse_proc_cmdline_bytes(
            b"/usr/local/bin/clowder-daemon\x00connect\x00--server\x00https://x\x00--ca-cert\x00/a\x00"
        )));
        assert!(!is_exact_bridge_cmdline(&parse_proc_cmdline_bytes(
            b"/usr/local/bin/clowder-daemon\x00mcp-bridge\x00--ipc-fd\x003\x00--bootstrap-fd\x004\x00--extra\x00"
        )));
    }

    /// Runs `run_host_ipc_session` against a real forked child over a real Linux
    /// `SOCK_SEQPACKET` socketpair so `SCM_CREDENTIALS` (`uid/gid/pid`),
    /// `/proc/<pid>/exe`, and `/proc/<pid>/stat` (`ppid == host_pid`, `starttime`)
    /// all genuinely pass kernel verification, then feeds raw frames from the child
    /// to verify T05 (binding/version), T06 (CAS replay -> SecurityViolation),
    /// and T10 (Ping flood, deep JSON, duplicate key, MSG_TRUNC, IdleTimeout).
    #[tokio::test]
    async fn t05_t06_t10_host_session_real_child_raw_seqpacket_matrix() {
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.lock().await;
        let tmp = make_secure_tempdir();
        let rt_dir = tmp.path().join("rt");
        let pinned_root = PinnedRuntimeDir::open_or_create_0700(&rt_dir).unwrap();
        let inst_dir = Arc::new(pinned_root.create_exclusive_subdir_0700("d2-raw").unwrap());
        let self_pid = unsafe { libc::getpid() } as u32;
        let self_exe = read_proc_exe_dev_ino_raw(self_pid).unwrap().unwrap();

        // Helper that returns EVERY response frame received by the child over a pipe!
        async fn run_and_capture(
            inst_dir: &Arc<PinnedRuntimeDir>,
            self_exe: (u64, u64),
            ledger_name: &str,
            idle_timeout: Duration,
            frames_to_send: Vec<Vec<u8>>,
        ) -> Vec<BridgeIpcResponse> {
            let (host_fd, child_fd) = create_seqpacket_pair().unwrap();
            let (cap_read, cap_write) = create_pipe_cloexec().unwrap();
            let (rtx, _rrx) = mpsc::sync_channel(8);
            let residuals = Arc::new(Mutex::new(Vec::new()));

            let cfd = child_fd.as_raw_fd();
            let cwfd = cap_write.as_raw_fd();
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0);
            if pid == 0 {
                unsafe {
                    let _ = libc::close(host_fd.as_raw_fd());
                    let _ = libc::close(cap_read.as_raw_fd());
                    let flags = libc::fcntl(cfd, libc::F_GETFL);
                    if flags >= 0 {
                        let _ = libc::fcntl(cfd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
                    }
                    let mut pfd = libc::pollfd {
                        fd: -1,
                        events: 0,
                        revents: 0,
                    };
                    let _ = libc::poll(&mut pfd, 0, 15);

                    let mut rbuf = [0u8; 8192];
                    for (idx, frame) in frames_to_send.iter().enumerate() {
                        let _ =
                            libc::send(cfd, frame.as_ptr().cast(), frame.len(), libc::MSG_NOSIGNAL);
                        if idx == 0 && frames_to_send.len() > 1 {
                            let n = libc::recv(cfd, rbuf.as_mut_ptr().cast(), rbuf.len(), 0);
                            if n > 0 {
                                let _ = libc::write(cwfd, rbuf.as_ptr().cast(), n as usize);
                                let _ = libc::write(cwfd, b"\n".as_ptr().cast(), 1);
                            }
                        }
                    }
                    // Read all remaining frames until EOF from host.
                    loop {
                        let mut p = libc::pollfd {
                            fd: cfd,
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        let rc = libc::poll(&mut p, 1, 800);
                        if rc <= 0 {
                            break;
                        }
                        let n = libc::recv(cfd, rbuf.as_mut_ptr().cast(), rbuf.len(), 0);
                        if n <= 0 {
                            break;
                        }
                        let _ = libc::write(cwfd, rbuf.as_ptr().cast(), n as usize);
                        let _ = libc::write(cwfd, b"\n".as_ptr().cast(), 1);
                    }
                    let _ = libc::close(cwfd);
                    libc::_exit(0);
                }
            }

            let child_pid = pid as u32;
            let child_stat = read_proc_stat_raw(child_pid).unwrap().unwrap();
            let ledger_di = inst_dir.write_atomic_ledger(ledger_name, b"{}").unwrap();
            let proc = Arc::new(OwnedBridgeProcess::new(
                child_pid,
                child_stat.starttime_ticks,
                Arc::clone(inst_dir),
                ledger_name.into(),
                ledger_di,
                rtx,
                residuals,
                Arc::new(LockFreeHandoffResiduals::new()),
                None,
                None,
            ));
            // Let the test child finish reading the socket response to EOF and
            // forwarding it over `cap_write` before we `waitpid` it below.
            let already_done = FakeReaperBackend::new();
            already_done
                .wait_script
                .lock()
                .unwrap()
                .insert(child_pid, VecDeque::from([Ok(WaitOutcome::Exited(0))]));
            proc.emergency_teardown_with(&already_done);
            drop(child_fd);
            drop(cap_write);

            let host_sock = SeqpacketSocket::from_owned_fd(host_fd).unwrap();
            let (revoke_tx, revoke_rx) = watch::channel(None);
            let grant = Arc::new(BridgeGrantState {
                context: BridgeSessionContext {
                    bridge_id: "brg_raw01".into(),
                    parent_session_id: "ses_a".into(),
                    environment_id: "env_a".into(),
                    system_account: "acct".into(),
                    connection_generation: 9,
                },
                expected_pid: child_pid,
                expected_starttime_ticks: child_stat.starttime_ticks,
                capability_hash: capability_digest(b"cap_valid_256bit_secret_value"),
                handshake_deadline: Instant::now() + Duration::from_secs(2),
                phase: AtomicU8::new(PHASE_AWAITING_HANDSHAKE),
                pending_quota_released: AtomicBool::new(true),
                active_quota_released: AtomicBool::new(true),
                cleanup_handoff_failed: AtomicBool::new(false),
                revoke_tx,
                process: proc,
                session_abort: OnceLock::new(),
                session_task: Mutex::new(None),
            });
            let mut cfg =
                BridgeHostConfig::new("env_a", "acct", 9, std::env::current_exe().unwrap());
            cfg.runtime_read_idle_timeout = idle_timeout;

            run_host_ipc_session(HostSessionParams {
                grant,
                socket: host_sock,
                revoke_rx,
                locked_exe_dev_ino: self_exe,
                handler: Arc::new(FailClosedBridgeHandler),
                grants_map: Arc::new(Mutex::new(HashMap::new())),
                quotas: Arc::new(Mutex::new(HostQuotaState::new())),
                host_in_flight_sem: Arc::new(Semaphore::new(4)),
                config: cfg,
            })
            .await;

            let raw = read_all_bounded_fd(cap_read.as_raw_fd(), 65_536).unwrap();
            let mut st: libc::c_int = 0;
            let _ = unsafe { libc::waitpid(pid, &mut st, 0) };

            raw.split(|&b| b == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::from_slice::<BridgeIpcResponse>(line).unwrap())
                .collect()
        }

        let valid_hello = serde_json::to_vec(&BridgeIpcRequest::Hello {
            ipc_protocol_version: 1,
            bridge_id: "brg_raw01".into(),
            parent_session_id: "ses_a".into(),
            environment_id: "env_a".into(),
            connection_generation: 9,
            capability: "cap_valid_256bit_secret_value".into(),
        })
        .unwrap();

        // T05: wrong parent_session_id, environment_id, connection_generation, capability -> BindingMismatch
        for (idx, bad_hello) in [
            BridgeIpcRequest::Hello {
                ipc_protocol_version: 1,
                bridge_id: "brg_raw01".into(),
                parent_session_id: "ses_WRONG".into(),
                environment_id: "env_a".into(),
                connection_generation: 9,
                capability: "cap_valid_256bit_secret_value".into(),
            },
            BridgeIpcRequest::Hello {
                ipc_protocol_version: 1,
                bridge_id: "brg_raw01".into(),
                parent_session_id: "ses_a".into(),
                environment_id: "env_WRONG".into(),
                connection_generation: 9,
                capability: "cap_valid_256bit_secret_value".into(),
            },
            BridgeIpcRequest::Hello {
                ipc_protocol_version: 1,
                bridge_id: "brg_raw01".into(),
                parent_session_id: "ses_a".into(),
                environment_id: "env_a".into(),
                connection_generation: 10,
                capability: "cap_valid_256bit_secret_value".into(),
            },
            BridgeIpcRequest::Hello {
                ipc_protocol_version: 1,
                bridge_id: "brg_raw01".into(),
                parent_session_id: "ses_a".into(),
                environment_id: "env_a".into(),
                connection_generation: 9,
                capability: "cap_WRONG_secret".into(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let resps = run_and_capture(
                &inst_dir,
                self_exe,
                &format!("b1000000{idx}.pid.json"),
                Duration::from_secs(2),
                vec![serde_json::to_vec(&bad_hello).unwrap()],
            )
            .await;
            assert_eq!(
                resps,
                vec![BridgeIpcResponse::HelloAck {
                    ok: false,
                    tools: vec![],
                    error_code: Some(BridgeHandshakeErrorCode::BindingMismatch),
                }]
            );
        }

        // T05: wrong ipc_protocol_version -> ProtocolMismatch
        let bad_ver = serde_json::to_vec(&BridgeIpcRequest::Hello {
            ipc_protocol_version: 99,
            bridge_id: "brg_raw01".into(),
            parent_session_id: "ses_a".into(),
            environment_id: "env_a".into(),
            connection_generation: 9,
            capability: "cap_valid_256bit_secret_value".into(),
        })
        .unwrap();
        let resps = run_and_capture(
            &inst_dir,
            self_exe,
            "b10000010.pid.json",
            Duration::from_secs(2),
            vec![bad_ver],
        )
        .await;
        assert_eq!(
            resps,
            vec![BridgeIpcResponse::HelloAck {
                ok: false,
                tools: vec![],
                error_code: Some(BridgeHandshakeErrorCode::ProtocolMismatch),
            }]
        );

        // T06: Hello replay with matching capability after Active -> Revoked(SecurityViolation)!
        let resps = run_and_capture(
            &inst_dir,
            self_exe,
            "b10000011.pid.json",
            Duration::from_secs(2),
            vec![valid_hello.clone(), valid_hello.clone()],
        )
        .await;
        assert_eq!(resps.len(), 2);
        assert!(matches!(
            resps[0],
            BridgeIpcResponse::HelloAck { ok: true, .. }
        ));
        assert_eq!(
            resps[1],
            BridgeIpcResponse::Revoked {
                reason: BridgeRevokeReason::SecurityViolation,
            }
        );

        // T10: Ping flood (> 10/s) -> Revoked(ProtocolViolation)
        let mut ping_flood = vec![valid_hello.clone()];
        for seq in 1..=11u64 {
            ping_flood.push(serde_json::to_vec(&BridgeIpcRequest::Ping { seq }).unwrap());
        }
        let resps = run_and_capture(
            &inst_dir,
            self_exe,
            "b10000012.pid.json",
            Duration::from_secs(2),
            ping_flood,
        )
        .await;
        assert!(matches!(
            resps.first(),
            Some(BridgeIpcResponse::HelloAck { ok: true, .. })
        ));
        assert_eq!(
            resps.last(),
            Some(&BridgeIpcResponse::Revoked {
                reason: BridgeRevokeReason::ProtocolViolation,
            })
        );

        // T10: Deep JSON (5000 nested) -> Revoked(ProtocolViolation) without stack overflow
        let deep_json = format!("{}{}", "{".repeat(5_000), "}".repeat(5_000)).into_bytes();
        let resps = run_and_capture(
            &inst_dir,
            self_exe,
            "b10000013.pid.json",
            Duration::from_secs(2),
            vec![valid_hello.clone(), deep_json],
        )
        .await;
        assert_eq!(
            resps.last(),
            Some(&BridgeIpcResponse::Revoked {
                reason: BridgeRevokeReason::ProtocolViolation,
            })
        );

        // T10: Duplicate key frame -> Revoked(ProtocolViolation)
        let dup_req = br#"{"type":"ping","seq":1,"\u0073eq":2}"#.to_vec();
        let resps = run_and_capture(
            &inst_dir,
            self_exe,
            "b10000014.pid.json",
            Duration::from_secs(2),
            vec![valid_hello.clone(), dup_req],
        )
        .await;
        assert_eq!(
            resps.last(),
            Some(&BridgeIpcResponse::Revoked {
                reason: BridgeRevokeReason::ProtocolViolation,
            })
        );

        // T10: MSG_TRUNC (> 64 KiB datagram) -> Revoked(ProtocolViolation)
        let oversized = vec![b'a'; MAX_IPC_FRAME_BYTES + 128];
        let resps = run_and_capture(
            &inst_dir,
            self_exe,
            "b10000015.pid.json",
            Duration::from_secs(2),
            vec![valid_hello.clone(), oversized],
        )
        .await;
        assert_eq!(
            resps.last(),
            Some(&BridgeIpcResponse::Revoked {
                reason: BridgeRevokeReason::ProtocolViolation,
            })
        );

        // T10: runtime_read_idle_timeout (120ms) -> Revoked(IdleTimeout)
        let resps = run_and_capture(
            &inst_dir,
            self_exe,
            "b10000016.pid.json",
            Duration::from_millis(120),
            vec![valid_hello],
        )
        .await;
        assert_eq!(
            resps,
            vec![
                BridgeIpcResponse::HelloAck {
                    ok: true,
                    tools: vec![],
                    error_code: None,
                },
                BridgeIpcResponse::Revoked {
                    reason: BridgeRevokeReason::IdleTimeout,
                },
            ]
        );
    }

    // -----------------------------------------------------------------------
    // Deterministic regression tests for B1–B5 and non-blocking hardening
    // -----------------------------------------------------------------------

    fn count_proc_self_fds() -> usize {
        std::fs::read_dir("/proc/self/fd")
            .expect("read /proc/self/fd")
            .count()
    }

    fn setup_stale_dir_fixture(
        rt_path: &Path,
        env_id: &str,
        dir_name: &str,
        owner_pid: u32,
        bridge_pid: u32,
        boot_id: &str,
        exe_di: (u64, u64),
    ) -> (PinnedRuntimeDir, PathBuf) {
        let root = PinnedRuntimeDir::open_or_create_0700(rt_path).unwrap();
        let env_hash = &sha256_hex(env_id.as_bytes())[..12];
        let env_dir = root.open_or_create_subdir_0700(env_hash).unwrap();
        let stale = env_dir.create_exclusive_subdir_0700(dir_name).unwrap();
        let (lfd, lock_di) = stale.create_exclusive_lock_file("instance.lock").unwrap();
        drop(lfd);

        let owner_ledger = OwnerLedger {
            dir_dev: stale.dev_ino().0,
            dir_ino: stale.dev_ino().1,
            lock_dev: lock_di.0,
            lock_ino: lock_di.1,
            instance_nonce: "fixtest1".into(),
            owner: ProcessIdentity {
                pid: owner_pid,
                starttime_ticks: 100,
                boot_id: boot_id.to_owned(),
                exe_dev: exe_di.0,
                exe_ino: exe_di.1,
            },
        };
        stale
            .write_atomic_ledger("owner.json", &serde_json::to_vec(&owner_ledger).unwrap())
            .unwrap();

        let bridge_ledger = BridgeLedger {
            dir_dev: stale.dev_ino().0,
            dir_ino: stale.dev_ino().1,
            owner_pid,
            owner_starttime_ticks: 100,
            owner_boot_id: boot_id.to_owned(),
            bridge: ProcessIdentity {
                pid: bridge_pid,
                starttime_ticks: 200,
                boot_id: boot_id.to_owned(),
                exe_dev: exe_di.0,
                exe_ino: exe_di.1,
            },
        };
        stale
            .write_atomic_ledger(
                "b12345678.pid.json",
                &serde_json::to_vec(&bridge_ledger).unwrap(),
            )
            .unwrap();
        drop(stale);
        let stale_path = rt_path.join(env_hash).join(dir_name);
        (root, stale_path)
    }

    struct ConfigurableSweepBackend {
        boot_id: String,
        euid: u32,
        owner_pid: u32,
        bridge_pid: u32,
        parent_pid: u32,
        owner_stat: Result<Option<LiveProcStat>, BridgeError>,
        owner_exe: Result<Option<(u64, u64)>, BridgeError>,
        bridge_pidfd_present: bool,
        real_fd_mode: bool,
        bridge_stat: Result<Option<LiveProcStat>, BridgeError>,
        bridge_exe: Result<Option<(u64, u64)>, BridgeError>,
        bridge_uid: Result<Option<u32>, BridgeError>,
        bridge_cmdline: Result<Option<Vec<Vec<u8>>>, BridgeError>,
        parent_exe: Result<Option<(u64, u64)>, BridgeError>,
        sigterm_result: Result<bool, BridgeError>,
        sigkill_result: Result<bool, BridgeError>,
        poll_outcome: PollExitOutcome,
        opened_pidfds: AtomicUsize,
        closed_pidfds: AtomicUsize,
        last_opened_fd: AtomicI32,
        signals_sent: AtomicUsize,
    }

    impl ConfigurableSweepBackend {
        fn healthy_orphan(boot_id: &str, euid: u32, exe_di: (u64, u64)) -> Self {
            Self {
                boot_id: boot_id.to_owned(),
                euid,
                owner_pid: 55555,
                bridge_pid: 66666,
                parent_pid: 1,
                owner_stat: Ok(None),
                owner_exe: Ok(None),
                bridge_pidfd_present: true,
                real_fd_mode: false,
                bridge_stat: Ok(Some(LiveProcStat {
                    state: b'S',
                    ppid: 1,
                    starttime_ticks: 200,
                })),
                bridge_exe: Ok(Some(exe_di)),
                bridge_uid: Ok(Some(euid)),
                bridge_cmdline: Ok(Some(vec![
                    b"/usr/bin/clowder-daemon".to_vec(),
                    b"mcp-bridge".to_vec(),
                    b"--ipc-fd".to_vec(),
                    b"3".to_vec(),
                    b"--bootstrap-fd".to_vec(),
                    b"4".to_vec(),
                ])),
                parent_exe: Ok(None),
                sigterm_result: Ok(true),
                sigkill_result: Ok(true),
                poll_outcome: PollExitOutcome::Exited,
                opened_pidfds: AtomicUsize::new(0),
                closed_pidfds: AtomicUsize::new(0),
                last_opened_fd: AtomicI32::new(-1),
                signals_sent: AtomicUsize::new(0),
            }
        }
    }

    impl SweepProcessBackend for ConfigurableSweepBackend {
        fn check_pidfd_supported(&self) -> Result<(), BridgeError> {
            Ok(())
        }
        fn current_boot_id(&self) -> Result<String, BridgeError> {
            Ok(self.boot_id.clone())
        }
        fn current_euid(&self) -> u32 {
            self.euid
        }
        fn read_proc_stat(&self, pid: u32) -> Result<Option<LiveProcStat>, BridgeError> {
            if pid == self.owner_pid {
                self.owner_stat.clone()
            } else if pid == self.bridge_pid {
                self.bridge_stat.clone()
            } else {
                Ok(None)
            }
        }
        fn read_proc_exe_dev_ino(&self, pid: u32) -> Result<Option<(u64, u64)>, BridgeError> {
            if pid == self.owner_pid {
                self.owner_exe
            } else if pid == self.bridge_pid {
                self.bridge_exe
            } else if pid == self.parent_pid && self.parent_pid > 1 {
                self.parent_exe
            } else {
                Ok(None)
            }
        }
        fn read_proc_uid(&self, pid: u32) -> Result<Option<u32>, BridgeError> {
            if pid == self.bridge_pid {
                self.bridge_uid
            } else {
                Ok(None)
            }
        }
        fn read_proc_cmdline(&self, pid: u32) -> Result<Option<Vec<Vec<u8>>>, BridgeError> {
            if pid == self.bridge_pid {
                self.bridge_cmdline.clone()
            } else {
                Ok(None)
            }
        }
        fn pidfd_open(&self, pid: u32) -> Result<Option<i32>, BridgeError> {
            if pid != self.bridge_pid || !self.bridge_pidfd_present {
                return Ok(None);
            }
            let fd = if self.real_fd_mode {
                let raw = unsafe { libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 200) };
                assert!(raw >= 200, "F_DUPFD_CLOEXEC(>=200) must succeed in test");
                raw
            } else {
                777
            };
            self.opened_pidfds.fetch_add(1, Ordering::SeqCst);
            self.last_opened_fd.store(fd, Ordering::SeqCst);
            Ok(Some(fd))
        }
        fn pidfd_send_signal(&self, _pidfd: i32, sig: i32) -> Result<bool, BridgeError> {
            self.signals_sent.fetch_add(1, Ordering::SeqCst);
            if sig == libc::SIGTERM {
                self.sigterm_result
            } else {
                self.sigkill_result
            }
        }
        fn poll_pidfd_exit(&self, _pidfd: i32, _timeout: Duration) -> PollExitOutcome {
            self.poll_outcome
        }
        fn close_pidfd(&self, pidfd: i32) {
            self.closed_pidfds.fetch_add(1, Ordering::SeqCst);
            if self.real_fd_mode {
                let rc = unsafe { libc::close(pidfd) };
                assert_eq!(rc, 0, "real pidfd close must succeed");
            }
        }
    }

    /// B1 regression: every `/proc` read error, missing entry while `pidfd` is open,
    /// zombie state (`'Z'`), and identity mismatch / PID reuse MUST fail closed:
    /// retain `b*.pid.json`, `owner.json`, `instance.lock`, and dir, send ZERO
    /// signals, close `pidfd`, and only unlink once `pidfd_open` confirms `ESRCH`
    /// or `poll(pidfd, POLLIN)` confirms exit.
    #[test]
    fn b1_sweep_fail_closed_on_proc_errors_missing_zombie_and_identity_mismatch() {
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let tmp = make_secure_tempdir();
        let rt_path = tmp.path().join("rt_b1");
        let env_id = "env_b1";
        let boot_id = "boot-b1-test";
        let exe_di = (42u64, 9001u64);
        let euid = unsafe { libc::geteuid() };

        let (root, stale_path) = setup_stale_dir_fixture(
            &rt_path,
            env_id,
            "d55555-b1000001",
            55555,
            66666,
            boot_id,
            exe_di,
        );

        let assert_retained = |backend: &ConfigurableSweepBackend,
                               rep: &StaleSweepReport,
                               exp_inconsistent: usize,
                               exp_reused: usize,
                               label: &str| {
            assert_eq!(
                rep.skipped_inconsistent_ledger, exp_inconsistent,
                "{label}: skipped_inconsistent_ledger"
            );
            assert_eq!(
                rep.skipped_pid_reused, exp_reused,
                "{label}: skipped_pid_reused"
            );
            assert_eq!(rep.terminated_orphans, 0, "{label}: no termination");
            assert_eq!(rep.removed_stale_dirs, 0, "{label}: dir must remain");
            assert_eq!(
                backend.signals_sent.load(Ordering::SeqCst),
                0,
                "{label}: ZERO signals may be sent"
            );
            assert_eq!(
                backend.opened_pidfds.load(Ordering::SeqCst),
                backend.closed_pidfds.load(Ordering::SeqCst),
                "{label}: every opened pidfd must be closed"
            );
            assert!(
                stale_path.join("b12345678.pid.json").exists(),
                "{label}: bridge ledger MUST be retained"
            );
            assert!(
                stale_path.join("owner.json").exists(),
                "{label}: owner.json MUST be retained"
            );
            assert!(
                stale_path.join("instance.lock").exists(),
                "{label}: instance.lock MUST be retained"
            );
        };

        // 1. Owner `/proc/<owner>/stat` read error -> fail-closed, never reach bridge signaling!
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.owner_stat = Err(BridgeError::IoFailed);
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "owner stat Err");

        // 2. Owner `/proc/<owner>/exe` read error while owner stat matches live owner -> fail-closed!
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.owner_stat = Ok(Some(LiveProcStat {
            state: b'S',
            ppid: 1,
            starttime_ticks: 100,
        }));
        b.owner_exe = Err(BridgeError::IoFailed);
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "owner exe Err");

        // 3. Owner zombie state (`Z`) with matching starttime -> fail-closed!
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.owner_stat = Ok(Some(LiveProcStat {
            state: b'Z',
            ppid: 1,
            starttime_ticks: 100,
        }));
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "owner zombie Z");

        // 4. Bridge `/proc/<pid>/stat` read error -> fail-closed (old `.ok().flatten()` unlinked!).
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.bridge_stat = Err(BridgeError::IoFailed);
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "bridge stat Err");

        // 5. Bridge `/proc/<pid>/stat` missing (`Ok(None)`) while `pidfd` is open -> fail-closed!
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.bridge_stat = Ok(None);
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "bridge stat missing");

        // 6. Bridge `state == 'Z'` -> fail-closed, no unlink without pidfd exit!
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.bridge_stat = Ok(Some(LiveProcStat {
            state: b'Z',
            ppid: 1,
            starttime_ticks: 200,
        }));
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "bridge zombie Z");

        // 7. Bridge `/proc/<pid>/exe` read error & missing -> fail-closed!
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.bridge_exe = Err(BridgeError::IoFailed);
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "bridge exe Err");

        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.bridge_exe = Ok(None);
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "bridge exe missing");

        // 8. Bridge `/proc/<pid>` UID read error & missing -> fail-closed!
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.bridge_uid = Err(BridgeError::IoFailed);
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "bridge uid Err");

        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.bridge_uid = Ok(None);
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "bridge uid missing");

        // 9. Bridge `/proc/<pid>/cmdline` read error -> fail-closed!
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.bridge_cmdline = Err(BridgeError::IoFailed);
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "bridge cmdline Err");

        // 10. Parent `/proc/<ppid>/exe` read error when `ppid > 1` -> fail-closed, never kill!
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.parent_pid = 4242;
        b.bridge_stat = Ok(Some(LiveProcStat {
            state: b'S',
            ppid: 4242,
            starttime_ticks: 200,
        }));
        b.parent_exe = Err(BridgeError::IoFailed);
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_retained(&b, &rep, 1, 0, "parent exe Err");

        // 11. Identity mismatch / PID reuse (starttime, exe, or uid mismatch) ->
        //     `skipped_pid_reused == 1`, ZERO signals, ledger RETAINED while `pidfd` is alive!
        for (label, mutate) in [
            (
                "pid reuse starttime mismatch",
                (|b: &mut ConfigurableSweepBackend| {
                    b.bridge_stat = Ok(Some(LiveProcStat {
                        state: b'S',
                        ppid: 1,
                        starttime_ticks: 999_999,
                    }));
                }) as fn(&mut ConfigurableSweepBackend),
            ),
            (
                "pid reuse exe mismatch",
                (|b: &mut ConfigurableSweepBackend| {
                    b.bridge_exe = Ok(Some((99, 8888)));
                }) as fn(&mut ConfigurableSweepBackend),
            ),
            (
                "pid reuse uid mismatch",
                (|b: &mut ConfigurableSweepBackend| {
                    b.bridge_uid = Ok(Some(b.euid.wrapping_add(1)));
                }) as fn(&mut ConfigurableSweepBackend),
            ),
        ] {
            let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
            mutate(&mut b);
            let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
            assert_retained(&b, &rep, 0, 1, label);
        }

        // 12. Once the PID no longer exists in kernel (`pidfd_open` returns `Ok(None)` / `ESRCH`),
        //     sweep cleanly removes ledger & stale directory!
        let mut b = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b.bridge_pidfd_present = false;
        let rep = sweep_stale_bridge_runtimes_with(&b, &root, env_id, exe_di, None).unwrap();
        assert_eq!(rep.removed_stale_dirs, 1);
        assert_eq!(rep.skipped_inconsistent_ledger, 0);
        assert!(!stale_path.exists());
    }

    /// B2 regression: `pidfd_send_signal` error on SIGTERM, SIGKILL, or `UnsupportedPlatform`
    /// MUST unconditionally close `pidfd` via RAII guard (verified against real `/proc/self/fd`
    /// count), retain all ledger files, and record `ResidualReason::SignalFailed`.
    #[test]
    fn b2_sweep_pidfd_send_signal_error_closes_pidfd_without_fd_leak() {
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let tmp = make_secure_tempdir();
        let rt_path = tmp.path().join("rt_b2");
        let env_id = "env_b2";
        let boot_id = "boot-b2-test";
        let exe_di = (42u64, 9001u64);
        let euid = unsafe { libc::geteuid() };

        let (root, stale_path) = setup_stale_dir_fixture(
            &rt_path,
            env_id,
            "d55555-b2000001",
            55555,
            66666,
            boot_id,
            exe_di,
        );

        let assert_fd_closed = |fd: i32, label: &str| {
            let rc = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_eq!(rc, -1, "{label}: real pidfd {fd} must be closed");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EBADF),
                "{label}: closed pidfd {fd} must report EBADF"
            );
        };

        let single_threaded = std::env::var("RUST_TEST_THREADS").as_deref() == Ok("1");
        let fds_before = count_proc_self_fds();

        // Case 1: `pidfd_send_signal(SIGTERM)` fails with `SystemCallFailed` across 32 iterations
        // (old `?` implementation would leak 32 FDs!).
        let mut b1 = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b1.real_fd_mode = true;
        b1.sigterm_result = Err(BridgeError::SystemCallFailed);
        for _ in 0..32 {
            let rep1 = sweep_stale_bridge_runtimes_with(&b1, &root, env_id, exe_di, None).unwrap();
            assert_fd_closed(b1.last_opened_fd.load(Ordering::SeqCst), "SIGTERM err");
            assert_eq!(rep1.skipped_residual_orphans, 1);
            assert_eq!(rep1.terminated_orphans, 0);
            assert_eq!(rep1.removed_stale_dirs, 0);
            assert_eq!(
                rep1.residual_pids,
                vec![ResidualProcess {
                    pid: 66666,
                    reason: ResidualReason::SignalFailed,
                }]
            );
        }
        assert_eq!(b1.opened_pidfds.load(Ordering::SeqCst), 32);
        assert_eq!(b1.closed_pidfds.load(Ordering::SeqCst), 32);
        let fds_after_1 = count_proc_self_fds();
        if single_threaded {
            assert_eq!(fds_after_1, fds_before, "SIGTERM signal error leaked pidfd");
        } else {
            assert!(
                fds_after_1 < fds_before + 16,
                "SIGTERM signal error leaked pidfds across 32 runs (before={fds_before}, after={fds_after_1})"
            );
        }
        assert!(stale_path.join("b12345678.pid.json").exists());
        assert!(stale_path.join("owner.json").exists());

        // Case 2: SIGTERM succeeds + poll times out, then `pidfd_send_signal(SIGKILL)` fails.
        let mut b2 = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b2.real_fd_mode = true;
        b2.sigterm_result = Ok(true);
        b2.poll_outcome = PollExitOutcome::TimedOut;
        b2.sigkill_result = Err(BridgeError::SystemCallFailed);
        for _ in 0..32 {
            let rep2 = sweep_stale_bridge_runtimes_with(&b2, &root, env_id, exe_di, None).unwrap();
            assert_fd_closed(b2.last_opened_fd.load(Ordering::SeqCst), "SIGKILL err");
            assert_eq!(rep2.skipped_residual_orphans, 1);
            assert_eq!(
                rep2.residual_pids,
                vec![ResidualProcess {
                    pid: 66666,
                    reason: ResidualReason::SignalFailed,
                }]
            );
        }
        assert_eq!(b2.opened_pidfds.load(Ordering::SeqCst), 32);
        assert_eq!(b2.closed_pidfds.load(Ordering::SeqCst), 32);
        assert!(stale_path.join("b12345678.pid.json").exists());

        // Case 3: `pidfd_send_signal(SIGTERM)` returns `UnsupportedPlatform` -> returns Err AND closes pidfd!
        let mut b3 = ConfigurableSweepBackend::healthy_orphan(boot_id, euid, exe_di);
        b3.real_fd_mode = true;
        b3.sigterm_result = Err(BridgeError::UnsupportedPlatform);
        for _ in 0..32 {
            let err3 =
                sweep_stale_bridge_runtimes_with(&b3, &root, env_id, exe_di, None).unwrap_err();
            assert_eq!(err3, BridgeError::UnsupportedPlatform);
            assert_fd_closed(
                b3.last_opened_fd.load(Ordering::SeqCst),
                "UnsupportedPlatform err",
            );
        }
        assert_eq!(b3.opened_pidfds.load(Ordering::SeqCst), 32);
        assert_eq!(b3.closed_pidfds.load(Ordering::SeqCst), 32);
        let fds_after_all = count_proc_self_fds();
        if single_threaded {
            assert_eq!(
                fds_after_all, fds_before,
                "96 error-injected sweeps leaked FDs"
            );
        } else {
            assert!(
                fds_after_all < fds_before + 16,
                "96 error-injected sweeps leaked FDs (before={fds_before}, after={fds_after_all})"
            );
        }
        assert!(stale_path.join("b12345678.pid.json").exists());
    }

    /// B3 regression: `OwnedBridgeProcess::drop`, `BridgeGrantHandle::drop`,
    /// `McpBridgeHost::drop`, and `BridgeRuntimeInstance::drop` MUST remain
    /// strictly non-blocking when all shared mutexes (`grants_map`, `quotas`,
    /// `session_task`, `residuals`) are held by another thread, and MUST NOT
    /// panic when those mutexes are poisoned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn b3_drop_strictly_nonblocking_under_mutex_contention_and_poison() {
        // Multi-thread runtime, pipes, pinned dirs, and a real `McpBridgeHost`
        // (holds both production flocks until its off-thread cleanup finishes):
        // serialize against the fork / flock / FD-count tests.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.lock().await;
        let tmp = make_secure_tempdir();
        let rt_dir = tmp.path().join("rt_b3");
        let pinned_root = PinnedRuntimeDir::open_or_create_0700(&rt_dir).unwrap();
        let inst_dir = Arc::new(pinned_root.create_exclusive_subdir_0700("d1-b3").unwrap());

        // --- Part 1: Active lock contention on ALL 4 shared mutexes ---
        let (reaper_tx, reaper_rx) = mpsc::sync_channel(REAPER_CHANNEL_CAPACITY);
        let residuals = Arc::new(Mutex::new(Vec::<ResidualProcess>::new()));
        let handoff_fallback = Arc::new(LockFreeHandoffResiduals::new());
        let reaper_res_clone = Arc::clone(&residuals);
        let reaper_fb_clone = Arc::clone(&handoff_fallback);
        let reaper_handle = std::thread::spawn(move || {
            let backend = FakeReaperBackend::new();
            backend
                .wait_script
                .lock()
                .unwrap()
                .insert(999_801, VecDeque::from([Ok(WaitOutcome::Exited(0))]));
            run_reaper_loop(
                reaper_rx,
                backend,
                reaper_res_clone,
                reaper_fb_clone,
                Arc::new(ReaperStopSignal::new()),
            );
        });

        let l1 = inst_dir
            .write_atomic_ledger("b30000001.pid.json", b"{}")
            .unwrap();
        let l2 = inst_dir
            .write_atomic_ledger("b30000002.pid.json", b"{}")
            .unwrap();

        let (p_r1, p_w1) = create_pipe_cloexec().unwrap();
        let (p_r2, p_w2) = create_pipe_cloexec().unwrap();
        let fake_stdin = ChildStdin::from(p_w1);
        let fake_stdout = ChildStdout::from(p_r2);
        drop(p_r1);
        drop(p_w2);

        let proc1 = Arc::new(OwnedBridgeProcess::new(
            999_801,
            10,
            Arc::clone(&inst_dir),
            "b30000001.pid.json".into(),
            l1,
            reaper_tx.clone(),
            Arc::clone(&residuals),
            Arc::clone(&handoff_fallback),
            Some(fake_stdin),
            Some(fake_stdout),
        ));

        let grants_map: Arc<Mutex<HashMap<String, Arc<BridgeGrantState>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let quotas = Arc::new(Mutex::new(HostQuotaState::new()));
        {
            let mut q = quotas.lock().unwrap();
            q.active_total = 1;
            q.pending_total = 1;
            q.active_per_parent.insert("ses_b3".into(), 1);
            q.pending_per_parent.insert("ses_b3".into(), 1);
        }

        let dummy_task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let abort_handle = dummy_task.abort_handle();
        let (revoke_tx, _revoke_rx) = watch::channel(None);
        let grant = Arc::new(BridgeGrantState {
            context: BridgeSessionContext {
                bridge_id: "brg_b3_01".into(),
                parent_session_id: "ses_b3".into(),
                environment_id: "env_b3".into(),
                system_account: "acct".into(),
                connection_generation: 1,
            },
            expected_pid: 999_801,
            expected_starttime_ticks: 10,
            capability_hash: [0u8; 32],
            handshake_deadline: Instant::now() + Duration::from_secs(5),
            phase: AtomicU8::new(PHASE_AWAITING_HANDSHAKE),
            pending_quota_released: AtomicBool::new(false),
            active_quota_released: AtomicBool::new(false),
            cleanup_handoff_failed: AtomicBool::new(false),
            revoke_tx,
            process: Arc::clone(&proc1),
            session_abort: OnceLock::new(),
            session_task: Mutex::new(Some(dummy_task)),
        });
        let _ = grant.session_abort.set(abort_handle);
        grants_map
            .lock()
            .unwrap()
            .insert("brg_b3_01".into(), Arc::clone(&grant));

        let grant_handle = BridgeGrantHandle {
            grant: Arc::clone(&grant),
            grants_map: Arc::clone(&grants_map),
            quotas: Arc::clone(&quotas),
        };

        // Second OwnedBridgeProcess with disconnected channel to trigger `record_handoff_failed`
        // WHILE `residuals` mutex is held!
        let (dead_tx, dead_rx) = mpsc::sync_channel(1);
        drop(dead_rx);
        let proc_handoff = OwnedBridgeProcess::new(
            999_802,
            20,
            Arc::clone(&inst_dir),
            "b30000002.pid.json".into(),
            l2,
            dead_tx,
            Arc::clone(&residuals),
            Arc::clone(&handoff_fallback),
            None,
            None,
        );

        let locked_barrier = Arc::new(std::sync::Barrier::new(2));
        let release_barrier = Arc::new(std::sync::Barrier::new(2));
        let lb_bg = Arc::clone(&locked_barrier);
        let rb_bg = Arc::clone(&release_barrier);
        let gm_bg = Arc::clone(&grants_map);
        let q_bg = Arc::clone(&quotas);
        let g_bg = Arc::clone(&grant);
        let res_bg = Arc::clone(&residuals);

        let holder = std::thread::spawn(move || {
            let _g1 = gm_bg.lock().unwrap();
            let _g2 = q_bg.lock().unwrap();
            let _g3 = g_bg.session_task.lock().unwrap();
            let _g4 = res_bg.lock().unwrap();
            lb_bg.wait();
            rb_bg.wait();
        });

        // Wait until background thread holds ALL 4 mutexes.
        locked_barrier.wait();

        let started = Instant::now();
        drop(grant_handle);
        proc_handoff.emergency_teardown_with(&FakeReaperBackend::new());
        drop(proc_handoff);
        let elapsed = started.elapsed();

        // Release all 4 mutexes so reaper can finish off-thread cleanup.
        release_barrier.wait();
        holder.join().unwrap();

        assert!(
            elapsed < Duration::from_millis(50),
            "Drop MUST NOT block under mutex contention (took {elapsed:?})"
        );

        // Drain reaper and verify all offloaded mutex cleanup completed cleanly!
        let (reply_tx, reply_rx) = oneshot::channel();
        reaper_tx
            .send(SpawnerCommand::DrainAndStop {
                deadline: Instant::now() + Duration::from_millis(300),
                reply_tx,
            })
            .unwrap();
        let report = reply_rx.await.unwrap();
        reaper_handle.join().unwrap();

        assert!(
            grants_map.lock().unwrap().is_empty(),
            "reaper CleanupGrant must remove contended grant from grants_map"
        );
        assert_eq!(quotas.lock().unwrap().active_total, 0);
        assert_eq!(quotas.lock().unwrap().pending_total, 0);
        assert!(
            report.residual_pids.contains(&ResidualProcess {
                pid: 999_802,
                reason: ResidualReason::ReaperHandoffFailed,
            }),
            "lock-free handoff fallback must merge contended residual PID into report"
        );

        // --- Part 2: Poisoned mutexes MUST NOT panic on Drop ---
        let poison_grants: Arc<Mutex<HashMap<String, Arc<BridgeGrantState>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let poison_quotas = Arc::new(Mutex::new(HostQuotaState::new()));
        let poison_residuals = Arc::new(Mutex::new(Vec::<ResidualProcess>::new()));
        let poison_fallback = Arc::new(LockFreeHandoffResiduals::new());

        let (p_tx, p_rx) = mpsc::sync_channel(1);
        drop(p_rx);
        let l3 = inst_dir
            .write_atomic_ledger("b30000003.pid.json", b"{}")
            .unwrap();
        let poison_proc = Arc::new(OwnedBridgeProcess::new(
            999_803,
            30,
            Arc::clone(&inst_dir),
            "b30000003.pid.json".into(),
            l3,
            p_tx,
            Arc::clone(&poison_residuals),
            Arc::clone(&poison_fallback),
            None,
            None,
        ));
        let (rtx_p, _rrx_p) = watch::channel(None);
        let poison_grant = Arc::new(BridgeGrantState {
            context: BridgeSessionContext {
                bridge_id: "brg_b3_poison".into(),
                parent_session_id: "ses_p".into(),
                environment_id: "env_b3".into(),
                system_account: "acct".into(),
                connection_generation: 1,
            },
            expected_pid: 999_803,
            expected_starttime_ticks: 30,
            capability_hash: [0u8; 32],
            handshake_deadline: Instant::now() + Duration::from_secs(5),
            phase: AtomicU8::new(PHASE_AWAITING_HANDSHAKE),
            pending_quota_released: AtomicBool::new(false),
            active_quota_released: AtomicBool::new(false),
            cleanup_handoff_failed: AtomicBool::new(false),
            revoke_tx: rtx_p,
            process: Arc::clone(&poison_proc),
            session_abort: OnceLock::new(),
            session_task: Mutex::new(None),
        });
        poison_grants
            .lock()
            .unwrap()
            .insert("brg_b3_poison".into(), Arc::clone(&poison_grant));

        // Poison every mutex intentionally!
        let _ = std::thread::spawn({
            let m = Arc::clone(&poison_grants);
            move || {
                let _g = m.lock().unwrap();
                panic!("poison grants");
            }
        })
        .join();
        let _ = std::thread::spawn({
            let m = Arc::clone(&poison_quotas);
            move || {
                let _g = m.lock().unwrap();
                panic!("poison quotas");
            }
        })
        .join();
        let _ = std::thread::spawn({
            let m = Arc::clone(&poison_residuals);
            move || {
                let _g = m.lock().unwrap();
                panic!("poison residuals");
            }
        })
        .join();
        let _ = std::thread::spawn({
            let g = Arc::clone(&poison_grant);
            move || {
                let _g = g.session_task.lock().unwrap();
                panic!("poison session_task");
            }
        })
        .join();
        assert!(poison_grants.is_poisoned());
        assert!(poison_quotas.is_poisoned());
        assert!(poison_residuals.is_poisoned());
        assert!(poison_grant.session_task.is_poisoned());

        let poison_handle = BridgeGrantHandle {
            grant: Arc::clone(&poison_grant),
            grants_map: Arc::clone(&poison_grants),
            quotas: Arc::clone(&poison_quotas),
        };
        drop(poison_handle);
        assert!(
            poison_grants
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty(),
            "poisoned grants_map must still be cleaned without panicking"
        );

        // --- Part 3: `McpBridgeHost::drop` MUST NOT block when `host.grants` is held ---
        let rt_host_drop = tmp.path().join("rt_b3_host_drop");
        let mut host_cfg =
            BridgeHostConfig::new("env_b3_host", "acct", 1, std::env::current_exe().unwrap());
        host_cfg.runtime_dir = Some(rt_host_drop);
        let host = McpBridgeHost::new(host_cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
        let host_grants_arc = Arc::clone(&host.grants);

        let hb_locked = Arc::new(std::sync::Barrier::new(2));
        let hb_release = Arc::new(std::sync::Barrier::new(2));
        let hb_l2 = Arc::clone(&hb_locked);
        let hb_r2 = Arc::clone(&hb_release);
        let host_holder = std::thread::spawn(move || {
            let _g = host_grants_arc.lock().unwrap();
            hb_l2.wait();
            hb_r2.wait();
        });
        hb_locked.wait();
        let host_drop_start = Instant::now();
        drop(host);
        let host_drop_elapsed = host_drop_start.elapsed();
        hb_release.wait();
        host_holder.join().unwrap();
        assert!(
            host_drop_elapsed < Duration::from_millis(50),
            "McpBridgeHost::drop MUST NOT block under grants lock contention (took {host_drop_elapsed:?})"
        );
    }

    struct FakePathWalkBackend {
        euid: u32,
        root_meta: DirStatMeta,
        nodes: HashMap<String, Result<DirStatMeta, BridgeError>>,
    }

    impl PathWalkBackend for FakePathWalkBackend {
        type Handle = String;

        fn current_euid(&self) -> u32 {
            self.euid
        }

        fn open_root(&self) -> Result<String, BridgeError> {
            Ok("/".to_owned())
        }

        fn open_child_nofollow(
            &self,
            parent: &String,
            segment: &CStr,
        ) -> Result<String, BridgeError> {
            let seg = segment.to_str().map_err(|_| BridgeError::InsecurePath)?;
            let next = if parent == "/" {
                format!("/{seg}")
            } else {
                format!("{parent}/{seg}")
            };
            match self.nodes.get(&next) {
                Some(Ok(_)) => Ok(next),
                Some(Err(e)) => Err(*e),
                None => Err(BridgeError::IoFailed),
            }
        }

        fn stat_handle(&self, handle: &String) -> Result<DirStatMeta, BridgeError> {
            if handle == "/" {
                return Ok(self.root_meta);
            }
            match self.nodes.get(handle) {
                Some(Ok(meta)) => Ok(*meta),
                Some(Err(e)) => Err(*e),
                None => Err(BridgeError::InsecurePath),
            }
        }
    }

    /// B4 regression: `walk_parents_nofollow` MUST verify `S_ISDIR`, owner UID,
    /// and group/other-write permissions on EVERY ancestor directory component
    /// (not only the final directory), failing closed on any violation.
    #[test]
    fn b4_walk_parents_verifies_every_ancestor_uid_mode_and_symlink() {
        use std::os::unix::fs::PermissionsExt;

        // `PinnedRuntimeDir::open_*` opens (and closes) real directory FDs:
        // keep those out of the FD-count tests' measurement windows.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();

        // --- Part 1: Real filesystem tree (no root required) ---
        let tmp = make_secure_tempdir();
        let make_dir_mode = |p: &Path, mode: u32| {
            std::fs::create_dir_all(p).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        // Loose immediate parent modes: 0770 (group-write), 0775 (group-write),
        // 0757 (other-write), 0777 (world-write), 1777 (non-root sticky!).
        for (name, mode) in [
            ("p_0770", 0o770),
            ("p_0775", 0o775),
            ("p_0757", 0o757),
            ("p_0777", 0o777),
            ("p_1777_nonroot", 0o1777),
        ] {
            let parent = tmp.path().join(name);
            let final_dir = parent.join("rt");
            make_dir_mode(&parent, 0o700);
            make_dir_mode(&final_dir, 0o700);
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();

            assert_eq!(
                PinnedRuntimeDir::open_existing(&final_dir).unwrap_err(),
                BridgeError::InsecurePath,
                "open_existing must reject parent {name} ({mode:#o})"
            );
            assert_eq!(
                PinnedRuntimeDir::open_or_create_0700(&final_dir).unwrap_err(),
                BridgeError::InsecurePath,
                "open_or_create_0700 must reject parent {name} ({mode:#o})"
            );
            // Restore safe mode so TempDir cleanup succeeds cleanly.
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        // Grandparent is loose `0770` while immediate parent and final dir are strict `0700`.
        let gp = tmp.path().join("gp_0770");
        let mid = gp.join("mid_0700");
        let leaf = mid.join("leaf_0700");
        make_dir_mode(&gp, 0o700);
        make_dir_mode(&mid, 0o700);
        make_dir_mode(&leaf, 0o700);
        std::fs::set_permissions(&gp, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(
            PinnedRuntimeDir::open_existing(&leaf).unwrap_err(),
            BridgeError::InsecurePath,
            "loose grandparent MUST be rejected even when immediate parent and leaf are 0700"
        );
        std::fs::set_permissions(&gp, std::fs::Permissions::from_mode(0o700)).unwrap();

        // Intermediate parent symlink MUST be rejected (`O_NOFOLLOW` -> `ELOOP` -> `InsecurePath`).
        let real_p = tmp.path().join("real_parent");
        let real_leaf = real_p.join("leaf");
        make_dir_mode(&real_p, 0o700);
        make_dir_mode(&real_leaf, 0o700);
        let sym_p = tmp.path().join("sym_parent");
        std::os::unix::fs::symlink(&real_p, &sym_p).unwrap();
        assert_eq!(
            PinnedRuntimeDir::open_existing(&sym_p.join("leaf")).unwrap_err(),
            BridgeError::InsecurePath
        );

        // Clean `0750` -> `0700` -> `0700` chain succeeds!
        let clean_p = tmp.path().join("clean_0750");
        let clean_leaf = clean_p.join("leaf_0700");
        make_dir_mode(&clean_p, 0o750);
        make_dir_mode(&clean_leaf, 0o700);
        assert!(PinnedRuntimeDir::open_existing(&clean_leaf).is_ok());

        // --- Part 2: Controlled FakePathWalkBackend (foreign UID, root modes, non-dir) ---
        let segs = |s: &[&str]| s.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let dir = |uid: u32, perm: u32| DirStatMeta {
            mode: libc::S_IFDIR | perm,
            uid,
        };

        // 2a. Valid `/run/user/1000` chain (root 0755 -> root 0755 -> euid 0700).
        let ok_run = FakePathWalkBackend {
            euid: 1000,
            root_meta: dir(0, 0o755),
            nodes: HashMap::from([
                ("/run".into(), Ok(dir(0, 0o755))),
                ("/run/user".into(), Ok(dir(0, 0o755))),
                ("/run/user/1000".into(), Ok(dir(1000, 0o700))),
            ]),
        };
        assert!(walk_parents_nofollow_with(&ok_run, &segs(&["run", "user", "1000"])).is_ok());

        // 2b. Valid root-owned sticky `/tmp` (`0o1777`) -> `euid` `0700`.
        let ok_tmp = FakePathWalkBackend {
            euid: 1000,
            root_meta: dir(0, 0o755),
            nodes: HashMap::from([
                ("/tmp".into(), Ok(dir(0, 0o1777))),
                ("/tmp/priv".into(), Ok(dir(1000, 0o700))),
            ]),
        };
        assert!(walk_parents_nofollow_with(&ok_tmp, &segs(&["tmp", "priv"])).is_ok());

        // 2c. Foreign non-root UID (`uid = 9999`) even with restrictive `0700` -> REJECT!
        let foreign_uid = FakePathWalkBackend {
            euid: 1000,
            root_meta: dir(0, 0o755),
            nodes: HashMap::from([
                ("/home".into(), Ok(dir(0, 0o755))),
                ("/home/other".into(), Ok(dir(9999, 0o700))),
            ]),
        };
        assert_eq!(
            walk_parents_nofollow_with(&foreign_uid, &segs(&["home", "other"])).unwrap_err(),
            BridgeError::InsecurePath
        );

        // 2d. Root-owned group-writable WITHOUT sticky bit (`0o775`) -> REJECT!
        let root_gwrite = FakePathWalkBackend {
            euid: 1000,
            root_meta: dir(0, 0o755),
            nodes: HashMap::from([("/var".into(), Ok(dir(0, 0o775)))]),
        };
        assert_eq!(
            walk_parents_nofollow_with(&root_gwrite, &segs(&["var"])).unwrap_err(),
            BridgeError::InsecurePath
        );

        // 2e. Writable `/` without sticky bit -> REJECT immediately!
        let bad_root = FakePathWalkBackend {
            euid: 1000,
            root_meta: dir(0, 0o777),
            nodes: HashMap::new(),
        };
        assert_eq!(
            walk_parents_nofollow_with(&bad_root, &segs(&[])).unwrap_err(),
            BridgeError::InsecurePath
        );

        // 2f. Non-directory (`S_IFREG`) component -> REJECT!
        let not_dir = FakePathWalkBackend {
            euid: 1000,
            root_meta: dir(0, 0o755),
            nodes: HashMap::from([(
                "/notadir".into(),
                Ok(DirStatMeta {
                    mode: libc::S_IFREG | 0o700,
                    uid: 1000,
                }),
            )]),
        };
        assert_eq!(
            walk_parents_nofollow_with(&not_dir, &segs(&["notadir"])).unwrap_err(),
            BridgeError::InsecurePath
        );
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum AcquireFailPoint {
        None,
        DirFlockContended,
        DirFlockErr,
        CreateLockErr,
        ReadStatErr,
        ReadStatNone,
        ReadBootIdErr,
        SerializeErr,
        WriteOwnerErr,
        PostOwnerWriteErr,
        PostOwnerTamperLockThenErr,
    }

    struct FakeAcquireBackend {
        fail_point: AcquireFailPoint,
        nonce: String,
    }

    impl AcquireBackend for FakeAcquireBackend {
        fn check_pidfd_supported(&self) -> Result<(), BridgeError> {
            Ok(())
        }
        fn host_pid(&self) -> u32 {
            unsafe { libc::getpid() as u32 }
        }
        fn random_nonce(&self) -> Result<String, BridgeError> {
            Ok(self.nonce.clone())
        }
        fn try_flock_inst_dir(&self, inst_dir: &PinnedRuntimeDir) -> Result<bool, BridgeError> {
            match self.fail_point {
                AcquireFailPoint::DirFlockContended => Ok(false),
                AcquireFailPoint::DirFlockErr => Err(BridgeError::SystemCallFailed),
                _ => inst_dir.try_flock_exclusive(),
            }
        }
        fn create_lock_file(
            &self,
            inst_dir: &PinnedRuntimeDir,
            name: &str,
        ) -> Result<(OwnedFd, (u64, u64)), BridgeError> {
            if self.fail_point == AcquireFailPoint::CreateLockErr {
                return Err(BridgeError::IoFailed);
            }
            inst_dir.create_exclusive_lock_file(name)
        }
        fn read_host_proc_stat(&self, pid: u32) -> Result<Option<LiveProcStat>, BridgeError> {
            match self.fail_point {
                AcquireFailPoint::ReadStatErr => Err(BridgeError::IoFailed),
                AcquireFailPoint::ReadStatNone => Ok(None),
                _ => read_proc_stat_raw(pid),
            }
        }
        fn read_boot_id(&self) -> Result<String, BridgeError> {
            if self.fail_point == AcquireFailPoint::ReadBootIdErr {
                return Err(BridgeError::UnsupportedPlatform);
            }
            read_boot_id_raw()
        }
        fn serialize_owner_ledger(&self, ledger: &OwnerLedger) -> Result<Vec<u8>, BridgeError> {
            if self.fail_point == AcquireFailPoint::SerializeErr {
                return Err(BridgeError::IoFailed);
            }
            serde_json::to_vec(ledger).map_err(|_| BridgeError::IoFailed)
        }
        fn write_owner_ledger(
            &self,
            inst_dir: &PinnedRuntimeDir,
            name: &str,
            bytes: &[u8],
            residuals: Option<&Mutex<Vec<ResidualProcess>>>,
        ) -> Result<(u64, u64), BridgeError> {
            if self.fail_point == AcquireFailPoint::WriteOwnerErr {
                return Err(BridgeError::IoFailed);
            }
            inst_dir.write_atomic_ledger_with_residuals(name, bytes, residuals)
        }
        fn post_owner_write_hook(&self, inst_dir: &PinnedRuntimeDir) -> Result<(), BridgeError> {
            match self.fail_point {
                AcquireFailPoint::PostOwnerWriteErr => Err(BridgeError::SystemCallFailed),
                AcquireFailPoint::PostOwnerTamperLockThenErr => {
                    // Replace `instance.lock` with a foreign inode so `safe_unlinkat`
                    // refuses to delete it and `safe_rmdir_child` fails -> triggers
                    // rollback residual recording!
                    let _ = inst_dir.write_atomic_ledger("instance.lock", b"foreign");
                    Err(BridgeError::IoFailed)
                }
                _ => Ok(()),
            }
        }
    }

    /// B5 regression: every failure point after `BridgeRuntimeInstance::acquire`
    /// creates the instance directory MUST roll back cleanly (0 leftover dirs,
    /// files, locks, or FDs), and rollback failure MUST record
    /// `ResidualReason::AcquireRollbackFailed` and return `LedgerInconsistent`.
    #[test]
    fn b5_acquire_failure_rolls_back_all_artifacts_and_records_rollback_residual() {
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let tmp = make_secure_tempdir();
        let rt_path = tmp.path().join("rt_b5");
        let env_id = "env_b5";
        let env_hash = &sha256_hex(env_id.as_bytes())[..12];
        let exe_di = (42u64, 9001u64);

        let single_threaded = std::env::var("RUST_TEST_THREADS").as_deref() == Ok("1");
        let fds_before = count_proc_self_fds();

        // Run 4 rounds across all 9 failure points (36 failed acquires) to prove
        // zero leftover directories/files/locks and zero FD leaks.
        for round in 0..4usize {
            for (idx, fp) in [
                AcquireFailPoint::DirFlockContended,
                AcquireFailPoint::DirFlockErr,
                AcquireFailPoint::CreateLockErr,
                AcquireFailPoint::ReadStatErr,
                AcquireFailPoint::ReadStatNone,
                AcquireFailPoint::ReadBootIdErr,
                AcquireFailPoint::SerializeErr,
                AcquireFailPoint::WriteOwnerErr,
                AcquireFailPoint::PostOwnerWriteErr,
            ]
            .into_iter()
            .enumerate()
            {
                let backend = FakeAcquireBackend {
                    fail_point: fp,
                    nonce: format!("r{round}fail0{idx}"),
                };
                let residuals = Mutex::new(Vec::new());
                let res = BridgeRuntimeInstance::acquire_with(
                    &backend,
                    Some(&rt_path),
                    None,
                    env_id,
                    exe_di,
                    Some(&residuals),
                );
                assert!(
                    res.is_err(),
                    "round {round} fail point #{idx} must return Err"
                );
                assert!(
                    residuals.lock().unwrap().is_empty(),
                    "clean rollback at fail point #{idx} must have 0 rollback residuals"
                );

                let env_dir_path = rt_path.join(env_hash);
                let remaining: Vec<_> = std::fs::read_dir(&env_dir_path)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect();
                assert!(
                    remaining.is_empty(),
                    "round {round} fail point #{idx} left behind entries: {remaining:?}"
                );
            }
        }
        let fds_after_clean = count_proc_self_fds();
        if single_threaded {
            assert_eq!(fds_after_clean, fds_before, "36 failed acquires leaked FDs");
        } else {
            assert!(
                fds_after_clean < fds_before + 16,
                "36 failed acquires leaked FDs (before={fds_before}, after={fds_after_clean})"
            );
        }

        // Rollback failure path: foreign-inode replacement of `instance.lock` before rollback.
        let backend_rb_fail = FakeAcquireBackend {
            fail_point: AcquireFailPoint::PostOwnerTamperLockThenErr,
            nonce: "rberr001".to_owned(),
        };
        let rb_residuals = Mutex::new(Vec::new());
        let err = match BridgeRuntimeInstance::acquire_with(
            &backend_rb_fail,
            Some(&rt_path),
            None,
            env_id,
            exe_di,
            Some(&rb_residuals),
        ) {
            Ok(_) => panic!("rollback failure test must return Err"),
            Err(e) => e,
        };
        assert_eq!(err, BridgeError::LedgerInconsistent);
        assert_eq!(
            *rb_residuals.lock().unwrap(),
            vec![ResidualProcess {
                pid: unsafe { libc::getpid() as u32 },
                reason: ResidualReason::AcquireRollbackFailed,
            }]
        );
        let fds_after_rb = count_proc_self_fds();
        if single_threaded {
            assert_eq!(
                fds_after_rb, fds_before,
                "rollback failure must still close all FDs"
            );
        } else {
            assert!(
                fds_after_rb < fds_before + 16,
                "rollback failure leaked FDs (before={fds_before}, after={fds_after_rb})"
            );
        }
        // Verify foreign-inode `instance.lock` was NOT unlinked by rollback.
        let leftover_dir = rt_path
            .join(env_hash)
            .join(format!("d{}-rberr001", unsafe { libc::getpid() }));
        assert!(leftover_dir.join("instance.lock").exists());
        assert!(!leftover_dir.join("owner.json").exists());
    }

    /// Non-blocking hardening regressions:
    /// 1. `BridgeRuntimeInstance::shutdown` surfaces `safe_unlinkat`/`safe_rmdir_child`
    ///    inconsistencies instead of silently ignoring errors.
    /// 2. `run_reaper_loop` bounded `EINTR` retry semantics (at most 1 immediate retry
    ///    per 20ms cycle; 2nd `EINTR` defers to next cycle without tripping `WaitpidError`).
    /// 3. `WipeVecGuard` explicitly zeroes its raw Hello buffer on drop.
    #[test]
    fn nonblocking_shutdown_cleanup_residual_reaper_eintr_and_hello_wipe() {
        // Real `BridgeRuntimeInstance` (both flocks) + `McpBridgeHost` + pinned
        // dirs + a tokio runtime: serialize against the fork / flock / FD-count
        // tests. Taken here, outside any runtime, so `blocking_lock()` is legal
        // even though the body later runs `rt_tokio.block_on(..)` under the guard.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let tmp = make_secure_tempdir();

        // 1. `BridgeRuntimeInstance::shutdown` error observability on foreign-inode `owner.json`.
        let rt_nb = tmp.path().join("rt_nb");
        let exe_di = (42u64, 9001u64);
        let backend = FakeAcquireBackend {
            fail_point: AcquireFailPoint::None,
            nonce: "shut0001".to_owned(),
        };
        let inst = BridgeRuntimeInstance::acquire_with(
            &backend,
            Some(&rt_nb),
            None,
            "env_nb",
            exe_di,
            None,
        )
        .unwrap();
        // Replace `owner.json` with a foreign inode before calling `shutdown(false)`.
        let _ = inst
            .inst_dir()
            .write_atomic_ledger("owner.json", b"{\"foreign\":true}")
            .unwrap();
        assert_eq!(
            inst.shutdown(false).unwrap_err(),
            BridgeError::LedgerInconsistent,
            "shutdown MUST surface safe_unlinkat InodeMismatch as LedgerInconsistent"
        );
        let inst_path = rt_nb
            .join(&sha256_hex(b"env_nb")[..12])
            .join(inst.inst_dir_name());
        assert!(
            inst_path.join("owner.json").exists(),
            "foreign owner.json must NOT be deleted"
        );
        drop(inst);

        // 1b. `McpBridgeHost::shutdown()` surfaces `runtime_cleanup_inconsistent` and
        //     `ResidualReason::RuntimeCleanupFailed` when owned runtime cleanup fails.
        let rt_nb_host = tmp.path().join("rt_nb_host");
        let mut nb_cfg =
            BridgeHostConfig::new("env_nb_host", "acct", 1, std::env::current_exe().unwrap());
        nb_cfg.runtime_dir = Some(rt_nb_host);
        let nb_host = McpBridgeHost::new(nb_cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
        let _ = nb_host
            .runtime_instance()
            .inst_dir()
            .write_atomic_ledger("owner.json", b"{\"foreign\":true}")
            .unwrap();
        let rt_tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let shut_report = rt_tokio.block_on(nb_host.shutdown());
        assert!(
            shut_report.runtime_cleanup_inconsistent,
            "McpBridgeHost::shutdown MUST surface runtime_cleanup_inconsistent"
        );
        assert!(shut_report.residual_pids.contains(&ResidualProcess {
            pid: nb_host.runtime_instance().owner_identity().pid,
            reason: ResidualReason::RuntimeCleanupFailed,
        }));

        // 2. `run_reaper_loop` bounded `EINTR` retry semantics:
        //    - pid 2001: [EINTR, Exited(0)] -> reaped in 2 calls within cycle 1.
        //    - pid 2002: [EINTR, EINTR, Exited(0)] -> bounded to 2 calls in cycle 1,
        //      deferred to next 20ms cycle, reaped on call 3 without tripping `WaitpidError`.
        let rt_eintr = tmp.path().join("rt_eintr");
        let pinned_root = PinnedRuntimeDir::open_or_create_0700(&rt_eintr).unwrap();
        let inst_dir = Arc::new(
            pinned_root
                .create_exclusive_subdir_0700("d1-eintr")
                .unwrap(),
        );
        let l1 = inst_dir
            .write_atomic_ledger("b20010001.pid.json", b"{}")
            .unwrap();
        let l2 = inst_dir
            .write_atomic_ledger("b20020002.pid.json", b"{}")
            .unwrap();

        let rb = FakeReaperBackend::new();
        {
            let mut ws = rb.wait_script.lock().unwrap();
            ws.insert(
                2001,
                VecDeque::from([Err(libc::EINTR), Ok(WaitOutcome::Exited(0))]),
            );
            ws.insert(
                2002,
                VecDeque::from([
                    Err(libc::EINTR),
                    Err(libc::EINTR),
                    Ok(WaitOutcome::Exited(0)),
                ]),
            );
        }
        let wait_calls = Arc::clone(&rb.wait_calls);

        let (tx, rx) = mpsc::sync_channel(16);
        let residuals = Arc::new(Mutex::new(Vec::new()));
        let fallback = Arc::new(LockFreeHandoffResiduals::new());
        let mk_ticket = |pid: u32, name: &str, di: (u64, u64)| ReapTicket {
            pid,
            expected_starttime_ticks: 10,
            inst_dir: Arc::clone(&inst_dir),
            ledger_name: name.into(),
            ledger_dev_ino: di,
            reaped_by_host: Arc::new(AtomicBool::new(false)),
            ledger_claimed: Arc::new(AtomicBool::new(false)),
            retain_ledger: Arc::new(AtomicBool::new(false)),
            enqueued_at: Instant::now(),
            consecutive_wait_errors: 0,
            slow_notified: false,
        };
        tx.send(SpawnerCommand::Reap(mk_ticket(
            2001,
            "b20010001.pid.json",
            l1,
        )))
        .unwrap();
        tx.send(SpawnerCommand::Reap(mk_ticket(
            2002,
            "b20020002.pid.json",
            l2,
        )))
        .unwrap();
        let (reply_tx, mut reply_rx) = oneshot::channel();
        tx.send(SpawnerCommand::DrainAndStop {
            deadline: Instant::now() + Duration::from_millis(250),
            reply_tx,
        })
        .unwrap();

        let started = Instant::now();
        run_reaper_loop(
            rx,
            rb,
            Arc::clone(&residuals),
            Arc::clone(&fallback),
            Arc::new(ReaperStopSignal::new()),
        );
        let elapsed = started.elapsed();
        let report = reply_rx.try_recv().unwrap();

        assert!(report.residual_pids.is_empty());
        assert_eq!(
            wait_calls.load(Ordering::SeqCst),
            5,
            "2 calls for pid 2001 + 2 calls in cycle 1 + 1 call in cycle 2 for pid 2002"
        );
        assert!(
            elapsed >= Duration::from_millis(10),
            "double EINTR must defer to next 20ms cycle instead of hot-looping (took {elapsed:?})"
        );
        assert!(!rt_eintr.join("d1-eintr/b20010001.pid.json").exists());
        assert!(!rt_eintr.join("d1-eintr/b20020002.pid.json").exists());

        // 3. `WipeVecGuard` explicitly zeroes its backing bytes.
        let mut raw = b"{\"type\":\"hello\",\"capability\":\"super_secret_cap_123\"}".to_vec();
        wipe_bytes(&mut raw);
        assert!(raw.iter().all(|&b| b == 0));

        let mut guard = WipeVecGuard(b"{\"capability\":\"secret_hello_frame\"}".to_vec());
        assert!(guard.as_slice().starts_with(b"{\"capability\""));
        wipe_bytes(&mut guard.0);
        assert!(guard.as_slice().iter().all(|&b| b == 0));
        drop(guard);
    }

    /// B3-1 regression: ALL `Drop` chains (`InstanceAcquireRollbackGuard::drop`,
    /// `OwnedBridgeProcess::drop` / `emergency_teardown_with` on `Exited`) MUST
    /// NEVER acquire blocking `Mutex::lock()` or perform synchronous `safe_unlinkat`
    /// / `safe_rmdir_child` I/O. Everything requiring locks or filesystem unlink
    /// is handed off to the reaper via `try_send`, and fallback residual recording
    /// is strictly lock-free.
    #[tokio::test]
    async fn b3_1_drop_rollback_guard_and_exited_process_strictly_nonblocking_and_handoff() {
        // `create_exclusive_lock_file` (real flock) + pinned dirs + reaper
        // threads: serialize against the fork / flock / FD-count tests.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.lock().await;
        let tmp = make_secure_tempdir();
        let host_pid = unsafe { libc::getpid() as u32 };

        // --- Part 1: `InstanceAcquireRollbackGuard::drop` under held `residuals` mutex (no reaper) ---
        let rt1 = tmp.path().join("rt_b3_1_nomux");
        let root1 = PinnedRuntimeDir::open_or_create_0700(&rt1).unwrap();
        let env1 = root1.open_or_create_subdir_0700("env1").unwrap();
        let inst1 = Arc::new(env1.create_exclusive_subdir_0700("d1-drop01").unwrap());
        let (lock1_fd, lock1_di) = inst1.create_exclusive_lock_file("instance.lock").unwrap();
        let owner1_di = inst1.write_atomic_ledger("owner.json", b"{}").unwrap();
        let res1 = Arc::new(Mutex::new(Vec::<ResidualProcess>::new()));
        let fb1 = Arc::new(LockFreeHandoffResiduals::new());

        let lb1 = Arc::new(std::sync::Barrier::new(2));
        let rb1 = Arc::new(std::sync::Barrier::new(2));
        let holder1 = std::thread::spawn({
            let m = Arc::clone(&res1);
            let lb = Arc::clone(&lb1);
            let rb = Arc::clone(&rb1);
            move || {
                let _g = m.lock().unwrap();
                lb.wait();
                rb.wait();
            }
        });
        lb1.wait();

        let mut failed1 = false;
        let started1 = Instant::now();
        {
            let guard = InstanceAcquireRollbackGuard {
                env_dir: Some(env1),
                inst_dir_name: "d1-drop01".into(),
                inst_dir: Some(Arc::clone(&inst1)),
                lock_fd: Some(lock1_fd),
                lock_dev_ino: Some(lock1_di),
                owner_ledger_dev_ino: Some(owner1_di),
                host_pid,
                rollback_residuals: Some(res1.as_ref()),
                handoff_residuals: None,
                handoff_fallback: Some(Arc::clone(&fb1)),
                reaper_tx: None,
                rollback_failed: &mut failed1,
                committed: false,
            };
            drop(guard);
        }
        let elapsed1 = started1.elapsed();
        rb1.wait();
        holder1.join().unwrap();

        assert!(
            elapsed1 < Duration::from_millis(50),
            "InstanceAcquireRollbackGuard::drop MUST NOT block on contended residuals mutex (took {elapsed1:?})"
        );
        assert!(failed1);
        // Zero synchronous unlink/rmdir in Drop: files remain conservatively for startup sweep.
        assert!(rt1.join("env1/d1-drop01/owner.json").exists());
        assert!(rt1.join("env1/d1-drop01/instance.lock").exists());
        let mut drained1 = Vec::new();
        fb1.drain_into(&mut drained1);
        assert!(drained1.contains(&ResidualProcess {
            pid: host_pid,
            reason: ResidualReason::AcquireRollbackFailed,
        }));

        // --- Part 2: `InstanceAcquireRollbackGuard::drop` with live reaper channel ---
        let rt2 = tmp.path().join("rt_b3_1_reaper");
        let root2 = PinnedRuntimeDir::open_or_create_0700(&rt2).unwrap();
        let env2 = root2.open_or_create_subdir_0700("env2").unwrap();
        let inst2 = Arc::new(env2.create_exclusive_subdir_0700("d2-drop02").unwrap());
        let (lock2_fd, lock2_di) = inst2.create_exclusive_lock_file("instance.lock").unwrap();
        let owner2_di = inst2.write_atomic_ledger("owner.json", b"{}").unwrap();
        let res2 = Arc::new(Mutex::new(Vec::<ResidualProcess>::new()));
        let fb2 = Arc::new(LockFreeHandoffResiduals::new());
        let (rtx2, rrx2) = mpsc::sync_channel(8);
        let reaper2 = std::thread::spawn({
            let r = Arc::clone(&res2);
            let f = Arc::clone(&fb2);
            move || {
                run_reaper_loop(
                    rrx2,
                    FakeReaperBackend::new(),
                    r,
                    f,
                    Arc::new(ReaperStopSignal::new()),
                )
            }
        });

        let mut failed2 = false;
        let started2 = Instant::now();
        {
            let guard = InstanceAcquireRollbackGuard {
                env_dir: Some(env2),
                inst_dir_name: "d2-drop02".into(),
                inst_dir: Some(inst2),
                lock_fd: Some(lock2_fd),
                lock_dev_ino: Some(lock2_di),
                owner_ledger_dev_ino: Some(owner2_di),
                host_pid,
                rollback_residuals: None,
                handoff_residuals: Some(Arc::clone(&res2)),
                handoff_fallback: Some(Arc::clone(&fb2)),
                reaper_tx: Some(rtx2.clone()),
                rollback_failed: &mut failed2,
                committed: false,
            };
            drop(guard);
        }
        let elapsed2 = started2.elapsed();
        assert!(elapsed2 < Duration::from_millis(50));
        assert!(!failed2);

        let (reply_tx2, reply_rx2) = oneshot::channel();
        rtx2.send(SpawnerCommand::DrainAndStop {
            deadline: Instant::now() + Duration::from_millis(200),
            reply_tx: reply_tx2,
        })
        .unwrap();
        let rep2 = reply_rx2.await.unwrap();
        reaper2.join().unwrap();
        assert!(rep2.residual_pids.is_empty());
        assert!(
            !rt2.join("env2/d2-drop02").exists(),
            "reaper RollbackAcquire must unlink owner.json/instance.lock and rmdir dir off-thread"
        );

        // --- Part 3: `InstanceAcquireRollbackGuard::drop` with FULL and DISCONNECTED channels ---
        for (label, disconnect) in [("full", false), ("disconnected", true)] {
            let rt3 = tmp.path().join(format!("rt_b3_1_{label}"));
            let root3 = PinnedRuntimeDir::open_or_create_0700(&rt3).unwrap();
            let env3 = root3.open_or_create_subdir_0700("env3").unwrap();
            let inst3 = Arc::new(env3.create_exclusive_subdir_0700("d3-drop03").unwrap());
            let (lock3_fd, lock3_di) = inst3.create_exclusive_lock_file("instance.lock").unwrap();
            let owner3_di = inst3.write_atomic_ledger("owner.json", b"{}").unwrap();
            let res3 = Arc::new(Mutex::new(Vec::<ResidualProcess>::new()));
            let fb3 = Arc::new(LockFreeHandoffResiduals::new());

            let (tx3, rx3) = mpsc::sync_channel(1);
            let _keep_rx3 = if disconnect {
                drop(rx3);
                None
            } else {
                tx3.try_send(SpawnerCommand::StopNonBlocking {
                    deadline: Instant::now() + Duration::from_secs(10),
                    owned_runtime: None,
                })
                .unwrap();
                Some(rx3)
            };

            let mut failed3 = false;
            {
                let guard = InstanceAcquireRollbackGuard {
                    env_dir: Some(env3),
                    inst_dir_name: "d3-drop03".into(),
                    inst_dir: Some(inst3),
                    lock_fd: Some(lock3_fd),
                    lock_dev_ino: Some(lock3_di),
                    owner_ledger_dev_ino: Some(owner3_di),
                    host_pid,
                    rollback_residuals: None,
                    handoff_residuals: Some(Arc::clone(&res3)),
                    handoff_fallback: Some(Arc::clone(&fb3)),
                    reaper_tx: Some(tx3),
                    rollback_failed: &mut failed3,
                    committed: false,
                };
                drop(guard);
            }
            assert!(failed3, "{label}: rollback_failed must be true");
            assert!(
                rt3.join("env3/d3-drop03/owner.json").exists(),
                "{label}: ledger must stay intact on handoff failure"
            );
            let mut got = res3.lock().unwrap().clone();
            fb3.drain_into(&mut got);
            assert!(
                got.contains(&ResidualProcess {
                    pid: host_pid,
                    reason: ResidualReason::ReaperHandoffFailed,
                }),
                "{label}: must record ReaperHandoffFailed"
            );
            assert!(
                got.contains(&ResidualProcess {
                    pid: host_pid,
                    reason: ResidualReason::AcquireRollbackFailed,
                }),
                "{label}: must record AcquireRollbackFailed"
            );
        }

        // --- Part 4: `OwnedBridgeProcess::emergency_teardown_with` on `waitpid(WNOHANG) == Exited` ---
        // MUST NOT unlink synchronously in Drop; hands off `UnlinkLedger` to reaper!
        let rt4 = tmp.path().join("rt_b3_1_exited");
        let root4 = PinnedRuntimeDir::open_or_create_0700(&rt4).unwrap();
        let inst4 = Arc::new(root4.create_exclusive_subdir_0700("d4-exit").unwrap());
        let l4_di = inst4
            .write_atomic_ledger("b40000001.pid.json", b"{}")
            .unwrap();
        let res4 = Arc::new(Mutex::new(Vec::<ResidualProcess>::new()));
        let fb4 = Arc::new(LockFreeHandoffResiduals::new());
        let (tx4, rx4) = mpsc::sync_channel(4);

        let exited_backend = FakeReaperBackend::new();
        exited_backend
            .wait_script
            .lock()
            .unwrap()
            .insert(4001, VecDeque::from([Ok(WaitOutcome::Exited(0))]));
        let proc4 = OwnedBridgeProcess::new(
            4001,
            11,
            Arc::clone(&inst4),
            "b40000001.pid.json".into(),
            l4_di,
            tx4.clone(),
            Arc::clone(&res4),
            Arc::clone(&fb4),
            None,
            None,
        );
        proc4.emergency_teardown_with(&exited_backend);
        assert!(
            rt4.join("d4-exit/b40000001.pid.json").exists(),
            "Drop/emergency_teardown_with on Exited MUST NOT unlink ledger synchronously!"
        );

        // Now let reaper consume the queued `UnlinkLedger` and remove it off-thread.
        let (reply_tx4, reply_rx4) = oneshot::channel();
        tx4.send(SpawnerCommand::DrainAndStop {
            deadline: Instant::now() + Duration::from_millis(200),
            reply_tx: reply_tx4,
        })
        .unwrap();
        run_reaper_loop(
            rx4,
            FakeReaperBackend::new(),
            Arc::clone(&res4),
            Arc::clone(&fb4),
            Arc::new(ReaperStopSignal::new()),
        );
        let rep4 = reply_rx4.await.unwrap();
        assert!(rep4.residual_pids.is_empty());
        assert!(
            !rt4.join("d4-exit/b40000001.pid.json").exists(),
            "reaper must unlink ledger off-thread on UnlinkLedger"
        );

        // On FULL or DISCONNECTED channel when `waitpid == Exited` AND `residuals` mutex held:
        // Drop MUST NOT block, MUST retain ledger, and MUST record `ReaperHandoffFailed` lock-free!
        for (label, disconnect) in [("full", false), ("disconnected", true)] {
            let lname = format!("b4000000_{label}.pid.json");
            let ldi = inst4.write_atomic_ledger(&lname, b"{}").unwrap();
            let res_c = Arc::new(Mutex::new(Vec::<ResidualProcess>::new()));
            let fb_c = Arc::new(LockFreeHandoffResiduals::new());
            let (tx_c, rx_c) = mpsc::sync_channel(1);
            let _keep_rx = if disconnect {
                drop(rx_c);
                None
            } else {
                tx_c.try_send(SpawnerCommand::StopNonBlocking {
                    deadline: Instant::now() + Duration::from_secs(10),
                    owned_runtime: None,
                })
                .unwrap();
                Some(rx_c)
            };

            let backend_c = FakeReaperBackend::new();
            let pid_c = if disconnect { 4003 } else { 4002 };
            backend_c
                .wait_script
                .lock()
                .unwrap()
                .insert(pid_c, VecDeque::from([Ok(WaitOutcome::Exited(0))]));
            let proc_c = OwnedBridgeProcess::new(
                pid_c,
                12,
                Arc::clone(&inst4),
                lname.clone(),
                ldi,
                tx_c,
                Arc::clone(&res_c),
                Arc::clone(&fb_c),
                None,
                None,
            );

            let lb = Arc::new(std::sync::Barrier::new(2));
            let rb = Arc::new(std::sync::Barrier::new(2));
            let holder = std::thread::spawn({
                let m = Arc::clone(&res_c);
                let lb = Arc::clone(&lb);
                let rb = Arc::clone(&rb);
                move || {
                    let _g = m.lock().unwrap();
                    lb.wait();
                    rb.wait();
                }
            });
            lb.wait();
            let started = Instant::now();
            proc_c.emergency_teardown_with(&backend_c);
            let elapsed = started.elapsed();
            rb.wait();
            holder.join().unwrap();

            assert!(elapsed < Duration::from_millis(50));
            assert!(
                rt4.join("d4-exit").join(&lname).exists(),
                "{label}: ledger must stay on disk when UnlinkLedger handoff fails"
            );
            let mut got = res_c.lock().unwrap().clone();
            fb_c.drain_into(&mut got);
            assert!(
                got.contains(&ResidualProcess {
                    pid: pid_c,
                    reason: ResidualReason::ReaperHandoffFailed,
                }),
                "{label}: Exited UnlinkLedger failure must record ReaperHandoffFailed"
            );
        }
    }

    /// B3-2 regression: `CleanupGrant`, `CleanupHost`, `StopNonBlocking`,
    /// `DrainAndStop`, and `BridgeRuntimeCleanupHandoff::try_handoff_shutdown`
    /// MUST NEVER silently discard `Full` or `Disconnected` `try_send` errors.
    /// Every failure records `ResidualReason::ReaperHandoffFailed` lock-free,
    /// retains ledgers on disk, and reconciles stale grants/quotas cleanly.
    #[tokio::test]
    async fn b3_2_handoff_full_and_disconnected_never_silently_dropped() {
        // Several real `McpBridgeHost`s / `BridgeRuntimeInstance`s hold both
        // production flocks while their off-thread reapers run: serialize
        // against the fork / flock / FD-count tests.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.lock().await;
        let tmp = make_secure_tempdir();

        // --- Part 1: `CleanupGrant` Full & Disconnected (contended grants/quotas + residuals) ---
        for (label, disconnect) in [("full", false), ("disconnected", true)] {
            let rt_dir = tmp.path().join(format!("rt_b3_2_cg_{label}"));
            let mut cfg =
                BridgeHostConfig::new("env_b3_2_cg", "acct", 1, std::env::current_exe().unwrap());
            cfg.runtime_dir = Some(rt_dir.clone());
            let host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).unwrap();

            let (tx, rx) = mpsc::sync_channel(1);
            let _keep_rx = if disconnect {
                drop(rx);
                None
            } else {
                tx.try_send(SpawnerCommand::StopNonBlocking {
                    deadline: Instant::now() + Duration::from_secs(10),
                    owned_runtime: None,
                })
                .unwrap();
                Some(rx)
            };

            let inst_dir = host.runtime_instance().inst_dir();
            let lname = format!("b5000001_{label}.pid.json");
            let ldi = inst_dir.write_atomic_ledger(&lname, b"{}").unwrap();
            let pid = if disconnect { 999_502 } else { 999_501 };
            let proc = Arc::new(OwnedBridgeProcess::new(
                pid,
                55,
                Arc::clone(&inst_dir),
                lname.clone(),
                ldi,
                tx,
                Arc::clone(&host.reaper_residuals),
                Arc::clone(&host.handoff_fallback),
                None,
                None,
            ));

            {
                let mut q = host.quotas.lock().unwrap();
                q.active_total = 1;
                q.pending_total = 1;
                q.active_per_parent.insert("ses_cg".into(), 1);
                q.pending_per_parent.insert("ses_cg".into(), 1);
            }
            let (revoke_tx, _revoke_rx) = watch::channel(None);
            let grant = Arc::new(BridgeGrantState {
                context: BridgeSessionContext {
                    bridge_id: format!("brg_cg_{label}"),
                    parent_session_id: "ses_cg".into(),
                    environment_id: "env_b3_2_cg".into(),
                    system_account: "acct".into(),
                    connection_generation: 1,
                },
                expected_pid: pid,
                expected_starttime_ticks: 55,
                capability_hash: [0u8; 32],
                handshake_deadline: Instant::now() + Duration::from_secs(5),
                phase: AtomicU8::new(PHASE_AWAITING_HANDSHAKE),
                pending_quota_released: AtomicBool::new(false),
                active_quota_released: AtomicBool::new(false),
                cleanup_handoff_failed: AtomicBool::new(false),
                revoke_tx,
                process: Arc::clone(&proc),
                session_abort: OnceLock::new(),
                session_task: Mutex::new(None),
            });
            host.grants
                .lock()
                .unwrap()
                .insert(format!("brg_cg_{label}"), Arc::clone(&grant));

            let handle = BridgeGrantHandle {
                grant: Arc::clone(&grant),
                grants_map: Arc::clone(&host.grants),
                quotas: Arc::clone(&host.quotas),
            };

            let lb = Arc::new(std::sync::Barrier::new(2));
            let rb = Arc::new(std::sync::Barrier::new(2));
            let holder = std::thread::spawn({
                let gm = Arc::clone(&host.grants);
                let qm = Arc::clone(&host.quotas);
                let rm = Arc::clone(&host.reaper_residuals);
                let lb = Arc::clone(&lb);
                let rb = Arc::clone(&rb);
                move || {
                    let _g1 = gm.lock().unwrap();
                    let _g2 = qm.lock().unwrap();
                    let _g3 = rm.lock().unwrap();
                    lb.wait();
                    rb.wait();
                }
            });
            lb.wait();
            let started = Instant::now();
            drop(handle);
            let elapsed = started.elapsed();
            rb.wait();
            holder.join().unwrap();

            assert!(
                elapsed < Duration::from_millis(50),
                "CleanupGrant {label}: Drop must stay non-blocking (took {elapsed:?})"
            );
            assert!(
                grant.cleanup_handoff_failed.load(Ordering::Acquire),
                "CleanupGrant {label}: must flag cleanup_handoff_failed"
            );
            assert!(
                host.residual_snapshot().contains(&ResidualProcess {
                    pid,
                    reason: ResidualReason::ReaperHandoffFailed,
                }),
                "CleanupGrant {label}: must record ReaperHandoffFailed lock-free"
            );

            // Reconciling / shutting down host must clean up stale grant & quotas cleanly
            // WITHOUT losing the `ReaperHandoffFailed` residual AND retaining ledgers!
            let report = host.shutdown().await;
            assert!(
                host.grants.lock().unwrap().is_empty(),
                "CleanupGrant {label}: reconcile must remove stale closed grant"
            );
            assert_eq!(host.quotas.lock().unwrap().active_total, 0);
            assert_eq!(host.quotas.lock().unwrap().pending_total, 0);
            assert!(
                report.residual_pids.contains(&ResidualProcess {
                    pid,
                    reason: ResidualReason::ReaperHandoffFailed,
                }),
                "CleanupGrant {label}: shutdown report must surface ReaperHandoffFailed"
            );
            let inst_path = rt_dir
                .join(&sha256_hex(b"env_b3_2_cg")[..12])
                .join(host.runtime_instance().inst_dir_name());
            assert!(
                inst_path.join(&lname).exists(),
                "CleanupGrant {label}: bridge ledger must be retained on handoff failure"
            );
            assert!(
                inst_path.join("owner.json").exists(),
                "CleanupGrant {label}: owner.json must be retained when residuals exist"
            );
        }

        // --- Part 2: `CleanupHost` Full & Disconnected (contended `host.grants` during `McpBridgeHost::drop`) ---
        for (label, disconnect) in [("full", false), ("disconnected", true)] {
            let rt_dir = tmp.path().join(format!("rt_b3_2_ch_{label}"));
            let mut cfg =
                BridgeHostConfig::new("env_b3_2_ch", "acct", 1, std::env::current_exe().unwrap());
            cfg.runtime_dir = Some(rt_dir.clone());
            let mut host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
            let owner_pid = host.runtime_instance().owner_identity().pid;
            let inst_dir_name = host.runtime_instance().inst_dir_name().to_owned();
            let grants_arc = Arc::clone(&host.grants);
            let residuals_arc = Arc::clone(&host.reaper_residuals);
            let fallback_arc = Arc::clone(&host.handoff_fallback);
            let handoff_failed_arc = Arc::clone(&host.handoff_failed);

            // Replace `reaper_tx` with a genuinely Full or Disconnected channel.
            let (tx, rx) = mpsc::sync_channel(1);
            let _keep_rx = if disconnect {
                drop(rx);
                None
            } else {
                tx.try_send(SpawnerCommand::StopNonBlocking {
                    deadline: Instant::now() + Duration::from_secs(10),
                    owned_runtime: None,
                })
                .unwrap();
                Some(rx)
            };
            let orig_tx = std::mem::replace(&mut host.reaper_tx, tx);
            let _ = orig_tx.try_send(SpawnerCommand::StopNonBlocking {
                deadline: Instant::now() + Duration::from_millis(10),
                owned_runtime: None,
            });
            drop(orig_tx);

            let lb = Arc::new(std::sync::Barrier::new(2));
            let rb = Arc::new(std::sync::Barrier::new(2));
            let holder = std::thread::spawn({
                let gm = Arc::clone(&grants_arc);
                let rm = Arc::clone(&residuals_arc);
                let lb = Arc::clone(&lb);
                let rb = Arc::clone(&rb);
                move || {
                    let _g1 = gm.lock().unwrap();
                    let _g2 = rm.lock().unwrap();
                    lb.wait();
                    rb.wait();
                }
            });
            lb.wait();
            let started = Instant::now();
            drop(host);
            let elapsed = started.elapsed();
            rb.wait();
            holder.join().unwrap();

            assert!(
                elapsed < Duration::from_millis(50),
                "CleanupHost {label}: Drop must not block (took {elapsed:?})"
            );
            assert!(
                handoff_failed_arc.load(Ordering::Acquire),
                "CleanupHost {label}: handoff_failed flag must be set"
            );
            let mut got = residuals_arc.lock().unwrap().clone();
            fallback_arc.drain_into(&mut got);
            assert!(
                got.contains(&ResidualProcess {
                    pid: owner_pid,
                    reason: ResidualReason::ReaperHandoffFailed,
                }),
                "CleanupHost {label}: must record ReaperHandoffFailed for owner_pid"
            );
            let inst_path = rt_dir
                .join(&sha256_hex(b"env_b3_2_ch")[..12])
                .join(inst_dir_name);
            assert!(
                inst_path.join("owner.json").exists(),
                "CleanupHost {label}: owned runtime ledgers must be retained on handoff failure"
            );
        }

        // --- Part 3: `StopNonBlocking` Full & Disconnected (uncontended `grants` during `McpBridgeHost::drop`) ---
        for (label, disconnect) in [("full", false), ("disconnected", true)] {
            let rt_dir = tmp.path().join(format!("rt_b3_2_snb_{label}"));
            let mut cfg =
                BridgeHostConfig::new("env_b3_2_snb", "acct", 1, std::env::current_exe().unwrap());
            cfg.runtime_dir = Some(rt_dir.clone());
            let mut host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
            let owner_pid = host.runtime_instance().owner_identity().pid;
            let inst_dir_name = host.runtime_instance().inst_dir_name().to_owned();
            let residuals_arc = Arc::clone(&host.reaper_residuals);
            let fallback_arc = Arc::clone(&host.handoff_fallback);
            let handoff_failed_arc = Arc::clone(&host.handoff_failed);

            let (tx, rx) = mpsc::sync_channel(1);
            let _keep_rx = if disconnect {
                drop(rx);
                None
            } else {
                tx.try_send(SpawnerCommand::StopNonBlocking {
                    deadline: Instant::now() + Duration::from_secs(10),
                    owned_runtime: None,
                })
                .unwrap();
                Some(rx)
            };
            let orig_tx = std::mem::replace(&mut host.reaper_tx, tx);
            let _ = orig_tx.try_send(SpawnerCommand::StopNonBlocking {
                deadline: Instant::now() + Duration::from_millis(10),
                owned_runtime: None,
            });
            drop(orig_tx);

            let started = Instant::now();
            drop(host);
            let elapsed = started.elapsed();

            assert!(elapsed < Duration::from_millis(50));
            assert!(handoff_failed_arc.load(Ordering::Acquire));
            let mut got = residuals_arc.lock().unwrap().clone();
            fallback_arc.drain_into(&mut got);
            assert!(
                got.contains(&ResidualProcess {
                    pid: owner_pid,
                    reason: ResidualReason::ReaperHandoffFailed,
                }),
                "StopNonBlocking {label}: must record ReaperHandoffFailed"
            );
            let inst_path = rt_dir
                .join(&sha256_hex(b"env_b3_2_snb")[..12])
                .join(inst_dir_name);
            assert!(
                inst_path.join("owner.json").exists(),
                "StopNonBlocking {label}: owned runtime ledgers must be retained on handoff failure"
            );
        }

        // --- Part 4: Normal `McpBridgeHost::shutdown().await` + `drop(host)` MUST NOT false-positive,
        // and `shutdown().await` when `DrainAndStop` fails MUST record `ReaperHandoffFailed` ---
        let rt_ok = tmp.path().join("rt_b3_2_ok_shut");
        let mut cfg_ok =
            BridgeHostConfig::new("env_b3_2_ok", "acct", 1, std::env::current_exe().unwrap());
        cfg_ok.runtime_dir = Some(rt_ok);
        let host_ok = McpBridgeHost::new(cfg_ok, Arc::new(FailClosedBridgeHandler)).unwrap();
        let res_ok = Arc::clone(&host_ok.reaper_residuals);
        let fb_ok = Arc::clone(&host_ok.handoff_fallback);
        let hf_ok = Arc::clone(&host_ok.handoff_failed);
        let rep_ok = host_ok.shutdown().await;
        assert!(rep_ok.residual_pids.is_empty());
        drop(host_ok);
        assert!(
            !hf_ok.load(Ordering::Acquire),
            "post-shutdown Drop must NOT falsely flag handoff_failed"
        );
        let mut after_drop_ok = res_ok.lock().unwrap().clone();
        fb_ok.drain_into(&mut after_drop_ok);
        assert!(after_drop_ok.is_empty());

        let rt_das = tmp.path().join("rt_b3_2_das_fail");
        let mut cfg_das =
            BridgeHostConfig::new("env_b3_2_das", "acct", 1, std::env::current_exe().unwrap());
        cfg_das.runtime_dir = Some(rt_das.clone());
        let mut host_das = McpBridgeHost::new(cfg_das, Arc::new(FailClosedBridgeHandler)).unwrap();
        let owner_das = host_das.runtime_instance().owner_identity().pid;
        let dir_das = host_das.runtime_instance().inst_dir_name().to_owned();
        let (dead_tx, dead_rx) = mpsc::sync_channel(1);
        drop(dead_rx);
        let orig_das = std::mem::replace(&mut host_das.reaper_tx, dead_tx);
        let _ = orig_das.try_send(SpawnerCommand::StopNonBlocking {
            deadline: Instant::now() + Duration::from_millis(10),
            owned_runtime: None,
        });
        drop(orig_das);
        let rep_das = host_das.shutdown().await;
        assert!(
            rep_das.residual_pids.contains(&ResidualProcess {
                pid: owner_das,
                reason: ResidualReason::ReaperHandoffFailed,
            }),
            "DrainAndStop handoff failure must be reported in BridgeShutdownReport"
        );
        assert!(
            rt_das
                .join(&sha256_hex(b"env_b3_2_das")[..12])
                .join(dir_das)
                .join("owner.json")
                .exists(),
            "DrainAndStop failure must retain runtime ledgers"
        );

        // --- Part 5: `BridgeRuntimeCleanupHandoff::try_handoff_shutdown` Full, Disconnected, and Live ---
        let locked_exe = LockedBinary::current_exe().unwrap();
        for (label, disconnect) in [("full", false), ("disconnected", true)] {
            let rt_h = tmp.path().join(format!("rt_b3_2_ho_{label}"));
            let inst = Arc::new(
                BridgeRuntimeInstance::acquire(Some(&rt_h), None, "env_ho", &locked_exe).unwrap(),
            );
            let inst_name = inst.inst_dir_name().to_owned();
            let owner_pid = inst.owner_identity().pid;
            let res_h = Arc::new(Mutex::new(Vec::<ResidualProcess>::new()));
            let fb_h = Arc::new(LockFreeHandoffResiduals::new());
            let (tx, rx) = mpsc::sync_channel(1);
            let _keep_rx = if disconnect {
                drop(rx);
                None
            } else {
                tx.try_send(SpawnerCommand::StopNonBlocking {
                    deadline: Instant::now() + Duration::from_secs(10),
                    owned_runtime: None,
                })
                .unwrap();
                Some(rx)
            };
            let handoff =
                BridgeRuntimeCleanupHandoff::new(tx, Arc::clone(&res_h), Arc::clone(&fb_h));
            assert_eq!(
                handoff.try_handoff_shutdown(inst, false).unwrap_err(),
                BridgeError::IoFailed
            );
            let mut got = res_h.lock().unwrap().clone();
            fb_h.drain_into(&mut got);
            assert!(got.contains(&ResidualProcess {
                pid: owner_pid,
                reason: ResidualReason::ReaperHandoffFailed,
            }));
            assert!(
                rt_h.join(&sha256_hex(b"env_ho")[..12])
                    .join(inst_name)
                    .join("owner.json")
                    .exists()
            );
        }
    }

    /// Non-blocking regressions:
    /// 1. `write_atomic_ledger` post-rename `fstatat` failure attempts verified
    ///    cleanup by known `dev_ino`, refuses foreign inodes, and records
    ///    `ResidualReason::RuntimeCleanupFailed` when cleanup cannot proceed.
    /// 2. Handshake path's two `.ok().flatten()` (`verify_handshake_peer_proc_identity`)
    ///    are strictly fail-closed handshake rejections (never stale-sweep deletions).
    #[test]
    fn nonblocking_write_atomic_ledger_post_stat_failure_and_handshake_flatten_audit() {
        // Pinned directory + atomic ledger writes (real FDs): keep them out of
        // the FD-count tests' measurement windows.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let tmp = make_secure_tempdir();
        let dir_path = tmp.path().join("ledger_post_stat");
        let pinned = PinnedRuntimeDir::open_or_create_0700(&dir_path).unwrap();

        // 1a. Post-rename `fstatat` fails with `EIO` while our own inode is intact:
        //     cleaned up by known `dev_ino`, returns `LedgerInconsistent`, 0 residuals.
        let res_a = Mutex::new(Vec::new());
        let err_a = pinned
            .write_atomic_ledger_with_post_stat(
                "owner.json",
                b"{\"ok\":1}",
                |_dir_fd, _cname| Err(libc::EIO),
                Some(&res_a),
            )
            .unwrap_err();
        assert_eq!(err_a, BridgeError::LedgerInconsistent);
        assert!(
            !dir_path.join("owner.json").exists(),
            "post-rename fstatat failure must clean up our own inode"
        );
        assert!(res_a.lock().unwrap().is_empty());

        // 1b. Post-rename `fstatat` fails after a foreign inode swaps `owner.json`:
        //     must NOT delete foreign inode, must record `RuntimeCleanupFailed`.
        let res_b = Mutex::new(Vec::new());
        let foreign_src = dir_path.join("foreign_swap.tmp");
        let err_b = pinned
            .write_atomic_ledger_with_post_stat(
                "owner.json",
                b"{\"ok\":2}",
                |_dir_fd, _cname| {
                    std::fs::write(&foreign_src, b"foreign").unwrap();
                    std::fs::rename(&foreign_src, dir_path.join("owner.json")).unwrap();
                    Err(libc::EIO)
                },
                Some(&res_b),
            )
            .unwrap_err();
        assert_eq!(err_b, BridgeError::LedgerInconsistent);
        assert_eq!(
            std::fs::read(dir_path.join("owner.json")).unwrap(),
            b"foreign",
            "foreign inode must NOT be unlinked"
        );
        assert_eq!(
            *res_b.lock().unwrap(),
            vec![ResidualProcess {
                pid: unsafe { libc::getpid() as u32 },
                reason: ResidualReason::RuntimeCleanupFailed,
            }]
        );
        std::fs::remove_file(dir_path.join("owner.json")).unwrap();

        // 1c. Post-rename `fstatat` sees matching `(dev, ino)` with `st_nlink == 2`:
        //     cleans up our own inode and returns `LedgerInconsistent`.
        let res_c = Mutex::new(Vec::new());
        let err_c = pinned
            .write_atomic_ledger_with_post_stat(
                "owner.json",
                b"{\"ok\":3}",
                |dir_fd, cname| {
                    let mut st = fstatat_nofollow_raw(dir_fd, cname)?;
                    st.st_nlink = 2;
                    Ok(st)
                },
                Some(&res_c),
            )
            .unwrap_err();
        assert_eq!(err_c, BridgeError::LedgerInconsistent);
        assert!(
            !dir_path.join("owner.json").exists(),
            "nlink mismatch on own inode must clean up final file"
        );
        assert!(res_c.lock().unwrap().is_empty());

        // 2. Handshake `.ok().flatten()` fail-closed matrix (no semantic change).
        let good_exe = (77u64, 888u64);
        let good_stat = LiveProcStat {
            state: b'S',
            ppid: 1234,
            starttime_ticks: 9999,
        };
        assert!(verify_handshake_peer_proc_identity(
            Ok(Some(good_exe)),
            Ok(Some(good_stat.clone())),
            good_exe,
            1234,
            9999
        ));
        assert!(!verify_handshake_peer_proc_identity(
            Err(BridgeError::IoFailed),
            Ok(Some(good_stat.clone())),
            good_exe,
            1234,
            9999
        ));
        assert!(!verify_handshake_peer_proc_identity(
            Ok(None),
            Ok(Some(good_stat.clone())),
            good_exe,
            1234,
            9999
        ));
        assert!(!verify_handshake_peer_proc_identity(
            Ok(Some((77, 999))),
            Ok(Some(good_stat.clone())),
            good_exe,
            1234,
            9999
        ));
        assert!(!verify_handshake_peer_proc_identity(
            Ok(Some(good_exe)),
            Err(BridgeError::IoFailed),
            good_exe,
            1234,
            9999
        ));
        assert!(!verify_handshake_peer_proc_identity(
            Ok(Some(good_exe)),
            Ok(None),
            good_exe,
            1234,
            9999
        ));
        assert!(!verify_handshake_peer_proc_identity(
            Ok(Some(good_exe)),
            Ok(Some(LiveProcStat {
                state: b'Z',
                ..good_stat.clone()
            })),
            good_exe,
            1234,
            9999
        ));
        assert!(!verify_handshake_peer_proc_identity(
            Ok(Some(good_exe)),
            Ok(Some(LiveProcStat {
                ppid: 1,
                ..good_stat.clone()
            })),
            good_exe,
            1234,
            9999
        ));
        assert!(!verify_handshake_peer_proc_identity(
            Ok(Some(good_exe)),
            Ok(Some(LiveProcStat {
                starttime_ticks: 10000,
                ..good_stat
            })),
            good_exe,
            1234,
            9999
        ));
    }

    /// B3-2 regression: `DrainAndStop` hitting `Full` against a LIVE reaper
    /// whose channel holds non-stopping commands (`UnlinkLedger`/`Reap`) while
    /// `reaper_tx` stays alive MUST NEVER deadlock `McpBridgeHost::shutdown()`.
    /// Covers:
    /// 1. Transient `Full` -> bounded retry delivers `DrainAndStop` cleanly.
    /// 2. Persistent `Full` past retry budget -> out-of-band `ReaperStopSignal`
    ///    stops the live reaper once unblocked (even with live `reaper_tx` and
    ///    non-stopping commands), returning `ReaperHandoffFailed` + retained ledgers.
    /// 3. Wedged reaper past join budget -> bounded join prevents permanent hang.
    #[tokio::test]
    async fn b3_2_drain_and_stop_full_live_reaper_never_deadlocks() {
        struct GatedReaperBackend {
            entered: Arc<std::sync::Barrier>,
            release_gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
            gated_pid: u32,
            entered_once: AtomicBool,
        }

        impl ReaperBackend for GatedReaperBackend {
            fn kill_process_group(&self, _pgid: u32, _signal: i32) -> Result<(), i32> {
                Ok(())
            }
            fn kill_pid(&self, _pid: u32, _signal: i32) -> Result<(), i32> {
                Ok(())
            }
            fn waitpid_nohang(&self, pid: u32) -> Result<WaitOutcome, i32> {
                if pid == self.gated_pid && !self.entered_once.swap(true, Ordering::AcqRel) {
                    self.entered.wait();
                    let (lock, cvar) = &*self.release_gate;
                    let mut released = lock.lock().unwrap();
                    while !*released {
                        released = cvar.wait(released).unwrap();
                    }
                }
                Ok(WaitOutcome::Exited(0))
            }
            fn probe_alive(&self, _pid: u32, _expected_starttime: u64) -> ProbeOutcome {
                ProbeOutcome::Absent
            }
        }

        // Real `McpBridgeHost`s hold both production flocks until their (gated)
        // reapers finish: serialize against the fork / flock / FD-count tests.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.lock().await;
        let tmp = make_secure_tempdir();

        // Helper to build a real `McpBridgeHost` whose live reaper uses a small
        // channel (capacity 4) + `GatedReaperBackend` so we can deterministically
        // saturate the REAL live reaper's channel with non-stopping commands.
        let build_gated_host = |name: &str, reap_drain: Duration, gated_pid: u32| {
            let rt_dir = tmp.path().join(name);
            let mut cfg = BridgeHostConfig::new(
                name,
                "acct",
                1,
                std::env::current_exe().expect("current_exe"),
            );
            cfg.runtime_dir = Some(rt_dir.clone());
            cfg.shutdown_policy.reap_drain = reap_drain;
            let mut host =
                McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).expect("host");

            // Stop and join the default reaper cleanly before replacing with the
            // small-channel live gated reaper.
            let orig_stop = Arc::clone(&host.reaper_stop_signal);
            orig_stop.request_stop(Instant::now());
            if let Some(h) = host.reaper_thread.lock().unwrap().take() {
                let _ = h.join();
            }

            let (tx, rx) = mpsc::sync_channel(4);
            let stop_sig = Arc::new(ReaperStopSignal::new());
            let entered = Arc::new(std::sync::Barrier::new(2));
            let release_gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            let backend = GatedReaperBackend {
                entered: Arc::clone(&entered),
                release_gate: Arc::clone(&release_gate),
                gated_pid,
                entered_once: AtomicBool::new(false),
            };
            let res_c = Arc::clone(&host.reaper_residuals);
            let fb_c = Arc::clone(&host.handoff_fallback);
            let stop_c = Arc::clone(&stop_sig);
            let thread = std::thread::Builder::new()
                .name(format!("gated-reaper-{name}"))
                .spawn(move || {
                    run_reaper_loop(rx, backend, res_c, fb_c, stop_c);
                })
                .expect("spawn gated reaper");

            host.reaper_tx = tx;
            host.reaper_stop_signal = stop_sig;
            *host.reaper_thread.lock().unwrap() = Some(thread);
            (host, rt_dir, entered, release_gate)
        };

        let make_noop_unlink =
            |inst_dir: &Arc<PinnedRuntimeDir>, pid: u32| SpawnerCommand::UnlinkLedger {
                pid,
                inst_dir: Arc::clone(inst_dir),
                ledger_name: format!("b{pid:08}.pid.json"),
                ledger_dev_ino: (0, 0),
                ledger_claimed: Arc::new(AtomicBool::new(true)),
                retain_ledger: Arc::new(AtomicBool::new(true)),
            };

        // --- Sub-test 1: Transient `Full` -> retry delivers `DrainAndStop` cleanly ---
        {
            let (host, rt_dir, entered, gate) =
                build_gated_host("env_das_transient", Duration::from_millis(200), 81001);
            let inst_dir = host.runtime_instance().inst_dir();
            let inst_name = host.runtime_instance().inst_dir_name().to_owned();
            // Enqueue ticket that pauses the live reaper inside `waitpid_nohang`.
            host.reaper_tx
                .send(SpawnerCommand::Reap(ReapTicket {
                    pid: 81001,
                    expected_starttime_ticks: 1,
                    inst_dir: Arc::clone(&inst_dir),
                    ledger_name: String::new(),
                    ledger_dev_ino: (0, 0),
                    reaped_by_host: Arc::new(AtomicBool::new(false)),
                    ledger_claimed: Arc::new(AtomicBool::new(true)),
                    retain_ledger: Arc::new(AtomicBool::new(true)),
                    enqueued_at: Instant::now(),
                    consecutive_wait_errors: 0,
                    slow_notified: false,
                }))
                .unwrap();
            entered.wait();
            // Fill all 4 channel slots with non-stopping commands!
            for idx in 0..4u32 {
                host.reaper_tx
                    .try_send(make_noop_unlink(&inst_dir, 81100 + idx))
                    .expect("fill channel slot");
            }
            assert!(
                matches!(
                    host.reaper_tx.try_send(make_noop_unlink(&inst_dir, 81199)),
                    Err(mpsc::TrySendError::Full(_))
                ),
                "channel must be genuinely Full before shutdown()"
            );

            // Release the live reaper after 15ms (within the 100ms retry window).
            let gate_c = Arc::clone(&gate);
            let releaser = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(15));
                let (lock, cvar) = &*gate_c;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            });

            let report = tokio::time::timeout(Duration::from_secs(2), host.shutdown())
                .await
                .expect("transient Full DrainAndStop must not deadlock");
            releaser.join().unwrap();

            assert!(
                report.residual_pids.is_empty(),
                "transient Full retry should deliver DrainAndStop cleanly: {:?}",
                report.residual_pids
            );
            assert!(
                !rt_dir
                    .join(&sha256_hex(b"env_das_transient")[..12])
                    .join(inst_name)
                    .exists(),
                "clean shutdown after transient Full should remove runtime dir"
            );
        }

        // --- Sub-test 2: Persistent `Full` past retry budget + live reaper + non-stopping cmds ---
        // Exact BLOCKER 2 deadlock scenario: `DrainAndStop` CANNOT be sent (`Full`),
        // channel holds ONLY non-stopping commands, and `host.reaper_tx` stays ALIVE.
        {
            let (host, rt_dir, entered, gate) =
                build_gated_host("env_das_persistent", Duration::from_millis(60), 82001);
            let inst_dir = host.runtime_instance().inst_dir();
            let inst_name = host.runtime_instance().inst_dir_name().to_owned();
            let owner_pid = host.runtime_instance().owner_identity().pid;
            host.reaper_tx
                .send(SpawnerCommand::Reap(ReapTicket {
                    pid: 82001,
                    expected_starttime_ticks: 1,
                    inst_dir: Arc::clone(&inst_dir),
                    ledger_name: String::new(),
                    ledger_dev_ino: (0, 0),
                    reaped_by_host: Arc::new(AtomicBool::new(false)),
                    ledger_claimed: Arc::new(AtomicBool::new(true)),
                    retain_ledger: Arc::new(AtomicBool::new(true)),
                    enqueued_at: Instant::now(),
                    consecutive_wait_errors: 0,
                    slow_notified: false,
                }))
                .unwrap();
            entered.wait();
            for idx in 0..4u32 {
                host.reaper_tx
                    .try_send(make_noop_unlink(&inst_dir, 82100 + idx))
                    .expect("fill channel slot");
            }
            // Keep an extra live sender clone too (proving reaper exits even with live senders!).
            let _extra_live_sender = host.reaper_tx.clone();

            // Hold gate 60ms (> 30ms send_deadline) so DrainAndStop fails with Full!
            let gate_c = Arc::clone(&gate);
            let releaser = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                let (lock, cvar) = &*gate_c;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            });

            let report = tokio::time::timeout(Duration::from_secs(2), host.shutdown())
                .await
                .expect("persistent Full DrainAndStop with live reaper MUST NOT deadlock");
            releaser.join().unwrap();

            assert!(
                report.residual_pids.contains(&ResidualProcess {
                    pid: owner_pid,
                    reason: ResidualReason::ReaperHandoffFailed,
                }),
                "persistent Full DrainAndStop must report ReaperHandoffFailed: {:?}",
                report.residual_pids
            );
            assert!(
                rt_dir
                    .join(&sha256_hex(b"env_das_persistent")[..12])
                    .join(inst_name)
                    .join("owner.json")
                    .exists(),
                "persistent Full DrainAndStop must retain ledgers on disk"
            );
        }

        // --- Sub-test 3: Reaper wedged past join budget -> bounded join prevents infinite wait ---
        {
            let (host, rt_dir, entered, gate) =
                build_gated_host("env_das_wedged", Duration::from_millis(30), 83001);
            let inst_dir = host.runtime_instance().inst_dir();
            let inst_name = host.runtime_instance().inst_dir_name().to_owned();
            let owner_pid = host.runtime_instance().owner_identity().pid;
            host.reaper_tx
                .send(SpawnerCommand::Reap(ReapTicket {
                    pid: 83001,
                    expected_starttime_ticks: 1,
                    inst_dir: Arc::clone(&inst_dir),
                    ledger_name: String::new(),
                    ledger_dev_ino: (0, 0),
                    reaped_by_host: Arc::new(AtomicBool::new(false)),
                    ledger_claimed: Arc::new(AtomicBool::new(true)),
                    retain_ledger: Arc::new(AtomicBool::new(true)),
                    enqueued_at: Instant::now(),
                    consecutive_wait_errors: 0,
                    slow_notified: false,
                }))
                .unwrap();
            entered.wait();
            for idx in 0..4u32 {
                host.reaper_tx
                    .try_send(make_noop_unlink(&inst_dir, 83100 + idx))
                    .expect("fill channel slot");
            }

            let report = tokio::time::timeout(Duration::from_secs(2), host.shutdown())
                .await
                .expect("wedged reaper must exit shutdown via bounded join");

            // Unblock the wedged test thread so it cleans up cleanly before test return.
            {
                let (lock, cvar) = &*gate;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }

            assert!(
                report.residual_pids.contains(&ResidualProcess {
                    pid: owner_pid,
                    reason: ResidualReason::ReaperHandoffFailed,
                }),
                "bounded join timeout must record ReaperHandoffFailed"
            );
            assert!(
                rt_dir
                    .join(&sha256_hex(b"env_das_wedged")[..12])
                    .join(inst_name)
                    .join("owner.json")
                    .exists(),
                "bounded join timeout must retain ledgers on disk"
            );
        }
    }

    #[tokio::test]
    async fn idle_reaper_poll_keeps_cancellation_clean_but_delivers_contended_residuals() {
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.lock().await;
        let tmp = make_secure_tempdir();
        let rt = tmp.path().join("runtime");
        let mut cfg =
            BridgeHostConfig::new("env_idle", "acct", 1, std::env::current_exe().unwrap());
        cfg.runtime_dir = Some(rt.clone());
        let host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
        let path = rt
            .join(&sha256_hex(b"env_idle")[..12])
            .join(host.runtime_instance().inst_dir_name());
        let fallback = &host.handoff_fallback;
        let pause_poll =
            || fallback.arm_record_pause_for_test(HANDOFF_STAGE_REAPER_POLL, None, None);
        let first = pause_poll();
        assert!(first.wait_reached(Duration::from_secs(2)));

        // Stop at the first slot of a merge (while the mutex is held), or at the
        // next poll if there was nothing to merge. Never sample between polls.
        let merge = fallback.arm_drain_pause_for_test(1);
        let next = pause_poll();
        first.release();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !merge.wait_reached(Duration::ZERO) && !next.wait_reached(Duration::ZERO) {
            assert!(Instant::now() < deadline, "reaper did not poll");
            std::thread::yield_now();
        }
        assert!(!host.has_pending_work_or_residuals_nonblocking());
        assert!(next.wait_reached(Duration::ZERO));
        assert!(host.residual_snapshot().is_empty());

        // Genuine contention remains conservative, even before a residual exists.
        let item = ResidualProcess {
            pid: std::process::id(),
            reason: ResidualReason::ReaperHandoffFailed,
        };
        {
            let held = host.reaper_residuals.lock().unwrap();
            assert!(host.has_pending_work_or_residuals_nonblocking());
            assert!(held.is_empty());
            record_residual_nonblocking(&host.reaper_residuals, fallback, item.pid, item.reason);
        }
        assert!(host.has_pending_work_or_residuals_nonblocking());
        let delivered = pause_poll();
        next.release();
        assert!(merge.wait_reached(Duration::from_secs(2)));
        merge.release();
        assert!(delivered.wait_reached(Duration::from_secs(2)));
        assert_eq!(host.handoff_residual_metrics().current_occupied, 0);
        assert_eq!(host.residual_snapshot(), std::slice::from_ref(&item));
        assert!(host.has_pending_work_or_residuals_nonblocking());
        delivered.release();

        let report = host.shutdown().await;
        assert_eq!(report.residual_pids, [item]);
        assert!(!report.runtime_cleanup_inconsistent);
        drop(host);
        assert!(path.join("owner.json").is_file());
        assert!(path.join("instance.lock").is_file());
        assert_flocks_reacquirable(&path);
    }

    #[tokio::test]
    async fn b3_1_runtime_cleanup_guard_drop_never_runs_sync_shutdown_and_supports_handoff() {
        // Real `BridgeRuntimeInstance`s (both flocks) + `McpBridgeHost`, and the
        // production `BridgeRuntimeCleanupGuard::drop` path feeds the
        // process-wide lingering registry: serialize against the other fork /
        // flock / FD-count / registry tests.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.lock().await;
        let tmp = make_secure_tempdir();
        let locked_exe = LockedBinary::current_exe().expect("lock current exe");

        // 1. Defensive spawn-failure fallback Drop (unreachable in healthy Linux
        //    production where `new()` always attaches a dedicated handoff):
        //    strictly non-blocking, NEVER unlinks files synchronously, sets
        //    `has_residuals = true`, and releases lock FD for next startup sweep.
        let rt1 = tmp.path().join("conn_guard_detached");
        let inst1 = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt1), None, "env_conn_1", &locked_exe)
                .expect("acquire"),
        );
        let inst1_dir_name = inst1.inst_dir_name().to_owned();
        let has_res1 = Arc::new(AtomicBool::new(false));
        let started1 = std::time::Instant::now();
        {
            let guard = BridgeRuntimeCleanupGuard {
                runtime: Some(inst1),
                has_residuals: Arc::clone(&has_res1),
                handoff: None,
                worker: None,
            };
            drop(guard);
        }
        assert!(started1.elapsed() < Duration::from_millis(50));
        assert!(
            has_res1.load(Ordering::Acquire),
            "detached Drop must conservatively mark has_residuals"
        );
        let env1_entries: Vec<_> = std::fs::read_dir(&rt1)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(env1_entries.len(), 1);
        let inst1_path = env1_entries[0].join(&inst1_dir_name);
        assert!(
            inst1_path.join("owner.json").exists(),
            "BridgeRuntimeCleanupGuard::drop MUST NOT synchronously unlink owner.json"
        );
        assert!(
            inst1_path.join("instance.lock").exists(),
            "BridgeRuntimeCleanupGuard::drop MUST NOT synchronously unlink instance.lock"
        );

        // 2. Guard with live `BridgeRuntimeCleanupHandoff`: Drop hands off `ShutdownRuntime`
        //    non-blockingly and the reaper cleans up owner.json / instance.lock / dir off-thread!
        let rt2_host = tmp.path().join("conn_guard_host");
        let mut host_cfg =
            BridgeHostConfig::new("env_conn_host", "acct", 1, std::env::current_exe().unwrap());
        host_cfg.runtime_dir = Some(rt2_host);
        let host = McpBridgeHost::new(host_cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
        let handoff_live = host.runtime_cleanup_handoff();

        let rt2 = tmp.path().join("conn_guard_handoff_ok");
        let inst2 = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt2), None, "env_conn_2", &locked_exe)
                .expect("acquire"),
        );
        let inst2_dir_name = inst2.inst_dir_name().to_owned();
        let has_res2 = Arc::new(AtomicBool::new(false));
        let started2 = std::time::Instant::now();
        {
            let guard = BridgeRuntimeCleanupGuard {
                runtime: Some(inst2),
                has_residuals: Arc::clone(&has_res2),
                handoff: Some(handoff_live),
                worker: None,
            };
            drop(guard);
        }
        assert!(started2.elapsed() < Duration::from_millis(50));
        assert!(!has_res2.load(Ordering::Acquire));

        let host_rep = host.shutdown().await;
        assert!(host_rep.residual_pids.is_empty());
        let env2_entries: Vec<_> = std::fs::read_dir(&rt2)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(env2_entries.len(), 1);
        assert!(
            !env2_entries[0].join(&inst2_dir_name).exists(),
            "reaper must clean up handed-off BridgeRuntimeInstance off-thread"
        );

        // 3. Guard with DISCONNECTED `BridgeRuntimeCleanupHandoff` (host already shut down):
        //    Drop stays non-blocking, sets `has_residuals = true`, retains files on disk,
        //    and records `ResidualReason::ReaperHandoffFailed` in host residuals!
        let handoff_dead = host.runtime_cleanup_handoff();
        let rt3 = tmp.path().join("conn_guard_handoff_dead");
        let inst3 = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt3), None, "env_conn_3", &locked_exe)
                .expect("acquire"),
        );
        let owner_pid3 = inst3.owner_identity().pid;
        let inst3_dir_name = inst3.inst_dir_name().to_owned();
        let has_res3 = Arc::new(AtomicBool::new(false));
        {
            let guard = BridgeRuntimeCleanupGuard {
                runtime: Some(inst3),
                has_residuals: Arc::clone(&has_res3),
                handoff: Some(handoff_dead),
                worker: None,
            };
            drop(guard);
        }
        assert!(has_res3.load(Ordering::Acquire));
        assert!(host.residual_snapshot().contains(&ResidualProcess {
            pid: owner_pid3,
            reason: ResidualReason::ReaperHandoffFailed,
        }));
        let env3_entries: Vec<_> = std::fs::read_dir(&rt3)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert!(
            env3_entries[0]
                .join(&inst3_dir_name)
                .join("owner.json")
                .exists()
        );

        // 4. Explicit `shutdown_now()` (non-Drop normal exit) cleans up files & dir cleanly.
        //    B1: the bounded `stop_and_join()` of the real dedicated reaper completes well
        //    inside its budget on the healthy path, consumes the worker exactly once,
        //    and a repeated `shutdown_now()` is an idempotent no-op.
        let rt4 = tmp.path().join("conn_guard_explicit");
        let inst4 = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt4), None, "env_conn_4", &locked_exe)
                .expect("acquire"),
        );
        let inst4_dir_name = inst4.inst_dir_name().to_owned();
        let has_res4 = Arc::new(AtomicBool::new(false));
        let mut guard4 = BridgeRuntimeCleanupGuard::new(Some(inst4), Arc::clone(&has_res4));
        let started4 = std::time::Instant::now();
        let report4 = guard4.shutdown_now();
        assert!(
            started4.elapsed() < RUNTIME_REAPER_JOIN_BUDGET,
            "healthy dedicated reaper must be joined promptly, took {:?}",
            started4.elapsed()
        );
        assert!(
            report4.reaper_stopped && !report4.ledger_retained && report4.residuals.is_empty(),
            "healthy normal exit must stop the reaper, clean ledgers and report no residual: {report4:?}"
        );
        assert!(
            guard4.worker.is_none(),
            "worker must be consumed exactly once"
        );
        assert!(guard4.handoff.is_none());
        let again = guard4.shutdown_now();
        assert!(again.reaper_stopped && !again.ledger_retained && again.residuals.is_empty());
        assert!(!has_res4.load(Ordering::Acquire));
        drop(guard4);
        assert!(!has_res4.load(Ordering::Acquire));
        let env4_entries: Vec<_> = std::fs::read_dir(&rt4)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert!(!env4_entries[0].join(&inst4_dir_name).exists());

        // 5. Production `BridgeRuntimeCleanupGuard::new(...)` Drop (ZERO test-only
        //    handoff injection): spawns the real dedicated `"bridge-runtime-reaper"`
        //    and hands off `ShutdownRuntime` non-blockingly on Drop so the reaper
        //    removes `owner.json`, `instance.lock`, and the instance dir off-thread.
        let rt5 = tmp.path().join("conn_guard_prod_new");
        let inst5 = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt5), None, "env_conn_5", &locked_exe)
                .expect("acquire"),
        );
        let inst5_dir_name = inst5.inst_dir_name().to_owned();
        let has_res5 = Arc::new(AtomicBool::new(false));
        let started5 = std::time::Instant::now();
        {
            let guard = BridgeRuntimeCleanupGuard::new(Some(inst5), Arc::clone(&has_res5));
            assert!(
                guard.handoff.is_some() && guard.worker.is_some(),
                "production BridgeRuntimeCleanupGuard::new must attach dedicated handoff & worker"
            );
            drop(guard);
        }
        assert!(started5.elapsed() < Duration::from_millis(50));
        assert!(!has_res5.load(Ordering::Acquire));

        let env5_entries: Vec<_> = std::fs::read_dir(&rt5)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(env5_entries.len(), 1);
        let inst5_path = env5_entries[0].join(&inst5_dir_name);
        let poll_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while inst5_path.exists() && std::time::Instant::now() < poll_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !inst5_path.exists(),
            "production BridgeRuntimeCleanupGuard::new Drop must hand off ShutdownRuntime to reaper and remove inst dir"
        );
    }

    /// Requires a production `flock` that must have been released to be
    /// immediately re-acquirable. The fork/pre_exec/FD-sensitive tests in this
    /// module share `PROCESS_ISOLATED_TEST_LOCK` with the process-spawning
    /// tests in `git.rs` and `acp/gateway.rs`, so a failed immediate
    /// acquisition inside that locked set means a real leak rather than a
    /// transient cross-module fork window. Process-spawning tests in other
    /// modules are not covered.
    fn flock_exclusive(fd: std::os::fd::RawFd) -> Result<(), i32> {
        // SAFETY: `fd` is an open, owned FD of the caller.
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO))
        }
    }

    /// Asserts that BOTH production flocks of an instance directory (`instance.lock`
    /// and the directory fd itself) can be re-acquired, i.e. nothing still holds the
    /// instance (no leaked lock / fd after the lingering owner dropped it).
    fn assert_flocks_reacquirable(inst_path: &Path) {
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(inst_path.join("instance.lock"))
            .expect("open instance.lock");
        assert_eq!(
            flock_exclusive(lock_file.as_raw_fd()),
            Ok(()),
            "instance.lock flock must have been released"
        );
        let dir_c = std::ffi::CString::new(inst_path.to_str().unwrap()).unwrap();
        // SAFETY: opening the retained 0700 instance directory owned by this test.
        let dir_fd = unsafe {
            libc::open(
                dir_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(dir_fd >= 0, "open inst dir");
        assert_eq!(
            flock_exclusive(dir_fd),
            Ok(()),
            "inst_dirfd flock must have been released"
        );
        // SAFETY: `dir_fd` was just opened and verified `>= 0`.
        unsafe {
            libc::flock(dir_fd, libc::LOCK_UN);
            libc::close(dir_fd);
        }
    }

    fn find_lingering(inst_name: &str) -> Option<LingeringRuntimeReaperInfo> {
        BridgeRuntimeCleanupWorker::lingering_snapshot()
            .into_iter()
            .find(|info| info.inst_dir_name.as_deref() == Some(inst_name))
    }

    /// Waits until the lingering entry `inst_name` is no longer alive (its real
    /// reaper exited on its own). Returns `false` on timeout.
    fn wait_lingering_exited(inst_name: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match find_lingering(inst_name) {
                None => return true,
                Some(info) if !info.reaper_alive => return true,
                Some(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        false
    }

    /// B1 regression (production entry): the REAL `BridgeRuntimeCleanupGuard::shutdown_now()`
    /// with the REAL production dedicated reaper (`spawn_dedicated()` /
    /// `LinuxReaperBackend`) wedged on the production `residuals` mutex must:
    /// return within the bounded budget, decide ledger retention ONLY after the
    /// bounded wait (ledgers retained, never deleted), export the residual in the
    /// returned report, and hand the still-alive worker plus the retained runtime
    /// instance to the process-wide lingering owner (never dropped / detached).
    /// Once unwedged the real reaper exits on its own, `reap_lingering()` joins it,
    /// exports `ReaperHandoffFailed`, drops the retained instance (both flocks
    /// become re-acquirable) and leaves the ledgers on disk for the next startup sweep.
    #[test]
    fn b1_production_shutdown_now_with_wedged_reaper_is_bounded_retains_ledgers_and_keeps_owner() {
        // Holds both production flocks, hands the still-alive reaper to the
        // process-wide lingering registry, and asserts the flocks are
        // re-acquirable once the registry dropped the instance: a forked child
        // of another test would inherit the lock FD and keep `flock` held, and
        // another registry consumer could reap this entry first.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let tmp = make_secure_tempdir();
        let locked_exe = LockedBinary::current_exe().expect("lock current exe");
        let rt_dir = tmp.path().join("b1_shutdown_wedged");
        let env = "env_b1_shutdown_wedged";
        let inst = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt_dir), None, env, &locked_exe).expect("acquire"),
        );
        let inst_name = inst.inst_dir_name().to_owned();
        let owner_pid = inst.owner_identity().pid;
        let inst_path = rt_dir
            .join(&sha256_hex(env.as_bytes())[..12])
            .join(&inst_name);
        assert!(inst_path.join("owner.json").exists());
        assert!(inst_path.join("instance.lock").exists());

        let has_residuals = Arc::new(AtomicBool::new(false));
        let mut guard = BridgeRuntimeCleanupGuard::new(Some(inst), Arc::clone(&has_residuals));
        assert!(guard.worker.is_some() && guard.handoff.is_some());

        // Wedge the REAL production reaper: hold the production residuals mutex it
        // must take at the top of every loop iteration (it can neither progress
        // nor exit).
        let residuals_arc = Arc::clone(&guard.worker.as_ref().unwrap().residuals);
        let wedged = residuals_arc.lock().unwrap();

        let started = Instant::now();
        let report = guard.shutdown_now();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= RUNTIME_REAPER_JOIN_BUDGET
                && elapsed < RUNTIME_REAPER_JOIN_BUDGET + Duration::from_secs(1),
            "shutdown_now must be bounded: {elapsed:?}"
        );
        assert!(
            !report.reaper_stopped,
            "wedged reaper must not be reported stopped: {report:?}"
        );
        assert!(
            report.ledger_retained,
            "ledgers must be retained when the reaper is not confirmed stopped: {report:?}"
        );
        assert!(
            report.residuals.contains(&ResidualProcess {
                pid: owner_pid,
                reason: ResidualReason::ReaperHandoffFailed,
            }),
            "residual must be exported in the report, not only warned: {report:?}"
        );
        // Retention decided AFTER the bounded wait: nothing was deleted.
        assert!(inst_path.join("owner.json").exists());
        assert!(inst_path.join("instance.lock").exists());
        assert!(inst_path.is_dir());
        assert!(has_residuals.load(Ordering::Acquire));
        // The guard no longer owns the worker; the process-wide owner does
        // (the thread is still alive and was NOT detached).
        assert!(guard.worker.is_none() && guard.handoff.is_none() && guard.runtime.is_none());
        let entry = find_lingering(&inst_name)
            .expect("still-alive reaper must be owned by the lingering owner");
        assert!(entry.reaper_alive, "{entry:?}");
        assert!(
            entry.residuals.contains(&ResidualProcess {
                pid: owner_pid,
                reason: ResidualReason::ReaperHandoffFailed,
            }),
            "{entry:?}"
        );
        // Idempotent: a second call finds nothing left to clean and never blocks.
        let again = guard.shutdown_now();
        assert!(again.reaper_stopped && !again.ledger_retained && again.residuals.is_empty());

        // Unwedge: the real reaper exits on its own; the owner joins it, exports
        // the residual and drops the retained instance.
        drop(wedged);
        assert!(
            wait_lingering_exited(&inst_name),
            "unwedged production reaper must exit by itself"
        );
        let reaped = BridgeRuntimeCleanupWorker::reap_lingering();
        assert!(
            reaped.contains(&ResidualProcess {
                pid: owner_pid,
                reason: ResidualReason::ReaperHandoffFailed,
            }),
            "reap_lingering must export the residual: {reaped:?}"
        );
        assert!(
            find_lingering(&inst_name).is_none(),
            "reaped entry must be dropped"
        );
        // Ledgers still retained on disk for the next startup sweep.
        assert!(inst_path.join("owner.json").exists());
        assert!(inst_path.join("instance.lock").exists());
        // No leaked lock / fd: the retained instance was dropped.
        assert_flocks_reacquirable(&inst_path);
        drop(guard);
    }

    /// B1 regression (production entry, syscall-path wedge): the REAL production
    /// `BridgeRuntimeCleanupGuard::shutdown_now()` with the dedicated reaper wedged
    /// INSIDE a blocking backend call (`waitpid_nohang`) and a real `ShutdownRuntime`
    /// handoff queued behind the wedge. Same guarantees as above; the abandoned
    /// queued handoff never double-cleans (CAS-guarded) and the retained instance's
    /// locks are released once the owner has reaped the thread.
    #[test]
    fn b1_production_shutdown_now_with_reaper_wedged_in_syscall_path_retains_ledgers_and_reaps() {
        struct GatedReaperBackend {
            entered: Arc<std::sync::Barrier>,
            release_gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
            gated_pid: u32,
            entered_once: AtomicBool,
        }

        impl ReaperBackend for GatedReaperBackend {
            fn kill_process_group(&self, _pgid: u32, _signal: i32) -> Result<(), i32> {
                Ok(())
            }
            fn kill_pid(&self, _pid: u32, _signal: i32) -> Result<(), i32> {
                Ok(())
            }
            fn waitpid_nohang(&self, pid: u32) -> Result<WaitOutcome, i32> {
                if pid == self.gated_pid && !self.entered_once.swap(true, Ordering::AcqRel) {
                    self.entered.wait();
                    let (lock, cvar) = &*self.release_gate;
                    let mut released = lock.lock().unwrap();
                    while !*released {
                        released = cvar.wait(released).unwrap();
                    }
                }
                Ok(WaitOutcome::Exited(0))
            }
            fn probe_alive(&self, _pid: u32, _expected_starttime: u64) -> ProbeOutcome {
                ProbeOutcome::Absent
            }
        }

        // Same isolation as the sibling test above: production flocks +
        // process-wide lingering registry + flock re-acquire assertion.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let tmp = make_secure_tempdir();
        let locked_exe = LockedBinary::current_exe().expect("lock current exe");
        let rt_dir = tmp.path().join("b1_shutdown_syscall");
        let env = "env_b1_shutdown_syscall";
        let inst = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt_dir), None, env, &locked_exe).expect("acquire"),
        );
        let inst_name = inst.inst_dir_name().to_owned();
        let owner_pid = inst.owner_identity().pid;
        let inst_path = rt_dir
            .join(&sha256_hex(env.as_bytes())[..12])
            .join(&inst_name);

        let has_residuals = Arc::new(AtomicBool::new(false));
        let mut guard =
            BridgeRuntimeCleanupGuard::new(Some(Arc::clone(&inst)), Arc::clone(&has_residuals));
        // Swap in the gated reaper through the identical worker / handoff wiring
        // (`spawn_with_backend`), stopping the production one cleanly first.
        let mut production_worker = guard.worker.take().unwrap();
        drop(guard.handoff.take());
        assert_eq!(
            production_worker.stop_and_join(),
            RuntimeReaperStopOutcome::Joined
        );
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release_gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (handoff, worker) =
            BridgeRuntimeCleanupHandoff::spawn_with_backend(GatedReaperBackend {
                entered: Arc::clone(&entered),
                release_gate: Arc::clone(&release_gate),
                gated_pid: 95001,
                entered_once: AtomicBool::new(false),
            })
            .expect("spawn gated dedicated reaper");
        guard.handoff = Some(handoff);
        guard.worker = Some(worker);
        let handoff_for_tx = guard.handoff.as_ref().unwrap().clone();

        // Wedge the reaper inside `waitpid_nohang` (blocking syscall path)...
        handoff_for_tx
            .reaper_tx
            .send(SpawnerCommand::Reap(ReapTicket {
                pid: 95001,
                expected_starttime_ticks: 1,
                inst_dir: inst.inst_dir(),
                ledger_name: String::new(),
                ledger_dev_ino: (0, 0),
                reaped_by_host: Arc::new(AtomicBool::new(false)),
                ledger_claimed: Arc::new(AtomicBool::new(true)),
                retain_ledger: Arc::new(AtomicBool::new(true)),
                enqueued_at: Instant::now(),
                consecutive_wait_errors: 0,
                slow_notified: false,
            }))
            .unwrap();
        entered.wait();
        // ...and queue the real runtime cleanup handoff BEHIND the wedge.
        handoff_for_tx
            .try_handoff_shutdown(Arc::clone(&inst), false)
            .expect("handoff must be accepted while the reaper is wedged");
        drop(handoff_for_tx);

        let started = Instant::now();
        let report = guard.shutdown_now();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= RUNTIME_REAPER_JOIN_BUDGET
                && elapsed < RUNTIME_REAPER_JOIN_BUDGET + Duration::from_secs(1),
            "{elapsed:?}"
        );
        assert!(
            !report.reaper_stopped && report.ledger_retained,
            "{report:?}"
        );
        assert!(
            report.residuals.contains(&ResidualProcess {
                pid: owner_pid,
                reason: ResidualReason::ReaperHandoffFailed,
            }),
            "{report:?}"
        );
        // Retention decided AFTER the bounded wait; the queued handoff has not
        // run yet, so nothing was deleted.
        assert!(inst_path.join("owner.json").exists());
        assert!(inst_path.join("instance.lock").exists());
        assert!(has_residuals.load(Ordering::Acquire));
        assert!(guard.worker.is_none() && guard.handoff.is_none() && guard.runtime.is_none());
        let entry = find_lingering(&inst_name).expect("owned by the lingering owner");
        assert!(entry.reaper_alive, "{entry:?}");

        // Unwedge: the reaper finishes its blocking call, observes the armed stop
        // signal and exits (abandoning the queued handoff, which is CAS-guarded
        // against double-cleaning); the owner joins it and drops the instance.
        {
            let (lock, cvar) = &*release_gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        assert!(wait_lingering_exited(&inst_name));
        let reaped = BridgeRuntimeCleanupWorker::reap_lingering();
        assert!(
            reaped.contains(&ResidualProcess {
                pid: owner_pid,
                reason: ResidualReason::ReaperHandoffFailed,
            }),
            "{reaped:?}"
        );
        assert!(find_lingering(&inst_name).is_none());
        // Ledgers still retained on disk; nobody double-cleaned or deleted them.
        assert!(inst_path.join("owner.json").exists());
        assert!(inst_path.join("instance.lock").exists());
        drop(inst);
        assert_flocks_reacquirable(&inst_path);
        drop(guard);
    }

    /// B1: the process-wide lingering owner keeps still-alive reapers and their
    /// retained runtime, joins exited ones on `reap_lingering`, exports their
    /// residuals, drops the retained instance (locks released), and the
    /// non-blocking retain used by `Drop` falls back to detach under contention.
    #[test]
    fn b1_lingering_owner_retains_reaps_exports_residuals_and_releases_locks() {
        // Directly mutates the process-wide registry (`retain_lingering*`,
        // `reap_lingering`, a held `lingering_registry()` lock) and asserts the
        // production flocks are re-acquirable: must not overlap any other
        // registry / fork / FD-count test.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let tmp = make_secure_tempdir();
        let locked_exe = LockedBinary::current_exe().expect("lock current exe");
        let owner_pid = std::process::id();

        // Exited reaper: handoff dropped BEFORE retaining => the idle reaper
        // exits on its own; a residual recorded into its sinks must be exported.
        let rt_exited = tmp.path().join("b1_lingering_exited");
        let exited = Arc::new(
            BridgeRuntimeInstance::acquire(
                Some(&rt_exited),
                None,
                "env_b1_ling_exited",
                &locked_exe,
            )
            .expect("acquire"),
        );
        let exited_name = exited.inst_dir_name().to_owned();
        let exited_path = rt_exited
            .join(&sha256_hex(b"env_b1_ling_exited")[..12])
            .join(&exited_name);
        let (handoff_exited, exited_worker) =
            BridgeRuntimeCleanupHandoff::spawn_dedicated().expect("spawn");
        drop(handoff_exited);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !exited_worker.reaper_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            exited_worker.reaper_finished(),
            "idle reaper must exit on disconnect"
        );
        record_residual_nonblocking(
            &exited_worker.residuals,
            &exited_worker.handoff_fallback,
            owner_pid,
            ResidualReason::RuntimeCleanupFailed,
        );
        BridgeRuntimeCleanupWorker::retain_lingering(exited_worker, Some(exited));

        // Alive reaper: handoff kept alive so the thread stays in its idle poll.
        let rt_alive = tmp.path().join("b1_lingering_alive");
        let alive = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt_alive), None, "env_b1_ling_alive", &locked_exe)
                .expect("acquire"),
        );
        let alive_name = alive.inst_dir_name().to_owned();
        let alive_path = rt_alive
            .join(&sha256_hex(b"env_b1_ling_alive")[..12])
            .join(&alive_name);
        let (handoff_alive, alive_worker) =
            BridgeRuntimeCleanupHandoff::spawn_dedicated().expect("spawn");
        BridgeRuntimeCleanupWorker::retain_lingering(alive_worker, Some(alive));

        let exited_info = find_lingering(&exited_name).expect("exited entry retained");
        assert!(!exited_info.reaper_alive, "{exited_info:?}");
        assert!(
            exited_info.residuals.contains(&ResidualProcess {
                pid: owner_pid,
                reason: ResidualReason::RuntimeCleanupFailed,
            }),
            "{exited_info:?}"
        );
        let alive_info = find_lingering(&alive_name).expect("alive entry retained");
        assert!(alive_info.reaper_alive, "{alive_info:?}");

        // reap: joins + exports the exited one, keeps the alive one owned.
        let reaped = BridgeRuntimeCleanupWorker::reap_lingering();
        assert!(
            reaped.contains(&ResidualProcess {
                pid: owner_pid,
                reason: ResidualReason::RuntimeCleanupFailed,
            }),
            "{reaped:?}"
        );
        assert!(find_lingering(&exited_name).is_none());
        assert!(find_lingering(&alive_name).is_some_and(|i| i.reaper_alive));
        // The exited entry's retained instance was dropped: locks re-acquirable.
        assert_flocks_reacquirable(&exited_path);

        // Let the alive reaper exit: the owner joins it and releases its instance.
        drop(handoff_alive);
        assert!(wait_lingering_exited(&alive_name));
        let _ = BridgeRuntimeCleanupWorker::reap_lingering();
        assert!(find_lingering(&alive_name).is_none());
        assert_flocks_reacquirable(&alive_path);

        // Non-blocking retain (Drop path) falls back to detach under registry
        // contention; the detached idle reaper still exits on its own.
        let (handoff_detached, detached_worker) =
            BridgeRuntimeCleanupHandoff::spawn_dedicated().expect("spawn");
        drop(handoff_detached);
        let held_registry = lingering_registry().lock().unwrap();
        assert!(
            !BridgeRuntimeCleanupWorker::retain_lingering_nonblocking(detached_worker),
            "contended registry must report the detach fallback"
        );
        drop(held_registry);
    }

    /// B1 regression: the PRODUCTION `BridgeRuntimeCleanupWorker::stop_and_join()`
    /// must be a BOUNDED join. A dedicated `"bridge-runtime-reaper"` that is
    /// wedged inside a blocking path must never block the caller (daemon exit).
    /// On timeout the worker records `ReaperHandoffFailed` lock-free, keeps
    /// owning the still-live thread (never reported completed, never a double
    /// join, no detached shared state), and leaves on-disk ledgers untouched for
    /// the next startup sweep. Once unwedged, a second call joins it promptly.
    ///
    /// Part 1 uses the 100% production `spawn_dedicated()` (`LinuxReaperBackend`)
    /// and wedges the real reaper on the production `residuals` mutex it takes at
    /// the top of every `run_reaper_loop` iteration. Part 2 uses the identical
    /// worker wiring with a deterministic gated backend to wedge the reaper
    /// INSIDE a blocking syscall path (`waitpid_nohang`) with a real
    /// `ShutdownRuntime` handoff queued behind it.
    #[test]
    fn b1_runtime_cleanup_worker_stop_and_join_is_bounded_when_reaper_wedged() {
        // Part 2 holds a real `BridgeRuntimeInstance` and ends with a flock
        // re-acquire assertion: serialize against the fork / flock / FD-count
        // tests.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let owner_pid = std::process::id();

        // --- Part 1: production `spawn_dedicated()`, wedged on `residuals` ---
        {
            let (handoff, mut worker) =
                BridgeRuntimeCleanupHandoff::spawn_dedicated().expect("spawn dedicated reaper");
            assert!(worker.residual_snapshot().is_empty());
            assert!(
                worker.thread.as_ref().is_some_and(|h| !h.is_finished()),
                "dedicated reaper must be alive before stop"
            );

            // Wedge: hold the production residuals mutex the reaper locks at
            // the top of every loop iteration (it can neither progress nor exit).
            let residuals_arc = Arc::clone(&worker.residuals);
            let wedged_residuals = residuals_arc.lock().unwrap();
            let started = Instant::now();
            let outcome = worker.stop_and_join();
            let elapsed = started.elapsed();
            assert_eq!(
                outcome,
                RuntimeReaperStopOutcome::TimedOut,
                "wedged reaper must time out, never block the caller"
            );
            assert!(
                elapsed >= RUNTIME_REAPER_JOIN_BUDGET,
                "bounded join must wait the full budget before giving up: {elapsed:?}"
            );
            assert!(
                elapsed < RUNTIME_REAPER_JOIN_BUDGET + Duration::from_secs(1),
                "bounded join must return shortly after the budget: {elapsed:?}"
            );
            // The still-live thread stays owned by the worker: not prematurely
            // reported as completed / joined, and no handle was dropped.
            assert!(
                worker.thread.as_ref().is_some_and(|h| !h.is_finished()),
                "wedged reaper thread must remain owned (not detached) by the worker"
            );
            // Residual recorded LOCK-FREE while the residuals mutex is still
            // held by this test (exactly the contended Drop-path fallback).
            assert!(
                worker.handoff_fallback.has_any_nonblocking(),
                "bounded join timeout must record a residual lock-free"
            );
            drop(wedged_residuals);
            let snapshot = worker.residual_snapshot();
            assert!(
                snapshot.contains(&ResidualProcess {
                    pid: owner_pid,
                    reason: ResidualReason::ReaperHandoffFailed,
                }),
                "bounded join timeout must surface ReaperHandoffFailed: {snapshot:?}"
            );
            drop(handoff);

            // Unwedged: the already-armed stop signal lets the reaper exit; the
            // retained handle is joined exactly once, promptly.
            let started = Instant::now();
            assert_eq!(
                worker.stop_and_join(),
                RuntimeReaperStopOutcome::Joined,
                "unwedged reaper must be joined by the retained handle"
            );
            assert!(
                started.elapsed() < RUNTIME_REAPER_JOIN_BUDGET,
                "joining an unwedged reaper must be prompt: {:?}",
                started.elapsed()
            );
            assert!(
                worker.thread.is_none(),
                "handle must be joined at most once"
            );
            // Idempotent: a further call is a no-op.
            assert_eq!(worker.stop_and_join(), RuntimeReaperStopOutcome::Joined);
            assert!(worker.thread.is_none());
        }

        // --- Part 2: gated backend wedged inside `waitpid_nohang`, with a real
        // `ShutdownRuntime` handoff queued behind the wedge. ---
        struct GatedReaperBackend {
            entered: Arc<std::sync::Barrier>,
            release_gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
            gated_pid: u32,
            entered_once: AtomicBool,
        }

        impl ReaperBackend for GatedReaperBackend {
            fn kill_process_group(&self, _pgid: u32, _signal: i32) -> Result<(), i32> {
                Ok(())
            }
            fn kill_pid(&self, _pid: u32, _signal: i32) -> Result<(), i32> {
                Ok(())
            }
            fn waitpid_nohang(&self, pid: u32) -> Result<WaitOutcome, i32> {
                if pid == self.gated_pid && !self.entered_once.swap(true, Ordering::AcqRel) {
                    self.entered.wait();
                    let (lock, cvar) = &*self.release_gate;
                    let mut released = lock.lock().unwrap();
                    while !*released {
                        released = cvar.wait(released).unwrap();
                    }
                }
                Ok(WaitOutcome::Exited(0))
            }
            fn probe_alive(&self, _pid: u32, _expected_starttime: u64) -> ProbeOutcome {
                ProbeOutcome::Absent
            }
        }

        let tmp = make_secure_tempdir();
        let locked_exe = LockedBinary::current_exe().expect("lock current exe");
        let rt_dir = tmp.path().join("b1_wedged_rt");
        let inst = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt_dir), None, "env_b1_wedged", &locked_exe)
                .expect("acquire"),
        );
        let inst_dir = inst.inst_dir();
        let inst_name = inst.inst_dir_name().to_owned();
        let inst_path = rt_dir
            .join(&sha256_hex(b"env_b1_wedged")[..12])
            .join(&inst_name);
        assert!(inst_path.join("owner.json").exists());
        assert!(inst_path.join("instance.lock").exists());

        let entered = Arc::new(std::sync::Barrier::new(2));
        let release_gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (handoff, mut worker) =
            BridgeRuntimeCleanupHandoff::spawn_with_backend(GatedReaperBackend {
                entered: Arc::clone(&entered),
                release_gate: Arc::clone(&release_gate),
                gated_pid: 94001,
                entered_once: AtomicBool::new(false),
            })
            .expect("spawn gated dedicated reaper");

        // Pause the dedicated reaper inside `waitpid_nohang` (blocking path)...
        handoff
            .reaper_tx
            .send(SpawnerCommand::Reap(ReapTicket {
                pid: 94001,
                expected_starttime_ticks: 1,
                inst_dir: Arc::clone(&inst_dir),
                ledger_name: String::new(),
                ledger_dev_ino: (0, 0),
                reaped_by_host: Arc::new(AtomicBool::new(false)),
                ledger_claimed: Arc::new(AtomicBool::new(true)),
                retain_ledger: Arc::new(AtomicBool::new(true)),
                enqueued_at: Instant::now(),
                consecutive_wait_errors: 0,
                slow_notified: false,
            }))
            .unwrap();
        entered.wait();
        // ...and queue the real runtime cleanup handoff BEHIND the wedge.
        handoff
            .try_handoff_shutdown(Arc::clone(&inst), false)
            .expect("handoff must be accepted while the reaper is wedged");

        let started = Instant::now();
        assert_eq!(
            worker.stop_and_join(),
            RuntimeReaperStopOutcome::TimedOut,
            "reaper wedged in a syscall path must time out, never block daemon exit"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= RUNTIME_REAPER_JOIN_BUDGET
                && elapsed < RUNTIME_REAPER_JOIN_BUDGET + Duration::from_secs(1)
        );
        // Ledgers are retained on disk (cleanup responsibility NOT dropped).
        assert!(
            inst_path.join("owner.json").exists() && inst_path.join("instance.lock").exists(),
            "bounded join timeout must retain ledgers for the next startup sweep"
        );
        let snapshot = worker.residual_snapshot();
        assert!(snapshot.contains(&ResidualProcess {
            pid: owner_pid,
            reason: ResidualReason::ReaperHandoffFailed,
        }));
        assert!(worker.thread.as_ref().is_some_and(|h| !h.is_finished()));

        // Unwedge: the reaper finishes its blocking call, observes the armed
        // stop signal, exits on its own; the retained handle joins exactly once.
        {
            let (lock, cvar) = &*release_gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        drop(handoff);
        let started = Instant::now();
        assert_eq!(worker.stop_and_join(), RuntimeReaperStopOutcome::Joined);
        assert!(started.elapsed() < RUNTIME_REAPER_JOIN_BUDGET);
        assert!(worker.thread.is_none());
        assert_eq!(worker.stop_and_join(), RuntimeReaperStopOutcome::Joined);
        // Nothing was cleaned up prematurely: the retained ledgers are still
        // on disk for the next startup sweep.
        assert!(inst_path.join("owner.json").exists());
        drop(inst);
        drop(inst_dir);

        // Prove the abandoned handoff released BOTH flocks (no leaked lock):
        // after the last handle is gone, a fresh open + non-blocking exclusive
        // `flock` on `instance.lock` and on the instance dir must succeed
        // (immediate; no cross-module fork window remains).
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(inst_path.join("instance.lock"))
            .expect("open instance.lock");
        assert_eq!(
            flock_exclusive(lock_file.as_raw_fd()),
            Ok(()),
            "instance.lock flock must have been released by the abandoned handoff"
        );
        let dir_c = std::ffi::CString::new(inst_path.to_str().unwrap()).unwrap();
        // SAFETY: opening the retained 0700 instance directory owned by this test.
        let dir_fd = unsafe {
            libc::open(
                dir_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(dir_fd >= 0, "open inst dir");
        assert_eq!(
            flock_exclusive(dir_fd),
            Ok(()),
            "inst_dirfd flock must have been released by the abandoned handoff"
        );
        // SAFETY: `dir_fd` was just opened and verified `>= 0`.
        unsafe { libc::close(dir_fd) };
    }

    /// B3-2 regression: `LockFreeHandoffResiduals` MUST NEVER overwrite
    /// unconsumed records when >64 distinct `(pid, reason)` entries arrive,
    /// MUST preserve all entries across non-destructive `snapshot_into` and
    /// `drain_into` (including under concurrent multi-threaded contention),
    /// and MUST surface `overflowed` as an observable `ReaperHandoffFailed`
    /// residual if overflow delivery ever fails.
    #[test]
    fn b3_2_lock_free_handoff_residuals_over_64_never_overwrites_and_overflowed_observable() {
        let all_reasons = [
            ResidualReason::UnreapedAfterSigkill,
            ResidualReason::EchildStillAlive,
            ResidualReason::WaitpidError,
            ResidualReason::ReaperHandoffFailed,
            ResidualReason::SignalFailed,
            ResidualReason::AcquireRollbackFailed,
            ResidualReason::RuntimeCleanupFailed,
        ];

        // --- Part 1: Single-threaded >64 (128 distinct `(pid, reason)`) ---
        let fb = LockFreeHandoffResiduals::new();
        assert!(!fb.has_any_nonblocking());
        let mut expected = Vec::with_capacity(128);
        for i in 0..128u32 {
            let pid = 50_000 + i;
            let reason = all_reasons[(i as usize) % all_reasons.len()];
            fb.record(pid, reason);
            expected.push(ResidualProcess { pid, reason });
        }
        assert!(fb.has_any_nonblocking());

        // Non-destructive snapshot #1 and #2 MUST both return all 128 distinct entries.
        for pass in 1..=2 {
            let mut snap = Vec::new();
            fb.snapshot_into(&mut snap);
            assert_eq!(
                snap.len(),
                128,
                "snapshot pass {pass} must preserve all 128 distinct residuals without overwrite"
            );
            for item in &expected {
                assert!(
                    snap.contains(item),
                    "snapshot pass {pass} missing {:?}",
                    item
                );
            }
        }

        // `drain_into` MUST return all 128 distinct entries and then leave empty.
        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), 128);
        for item in &expected {
            assert!(drained.contains(item), "drain missing {:?}", item);
        }
        assert!(!fb.has_any_nonblocking());
        let mut second_drain = Vec::new();
        fb.drain_into(&mut second_drain);
        assert!(second_drain.is_empty());

        // --- Part 2: Concurrent multi-threaded contention (>64 via `record_residual_nonblocking`) ---
        let shared_res = Arc::new(Mutex::new(Vec::<ResidualProcess>::new()));
        let shared_fb = Arc::new(LockFreeHandoffResiduals::new());
        let lock_guard = shared_res.lock().unwrap();
        let mut handles = Vec::new();
        for t in 0..4u32 {
            let r = Arc::clone(&shared_res);
            let f = Arc::clone(&shared_fb);
            handles.push(std::thread::spawn(move || {
                for j in 0..32u32 {
                    let pid = 60_000 + t * 100 + j;
                    let reason = all_reasons[((t + j) as usize) % all_reasons.len()];
                    record_residual_nonblocking(&r, &f, pid, reason);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(
            lock_guard.is_empty(),
            "held mutex must have forced all 128 recordings onto lock-free fallback"
        );
        drop(lock_guard);

        let mut conc_snap = Vec::new();
        shared_fb.snapshot_into(&mut conc_snap);
        assert_eq!(conc_snap.len(), 128);
        let mut conc_drain = Vec::new();
        shared_fb.drain_into(&mut conc_drain);
        assert_eq!(conc_drain.len(), 128);
        for t in 0..4u32 {
            for j in 0..32u32 {
                let pid = 60_000 + t * 100 + j;
                let reason = all_reasons[((t + j) as usize) % all_reasons.len()];
                assert!(conc_drain.contains(&ResidualProcess { pid, reason }));
            }
        }

        // --- Part 3: Defensive `overflowed` flag MUST be read and converted into a residual ---
        let fb_ov = LockFreeHandoffResiduals::new();
        for i in 0..HANDOFF_FALLBACK_SLOTS as u32 {
            fb_ov.record(70_000 + i, ResidualReason::UnreapedAfterSigkill);
        }
        fb_ov.close_overflow_for_test();
        fb_ov.record(79_999, ResidualReason::WaitpidError);

        let self_pid = std::process::id();
        let mut ov_snap = Vec::new();
        fb_ov.snapshot_into(&mut ov_snap);
        assert_eq!(
            ov_snap.len(),
            HANDOFF_FALLBACK_SLOTS + 1,
            "all 64 fast-path entries must remain un-overwritten plus overflowed residual"
        );
        for i in 0..HANDOFF_FALLBACK_SLOTS as u32 {
            assert!(ov_snap.contains(&ResidualProcess {
                pid: 70_000 + i,
                reason: ResidualReason::UnreapedAfterSigkill,
            }));
        }
        assert!(ov_snap.contains(&ResidualProcess {
            pid: self_pid,
            reason: ResidualReason::ReaperHandoffFailed,
        }));

        let mut ov_drain = Vec::new();
        fb_ov.drain_into(&mut ov_drain);
        assert_eq!(ov_drain.len(), HANDOFF_FALLBACK_SLOTS + 1);
        assert!(ov_drain.contains(&ResidualProcess {
            pid: self_pid,
            reason: ResidualReason::ReaperHandoffFailed,
        }));
    }

    /// #204 regression: the handoff table has a PROVABLE hard memory bound.
    /// With `with_overflow_capacity(16)` (total `64 + 16 = 80`), 200 distinct
    /// `(pid, reason)` entries plus re-recorded duplicates must never
    /// overwrite an occupied slot, duplicates must never consume a slot or
    /// count as saturation, repeated `snapshot_into` must be idempotent and
    /// non-growing, and `drain_into` must clear the live state while the
    /// cumulative metrics stay observable.
    #[test]
    fn handoff_residuals_hard_cap_never_overwrites_and_reports_saturation_metrics() {
        // PIDs >= 2^24 can never collide with the `std::process::id()` marker
        // (Linux `pid_max` <= 4_194_304), so the `+1` counts below are exact.
        const PID_BASE: u32 = 16_000_000;
        const OVERFLOW_CAP: usize = 16;
        const HARD_CAP: usize = HANDOFF_FALLBACK_SLOTS + OVERFLOW_CAP;
        let all_reasons = [
            ResidualReason::UnreapedAfterSigkill,
            ResidualReason::EchildStillAlive,
            ResidualReason::WaitpidError,
            ResidualReason::ReaperHandoffFailed,
            ResidualReason::SignalFailed,
            ResidualReason::AcquireRollbackFailed,
            ResidualReason::RuntimeCleanupFailed,
        ];
        let self_pid = std::process::id();
        let marker = ResidualProcess {
            pid: self_pid,
            reason: ResidualReason::ReaperHandoffFailed,
        };

        // --- Part 1: hard cap 64 + 16 = 80 with 200 distinct + 80 duplicates ---
        let fb = LockFreeHandoffResiduals::with_overflow_capacity(OVERFLOW_CAP);
        assert_eq!(
            fb.metrics(),
            HandoffResidualMetrics {
                fast_capacity: HANDOFF_FALLBACK_SLOTS,
                overflow_capacity: OVERFLOW_CAP,
                ..HandoffResidualMetrics::default()
            }
        );
        assert!(!fb.has_any_nonblocking());

        let mut expected = Vec::with_capacity(HARD_CAP);
        for i in 0..200u32 {
            let pid = PID_BASE + i;
            let reason = all_reasons[(i as usize) % all_reasons.len()];
            fb.record(pid, reason);
            if (i as usize) < HARD_CAP {
                expected.push(ResidualProcess { pid, reason });
            }
        }
        // Re-recording the first 80 entries must be deduplicated: no extra
        // slot, no saturation event, no change in occupancy.
        for item in &expected {
            fb.record(item.pid, item.reason);
        }

        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, HARD_CAP, "{metrics:?}");
        assert_eq!(metrics.peak_occupied, HARD_CAP, "{metrics:?}");
        assert_eq!(metrics.overflow_entries_recorded, OVERFLOW_CAP as u64);
        assert_eq!(
            metrics.overflow_saturated_events, 120,
            "the 120 over-cap distinct entries must each count one saturation event"
        );
        assert!(metrics.overflow_active);
        assert!(fb.has_any_nonblocking());

        // 10 idempotent snapshots: the 80 exact entries plus the
        // `ReaperHandoffFailed` marker, never growing, never destructive.
        for pass in 1..=10 {
            let mut snap = Vec::new();
            fb.snapshot_into(&mut snap);
            assert_eq!(
                snap.len(),
                HARD_CAP + 1,
                "snapshot pass {pass} must return exactly 80 entries + marker"
            );
            for item in &expected {
                assert!(
                    snap.contains(item),
                    "snapshot pass {pass} missing {:?} (slot overwritten?)",
                    item
                );
            }
            assert!(
                snap.contains(&marker),
                "snapshot pass {pass} missing marker"
            );
        }
        assert_eq!(fb.metrics().current_occupied, HARD_CAP);

        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), HARD_CAP + 1);
        for item in &expected {
            assert!(drained.contains(item), "drain missing {:?}", item);
        }
        assert!(drained.contains(&marker));
        assert!(!fb.has_any_nonblocking());

        // Live state cleared, cumulative history retained and observable.
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0);
        assert!(!after.overflow_active);
        assert_eq!(after.peak_occupied, HARD_CAP);
        assert_eq!(after.overflow_entries_recorded, OVERFLOW_CAP as u64);
        assert_eq!(after.overflow_saturated_events, 120);

        // After the drain the table is fully reusable: a fresh distinct
        // entry lands in the fast path with no overflow latch.
        fb.record(PID_BASE + 999, ResidualReason::WaitpidError);
        let reused = fb.metrics();
        assert_eq!(reused.current_occupied, 1);
        assert!(!reused.overflow_active);
        assert_eq!(reused.overflow_entries_recorded, OVERFLOW_CAP as u64);
        let mut reused_snap = Vec::new();
        fb.snapshot_into(&mut reused_snap);
        assert_eq!(
            reused_snap,
            vec![ResidualProcess {
                pid: PID_BASE + 999,
                reason: ResidualReason::WaitpidError,
            }]
        );

        // --- Part 2: zero overflow capacity => fast path only (64) ---
        let fb_fast_only = LockFreeHandoffResiduals::with_overflow_capacity(0);
        assert_eq!(fb_fast_only.metrics().overflow_capacity, 0);
        for i in 0..(HANDOFF_FALLBACK_SLOTS + 3) as u32 {
            fb_fast_only.record(PID_BASE + 2_000 + i, ResidualReason::EchildStillAlive);
        }
        let fast_only = fb_fast_only.metrics();
        assert_eq!(fast_only.current_occupied, HANDOFF_FALLBACK_SLOTS);
        assert_eq!(fast_only.peak_occupied, HANDOFF_FALLBACK_SLOTS);
        assert_eq!(fast_only.overflow_entries_recorded, 0);
        assert_eq!(fast_only.overflow_saturated_events, 3);
        assert!(fast_only.overflow_active);
        let mut fast_only_snap = Vec::new();
        fb_fast_only.snapshot_into(&mut fast_only_snap);
        assert_eq!(fast_only_snap.len(), HANDOFF_FALLBACK_SLOTS + 1);
        for i in 0..HANDOFF_FALLBACK_SLOTS as u32 {
            assert!(fast_only_snap.contains(&ResidualProcess {
                pid: PID_BASE + 2_000 + i,
                reason: ResidualReason::EchildStillAlive,
            }));
        }
        assert!(fast_only_snap.contains(&marker));
    }

    /// #204 regression: under sustained `residuals` mutex contention with a
    /// stopped reaper (nothing drains), 8 threads hammering the `Drop`-path
    /// `record_residual_nonblocking` 10,000 times (over-cap distinct PIDs
    /// interleaved with repeated PIDs) must stay strictly bounded and
    /// non-blocking: every thread finishes fast without panicking, the table
    /// never exceeds `64 + cap` occupied slots, and the saturation surfaces
    /// as an observable `ReaperHandoffFailed` on the next drain.
    #[test]
    fn handoff_residuals_sustained_mutex_contention_with_stopped_reaper_stays_bounded() {
        const PID_BASE: u32 = 16_000_000;
        const OVERFLOW_CAP: usize = 64;
        const HARD_CAP: usize = HANDOFF_FALLBACK_SLOTS + OVERFLOW_CAP;
        const THREADS: u32 = 8;
        const CALLS_PER_THREAD: u32 = 1_250; // 10,000 recordings in total
        let all_reasons = [
            ResidualReason::UnreapedAfterSigkill,
            ResidualReason::EchildStillAlive,
            ResidualReason::WaitpidError,
            ResidualReason::ReaperHandoffFailed,
            ResidualReason::SignalFailed,
            ResidualReason::AcquireRollbackFailed,
            ResidualReason::RuntimeCleanupFailed,
        ];

        let residuals = Arc::new(Mutex::new(Vec::<ResidualProcess>::new()));
        let fallback = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(
            OVERFLOW_CAP,
        ));

        // Simulate a reaper that stopped without draining while the shared
        // `residuals` mutex stays held: every recording must go lock-free.
        let held = residuals.lock().unwrap();
        let started = Instant::now();
        let mut handles = Vec::with_capacity(THREADS as usize);
        for t in 0..THREADS {
            let r = Arc::clone(&residuals);
            let f = Arc::clone(&fallback);
            handles.push(std::thread::spawn(move || {
                for j in 0..CALLS_PER_THREAD {
                    let (pid, reason) = if j % 2 == 0 {
                        // Over-cap distinct entries: 8 x 625 = 5,000 distinct.
                        (
                            PID_BASE + t * 2_000 + j,
                            all_reasons[((t + j) as usize) % all_reasons.len()],
                        )
                    } else {
                        // Repeated entries shared by every thread: 50 distinct.
                        (
                            PID_BASE + 20_000 + (j % 50),
                            ResidualReason::ReaperHandoffFailed,
                        )
                    };
                    record_residual_nonblocking(&r, &f, pid, reason);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("recording thread must not panic");
        }
        let elapsed = started.elapsed();
        assert!(
            held.is_empty(),
            "held mutex must have forced all 10,000 recordings onto the lock-free table"
        );
        drop(held);
        assert!(
            elapsed < Duration::from_millis(500),
            "10,000 lock-free recordings must complete quickly, took {elapsed:?}"
        );

        let metrics = fallback.metrics();
        assert!(
            metrics.current_occupied <= HARD_CAP,
            "hard cap violated: {metrics:?}"
        );
        assert_eq!(metrics.current_occupied, HARD_CAP, "{metrics:?}");
        assert_eq!(metrics.overflow_entries_recorded, OVERFLOW_CAP as u64);
        assert!(metrics.overflow_saturated_events > 0, "{metrics:?}");
        assert!(
            metrics.overflow_saturated_events <= 10_000 - HARD_CAP as u64,
            "{metrics:?}"
        );
        assert!(metrics.overflow_active);
        // Peak counts reserved credits too, so under 8 concurrent recorders
        // it may exceed the stored-entry bound by at most one per thread.
        assert!(
            metrics.peak_occupied >= HARD_CAP
                && metrics.peak_occupied <= HARD_CAP + THREADS as usize,
            "{metrics:?}"
        );
        assert!(fallback.has_any_nonblocking());

        // `snapshot_into` and `drain_into` deduplicate on output, so both
        // yield the same set. Concurrent repeats of one `(pid, reason)` are
        // resolved by the stable probe order + lowest-slot-wins rollback, and
        // in any case the fixed table never breaks the hard cap or the output.
        let mut snapshot = Vec::new();
        fallback.snapshot_into(&mut snapshot);
        assert!(
            snapshot.len() >= 2 && snapshot.len() <= HARD_CAP + 1,
            "{snapshot:?}"
        );
        let marker = ResidualProcess {
            pid: std::process::id(),
            reason: ResidualReason::ReaperHandoffFailed,
        };
        assert!(
            snapshot.contains(&marker),
            "saturation marker missing: {snapshot:?}"
        );
        assert!(snapshot.iter().all(|r| r == &marker || r.pid >= PID_BASE));

        let mut drained = Vec::new();
        fallback.drain_into(&mut drained);
        assert_eq!(
            drained.len(),
            snapshot.len(),
            "drain must export the snapshot set"
        );
        assert!(drained.contains(&marker));
        let after = fallback.metrics();
        assert_eq!(after.current_occupied, 0);
        assert!(!after.overflow_active);
        assert_eq!(after.peak_occupied, metrics.peak_occupied);
        assert_eq!(
            after.overflow_entries_recorded,
            metrics.overflow_entries_recorded
        );
        assert_eq!(
            after.overflow_saturated_events,
            metrics.overflow_saturated_events
        );
    }

    /// #204 observability: `HandoffResidualMetrics` and the derived one-line
    /// shutdown warning carry numeric capacities / counters only — never a
    /// `/`, path, pid list or credential — and the default report exposes
    /// the production `64 + 1024` capacities with zeroed counters.
    #[test]
    fn handoff_residual_metrics_and_shutdown_warning_line_are_sanitized() {
        let default = HandoffResidualMetrics::default();
        assert_eq!(default.fast_capacity, 64);
        assert_eq!(default.overflow_capacity, 1024);
        assert_eq!(default.fast_capacity, HANDOFF_FALLBACK_SLOTS);
        assert_eq!(default.overflow_capacity, HANDOFF_OVERFLOW_SLOTS);
        assert_eq!(default.current_occupied, 0);
        assert_eq!(default.peak_occupied, 0);
        assert_eq!(default.overflow_entries_recorded, 0);
        assert_eq!(default.overflow_saturated_events, 0);
        assert_eq!(default.overflow_contention_bailouts, 0);
        assert_eq!(default.overflow_token_exhausted_events, 0);
        assert!(!default.overflow_active);
        assert!(!default.overflow_observed());
        assert!(!format!("{default:?}").contains('/'));

        let report = BridgeShutdownReport::default();
        assert_eq!(report.handoff_metrics, default);
        assert!(!format!("{report:?}").contains('/'));

        let overflowed = HandoffResidualMetrics {
            current_occupied: 1088,
            peak_occupied: 1088,
            overflow_entries_recorded: 1024,
            overflow_saturated_events: 7,
            overflow_contention_bailouts: 3,
            overflow_token_exhausted_events: 2,
            overflow_active: true,
            ..HandoffResidualMetrics::default()
        };
        assert!(overflowed.overflow_observed());
        assert!(!format!("{overflowed:?}").contains('/'));
        let line = format_handoff_overflow_warning(&overflowed);
        assert_eq!(line.lines().count(), 1, "exactly one stderr line: {line}");
        assert!(!line.contains('/'), "no path separator: {line}");
        for needle in ["64", "1024", "1088", "7", "3", "2", "true"] {
            assert!(line.contains(needle), "warning must carry {needle}: {line}");
        }
        // Only the overflow counters gate the warning, never the capacities.
        assert!(
            HandoffResidualMetrics {
                overflow_entries_recorded: 1,
                ..HandoffResidualMetrics::default()
            }
            .overflow_observed()
        );
        assert!(
            HandoffResidualMetrics {
                overflow_saturated_events: 1,
                ..HandoffResidualMetrics::default()
            }
            .overflow_observed()
        );
        assert!(
            HandoffResidualMetrics {
                overflow_contention_bailouts: 1,
                ..HandoffResidualMetrics::default()
            }
            .overflow_observed()
        );
        assert!(
            HandoffResidualMetrics {
                overflow_token_exhausted_events: 1,
                ..HandoffResidualMetrics::default()
            }
            .overflow_observed()
        );
        assert!(
            !HandoffResidualMetrics {
                current_occupied: 1088,
                peak_occupied: 1088,
                overflow_active: true,
                ..HandoffResidualMetrics::default()
            }
            .overflow_observed()
        );
    }

    /// #204 production wiring: the dedicated runtime-cleanup reaper shares
    /// its bounded handoff table with `BridgeRuntimeCleanupWorker`, whose
    /// `handoff_residual_metrics()` exposes the default `64 + 1024` hard cap
    /// and the saturation produced by a held-mutex burst; the sticky marker
    /// surfaces as an observable `ReaperHandoffFailed` once the reaper
    /// drains, while the cumulative counters stay exported afterwards.
    #[test]
    fn bridge_runtime_cleanup_worker_handoff_metrics_expose_default_caps_and_saturation() {
        const PID_BASE: u32 = 16_000_000;
        let hard_cap = HANDOFF_FALLBACK_SLOTS + HANDOFF_OVERFLOW_SLOTS;
        let (handoff, mut worker) = BridgeRuntimeCleanupHandoff::spawn_dedicated().unwrap();
        let initial = worker.handoff_residual_metrics();
        assert_eq!(initial, HandoffResidualMetrics::default());
        assert_eq!(initial.fast_capacity, 64);
        assert_eq!(initial.overflow_capacity, 1024);

        // Reaper stopped (never drains) + shared `residuals` mutex held:
        // twice the hard cap in distinct entries must saturate at exactly
        // `64 + 1024` occupied slots.
        let held = worker.residuals.lock().unwrap();
        for i in 0..(2 * hard_cap) as u32 {
            record_residual_nonblocking(
                &worker.residuals,
                &worker.handoff_fallback,
                PID_BASE + i,
                ResidualReason::ReaperHandoffFailed,
            );
        }
        let saturated = worker.handoff_residual_metrics();
        assert_eq!(saturated.current_occupied, hard_cap, "{saturated:?}");
        assert_eq!(saturated.peak_occupied, hard_cap, "{saturated:?}");
        assert_eq!(
            saturated.overflow_entries_recorded,
            HANDOFF_OVERFLOW_SLOTS as u64
        );
        assert_eq!(
            saturated.overflow_saturated_events, hard_cap as u64,
            "{saturated:?}"
        );
        assert!(saturated.overflow_active);
        assert!(saturated.overflow_observed());
        assert!(held.is_empty());
        // While the mutex stays held the reaper cannot drain, so the
        // best-effort `try_residual_snapshot` (mutex `WouldBlock` => fallback
        // table only) deterministically sees the whole saturated table.
        let snapshot = worker.try_residual_snapshot();
        assert_eq!(snapshot.len(), hard_cap + 1);
        assert!(snapshot.iter().any(
            |r| r.pid == std::process::id() && r.reason == ResidualReason::ReaperHandoffFailed
        ));
        drop(held);

        // The healthy reaper drains the table on its next loop pass and then
        // exits; after the bounded join there is no concurrent drainer left,
        // so the exported set is exactly the drained table plus the marker.
        assert_eq!(worker.stop_and_join(), RuntimeReaperStopOutcome::Joined);
        drop(handoff);
        let exported = worker.residual_snapshot();
        assert_eq!(exported.len(), hard_cap + 1, "{exported:?}");
        assert!(exported.iter().any(
            |r| r.pid == std::process::id() && r.reason == ResidualReason::ReaperHandoffFailed
        ));
        let after = worker.handoff_residual_metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert!(!after.overflow_active);
        assert_eq!(after.peak_occupied, hard_cap);
        assert_eq!(
            after.overflow_entries_recorded,
            HANDOFF_OVERFLOW_SLOTS as u64
        );
        assert_eq!(after.overflow_saturated_events, hard_cap as u64);
        assert!(after.overflow_observed());
    }

    /// #204 M-B1 regression: repeating one entry on an EMPTY table with a
    /// changing probe cursor used to consume the whole fixed table. The same
    /// packed value must be deduplicated without consuming any extra slot.
    #[test]
    fn handoff_residuals_repeated_empty_table_deduplicates_without_consuming_capacity() {
        let fb = LockFreeHandoffResiduals::with_overflow_capacity(4);
        let item = ResidualProcess {
            pid: 16_100_000,
            reason: ResidualReason::UnreapedAfterSigkill,
        };
        for _ in 0..(HANDOFF_FALLBACK_SLOTS + 8) {
            fb.record(item.pid, item.reason);
        }
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 1, "{metrics:?}");
        assert_eq!(metrics.peak_occupied, 1, "{metrics:?}");
        assert_eq!(metrics.overflow_entries_recorded, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        assert!(!metrics.overflow_observed(), "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot, vec![item]);
    }

    /// #204 M-B1 regression: repeating existing entries on a HALF-FULL fast
    /// table must deduplicate in place and never spill into free slots.
    #[test]
    fn handoff_residuals_repeated_half_full_table_stays_deduplicated() {
        const FILL: usize = HANDOFF_FALLBACK_SLOTS / 2;
        const PID_BASE: u32 = 16_110_000;
        let fb = LockFreeHandoffResiduals::with_overflow_capacity(8);
        let mut expected = Vec::with_capacity(FILL);
        for i in 0..FILL as u32 {
            let item = ResidualProcess {
                pid: PID_BASE + i,
                reason: ResidualReason::SignalFailed,
            };
            fb.record(item.pid, item.reason);
            expected.push(item);
        }
        for _ in 0..4 {
            for item in &expected {
                fb.record(item.pid, item.reason);
            }
        }
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, FILL, "{metrics:?}");
        assert_eq!(metrics.peak_occupied, FILL, "{metrics:?}");
        assert_eq!(metrics.overflow_entries_recorded, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), FILL, "{snapshot:?}");
        for item in &expected {
            assert!(snapshot.contains(item), "snapshot missing {item:?}");
        }
    }

    /// #204 M-B1 regression: repeating entries stored in a HALF-FULL overflow
    /// table (fast path full of distinct entries) must confirm the existing
    /// overflow entry instead of inserting a duplicate into a free slot.
    #[test]
    fn handoff_residuals_repeated_overflow_half_full_stays_deduplicated() {
        const OVERFLOW_CAP: usize = 16;
        const OVERFLOW_FILL: usize = OVERFLOW_CAP / 2;
        const PID_BASE: u32 = 16_120_000;
        let fb = LockFreeHandoffResiduals::with_overflow_capacity(OVERFLOW_CAP);
        let mut expected = Vec::new();
        for i in 0..HANDOFF_FALLBACK_SLOTS as u32 {
            let item = ResidualProcess {
                pid: PID_BASE + i,
                reason: ResidualReason::EchildStillAlive,
            };
            fb.record(item.pid, item.reason);
            expected.push(item);
        }
        let mut overflow_items = Vec::new();
        for i in 0..OVERFLOW_FILL as u32 {
            let item = ResidualProcess {
                pid: PID_BASE + 10_000 + i,
                reason: ResidualReason::WaitpidError,
            };
            fb.record(item.pid, item.reason);
            expected.push(item.clone());
            overflow_items.push(item);
        }
        for _ in 0..4 {
            for item in &overflow_items {
                fb.record(item.pid, item.reason);
            }
        }
        let expected_total = HANDOFF_FALLBACK_SLOTS + OVERFLOW_FILL;
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, expected_total, "{metrics:?}");
        assert_eq!(metrics.peak_occupied, expected_total, "{metrics:?}");
        assert_eq!(
            metrics.overflow_entries_recorded, OVERFLOW_FILL as u64,
            "{metrics:?}"
        );
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        assert!(metrics.overflow_observed(), "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), expected_total, "{snapshot:?}");
        for item in &expected {
            assert!(snapshot.contains(item), "snapshot missing {item:?}");
        }
    }

    /// #204 M-B1 regression: concurrent `record` calls for the SAME key must
    /// still deduplicate to exactly one slot (both on an empty fast table and
    /// in a half-full overflow table behind a full fast table).
    #[test]
    fn handoff_residuals_concurrent_same_key_deduplicates_across_threads() {
        const THREADS: usize = 8;
        const ROUNDS: usize = 32;
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));

        // Fast path: empty table, all threads race on one packed value.
        for _ in 0..ROUNDS {
            let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(8));
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                let fb = Arc::clone(&fb);
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    fb.record(16_200_000, ResidualReason::ReaperHandoffFailed);
                }));
            }
            for handle in handles {
                handle.join().expect("record thread must not panic");
            }
            let metrics = fb.metrics();
            assert_eq!(metrics.current_occupied, 1, "{metrics:?}");
            assert_eq!(metrics.overflow_entries_recorded, 0, "{metrics:?}");
            assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
            assert!(metrics.peak_occupied >= 1 && metrics.peak_occupied <= THREADS);
            let mut snapshot = Vec::new();
            fb.snapshot_into(&mut snapshot);
            assert_eq!(
                snapshot,
                vec![ResidualProcess {
                    pid: 16_200_000,
                    reason: ResidualReason::ReaperHandoffFailed,
                }]
            );
        }

        // Overflow path: fast table full of 64 distinct entries; all threads
        // race on one packed value in the overflow half.
        for _ in 0..ROUNDS {
            let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(16));
            for i in 0..HANDOFF_FALLBACK_SLOTS as u32 {
                fb.record(16_210_000 + i, ResidualReason::UnreapedAfterSigkill);
            }
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                let fb = Arc::clone(&fb);
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    fb.record(16_220_000, ResidualReason::SignalFailed);
                }));
            }
            for handle in handles {
                handle.join().expect("record thread must not panic");
            }
            let metrics = fb.metrics();
            assert_eq!(
                metrics.current_occupied,
                HANDOFF_FALLBACK_SLOTS + 1,
                "{metrics:?}"
            );
            assert_eq!(metrics.overflow_entries_recorded, 1, "{metrics:?}");
            assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
            let mut snapshot = Vec::new();
            fb.snapshot_into(&mut snapshot);
            assert_eq!(snapshot.len(), HANDOFF_FALLBACK_SLOTS + 1);
            assert!(snapshot.contains(&ResidualProcess {
                pid: 16_220_000,
                reason: ResidualReason::SignalFailed,
            }));
        }
    }

    /// #204 M-B1 regression: when `drain_into` leaves a hole before an
    /// existing entry (controlled pause), re-recording that existing entry
    /// must find and deduplicate the still-present entry, not fill the hole
    /// with a duplicate. Also verifies per-slot occupancy release while the
    /// drain is paused and that the final drain leaves the table empty.
    #[test]
    fn handoff_residuals_repeated_after_drain_hole_reuses_no_extra_slot() {
        const FILL: usize = 8;
        const PID_BASE: u32 = 16_300_000;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(16));
        let mut expected = Vec::new();
        for i in 0..FILL as u32 {
            let item = ResidualProcess {
                pid: PID_BASE + i,
                reason: ResidualReason::WaitpidError,
            };
            fb.record(item.pid, item.reason);
            expected.push(item);
        }
        let drain_pause = fb.arm_drain_pause_for_test(1);
        let drain_handle = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(
            drain_pause.wait_reached(Duration::from_secs(2)),
            "controlled drain must reach the pause point"
        );
        // Slot 0 (former entry 0) is now a hole; the other 7 entries remain.
        assert_eq!(
            fb.metrics().current_occupied,
            FILL - 1,
            "{:?}",
            fb.metrics()
        );
        // Re-record entry 1, which sits AFTER the hole.
        fb.record(expected[1].pid, expected[1].reason);
        let paused_metrics = fb.metrics();
        assert_eq!(
            paused_metrics.current_occupied,
            FILL - 1,
            "repeating an existing entry after a drain hole must not consume a slot: {paused_metrics:?}"
        );
        assert_eq!(paused_metrics.peak_occupied, FILL, "{paused_metrics:?}");
        assert_eq!(paused_metrics.overflow_saturated_events, 0);
        drain_pause.release();
        let drained = drain_handle.join();
        assert_eq!(drained.len(), FILL, "{drained:?}");
        for item in &expected {
            assert!(drained.contains(item), "drain missing {item:?}");
        }
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert!(!after.overflow_active, "{after:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert!(snapshot.is_empty(), "{snapshot:?}");
    }

    /// #204 M-B2 regression: pause a drain mid-table, concurrently refill the
    /// cleared slots, and assert occupancy/peak never double-count the old
    /// and new generation of the same slots. Per-slot release bounds the
    /// concurrent snapshot error to the table capacity plus at most one
    /// in-flight `record` credit per concurrent writer; the final drain must
    /// still return to zero.
    #[test]
    fn handoff_residuals_paused_drain_concurrent_refill_bounds_peak_and_drains_to_zero() {
        const OVERFLOW_CAP: usize = 16;
        const HARD_CAP: usize = HANDOFF_FALLBACK_SLOTS + OVERFLOW_CAP;
        const PAUSE_AFTER: usize = 32;
        const REFILL_THREADS: usize = 4;
        const REFILL_PER_THREAD: usize = PAUSE_AFTER / REFILL_THREADS;
        const PID_BASE: u32 = 16_400_000;

        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(
            OVERFLOW_CAP,
        ));
        let mut original = Vec::with_capacity(HARD_CAP);
        for i in 0..HARD_CAP as u32 {
            let item = ResidualProcess {
                pid: PID_BASE + i,
                reason: ResidualReason::EchildStillAlive,
            };
            fb.record(item.pid, item.reason);
            original.push(item);
        }
        let initial = fb.metrics();
        assert_eq!(initial.current_occupied, HARD_CAP, "{initial:?}");
        assert_eq!(initial.peak_occupied, HARD_CAP, "{initial:?}");
        assert_eq!(initial.overflow_entries_recorded, OVERFLOW_CAP as u64);

        let drain_pause = fb.arm_drain_pause_for_test(PAUSE_AFTER);
        let drain_handle = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(
            drain_pause.wait_reached(Duration::from_secs(2)),
            "controlled drain must reach the pause point"
        );

        // The drain has cleared PAUSE_AFTER slots but not yet returned. Fill
        // those holes with a new generation of distinct entries.
        let started = Arc::new(std::sync::Barrier::new(REFILL_THREADS));
        let mut handles = Vec::with_capacity(REFILL_THREADS);
        for t in 0..REFILL_THREADS {
            let fb = Arc::clone(&fb);
            let started = Arc::clone(&started);
            handles.push(std::thread::spawn(move || {
                started.wait();
                for j in 0..REFILL_PER_THREAD {
                    fb.record(
                        PID_BASE + 50_000 + (t * REFILL_PER_THREAD + j) as u32,
                        ResidualReason::SignalFailed,
                    );
                }
            }));
        }
        for handle in handles {
            handle.join().expect("refill thread must not panic");
        }
        let during = fb.metrics();
        assert_eq!(
            during.current_occupied, HARD_CAP,
            "drain must release each cleared slot before refill credits are added: {during:?}"
        );
        assert!(
            during.peak_occupied >= HARD_CAP && during.peak_occupied <= HARD_CAP + REFILL_THREADS,
            "peak must stay within capacity + concurrent in-flight writers: {during:?}"
        );

        drain_pause.release();
        let drained_first = drain_handle.join();
        assert_eq!(drained_first.len(), HARD_CAP, "{drained_first:?}");
        for item in &original {
            assert!(drained_first.contains(item), "drain missing {item:?}");
        }
        let after_first = fb.metrics();
        assert_eq!(after_first.current_occupied, PAUSE_AFTER, "{after_first:?}");
        assert!(after_first.peak_occupied <= HARD_CAP + REFILL_THREADS);

        let mut drained_second = Vec::new();
        fb.drain_into(&mut drained_second);
        assert_eq!(drained_second.len(), PAUSE_AFTER, "{drained_second:?}");
        for i in 0..PAUSE_AFTER as u32 {
            let expected = ResidualProcess {
                pid: PID_BASE + 50_000 + i,
                reason: ResidualReason::SignalFailed,
            };
            assert!(
                drained_second.contains(&expected),
                "second drain missing {expected:?}"
            );
        }
        let final_metrics = fb.metrics();
        assert_eq!(final_metrics.current_occupied, 0, "{final_metrics:?}");
        assert!(!final_metrics.overflow_active, "{final_metrics:?}");
        assert!(final_metrics.peak_occupied <= HARD_CAP + REFILL_THREADS);
    }

    /// #204 M-B1a regression: last-free-slot same-key race. The fast table is
    /// full and only the single overflow slot is free; A skips slot 0, the
    /// paused drain frees slot 0, B claims slot 0 with key K, A claims the
    /// last slot with the same K, and C records a distinct key Z while both K
    /// candidates are unresolved. Z must be preserved, K must occupy exactly
    /// one slot, and no saturation event may be reported.
    #[test]
    fn handoff_residuals_last_slot_same_key_race_preserves_other_key() {
        const PID_BASE: u32 = 16_500_000;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let mut expected = Vec::new();
        for i in 0..HANDOFF_FALLBACK_SLOTS as u32 {
            let item = ResidualProcess {
                pid: PID_BASE + i,
                reason: ResidualReason::EchildStillAlive,
            };
            fb.record(item.pid, item.reason);
            expected.push(item);
        }
        let initial = fb.metrics();
        assert_eq!(
            initial.current_occupied, HANDOFF_FALLBACK_SLOTS,
            "{initial:?}"
        );
        assert_eq!(initial.overflow_entries_recorded, 0);

        let k = ResidualProcess {
            pid: PID_BASE + 5_000,
            reason: ResidualReason::SignalFailed,
        };
        let z = ResidualProcess {
            pid: PID_BASE + 6_000,
            reason: ResidualReason::WaitpidError,
        };

        // A pauses after skipping occupied slot 0 (first occupied fast slot).
        let a_p3 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT, Some(1), Some(11));
        let a_handle = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, 11);
        assert!(
            a_p3.wait_reached(Duration::from_secs(2)),
            "A must pause after skipping the first occupied slot"
        );

        // Drain clears slot 0 only, then pauses before touching the rest.
        let drain_pause = fb.arm_drain_pause_for_test(1);
        let drain_handle = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(
            drain_pause.wait_reached(Duration::from_secs(2)),
            "controlled drain must pause after clearing slot 0"
        );

        // B records K normally into the freed slot 0.
        fb.record(k.pid, k.reason);

        // A resumes, skips the remaining fast slots, claims the last free
        // overflow slot with K, then pauses before post-insert confirmation.
        let a_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(11));
        a_p3.release();
        assert!(
            a_p6.wait_reached(Duration::from_secs(2)),
            "A must pause before confirming its duplicate candidate"
        );

        // C records a distinct key Z while both K candidates are present.
        // Old implementation saturated here and lost Z.
        fb.record(z.pid, z.reason);

        // Finish A while the drain stays paused after slot 0.
        a_p6.release();
        a_handle.join();

        let metrics = fb.metrics();
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        // A's transient duplicate overflow candidate plus Z both claimed the
        // single overflow slot; the cumulative counter counts both claims.
        assert_eq!(metrics.overflow_entries_recorded, 2, "{metrics:?}");

        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        let mut expected_final = expected[1..].to_vec();
        expected_final.push(k.clone());
        expected_final.push(z.clone());
        assert_eq!(
            snapshot.len(),
            expected_final.len(),
            "unexpected snapshot: {snapshot:?}"
        );
        for item in &expected_final {
            assert!(
                snapshot.contains(item),
                "snapshot missing {item:?}: {snapshot:?}"
            );
        }
        assert!(
            snapshot.contains(&z),
            "Z must be preserved, not saturated away: {snapshot:?}"
        );
        assert_eq!(
            snapshot
                .iter()
                .filter(|r| r.pid == k.pid && r.reason == k.reason)
                .count(),
            1,
            "K must occupy exactly one slot: {snapshot:?}"
        );

        // Resume the paused drain: it continues from slot 1 and exports the
        // original drained entry plus every entry still in slots 1..64 (Z
        // included); B's K in slot 0 was written after the drain passed it and
        // is exported by the next drain.
        drain_pause.release();
        let first_drain = drain_handle.join();
        let mut expected_first_drain = expected.clone();
        expected_first_drain.push(z.clone());
        assert_eq!(
            first_drain.len(),
            expected_first_drain.len(),
            "{first_drain:?}"
        );
        for item in &expected_first_drain {
            assert!(
                first_drain.contains(item),
                "first drain missing {item:?}: {first_drain:?}"
            );
        }
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![k.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert_eq!(after.overflow_saturated_events, 0, "{after:?}");
        assert!(!after.overflow_active, "{after:?}");
    }

    /// #204 M-B1b regression: after an old writer's record was fully drained,
    /// new writes of a different key Y into slot 0 and the same key X into
    /// slot 1 must both survive when the stale writer resumes its duplicate
    /// confirmation. It must not clear slot 1's new-round X.
    #[test]
    fn handoff_residuals_stale_confirmation_does_not_clear_new_round_record() {
        const PID_BASE: u32 = 16_510_000;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(4));
        let x = ResidualProcess {
            pid: PID_BASE + 1,
            reason: ResidualReason::UnreapedAfterSigkill,
        };
        let y = ResidualProcess {
            pid: PID_BASE + 2,
            reason: ResidualReason::SignalFailed,
        };

        let a_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(12));
        let a_handle = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), x.pid, x.reason, 12);
        assert!(
            a_p6.wait_reached(Duration::from_secs(2)),
            "A must pause before confirming its claimed slot"
        );

        // Full drain takes the old X and returns.
        let mut first_drain = Vec::new();
        fb.drain_into(&mut first_drain);
        assert_eq!(first_drain, vec![x.clone()], "{first_drain:?}");
        assert_eq!(fb.metrics().current_occupied, 0, "{:?}", fb.metrics());

        // New round: Y into the lowest free slot, independent X into the next.
        fb.record(y.pid, y.reason);
        fb.record(x.pid, x.reason);
        let during = fb.metrics();
        assert_eq!(during.current_occupied, 2, "{during:?}");
        assert_eq!(during.overflow_saturated_events, 0, "{during:?}");
        assert!(!during.overflow_active, "{during:?}");

        a_p6.release();
        a_handle.join();

        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 2, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot, vec![y.clone(), x.clone()], "{snapshot:?}");

        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![y.clone(), x.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert_eq!(after.overflow_saturated_events, 0, "{after:?}");
        assert!(!after.overflow_active, "{after:?}");
    }

    /// #204 M-B1b ABA regression: an old writer paused before confirming its
    /// own slot is drained and replaced by a NEW record of the SAME key in the
    /// same slot. Resuming the stale writer must neither clear the new record
    /// nor release its credit twice; the exact key set, credit and final drain
    /// stay intact.
    #[test]
    fn handoff_residuals_stale_writer_does_not_clear_replaced_same_slot_record() {
        const PID_BASE: u32 = 16_515_000;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(4));
        let x = ResidualProcess {
            pid: PID_BASE + 1,
            reason: ResidualReason::WaitpidError,
        };

        let a_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(13));
        let a_handle = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), x.pid, x.reason, 13);
        assert!(
            a_p6.wait_reached(Duration::from_secs(2)),
            "A must pause before confirming its claimed slot"
        );

        let mut first_drain = Vec::new();
        fb.drain_into(&mut first_drain);
        assert_eq!(first_drain, vec![x.clone()], "{first_drain:?}");
        assert_eq!(fb.metrics().current_occupied, 0);

        // New round writes the same key into the same lowest free slot.
        fb.record(x.pid, x.reason);
        let during = fb.metrics();
        assert_eq!(during.current_occupied, 1, "{during:?}");
        assert_eq!(during.overflow_saturated_events, 0, "{during:?}");

        a_p6.release();
        a_handle.join();

        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 1, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot, vec![x.clone()], "{snapshot:?}");
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![x.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert_eq!(after.overflow_saturated_events, 0, "{after:?}");
        assert!(!after.overflow_active, "{after:?}");
    }

    /// #204 S2 regression: a writer pauses after deciding on saturation while
    /// still holding its credit; a drain clears the old slots/marker meanwhile.
    /// `has_any_nonblocking` must stay `true` both while the writer holds its
    /// credit and after it publishes the sticky marker and drops the credit,
    /// and must return `false` only after the marker is drained.
    #[test]
    fn handoff_has_any_nonblocking_rechecks_saturation_marker_after_drain_race() {
        const PID_BASE: u32 = 16_518_000;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let mut all = Vec::new();
        for i in 0..(HANDOFF_FALLBACK_SLOTS + 1) as u32 {
            let item = ResidualProcess {
                pid: PID_BASE + i,
                reason: ResidualReason::EchildStillAlive,
            };
            fb.record(item.pid, item.reason);
            all.push(item);
        }
        assert!(fb.has_any_nonblocking());

        let publish_pause =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_FAILURE_PUBLISH, Some(1), Some(14));
        let c = RecordPauseGuard::spawn_tagged(
            Arc::clone(&fb),
            PID_BASE + 9_000,
            ResidualReason::SignalFailed,
            14,
        );
        assert!(
            publish_pause.wait_reached(Duration::from_secs(2)),
            "saturating writer must pause before publishing the marker"
        );

        // Drain clears all old entries (and the old false marker) while the
        // saturating writer still holds its reserved credit.
        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), all.len(), "{drained:?}");
        for item in &all {
            assert!(drained.contains(item), "drain missing {item:?}");
        }
        let mid = fb.metrics();
        assert_eq!(mid.current_occupied, 1, "{mid:?}");
        assert!(!mid.overflow_active, "{mid:?}");
        assert!(
            fb.has_any_nonblocking(),
            "in-flight saturating writer credit must keep has_any true"
        );

        publish_pause.release();
        c.join();
        let after_publish = fb.metrics();
        assert_eq!(after_publish.current_occupied, 0, "{after_publish:?}");
        assert_eq!(
            after_publish.overflow_saturated_events, 1,
            "{after_publish:?}"
        );
        assert_eq!(
            after_publish.overflow_contention_bailouts, 0,
            "{after_publish:?}"
        );
        assert_eq!(
            after_publish.overflow_token_exhausted_events, 0,
            "{after_publish:?}"
        );
        assert!(after_publish.overflow_active, "{after_publish:?}");
        assert!(
            fb.has_any_nonblocking(),
            "sticky saturation marker must be observed after credit release"
        );
        let mut marker_drain = Vec::new();
        fb.drain_into(&mut marker_drain);
        assert_eq!(marker_drain.len(), 1, "{marker_drain:?}");
        assert_eq!(marker_drain[0].reason, ResidualReason::ReaperHandoffFailed);
        assert!(!fb.has_any_nonblocking());
        let final_metrics = fb.metrics();
        assert_eq!(final_metrics.current_occupied, 0, "{final_metrics:?}");
        assert!(!final_metrics.overflow_active, "{final_metrics:?}");
        assert_eq!(
            final_metrics.overflow_saturated_events, 1,
            "{final_metrics:?}"
        );
        assert_eq!(
            final_metrics.overflow_contention_bailouts, 0,
            "{final_metrics:?}"
        );
        assert_eq!(
            final_metrics.overflow_token_exhausted_events, 0,
            "{final_metrics:?}"
        );
    }

    /// #204 M-B3 regression: full production shutdown paths must stay bounded
    /// even when fd 2 is a blocking pipe that has been filled completely
    /// before shutdown is invoked. The parent fills the pipe (leaving one page
    /// then racing a filler that waits for EAGAIN), so a hypothetical
    /// `poll(POLLOUT, 0)` + `writev` warning path would block forever; the
    /// child runs the real shutdown path with the read end never drained.
    #[test]
    fn handoff_shutdown_path_under_backpressured_stderr_stays_bounded() {
        if std::env::var_os("CLOWDER_F204_STDERR_BACKPRESSURE_CHILD").is_some() {
            let tmp = make_secure_tempdir();
            let rt_dir = tmp.path().join("rt");
            std::fs::create_dir(&rt_dir).unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&rt_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let mut cfg = BridgeHostConfig::new(
                "env_t204_bp",
                "acct",
                1,
                std::env::current_exe().expect("current_exe"),
            );
            cfg.runtime_dir = Some(rt_dir);
            let host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).expect("host");
            // Hold the residuals mutex so the live reaper cannot drain the
            // fallback table while we push it into the overflow region.
            let held = host
                .reaper_residuals
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for i in 0..(HANDOFF_FALLBACK_SLOTS + 1) as u32 {
                host.handoff_fallback
                    .record(16_520_000 + i, ResidualReason::SignalFailed);
            }
            drop(held);
            // Fill fd 2 completely through a SEPARATE non-blocking open file
            // description (`/proc/self/fd/2`) without touching fd 2's shared
            // blocking flags, and leave the read end undrained in the parent.
            let alt_path = std::ffi::CString::new("/proc/self/fd/2").unwrap();
            let alt_fd = unsafe {
                libc::open(
                    alt_path.as_ptr(),
                    libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            assert!(alt_fd >= 0, "open /proc/self/fd/2 failed");
            let full = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let full_thread = Arc::clone(&full);
            let stop_thread = Arc::clone(&stop);
            let filler = std::thread::spawn(move || {
                let buf = [b'z'; 4096];
                while !stop_thread.load(Ordering::Acquire) {
                    let n = unsafe { libc::write(alt_fd, buf.as_ptr().cast(), buf.len()) };
                    if n > 0 {
                        continue;
                    }
                    let err = std::io::Error::last_os_error().raw_os_error();
                    if err == Some(libc::EAGAIN) {
                        full_thread.store(true, Ordering::Release);
                        std::thread::yield_now();
                        continue;
                    }
                    if err == Some(libc::EINTR) {
                        continue;
                    }
                    break;
                }
                unsafe {
                    libc::close(alt_fd);
                }
            });
            let full_deadline = Instant::now() + Duration::from_secs(2);
            while !full.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < full_deadline,
                    "filler never filled fd 2 pipe"
                );
                std::thread::yield_now();
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("child tokio runtime");
            let started = Instant::now();
            let report = rt.block_on(async { host.shutdown().await });
            stop.store(true, Ordering::Release);
            let _ = filler.join();
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "bounded shutdown took {:?}",
                started.elapsed()
            );
            assert!(
                report.handoff_metrics.overflow_observed(),
                "overflow metrics must still be exported: {:?}",
                report.handoff_metrics
            );
            return;
        }

        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let mut fds = [0i32; 2];
        // SAFETY: valid pipe2 output buffer; CLOEXEC avoids leaking to others.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        assert_eq!(
            rc,
            0,
            "pipe2 must succeed: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: fresh fds owned here.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: fresh fd owned here.
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let write_raw = write_fd.as_raw_fd();
        // SAFETY: valid fd, F_GETPIPE_SZ takes an int arg.
        let capacity = unsafe { libc::fcntl(write_raw, libc::F_GETPIPE_SZ, 0) };
        assert!(capacity > 64, "unexpected pipe capacity {capacity}");
        // SAFETY: valid fd.
        let flags = unsafe { libc::fcntl(write_raw, libc::F_GETFL, 0) };
        assert!(flags >= 0);
        // SAFETY: valid fd and flag set.
        assert_ne!(
            unsafe { libc::fcntl(write_raw, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            -1
        );
        // Leave one page of writable space (poll(POLLOUT) reports writable),
        // then the child filler races to make the pipe completely full while
        // the shutdown path runs; the read end is never drained.
        let target = capacity as usize - 4096;
        let chunk = [b'x'; 4096];
        let mut written = 0usize;
        while written < target {
            let want = (target - written).min(chunk.len());
            // SAFETY: chunk pointer valid for `want` bytes.
            let n = unsafe { libc::write(write_raw, chunk.as_ptr().cast(), want) };
            if n > 0 {
                written += n as usize;
            } else if n == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
            {
                continue;
            } else if n == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN)
            {
                std::thread::sleep(Duration::from_millis(1));
            } else {
                panic!(
                    "prefill write failed at {written}/{target}: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        // Restore blocking mode on the shared open file description.
        // SAFETY: valid fd and flags.
        assert_ne!(unsafe { libc::fcntl(write_raw, libc::F_SETFL, flags) }, -1);

        let module = module_path!();
        let relative = module.strip_prefix("clowder_daemon::").unwrap_or(module);
        let test_name =
            format!("{relative}::handoff_shutdown_path_under_backpressured_stderr_stays_bounded");
        let mut command = std::process::Command::new(std::env::current_exe().expect("current_exe"));
        command
            .arg("--exact")
            .arg(&test_name)
            .arg("--nocapture")
            .env("CLOWDER_F204_STDERR_BACKPRESSURE_CHILD", "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::from(write_fd));
        let mut child = command.spawn().expect("spawn backpressure child");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            match child.try_wait().expect("try_wait child") {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "shutdown path blocked under backpressured stderr (child {} killed after 5s)",
                        child.id()
                    );
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        let output = child.wait_with_output().expect("collect child output");
        let _ = read_fd;
        assert!(
            status.success(),
            "child test failed: status={status:?} stdout={}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "child must actually run the bounded shutdown test: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    /// #204 M-B3/T6 regression: real healthy shutdown paths write ZERO new
    /// bytes to a writable stderr pipe while still constructing a genuine
    /// overflow/saturation state and exporting the expected metrics. Both
    /// `McpBridgeHost::shutdown().await` and
    /// `BridgeRuntimeCleanupGuard::shutdown_now()` run in isolated Linux child
    /// processes with an outer timeout/reliable reap; the parent reads the
    /// pipe's actual new bytes and checks the child output marker.
    #[test]
    fn handoff_shutdown_paths_write_zero_bytes_to_writable_stderr() {
        const CHILD_ENV: &str = "CLOWDER_F204_STDERR_WRITABLE_CHILD";
        const PID_BASE: u32 = 16_530_000;
        if let Some(mode) = std::env::var_os(CHILD_ENV) {
            let tmp = make_secure_tempdir();
            if mode == "host" {
                let rt_dir = tmp.path().join("rt_host");
                std::fs::create_dir(&rt_dir).unwrap();
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&rt_dir, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                }
                let mut cfg = BridgeHostConfig::new(
                    "env_t204_writable_host",
                    "acct",
                    1,
                    std::env::current_exe().expect("current_exe"),
                );
                cfg.runtime_dir = Some(rt_dir);
                let host =
                    McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).expect("host");
                let held = host
                    .reaper_residuals
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for i in 0..(HANDOFF_FALLBACK_SLOTS + HANDOFF_OVERFLOW_SLOTS + 1) as u32 {
                    host.handoff_fallback
                        .record(PID_BASE + i, ResidualReason::SignalFailed);
                }
                drop(held);
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("child tokio runtime");
                let started = Instant::now();
                let report = rt.block_on(async { host.shutdown().await });
                assert!(
                    started.elapsed() < Duration::from_secs(3),
                    "shutdown must stay bounded: {:?}",
                    started.elapsed()
                );
                assert!(
                    report.handoff_metrics.overflow_observed(),
                    "host shutdown must export overflow metrics: {:?}",
                    report.handoff_metrics
                );
                assert!(
                    report.handoff_metrics.overflow_saturated_events >= 1,
                    "{:?}",
                    report.handoff_metrics
                );
                println!(
                    "overflow_observed={}",
                    report.handoff_metrics.overflow_observed()
                );
                return;
            }
            assert_eq!(mode, "guard", "unexpected child mode: {mode:?}");
            let rt_dir = tmp.path().join("rt_guard");
            std::fs::create_dir(&rt_dir).unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&rt_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let locked_exe = LockedBinary::current_exe().expect("lock current exe");
            let inst = Arc::new(
                BridgeRuntimeInstance::acquire(
                    Some(&rt_dir),
                    None,
                    "env_t204_writable_guard",
                    &locked_exe,
                )
                .expect("acquire runtime instance"),
            );
            let has_residuals = Arc::new(AtomicBool::new(false));
            let mut guard = BridgeRuntimeCleanupGuard::new(Some(inst), has_residuals);
            {
                let worker = guard.worker.as_ref().expect("dedicated worker");
                let held = worker
                    .residuals
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for i in 0..(HANDOFF_FALLBACK_SLOTS + HANDOFF_OVERFLOW_SLOTS + 1) as u32 {
                    record_residual_nonblocking(
                        &worker.residuals,
                        &worker.handoff_fallback,
                        PID_BASE + i,
                        ResidualReason::SignalFailed,
                    );
                }
                assert!(held.is_empty());
                drop(held);
            }
            let started = Instant::now();
            let report = guard.shutdown_now();
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "shutdown_now must stay bounded: {:?}",
                started.elapsed()
            );
            assert!(
                report.handoff_metrics.overflow_observed(),
                "shutdown_now must export overflow metrics: {:?}",
                report.handoff_metrics
            );
            assert!(
                report.handoff_metrics.overflow_saturated_events >= 1,
                "{:?}",
                report.handoff_metrics
            );
            println!(
                "overflow_observed={}",
                report.handoff_metrics.overflow_observed()
            );
            return;
        }

        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let module = module_path!();
        let relative = module.strip_prefix("clowder_daemon::").unwrap_or(module);
        let test_name =
            format!("{relative}::handoff_shutdown_paths_write_zero_bytes_to_writable_stderr");
        for mode in ["host", "guard"] {
            let mut fds = [0i32; 2];
            // SAFETY: valid pipe2 output buffer; CLOEXEC avoids leaking to others.
            let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
            assert_eq!(
                rc,
                0,
                "pipe2 must succeed: {}",
                std::io::Error::last_os_error()
            );
            // SAFETY: fresh fds owned here.
            let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            // SAFETY: fresh fd owned here.
            let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            let mut command =
                std::process::Command::new(std::env::current_exe().expect("current_exe"));
            command
                .arg("--exact")
                .arg(&test_name)
                .arg("--nocapture")
                .env(CHILD_ENV, mode)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::from(write_fd));
            let mut child = command.spawn().expect("spawn writable-stderr child");
            // Drop the parent's `Command`/`Stdio` ownership so the parent's
            // write end of the stderr pipe is closed; otherwise reading the
            // pipe after the child exits would wait forever for EOF.
            drop(command);
            let deadline = Instant::now() + Duration::from_secs(10);
            let status = loop {
                match child.try_wait().expect("try_wait child") {
                    Some(status) => break status,
                    None if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!(
                            "shutdown path blocked or timed out under writable stderr (mode {mode}, child {} killed after 10s)",
                            child.id()
                        );
                    }
                    None => std::thread::sleep(Duration::from_millis(20)),
                }
            };
            let mut output = child.wait_with_output().expect("collect child output");
            let mut new_stderr = Vec::new();
            {
                use std::io::Read;
                let mut reader = std::fs::File::from(read_fd);
                reader
                    .read_to_end(&mut new_stderr)
                    .expect("read stderr pipe");
            }
            assert!(
                status.success(),
                "child ({mode}) failed: status={status:?} stdout={}",
                String::from_utf8_lossy(&output.stdout)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("1 passed"),
                "child ({mode}) must actually execute one test: {stdout}"
            );
            assert!(
                stdout.contains("overflow_observed=true"),
                "child ({mode}) must export overflow metrics: {stdout}"
            );
            output.stdout = Vec::new();
            assert_eq!(
                new_stderr.len(),
                0,
                "healthy shutdown path ({mode}) wrote bytes to stderr: {:?}",
                String::from_utf8_lossy(&new_stderr)
            );
        }
    }

    /// Non-blocking production residual sink regression:
    /// verifies that BOTH production ledger paths (`BridgeRuntimeInstance::acquire_with`
    /// `owner.json` write and `McpBridgeHost` `write_bridge_ledger_with_residuals`)
    /// propagate real residual sinks so post-rename cleanup failures record
    /// `ResidualReason::RuntimeCleanupFailed` observably in host snapshots & shutdown reports.
    #[tokio::test]
    async fn nonblocking_production_ledger_residual_sink_surfaces_runtime_cleanup_failed() {
        // Real `McpBridgeHost` + `acquire_with` with real production flocks:
        // serialize against the fork / flock / FD-count tests.
        let _iso_guard = PROCESS_ISOLATED_TEST_LOCK.lock().await;
        let tmp = make_secure_tempdir();

        // 1. Production `McpBridgeHost` residual sink wired through
        //    `BridgeRuntimeInstance::write_bridge_ledger_with_post_stat(..., Some(&host.reaper_residuals))`.
        let rt_dir = tmp.path().join("rt_prod_ledger_sink");
        let mut cfg = BridgeHostConfig::new(
            "env_prod_sink",
            "acct",
            1,
            std::env::current_exe().expect("current_exe"),
        );
        cfg.runtime_dir = Some(rt_dir.clone());
        let host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).expect("host");
        let inst_name = host.runtime_instance().inst_dir_name().to_owned();
        let inst_path = rt_dir
            .join(&sha256_hex(b"env_prod_sink")[..12])
            .join(&inst_name);
        let foreign_tmp = inst_path.join("foreign_bridge.tmp");
        let target_ledger = inst_path.join("bdeadbeef.pid.json");

        let err = host
            .runtime_instance()
            .write_bridge_ledger_with_post_stat(
                "brg_deadbeef01",
                99901,
                12345,
                host.locked_binary_dev_ino(),
                |_dir_fd, _cname| {
                    std::fs::write(&foreign_tmp, b"foreign-bridge").unwrap();
                    std::fs::rename(&foreign_tmp, &target_ledger).unwrap();
                    Err(libc::EIO)
                },
                Some(&host.reaper_residuals),
            )
            .unwrap_err();
        assert_eq!(err, BridgeError::LedgerInconsistent);
        assert_eq!(std::fs::read(&target_ledger).unwrap(), b"foreign-bridge");

        let expected_residual = ResidualProcess {
            pid: std::process::id(),
            reason: ResidualReason::RuntimeCleanupFailed,
        };
        assert!(
            host.residual_snapshot().contains(&expected_residual),
            "host.residual_snapshot() must observe RuntimeCleanupFailed"
        );
        assert!(host.has_pending_work_or_residuals_nonblocking());
        let report = host.shutdown().await;
        assert!(
            report.residual_pids.contains(&expected_residual),
            "BridgeShutdownReport must include RuntimeCleanupFailed"
        );
        assert!(
            inst_path.join("owner.json").exists(),
            "RuntimeCleanupFailed residual must cause shutdown to retain owner.json"
        );

        // 2. Production `AcquireBackend::write_owner_ledger` forwards `rollback_residuals`
        //    so post-rename cleanup failure during `acquire_with` records `RuntimeCleanupFailed`.
        struct ForeignSwapOwnerAcquireBackend {
            inst_path_out: Mutex<Option<PathBuf>>,
        }
        impl AcquireBackend for ForeignSwapOwnerAcquireBackend {
            fn check_pidfd_supported(&self) -> Result<(), BridgeError> {
                Ok(())
            }
            fn host_pid(&self) -> u32 {
                std::process::id()
            }
            fn random_nonce(&self) -> Result<String, BridgeError> {
                Ok("ab12cd34".to_owned())
            }
            fn try_flock_inst_dir(&self, inst_dir: &PinnedRuntimeDir) -> Result<bool, BridgeError> {
                inst_dir.try_flock_exclusive()
            }
            fn create_lock_file(
                &self,
                inst_dir: &PinnedRuntimeDir,
                name: &str,
            ) -> Result<(OwnedFd, (u64, u64)), BridgeError> {
                inst_dir.create_exclusive_lock_file(name)
            }
            fn read_host_proc_stat(&self, pid: u32) -> Result<Option<LiveProcStat>, BridgeError> {
                read_proc_stat_raw(pid)
            }
            fn read_boot_id(&self) -> Result<String, BridgeError> {
                read_boot_id_raw()
            }
            fn serialize_owner_ledger(&self, ledger: &OwnerLedger) -> Result<Vec<u8>, BridgeError> {
                serde_json::to_vec(ledger).map_err(|_| BridgeError::IoFailed)
            }
            fn write_owner_ledger(
                &self,
                inst_dir: &PinnedRuntimeDir,
                name: &str,
                bytes: &[u8],
                residuals: Option<&Mutex<Vec<ResidualProcess>>>,
            ) -> Result<(u64, u64), BridgeError> {
                let dir_path = self.inst_path_out.lock().unwrap().clone().unwrap();
                let swap_src = dir_path.join("foreign_owner.tmp");
                let owner_path = dir_path.join(name);
                inst_dir.write_atomic_ledger_with_post_stat(
                    name,
                    bytes,
                    |_dir_fd, _cname| {
                        std::fs::write(&swap_src, b"foreign-owner").unwrap();
                        std::fs::rename(&swap_src, &owner_path).unwrap();
                        Err(libc::EIO)
                    },
                    residuals,
                )
            }
        }

        let rt_acq = tmp.path().join("rt_prod_acq_sink");
        let env_hash = &sha256_hex(b"env_acq_sink")[..12];
        let expected_inst_path = rt_acq
            .join(env_hash)
            .join(format!("d{}-ab12cd34", std::process::id()));
        let backend = ForeignSwapOwnerAcquireBackend {
            inst_path_out: Mutex::new(Some(expected_inst_path.clone())),
        };
        let acq_res = Mutex::new(Vec::new());
        let acq_err = BridgeRuntimeInstance::acquire_with(
            &backend,
            Some(&rt_acq),
            None,
            "env_acq_sink",
            (1, 2),
            Some(&acq_res),
        )
        .err()
        .expect("acquire_with must fail on foreign owner swap");
        assert_eq!(acq_err, BridgeError::LedgerInconsistent);
        assert!(
            acq_res.lock().unwrap().contains(&expected_residual),
            "acquire_with must record RuntimeCleanupFailed via production residual sink"
        );
        assert_eq!(
            std::fs::read(expected_inst_path.join("owner.json")).unwrap(),
            b"foreign-owner"
        );
    }
    // -----------------------------------------------------------------------
    // #204 Astra revised plan B regressions (deterministic interleavings)
    // -----------------------------------------------------------------------

    fn handoff_test_item(pid: u32, reason: ResidualReason) -> ResidualProcess {
        ResidualProcess { pid, reason }
    }

    /// T1a / Astra P1: a stale full-table reclaimer that observed the old low
    /// slot must re-verify its complete packed identity and never delete the
    /// next round's unique record after a drain + rewrite.
    #[test]
    fn handoff_residuals_reclaim_stale_low_slot_does_not_delete_new_round_record() {
        const PID_BASE: u32 = 17_000_000;
        const TAG_C: u32 = 101;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let old_x = handoff_test_item(PID_BASE + 1, ResidualReason::UnreapedAfterSigkill);
        fb.record(old_x.pid, old_x.reason);
        let mut old_fill = vec![old_x.clone()];
        for i in 1..65u32 {
            let item = handoff_test_item(PID_BASE + 1_000 + i, ResidualReason::EchildStillAlive);
            fb.record(item.pid, item.reason);
            old_fill.push(item);
        }

        let z = handoff_test_item(PID_BASE + 2_000, ResidualReason::WaitpidError);
        let c_p1 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_AFTER_RECLAIM_LOW_SLOT,
            Some(1),
            Some(TAG_C),
        );
        let c = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_C);
        assert!(
            c_p1.wait_reached(Duration::from_secs(2)),
            "C must pause after reading the old low slot"
        );

        let mut first_drain = Vec::new();
        fb.drain_into(&mut first_drain);
        assert_eq!(first_drain.len(), old_fill.len());
        for item in &old_fill {
            assert!(first_drain.contains(item), "first drain missing {item:?}");
        }

        let y = handoff_test_item(PID_BASE + 3_000, ResidualReason::SignalFailed);
        let new_x = handoff_test_item(old_x.pid, old_x.reason);
        fb.record(y.pid, y.reason);
        fb.record(new_x.pid, new_x.reason);
        assert_eq!(fb.metrics().current_occupied, 2, "{:?}", fb.metrics());

        c_p1.release();
        c.join();

        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 3, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 3, "{snapshot:?}");
        for item in [&y, &new_x, &z] {
            assert!(snapshot.contains(item), "snapshot missing {item:?}");
        }

        let mut second_drain = Vec::new();
        fb.drain_into(&mut second_drain);
        assert_eq!(second_drain.len(), 3, "{second_drain:?}");
        for item in [&y, &new_x, &z] {
            assert!(second_drain.contains(item), "second drain missing {item:?}");
        }
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert!(!after.overflow_active, "{after:?}");
    }

    /// T1b: between the first low-slot observation and the exact low-slot
    /// re-verification, drain and rebuild the low slot with a same-key record
    /// carrying a new token and a same-key higher candidate; the stale scan
    /// must re-verify the complete packed value and retry, never treating the
    /// old low observation as proof to clear the new high candidate.
    #[test]
    fn handoff_residuals_reclaim_stale_low_slot_same_key_new_token_does_not_delete() {
        const PID_BASE: u32 = 17_010_000;
        const TAG_A0: u32 = 111;
        const TAG_A2: u32 = 112;
        const TAG_C: u32 = 113;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let k = handoff_test_item(PID_BASE + 1, ResidualReason::EchildStillAlive);

        // Round 0 duplicate construction: slot0 K(B0), slot64 K(A0).
        let temp0 = handoff_test_item(PID_BASE + 2_000, ResidualReason::WaitpidError);
        fb.record(temp0.pid, temp0.reason);
        for i in 1..64u32 {
            fb.record(PID_BASE + 3_000 + i, ResidualReason::SignalFailed);
        }
        let a0_p3 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT,
            Some(1),
            Some(TAG_A0),
        );
        let a0 = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_A0);
        assert!(a0_p3.wait_reached(Duration::from_secs(2)));
        let drain0_pause = fb.arm_drain_pause_for_test(1);
        let drain0 = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain0_pause.wait_reached(Duration::from_secs(2)));
        fb.record(k.pid, k.reason);
        let a0_p6 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_A0));
        a0_p3.release();
        assert!(a0_p6.wait_reached(Duration::from_secs(2)));
        assert_eq!(fb.metrics().current_occupied, 65, "{:?}", fb.metrics());

        let z = handoff_test_item(PID_BASE + 4_000, ResidualReason::WaitpidError);
        let c_p2 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_BEFORE_RECLAIM_LAST_SLOT,
            Some(1),
            Some(TAG_C),
        );
        let c = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_C);
        assert!(c_p2.wait_reached(Duration::from_secs(2)));

        // Drain both rounds completely while C is paused before slot 64.
        drain0_pause.release();
        let drained_round0 = drain0.join();
        assert_eq!(drained_round0.len(), 65, "{drained_round0:?}");
        let mut leftover = Vec::new();
        fb.drain_into(&mut leftover);
        assert_eq!(leftover, vec![k.clone()], "{leftover:?}");
        a0_p6.release();
        a0.join();

        // Round 1: rebuild slot0 K(B2 new token) and slot64 K(A2 new token).
        let temp1 = handoff_test_item(PID_BASE + 5_000, ResidualReason::ReaperHandoffFailed);
        fb.record(temp1.pid, temp1.reason);
        let mut round1_others = Vec::new();
        for i in 1..64u32 {
            let item =
                handoff_test_item(PID_BASE + 6_000 + i, ResidualReason::AcquireRollbackFailed);
            fb.record(item.pid, item.reason);
            round1_others.push(item);
        }
        let a2_p3 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT,
            Some(1),
            Some(TAG_A2),
        );
        let a2 = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_A2);
        assert!(a2_p3.wait_reached(Duration::from_secs(2)));
        let drain1_pause = fb.arm_drain_pause_for_test(1);
        let drain1 = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain1_pause.wait_reached(Duration::from_secs(2)));
        fb.record(k.pid, k.reason);
        let a2_p6 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_A2));
        a2_p3.release();
        assert!(a2_p6.wait_reached(Duration::from_secs(2)));

        // C resumes with the stale low observation (round 0 K/B0 packed):
        // low slot0 now holds K/B2 with a different token -> must retry.
        let c_p4 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
            Some(2),
            Some(TAG_C),
        );
        c_p2.release();
        assert!(c_p4.wait_reached(Duration::from_secs(2)));
        let at_retry = fb.metrics();
        assert_eq!(at_retry.current_occupied, 66, "{at_retry:?}");
        assert_eq!(at_retry.overflow_saturated_events, 0, "{at_retry:?}");
        assert_eq!(at_retry.overflow_contention_bailouts, 0, "{at_retry:?}");
        assert_eq!(at_retry.overflow_token_exhausted_events, 0, "{at_retry:?}");
        let mut during_retry = Vec::new();
        fb.snapshot_into(&mut during_retry);
        assert_eq!(
            during_retry.len(),
            64,
            "stale scan must not have cleared the new high duplicate yet"
        );

        c_p4.release();
        c.join();
        a2_p6.release();
        a2.join();

        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 65, "{snapshot:?}");
        assert!(snapshot.contains(&k), "K missing: {snapshot:?}");
        assert!(snapshot.contains(&z), "Z missing: {snapshot:?}");
        for item in &round1_others {
            assert!(snapshot.contains(item), "snapshot missing {item:?}");
        }

        drain1_pause.release();
        let drained_round1 = drain1.join();
        assert_eq!(drained_round1.len(), 65, "{drained_round1:?}");
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![k.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T1c / Astra P7: after the low-slot re-check succeeded, a drain removes
    /// the old table and the original high slot is rewritten with the same key
    /// and a new token. The stale reclaimer's exact-packed CAS must fail, the
    /// new record must survive, credit must not be released twice and the
    /// writer must still make bounded progress.
    #[test]
    fn handoff_residuals_reclaim_high_slot_rewrite_after_low_verify_fails_exact_cas() {
        const PID_BASE: u32 = 17_020_000;
        const TAG_A: u32 = 121;
        const TAG_C: u32 = 122;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let k = handoff_test_item(PID_BASE + 1, ResidualReason::EchildStillAlive);

        // Initial full table with duplicate K at slot0 and slot64.
        let temp0 = handoff_test_item(PID_BASE + 2_000, ResidualReason::WaitpidError);
        fb.record(temp0.pid, temp0.reason);
        for i in 1..64u32 {
            fb.record(PID_BASE + 3_000 + i, ResidualReason::SignalFailed);
        }
        let a_p3 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT, Some(1), Some(TAG_A));
        let a = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_A);
        assert!(a_p3.wait_reached(Duration::from_secs(2)));
        let drain0_pause = fb.arm_drain_pause_for_test(1);
        let drain0 = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain0_pause.wait_reached(Duration::from_secs(2)));
        fb.record(k.pid, k.reason);
        let a_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_A));
        a_p3.release();
        assert!(a_p6.wait_reached(Duration::from_secs(2)));

        let z = handoff_test_item(PID_BASE + 4_000, ResidualReason::WaitpidError);
        let c_p7 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_AFTER_LOW_SLOT_VERIFY_BEFORE_CLEAR,
            Some(1),
            Some(TAG_C),
        );
        let c = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_C);
        assert!(c_p7.wait_reached(Duration::from_secs(2)));

        // Drain all old records while C is paused after the low re-check.
        drain0_pause.release();
        let drained0 = drain0.join();
        assert_eq!(drained0.len(), 65, "{drained0:?}");
        let mut drained_rest = Vec::new();
        fb.drain_into(&mut drained_rest);
        assert_eq!(drained_rest, vec![k.clone()], "{drained_rest:?}");
        a_p6.release();
        a.join();

        // Rewrite original high slot 64 with a same-key record of a new token.
        let mut new_round = Vec::new();
        for i in 0..64u32 {
            let item =
                handoff_test_item(PID_BASE + 5_000 + i, ResidualReason::AcquireRollbackFailed);
            fb.record(item.pid, item.reason);
            new_round.push(item);
        }
        fb.record(k.pid, k.reason);
        assert_eq!(fb.metrics().current_occupied, 65, "{:?}", fb.metrics());

        let c_p4 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
            Some(2),
            Some(TAG_C),
        );
        c_p7.release();
        assert!(
            c_p4.wait_reached(Duration::from_secs(2)),
            "stale CAS must fail and C must retry into a bounded second attempt"
        );
        let mut after_stale = Vec::new();
        fb.snapshot_into(&mut after_stale);
        assert_eq!(after_stale.len(), 65, "{after_stale:?}");
        assert!(after_stale.contains(&k), "rewritten K must survive");
        let before_clear = fb.metrics();
        assert_eq!(before_clear.current_occupied, 66, "{before_clear:?}");
        assert_eq!(
            before_clear.overflow_saturated_events, 0,
            "{before_clear:?}"
        );
        assert_eq!(
            before_clear.overflow_contention_bailouts, 0,
            "{before_clear:?}"
        );

        // Free slot 0 for C's next attempt while it is paused before rescan.
        let drain1_pause = fb.arm_drain_pause_for_test(1);
        let drain1 = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain1_pause.wait_reached(Duration::from_secs(2)));
        c_p4.release();
        c.join();

        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 65, "{snapshot:?}");
        assert!(snapshot.contains(&k), "new-token K lost: {snapshot:?}");
        assert!(snapshot.contains(&z), "Z not accepted: {snapshot:?}");
        for item in &new_round[1..] {
            assert!(snapshot.contains(item), "new-round key missing: {item:?}");
        }

        drain1_pause.release();
        let drained1 = drain1.join();
        assert_eq!(drained1.len(), 65, "{drained1:?}");
        for item in &new_round {
            assert!(
                drained1.contains(item),
                "drained1 missing new-round key: {item:?}"
            );
        }
        assert!(drained1.contains(&k));
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![z.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T1d: three same-key candidates at indices 0, 63 and 64; the low slot
    /// is drained after its re-verification, the middle high copy is cleared by
    /// the reclaimer with exact-packed CAS and transferred credit, while the
    /// other candidate confirmation completes and retains K. No silent key
    /// loss and final credit returns to zero.
    #[test]
    fn handoff_residuals_three_level_duplicate_cleanup_preserves_delivery_and_credits() {
        const PID_BASE: u32 = 17_030_000;
        const TAG_P: u32 = 131;
        const TAG_Q: u32 = 132;
        const TAG_C: u32 = 133;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let mut prefix_keys = Vec::new();
        for i in 0..64u32 {
            let item = handoff_test_item(PID_BASE + i, ResidualReason::EchildStillAlive);
            fb.record(item.pid, item.reason);
            prefix_keys.push(item);
        }
        let k = handoff_test_item(PID_BASE + 1_000, ResidualReason::SignalFailed);
        // P skips slot 0 (first occupied slot) and pauses; Q scans every
        // occupied fast slot and pauses immediately before the last-slot CAS.
        let p_p3 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT, Some(1), Some(TAG_P));
        let p = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_P);
        assert!(p_p3.wait_reached(Duration::from_secs(2)));
        let q_p5 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_LAST_SLOT_CAS, Some(1), Some(TAG_Q));
        let q = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_Q);
        assert!(q_p5.wait_reached(Duration::from_secs(2)));

        // Drain the old prefix while both writers stay past slot 0, then
        // rebuild: slot0 K low, slots1..62 distinct, slots63/64 free.
        let mut old_drain = Vec::new();
        fb.drain_into(&mut old_drain);
        assert_eq!(old_drain.len(), 64, "{old_drain:?}");
        fb.record(k.pid, k.reason);
        let mut retained = Vec::new();
        for i in 1..63u32 {
            let item =
                handoff_test_item(PID_BASE + 2_000 + i, ResidualReason::UnreapedAfterSigkill);
            fb.record(item.pid, item.reason);
            retained.push(item);
        }
        let p_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_P));
        p_p3.release();
        assert!(p_p6.wait_reached(Duration::from_secs(2)));
        let q_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_Q));
        q_p5.release();
        assert!(q_p6.wait_reached(Duration::from_secs(2)));
        assert_eq!(fb.metrics().current_occupied, 65, "{:?}", fb.metrics());

        let z = handoff_test_item(PID_BASE + 4_000, ResidualReason::WaitpidError);
        let c_p7 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_AFTER_LOW_SLOT_VERIFY_BEFORE_CLEAR,
            Some(1),
            Some(TAG_C),
        );
        let c = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_C);
        assert!(c_p7.wait_reached(Duration::from_secs(2)));

        // Drain the low K after the re-verification, then let C clear the
        // middle high duplicate and record Z.
        let drain_pause = fb.arm_drain_pause_for_test(1);
        let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain_pause.wait_reached(Duration::from_secs(2)));
        c_p7.release();
        c.join();
        p_p6.release();
        p.join();
        q_p6.release();
        q.join();

        let mid = fb.metrics();
        assert_eq!(mid.current_occupied, 64, "{mid:?}");
        assert_eq!(mid.overflow_saturated_events, 0, "{mid:?}");
        assert_eq!(mid.overflow_contention_bailouts, 0, "{mid:?}");
        assert_eq!(mid.overflow_token_exhausted_events, 0, "{mid:?}");
        assert!(!mid.overflow_active, "{mid:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 64, "{snapshot:?}");
        assert!(snapshot.contains(&k), "retained K candidate missing");
        assert!(snapshot.contains(&z), "Z missing");
        for item in &retained {
            assert!(snapshot.contains(item), "snapshot missing {item:?}");
        }

        drain_pause.release();
        let drained = drain.join();
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        let mut delivered = Vec::new();
        for item in drained.into_iter().chain(final_drain) {
            if !delivered.contains(&item) {
                delivered.push(item);
            }
        }
        for item in &retained {
            assert!(
                delivered.contains(item),
                "delivered missing retained {item:?}"
            );
        }
        assert!(delivered.contains(&k), "delivered missing K");
        assert!(delivered.contains(&z), "delivered missing Z");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T2 / Astra P2 + P5 + P6 + P7 + P11: exact stitched full-table
    /// counterexample from the prior review. Slot 0 is overwritten, slot 1 is
    /// drained and slot 64 changes from rolled-back duplicate to a new key
    /// while the reclaimer scans; the two-pass exact-packed check must reject
    /// the stitched full candidate, never saturate Z away, and retry into a
    /// real hole.
    #[test]
    fn handoff_residuals_reclaim_stitched_full_table_does_not_saturate_distinct_key() {
        const PID_BASE: u32 = 17_040_000;
        const TAG_A: u32 = 141;
        const TAG_V: u32 = 142;
        const TAG_C: u32 = 143;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let mut originals = Vec::new();
        for i in 0..64u32 {
            let item = handoff_test_item(PID_BASE + i, ResidualReason::UnreapedAfterSigkill);
            fb.record(item.pid, item.reason);
            originals.push(item);
        }
        let k = handoff_test_item(PID_BASE + 1_000, ResidualReason::SignalFailed);
        let y = handoff_test_item(PID_BASE + 2_000, ResidualReason::WaitpidError);
        let z = handoff_test_item(PID_BASE + 3_000, ResidualReason::EchildStillAlive);

        let a_p3 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT, Some(1), Some(TAG_A));
        let a = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_A);
        assert!(a_p3.wait_reached(Duration::from_secs(2)));

        let v_p5 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_LAST_SLOT_CAS, Some(1), Some(TAG_V));
        let v = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), y.pid, y.reason, TAG_V);
        assert!(v_p5.wait_reached(Duration::from_secs(2)));

        let drain1_pause = fb.arm_drain_pause_for_test(1);
        let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain1_pause.wait_reached(Duration::from_secs(2)));

        fb.record(k.pid, k.reason);
        let a_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_A));
        a_p3.release();
        assert!(a_p6.wait_reached(Duration::from_secs(2)));

        let c_p2 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_BEFORE_RECLAIM_LAST_SLOT,
            Some(1),
            Some(TAG_C),
        );
        let c = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_C);
        assert!(c_p2.wait_reached(Duration::from_secs(2)));

        // Step 8: A rolls back its duplicate high slot 64.
        a_p6.release();
        a.join();
        // Step 9: drain clears slot 1 and pauses again.
        let drain2_pause = fb.arm_drain_pause_for_test(2);
        drain1_pause.release();
        assert!(drain2_pause.wait_reached(Duration::from_secs(2)));
        // Step 10: V claims the freed last slot with Y.
        v_p5.release();
        v.join();
        // Step 11: C resumes reading slot 64 -> two-pass mismatch on slot 1.
        c_p2.release();
        c.join();

        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 65, "{snapshot:?}");
        assert!(snapshot.contains(&k));
        assert!(snapshot.contains(&y));
        assert!(
            snapshot.contains(&z),
            "Z must not be lost to a false saturation"
        );
        for item in &originals[2..] {
            assert!(snapshot.contains(item), "snapshot missing {item:?}");
        }
        assert_eq!(
            snapshot.iter().filter(|r| **r == k).count(),
            1,
            "K must occupy exactly one slot"
        );

        drain2_pause.release();
        let drained_first = drain.join();
        assert_eq!(drained_first.len(), 65, "{drained_first:?}");
        for item in &originals {
            assert!(drained_first.contains(item), "drain missing {item:?}");
        }
        assert!(drained_first.contains(&y));
        let mut drained_second = Vec::new();
        fb.drain_into(&mut drained_second);
        assert_eq!(drained_second.len(), 2, "{drained_second:?}");
        assert!(drained_second.contains(&k));
        assert!(drained_second.contains(&z));
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T2b / Astra P8: complete Pass 1 collection, then clear and rewrite the
    /// table before Pass 2. The stale full candidate must be rejected; the
    /// writer retries without saturation and later accepts Z only after a real
    /// hole exists.
    #[test]
    fn handoff_residuals_reclaim_between_passes_rejects_stale_full_candidate() {
        const PID_BASE: u32 = 17_050_000;
        const TAG_W: u32 = 151;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        for i in 0..65u32 {
            fb.record(PID_BASE + i, ResidualReason::EchildStillAlive);
        }
        let z = handoff_test_item(PID_BASE + 2_000, ResidualReason::WaitpidError);
        let p8 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_BETWEEN_PASS1_AND_PASS2,
            Some(1),
            Some(TAG_W),
        );
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_W);
        assert!(p8.wait_reached(Duration::from_secs(2)));
        assert_eq!(fb.metrics().current_occupied, 66, "{:?}", fb.metrics());

        let mut old = Vec::new();
        fb.drain_into(&mut old);
        assert_eq!(old.len(), 65);
        let mut fresh = Vec::new();
        for i in 0..65u32 {
            let item = handoff_test_item(PID_BASE + 10_000 + i, ResidualReason::SignalFailed);
            fb.record(item.pid, item.reason);
            fresh.push(item);
        }
        let p4_2 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
            Some(2),
            Some(TAG_W),
        );
        p8.release();
        assert!(p4_2.wait_reached(Duration::from_secs(2)));
        let after_mismatch = fb.metrics();
        assert_eq!(
            after_mismatch.overflow_saturated_events, 0,
            "{after_mismatch:?}"
        );
        assert_eq!(
            after_mismatch.overflow_contention_bailouts, 0,
            "{after_mismatch:?}"
        );
        assert_eq!(
            after_mismatch.overflow_token_exhausted_events, 0,
            "{after_mismatch:?}"
        );
        assert!(!after_mismatch.overflow_active, "{after_mismatch:?}");

        let drain_pause = fb.arm_drain_pause_for_test(1);
        let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain_pause.wait_reached(Duration::from_secs(2)));
        p4_2.release();
        w.join();

        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 65, "{snapshot:?}");
        assert!(snapshot.contains(&z), "Z missing: {snapshot:?}");
        for item in &fresh[1..] {
            assert!(snapshot.contains(item), "snapshot missing {item:?}");
        }

        drain_pause.release();
        let drained = drain.join();
        assert_eq!(drained.len(), 65, "{drained:?}");
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![z.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T2c: stable full table: 65 distinct keys accepted, the 66th saturates
    /// exactly once, re-recording existing keys never saturates, and no
    /// contention or token-exhausted event occurs.
    #[test]
    fn handoff_residuals_stable_full_table_saturates_once_and_preserves_existing_keys() {
        const PID_BASE: u32 = 17_060_000;
        let fb = LockFreeHandoffResiduals::with_overflow_capacity(1);
        let mut expected = Vec::new();
        for i in 0..65u32 {
            let item = handoff_test_item(PID_BASE + i, ResidualReason::EchildStillAlive);
            fb.record(item.pid, item.reason);
            expected.push(item);
        }
        let extra = handoff_test_item(PID_BASE + 1_000, ResidualReason::WaitpidError);
        fb.record(extra.pid, extra.reason);
        let saturated = fb.metrics();
        assert_eq!(saturated.current_occupied, 65, "{saturated:?}");
        assert_eq!(saturated.overflow_saturated_events, 1, "{saturated:?}");
        assert_eq!(saturated.overflow_contention_bailouts, 0, "{saturated:?}");
        assert_eq!(
            saturated.overflow_token_exhausted_events, 0,
            "{saturated:?}"
        );
        assert!(saturated.overflow_active, "{saturated:?}");

        for item in &expected {
            fb.record(item.pid, item.reason);
        }
        let after_dedup = fb.metrics();
        assert_eq!(after_dedup.overflow_saturated_events, 1, "{after_dedup:?}");
        assert_eq!(
            after_dedup.overflow_contention_bailouts, 0,
            "{after_dedup:?}"
        );
        assert_eq!(
            after_dedup.overflow_token_exhausted_events, 0,
            "{after_dedup:?}"
        );
        assert_eq!(after_dedup.current_occupied, 65, "{after_dedup:?}");

        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 66, "{snapshot:?}");
        for item in &expected {
            assert!(snapshot.contains(item), "existing key lost: {item:?}");
        }
        assert!(snapshot.contains(&ResidualProcess {
            pid: std::process::id(),
            reason: ResidualReason::ReaperHandoffFailed,
        }));

        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), 66, "{drained:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert!(!after.overflow_active, "{after:?}");
        assert_eq!(after.overflow_saturated_events, 1, "{after:?}");
    }

    /// T3a / Astra P3 + P11: same-key probe shadow on a NON-full table. W(K)
    /// skips slot 0 and pauses; drain clears slot 0; W'(K) fills it; V fills
    /// the last slot. W resumes into a full-looking probe but the scan must
    /// find the already stored K and dedup with zero saturation/marker.
    #[test]
    fn handoff_residuals_same_key_probe_shadow_on_nonfull_table_never_saturates() {
        const PID_BASE: u32 = 17_070_000;
        const TAG_W: u32 = 171;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let mut originals = Vec::new();
        for i in 0..64u32 {
            let item = handoff_test_item(PID_BASE + i, ResidualReason::UnreapedAfterSigkill);
            fb.record(item.pid, item.reason);
            originals.push(item);
        }
        let k = handoff_test_item(PID_BASE + 1_000, ResidualReason::SignalFailed);
        let y = handoff_test_item(PID_BASE + 2_000, ResidualReason::WaitpidError);
        let w_p3 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT, Some(1), Some(TAG_W));
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_W);
        assert!(w_p3.wait_reached(Duration::from_secs(2)));

        let drain_pause = fb.arm_drain_pause_for_test(1);
        let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain_pause.wait_reached(Duration::from_secs(2)));
        fb.record(k.pid, k.reason);
        fb.record(y.pid, y.reason);
        // 65 stored slots + the still in-flight W's reserved credit.
        assert_eq!(fb.metrics().current_occupied, 66, "{:?}", fb.metrics());

        w_p3.release();
        w.join();
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 65, "{snapshot:?}");
        assert!(snapshot.contains(&k));
        assert!(snapshot.contains(&y));
        for item in &originals[1..] {
            assert!(snapshot.contains(item));
        }
        assert_eq!(snapshot.iter().filter(|r| **r == k).count(), 1);

        drain_pause.release();
        let drained = drain.join();
        assert_eq!(drained.len(), 65, "{drained:?}");
        assert!(!drained.contains(&ResidualProcess {
            pid: std::process::id(),
            reason: ResidualReason::ReaperHandoffFailed,
        }));
        let mut tail = Vec::new();
        fb.drain_into(&mut tail);
        assert_eq!(tail, vec![k.clone()], "{tail:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T3b: GLM model L regression — initially full table, W(K) skips slot 0
    /// after being paused, drain frees it, W'(K) stores K in slot 0, and W
    /// resumes. W must discover the stored K and dedup, never saturate.
    #[test]
    fn handoff_residuals_same_key_probe_shadow_on_full_table_never_saturates() {
        const PID_BASE: u32 = 17_080_000;
        const TAG_W: u32 = 181;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let mut originals = Vec::new();
        for i in 0..65u32 {
            let item = handoff_test_item(PID_BASE + i, ResidualReason::EchildStillAlive);
            fb.record(item.pid, item.reason);
            originals.push(item);
        }
        let k = handoff_test_item(PID_BASE + 1_000, ResidualReason::SignalFailed);
        let w_p3 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT, Some(1), Some(TAG_W));
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_W);
        assert!(w_p3.wait_reached(Duration::from_secs(2)));

        let drain_pause = fb.arm_drain_pause_for_test(1);
        let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain_pause.wait_reached(Duration::from_secs(2)));
        fb.record(k.pid, k.reason);
        // 65 stored slots + the still in-flight W's reserved credit.
        assert_eq!(fb.metrics().current_occupied, 66, "{:?}", fb.metrics());

        w_p3.release();
        w.join();
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 65, "{snapshot:?}");
        assert!(snapshot.contains(&k));
        for item in &originals[1..] {
            assert!(snapshot.contains(item));
        }

        drain_pause.release();
        let drained = drain.join();
        assert_eq!(drained.len(), 65, "{drained:?}");
        assert!(!drained.contains(&ResidualProcess {
            pid: std::process::id(),
            reason: ResidualReason::ReaperHandoffFailed,
        }));
        let mut tail = Vec::new();
        fb.drain_into(&mut tail);
        assert_eq!(tail, vec![k.clone()], "{tail:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T3c / Astra P12: on the eighth (final main-loop) attempt the scan sees
    /// slot 0 empty before reaching K stored in slot 1. The bounded final
    /// wrap-up must complete its cross-table same-key review, hit K and
    /// return dedup success with zero failure metrics and no marker.
    #[test]
    fn handoff_residuals_eighth_round_empty_slot_before_same_key_hits_final_review() {
        const PID_BASE: u32 = 17_090_000;
        const TAG_W: u32 = 191;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        for i in 0..65u32 {
            fb.record(PID_BASE + i, ResidualReason::ReaperHandoffFailed);
        }
        let k = handoff_test_item(PID_BASE + 1_000, ResidualReason::SignalFailed);
        let mut p4s = Vec::new();
        let mut p8s = Vec::new();
        for round in 1..=8u64 {
            p4s.push(fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
                Some(round),
                Some(TAG_W),
            ));
            if round <= 7 {
                p8s.push(fb.arm_record_pause_for_test(
                    HANDOFF_STAGE_BETWEEN_PASS1_AND_PASS2,
                    Some(round),
                    Some(TAG_W),
                ));
            }
        }
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_W);
        for round in 0..7usize {
            assert!(p4s[round].wait_reached(Duration::from_secs(2)));
            p4s[round].release();
            assert!(p8s[round].wait_reached(Duration::from_secs(2)));
            let mut discarded = Vec::new();
            fb.drain_into(&mut discarded);
            for i in 0..65u32 {
                fb.record(
                    PID_BASE + 100_000 + (round as u32) * 1_000 + i,
                    ResidualReason::WaitpidError,
                );
            }
            p8s[round].release();
        }
        assert!(p4s[7].wait_reached(Duration::from_secs(2)));

        // Round 8: make the pre-scan state slot0 empty, slot1 == K.
        let mut discarded = Vec::new();
        fb.drain_into(&mut discarded);
        let temp = handoff_test_item(PID_BASE + 2_000, ResidualReason::EchildStillAlive);
        fb.record(temp.pid, temp.reason);
        // temp lands in slot0; K then lands in slot1.
        fb.record(k.pid, k.reason);
        let drain_pause = fb.arm_drain_pause_for_test(1);
        let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain_pause.wait_reached(Duration::from_secs(2)));

        let final_review =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_FINAL_WRAPUP, Some(8), Some(TAG_W));
        p4s[7].release();
        assert!(final_review.wait_reached(Duration::from_secs(2)));
        let mut mid = Vec::new();
        fb.snapshot_into(&mut mid);
        assert_eq!(
            mid,
            vec![k.clone()],
            "slot0 must be empty and K in slot1: {mid:?}"
        );
        let mid_metrics = fb.metrics();
        assert_eq!(mid_metrics.overflow_saturated_events, 0, "{mid_metrics:?}");
        assert_eq!(
            mid_metrics.overflow_contention_bailouts, 0,
            "{mid_metrics:?}"
        );
        assert_eq!(
            mid_metrics.overflow_token_exhausted_events, 0,
            "{mid_metrics:?}"
        );
        assert!(!mid_metrics.overflow_active, "{mid_metrics:?}");

        final_review.release();
        w.join();
        let metrics = fb.metrics();
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot, vec![k.clone()], "{snapshot:?}");

        drain_pause.release();
        let drained = drain.join();
        assert_eq!(drained.len(), 2, "{drained:?}");
        assert!(drained.contains(&temp));
        assert!(drained.contains(&k));
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T4a / Astra P4 + P11: pause after a full-table probe, drain frees a
    /// slot, resume into the scan; W must observe the empty slot and retry to
    /// store Z with zero failure events.
    #[test]
    fn handoff_residuals_probe_to_rescan_window_recovers_after_concurrent_drain_refill() {
        const PID_BASE: u32 = 17_100_000;
        const TAG_W: u32 = 201;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        for i in 0..65u32 {
            fb.record(PID_BASE + i, ResidualReason::EchildStillAlive);
        }
        let z = handoff_test_item(PID_BASE + 1_000, ResidualReason::WaitpidError);
        let p4 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
            Some(1),
            Some(TAG_W),
        );
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_W);
        assert!(p4.wait_reached(Duration::from_secs(2)));
        let drain_pause = fb.arm_drain_pause_for_test(1);
        let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain_pause.wait_reached(Duration::from_secs(2)));
        p4.release();
        w.join();

        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 65, "{snapshot:?}");
        assert!(snapshot.contains(&z));

        drain_pause.release();
        let drained = drain.join();
        assert_eq!(drained.len(), 65, "{drained:?}");
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![z.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T4b / T5d / Astra P4+P8+P10: eight controlled rounds of full-table
    /// churn must exhaust the fixed main-loop budget, take the bounded final
    /// wrap-up and publish exactly ONE independent contention bailout (never
    /// misreported as saturation or token exhaustion). While paused before
    /// marker publication a drain clears existing keys; `has_any_nonblocking`
    /// remains true from the in-flight writer and the sticky marker is still
    /// delivered afterwards. Cumulative counters survive the drain.
    #[test]
    fn handoff_residuals_bounded_record_terminates_under_continuous_churn() {
        const PID_BASE: u32 = 17_110_000;
        const TAG_W: u32 = 211;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        for i in 0..65u32 {
            fb.record(PID_BASE + i, ResidualReason::EchildStillAlive);
        }
        let z = handoff_test_item(PID_BASE + 1_000, ResidualReason::WaitpidError);
        let mut p4s = Vec::new();
        let mut p8s = Vec::new();
        for round in 1..=8u64 {
            p4s.push(fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
                Some(round),
                Some(TAG_W),
            ));
            p8s.push(fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BETWEEN_PASS1_AND_PASS2,
                Some(round),
                Some(TAG_W),
            ));
        }
        let p10 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_BEFORE_FAILURE_PUBLISH,
            Some(8),
            Some(TAG_W),
        );
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_W);
        let mut last_fill = Vec::new();
        for round in 0..8usize {
            assert!(p4s[round].wait_reached(Duration::from_secs(2)));
            p4s[round].release();
            assert!(p8s[round].wait_reached(Duration::from_secs(2)));
            let mut discarded = Vec::new();
            fb.drain_into(&mut discarded);
            last_fill = Vec::new();
            for i in 0..65u32 {
                let item = handoff_test_item(
                    PID_BASE + 100_000 + (round as u32) * 1_000 + i,
                    ResidualReason::SignalFailed,
                );
                fb.record(item.pid, item.reason);
                last_fill.push(item);
            }
            p8s[round].release();
        }
        assert!(p10.wait_reached(Duration::from_secs(2)));
        let before_marker = fb.metrics();
        assert_eq!(
            before_marker.overflow_saturated_events, 0,
            "{before_marker:?}"
        );
        assert_eq!(
            before_marker.overflow_contention_bailouts, 0,
            "counter updates after the pre-publish pause: {before_marker:?}"
        );
        assert_eq!(before_marker.current_occupied, 65, "{before_marker:?}");
        let mut pre_snapshot = Vec::new();
        fb.snapshot_into(&mut pre_snapshot);
        assert_eq!(pre_snapshot.len(), 65, "{pre_snapshot:?}");
        for item in &last_fill {
            assert!(
                pre_snapshot.contains(item),
                "existing key overwritten: {item:?}"
            );
        }

        // Drain while the writer is paused before marker publication.
        let mut drained_before_marker = Vec::new();
        fb.drain_into(&mut drained_before_marker);
        assert_eq!(drained_before_marker.len(), 65);
        for item in &last_fill {
            assert!(drained_before_marker.contains(item));
        }
        let empty_metrics = fb.metrics();
        assert_eq!(empty_metrics.current_occupied, 0, "{empty_metrics:?}");
        assert!(
            fb.has_any_nonblocking(),
            "in-flight writer must stay conservatively visible after its credit was released"
        );

        p10.release();
        w.join();
        let published = fb.metrics();
        assert_eq!(published.current_occupied, 0, "{published:?}");
        assert_eq!(published.overflow_saturated_events, 0, "{published:?}");
        assert_eq!(published.overflow_contention_bailouts, 1, "{published:?}");
        assert_eq!(
            published.overflow_token_exhausted_events, 0,
            "{published:?}"
        );
        assert!(published.overflow_active, "{published:?}");
        assert!(published.overflow_observed());
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 1, "{snapshot:?}");
        assert_eq!(snapshot[0].reason, ResidualReason::ReaperHandoffFailed);
        assert!(fb.has_any_nonblocking());

        let mut marker_drain = Vec::new();
        fb.drain_into(&mut marker_drain);
        assert_eq!(marker_drain.len(), 1, "{marker_drain:?}");
        assert_eq!(marker_drain[0].reason, ResidualReason::ReaperHandoffFailed);
        assert!(!fb.has_any_nonblocking());
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert!(!after.overflow_active, "{after:?}");
        assert_eq!(after.overflow_saturated_events, 0, "{after:?}");
        assert_eq!(after.overflow_contention_bailouts, 1, "{after:?}");
        assert_eq!(after.overflow_token_exhausted_events, 0, "{after:?}");
    }

    /// T4c: the eighth round reclaims a higher duplicate and transfers credit;
    /// the fixed final wrap-up must reuse that freshly freed slot to admit Z
    /// instead of bailing out just because the main-loop count reached eight.
    #[test]
    fn handoff_residuals_eighth_round_successful_reclaim_reuses_slot_in_final_wrapup() {
        const PID_BASE: u32 = 17_120_000;
        const TAG_W: u32 = 221;
        const TAG_A: u32 = 222;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        for i in 0..65u32 {
            fb.record(PID_BASE + i, ResidualReason::EchildStillAlive);
        }
        let z = handoff_test_item(PID_BASE + 1_000, ResidualReason::WaitpidError);
        let k = handoff_test_item(PID_BASE + 2_000, ResidualReason::SignalFailed);
        let mut p4s = Vec::new();
        let mut p8s = Vec::new();
        for round in 1..=8u64 {
            p4s.push(fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
                Some(round),
                Some(TAG_W),
            ));
            if round <= 7 {
                p8s.push(fb.arm_record_pause_for_test(
                    HANDOFF_STAGE_BETWEEN_PASS1_AND_PASS2,
                    Some(round),
                    Some(TAG_W),
                ));
            }
        }
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_W);
        for round in 0..7usize {
            assert!(p4s[round].wait_reached(Duration::from_secs(2)));
            p4s[round].release();
            assert!(p8s[round].wait_reached(Duration::from_secs(2)));
            let mut discarded = Vec::new();
            fb.drain_into(&mut discarded);
            for i in 0..65u32 {
                fb.record(
                    PID_BASE + 100_000 + (round as u32) * 1_000 + i,
                    ResidualReason::WaitpidError,
                );
            }
            p8s[round].release();
        }
        assert!(p4s[7].wait_reached(Duration::from_secs(2)));

        // Build a full table with duplicate K at slot0 and slot64.
        let mut discarded = Vec::new();
        fb.drain_into(&mut discarded);
        let temp = handoff_test_item(PID_BASE + 3_000, ResidualReason::AcquireRollbackFailed);
        fb.record(temp.pid, temp.reason);
        let mut fillers = Vec::new();
        for i in 1..64u32 {
            let item =
                handoff_test_item(PID_BASE + 200_000 + i, ResidualReason::UnreapedAfterSigkill);
            fb.record(item.pid, item.reason);
            fillers.push(item);
        }
        let a_p3 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT, Some(1), Some(TAG_A));
        let a = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_A);
        assert!(a_p3.wait_reached(Duration::from_secs(2)));
        let drain_pause = fb.arm_drain_pause_for_test(1);
        let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain_pause.wait_reached(Duration::from_secs(2)));
        fb.record(k.pid, k.reason);
        let a_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_A));
        a_p3.release();
        assert!(a_p6.wait_reached(Duration::from_secs(2)));

        let before_z = fb.metrics();
        assert_eq!(before_z.overflow_entries_recorded, 9, "{before_z:?}");
        p4s[7].release();
        w.join();
        let metrics = fb.metrics();
        assert_eq!(
            metrics.overflow_entries_recorded,
            before_z.overflow_entries_recorded + 1,
            "{metrics:?}"
        );
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 65, "{snapshot:?}");
        assert!(snapshot.contains(&k));
        assert!(
            snapshot.contains(&z),
            "Z must reuse the eighth-round reclaimed slot"
        );
        for item in &fillers {
            assert!(snapshot.contains(item));
        }

        a_p6.release();
        a.join();
        drain_pause.release();
        let drained = drain.join();
        assert_eq!(drained.len(), 65, "{drained:?}");
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![k.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// An empty slot observed by pass 2 of round eight is a candidate for
    /// the final admission CAS, even while the drain is still in progress.
    #[test]
    fn handoff_residuals_eighth_round_reuses_empty_slot_seen_in_second_pass() {
        const PID_BASE: u32 = 17_140_000;
        const TAG_W: u32 = 241;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let mut fill_base = PID_BASE;
        for i in 0..65u32 {
            fb.record(fill_base + i, ResidualReason::SignalFailed);
        }
        let z = handoff_test_item(PID_BASE + 1_000, ResidualReason::WaitpidError);
        let passes: Vec<_> = (1..=8)
            .map(|round| {
                fb.arm_record_pause_for_test(
                    HANDOFF_STAGE_BETWEEN_PASS1_AND_PASS2,
                    Some(round),
                    Some(TAG_W),
                )
            })
            .collect();
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_W);
        for pass in &passes[..7] {
            assert!(pass.wait_reached(Duration::from_secs(2)));
            fb.drain_into(&mut Vec::new());
            fill_base += 65;
            for i in 0..65u32 {
                fb.record(fill_base + i, ResidualReason::SignalFailed);
            }
            pass.release();
        }

        assert!(passes[7].wait_reached(Duration::from_secs(2)));
        let drain_pause = fb.arm_drain_pause_for_test(1);
        let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain_pause.wait_reached(Duration::from_secs(2)));
        passes[7].release();
        w.join();

        let metrics = fb.metrics();
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert!(
            snapshot.contains(&z),
            "Z must occupy the freed slot: {metrics:?}"
        );
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        assert_eq!(metrics.overflow_entries_recorded, 8, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");

        drain_pause.release();
        let drained = drain.join();
        let expected: Vec<_> = (0..65u32)
            .map(|i| handoff_test_item(fill_base + i, ResidualReason::SignalFailed))
            .collect();
        assert_eq!(drained, expected);
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![z]);
        assert!(!fb.has_any_nonblocking());
        assert_eq!(fb.metrics().current_occupied, 0);
    }

    #[test]
    fn handoff_residuals_eighth_round_reuses_empty_slot_seen_in_low_verify() {
        check_eighth_round_reclaim_empty_slot(HANDOFF_STAGE_AFTER_RECLAIM_LOW_SLOT);
    }

    #[test]
    fn handoff_residuals_eighth_round_reuses_empty_slot_seen_in_clear_cas() {
        check_eighth_round_reclaim_empty_slot(HANDOFF_STAGE_AFTER_LOW_SLOT_VERIFY_BEFORE_CLEAR);
    }

    fn check_eighth_round_reclaim_empty_slot(reclaim_stage: u8) {
        const PID_BASE: u32 = 17_160_000;
        const TAG_Z: u32 = 261;
        const TAG_A: u32 = 262;
        const TIMEOUT: Duration = Duration::from_secs(2);

        for table in [
            LockFreeHandoffResiduals::new(),
            LockFreeHandoffResiduals::with_overflow_capacity(1),
        ] {
            let fb = Arc::new(table);
            let overflow_capacity = fb.metrics().overflow_capacity;
            let capacity = HANDOFF_FALLBACK_SLOTS + overflow_capacity;
            let fill = |base| {
                for i in 0..capacity as u32 {
                    fb.record(base + i, ResidualReason::EchildStillAlive);
                }
            };
            fill(PID_BASE);
            let z = handoff_test_item(PID_BASE + 1_000_000, ResidualReason::WaitpidError);
            let k = handoff_test_item(z.pid + 1, ResidualReason::SignalFailed);
            let temp = handoff_test_item(z.pid + 2, ResidualReason::AcquireRollbackFailed);

            let passes: Vec<_> = (1..=7)
                .map(|round| {
                    fb.arm_record_pause_for_test(
                        HANDOFF_STAGE_BETWEEN_PASS1_AND_PASS2,
                        Some(round),
                        Some(TAG_Z),
                    )
                })
                .collect();
            let before_rescan = fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
                Some(8),
                Some(TAG_Z),
            );
            let reclaim = fb.arm_record_pause_for_test(reclaim_stage, Some(8), Some(TAG_Z));
            let writer = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_Z);
            for (round, pass) in passes.iter().enumerate() {
                assert!(pass.wait_reached(TIMEOUT));
                fb.drain_into(&mut Vec::new());
                fill(PID_BASE + (round as u32 + 1) * 10_000);
                pass.release();
            }
            assert!(before_rescan.wait_reached(TIMEOUT));

            // A skips occupied slot 0. Refill it with K before A publishes
            // the higher K at the first overflow slot and pauses for confirmation.
            fb.drain_into(&mut Vec::new());
            fb.record(temp.pid, temp.reason);
            let fillers: Vec<_> = (1..capacity as u32)
                .filter(|&i| i != HANDOFF_FALLBACK_SLOTS as u32)
                .map(|i| {
                    handoff_test_item(PID_BASE + 200_000 + i, ResidualReason::UnreapedAfterSigkill)
                })
                .collect();
            for item in &fillers[..HANDOFF_FALLBACK_SLOTS - 1] {
                fb.record(item.pid, item.reason);
            }
            let skip = fb.arm_record_pause_for_test(
                HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT,
                Some(1),
                Some(TAG_A),
            );
            let confirm =
                fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_A));
            let a = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_A);
            assert!(skip.wait_reached(TIMEOUT));
            let temp_pause = fb.arm_drain_pause_for_test(1);
            let temp_drain = DrainPauseGuard::spawn(Arc::clone(&fb));
            assert!(temp_pause.wait_reached(TIMEOUT));
            fb.record(k.pid, k.reason);
            skip.release();
            assert!(confirm.wait_reached(TIMEOUT));
            for item in &fillers[HANDOFF_FALLBACK_SLOTS - 1..] {
                fb.record(item.pid, item.reason);
            }
            let before_z = fb.metrics();
            // Z still holds its probe credit at the pre-rescan pause.
            assert_eq!(before_z.current_occupied, capacity + 1, "{before_z:?}");
            assert_eq!(
                before_z.overflow_entries_recorded,
                9 * overflow_capacity as u64
            );
            before_rescan.release();
            assert!(reclaim.wait_reached(TIMEOUT));

            let (previous_drain, final_item) =
                if reclaim_stage == HANDOFF_STAGE_AFTER_RECLAIM_LOW_SLOT {
                    // Z cached low K. The second drain removes it and stops
                    // before reaching high K, so Z's exact low recheck reads zero.
                    let low_pause = fb.arm_drain_pause_for_test(1);
                    let low_drain = DrainPauseGuard::spawn(Arc::clone(&fb));
                    assert!(low_pause.wait_reached(TIMEOUT));
                    reclaim.release();
                    writer.join();
                    assert_eighth_round_reclaim_admitted(
                        &fb,
                        &z,
                        capacity,
                        before_z.overflow_entries_recorded,
                    );
                    confirm.release();
                    a.join();
                    low_pause.release();
                    (low_drain.join(), &z)
                } else {
                    // Z verified low K. A sees that copy and rolls back high
                    // K before Z's exact high-slot CAS, so that CAS returns zero.
                    confirm.release();
                    a.join();
                    reclaim.release();
                    writer.join();
                    assert_eighth_round_reclaim_admitted(
                        &fb,
                        &z,
                        capacity,
                        before_z.overflow_entries_recorded + 1,
                    );
                    (Vec::new(), &k)
                };
            temp_pause.release();
            let mut delivered = previous_drain;
            delivered.extend(temp_drain.join());
            let mut final_drain = Vec::new();
            fb.drain_into(&mut final_drain);
            assert_eq!(final_drain, std::slice::from_ref(final_item));
            delivered.extend(final_drain);

            // In the low-slot schedule, one drain sees both copies of K
            // and delivers K once. Check exact keys across all drain outputs.
            assert_eq!(delivered.len(), capacity + 1);
            for item in fillers.iter().chain([&k, &z, &temp]) {
                assert_eq!(
                    delivered
                        .iter()
                        .filter(|delivered| *delivered == item)
                        .count(),
                    1,
                    "{item:?}"
                );
            }
            assert!(!fb.has_any_nonblocking());
            assert_eq!(fb.metrics().current_occupied, 0);
        }
    }

    fn assert_eighth_round_reclaim_admitted(
        fb: &LockFreeHandoffResiduals,
        z: &ResidualProcess,
        capacity: usize,
        expected_overflow_records: u64,
    ) {
        let metrics = fb.metrics();
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert!(
            snapshot.contains(z),
            "Z must occupy the freed slot: {metrics:?}"
        );
        assert_eq!(metrics.current_occupied, capacity, "{metrics:?}");
        assert_eq!(
            metrics.overflow_entries_recorded, expected_overflow_records,
            "{metrics:?}"
        );
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
    }

    #[test]
    fn handoff_residuals_eighth_round_tracks_moving_key_without_candidate() {
        check_eighth_round_moving_key(None, false);
    }

    #[test]
    fn handoff_residuals_eighth_round_tracks_moving_key_with_low_verify_candidate() {
        for after_failed_cas in [false, true] {
            check_eighth_round_moving_key(
                Some(HANDOFF_STAGE_AFTER_RECLAIM_LOW_SLOT),
                after_failed_cas,
            );
        }
    }

    #[test]
    fn handoff_residuals_eighth_round_tracks_moving_key_with_clear_cas_candidate() {
        for after_failed_cas in [false, true] {
            check_eighth_round_moving_key(
                Some(HANDOFF_STAGE_AFTER_LOW_SLOT_VERIFY_BEFORE_CLEAR),
                after_failed_cas,
            );
        }
    }

    fn check_eighth_round_moving_key(reclaim_stage: Option<u8>, after_failed_cas: bool) {
        const TIMEOUT: Duration = Duration::from_secs(2);
        const PID_BASE: u32 = 17_180_000;
        const TAG_W: u32 = 271;
        const TAG_K: u32 = 272;
        const TAG_LOW: u32 = 273;
        const TAG_HIGH: u32 = 274;

        for overflow in [1, HANDOFF_OVERFLOW_SLOTS] {
            let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(overflow));
            let capacity = HANDOFF_FALLBACK_SLOTS + overflow;
            let record = |item: &ResidualProcess| fb.record(item.pid, item.reason);
            let fillers = |base, count| {
                (0..count)
                    .map(|i| handoff_test_item(base + i as u32, ResidualReason::SignalFailed))
                    .collect::<Vec<_>>()
            };
            let assert_drained = |expected: &[ResidualProcess]| {
                let mut out = Vec::new();
                fb.drain_into(&mut out);
                assert_eq!(out, expected);
            };
            let z = handoff_test_item(PID_BASE + 1_000_000, ResidualReason::WaitpidError);
            let mut full = fillers(PID_BASE, capacity);
            full.iter().for_each(record);
            let passes: Vec<_> = (1..=8)
                .map(|round| {
                    fb.arm_record_pause_for_test(
                        HANDOFF_STAGE_BETWEEN_PASS1_AND_PASS2,
                        Some(round),
                        Some(TAG_W),
                    )
                })
                .collect();
            let before_rescan = fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
                Some(8),
                Some(TAG_W),
            );
            let final_review = fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BEFORE_FINAL_WRAPUP,
                Some(8),
                Some(TAG_W),
            );
            let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_W);
            for (round, pass) in passes[..7].iter().enumerate() {
                assert!(pass.wait_reached(TIMEOUT));
                assert_drained(&full);
                full = fillers(PID_BASE + (round as u32 + 1) * 10_000, capacity);
                full.iter().for_each(record);
                pass.release();
            }
            assert!(before_rescan.wait_reached(TIMEOUT));

            let candidate = if let Some(stage) = reclaim_stage {
                // Publish K at slot 4 after its probe missed K in slot 0.
                let k = handoff_test_item(z.pid + 1, ResidualReason::EchildStillAlive);
                let probe = fb.arm_record_pause_for_test(
                    HANDOFF_STAGE_BEFORE_PROBE_CAS,
                    Some(4),
                    Some(TAG_K),
                );
                let confirm = fb.arm_record_pause_for_test(
                    HANDOFF_STAGE_BEFORE_CONFIRM,
                    Some(1),
                    Some(TAG_K),
                );
                let a = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_K);
                assert!(probe.wait_reached(TIMEOUT));
                assert_drained(&full);
                let mut distinct = fillers(PID_BASE + 200_000, capacity - 1);
                distinct[0] = k.clone();
                distinct[..4].iter().for_each(record);
                probe.release();
                assert!(confirm.wait_reached(TIMEOUT));
                distinct[4..].iter().for_each(record);

                let reclaim = fb.arm_record_pause_for_test(stage, Some(8), Some(TAG_W));
                before_rescan.release();
                assert!(reclaim.wait_reached(TIMEOUT));
                if stage == HANDOFF_STAGE_AFTER_RECLAIM_LOW_SLOT {
                    let pause = fb.arm_drain_pause_for_test(1);
                    let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
                    assert!(pause.wait_reached(TIMEOUT));
                    reclaim.release();
                    assert!(final_review.wait_reached(TIMEOUT));
                    confirm.release();
                    a.join();
                    pause.release();
                    assert_eq!(drain.join(), distinct);
                    Some(0)
                } else {
                    confirm.release();
                    a.join();
                    reclaim.release();
                    assert!(final_review.wait_reached(TIMEOUT));
                    assert_drained(&distinct);
                    Some(4)
                }
            } else {
                // A changed nonzero in pass 2 produces no candidate.
                before_rescan.release();
                assert!(passes[7].wait_reached(TIMEOUT));
                assert_drained(&full);
                let replacement = handoff_test_item(z.pid + 2, ResidualReason::SignalFailed);
                record(&replacement);
                passes[7].release();
                assert!(final_review.wait_reached(TIMEOUT));
                assert_drained(&[replacement]);
                None
            };

            let (low, high) = if candidate.is_some() { (1, 5) } else { (0, 1) };
            let neighbours = fillers(PID_BASE + 300_000, high);
            neighbours.iter().for_each(record);
            let low_probe = fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BEFORE_PROBE_CAS,
                Some(low as u64),
                Some(TAG_LOW),
            );
            let high_probe = fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BEFORE_PROBE_CAS,
                Some(high as u64),
                Some(TAG_HIGH),
            );
            let low_writer =
                RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_LOW);
            let high_writer =
                RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_HIGH);
            assert!(low_probe.wait_reached(TIMEOUT));
            assert!(high_probe.wait_reached(TIMEOUT));
            let drain_pause = fb.arm_drain_pause_for_test(low + 1);
            let drain = DrainPauseGuard::spawn(Arc::clone(&fb));
            assert!(drain_pause.wait_reached(TIMEOUT));
            let replacement = handoff_test_item(z.pid + 3, ResidualReason::SignalFailed);
            if candidate == Some(0) {
                record(&replacement);
            }

            let review_stage = if after_failed_cas {
                let admission = fb.arm_record_pause_for_test(
                    HANDOFF_STAGE_BEFORE_FINAL_ADMISSION,
                    candidate.map(|index| index as u64),
                    Some(TAG_W),
                );
                final_review.release();
                assert!(admission.wait_reached(TIMEOUT));
                high_probe.release();
                high_writer.join();
                let review = fb.arm_record_pause_for_test(
                    HANDOFF_STAGE_SECOND_FINAL_REVIEW_SLOT,
                    Some(high as u64),
                    Some(TAG_W),
                );
                admission.release();
                review
            } else {
                high_probe.release();
                high_writer.join();
                let review = fb.arm_record_pause_for_test(
                    HANDOFF_STAGE_FIRST_FINAL_REVIEW_SLOT,
                    Some(high as u64),
                    Some(TAG_W),
                );
                final_review.release();
                review
            };
            assert!(review_stage.wait_reached(TIMEOUT));
            // Ascending review has already read the lower hole. Confirming
            // the lower publication clears the high copy before its load.
            low_probe.release();
            low_writer.join();
            review_stage.release();
            w.join();

            let metrics = fb.metrics();
            assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
            assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
            assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
            assert!(!metrics.overflow_active, "{metrics:?}");
            drain_pause.release();
            assert_eq!(drain.join(), neighbours);
            let mut expected = vec![z];
            if candidate == Some(0) {
                expected.insert(0, replacement);
            }
            assert_drained(&expected);
            assert!(!fb.has_any_nonblocking());
            assert_eq!(fb.metrics().current_occupied, 0);
        }
    }

    #[test]
    fn handoff_residuals_peak_sample_at_capacity_survives_competing_update() {
        const PID_BASE: u32 = 17_150_000;
        const TAG_A: u32 = 251;
        const TAG_B: u32 = 252;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(0));
        let capacity = HANDOFF_FALLBACK_SLOTS;
        let reason = ResidualReason::WaitpidError;
        for i in 0..capacity - 2 {
            fb.record(PID_BASE + i as u32, reason);
        }

        let a_pause =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_PEAK_UPDATE, Some(1), Some(TAG_A));
        let a = RecordPauseGuard::spawn_tagged(
            Arc::clone(&fb),
            PID_BASE + capacity as u32 - 2,
            reason,
            TAG_A,
        );
        assert!(a_pause.wait_reached(Duration::from_secs(2)));
        let b_pause =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_PEAK_UPDATE, Some(1), Some(TAG_B));
        let b = RecordPauseGuard::spawn_tagged(
            Arc::clone(&fb),
            PID_BASE + capacity as u32 - 1,
            reason,
            TAG_B,
        );
        assert!(b_pause.wait_reached(Duration::from_secs(2)));
        assert_eq!(fb.metrics().current_occupied, capacity);
        assert_eq!(fb.metrics().peak_occupied, capacity - 2);

        // Both sampled against the same peak. Publish the smaller sample
        // first so the capacity sample's first comparison must fail.
        a_pause.release();
        a.join();
        assert_eq!(fb.metrics().peak_occupied, capacity - 1);
        b_pause.release();
        b.join();
        assert_eq!(fb.metrics().peak_occupied, capacity);
    }

    /// T4d: six rounds of churn followed by release of the table leaves enough
    /// budget for the seventh attempt to insert normally with zero failures.
    #[test]
    fn handoff_residuals_seventh_round_completes_after_six_rounds_of_churn() {
        const PID_BASE: u32 = 17_130_000;
        const TAG_W: u32 = 231;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        for i in 0..65u32 {
            fb.record(PID_BASE + i, ResidualReason::EchildStillAlive);
        }
        let z = handoff_test_item(PID_BASE + 1_000, ResidualReason::WaitpidError);
        let mut p4s = Vec::new();
        let mut p8s = Vec::new();
        for round in 1..=6u64 {
            p4s.push(fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BETWEEN_PROBE_AND_RESCAN,
                Some(round),
                Some(TAG_W),
            ));
            p8s.push(fb.arm_record_pause_for_test(
                HANDOFF_STAGE_BETWEEN_PASS1_AND_PASS2,
                Some(round),
                Some(TAG_W),
            ));
        }
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_W);
        for round in 0..6usize {
            assert!(p4s[round].wait_reached(Duration::from_secs(2)));
            p4s[round].release();
            assert!(p8s[round].wait_reached(Duration::from_secs(2)));
            let mut discarded = Vec::new();
            fb.drain_into(&mut discarded);
            let refill_count = if round == 5 { 64u32 } else { 65u32 };
            for i in 0..refill_count {
                fb.record(
                    PID_BASE + 100_000 + (round as u32) * 1_000 + i,
                    ResidualReason::SignalFailed,
                );
            }
            p8s[round].release();
        }
        w.join();
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 65, "{snapshot:?}");
        assert!(snapshot.contains(&z));
        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), 65, "{drained:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T5a / Astra P9: after a writer enters the reclaim scan it temporarily
    /// releases its own credit. Even if a drain then empties the whole table,
    /// `has_any_nonblocking` must remain true because the writer is still in
    /// flight, and the writer must still make bounded progress afterwards.
    #[test]
    fn handoff_residuals_reclaim_credit_release_in_flight_remains_visible() {
        const PID_BASE: u32 = 17_140_000;
        const TAG_W: u32 = 241;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        for i in 0..65u32 {
            fb.record(PID_BASE + i, ResidualReason::EchildStillAlive);
        }
        let z = handoff_test_item(PID_BASE + 1_000, ResidualReason::WaitpidError);
        let p9 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_AFTER_RECLAIM_CREDIT_RELEASE,
            Some(1),
            Some(TAG_W),
        );
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_W);
        assert!(p9.wait_reached(Duration::from_secs(2)));
        assert_eq!(fb.metrics().current_occupied, 65, "{:?}", fb.metrics());

        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), 65);
        let empty = fb.metrics();
        assert_eq!(empty.current_occupied, 0, "{empty:?}");
        assert!(!empty.overflow_active, "{empty:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert!(snapshot.is_empty(), "{snapshot:?}");
        assert!(
            fb.has_any_nonblocking(),
            "in-flight writer must remain visible after releasing its credit"
        );

        p9.release();
        w.join();
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 1, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut after_snap = Vec::new();
        fb.snapshot_into(&mut after_snap);
        assert_eq!(after_snap, vec![z.clone()], "{after_snap:?}");
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![z.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert!(!fb.has_any_nonblocking());
    }

    /// T5b: when reclaim clears a duplicate, the cleared slot's credit is
    /// transferred directly to the reclaimer (never a second reserved credit).
    /// While paused after the transfer: physical slots `S` plus one in-flight
    /// writer credit satisfies `S <= current_occupied <= S + W + D`.
    #[test]
    fn handoff_residuals_reclaim_credit_transfer_bounds_occupancy_and_drains_to_zero() {
        const PID_BASE: u32 = 17_150_000;
        const TAG_A: u32 = 251;
        const TAG_W: u32 = 252;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let k = handoff_test_item(PID_BASE + 1, ResidualReason::EchildStillAlive);
        let temp = handoff_test_item(PID_BASE + 2_000, ResidualReason::WaitpidError);
        fb.record(temp.pid, temp.reason);
        let mut fillers = Vec::new();
        for i in 1..64u32 {
            let item = handoff_test_item(PID_BASE + 3_000 + i, ResidualReason::SignalFailed);
            fb.record(item.pid, item.reason);
            fillers.push(item);
        }
        let a_p3 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT, Some(1), Some(TAG_A));
        let a = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_A);
        assert!(a_p3.wait_reached(Duration::from_secs(2)));
        let drain_init_pause = fb.arm_drain_pause_for_test(1);
        let drain_init = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain_init_pause.wait_reached(Duration::from_secs(2)));
        fb.record(k.pid, k.reason);
        let a_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_A));
        a_p3.release();
        assert!(a_p6.wait_reached(Duration::from_secs(2)));

        let z = handoff_test_item(PID_BASE + 4_000, ResidualReason::WaitpidError);
        let transfer_pause = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_AFTER_RECLAIM_TRANSFER,
            Some(1),
            Some(TAG_W),
        );
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_W);
        assert!(transfer_pause.wait_reached(Duration::from_secs(2)));
        let mut snap = Vec::new();
        fb.snapshot_into(&mut snap);
        assert_eq!(snap.len(), 64, "{snap:?}");
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 65, "{metrics:?}");
        let physical_slots = 64usize;
        let active_writers = 1usize;
        let active_drains = 1usize;
        assert!(
            physical_slots <= metrics.current_occupied
                && metrics.current_occupied <= physical_slots + active_writers + active_drains,
            "credit bound violated: {metrics:?}"
        );
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");

        transfer_pause.release();
        w.join();
        let after_w = fb.metrics();
        assert_eq!(after_w.current_occupied, 65, "{after_w:?}");
        let mut after_snap = Vec::new();
        fb.snapshot_into(&mut after_snap);
        assert_eq!(after_snap.len(), 65, "{after_snap:?}");
        assert!(after_snap.contains(&z));
        assert!(after_snap.contains(&k));
        for item in &fillers {
            assert!(after_snap.contains(item));
        }

        a_p6.release();
        a.join();
        drain_init_pause.release();
        let drained = drain_init.join();
        assert_eq!(drained.len(), 65, "{drained:?}");
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![k.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T5e (old M-B1a/D-B1 static dedup regression): advance the global
    /// id/counter by `2^28` while a duplicate candidate K is published but
    /// paused before confirmation. Confirmation must still complete dedup
    /// responsibility and roll back the higher copy; no age-based early return
    /// may leave two quiescent copies of K.
    #[test]
    fn handoff_residuals_large_token_age_does_not_leave_quiescent_duplicate() {
        const PID_BASE: u32 = 17_160_000;
        const TAG_A: u32 = 261;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let x = handoff_test_item(PID_BASE + 1, ResidualReason::UnreapedAfterSigkill);
        fb.record(x.pid, x.reason);
        let k = handoff_test_item(PID_BASE + 2, ResidualReason::SignalFailed);
        let a_p3 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT, Some(1), Some(TAG_A));
        let a = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_A);
        assert!(a_p3.wait_reached(Duration::from_secs(2)));

        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained, vec![x.clone()], "{drained:?}");
        fb.record(k.pid, k.reason);

        let a_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_A));
        a_p3.release();
        assert!(a_p6.wait_reached(Duration::from_secs(2)));
        let before = fb.metrics();
        assert_eq!(
            before.current_occupied, 2,
            "both K candidates published: {before:?}"
        );

        fb.advance_completed_records_for_test(1u64 << 28);
        a_p6.release();
        a.join();

        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 1, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot, vec![k.clone()], "{snapshot:?}");
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        assert_eq!(final_drain, vec![k.clone()], "{final_drain:?}");
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
    }

    /// T5f: near the `2^29` wrap a stale observer holds an old high-slot
    /// packed identity; a new same-key publication whose low-29-bit token would
    /// collide must be refused by the safe-token budget (token-exhausted
    /// bailout) rather than letting a stale exact-packed CAS delete a unique
    /// new-round record. The stale CAS fails against the empty slot and the
    /// writer still finishes bounded progress.
    #[test]
    fn handoff_residuals_wrapped_token_publication_blocked_before_stale_cas_can_delete() {
        const PID_BASE: u32 = 17_170_000;
        const TAG_A: u32 = 271;
        const TAG_C: u32 = 272;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let k = handoff_test_item(PID_BASE + 1, ResidualReason::EchildStillAlive);
        let temp = handoff_test_item(PID_BASE + 2_000, ResidualReason::WaitpidError);
        fb.record(temp.pid, temp.reason);
        let mut fillers = Vec::new();
        for i in 1..64u32 {
            let item = handoff_test_item(PID_BASE + 3_000 + i, ResidualReason::SignalFailed);
            fb.record(item.pid, item.reason);
            fillers.push(item);
        }
        let a_p3 =
            fb.arm_record_pause_for_test(HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT, Some(1), Some(TAG_A));
        let a_id = fb.records_started_for_test();
        let a = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), k.pid, k.reason, TAG_A);
        assert!(a_p3.wait_reached(Duration::from_secs(2)));
        let drain_init_pause = fb.arm_drain_pause_for_test(1);
        let drain_init = DrainPauseGuard::spawn(Arc::clone(&fb));
        assert!(drain_init_pause.wait_reached(Duration::from_secs(2)));
        fb.record(k.pid, k.reason);
        let a_p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_A));
        a_p3.release();
        assert!(a_p6.wait_reached(Duration::from_secs(2)));

        let z = handoff_test_item(PID_BASE + 4_000, ResidualReason::WaitpidError);
        let c_p7 = fb.arm_record_pause_for_test(
            HANDOFF_STAGE_AFTER_LOW_SLOT_VERIFY_BEFORE_CLEAR,
            Some(1),
            Some(TAG_C),
        );
        let c = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), z.pid, z.reason, TAG_C);
        assert!(c_p7.wait_reached(Duration::from_secs(2)));

        // Drain the complete table (all old K candidates) while C is paused
        // holding the stale high-slot packed identity.
        drain_init_pause.release();
        let drained0 = drain_init.join();
        assert_eq!(drained0.len(), 65, "{drained0:?}");
        let mut leftover = Vec::new();
        fb.drain_into(&mut leftover);
        assert_eq!(leftover, vec![k.clone()], "{leftover:?}");
        assert_eq!(fb.metrics().current_occupied, 0, "{:?}", fb.metrics());

        // Fast-forward the completed-call counters so the next allocated id
        // is exactly a_id + 2^29 (same low-29-bit token as the stale packed).
        let started = fb.records_started_for_test();
        let delta = (a_id + HANDOFF_TOKEN_PERIOD) - started;
        assert!(delta > 0, "delta must be positive: {delta}");
        fb.advance_completed_records_for_test(delta);

        // Attempting to publish K with the colliding token must be refused
        // without writing a slot that the stale CAS could match.
        fb.record(k.pid, k.reason);
        let exhausted = fb.metrics();
        assert_eq!(
            exhausted.overflow_token_exhausted_events, 1,
            "{exhausted:?}"
        );
        assert_eq!(exhausted.overflow_saturated_events, 0, "{exhausted:?}");
        assert_eq!(exhausted.overflow_contention_bailouts, 0, "{exhausted:?}");
        assert!(exhausted.overflow_active, "{exhausted:?}");
        let mut empty_snap = Vec::new();
        fb.snapshot_into(&mut empty_snap);
        assert_eq!(
            empty_snap.len(),
            1,
            "only the sticky marker may appear, no wrapped K published: {empty_snap:?}"
        );
        assert_eq!(empty_snap[0].reason, ResidualReason::ReaperHandoffFailed);

        // Resume the stale reclaimer: its exact-packed CAS against old slot64
        // fails because no colliding record was published; it then retries
        // within budget and records Z once.
        c_p7.release();
        c.join();
        a_p6.release();
        a.join();
        let metrics = fb.metrics();
        assert_eq!(metrics.overflow_token_exhausted_events, 1, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 2, "{snapshot:?}");
        assert!(snapshot.contains(&z), "Z missing: {snapshot:?}");
        assert!(snapshot.iter().all(|item| *item != k));
        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), 2, "{drained:?}");
        assert!(drained.contains(&z));
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert!(!after.overflow_active, "{after:?}");
        for item in &fillers {
            assert!(
                !snapshot.contains(item),
                "old filler unexpectedly present: {item:?}"
            );
        }
    }

    /// T5g: a complete drain while a writer is still active (paused) must NOT
    /// advance the safe-token reuse base even though every slot is empty; a
    /// later drain with no writer overlap does advance it.
    #[test]
    fn handoff_residuals_full_drain_with_paused_writer_does_not_advance_safe_base() {
        const PID_BASE: u32 = 17_180_000;
        const TAG_W: u32 = 281;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(4));
        let x = handoff_test_item(PID_BASE + 1, ResidualReason::WaitpidError);
        fb.record(x.pid, x.reason);
        let initial_base = fb.safe_token_base_for_test();
        assert_eq!(initial_base, 0);
        let y = handoff_test_item(PID_BASE + 2, ResidualReason::SignalFailed);
        let p6 = fb.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(TAG_W));
        let w = RecordPauseGuard::spawn_tagged(Arc::clone(&fb), y.pid, y.reason, TAG_W);
        assert!(p6.wait_reached(Duration::from_secs(2)));

        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), 2, "{drained:?}");
        assert_eq!(
            fb.safe_token_base_for_test(),
            initial_base,
            "active paused writer must block safe-token base advancement"
        );

        p6.release();
        w.join();
        let mut empty_drain = Vec::new();
        fb.drain_into(&mut empty_drain);
        assert!(empty_drain.is_empty(), "{empty_drain:?}");
        let advanced = fb.safe_token_base_for_test();
        assert_eq!(advanced, fb.records_started_for_test());
        assert!(advanced > initial_base);

        let z = handoff_test_item(PID_BASE + 3, ResidualReason::EchildStillAlive);
        fb.record(z.pid, z.reason);
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot, vec![z.clone()], "{snapshot:?}");
        fb.drain_into(&mut Vec::new());
        assert_eq!(fb.metrics().current_occupied, 0);
    }

    /// T5h: after the token-reuse budget is exhausted (observable
    /// token-exhausted bailout), a complete drain with no writer overlap
    /// advances the safe base and restores token-safe admission.
    #[test]
    fn handoff_residuals_safe_drain_restores_token_budget_after_exhaustion() {
        const PID_BASE: u32 = 17_190_000;
        let fb = LockFreeHandoffResiduals::with_overflow_capacity(4);
        fb.advance_completed_records_for_test(HANDOFF_TOKEN_PERIOD);
        let k = handoff_test_item(PID_BASE + 1, ResidualReason::EchildStillAlive);
        fb.record(k.pid, k.reason);
        let exhausted = fb.metrics();
        assert_eq!(
            exhausted.overflow_token_exhausted_events, 1,
            "{exhausted:?}"
        );
        assert_eq!(exhausted.overflow_saturated_events, 0, "{exhausted:?}");
        assert_eq!(exhausted.overflow_contention_bailouts, 0, "{exhausted:?}");
        assert!(exhausted.overflow_active, "{exhausted:?}");
        assert_eq!(exhausted.current_occupied, 0, "{exhausted:?}");
        let mut snap = Vec::new();
        fb.snapshot_into(&mut snap);
        assert_eq!(snap.len(), 1, "{snap:?}");

        let mut drain_marker = Vec::new();
        fb.drain_into(&mut drain_marker);
        assert_eq!(drain_marker.len(), 1, "{drain_marker:?}");
        assert_eq!(
            fb.safe_token_base_for_test(),
            fb.records_started_for_test(),
            "safe drain must advance the base past all completed records"
        );

        fb.record(k.pid, k.reason);
        let recovered = fb.metrics();
        assert_eq!(
            recovered.overflow_token_exhausted_events, 1,
            "{recovered:?}"
        );
        assert_eq!(recovered.current_occupied, 1, "{recovered:?}");
        assert!(!recovered.overflow_active, "{recovered:?}");
        let mut snap_after = Vec::new();
        fb.snapshot_into(&mut snap_after);
        assert_eq!(snap_after, vec![k.clone()], "{snap_after:?}");
        let mut drain_k = Vec::new();
        fb.drain_into(&mut drain_k);
        assert_eq!(drain_k, vec![k], "{drain_k:?}");
        assert_eq!(fb.metrics().current_occupied, 0);
    }

    /// T5i: exhausted token budget without an overlapping full drain yields
    /// an independent token-exhausted count, sticky marker, zero saturation /
    /// contention false reports, and a credit-balanced drain.
    #[test]
    fn handoff_residuals_token_budget_exhaustion_reports_independent_degradation() {
        const PID_BASE: u32 = 17_200_000;
        let fb = LockFreeHandoffResiduals::with_overflow_capacity(4);
        fb.advance_completed_records_for_test(HANDOFF_TOKEN_PERIOD);
        let k = handoff_test_item(PID_BASE + 1, ResidualReason::SignalFailed);
        fb.record(k.pid, k.reason);
        let metrics = fb.metrics();
        assert_eq!(metrics.overflow_token_exhausted_events, 1, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert!(metrics.overflow_active, "{metrics:?}");
        assert!(metrics.overflow_observed());
        assert_eq!(metrics.current_occupied, 0, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 1, "{snapshot:?}");
        assert_eq!(snapshot[0].reason, ResidualReason::ReaperHandoffFailed);
        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), 1, "{drained:?}");
        assert_eq!(drained[0].reason, ResidualReason::ReaperHandoffFailed);
        assert!(!fb.has_any_nonblocking());
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert!(!after.overflow_active, "{after:?}");
        assert_eq!(after.overflow_token_exhausted_events, 1, "{after:?}");
        assert_eq!(after.overflow_saturated_events, 0, "{after:?}");
        assert_eq!(after.overflow_contention_bailouts, 0, "{after:?}");
    }

    /// T5j: while the token budget is exhausted, re-recording a key already
    /// stored in the table still deduplicates normally with no failure event
    /// and no extra occupancy.
    #[test]
    fn handoff_residuals_token_exhaustion_existing_key_still_deduplicates() {
        const PID_BASE: u32 = 17_210_000;
        let fb = LockFreeHandoffResiduals::with_overflow_capacity(4);
        let k = handoff_test_item(PID_BASE + 1, ResidualReason::EchildStillAlive);
        fb.record(k.pid, k.reason);
        assert_eq!(fb.metrics().current_occupied, 1);
        fb.advance_completed_records_for_test(HANDOFF_TOKEN_PERIOD);
        fb.record(k.pid, k.reason);
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 1, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        assert!(!metrics.overflow_observed(), "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot, vec![k.clone()], "{snapshot:?}");
        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained, vec![k], "{drained:?}");
        assert_eq!(fb.metrics().current_occupied, 0);
    }

    // -----------------------------------------------------------------------
    // #204 Astra T7 pressure / per-round delivery / hash-collision model
    // -----------------------------------------------------------------------

    fn handoff_model_key(pid_base: u32, index: u32, reason: ResidualReason) -> ResidualProcess {
        handoff_test_item(pid_base + index, reason)
    }

    /// Runs a round-based concurrent write + drain pressure model on a fixed
    /// table capacity. Every round starts with an empty table; all keys are
    /// re-recorded with new tokens (never credited to an earlier round's
    /// delivery). After the round, the union of every concurrent drain output
    /// plus the final synchronous drain must contain every key of that round
    /// exactly at least once, with zero failures and zero sticky marker.
    fn run_handoff_round_delivery_model(
        overflow_cap: usize,
        key_count: u32,
        writer_threads: u32,
        drainer_threads: u32,
        rounds: usize,
    ) {
        const PID_BASE: u32 = 17_300_000;
        let capacity = HANDOFF_FALLBACK_SLOTS + overflow_cap;
        assert!(
            key_count as usize <= capacity,
            "round delivery model expects key universe <= capacity"
        );
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(
            overflow_cap,
        ));
        let reason = ResidualReason::EchildStillAlive;
        let keys: Vec<ResidualProcess> = (0..key_count)
            .map(|index| handoff_model_key(PID_BASE, index, reason))
            .collect();
        for round in 0..rounds {
            assert!(
                fb.metrics().current_occupied == 0,
                "round {round} must start empty: {:?}",
                fb.metrics()
            );
            let barrier = Arc::new(std::sync::Barrier::new(
                (writer_threads + drainer_threads) as usize,
            ));
            let outputs = Arc::new(Mutex::new(Vec::<Vec<ResidualProcess>>::new()));
            let mut writers = Vec::new();
            for thread in 0..writer_threads {
                let fb = Arc::clone(&fb);
                let barrier = Arc::clone(&barrier);
                let keys = keys.clone();
                writers.push(std::thread::spawn(move || {
                    set_handoff_test_pause_tag(0);
                    barrier.wait();
                    for (index, key) in keys.into_iter().enumerate() {
                        if index as u32 % writer_threads != thread {
                            continue;
                        }
                        fb.record(key.pid, key.reason);
                    }
                }));
            }
            let mut drainers = Vec::new();
            for _ in 0..drainer_threads {
                let fb = Arc::clone(&fb);
                let barrier = Arc::clone(&barrier);
                let outputs = Arc::clone(&outputs);
                drainers.push(std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..8 {
                        let mut out = Vec::new();
                        fb.drain_into(&mut out);
                        outputs.lock().unwrap().push(out);
                        std::thread::yield_now();
                    }
                }));
            }
            for writer in writers {
                writer.join().expect("writer thread must not panic");
            }
            for drainer in drainers {
                drainer.join().expect("drainer thread must not panic");
            }
            let mut final_drain = Vec::new();
            fb.drain_into(&mut final_drain);
            let mut delivered = Vec::new();
            {
                let mut recorded = outputs.lock().unwrap();
                for out in recorded.drain(..).chain(std::iter::once(final_drain)) {
                    for item in out {
                        assert_ne!(
                            item.reason,
                            ResidualReason::ReaperHandoffFailed,
                            "round {round} produced an unexpected failure marker"
                        );
                        if !delivered.contains(&item) {
                            delivered.push(item);
                        }
                    }
                }
            }
            for key in &keys {
                assert!(
                    delivered.contains(key),
                    "round {round} lost key recorded in that round: {key:?}; delivered={delivered:?}"
                );
            }
            let metrics = fb.metrics();
            assert_eq!(metrics.current_occupied, 0, "round {round}: {metrics:?}");
            assert_eq!(
                metrics.overflow_saturated_events, 0,
                "round {round}: {metrics:?}"
            );
            assert_eq!(
                metrics.overflow_contention_bailouts, 0,
                "round {round}: {metrics:?}"
            );
            assert_eq!(
                metrics.overflow_token_exhausted_events, 0,
                "round {round}: {metrics:?}"
            );
            assert!(!metrics.overflow_active, "round {round}: {metrics:?}");
            assert!(
                metrics.peak_occupied <= capacity + (writer_threads + drainer_threads) as usize,
                "round {round} peak bound violated: {metrics:?}"
            );
            let mut snapshot = Vec::new();
            fb.snapshot_into(&mut snapshot);
            assert!(snapshot.is_empty(), "round {round}: {snapshot:?}");
            assert!(!fb.has_any_nonblocking());
        }
    }

    /// T7 small capacities 65 / 68 / 80: multi-key concurrent writers with a
    /// concurrent drainer, repeated rounds reusing the same keys on each round.
    #[test]
    fn handoff_residuals_pressure_model_small_capacities_preserve_round_delivery() {
        for overflow_cap in [1usize, 4, 16] {
            let capacity = (HANDOFF_FALLBACK_SLOTS + overflow_cap) as u32;
            run_handoff_round_delivery_model(overflow_cap, capacity, 4, 1, 3);
        }
    }

    /// T7 default capacity 1088: concurrent multi-key writes + a single
    /// drainer, with repeated rounds on the full production table capacity.
    #[test]
    fn handoff_residuals_pressure_model_default_capacity_preserves_round_delivery() {
        run_handoff_round_delivery_model(
            HANDOFF_OVERFLOW_SLOTS,
            (HANDOFF_FALLBACK_SLOTS + HANDOFF_OVERFLOW_SLOTS) as u32,
            8,
            1,
            2,
        );
    }

    /// T7 multiple independent drainers: two concurrent `drain_into` threads
    /// split ascending per-slot delivery while four writers record on a small
    /// 80-slot table; every round's key set must be delivered, credit returns
    /// to zero, and no failure marker appears.
    #[test]
    fn handoff_residuals_multiple_drainers_with_writers_preserve_delivery_and_credit() {
        run_handoff_round_delivery_model(16, 80, 4, 2, 2);
    }

    /// T7 single-key high-frequency repetition with a concurrently running
    /// drainer: same-key concurrency must stay deduplicated, produce zero
    /// failure counters, and leave zero occupancy/credit at quiescence.
    #[test]
    fn handoff_residuals_single_key_high_frequency_with_concurrent_drainer_stays_deduplicated() {
        const PID_BASE: u32 = 17_310_000;
        const WRITERS: usize = 4;
        const CALLS_PER_WRITER: usize = 250;
        let fb = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(16));
        let key = handoff_test_item(PID_BASE + 1, ResidualReason::WaitpidError);
        let done = Arc::new(AtomicBool::new(false));
        let outputs = Arc::new(Mutex::new(Vec::<Vec<ResidualProcess>>::new()));
        let barrier = Arc::new(std::sync::Barrier::new(WRITERS));
        let drainer_fb = Arc::clone(&fb);
        let drainer_done = Arc::clone(&done);
        let drainer_outputs = Arc::clone(&outputs);
        let drainer = std::thread::spawn(move || {
            while !drainer_done.load(Ordering::Acquire) {
                let mut out = Vec::new();
                drainer_fb.drain_into(&mut out);
                drainer_outputs.lock().unwrap().push(out);
                std::thread::yield_now();
            }
        });
        let mut writers = Vec::new();
        for _ in 0..WRITERS {
            let fb = Arc::clone(&fb);
            let barrier = Arc::clone(&barrier);
            writers.push(std::thread::spawn(move || {
                set_handoff_test_pause_tag(0);
                barrier.wait();
                for _ in 0..CALLS_PER_WRITER {
                    fb.record(key.pid, key.reason);
                }
            }));
        }
        for writer in writers {
            writer.join().expect("same-key writer must not panic");
        }
        done.store(true, Ordering::Release);
        drainer.join().expect("drainer must not panic");
        let mut final_drain = Vec::new();
        fb.drain_into(&mut final_drain);
        let mut delivered = Vec::new();
        {
            let mut recorded = outputs.lock().unwrap();
            for out in recorded.drain(..).chain(std::iter::once(final_drain)) {
                for item in out {
                    assert_ne!(item.reason, ResidualReason::ReaperHandoffFailed);
                    if !delivered.contains(&item) {
                        delivered.push(item);
                    }
                }
            }
        }
        assert!(
            delivered.contains(&key),
            "high-frequency key was never delivered"
        );
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, 0, "{metrics:?}");
        assert!(
            metrics.peak_occupied >= 1 && metrics.peak_occupied <= 1 + WRITERS + 1,
            "peak must stay within one physical slot plus in-flight writer/drain credits: {metrics:?}"
        );
        assert_eq!(metrics.overflow_entries_recorded, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_saturated_events, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(!metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert!(snapshot.is_empty(), "{snapshot:?}");
    }

    /// T7 key universe > capacity: stable sequential oversubscription keeps the
    /// first `capacity` keys, saturates exactly the over-cap entries (no
    /// overwrites), exports the sticky marker, and reports zero contention/token
    /// exhaustion.
    #[test]
    fn handoff_residuals_key_universe_over_capacity_reports_observable_saturation_without_overwrite()
     {
        const PID_BASE: u32 = 17_320_000;
        const OVERFLOW_CAP: usize = 4;
        const CAPACITY: usize = HANDOFF_FALLBACK_SLOTS + OVERFLOW_CAP;
        const EXTRA: usize = 10;
        let fb = LockFreeHandoffResiduals::with_overflow_capacity(OVERFLOW_CAP);
        let mut expected_stored = Vec::new();
        for i in 0..(CAPACITY + EXTRA) as u32 {
            let key = handoff_test_item(PID_BASE + i, ResidualReason::SignalFailed);
            fb.record(key.pid, key.reason);
            if expected_stored.len() < CAPACITY {
                expected_stored.push(key);
            }
        }
        let metrics = fb.metrics();
        assert_eq!(metrics.current_occupied, CAPACITY, "{metrics:?}");
        assert_eq!(metrics.peak_occupied, CAPACITY, "{metrics:?}");
        assert_eq!(
            metrics.overflow_entries_recorded, OVERFLOW_CAP as u64,
            "{metrics:?}"
        );
        assert_eq!(
            metrics.overflow_saturated_events, EXTRA as u64,
            "{metrics:?}"
        );
        assert_eq!(metrics.overflow_contention_bailouts, 0, "{metrics:?}");
        assert_eq!(metrics.overflow_token_exhausted_events, 0, "{metrics:?}");
        assert!(metrics.overflow_active, "{metrics:?}");
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), CAPACITY + 1, "{snapshot:?}");
        for key in &expected_stored {
            assert!(snapshot.contains(key), "stored key overwritten: {key:?}");
        }
        assert!(snapshot.contains(&ResidualProcess {
            pid: std::process::id(),
            reason: ResidualReason::ReaperHandoffFailed,
        }));
        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), CAPACITY + 1, "{drained:?}");
        for key in &expected_stored {
            assert!(drained.contains(key));
        }
        let after = fb.metrics();
        assert_eq!(after.current_occupied, 0, "{after:?}");
        assert!(!after.overflow_active, "{after:?}");
        assert_eq!(after.overflow_saturated_events, EXTRA as u64, "{after:?}");
        assert_eq!(after.overflow_contention_bailouts, 0, "{after:?}");
        assert_eq!(after.overflow_token_exhausted_events, 0, "{after:?}");
    }

    fn handoff_hash_bucket_for_key(key: u64) -> usize {
        ((key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> HANDOFF_DUP_HASH_SHIFT) as usize)
            & (HANDOFF_DUP_HASH_SLOTS - 1)
    }

    fn handoff_colliding_pids(reason: ResidualReason, count: usize) -> Vec<u32> {
        let tag = reason.to_tag() as u64;
        const BUCKET: usize = 0;
        let mut pids = Vec::with_capacity(count);
        let mut pid = 1_000_000u32;
        while pids.len() < count {
            let key = (tag << 32) | pid as u64;
            if handoff_hash_bucket_for_key(key) == BUCKET {
                pids.push(pid);
            }
            pid = pid.wrapping_add(1);
            assert!(pid != 0, "exhausted pid space searching for colliding keys");
        }
        pids
    }

    /// T7 all 1088 keys in the same initial 4096-bucket hash chain:
    /// - default-capacity table fills all 1088 distinct keys with zero
    ///   saturation; the 1089th same-bucket key saturates exactly once;
    /// - re-recording existing keys never adds saturation;
    /// - duplicate reclamation / full-scan double verification exercises the
    ///   full collision chain on a 65-slot table and accepts Z without losing K.
    #[test]
    fn handoff_residuals_all_1088_keys_same_hash_bucket_chain_handles_saturation_and_duplicates() {
        let reason = ResidualReason::UnreapedAfterSigkill;
        let pids = handoff_colliding_pids(reason, 66);
        let bucket = handoff_hash_bucket_for_key((reason.to_tag() as u64) << 32 | pids[0] as u64);
        for pid in &pids {
            assert_eq!(
                handoff_hash_bucket_for_key((reason.to_tag() as u64) << 32 | *pid as u64),
                bucket
            );
        }
        // Find enough colliding keys for the default 1088-capacity table:
        // reuse any tag/pid pairs in the same bucket. Scanning all tags and a
        // dense pid range gives ~4096 buckets uniformly; collect 1091 for the
        // default table when the first scan was short.
        let mut colliding: Vec<(u32, ResidualReason)> = Vec::new();
        let reasons = [
            ResidualReason::UnreapedAfterSigkill,
            ResidualReason::EchildStillAlive,
            ResidualReason::WaitpidError,
            ResidualReason::ReaperHandoffFailed,
            ResidualReason::SignalFailed,
            ResidualReason::AcquireRollbackFailed,
            ResidualReason::RuntimeCleanupFailed,
        ];
        let marker_pid = std::process::id();
        'search: for pid_delta in 0..2_000_000u32 {
            let pid = 3_000_000u32.wrapping_add(pid_delta);
            for candidate_reason in reasons {
                // Keep the real failure marker distinct from synthetic keys.
                if pid == marker_pid && candidate_reason == ResidualReason::ReaperHandoffFailed {
                    continue;
                }
                let key = ((candidate_reason.to_tag() as u64) << 32) | pid as u64;
                if handoff_hash_bucket_for_key(key) == bucket {
                    colliding.push((pid, candidate_reason));
                    if colliding.len() >= 1091 {
                        break 'search;
                    }
                }
            }
        }
        assert_eq!(colliding.len(), 1091, "must collect 1091 same-bucket keys");

        let fb = LockFreeHandoffResiduals::new();
        let mut stored = Vec::new();
        for (pid, reason) in &colliding[..1088] {
            fb.record(*pid, *reason);
            stored.push(handoff_test_item(*pid, *reason));
        }
        let full = fb.metrics();
        assert_eq!(full.current_occupied, 1088, "{full:?}");
        assert_eq!(full.overflow_entries_recorded, 1024, "{full:?}");
        assert_eq!(full.overflow_saturated_events, 0, "{full:?}");
        let (extra_pid, extra_reason) = colliding[1088];
        fb.record(extra_pid, extra_reason);
        let saturated = fb.metrics();
        assert_eq!(saturated.current_occupied, 1088, "{saturated:?}");
        assert_eq!(saturated.overflow_saturated_events, 1, "{saturated:?}");
        assert_eq!(saturated.overflow_contention_bailouts, 0, "{saturated:?}");
        assert_eq!(
            saturated.overflow_token_exhausted_events, 0,
            "{saturated:?}"
        );
        assert!(saturated.overflow_active, "{saturated:?}");
        for (pid, reason) in &colliding[..1088] {
            fb.record(*pid, *reason);
        }
        assert_eq!(fb.metrics().overflow_saturated_events, 1);
        let mut snapshot = Vec::new();
        fb.snapshot_into(&mut snapshot);
        assert_eq!(snapshot.len(), 1089, "{snapshot:?}");
        for key in &stored {
            assert!(snapshot.contains(key));
        }
        let mut drained = Vec::new();
        fb.drain_into(&mut drained);
        assert_eq!(drained.len(), 1089, "{drained:?}");
        assert_eq!(fb.metrics().current_occupied, 0);

        // Collision-chain duplicate reclamation on a 65-slot table where every
        // filler/key hashes to the same initial bucket.
        let k = handoff_test_item(pids[0], reason);
        let z = handoff_test_item(pids[65], reason);
        let fb2 = Arc::new(LockFreeHandoffResiduals::with_overflow_capacity(1));
        let temp = handoff_test_item(pids[1], reason);
        fb2.record(temp.pid, temp.reason);
        let mut fillers = Vec::new();
        for pid in &pids[2..65] {
            let item = handoff_test_item(*pid, reason);
            fb2.record(item.pid, item.reason);
            fillers.push(item);
        }
        let tag_a = 331;
        let a_p3 = fb2.arm_record_pause_for_test(
            HANDOFF_STAGE_AFTER_SKIP_FIRST_SLOT,
            Some(1),
            Some(tag_a),
        );
        let a = RecordPauseGuard::spawn_tagged(Arc::clone(&fb2), k.pid, k.reason, tag_a);
        assert!(a_p3.wait_reached(Duration::from_secs(2)));
        let drain_pause = fb2.arm_drain_pause_for_test(1);
        let drain = DrainPauseGuard::spawn(Arc::clone(&fb2));
        assert!(drain_pause.wait_reached(Duration::from_secs(2)));
        fb2.record(k.pid, k.reason);
        let a_p6 =
            fb2.arm_record_pause_for_test(HANDOFF_STAGE_BEFORE_CONFIRM, Some(1), Some(tag_a));
        a_p3.release();
        assert!(a_p6.wait_reached(Duration::from_secs(2)));
        assert_eq!(fb2.metrics().current_occupied, 65, "{:?}", fb2.metrics());

        fb2.record(z.pid, z.reason);
        let metrics2 = fb2.metrics();
        assert_eq!(metrics2.current_occupied, 65, "{metrics2:?}");
        assert_eq!(metrics2.overflow_saturated_events, 0, "{metrics2:?}");
        assert_eq!(metrics2.overflow_contention_bailouts, 0, "{metrics2:?}");
        assert_eq!(metrics2.overflow_token_exhausted_events, 0, "{metrics2:?}");
        assert!(!metrics2.overflow_active, "{metrics2:?}");
        let mut snap2 = Vec::new();
        fb2.snapshot_into(&mut snap2);
        assert_eq!(snap2.len(), 65, "{snap2:?}");
        assert!(snap2.contains(&k));
        assert!(snap2.contains(&z));
        for filler in &fillers {
            assert!(snap2.contains(filler));
        }
        a_p6.release();
        a.join();
        drain_pause.release();
        let drained2 = drain.join();
        assert_eq!(drained2.len(), 65, "{drained2:?}");
        let mut final2 = Vec::new();
        fb2.drain_into(&mut final2);
        assert_eq!(final2, vec![k.clone()], "{final2:?}");
        assert_eq!(fb2.metrics().current_occupied, 0);
    }
}
