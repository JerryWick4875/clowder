//! Server-side delegation HTTP routes, WSS `delegation_call`/event/sync handlers,
//! dual-branch validation (Branch A WSS / Branch B HTTP), R1–R4 reference
//! verification & projection, and fail-closed capability gating (S5 #100).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::Message;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use clowder_protocol::{
    CHAT_STOP_TYPE, CHAT_SUBMIT_TYPE, CatalogCapabilitiesPresence, CatalogDigestInput,
    CatalogModelMember, ChatReference, ChatStop, ChatStopAck, ChatSubmit,
    DEFAULT_SYNC_WAIT_TIMEOUT_SECS, DELEGATION_EVENT_ACK_TYPE, DELEGATION_EVENTS_DEFAULT_LIMIT,
    DELEGATION_EVENTS_MAX_LIMIT, DELEGATION_RESULT_TYPE, DELEGATION_SUBMIT_TYPE,
    DELEGATION_SYNC_REQUEST_TYPE, DELEGATION_TARGET_HANDLE_PREFIX,
    DELEGATION_TARGET_HANDLE_TTL_SECS, DELEGATION_TARGET_RESOLVED_TYPE, DelegationCall,
    DelegationCallAction, DelegationCancel, DelegationCancelAck, DelegationCancelScope,
    DelegationChatReferenceWire, DelegationEventAck, DelegationEventFrame,
    DelegationFingerprintParams, DelegationPrincipalKind, DelegationResult,
    DelegationResultDeliveryState, DelegationResultSummary, DelegationState, DelegationSubmit,
    DelegationSyncBatch, DelegationSyncCursor, DelegationSyncDone, DelegationSyncRequest,
    DelegationSyncState, DelegationTargetResolve, DelegationTargetResolved, DelegationTargetSpec,
    DelegationTargetStatus, DelegationTargetSummary, FileSessionBinding,
    MAX_DELEGATION_DIRECTORY_BYTES, MAX_DELEGATION_HTTP_BODY_BYTES, MAX_DELEGATION_LIST_TARGETS,
    MAX_DELEGATION_RESULT_FRAME_BYTES, MAX_DELEGATION_SYNC_CURSORS, MAX_DELEGATION_TASK_TEXT_BYTES,
    MAX_QUEUED_SUPPLEMENT_TEXT_BYTES, MAX_SYNC_WAIT_TIMEOUT_SECS, ResolvedTarget,
    ResolvedTargetCapabilities, ResolvedTargetStatus, ResolvedTargetToolSource,
    TargetCapabilitiesWire, canonical_delegation_references, compact_delegation_result_error,
    compact_delegation_target_resolved_error, compute_catalog_digest_bytes,
    compute_delegation_fingerprint, encode_hex_lower, is_known_tool, is_valid_canonical_directory,
    is_valid_delegation_id, is_valid_delegation_target_handle, is_valid_delegation_task_text,
    is_valid_request_key, parse_chat_references_json, sha256_bytes, validate_chat_stop_ack,
    validate_delegation_call, validate_delegation_cancel_ack, validate_delegation_event_frame,
    validate_delegation_result, validate_delegation_sync_done, validate_delegation_target_resolve,
    validate_delegation_target_resolved, validate_delegation_target_spec, validate_resolved_target,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::auth;
use crate::chat_references::{ReferenceVerifyError, verify_new_references};
use crate::db::{BearerControlAuth, DirectoryRecord, Store};
use crate::delegation_db::{
    AppendDelegationEventResult, BeginCancelError, BeginCancelParams, BeginCancelResult,
    CancelDispatchItem, CancelLiveSnapshot, CancelOperationDetail, CancelOperationStatus,
    CancelTargetSettlementInput, CancelTransportFailure, ControllerExpectation, ControllerIdentity,
    CurrentTurnKind, DelegationCancelOperationRecord, DelegationDbError, DelegationEventCursor,
    DelegationEventsQueryResult, DelegationQueuedSupplementRecord, DelegationReadNode,
    DelegationRecord, DelegationResolveLookup, EnqueueSupplementError, EnqueueSupplementParams,
    NewDelegation, StartDelegationResult, map_chat_ack_error_to_delegation_code,
};
use crate::server::{
    AppState, AuthContext, AuthMethod, ChatAttemptTracker, ChatReferenceHttp, DaemonSocketControl,
    broadcast_chat_record, classify_chat_error, error_response, has_files_scope,
    require_browser_mutation, valid_canonical_directory, validate_instance_list,
    validate_model_catalog,
};
use crate::targets::{
    CatalogPublishError, DirectoryCatalogKey, DirectoryCatalogSnapshot,
    DirectoryCatalogVerifyError, DirectoryProbeInvalidationGuard, MAX_CATALOG_MODELS_PER_SNAPSHOT,
    MAX_CATALOG_SNAPSHOT_BYTES, MAX_CATALOG_VARIANTS_PER_MODEL, TargetError, classify_target_error,
};
use crate::token::Capability;

pub const DELEGATION_HANDLE_TTL_SECS: i64 = DELEGATION_TARGET_HANDLE_TTL_SECS as i64;
pub const DELEGATION_HANDLE_TOMBSTONE_TTL_SECS: i64 = 300;
pub const DELEGATION_HANDLE_CLEANUP_INTERVAL_SECS: u64 = 5;
pub const DELEGATION_HANDLE_MAX_ACTIVE_GLOBAL: usize = 4096;
pub const DELEGATION_HANDLE_MAX_TOMBSTONE_GLOBAL: usize = 4096;
pub const DELEGATION_HANDLE_MAX_ACTIVE_PER_ACCOUNT: usize = 64;
pub const DELEGATION_HANDLE_MAX_ACTIVE_PER_PARENT: usize = 16;
pub const DELEGATION_HANDLE_MAX_RECORD_BYTES: usize = 4 * 1024;
pub const DELEGATION_HANDLE_MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
pub const DELEGATION_RESOLVE_RATE_WINDOW_SECS: i64 = 60;
pub const DELEGATION_RESOLVE_MAX_PER_ACCOUNT_PER_WINDOW: usize = 30;
pub const DELEGATION_RESOLVE_MAX_PER_PARENT_PER_WINDOW: usize = 8;
const MAX_RESOLVE_HTTP_BODY_BYTES: usize = 16_384;
pub(crate) const RESOLVE_DELEGATION_MAX_CONCURRENT_PER_CONN: usize = 4;
pub(crate) const RESOLVE_DELEGATION_MAX_PER_SEC_PER_CONN: usize = 30;
pub(crate) const RESOLVE_DELEGATION_WINDOW: Duration = Duration::from_secs(1);
/// Per-connection bounded outbound queue caps for `resolve_delegation` results (S5 #210).
/// Each serialized result frame is bounded by `MAX_DELEGATION_RESULT_FRAME_BYTES` (32 KiB).
/// Queue allows up to 8 messages and at most 128 KiB (4 max-size frames) buffered per
/// connection; exceeding either cap triggers a single coalesced `4429` close and drops
/// subsequent frames without panic or unbounded memory growth.
pub(crate) const RESOLVE_RESULT_QUEUE_MAX_MESSAGES: usize = 8;
pub(crate) const RESOLVE_RESULT_QUEUE_MAX_BYTES: usize = 4 * MAX_DELEGATION_RESULT_FRAME_BYTES;
pub(crate) const RESOLVE_QUEUE_FULL_CLOSE_CODE: u16 = 4429;
pub(crate) const RESOLVE_QUEUE_FULL_CLOSE_REASON: &str = "resolve_queue_full";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolveQueueError {
    Full,
    Closed,
}

#[derive(Debug)]
struct ResolveOutboundState {
    queued_messages: usize,
    queued_bytes: usize,
    overflow_signaled: bool,
    closed: bool,
}

/// Per-connection bounded Resolve context passed to `handle_delegation_call_with_limiter`.
#[derive(Clone, Debug)]
pub(crate) struct ResolveConnectionContext {
    pub(crate) limiter: ResolveConnectionLimiter,
    pub(crate) outbound: ResolveOutboundSender,
}

/// Bounded per-connection outbound queue sender for `resolve_delegation` results.
#[derive(Clone, Debug)]
pub(crate) struct ResolveOutboundSender {
    tx: mpsc::Sender<(Message, usize)>,
    control: mpsc::UnboundedSender<DaemonSocketControl>,
    state: Arc<Mutex<ResolveOutboundState>>,
    max_messages: usize,
    max_bytes: usize,
}

/// Bounded per-connection outbound queue receiver drained by `run_daemon_connection`.
pub(crate) struct ResolveOutboundReceiver {
    rx: mpsc::Receiver<(Message, usize)>,
    state: Arc<Mutex<ResolveOutboundState>>,
}

pub(crate) fn resolve_outbound_channel(
    control: mpsc::UnboundedSender<DaemonSocketControl>,
) -> (ResolveOutboundSender, ResolveOutboundReceiver) {
    resolve_outbound_channel_with_limits(
        control,
        RESOLVE_RESULT_QUEUE_MAX_MESSAGES,
        RESOLVE_RESULT_QUEUE_MAX_BYTES,
    )
}

fn resolve_outbound_channel_with_limits(
    control: mpsc::UnboundedSender<DaemonSocketControl>,
    max_messages: usize,
    max_bytes: usize,
) -> (ResolveOutboundSender, ResolveOutboundReceiver) {
    let (tx, rx) = mpsc::channel(max_messages.max(1));
    let state = Arc::new(Mutex::new(ResolveOutboundState {
        queued_messages: 0,
        queued_bytes: 0,
        overflow_signaled: false,
        closed: false,
    }));
    (
        ResolveOutboundSender {
            tx,
            control,
            state: Arc::clone(&state),
            max_messages,
            max_bytes,
        },
        ResolveOutboundReceiver { rx, state },
    )
}

impl ResolveOutboundSender {
    pub(crate) fn try_send_text(&self, serialized: String) -> Result<(), ResolveQueueError> {
        let frame_bytes = serialized.len();
        let mut signal_overflow = false;
        let result = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if st.closed || st.overflow_signaled {
                Err(ResolveQueueError::Closed)
            } else if st.queued_messages + 1 > self.max_messages
                || st.queued_bytes.saturating_add(frame_bytes) > self.max_bytes
            {
                st.overflow_signaled = true;
                st.closed = true;
                signal_overflow = true;
                Err(ResolveQueueError::Full)
            } else {
                match self
                    .tx
                    .try_send((Message::Text(serialized.into()), frame_bytes))
                {
                    Ok(()) => {
                        st.queued_messages += 1;
                        st.queued_bytes += frame_bytes;
                        Ok(())
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        st.overflow_signaled = true;
                        st.closed = true;
                        signal_overflow = true;
                        Err(ResolveQueueError::Full)
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        st.closed = true;
                        Err(ResolveQueueError::Closed)
                    }
                }
            }
        };
        if signal_overflow {
            let _ = self.control.send(DaemonSocketControl::Close {
                code: RESOLVE_QUEUE_FULL_CLOSE_CODE,
                reason: RESOLVE_QUEUE_FULL_CLOSE_REASON,
            });
        }
        result
    }

    pub(crate) fn is_closed(&self) -> bool {
        let st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.closed || st.overflow_signaled
    }

    #[cfg(test)]
    pub(crate) fn queued_messages(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .queued_messages
    }

    #[cfg(test)]
    pub(crate) fn queued_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .queued_bytes
    }

    #[cfg(test)]
    pub(crate) fn is_overflowed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .overflow_signaled
    }
}

impl ResolveOutboundReceiver {
    pub(crate) async fn recv(&mut self) -> Option<Message> {
        let (msg, bytes) = self.rx.recv().await?;
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.queued_messages = st.queued_messages.saturating_sub(1);
        st.queued_bytes = st.queued_bytes.saturating_sub(bytes);
        Some(msg)
    }

    pub(crate) fn is_overflowed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .overflow_signaled
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&mut self) -> Result<Message, mpsc::error::TryRecvError> {
        let (msg, bytes) = self.rx.try_recv()?;
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.queued_messages = st.queued_messages.saturating_sub(1);
        st.queued_bytes = st.queued_bytes.saturating_sub(bytes);
        Ok(msg)
    }
}

impl Drop for ResolveOutboundReceiver {
    fn drop(&mut self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.closed = true;
        st.queued_messages = 0;
        st.queued_bytes = 0;
    }
}

#[derive(Debug)]
struct ResolveLimiterInner {
    in_flight: usize,
    timestamps: VecDeque<std::time::Instant>,
    closed: bool,
    #[cfg(test)]
    pause_hook: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    #[cfg(test)]
    before_send_hook: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

/// Per-WSS-connection concurrency & rate budget for `resolve_delegation`
/// (max 4 concurrent, max 30 per 1-second sliding window). Never shared across
/// connections or generations; cleared when the WSS reader exits.
#[derive(Clone)]
pub(crate) struct ResolveConnectionLimiter {
    inner: Arc<Mutex<ResolveLimiterInner>>,
    #[cfg(test)]
    clock: Option<Arc<dyn Fn() -> std::time::Instant + Send + Sync>>,
}

impl std::fmt::Debug for ResolveConnectionLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolveConnectionLimiter").finish()
    }
}

pub(crate) struct ResolvePermit {
    limiter: ResolveConnectionLimiter,
}

impl Drop for ResolvePermit {
    fn drop(&mut self) {
        let mut inner = self
            .limiter
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.in_flight = inner.in_flight.saturating_sub(1);
    }
}

/// RAII guard owned by a single WSS connection reader; clears window state and
/// closes the limiter on disconnect or reader abort so budgets are never reused
/// across generations.
pub(crate) struct ResolveLimiterConnectionGuard {
    limiter: ResolveConnectionLimiter,
}

impl ResolveLimiterConnectionGuard {
    pub(crate) fn new() -> Self {
        Self {
            limiter: ResolveConnectionLimiter::new(),
        }
    }

    pub(crate) fn limiter(&self) -> ResolveConnectionLimiter {
        self.limiter.clone()
    }
}

impl Drop for ResolveLimiterConnectionGuard {
    fn drop(&mut self) {
        self.limiter.close_and_clear();
    }
}

impl ResolveConnectionLimiter {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ResolveLimiterInner {
                in_flight: 0,
                timestamps: VecDeque::new(),
                closed: false,
                #[cfg(test)]
                pause_hook: None,
                #[cfg(test)]
                before_send_hook: None,
            })),
            #[cfg(test)]
            clock: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_clock(clock: Arc<dyn Fn() -> std::time::Instant + Send + Sync>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ResolveLimiterInner {
                in_flight: 0,
                timestamps: VecDeque::new(),
                closed: false,
                pause_hook: None,
                before_send_hook: None,
            })),
            clock: Some(clock),
        }
    }

    fn now(&self) -> std::time::Instant {
        #[cfg(test)]
        if let Some(clock) = self.clock.as_ref() {
            return clock();
        }
        std::time::Instant::now()
    }

    pub(crate) fn try_acquire(&self) -> Option<ResolvePermit> {
        let now = self.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.closed {
            return None;
        }
        while inner
            .timestamps
            .front()
            .is_some_and(|ts| now.saturating_duration_since(*ts) >= RESOLVE_DELEGATION_WINDOW)
        {
            inner.timestamps.pop_front();
        }
        if inner.in_flight >= RESOLVE_DELEGATION_MAX_CONCURRENT_PER_CONN
            || inner.timestamps.len() >= RESOLVE_DELEGATION_MAX_PER_SEC_PER_CONN
        {
            return None;
        }
        inner.in_flight += 1;
        inner.timestamps.push_back(now);
        Some(ResolvePermit {
            limiter: self.clone(),
        })
    }

    pub(crate) fn close_and_clear(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.closed = true;
        inner.timestamps.clear();
    }

    #[cfg(test)]
    pub(crate) fn install_pause_hook(
        &self,
    ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.pause_hook = Some((Arc::clone(&entered), Arc::clone(&release)));
        (entered, release)
    }

    #[cfg(test)]
    pub(crate) fn clear_pause_hook(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.pause_hook = None;
    }

    #[cfg(test)]
    async fn maybe_pause_for_test(&self) {
        let hook = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.pause_hook.clone()
        };
        if let Some((entered, release)) = hook {
            entered.notify_one();
            release.notified().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn install_before_send_hook(
        &self,
    ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.before_send_hook = Some((Arc::clone(&entered), Arc::clone(&release)));
        (entered, release)
    }

    #[cfg(test)]
    pub(crate) fn clear_before_send_hook(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.before_send_hook = None;
    }

    #[cfg(test)]
    async fn maybe_pause_before_send_for_test(&self) {
        let hook = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.before_send_hook.clone()
        };
        if let Some((entered, release)) = hook {
            entered.notify_one();
            release.notified().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .in_flight
    }

    #[cfg(test)]
    pub(crate) fn window_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .timestamps
            .len()
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed
    }
}

fn resolve_digest_prefix(value: &str) -> String {
    let hex = encode_hex_lower(&sha256_bytes(value.as_bytes()));
    hex[..12].to_owned()
}

fn resolve_latency_bucket(elapsed: Duration) -> &'static str {
    let ms = elapsed.as_millis();
    if ms < 1 {
        "lt_1ms"
    } else if ms < 5 {
        "1_5ms"
    } else if ms < 25 {
        "5_25ms"
    } else if ms < 100 {
        "25_100ms"
    } else {
        "ge_100ms"
    }
}

fn log_resolve_audit(
    call_id: &str,
    parent_session_id: &str,
    generation: u64,
    outcome: &'static str,
    elapsed: Duration,
) {
    let call_digest = resolve_digest_prefix(call_id);
    let parent_digest = resolve_digest_prefix(parent_session_id);
    let latency_bucket = resolve_latency_bucket(elapsed);
    tracing::info!(
        call_digest = %call_digest,
        parent_digest = %parent_digest,
        generation,
        outcome,
        latency_bucket,
        "delegation resolve_delegation completed"
    );
}

/// Caller binding verified on every handle peek and redemption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandleCallerBinding<'a> {
    pub(crate) account_id: i64,
    pub(crate) caller_kind: DelegationPrincipalKind,
    pub(crate) caller_id: &'a str,
    pub(crate) parent_session_id: &'a str,
    pub(crate) parent_environment_id: Option<&'a str>,
    pub(crate) outer_delegation_id: Option<&'a str>,
    pub(crate) outer_controller_epoch: Option<i64>,
}

/// Fixed/strongly-bounded handle record stored strictly in Server process memory
/// keyed by `SHA-256(handle)`. Never stores plaintext handle, raw JSON, models,
/// variants arrays, `TargetCapabilityProjection`, or upstream errors.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub(crate) struct HandleRecord {
    pub(crate) account_id: i64,
    pub(crate) caller_kind: DelegationPrincipalKind,
    pub(crate) caller_id: String,
    pub(crate) parent_session_id: String,
    pub(crate) parent_environment_id: Option<String>,
    pub(crate) outer_delegation_id: Option<String>,
    pub(crate) outer_controller_epoch: Option<i64>,
    pub(crate) environment_id: String,
    pub(crate) instance_id: String,
    pub(crate) system_account: String,
    pub(crate) directory: String,
    pub(crate) canonical_directory: String,
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    pub(crate) variant: String,
    pub(crate) tool: String,
    pub(crate) capabilities: ResolvedTargetCapabilities,
    pub(crate) tool_source: ResolvedTargetToolSource,
    pub(crate) connection_generation: u64,
    pub(crate) catalog_revision: u64,
    pub(crate) catalog_digest: [u8; 32],
    pub(crate) issued_at: i64,
    pub(crate) expires_at: i64,
    pub(crate) used_at: Option<i64>,
    pub(crate) redeeming_at: Option<i64>,
    /// Audit/diagnostic base hash of the bound target fields; create-time
    /// idempotency always recomputes the full R1 11-input fingerprint.
    pub(crate) fingerprint_base: [u8; 32],
}

impl std::fmt::Debug for HandleRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandleRecord")
            .field("account_id", &self.account_id)
            .field("caller_kind", &self.caller_kind)
            .field("parent_session_id", &self.parent_session_id)
            .field("environment_id", &self.environment_id)
            .field("instance_id", &self.instance_id)
            .field("connection_generation", &self.connection_generation)
            .field("catalog_revision", &self.catalog_revision)
            .field("issued_at", &self.issued_at)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl HandleRecord {
    pub(crate) fn compute_fingerprint_base(
        parent_session_id: &str,
        target: &DelegationTargetSpec,
        canonical_directory: &str,
    ) -> [u8; 32] {
        let mut buf = Vec::with_capacity(256);
        for part in [
            parent_session_id,
            &target.environment_id,
            &target.instance_id,
            &target.system_account,
            &target.directory,
            canonical_directory,
            &target.provider_id,
            &target.model_id,
            &target.variant,
        ] {
            buf.extend_from_slice(&(part.len() as u32).to_le_bytes());
            buf.extend_from_slice(part.as_bytes());
        }
        sha256_bytes(&buf)
    }

    pub(crate) fn target_spec(&self) -> DelegationTargetSpec {
        DelegationTargetSpec {
            environment_id: self.environment_id.clone(),
            instance_id: self.instance_id.clone(),
            system_account: self.system_account.clone(),
            directory: self.directory.clone(),
            provider_id: self.provider_id.clone(),
            model_id: self.model_id.clone(),
            variant: self.variant.clone(),
        }
    }

    pub(crate) fn serialized_utf8_bytes(&self) -> Result<usize, HandleStoreError> {
        serde_json::to_vec(self)
            .map(|bytes| bytes.len())
            .map_err(|_| HandleStoreError::LimitExceeded {
                retry_after_secs: 60,
            })
    }
}

/// Live ownership token held exclusively by an in-flight `HandleRedemptionGuard`.
/// Its `Weak` counterpart stored in `ActiveHandleState::Redeeming` lets poison
/// recovery distinguish an actively owned redemption (which MUST stay `Redeeming`)
/// from a genuinely orphaned entry whose owner unwound/dropped without settling.
#[derive(Debug)]
pub(crate) struct RedemptionLease {
    committed: std::sync::atomic::AtomicBool,
}

impl RedemptionLease {
    fn new() -> Self {
        Self {
            committed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn mark_committed(&self) {
        self.committed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn is_committed(&self) -> bool {
        self.committed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[derive(Debug, Clone)]
enum ActiveHandleState {
    Active,
    Redeeming {
        token: u64,
        lease: Weak<RedemptionLease>,
    },
}

#[derive(Debug, Clone)]
struct ActiveHandleEntry {
    record: HandleRecord,
    state: ActiveHandleState,
    record_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TombstoneReason {
    Expired,
    Used,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HandleTombstone {
    reason: TombstoneReason,
    purge_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HandleStoreError {
    NotFound,
    BindingMismatch,
    StaleControllerEpoch,
    Expired,
    Used,
    Redeeming,
    LimitExceeded { retry_after_secs: u64 },
}

impl HandleStoreError {
    pub(crate) fn http_response(self) -> Response {
        match self {
            Self::NotFound => error_response(StatusCode::NOT_FOUND, "not_found"),
            Self::BindingMismatch => error_response(StatusCode::CONFLICT, "binding_mismatch"),
            Self::StaleControllerEpoch => {
                error_response(StatusCode::CONFLICT, "stale_controller_epoch")
            }
            Self::Expired => error_response(StatusCode::CONFLICT, "target_handle_expired"),
            Self::Used => error_response(StatusCode::CONFLICT, "target_handle_used"),
            Self::Redeeming => error_response(StatusCode::CONFLICT, "target_handle_redeeming"),
            Self::LimitExceeded { retry_after_secs } => delegation_rate_limited(retry_after_secs),
        }
    }

    pub(crate) fn wss_code(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::BindingMismatch => "binding_mismatch",
            Self::StaleControllerEpoch => "stale_controller_epoch",
            Self::Expired => "target_handle_expired",
            Self::Used => "target_handle_used",
            Self::Redeeming => "target_handle_redeeming",
            Self::LimitExceeded { .. } => "limit_exceeded",
        }
    }
}

pub(crate) fn delegation_rate_limited(retry_after_secs: u64) -> Response {
    let mut response = error_response(StatusCode::TOO_MANY_REQUESTS, "limit_exceeded");
    if let Ok(value) = HeaderValue::from_str(&retry_after_secs.max(1).to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn generate_target_handle_plaintext() -> String {
    use base64::Engine as _;
    use rand::RngCore as _;
    let mut raw = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let handle = format!("{DELEGATION_TARGET_HANDLE_PREFIX}{encoded}");
    debug_assert!(is_valid_delegation_target_handle(&handle));
    handle
}

/// Process-local in-memory handle store and shared rate ledger (v0.5 §4, §6.2).
/// All methods accept an explicit `now: i64` Unix timestamp so tests remain
/// deterministic without sleeping.
///
/// Threat model for lookup: handles are 256-bit OS CSPRNG secrets hashed with
/// SHA-256 before `HashMap<[u8; 32], _>` lookup, eliminating byte-by-byte
/// plaintext prefix timing oracles.
pub(crate) struct DelegationHandleStore {
    active: HashMap<[u8; 32], ActiveHandleEntry>,
    tombstones: HashMap<[u8; 32], HandleTombstone>,
    account_active: HashMap<i64, usize>,
    parent_active: HashMap<(i64, String), usize>,
    total_active_bytes: usize,
    max_total_bytes: usize,
    next_redeem_token: u64,
    poison_recoveries: usize,
    /// Minimum valid `controller_epoch` and update timestamp per outer
    /// delegation id after takeover (bounded by TTL + tombstone window cleanup).
    outer_epoch_min: HashMap<String, (i64, i64)>,
    /// Shared rate ledger across HTTP resolve, HTTP target/handle create,
    /// WSS resolve, and WSS target/handle create.
    account_attempts: HashMap<i64, VecDeque<i64>>,
    parent_attempts: HashMap<(i64, String), VecDeque<i64>>,
}

impl DelegationHandleStore {
    pub(crate) fn new() -> Self {
        Self::with_max_total_bytes(DELEGATION_HANDLE_MAX_TOTAL_BYTES)
    }

    pub(crate) fn with_max_total_bytes(max_total_bytes: usize) -> Self {
        Self {
            active: HashMap::new(),
            tombstones: HashMap::new(),
            account_active: HashMap::new(),
            parent_active: HashMap::new(),
            total_active_bytes: 0,
            max_total_bytes,
            next_redeem_token: 1,
            poison_recoveries: 0,
            outer_epoch_min: HashMap::new(),
            account_attempts: HashMap::new(),
            parent_attempts: HashMap::new(),
        }
    }

    /// Remove expired tombstones (`now >= purge_at`) and transition expired
    /// non-redeeming active handles (`now >= expires_at`) to expired tombstones
    /// while respecting the 4096 tombstone cap (never evicting unexpired active
    /// handles or unexpired tombstones).
    pub(crate) fn cleanup(&mut self, now: i64) {
        self.tombstones.retain(|_, tomb| now < tomb.purge_at);

        let expired_hashes: Vec<[u8; 32]> = self
            .active
            .iter()
            .filter(|(_, entry)| {
                matches!(entry.state, ActiveHandleState::Active) && now >= entry.record.expires_at
            })
            .map(|(hash, _)| *hash)
            .collect();

        for hash in expired_hashes {
            let Some(entry) = self.active.get(&hash) else {
                continue;
            };
            let purge_at = entry
                .record
                .expires_at
                .saturating_add(DELEGATION_HANDLE_TOMBSTONE_TTL_SECS);
            if now >= purge_at {
                // Past both expiry and the 300s tombstone retention window.
                if let Some(removed) = self.remove_active_entry(&hash) {
                    let _ = removed;
                }
                continue;
            }
            if self.tombstones.len() < DELEGATION_HANDLE_MAX_TOMBSTONE_GLOBAL
                && let Some(_removed) = self.remove_active_entry(&hash)
            {
                self.tombstones.insert(
                    hash,
                    HandleTombstone {
                        reason: TombstoneReason::Expired,
                        purge_at,
                    },
                );
            }
        }

        // Prune expired rate-limit windows so the ledger stays bounded.
        let cutoff = now.saturating_sub(DELEGATION_RESOLVE_RATE_WINDOW_SECS);
        self.account_attempts.retain(|_, queue| {
            while queue.front().is_some_and(|&ts| ts <= cutoff) {
                queue.pop_front();
            }
            !queue.is_empty()
        });
        self.parent_attempts.retain(|_, queue| {
            while queue.front().is_some_and(|&ts| ts <= cutoff) {
                queue.pop_front();
            }
            !queue.is_empty()
        });

        // Prune old outer_epoch_min entries once past the full handle + tombstone
        // retention window and no active handle still references that outer delegation.
        let epoch_retention =
            DELEGATION_HANDLE_TTL_SECS.saturating_add(DELEGATION_HANDLE_TOMBSTONE_TTL_SECS);
        let active_outer_ids: HashSet<&str> = self
            .active
            .values()
            .filter_map(|entry| entry.record.outer_delegation_id.as_deref())
            .collect();
        self.outer_epoch_min.retain(|outer_id, (_, updated_at)| {
            now < updated_at.saturating_add(epoch_retention)
                || active_outer_ids.contains(outer_id.as_str())
        });
    }

    /// Recover genuinely orphaned `Redeeming` entries after a mutex poison:
    /// - Entries whose `RedemptionLease` is still alive (`lease.upgrade().is_some()`)
    ///   belong to an in-flight `HandleRedemptionGuard` and MUST remain `Redeeming`
    ///   so concurrent callers still receive `409 target_handle_redeeming` and
    ///   post-commit handles still transition to `Used`.
    /// - Entries whose `RedemptionLease` has already dropped (`lease.upgrade().is_none()`)
    ///   are panic orphans and are restored to `Active` (or `Expired` tombstone).
    pub(crate) fn recover_after_poison(&mut self, now: i64) {
        self.poison_recoveries = self.poison_recoveries.saturating_add(1);
        let orphaned_redeeming: Vec<([u8; 32], u64)> = self
            .active
            .iter()
            .filter_map(|(hash, entry)| match &entry.state {
                ActiveHandleState::Redeeming { token, lease, .. } if lease.upgrade().is_none() => {
                    Some((*hash, *token))
                }
                _ => None,
            })
            .collect();
        for (hash, token) in orphaned_redeeming {
            self.abort_redeem_restore(hash, token, now);
        }
        self.cleanup(now);
    }

    fn remove_active_entry(&mut self, hash: &[u8; 32]) -> Option<ActiveHandleEntry> {
        let entry = self.active.remove(hash)?;
        self.total_active_bytes = self.total_active_bytes.saturating_sub(entry.record_bytes);
        if let Some(count) = self.account_active.get_mut(&entry.record.account_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.account_active.remove(&entry.record.account_id);
            }
        }
        let parent_key = (
            entry.record.account_id,
            entry.record.parent_session_id.clone(),
        );
        if let Some(count) = self.parent_active.get_mut(&parent_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.parent_active.remove(&parent_key);
            }
        }
        Some(entry)
    }

    fn earliest_retry_after(&self, now: i64, account_id: i64, parent_session_id: &str) -> u64 {
        let mut earliest: Option<i64> = None;
        for tomb in self.tombstones.values() {
            if tomb.purge_at > now {
                earliest = Some(earliest.map_or(tomb.purge_at, |cur| cur.min(tomb.purge_at)));
            }
        }
        for entry in self.active.values() {
            if (entry.record.account_id == account_id
                || entry.record.parent_session_id == parent_session_id)
                && entry.record.expires_at > now
            {
                earliest = Some(earliest.map_or(entry.record.expires_at, |cur| {
                    cur.min(entry.record.expires_at)
                }));
            }
        }
        earliest
            .map(|ts| ts.saturating_sub(now).max(1) as u64)
            .unwrap_or(1)
    }

    /// Record and check an attempt against the shared account (30/60s) and
    /// parent (8/60s) rate ledger. Returns `Err(retry_after_secs)` when limited.
    pub(crate) fn check_and_record_rate(
        &mut self,
        account_id: i64,
        parent_session_id: &str,
        now: i64,
    ) -> Result<(), u64> {
        self.cleanup(now);
        let cutoff = now.saturating_sub(DELEGATION_RESOLVE_RATE_WINDOW_SECS);
        let parent_key = (account_id, parent_session_id.to_owned());

        let account_wait = self.account_attempts.get(&account_id).and_then(|queue| {
            if queue.len() >= DELEGATION_RESOLVE_MAX_PER_ACCOUNT_PER_WINDOW {
                queue.front().map(|&oldest| {
                    oldest
                        .saturating_add(DELEGATION_RESOLVE_RATE_WINDOW_SECS)
                        .saturating_sub(now)
                        .max(1) as u64
                })
            } else {
                None
            }
        });
        let parent_wait = self.parent_attempts.get(&parent_key).and_then(|queue| {
            if queue.len() >= DELEGATION_RESOLVE_MAX_PER_PARENT_PER_WINDOW {
                queue.front().map(|&oldest| {
                    oldest
                        .saturating_add(DELEGATION_RESOLVE_RATE_WINDOW_SECS)
                        .saturating_sub(now)
                        .max(1) as u64
                })
            } else {
                None
            }
        });

        if let Some(wait) = match (account_wait, parent_wait) {
            (Some(a), Some(p)) => Some(a.max(p)),
            (Some(a), None) => Some(a),
            (None, Some(p)) => Some(p),
            (None, None) => None,
        } {
            return Err(wait.max(1));
        }

        let acc_q = self.account_attempts.entry(account_id).or_default();
        while acc_q.front().is_some_and(|&ts| ts <= cutoff) {
            acc_q.pop_front();
        }
        acc_q.push_back(now);

        let par_q = self.parent_attempts.entry(parent_key).or_default();
        while par_q.front().is_some_and(|&ts| ts <= cutoff) {
            par_q.pop_front();
        }
        par_q.push_back(now);
        Ok(())
    }

    pub(crate) fn record_outer_epoch(
        &mut self,
        outer_delegation_id: &str,
        new_epoch: i64,
        now: i64,
    ) {
        self.outer_epoch_min
            .entry(outer_delegation_id.to_owned())
            .and_modify(|(cur, updated_at)| {
                *cur = (*cur).max(new_epoch);
                *updated_at = (*updated_at).max(now);
            })
            .or_insert((new_epoch, now));
    }

    /// Insert a newly resolved `HandleRecord`, enforcing the 4 KiB single-record
    /// cap, global active/tombstone 4096 caps, per-account 64 active, per-parent
    /// 16 active, and 16 MiB total active byte budget.
    pub(crate) fn insert_record(
        &mut self,
        record: HandleRecord,
        now: i64,
    ) -> Result<(String, i64), HandleStoreError> {
        // Strict single-record 4 KiB UTF-8 byte cap: never bypassed by cleanup or truncation.
        let record_bytes = record.serialized_utf8_bytes()?;
        if record_bytes > DELEGATION_HANDLE_MAX_RECORD_BYTES {
            return Err(HandleStoreError::LimitExceeded {
                retry_after_secs: 60,
            });
        }

        self.cleanup(now);

        if self.tombstones.len() >= DELEGATION_HANDLE_MAX_TOMBSTONE_GLOBAL {
            let retry_after_secs =
                self.earliest_retry_after(now, record.account_id, &record.parent_session_id);
            return Err(HandleStoreError::LimitExceeded { retry_after_secs });
        }
        if self.active.len() >= DELEGATION_HANDLE_MAX_ACTIVE_GLOBAL {
            let retry_after_secs =
                self.earliest_retry_after(now, record.account_id, &record.parent_session_id);
            return Err(HandleStoreError::LimitExceeded { retry_after_secs });
        }
        let account_count = self
            .account_active
            .get(&record.account_id)
            .copied()
            .unwrap_or(0);
        if account_count >= DELEGATION_HANDLE_MAX_ACTIVE_PER_ACCOUNT {
            let retry_after_secs =
                self.earliest_retry_after(now, record.account_id, &record.parent_session_id);
            return Err(HandleStoreError::LimitExceeded { retry_after_secs });
        }
        let parent_key = (record.account_id, record.parent_session_id.clone());
        let parent_count = self.parent_active.get(&parent_key).copied().unwrap_or(0);
        if parent_count >= DELEGATION_HANDLE_MAX_ACTIVE_PER_PARENT {
            let retry_after_secs =
                self.earliest_retry_after(now, record.account_id, &record.parent_session_id);
            return Err(HandleStoreError::LimitExceeded { retry_after_secs });
        }
        if self.total_active_bytes.saturating_add(record_bytes) > self.max_total_bytes {
            let retry_after_secs =
                self.earliest_retry_after(now, record.account_id, &record.parent_session_id);
            return Err(HandleStoreError::LimitExceeded { retry_after_secs });
        }

        let handle = generate_target_handle_plaintext();
        let hash = sha256_bytes(handle.as_bytes());
        let expires_at = record.expires_at;
        self.total_active_bytes = self.total_active_bytes.saturating_add(record_bytes);
        *self.account_active.entry(record.account_id).or_insert(0) += 1;
        *self.parent_active.entry(parent_key).or_insert(0) += 1;
        self.active.insert(
            hash,
            ActiveHandleEntry {
                record,
                state: ActiveHandleState::Active,
                record_bytes,
            },
        );
        Ok((handle, expires_at))
    }

    fn validate_entry_for_caller(
        &self,
        entry: &ActiveHandleEntry,
        caller: &HandleCallerBinding<'_>,
        now: i64,
    ) -> Result<(), HandleStoreError> {
        let rec = &entry.record;
        if rec.account_id != caller.account_id
            || rec.caller_kind != caller.caller_kind
            || rec.caller_id != caller.caller_id
            || rec.parent_session_id != caller.parent_session_id
            || rec.parent_environment_id.as_deref() != caller.parent_environment_id
        {
            return Err(HandleStoreError::BindingMismatch);
        }
        if rec.outer_delegation_id.as_deref() != caller.outer_delegation_id {
            return Err(HandleStoreError::StaleControllerEpoch);
        }
        if let (Some(outer_id), Some(handle_epoch)) = (
            rec.outer_delegation_id.as_deref(),
            rec.outer_controller_epoch,
        ) {
            if caller.outer_controller_epoch != Some(handle_epoch) {
                return Err(HandleStoreError::StaleControllerEpoch);
            }
            if self
                .outer_epoch_min
                .get(outer_id)
                .is_some_and(|&(min_epoch, _)| handle_epoch < min_epoch)
            {
                return Err(HandleStoreError::StaleControllerEpoch);
            }
        } else if rec.outer_controller_epoch.is_some() || caller.outer_controller_epoch.is_some() {
            return Err(HandleStoreError::StaleControllerEpoch);
        }
        if now >= rec.expires_at {
            return Err(HandleStoreError::Expired);
        }
        match entry.state {
            ActiveHandleState::Active => Ok(()),
            ActiveHandleState::Redeeming { .. } => Err(HandleStoreError::Redeeming),
        }
    }

    /// Inspect an active handle without transitioning it to `redeeming` (used
    /// for R4 idempotency pre-check so an unused handle stays active on hit or
    /// conflict).
    pub(crate) fn peek_for_idempotency(
        &mut self,
        handle: &str,
        caller: &HandleCallerBinding<'_>,
        now: i64,
    ) -> Result<HandleRecord, HandleStoreError> {
        self.cleanup(now);
        let hash = sha256_bytes(handle.as_bytes());
        if let Some(tomb) = self.tombstones.get(&hash) {
            return Err(match tomb.reason {
                TombstoneReason::Expired => HandleStoreError::Expired,
                TombstoneReason::Used => HandleStoreError::Used,
            });
        }
        let Some(entry) = self.active.get(&hash) else {
            return Err(HandleStoreError::NotFound);
        };
        self.validate_entry_for_caller(entry, caller, now)?;
        Ok(entry.record.clone())
    }

    /// Step 1 of §6.3 handle redemption: validate binding/epoch/expiry and
    /// atomically mark `active` -> `redeeming` with a live `RedemptionLease`.
    /// Caller must release the handle mutex immediately after this returns.
    pub(crate) fn begin_redeem(
        &mut self,
        handle: &str,
        caller: &HandleCallerBinding<'_>,
        now: i64,
    ) -> Result<([u8; 32], u64, HandleRecord, Arc<RedemptionLease>), HandleStoreError> {
        self.cleanup(now);
        let hash = sha256_bytes(handle.as_bytes());
        if let Some(tomb) = self.tombstones.get(&hash) {
            return Err(match tomb.reason {
                TombstoneReason::Expired => HandleStoreError::Expired,
                TombstoneReason::Used => HandleStoreError::Used,
            });
        }
        let Some(entry) = self.active.get(&hash) else {
            return Err(HandleStoreError::NotFound);
        };
        self.validate_entry_for_caller(entry, caller, now)?;
        let token = self.next_redeem_token;
        self.next_redeem_token = self.next_redeem_token.saturating_add(1).max(1);
        let lease = Arc::new(RedemptionLease::new());
        let entry = self.active.get_mut(&hash).expect("checked above");
        entry.state = ActiveHandleState::Redeeming {
            token,
            lease: Arc::downgrade(&lease),
        };
        entry.record.redeeming_at = Some(now);
        Ok((hash, token, entry.record.clone(), lease))
    }

    /// Step 5 (success branch) of §6.3: after SQLite commits, permanently
    /// transition `redeeming` -> `used` tombstone. Never reverts to `active`.
    pub(crate) fn commit_redeem_used(&mut self, hash: [u8; 32], token: u64, now: i64) {
        self.cleanup(now);
        let matches_token = self.active.get(&hash).is_some_and(|entry| {
            matches!(
                entry.state,
                ActiveHandleState::Redeeming { token: cur, .. } if cur == token
            )
        });
        if matches_token && let Some(mut entry) = self.remove_active_entry(&hash) {
            entry.record.used_at = Some(now);
            let purge_at = now.saturating_add(DELEGATION_HANDLE_TOMBSTONE_TTL_SECS);
            if self.tombstones.len() < DELEGATION_HANDLE_MAX_TOMBSTONE_GLOBAL {
                self.tombstones.insert(
                    hash,
                    HandleTombstone {
                        reason: TombstoneReason::Used,
                        purge_at,
                    },
                );
            }
        }
    }

    /// Step 5 (failure/cancel/panic before SQLite commit) of §6.3: restore
    /// `redeeming` back to `active`, or transition to `expired` tombstone if
    /// `now >= expires_at`.
    pub(crate) fn abort_redeem_restore(&mut self, hash: [u8; 32], token: u64, now: i64) {
        self.cleanup(now);
        let expired_at = self
            .active
            .get(&hash)
            .filter(|entry| {
                matches!(
                    entry.state,
                    ActiveHandleState::Redeeming { token: cur, .. } if cur == token
                )
            })
            .and_then(|entry| (now >= entry.record.expires_at).then_some(entry.record.expires_at));
        if let Some(expires_at) = expired_at {
            let purge_at = expires_at.saturating_add(DELEGATION_HANDLE_TOMBSTONE_TTL_SECS);
            if now >= purge_at {
                let _ = self.remove_active_entry(&hash);
            } else if self.tombstones.len() < DELEGATION_HANDLE_MAX_TOMBSTONE_GLOBAL {
                let _ = self.remove_active_entry(&hash);
                self.tombstones.insert(
                    hash,
                    HandleTombstone {
                        reason: TombstoneReason::Expired,
                        purge_at,
                    },
                );
            } else if let Some(entry) = self.active.get_mut(&hash)
                && matches!(
                    entry.state,
                    ActiveHandleState::Redeeming { token: cur, .. } if cur == token
                )
            {
                entry.state = ActiveHandleState::Active;
                entry.record.redeeming_at = None;
            }
        } else if let Some(entry) = self.active.get_mut(&hash)
            && matches!(
                entry.state,
                ActiveHandleState::Redeeming { token: cur, .. } if cur == token
            )
        {
            entry.state = ActiveHandleState::Active;
            entry.record.redeeming_at = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn poison_recoveries(&self) -> usize {
        self.poison_recoveries
    }

    #[cfg(test)]
    pub(crate) fn outer_epoch_min_for_test(&self, outer_delegation_id: &str) -> Option<i64> {
        self.outer_epoch_min
            .get(outer_delegation_id)
            .map(|&(epoch, _)| epoch)
    }

    #[cfg(test)]
    pub(crate) fn active_len(&self) -> usize {
        self.active.len()
    }

    #[cfg(test)]
    pub(crate) fn tombstone_len(&self) -> usize {
        self.tombstones.len()
    }

    #[cfg(test)]
    pub(crate) fn total_active_bytes(&self) -> usize {
        self.total_active_bytes
    }

    #[cfg(test)]
    pub(crate) fn is_handle_active(&self, handle: &str) -> bool {
        let hash = sha256_bytes(handle.as_bytes());
        self.active
            .get(&hash)
            .is_some_and(|e| matches!(e.state, ActiveHandleState::Active))
    }

    #[cfg(test)]
    pub(crate) fn is_handle_redeeming(&self, handle: &str) -> bool {
        let hash = sha256_bytes(handle.as_bytes());
        self.active
            .get(&hash)
            .is_some_and(|e| matches!(e.state, ActiveHandleState::Redeeming { .. }))
    }

    #[cfg(test)]
    pub(crate) fn is_handle_used_tombstone(&self, handle: &str) -> bool {
        let hash = sha256_bytes(handle.as_bytes());
        self.tombstones
            .get(&hash)
            .is_some_and(|t| t.reason == TombstoneReason::Used)
    }
}

/// Thread-safe handle manager stored in `AppState` with an injectable clock
/// and automatic mutex-poison recovery.
pub struct DelegationHandleManager {
    store: Arc<Mutex<DelegationHandleStore>>,
    clock: Arc<Mutex<Arc<dyn Fn() -> i64 + Send + Sync>>>,
}

impl Default for DelegationHandleManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DelegationHandleManager {
    pub fn new() -> Self {
        Self {
            store: Arc::new(Mutex::new(DelegationHandleStore::new())),
            clock: Arc::new(Mutex::new(Arc::new(auth::now_unix_secs))),
        }
    }

    pub(crate) fn now(&self) -> i64 {
        let clock = match self.clock.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => {
                let inner = poisoned.into_inner();
                self.clock.clear_poison();
                inner.clone()
            }
        };
        clock()
    }

    /// Test-only clock injection. Production builds do not compile this
    /// method, so embedders cannot change TTL/frequency/cleanup timing through
    /// the public API; production always uses `auth::now_unix_secs`.
    #[cfg(test)]
    pub(crate) fn set_clock_for_test(&self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) {
        match self.clock.lock() {
            Ok(mut guard) => *guard = clock,
            Err(poisoned) => {
                let mut inner = poisoned.into_inner();
                self.clock.clear_poison();
                *inner = clock;
            }
        }
    }

    /// Lock the store mutex, running poison recovery strictly ONCE per panic
    /// event and clearing the mutex poison flag immediately while holding the
    /// lock so subsequent operations never re-run recovery or disturb live
    /// in-flight `Redeeming` handles.
    pub(crate) fn with_store<R>(&self, f: impl FnOnce(&mut DelegationHandleStore, i64) -> R) -> R {
        let now = self.now();
        let mut guard = match self.store.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let mut inner = poisoned.into_inner();
                self.store.clear_poison();
                inner.recover_after_poison(now);
                inner
            }
        };
        f(&mut guard, now)
    }

    /// Non-blocking lock probe used by lock-order tests to assert the handle
    /// mutex is NOT held while inside `generation_gate` / SQLite `IMMEDIATE`.
    #[cfg(test)]
    pub(crate) fn is_store_lock_free(&self) -> bool {
        match self.store.try_lock() {
            Ok(_guard) => true,
            Err(std::sync::TryLockError::Poisoned(_)) => true,
            Err(std::sync::TryLockError::WouldBlock) => false,
        }
    }

    pub(crate) fn cleanup_now(&self) {
        self.with_store(|store, now| store.cleanup(now));
    }

    pub(crate) fn check_and_record_rate(
        &self,
        account_id: i64,
        parent_session_id: &str,
    ) -> Result<(), u64> {
        self.with_store(|store, now| {
            store.check_and_record_rate(account_id, parent_session_id, now)
        })
    }

    pub(crate) fn record_outer_epoch(&self, outer_delegation_id: &str, new_epoch: i64) {
        self.with_store(|store, now| store.record_outer_epoch(outer_delegation_id, new_epoch, now));
    }

    pub(crate) fn insert_record(
        &self,
        record: HandleRecord,
    ) -> Result<(String, i64), HandleStoreError> {
        self.with_store(|store, now| store.insert_record(record, now))
    }

    pub(crate) fn peek_for_idempotency(
        &self,
        handle: &str,
        caller: &HandleCallerBinding<'_>,
    ) -> Result<HandleRecord, HandleStoreError> {
        self.with_store(|store, now| store.peek_for_idempotency(handle, caller, now))
    }

    pub(crate) fn begin_redeem(
        &self,
        handle: &str,
        caller: &HandleCallerBinding<'_>,
    ) -> Result<([u8; 32], u64, HandleRecord, Arc<RedemptionLease>), HandleStoreError> {
        self.with_store(|store, now| store.begin_redeem(handle, caller, now))
    }

    pub(crate) fn commit_redeem_used(&self, hash: [u8; 32], token: u64) {
        self.with_store(|store, now| store.commit_redeem_used(hash, token, now));
    }

    pub(crate) fn abort_redeem_restore(&self, hash: [u8; 32], token: u64) {
        self.with_store(|store, now| store.abort_redeem_restore(hash, token, now));
    }

    #[cfg(test)]
    pub(crate) fn store_arc(&self) -> Arc<Mutex<DelegationHandleStore>> {
        Arc::clone(&self.store)
    }
}

/// RAII guard for handle redemption across the lock-free probe and SQLite
/// commit point (v0.5 §6.3). Guarantees:
/// - holds the live `RedemptionLease` until settled so poison recovery never
///   resets an in-flight handle to `Active`
/// - before SQLite commit: cancel/failure/panic restores `redeeming` -> `active` (or expired tombstone)
/// - after SQLite commit: even subsequent cancel/panic transitions `redeeming` -> `used` tombstone
struct HandleRedemptionGuard {
    handles: Arc<DelegationHandleManager>,
    handle_hash: [u8; 32],
    token: u64,
    lease: Arc<RedemptionLease>,
    committed: bool,
    settled: bool,
}

impl HandleRedemptionGuard {
    fn new(
        handles: Arc<DelegationHandleManager>,
        handle_hash: [u8; 32],
        token: u64,
        lease: Arc<RedemptionLease>,
    ) -> Self {
        Self {
            handles,
            handle_hash,
            token,
            lease,
            committed: false,
            settled: false,
        }
    }

    fn mark_committed(&mut self) {
        self.committed = true;
        self.lease.mark_committed();
    }

    fn finish_used(mut self) {
        self.committed = true;
        self.lease.mark_committed();
        self.settled = true;
        self.handles
            .commit_redeem_used(self.handle_hash, self.token);
    }

    fn finish_restore(mut self) {
        self.settled = true;
        self.handles
            .abort_redeem_restore(self.handle_hash, self.token);
    }
}

impl Drop for HandleRedemptionGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        if self.committed || self.lease.is_committed() {
            self.handles
                .commit_redeem_used(self.handle_hash, self.token);
        } else {
            self.handles
                .abort_redeem_restore(self.handle_hash, self.token);
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TestRedeemHookPoint {
    /// Fires strictly AFTER `resolve_authoritative_target` probe completes and
    /// strictly BEFORE acquiring `generation_gate` (works for both selector and
    /// handle create so tests can deterministically inject concurrent C1->C2,
    /// cancelled/failed probes, takeover, revoke, or pre-commit cancellation).
    BeforeGenerationGate,
    /// Fires inside `generation_gate` strictly BEFORE SQLite `create_delegation_with_controller`.
    BeforeSqliteCommitInGate,
    /// Fires inside `generation_gate` strictly AFTER SQLite `create_delegation_with_controller`
    /// returns and strictly BEFORE `generation_gate` is released.
    AfterSqliteCommitInGate,
    /// Fires strictly AFTER `generation_gate` releases following SQLite commit,
    /// BEFORE `finish_used()` runs (tests post-commit cancel/panic must still mark `used`).
    AfterSqliteCommitBeforeUsed,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestRedeemHookAction {
    /// Observe lock states and continue immediately.
    Observe,
    /// Pause until released by the test harness (async for async hooks; sync
    /// barrier channel for in-gate sync hooks).
    Pause,
    /// Immediately panic at the hook point (tests panic recovery on either side of commit).
    Panic,
}

#[cfg(test)]
struct TestRedeemHookEntry {
    action: TestRedeemHookAction,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    sync_release: Arc<(Mutex<bool>, std::sync::Condvar)>,
    observed_handle_mutex_free: Arc<std::sync::atomic::AtomicBool>,
    observed_generation_gate_locked: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(test)]
type TestRedeemHookMap = HashMap<(usize, TestRedeemHookPoint), TestRedeemHookEntry>;

#[cfg(test)]
fn test_redeem_hooks() -> &'static Mutex<TestRedeemHookMap> {
    static HOOKS: OnceLock<Mutex<TestRedeemHookMap>> = OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) struct TestRedeemHookHandle {
    key: (usize, TestRedeemHookPoint),
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    sync_release: Arc<(Mutex<bool>, std::sync::Condvar)>,
    observed_handle_mutex_free: Arc<std::sync::atomic::AtomicBool>,
    observed_generation_gate_locked: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(test)]
impl TestRedeemHookHandle {
    pub(crate) fn install(
        handles: &Arc<DelegationHandleManager>,
        point: TestRedeemHookPoint,
        action: TestRedeemHookAction,
    ) -> Self {
        let key = (Arc::as_ptr(handles) as usize, point);
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let sync_release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let observed_handle_mutex_free = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_generation_gate_locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        test_redeem_hooks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                key,
                TestRedeemHookEntry {
                    action,
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                    sync_release: Arc::clone(&sync_release),
                    observed_handle_mutex_free: Arc::clone(&observed_handle_mutex_free),
                    observed_generation_gate_locked: Arc::clone(&observed_generation_gate_locked),
                },
            );
        Self {
            key,
            entered,
            release,
            sync_release,
            observed_handle_mutex_free,
            observed_generation_gate_locked,
        }
    }

    pub(crate) async fn wait_entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn release(&self) {
        let (lock, cvar) = &*self.sync_release;
        let mut ready = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *ready = true;
        cvar.notify_all();
        self.release.notify_waiters();
    }

    pub(crate) fn handle_mutex_was_free(&self) -> bool {
        self.observed_handle_mutex_free
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn generation_gate_was_locked(&self) -> bool {
        self.observed_generation_gate_locked
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
impl Drop for TestRedeemHookHandle {
    fn drop(&mut self) {
        test_redeem_hooks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
        self.release();
    }
}

#[cfg(test)]
fn probe_locks_from_sibling_thread(
    handles: &Arc<DelegationHandleManager>,
    targets: &Arc<crate::targets::TargetBroker>,
) -> (bool, bool) {
    std::thread::scope(|s| {
        s.spawn(|| {
            (
                handles.is_store_lock_free(),
                targets.is_generation_gate_locked(),
            )
        })
        .join()
        .unwrap()
    })
}

#[cfg(test)]
fn run_sync_redeem_hook(
    handles: &Arc<DelegationHandleManager>,
    targets: &Arc<crate::targets::TargetBroker>,
    point: TestRedeemHookPoint,
) {
    let key = (Arc::as_ptr(handles) as usize, point);
    let entry = test_redeem_hooks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&key);
    if let Some(entry) = entry {
        let (handle_free, gate_locked) = probe_locks_from_sibling_thread(handles, targets);
        entry
            .observed_handle_mutex_free
            .store(handle_free, std::sync::atomic::Ordering::SeqCst);
        entry
            .observed_generation_gate_locked
            .store(gate_locked, std::sync::atomic::Ordering::SeqCst);
        entry.entered.notify_one();
        match entry.action {
            TestRedeemHookAction::Observe => {}
            TestRedeemHookAction::Pause => {
                let (lock, cvar) = &*entry.sync_release;
                let mut ready = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                while !*ready {
                    ready = cvar
                        .wait(ready)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
            TestRedeemHookAction::Panic => {
                panic!("injected redeem hook panic at {point:?}");
            }
        }
    }
}

#[cfg(test)]
pub(crate) async fn run_async_redeem_hook_for_test(
    handles: &Arc<DelegationHandleManager>,
    targets: &Arc<crate::targets::TargetBroker>,
    point: TestRedeemHookPoint,
) {
    run_async_redeem_hook(handles, targets, point).await;
}

#[cfg(test)]
async fn run_async_redeem_hook(
    handles: &Arc<DelegationHandleManager>,
    targets: &Arc<crate::targets::TargetBroker>,
    point: TestRedeemHookPoint,
) {
    let key = (Arc::as_ptr(handles) as usize, point);
    let entry = test_redeem_hooks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&key);
    if let Some(entry) = entry {
        let (handle_free, gate_locked) = probe_locks_from_sibling_thread(handles, targets);
        entry
            .observed_handle_mutex_free
            .store(handle_free, std::sync::atomic::Ordering::SeqCst);
        entry
            .observed_generation_gate_locked
            .store(gate_locked, std::sync::atomic::Ordering::SeqCst);
        let wait_release = entry.release.notified();
        tokio::pin!(wait_release);
        wait_release.as_mut().enable();
        entry.entered.notify_one();
        match entry.action {
            TestRedeemHookAction::Observe => {}
            TestRedeemHookAction::Pause => wait_release.await,
            TestRedeemHookAction::Panic => panic!("injected async redeem hook panic at {point:?}"),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveDelegationTargetHttpRequest {
    parent_session_id: String,
    target: DelegationTargetSpec,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateDelegationHttpRequest {
    parent_session_id: String,
    #[serde(default)]
    target_handle: Option<String>,
    #[serde(default)]
    target: Option<DelegationTargetSpec>,
    task_text: String,
    #[serde(default)]
    wait_timeout_secs: u64,
    #[serde(default)]
    references: Vec<ChatReferenceHttp>,
}

pub(crate) fn new_delegation_id() -> String {
    format!("dlg_{}", &auth::generate_token()[..24])
}

pub(crate) fn new_child_request_id() -> String {
    format!("creq_{}", &auth::generate_token()[..24])
}

pub(crate) fn new_reserved_child_session_id() -> String {
    format!("ses_{}", &auth::generate_token()[..24])
}

fn convert_http_references(references: Vec<ChatReferenceHttp>) -> Vec<ChatReference> {
    references
        .into_iter()
        .map(|reference| ChatReference {
            kind: reference.kind,
            path: reference.path,
            digest: reference.digest,
            binding: FileSessionBinding {
                account: reference.binding.account,
                session_id: reference.binding.session_id,
                environment_id: reference.binding.environment_id,
                instance_id: reference.binding.instance_id,
                system_account: reference.binding.system_account,
                connection_generation: reference.binding.connection_generation,
                root: reference.binding.root,
            },
            diff_scope: reference.diff_scope,
            baseline: reference.baseline,
        })
        .collect()
}

fn parse_required_idempotency_key(headers: &HeaderMap) -> Result<String, Response> {
    let mut values = headers.get_all("idempotency-key").iter();
    let Some(value) = values.next() else {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
        ));
    };
    if values.next().is_some() {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
        ));
    }
    let Ok(text) = value.to_str() else {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
        ));
    };
    if !is_valid_request_key(text) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
        ));
    }
    Ok(text.to_owned())
}

pub(crate) fn delegation_db_error_response(err: DelegationDbError) -> Response {
    match err {
        DelegationDbError::Unauthenticated => {
            error_response(StatusCode::UNAUTHORIZED, "unauthenticated")
        }
        DelegationDbError::Forbidden => error_response(StatusCode::FORBIDDEN, "forbidden"),
        DelegationDbError::NotFound => error_response(StatusCode::NOT_FOUND, "not_found"),
        DelegationDbError::InvalidRequest => {
            error_response(StatusCode::BAD_REQUEST, "invalid_request")
        }
        DelegationDbError::BindingMismatch => {
            error_response(StatusCode::CONFLICT, "binding_mismatch")
        }
        DelegationDbError::EnvironmentRevoked => {
            error_response(StatusCode::CONFLICT, "environment_revoked")
        }
        DelegationDbError::ExecutionAccountMismatch => {
            error_response(StatusCode::CONFLICT, "execution_account_mismatch")
        }
        DelegationDbError::IdempotencyConflict => {
            error_response(StatusCode::CONFLICT, "idempotency_conflict")
        }
        DelegationDbError::RequestKeyConflict => {
            error_response(StatusCode::CONFLICT, "request_key_conflict")
        }
        DelegationDbError::GenerationMismatch => {
            error_response(StatusCode::CONFLICT, "generation_mismatch")
        }
        DelegationDbError::StaleControllerEpoch => {
            error_response(StatusCode::CONFLICT, "stale_controller_epoch")
        }
        DelegationDbError::InvalidStateTransition => {
            error_response(StatusCode::CONFLICT, "invalid_state_transition")
        }
        DelegationDbError::AlreadyTerminal => {
            error_response(StatusCode::CONFLICT, "already_terminal")
        }
        DelegationDbError::DepthLimitExceeded => {
            error_response(StatusCode::UNPROCESSABLE_ENTITY, "limit_exceeded")
        }
        DelegationDbError::QuotaLimitExceeded => {
            error_response(StatusCode::TOO_MANY_REQUESTS, "limit_exceeded")
        }
        DelegationDbError::EventConflict => {
            error_response(StatusCode::CONFLICT, "invalid_state_transition")
        }
        DelegationDbError::Internal(_) => {
            tracing::error!("delegation persistence failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

pub(crate) fn parse_optional_controller_epoch(
    headers: &HeaderMap,
) -> Result<Option<i64>, Response> {
    let mut values = headers.get_all("x-controller-epoch").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(error_response(StatusCode::BAD_REQUEST, "invalid_request"));
    }
    let Ok(text) = value.to_str() else {
        return Err(error_response(StatusCode::BAD_REQUEST, "invalid_request"));
    };
    if text.is_empty()
        || !text.as_bytes().iter().all(u8::is_ascii_digit)
        || text.as_bytes().first() == Some(&b'0')
    {
        return Err(error_response(StatusCode::BAD_REQUEST, "invalid_request"));
    }
    text.parse::<i64>()
        .map(Some)
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "invalid_request"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TakeoverPayload {
    expected_controller_epoch: i64,
}

const MAX_TAKEOVER_HTTP_BODY_BYTES: usize = 4096;
const MAX_CANCEL_HTTP_BODY_BYTES: usize = 4096;
const MAX_QUEUE_SUPPLEMENT_HTTP_BODY_BYTES: usize = 16_384;
const MAX_IN_FLIGHT_SUPPLEMENT_MATERIALIZATIONS: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnqueueSupplementHttpRequest {
    text: String,
    expected_controller_epoch: i64,
}

async fn read_bounded_http_body(
    headers: &HeaderMap,
    body: Body,
    max_bytes: usize,
) -> Result<axum::body::Bytes, Response> {
    if let Some(cl) = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u128>().ok())
        && cl > max_bytes as u128
    {
        return Err(error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "frame_too_large",
        ));
    }
    axum::body::to_bytes(body, max_bytes)
        .await
        .map_err(|_| error_response(StatusCode::PAYLOAD_TOO_LARGE, "frame_too_large"))
}

/// `POST /api/delegations/{id}/supplements` (S5 #116).
/// Frozen validation order:
/// 1. Auth / Cookie-Bearer conflict (enforced by `api_guard`)
/// 2. Browser CSRF / same-origin (`require_browser_mutation`)
/// 3. Empty query (`400 invalid_query`)
/// 4. `{id}` format (`400 invalid_delegation`)
/// 5. Bearer scope (`Delegation + WriteSessions`) & owner `Delegation` capability (`403 forbidden`)
/// 6. Bounded body size (`16,384 B` limit -> `413 frame_too_large`)
/// 7. Required `Idempotency-Key` (`400 invalid_idempotency_key`)
/// 8. Strict JSON & domain validation (`400 invalid_request` / `422 limit_exceeded`)
/// 9. Single IMMEDIATE tx: capability -> owner (404) -> epoch CAS (409) -> idempotency -> state/NB-01/quota
pub(crate) async fn enqueue_delegation_supplement_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(delegation_id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    // 2. Browser CSRF & same-origin.
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    // 3. Query must be empty.
    if uri.query().is_some() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_query");
    }
    // 4. `{id}` format.
    if !is_valid_delegation_id(&delegation_id) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_delegation");
    }
    // 5. Bearer scope/capability & owner capability pre-check BEFORE reading body.
    if let AuthMethod::Bearer(bearer) = &context.method
        && (!bearer.effective_scope.contains(&Capability::Delegation)
            || !bearer.effective_scope.contains(&Capability::WriteSessions))
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    match state
        .store
        .account_has_capability(context.account_id, Capability::Delegation)
    {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::FORBIDDEN, "forbidden"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
    // 6. Unified 16 KiB body size limit -> 413 frame_too_large.
    let bytes =
        match read_bounded_http_body(&headers, body, MAX_QUEUE_SUPPLEMENT_HTTP_BODY_BYTES).await {
            Ok(bytes) => bytes,
            Err(response) => return response,
        };
    // 7. Required Idempotency-Key.
    let idempotency_key = match parse_required_idempotency_key(&headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    // 8. Strict JSON & domain validation.
    let payload: EnqueueSupplementHttpRequest = match serde_json::from_slice(&bytes) {
        Ok(payload) => payload,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    if payload.expected_controller_epoch < 1 {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if payload.text.len() > MAX_QUEUED_SUPPLEMENT_TEXT_BYTES {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "limit_exceeded");
    }
    if !is_valid_delegation_task_text(&payload.text) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }

    // 9. Atomic IMMEDIATE tx.
    let (kind, controller_id, token_id) = controller_from_auth_context(&context);
    let queue_id = format!("qsup_{}", &auth::generate_token()[..24]);
    let now = auth::now_unix_secs();
    match state.store.enqueue_delegation_supplement_with_controller(
        EnqueueSupplementParams {
            queue_id: &queue_id,
            account_id: context.account_id,
            delegation_id: &delegation_id,
            expectation: ControllerExpectation {
                identity: ControllerIdentity {
                    kind,
                    id: &controller_id,
                },
                expected_epoch: Some(payload.expected_controller_epoch),
                bearer_token_id: token_id,
            },
            expected_controller_epoch: payload.expected_controller_epoch,
            idempotency_key: &idempotency_key,
            text: &payload.text,
        },
        now,
    ) {
        Ok(outcome) => {
            if !outcome.idempotent_replay {
                let _ = state.delegation_updates.send(outcome.delegation_id.clone());
            }
            let status = if matches!(
                outcome.record.state.as_str(),
                "queued" | "dispatching" | "uncertain"
            ) {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            };
            (
                status,
                Json(json!({
                    "delegation_id": outcome.delegation_id,
                    "child_session_id": outcome.child_session_id,
                    "queue_id": outcome.record.queue_id,
                    "seq": outcome.record.seq,
                    "state": outcome.record.state,
                    "text": outcome.record.text,
                    "controller_epoch": outcome.record.controller_epoch,
                    "error_code": outcome.record.error_code,
                    "materialized_request_id": outcome.record.materialized_request_id,
                    "idempotent_replay": outcome.idempotent_replay,
                    "created_at": outcome.record.created_at,
                    "updated_at": outcome.record.updated_at,
                })),
            )
                .into_response()
        }
        Err(EnqueueSupplementError::DelegationUncertain) => {
            error_response(StatusCode::CONFLICT, "delegation_uncertain")
        }
        Err(EnqueueSupplementError::Db(err)) => delegation_db_error_response(err),
    }
}

#[cfg(not(test))]
fn materialize_semaphore(_store: &Arc<Store>) -> Arc<tokio::sync::Semaphore> {
    static MATERIALIZE_SEMAPHORE: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    Arc::clone(MATERIALIZE_SEMAPHORE.get_or_init(|| {
        Arc::new(tokio::sync::Semaphore::new(
            MAX_IN_FLIGHT_SUPPLEMENT_MATERIALIZATIONS,
        ))
    }))
}

#[cfg(test)]
type TestMaterializeSemaphoreMap = HashMap<usize, (Weak<Store>, Arc<tokio::sync::Semaphore>)>;

#[cfg(test)]
fn materialize_semaphore(store: &Arc<Store>) -> Arc<tokio::sync::Semaphore> {
    static TEST_MATERIALIZE_SEMAPHORES: OnceLock<Mutex<TestMaterializeSemaphoreMap>> =
        OnceLock::new();
    let map = TEST_MATERIALIZE_SEMAPHORES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|_, (weak, _)| weak.strong_count() > 0);
    let key = Arc::as_ptr(store) as usize;
    if let Some((weak, sem)) = guard.get(&key)
        && weak
            .upgrade()
            .is_some_and(|existing| Arc::ptr_eq(&existing, store))
    {
        return Arc::clone(sem);
    }
    let sem = Arc::new(tokio::sync::Semaphore::new(
        MAX_IN_FLIGHT_SUPPLEMENT_MATERIALIZATIONS,
    ));
    guard.insert(key, (Arc::downgrade(store), Arc::clone(&sem)));
    sem
}

fn materialize_in_flight_table() -> &'static Mutex<HashMap<(usize, String), bool>> {
    static MATERIALIZE_IN_FLIGHT: OnceLock<Mutex<HashMap<(usize, String), bool>>> = OnceLock::new();
    MATERIALIZE_IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

struct MaterializeInFlightGuard {
    // Strong Arc<Store> prevents allocation address reuse while the key is live in
    // MATERIALIZE_IN_FLIGHT; finish_or_take_rerun / Drop removes the key BEFORE
    // Rust drops `_store`.
    _store: Arc<Store>,
    delegation_id: String,
    active: bool,
}

impl MaterializeInFlightGuard {
    fn key(&self) -> (usize, String) {
        (
            Arc::as_ptr(&self._store) as usize,
            self.delegation_id.clone(),
        )
    }

    /// Atomically decide under the `MATERIALIZE_IN_FLIGHT` mutex whether to
    /// continue looping (`rerun == true` -> clear flag and keep the live slot)
    /// or exit (`rerun == false` -> remove the key immediately and disarm `Drop`
    /// inside the same critical section). Leaves zero window between checking
    /// `rerun` and removing the key for a concurrent signal to lose its wakeup
    /// or for a departing leader's `Drop` to delete a newly created leader's slot.
    fn finish_or_take_rerun(&mut self) -> bool {
        let mut guard = materialize_in_flight_table()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = self.key();
        if let Some(rerun) = guard.get_mut(&key)
            && *rerun
        {
            *rerun = false;
            return true;
        }
        guard.remove(&key);
        self.active = false;
        false
    }
}

impl Drop for MaterializeInFlightGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = materialize_in_flight_table()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&self.key());
        self.active = false;
    }
}

fn acquire_materialize_slot(
    store: &Arc<Store>,
    delegation_id: &str,
) -> Option<MaterializeInFlightGuard> {
    let key = (Arc::as_ptr(store) as usize, delegation_id.to_owned());
    let mut guard = materialize_in_flight_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(rerun) = guard.get_mut(&key) {
        *rerun = true;
        return None;
    }
    guard.insert(key, false);
    Some(MaterializeInFlightGuard {
        _store: Arc::clone(store),
        delegation_id: delegation_id.to_owned(),
        active: true,
    })
}

#[cfg(test)]
pub(crate) fn is_materialize_in_flight(store: &Arc<Store>, delegation_id: &str) -> bool {
    let key = (Arc::as_ptr(store) as usize, delegation_id.to_owned());
    materialize_in_flight_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains_key(&key)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TestMaterializeHookPoint {
    /// Fires after a dispatch iteration settles and releases its permit,
    /// strictly BEFORE `finish_or_take_rerun()` inspects the rerun flag.
    BeforeFinishDecision,
    /// Fires strictly AFTER `finish_or_take_rerun()` returns `false` and
    /// strictly BEFORE `MaterializeInFlightGuard::drop` runs (the exact old
    /// BLOCKER 1 race window).
    AfterFinishDecisionBeforeDrop,
}

#[cfg(test)]
struct TestMaterializeHookEntry {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
type TestMaterializeHookMap =
    HashMap<(usize, String, TestMaterializeHookPoint), TestMaterializeHookEntry>;

#[cfg(test)]
fn test_materialize_hooks() -> &'static Mutex<TestMaterializeHookMap> {
    static HOOKS: OnceLock<Mutex<TestMaterializeHookMap>> = OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) struct TestMaterializeHookHandle {
    key: (usize, String, TestMaterializeHookPoint),
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
impl TestMaterializeHookHandle {
    pub(crate) fn install(
        store: &Arc<Store>,
        delegation_id: &str,
        point: TestMaterializeHookPoint,
    ) -> Self {
        let key = (Arc::as_ptr(store) as usize, delegation_id.to_owned(), point);
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        test_materialize_hooks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                key.clone(),
                TestMaterializeHookEntry {
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                },
            );
        Self {
            key,
            entered,
            release,
        }
    }

    pub(crate) async fn wait_entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

#[cfg(test)]
impl Drop for TestMaterializeHookHandle {
    fn drop(&mut self) {
        test_materialize_hooks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
        self.release.notify_waiters();
    }
}

#[cfg(test)]
async fn maybe_pause_test_materialize_hook(
    store: &Arc<Store>,
    delegation_id: &str,
    point: TestMaterializeHookPoint,
) {
    let key = (Arc::as_ptr(store) as usize, delegation_id.to_owned(), point);
    let entry = test_materialize_hooks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&key);
    if let Some(entry) = entry {
        let wait_release = entry.release.notified();
        tokio::pin!(wait_release);
        wait_release.as_mut().enable();
        entry.entered.notify_one();
        wait_release.await;
    }
}

type PendingRecoveryMap = HashMap<(usize, String), Weak<Store>>;

fn pending_recovery_table() -> &'static Mutex<PendingRecoveryMap> {
    static PENDING_RECOVERY_MATERIALIZATIONS: OnceLock<Mutex<PendingRecoveryMap>> = OnceLock::new();
    PENDING_RECOVERY_MATERIALIZATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn record_pending_recovery_materialization(store: &Arc<Store>, delegation_id: &str) {
    let mut guard = pending_recovery_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|_, weak| weak.strong_count() > 0);
    guard.insert(
        (Arc::as_ptr(store) as usize, delegation_id.to_owned()),
        Arc::downgrade(store),
    );
}

pub(crate) fn take_pending_recovery_materialization(
    store: &Arc<Store>,
    delegation_id: &str,
) -> bool {
    let mut guard = pending_recovery_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|_, weak| weak.strong_count() > 0);
    let key = (Arc::as_ptr(store) as usize, delegation_id.to_owned());
    match guard.get(&key) {
        Some(weak)
            if weak
                .upgrade()
                .is_some_and(|existing| Arc::ptr_eq(&existing, store)) =>
        {
            guard.remove(&key);
            true
        }
        _ => false,
    }
}

pub(crate) struct SupplementDispatchGuard {
    pub(crate) store: Arc<Store>,
    pub(crate) attempts: Arc<ChatAttemptTracker>,
    pub(crate) queue_id: String,
    pub(crate) request_id: String,
    pub(crate) account_id: i64,
    pub(crate) attempt_id: String,
    pub(crate) armed: bool,
}

impl SupplementDispatchGuard {
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
        self.attempts.finish(&self.attempt_id);
    }
}

impl Drop for SupplementDispatchGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let now = auth::now_unix_secs();
        let mut settled = false;
        for _ in 0..2 {
            if self
                .store
                .settle_dispatching_supplement_uncertain(
                    &self.queue_id,
                    &self.request_id,
                    self.account_id,
                    &self.attempt_id,
                    "target_unavailable",
                    "delegation_uncertain",
                    now,
                )
                .is_ok()
            {
                settled = true;
                break;
            }
        }
        if !settled {
            tracing::error!(
                queue_id = %self.queue_id,
                "failed to settle aborted supplement dispatch to uncertain"
            );
        }
        self.attempts.finish(&self.attempt_id);
    }
}

fn map_target_error_to_supplement_uncertain(error: TargetError) -> (&'static str, &'static str) {
    match error {
        TargetError::Timeout => ("target_timeout", "delegation_uncertain"),
        TargetError::GenerationMismatch => ("target_generation_mismatch", "generation_mismatch"),
        TargetError::Unavailable => ("target_unavailable", "delegation_uncertain"),
        TargetError::ConcurrencyLimit => ("rate_limited", "delegation_uncertain"),
        TargetError::Mismatch => ("target_mismatch", "binding_mismatch"),
        TargetError::InvalidResponse => ("query_failed", "delegation_uncertain"),
    }
}

async fn materialize_next_queued_supplement(state: AppState, delegation_id: String) {
    let Some(mut in_flight_guard) = acquire_materialize_slot(&state.store, &delegation_id) else {
        return;
    };

    loop {
        let Ok(permit) = materialize_semaphore(&state.store).acquire_owned().await else {
            break;
        };
        let attempt_id = format!("att_{}", &auth::generate_token()[..24]);
        let now = auth::now_unix_secs();

        // Lock order: generation_gate -> SQLite IMMEDIATE tx (zero .await inside).
        let claimed = state.targets.with_generation_gate(|| {
            let Some(delegation) = state.store.find_delegation_by_id_internal(&delegation_id)?
            else {
                return Ok(None);
            };
            let Some(live_generation) = state
                .presence
                .current_generation(&delegation.target_environment_id)
            else {
                return Ok(None);
            };
            state.store.claim_next_queued_supplement(
                &delegation_id,
                live_generation,
                &attempt_id,
                now,
            )
        });

        let Ok(Some(claimed)) = claimed else {
            drop(permit);
            #[cfg(test)]
            maybe_pause_test_materialize_hook(
                &state.store,
                &delegation_id,
                TestMaterializeHookPoint::BeforeFinishDecision,
            )
            .await;
            if !in_flight_guard.finish_or_take_rerun() {
                #[cfg(test)]
                maybe_pause_test_materialize_hook(
                    &state.store,
                    &delegation_id,
                    TestMaterializeHookPoint::AfterFinishDecisionBeforeDrop,
                )
                .await;
                break;
            }
            continue;
        };

        state.chat_attempts.register(&claimed.attempt_id);
        let mut guard = SupplementDispatchGuard {
            store: Arc::clone(&state.store),
            attempts: Arc::clone(&state.chat_attempts),
            queue_id: claimed.queue_id.clone(),
            request_id: claimed.materialized_request_id.clone(),
            account_id: claimed.delegation.account_id,
            attempt_id: claimed.attempt_id.clone(),
            armed: true,
        };

        let submit = ChatSubmit {
            delegation_generation: Some(claimed.live_generation),
            bot_memory: None,
            bot_prompt: None,
            message_type: CHAT_SUBMIT_TYPE.to_owned(),
            request_id: claimed.materialized_request_id.clone(),
            session_id: claimed.child_session_id.clone(),
            environment_id: claimed.delegation.target_environment_id.clone(),
            instance_id: claimed.delegation.target_instance_id.clone(),
            directory: claimed.delegation.target_canonical_directory.clone(),
            expected_system_account: None,
            allow_create_session: false,
            provider_id: claimed.delegation.target_provider_id.clone(),
            model_id: claimed.delegation.target_model_id.clone(),
            variant: claimed.delegation.target_variant.clone(),
            text: claimed.text.clone(),
            references: Vec::new(),
        };

        let target = &claimed.delegation.target_environment_id;
        let result = match state
            .targets
            .daemon_capabilities(target, claimed.live_generation)
        {
            Ok(caps) if !caps.delegation_supplement => Ok(None),
            Ok(_) => state
                .targets
                .submit_chat(
                    target,
                    claimed.live_generation,
                    &claimed.delegation.target_system_account,
                    submit,
                )
                .await
                .map(|(_, ack)| Some(ack)),
            Err(error) => Err(error),
        };
        let settle_now = auth::now_unix_secs();

        let settled = match result {
            Ok(None) => state.store.settle_dispatching_supplement_failed(
                &claimed.queue_id,
                &claimed.materialized_request_id,
                claimed.delegation.account_id,
                &claimed.attempt_id,
                "tool_unavailable",
                "target_unavailable",
                settle_now,
            ),
            Ok(Some(ack)) if ack.ok => {
                if ack.session_id == claimed.child_session_id {
                    state.store.settle_dispatching_supplement_materialized(
                        &claimed.queue_id,
                        &claimed.materialized_request_id,
                        &claimed.delegation.id,
                        claimed.delegation.account_id,
                        &claimed.attempt_id,
                        settle_now,
                    )
                } else {
                    state.store.settle_dispatching_supplement_uncertain(
                        &claimed.queue_id,
                        &claimed.materialized_request_id,
                        claimed.delegation.account_id,
                        &claimed.attempt_id,
                        "target_mismatch",
                        "binding_mismatch",
                        settle_now,
                    )
                }
            }
            Ok(Some(ack)) => {
                let chat_code = classify_chat_error(ack.error.as_deref());
                if matches!(chat_code, "request_in_progress" | "request_unverified") {
                    state.store.settle_dispatching_supplement_uncertain(
                        &claimed.queue_id,
                        &claimed.materialized_request_id,
                        claimed.delegation.account_id,
                        &claimed.attempt_id,
                        chat_code,
                        "delegation_uncertain",
                        settle_now,
                    )
                } else {
                    let dlg_code = map_chat_ack_error_to_delegation_code(chat_code);
                    state.store.settle_dispatching_supplement_failed(
                        &claimed.queue_id,
                        &claimed.materialized_request_id,
                        claimed.delegation.account_id,
                        &claimed.attempt_id,
                        chat_code,
                        dlg_code,
                        settle_now,
                    )
                }
            }
            Err(target_err) => {
                let (chat_code, dlg_code) = map_target_error_to_supplement_uncertain(target_err);
                state.store.settle_dispatching_supplement_uncertain(
                    &claimed.queue_id,
                    &claimed.materialized_request_id,
                    claimed.delegation.account_id,
                    &claimed.attempt_id,
                    chat_code,
                    dlg_code,
                    settle_now,
                )
            }
        };

        if settled.is_ok() {
            guard.disarm();
        }
        let _ = state.delegation_updates.send(claimed.delegation.id.clone());
        drop(permit);

        #[cfg(test)]
        maybe_pause_test_materialize_hook(
            &state.store,
            &delegation_id,
            TestMaterializeHookPoint::BeforeFinishDecision,
        )
        .await;
        if !in_flight_guard.finish_or_take_rerun() {
            #[cfg(test)]
            maybe_pause_test_materialize_hook(
                &state.store,
                &delegation_id,
                TestMaterializeHookPoint::AfterFinishDecisionBeforeDrop,
            )
            .await;
            break;
        }
    }
}

pub(crate) fn spawn_supplement_materialization(state: AppState, delegation_id: String) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(materialize_next_queued_supplement(state, delegation_id));
    }
}

/// Unified parent result delivery convergence (T1): projects result into parent
/// session and, if this call transitioned `result_delivery_state` into `Delivered`
/// on a `Succeeded` delegation with a claimable queued supplement, schedules
/// next-round materialization strictly after the DB transaction has committed.
pub(crate) fn converge_delegation_result_delivery(
    state: &AppState,
    delegation_id: &str,
    now: i64,
) -> Option<DelegationRecord> {
    let projected = state
        .store
        .project_delegation_result_to_parent_with_transition(delegation_id, now)
        .ok()
        .flatten()?;
    if let Some(chat_event) = projected.chat_event {
        broadcast_chat_record(state, projected.delegation.account_id, chat_event);
    }
    if projected.transitioned_to_delivered && projected.has_claimable_queued_supplement {
        spawn_supplement_materialization(state.clone(), projected.delegation.id.clone());
    }
    Some(projected.delegation)
}

/// Schedule follow-up materializations for delegations whose parent result
/// delivery converged to `Delivered` during startup recovery (T4).
/// If the target is already online on the exact matching generation, spawns
/// immediately outside any lock; otherwise records into pending table so a valid
/// `chat_sync_done(Synced)` releases it once after generation reconciliation.
pub(crate) fn schedule_recovered_delivery_materializations(
    state: &AppState,
    delegation_ids: Vec<String>,
) {
    for delegation_id in delegation_ids {
        if !state
            .store
            .delegation_has_claimable_queued_supplement(&delegation_id)
            .unwrap_or(false)
        {
            continue;
        }
        let ready_now = state.targets.with_generation_gate(|| {
            let Ok(Some(delegation)) = state.store.find_delegation_by_id_internal(&delegation_id)
            else {
                return false;
            };
            let Some(live_generation) = state
                .presence
                .current_generation(&delegation.target_environment_id)
            else {
                return false;
            };
            delegation.target_connection_generation == live_generation
        });
        if ready_now {
            spawn_supplement_materialization(state.clone(), delegation_id);
        } else {
            record_pending_recovery_materialization(&state.store, &delegation_id);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelDelegationHttpRequest {
    scope: DelegationCancelScope,
    expected_controller_epoch: i64,
}

fn cancel_detail_response(
    detail: &CancelOperationDetail,
    turn_hint: Option<CurrentTurnKind>,
    idempotent_replay: bool,
    cancelled_supplements_count: usize,
) -> Response {
    let status = match detail.status {
        CancelOperationStatus::Accepted
        | CancelOperationStatus::PartiallyConfirmed
        | CancelOperationStatus::Unconfirmed => StatusCode::ACCEPTED,
        CancelOperationStatus::Confirmed | CancelOperationStatus::Failed => StatusCode::OK,
    };
    (
        status,
        Json(json!({
            "cancel_id": detail.cancel_id,
            "root_delegation_id": detail.root_delegation_id,
            "target_delegation_id": detail.target_delegation_id,
            "scope": detail.scope.as_str(),
            "status": detail.status.as_str(),
            "expected_controller_epoch": detail.expected_controller_epoch,
            "idempotent_replay": idempotent_replay,
            "target_turn_kind": turn_hint.map(CurrentTurnKind::as_str),
            "terminates_delegation_on_interrupt": turn_hint.map(CurrentTurnKind::terminates_delegation_on_interrupt),
            "cancelled_supplements_count": cancelled_supplements_count,
            "created_at": detail.created_at,
            "updated_at": detail.updated_at,
            "targets": detail.targets.iter().map(|target| json!({
                "delegation_id": target.delegation_id,
                "outcome": target.outcome.as_str(),
                "error_code": target.error_code,
                "updated_at": target.updated_at,
            })).collect::<Vec<_>>(),
        })),
    )
        .into_response()
}

fn map_target_error_to_cancel_transport(error: TargetError) -> CancelTransportFailure {
    match error {
        TargetError::Timeout => CancelTransportFailure::Timeout,
        TargetError::GenerationMismatch => CancelTransportFailure::GenerationMismatch,
        TargetError::Unavailable => CancelTransportFailure::Unavailable,
        TargetError::ConcurrencyLimit => CancelTransportFailure::ConcurrencyLimit,
        TargetError::Mismatch => CancelTransportFailure::Mismatch,
        TargetError::InvalidResponse => CancelTransportFailure::InvalidResponse,
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ChatStopTimeoutHandoffKey {
    environment_id: String,
    connection_generation: u64,
    request_id: String,
    session_id: String,
}

struct ChatStopTimeoutHandoffSlot {
    registration_id: u64,
    expected_system_account: String,
    retained_ack: Option<ChatStopAck>,
}

enum StopAckRoute {
    Delivered,
    Retained,
    Late,
}

/// In-memory handoff between the `stop_chat` timeout waiter exit (which removes
/// the Broker waiter before Stage-3 settlement starts) and the timeout
/// settlement transaction. A same-generation ACK arriving in that window is
/// retained here and consumed by the matching settlement task strictly after
/// timeout persistence commits. Calls without a registered entry keep the
/// existing strict late-ACK path.
#[derive(Default)]
pub struct ChatStopTimeoutHandoffs {
    slots: Mutex<HashMap<ChatStopTimeoutHandoffKey, ChatStopTimeoutHandoffSlot>>,
}

pub(crate) struct ChatStopTimeoutHandoff {
    handoffs: Arc<ChatStopTimeoutHandoffs>,
    key: ChatStopTimeoutHandoffKey,
    registration_id: u64,
}

static NEXT_CHAT_STOP_TIMEOUT_HANDOFF_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

impl ChatStopTimeoutHandoffs {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn register(self: &Arc<Self>, stop: &ChatStop) -> ChatStopTimeoutHandoff {
        let key = ChatStopTimeoutHandoffKey {
            environment_id: stop.environment_id.clone(),
            connection_generation: stop.connection_generation,
            request_id: stop.request_id.clone(),
            session_id: stop.session_id.clone(),
        };
        let registration_id =
            NEXT_CHAT_STOP_TIMEOUT_HANDOFF_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                key.clone(),
                ChatStopTimeoutHandoffSlot {
                    registration_id,
                    expected_system_account: stop.expected_system_account.clone(),
                    retained_ack: None,
                },
            );
        ChatStopTimeoutHandoff {
            handoffs: Arc::clone(self),
            key,
            registration_id,
        }
    }

    /// Serialize delivery with registration and close. The reader never
    /// looks up the reusable key again after waking a waiter. The only nested
    /// lock order here is slots -> broker gate -> pending. Settlement releases
    /// the slots lock before taking the gate or entering SQLite.
    fn route_ack(
        &self,
        targets: &crate::targets::TargetBroker,
        pending: &crate::targets::StopPendingResponses,
        ack: &ChatStopAck,
    ) -> StopAckRoute {
        let key = ChatStopTimeoutHandoffKey {
            environment_id: ack.environment_id.clone(),
            connection_generation: ack.connection_generation,
            request_id: ack.request_id.clone(),
            session_id: ack.session_id.clone(),
        };
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let slot = slots
            .get_mut(&key)
            .filter(|slot| slot.expected_system_account == ack.expected_system_account);
        // Sending can succeed even after timeout has won. Reserve the first
        // frame for this registration before the waiter can close its slot.
        let retained = if let Some(slot) = slot {
            slot.retained_ack.get_or_insert_with(|| ack.clone());
            true
        } else {
            false
        };
        if targets.complete_stop(pending, ack.clone()) {
            StopAckRoute::Delivered
        } else if retained {
            StopAckRoute::Retained
        } else {
            StopAckRoute::Late
        }
    }
}

impl ChatStopTimeoutHandoff {
    /// Close an empty slot atomically. Keep a retained first frame visible
    /// until the transaction finishes so a second frame cannot overtake it.
    fn begin_settlement_consumption(&self) -> Option<ChatStopAck> {
        let mut slots = self
            .handoffs
            .slots
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let slot = slots
            .get(&self.key)
            .filter(|s| s.registration_id == self.registration_id)?;
        if let Some(ack) = &slot.retained_ack {
            return Some(ack.clone());
        }
        slots.remove(&self.key);
        None
    }
}

impl Drop for ChatStopTimeoutHandoff {
    fn drop(&mut self) {
        let mut slots = self
            .handoffs
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slots
            .get(&self.key)
            .is_some_and(|slot| slot.registration_id == self.registration_id)
        {
            slots.remove(&self.key);
        }
    }
}

struct CancelDispatchOutcome {
    idx: usize,
    target_delegation_id: String,
    input: CancelTargetSettlementInput,
    chat_stop_handoff: Option<ChatStopTimeoutHandoff>,
}

#[cfg(test)]
struct TestCancelSettlementHookEntry {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
fn test_cancel_settlement_hooks() -> &'static Mutex<HashMap<String, TestCancelSettlementHookEntry>>
{
    static HOOKS: OnceLock<Mutex<HashMap<String, TestCancelSettlementHookEntry>>> = OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) struct TestCancelSettlementHookHandle {
    key: String,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
impl TestCancelSettlementHookHandle {
    pub(crate) fn install(delegation_id: &str) -> Self {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        test_cancel_settlement_hooks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                delegation_id.to_owned(),
                TestCancelSettlementHookEntry {
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                },
            );
        Self {
            key: delegation_id.to_owned(),
            entered,
            release,
        }
    }

    pub(crate) async fn wait_entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_waiters();
    }
}

#[cfg(test)]
impl Drop for TestCancelSettlementHookHandle {
    fn drop(&mut self) {
        test_cancel_settlement_hooks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
        self.release.notify_waiters();
    }
}

#[cfg(test)]
async fn maybe_pause_cancel_target_settlement(delegation_id: &str) {
    let entry = test_cancel_settlement_hooks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(delegation_id);
    if let Some(entry) = entry {
        let wait_release = entry.release.notified();
        tokio::pin!(wait_release);
        wait_release.as_mut().enable();
        entry.entered.notify_one();
        wait_release.await;
    }
}

#[cfg(test)]
struct TestCompleteStopBackupHookEntry {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
fn test_complete_stop_backup_hooks()
-> &'static Mutex<HashMap<String, TestCompleteStopBackupHookEntry>> {
    static HOOKS: OnceLock<Mutex<HashMap<String, TestCompleteStopBackupHookEntry>>> =
        OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) struct TestCompleteStopBackupHookHandle {
    key: String,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
impl TestCompleteStopBackupHookHandle {
    pub(crate) fn install(request_id: &str) -> Self {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        test_complete_stop_backup_hooks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                request_id.to_owned(),
                TestCompleteStopBackupHookEntry {
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                },
            );
        Self {
            key: request_id.to_owned(),
            entered,
            release,
        }
    }

    pub(crate) async fn wait_entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_waiters();
    }
}

#[cfg(test)]
impl Drop for TestCompleteStopBackupHookHandle {
    fn drop(&mut self) {
        test_complete_stop_backup_hooks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
        self.release.notify_waiters();
    }
}

#[cfg(test)]
async fn maybe_pause_complete_stop_backup(request_id: &str) {
    let entry = test_complete_stop_backup_hooks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(request_id);
    if let Some(entry) = entry {
        let wait_release = entry.release.notified();
        tokio::pin!(wait_release);
        wait_release.as_mut().enable();
        entry.entered.notify_one();
        wait_release.await;
    }
}

#[cfg(test)]
struct TestCancelLateConvergenceHookEntry {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
fn test_cancel_late_convergence_hooks()
-> &'static Mutex<HashMap<String, TestCancelLateConvergenceHookEntry>> {
    static HOOKS: OnceLock<Mutex<HashMap<String, TestCancelLateConvergenceHookEntry>>> =
        OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) struct TestCancelLateConvergenceHookHandle {
    key: String,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
impl TestCancelLateConvergenceHookHandle {
    pub(crate) fn install(delegation_id: &str) -> Self {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        test_cancel_late_convergence_hooks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                delegation_id.to_owned(),
                TestCancelLateConvergenceHookEntry {
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                },
            );
        Self {
            key: delegation_id.to_owned(),
            entered,
            release,
        }
    }

    pub(crate) async fn wait_entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_waiters();
    }
}

#[cfg(test)]
impl Drop for TestCancelLateConvergenceHookHandle {
    fn drop(&mut self) {
        test_cancel_late_convergence_hooks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
        self.release.notify_waiters();
    }
}

#[cfg(test)]
async fn maybe_pause_cancel_late_convergence(delegation_id: &str) {
    let entry = test_cancel_late_convergence_hooks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(delegation_id);
    if let Some(entry) = entry {
        let wait_release = entry.release.notified();
        tokio::pin!(wait_release);
        wait_release.as_mut().enable();
        entry.entered.notify_one();
        wait_release.await;
    }
}

enum LateChatStopAckPersistOutcome {
    Applied {
        delegation_id: String,
        stop_failed_event: Option<(i64, crate::db::ChatEventRecord)>,
    },
    NoMatch,
    GenerationStale,
    PersistenceFailed,
}

fn persist_late_chat_stop_ack(
    state: &AppState,
    ack: &ChatStopAck,
    owner: Option<(&str, &str)>,
    now: i64,
) -> LateChatStopAckPersistOutcome {
    let applied = state.targets.with_generation_current(
        &ack.environment_id,
        ack.connection_generation,
        || state.store.apply_late_chat_stop_ack(ack, owner, now),
    );
    match applied {
        None => LateChatStopAckPersistOutcome::GenerationStale,
        Some(Err(_)) => LateChatStopAckPersistOutcome::PersistenceFailed,
        Some(Ok(None)) => LateChatStopAckPersistOutcome::NoMatch,
        Some(Ok(Some((delegation_id, stop_failed_event)))) => {
            LateChatStopAckPersistOutcome::Applied {
                delegation_id,
                stop_failed_event,
            }
        }
    }
}

fn apply_late_chat_stop_ack_side_effects(
    state: &AppState,
    outcome: &LateChatStopAckPersistOutcome,
) {
    match outcome {
        LateChatStopAckPersistOutcome::Applied {
            delegation_id,
            stop_failed_event,
        } => {
            if let Some((account_id, chat_event)) = stop_failed_event {
                broadcast_chat_record(state, *account_id, chat_event.clone());
            }
            let _ = state.delegation_updates.send(delegation_id.clone());
        }
        LateChatStopAckPersistOutcome::PersistenceFailed => {
            tracing::error!(
                error_category = "late_chat_stop_ack_persistence_failed",
                entry = "late_entry",
                "late chat stop ack persistence failed"
            );
        }
        LateChatStopAckPersistOutcome::NoMatch | LateChatStopAckPersistOutcome::GenerationStale => {
        }
    }
}

/// Shared Stage-3 settlement for one target, including post-timeout handoff
/// consumption. Returns the delegation IDs whose late ACK converged so the
/// caller can emit exactly one `delegation_updates` notification per target.
pub(crate) async fn settle_cancel_target_stage3(
    state: &AppState,
    cancel_id: &str,
    target_delegation_id: &str,
    input: CancelTargetSettlementInput,
    chat_stop_handoff: Option<ChatStopTimeoutHandoff>,
    now: i64,
) -> Result<Vec<String>, ()> {
    let timed_out = matches!(
        input,
        CancelTargetSettlementInput::ChatStopTransportError(CancelTransportFailure::Timeout)
    );
    let settled = match state.store.settle_cancel_operation_target(
        cancel_id,
        target_delegation_id,
        input,
        now,
    ) {
        Ok(settled) => settled,
        Err(_) => {
            tracing::error!(
                cancel_id = %cancel_id,
                delegation_id = %target_delegation_id,
                "cancel target settlement persistence failed"
            );
            return Err(());
        }
    };
    if let Some((account_id, chat_event)) = settled.stop_failed_event {
        broadcast_chat_record(state, account_id, chat_event);
    }
    let mut late_applied_ids = Vec::new();
    if timed_out && let Some(handoff) = &chat_stop_handoff {
        let retained = handoff.begin_settlement_consumption();
        #[cfg(test)]
        maybe_pause_cancel_target_settlement(&format!("matched-timeout:{target_delegation_id}"))
            .await;
        if let Some(ack) = retained {
            #[cfg(test)]
            maybe_pause_cancel_late_convergence(target_delegation_id).await;
            let outcome = persist_late_chat_stop_ack(
                state,
                &ack,
                Some((cancel_id, target_delegation_id)),
                now,
            );
            match outcome {
                LateChatStopAckPersistOutcome::Applied {
                    ref delegation_id,
                    ref stop_failed_event,
                } => {
                    if let Some((account_id, chat_event)) = stop_failed_event {
                        broadcast_chat_record(state, *account_id, chat_event.clone());
                    }
                    late_applied_ids.push(delegation_id.clone());
                }
                LateChatStopAckPersistOutcome::PersistenceFailed => {
                    tracing::error!(
                        cancel_id = %cancel_id,
                        delegation_id = %target_delegation_id,
                        error_category = "late_chat_stop_ack_persistence_failed",
                        "late chat stop ack persistence failed during HTTP handoff"
                    );
                    return Err(());
                }
                LateChatStopAckPersistOutcome::NoMatch
                | LateChatStopAckPersistOutcome::GenerationStale => {}
            }
        }
    }
    Ok(late_applied_ids)
}

async fn run_cancel_dispatch_and_settlement(
    state: AppState,
    cancel_id: String,
    requested_target_delegation_id: String,
    dispatch_plan: Vec<CancelDispatchItem>,
    chat_stop_handoffs: Arc<ChatStopTimeoutHandoffs>,
) -> Result<(), ()> {
    let mut join_set = tokio::task::JoinSet::new();
    for (idx, item) in dispatch_plan.into_iter().enumerate() {
        let targets = Arc::clone(&state.targets);
        let chat_stop_handoffs = Arc::clone(&chat_stop_handoffs);
        let op_cancel_id = cancel_id.clone();
        join_set.spawn(async move {
            match item {
                CancelDispatchItem::ChatStop {
                    delegation_id: target_dlg_id,
                    environment_id,
                    connection_generation,
                    expected_system_account,
                    session_id,
                    request_id,
                } => {
                    let stop = ChatStop {
                        message_type: CHAT_STOP_TYPE.to_owned(),
                        request_id,
                        session_id,
                        environment_id,
                        connection_generation,
                        expected_system_account: expected_system_account.clone(),
                    };
                    let chat_stop_handoff = chat_stop_handoffs.register(&stop);
                    let input = match targets
                        .stop_chat(connection_generation, &expected_system_account, stop)
                        .await
                    {
                        Ok(ack) => CancelTargetSettlementInput::ChatStopAck(ack.outcome),
                        Err(err) => CancelTargetSettlementInput::ChatStopTransportError(
                            map_target_error_to_cancel_transport(err),
                        ),
                    };
                    // Simulate timeout winning while the oneshot receiver is
                    // still alive. Keep real broker delivery and HTTP settlement.
                    #[cfg(test)]
                    let input = if matches!(input, CancelTargetSettlementInput::ChatStopAck(_))
                        && test_cancel_settlement_hooks()
                            .lock()
                            .unwrap()
                            .contains_key(&format!("matched-timeout:{target_dlg_id}"))
                    {
                        CancelTargetSettlementInput::ChatStopTransportError(
                            CancelTransportFailure::Timeout,
                        )
                    } else {
                        input
                    };
                    CancelDispatchOutcome {
                        idx,
                        target_delegation_id: target_dlg_id,
                        input,
                        chat_stop_handoff: Some(chat_stop_handoff),
                    }
                }
                CancelDispatchItem::DelegationCancel {
                    delegation_id: target_dlg_id,
                    environment_id,
                    connection_generation,
                    expected_system_account,
                    child_request_id,
                    child_session_id,
                    scope,
                } => {
                    let frame = DelegationCancel {
                        message_type: clowder_protocol::DELEGATION_CANCEL_TYPE.to_owned(),
                        cancel_id: op_cancel_id,
                        delegation_id: target_dlg_id.clone(),
                        child_request_id,
                        child_session_id,
                        environment_id,
                        connection_generation,
                        expected_system_account,
                        scope,
                    };
                    let input = match targets.send_delegation_cancel(frame).await {
                        Ok(ack) => CancelTargetSettlementInput::DelegationCancelAck {
                            outcome: ack.outcome,
                            error: ack.error,
                        },
                        Err(err) => CancelTargetSettlementInput::DelegationCancelTransportError(
                            map_target_error_to_cancel_transport(err),
                        ),
                    };
                    CancelDispatchOutcome {
                        idx,
                        target_delegation_id: target_dlg_id,
                        input,
                        chat_stop_handoff: None,
                    }
                }
            }
        });
    }

    let mut results = Vec::new();
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(entry) => results.push(entry),
            Err(_) => {
                tracing::error!(
                    cancel_id = %cancel_id,
                    "cancel dispatch task aborted unexpectedly"
                );
                return Err(());
            }
        }
    }
    // Settle in deterministic plan order; each target runs in its own atomic
    // IMMEDIATE transaction. Any write failure returns 500 (never stale Stage-2 snapshot).
    results.sort_by_key(|entry| entry.idx);
    let mut late_applied_ids = Vec::new();
    for outcome in results {
        let CancelDispatchOutcome {
            target_delegation_id,
            input,
            chat_stop_handoff,
            ..
        } = outcome;
        #[cfg(test)]
        maybe_pause_cancel_target_settlement(&target_delegation_id).await;
        let applied = settle_cancel_target_stage3(
            &state,
            &cancel_id,
            &target_delegation_id,
            input,
            chat_stop_handoff,
            auth::now_unix_secs(),
        )
        .await?;
        late_applied_ids.extend(applied);
    }

    notify_cancel_settlement(&state, requested_target_delegation_id, late_applied_ids);
    Ok(())
}

pub(crate) fn notify_cancel_settlement(
    state: &AppState,
    requested_target_delegation_id: String,
    late_applied_ids: Vec<String>,
) {
    // Merge the per-request settlement notification and any late handoff
    // convergence notification into exactly one send per delegation ID.
    let mut notified = HashSet::new();
    if notified.insert(requested_target_delegation_id.clone()) {
        let _ = state
            .delegation_updates
            .send(requested_target_delegation_id);
    }
    for delegation_id in late_applied_ids {
        if notified.insert(delegation_id.clone()) {
            let _ = state.delegation_updates.send(delegation_id);
        }
    }
}

pub(crate) async fn cancel_delegation_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(delegation_id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    // Precedence (locked by README/tests): browser CSRF & same-origin ->
    // query/path validation -> external Bearer `delegation + control_stop`
    // capability precheck (`403 forbidden`) -> required Idempotency-Key
    // (`400 invalid_idempotency_key`) -> bounded body size (`413 frame_too_large`)
    // -> JSON / expected_controller_epoch (`400 invalid_request`) -> IMMEDIATE tx.
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    if uri.query().is_some() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_query");
    }
    if !is_valid_delegation_id(&delegation_id) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_delegation");
    }
    // External Bearer requires both Delegation and ControlStop (also re-verified inside IMMEDIATE tx).
    // This security precheck MUST stay before Idempotency-Key and body parsing.
    if let AuthMethod::Bearer(bearer) = &context.method
        && (!bearer.effective_scope.contains(&Capability::Delegation)
            || !bearer.effective_scope.contains(&Capability::ControlStop))
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    let idempotency_key = match parse_required_idempotency_key(&headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    if headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|size| size > MAX_CANCEL_HTTP_BODY_BYTES)
    {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "frame_too_large");
    }
    let bytes = match axum::body::to_bytes(body, MAX_CANCEL_HTTP_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return error_response(StatusCode::PAYLOAD_TOO_LARGE, "frame_too_large"),
    };
    let Ok(payload) = serde_json::from_slice::<CancelDelegationHttpRequest>(&bytes) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if payload.expected_controller_epoch < 1 {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }

    // Stage 1 (no write lock): sample live connection generations & root supports_interrupt.
    let mut live = CancelLiveSnapshot::default();
    match state.store.list_cancel_subtree_env_hints(
        &delegation_id,
        context.account_id,
        payload.scope,
    ) {
        Ok(Some((root, env_ids))) => {
            for env_id in env_ids {
                if let Some(live_gen) = state.presence.current_generation(&env_id) {
                    live.env_generations.insert(env_id, live_gen);
                }
            }
            if let Some(&live_gen) = live.env_generations.get(&root.target_environment_id) {
                live.root_supports_interrupt = state.targets.supports_interrupt_for_session(
                    &root.target_environment_id,
                    live_gen,
                    &root.target_instance_id,
                    root.child_session_id.as_deref(),
                );
            }
        }
        Ok(None) => {}
        Err(err) => return delegation_db_error_response(err),
    }

    // Stage 2 (single IMMEDIATE tx): epoch CAS -> idempotency -> planning & persistence.
    let (kind, controller_id, token_id) = controller_from_auth_context(&context);
    let cancel_id = format!("can_{}", &auth::generate_token()[..24]);
    let begin_result = match state.store.begin_cancel_operation(
        BeginCancelParams {
            cancel_id: &cancel_id,
            account_id: context.account_id,
            target_delegation_id: &delegation_id,
            scope: payload.scope,
            expectation: ControllerExpectation {
                identity: ControllerIdentity {
                    kind,
                    id: &controller_id,
                },
                expected_epoch: Some(payload.expected_controller_epoch),
                bearer_token_id: token_id,
            },
            expected_controller_epoch: payload.expected_controller_epoch,
            idempotency_key: &idempotency_key,
        },
        &live,
        auth::now_unix_secs(),
    ) {
        Ok(res) => res,
        Err(BeginCancelError::CapabilityUnsupported) => {
            return error_response(StatusCode::UNPROCESSABLE_ENTITY, "capability_unsupported");
        }
        Err(BeginCancelError::Db(err)) => return delegation_db_error_response(err),
    };

    let (
        created_detail,
        turn_hint,
        cancelled_supplements_count,
        dispatch_plan,
        immediate_project_ids,
        stop_chat_event,
    ) = match begin_result {
        BeginCancelResult::IdempotentHit { detail, turn_hint } => {
            return cancel_detail_response(&detail, turn_hint, true, 0);
        }
        BeginCancelResult::Created {
            detail,
            turn_hint,
            cancelled_supplements_count,
            dispatch_plan,
            immediate_project_ids,
            stop_chat_event,
        } => (
            detail,
            turn_hint,
            cancelled_supplements_count,
            dispatch_plan,
            immediate_project_ids,
            stop_chat_event,
        ),
    };

    // Stage 3 (DB lock released): parent projections, stop_requested broadcast,
    // concurrent wire dispatch, and per-target atomic IMMEDIATE settlement.
    let now = auth::now_unix_secs();
    for project_id in immediate_project_ids {
        if let Ok(Some((delivered, Some(chat_event)))) = state
            .store
            .project_delegation_result_to_parent(&project_id, now)
        {
            broadcast_chat_record(&state, delivered.account_id, chat_event);
        }
    }
    if let Some((account_id, chat_event)) = stop_chat_event {
        broadcast_chat_record(&state, account_id, chat_event);
    }

    let settlement_result = if dispatch_plan.is_empty() {
        let _ = state
            .delegation_updates
            .send(created_detail.target_delegation_id.clone());
        Ok(())
    } else {
        let (settlement_tx, settlement_rx) = tokio::sync::oneshot::channel();
        let driver_state = state.clone();
        let cancel_id_for_driver = created_detail.cancel_id.clone();
        let requested_target = created_detail.target_delegation_id.clone();
        let driver_handoffs = Arc::clone(&state.chat_stop_handoffs);
        tokio::spawn(async move {
            let result = run_cancel_dispatch_and_settlement(
                driver_state,
                cancel_id_for_driver,
                requested_target,
                dispatch_plan,
                driver_handoffs,
            )
            .await;
            let _ = settlement_tx.send(result);
        });
        match settlement_rx.await {
            Ok(result) => result,
            Err(_) => {
                tracing::error!(
                    cancel_id = %created_detail.cancel_id,
                    "cancel settlement driver terminated unexpectedly"
                );
                Err(())
            }
        }
    };
    if settlement_result.is_err() {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
    }

    // Always re-read latest authoritative DB state after all settlements succeed.
    match state
        .store
        .read_cancel_operation_detail(&created_detail.cancel_id)
    {
        Ok(Some(latest)) => {
            cancel_detail_response(&latest, turn_hint, false, cancelled_supplements_count)
        }
        Ok(None) | Err(_) => {
            tracing::error!(
                cancel_id = %created_detail.cancel_id,
                "failed to re-read cancel operation after settlement"
            );
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

pub(crate) fn handle_delegation_cancel_ack(
    state: &AppState,
    conn_environment_id: &str,
    conn_generation: u64,
    pending: &crate::targets::DelegationCancelPendingResponses,
    ack: DelegationCancelAck,
) -> bool {
    if !validate_delegation_cancel_ack(&ack)
        || ack.environment_id != conn_environment_id
        || ack.connection_generation != conn_generation
    {
        return false;
    }
    if state
        .targets
        .complete_delegation_cancel(pending, ack.clone())
    {
        return true;
    }
    // No active Stage-3 waiter: late ACK after same-generation timeout.
    let now = auth::now_unix_secs();
    let _ = state
        .targets
        .with_generation_current(conn_environment_id, conn_generation, || {
            state.store.apply_late_delegation_cancel_ack(&ack, now)
        });
    false
}

pub(crate) async fn handle_chat_stop_ack(
    state: &AppState,
    conn_environment_id: &str,
    conn_system_account: &str,
    conn_generation: u64,
    pending: &crate::targets::StopPendingResponses,
    ack: ChatStopAck,
) -> bool {
    if !validate_chat_stop_ack(&ack)
        || ack.environment_id != conn_environment_id
        || ack.connection_generation != conn_generation
        || ack.expected_system_account != conn_system_account
    {
        return false;
    }
    match state
        .chat_stop_handoffs
        .route_ack(&state.targets, pending, &ack)
    {
        StopAckRoute::Delivered => {
            #[cfg(test)]
            maybe_pause_complete_stop_backup(&ack.request_id).await;
            true
        }
        StopAckRoute::Retained => false,
        StopAckRoute::Late => {
            let outcome = persist_late_chat_stop_ack(state, &ack, None, auth::now_unix_secs());
            apply_late_chat_stop_ack_side_effects(state, &outcome);
            false
        }
    }
}

pub(crate) fn controller_from_auth_context(
    context: &AuthContext,
) -> (DelegationPrincipalKind, String, Option<&str>) {
    match &context.method {
        AuthMethod::Browser(_) => (
            DelegationPrincipalKind::HttpBrowser,
            format!("account:{}", context.account_id),
            None,
        ),
        AuthMethod::Bearer(bearer) => (
            DelegationPrincipalKind::HttpToken,
            format!("token:{}", bearer.token_id),
            Some(bearer.token_id.as_str()),
        ),
    }
}

pub(crate) async fn takeover_delegation_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(delegation_id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    if uri.query().is_some() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_query");
    }
    if !is_valid_delegation_id(&delegation_id) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_delegation");
    }
    if let Some(cl) = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        && cl > MAX_TAKEOVER_HTTP_BODY_BYTES
    {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "frame_too_large");
    }
    let bytes = match axum::body::to_bytes(body, MAX_TAKEOVER_HTTP_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return error_response(StatusCode::PAYLOAD_TOO_LARGE, "frame_too_large"),
    };
    let Ok(payload) = serde_json::from_slice::<TakeoverPayload>(&bytes) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if payload.expected_controller_epoch < 1 {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let (kind, controller_id, token_id) = controller_from_auth_context(&context);
    // Lock order (v0.5 §6.3, ADR-0030): acquire `generation_gate` -> commit
    // SQLite `IMMEDIATE` takeover CAS -> release `generation_gate` -> update
    // handle outer-epoch invalidation index ONLY after DB CAS succeeds.
    // Handle store mutex is never held across `generation_gate`.
    let takeover_result = state.targets.with_generation_gate(|| {
        state.store.takeover_delegation(
            &delegation_id,
            context.account_id,
            ControllerIdentity {
                kind,
                id: &controller_id,
            },
            payload.expected_controller_epoch,
            token_id,
            auth::now_unix_secs(),
        )
    });
    match takeover_result {
        Ok(outcome) => {
            state
                .delegation_handles
                .record_outer_epoch(&outcome.delegation_id, outcome.controller_epoch);
            (
                StatusCode::OK,
                Json(json!({
                    "delegation_id": outcome.delegation_id,
                    "controller_kind": outcome.controller_kind.as_str(),
                    "controller_id": outcome.controller_id,
                    "controller_epoch": outcome.controller_epoch,
                    "previous_controller_kind": outcome.previous_controller_kind.as_str(),
                    "previous_controller_id": outcome.previous_controller_id,
                    "previous_epoch": outcome.previous_epoch,
                    "changed": outcome.changed,
                    "event_seq": outcome.event_seq,
                    "updated_at": outcome.updated_at,
                })),
            )
                .into_response()
        }
        Err(error) => delegation_db_error_response(error),
    }
}

fn delegation_db_error_code(err: &DelegationDbError) -> &'static str {
    match err {
        DelegationDbError::Unauthenticated => "unauthenticated",
        DelegationDbError::Forbidden => "forbidden",
        DelegationDbError::NotFound => "not_found",
        DelegationDbError::InvalidRequest => "invalid_request",
        DelegationDbError::BindingMismatch => "binding_mismatch",
        DelegationDbError::EnvironmentRevoked => "environment_revoked",
        DelegationDbError::ExecutionAccountMismatch => "execution_account_mismatch",
        DelegationDbError::IdempotencyConflict => "idempotency_conflict",
        DelegationDbError::RequestKeyConflict => "request_key_conflict",
        DelegationDbError::GenerationMismatch => "generation_mismatch",
        DelegationDbError::StaleControllerEpoch => "stale_controller_epoch",
        DelegationDbError::InvalidStateTransition => "invalid_state_transition",
        DelegationDbError::AlreadyTerminal => "already_terminal",
        DelegationDbError::DepthLimitExceeded | DelegationDbError::QuotaLimitExceeded => {
            "limit_exceeded"
        }
        DelegationDbError::EventConflict => "invalid_state_transition",
        DelegationDbError::Internal(_) => "internal_error",
    }
}

fn reference_verify_error_response(err: ReferenceVerifyError) -> Response {
    match err {
        ReferenceVerifyError::InvalidRequest => {
            error_response(StatusCode::BAD_REQUEST, "invalid_request")
        }
        ReferenceVerifyError::RequestConflict => {
            error_response(StatusCode::CONFLICT, "request_conflict")
        }
        ReferenceVerifyError::QueryFailed => {
            error_response(StatusCode::BAD_GATEWAY, "query_failed")
        }
    }
}

fn delegation_detail_json(delegation: &DelegationRecord, include_references: bool) -> Value {
    let result_summary: Value = delegation
        .result_summary_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<DelegationResultSummary>(raw).ok())
        .and_then(|summary| serde_json::to_value(summary).ok())
        .unwrap_or(Value::Null);
    let next_action = if delegation.state == DelegationState::Uncertain
        || delegation.result_delivery_state == DelegationResultDeliveryState::Uncertain
    {
        Value::String("get_delegation".to_owned())
    } else {
        Value::Null
    };
    let mut map = serde_json::Map::new();
    map.insert("delegation_id".into(), json!(delegation.id));
    map.insert(
        "parent_session_id".into(),
        json!(delegation.parent_session_id),
    );
    map.insert(
        "parent_delegation_id".into(),
        json!(delegation.parent_delegation_id),
    );
    map.insert(
        "root_delegation_id".into(),
        json!(delegation.root_delegation_id),
    );
    map.insert("depth".into(), json!(delegation.depth));
    map.insert("caller_kind".into(), json!(delegation.caller_kind.as_str()));
    map.insert("state".into(), json!(delegation.state.as_str()));
    map.insert(
        "uncertain_reason".into(),
        json!(delegation.uncertain_reason),
    );
    map.insert(
        "needs_verification".into(),
        json!(delegation.needs_verification),
    );
    map.insert("error_code".into(), json!(delegation.error_code));
    map.insert(
        "result_delivery_state".into(),
        json!(delegation.result_delivery_state.as_str()),
    );
    map.insert("result_summary".into(), result_summary);
    map.insert(
        "target_snapshot".into(),
        json!({
            "environment_id": delegation.target_environment_id,
            "instance_id": delegation.target_instance_id,
            "system_account": delegation.target_system_account,
            "directory": delegation.target_directory,
            "canonical_directory": delegation.target_canonical_directory,
            "provider_id": delegation.target_provider_id,
            "model_id": delegation.target_model_id,
            "variant": delegation.target_variant,
        }),
    );
    if include_references
        && let Ok(parsed) = parse_chat_references_json(&delegation.references_json)
        && let Ok(val) = serde_json::to_value(parsed)
    {
        map.insert("references".into(), val);
    }
    map.insert(
        "child_session_id".into(),
        json!(delegation.child_session_id),
    );
    map.insert(
        "child_request_id".into(),
        json!(delegation.child_request_id),
    );
    map.insert(
        "controller_kind".into(),
        json!(delegation.controller_kind.as_str()),
    );
    map.insert("controller_id".into(), json!(delegation.controller_id));
    map.insert(
        "controller_epoch".into(),
        json!(delegation.controller_epoch),
    );
    map.insert("next_action".into(), next_action);
    map.insert("created_at".into(), json!(delegation.created_at));
    map.insert("updated_at".into(), json!(delegation.updated_at));
    map.insert("terminal_at".into(), json!(delegation.terminal_at));
    map.insert(
        "result_delivered_at".into(),
        json!(delegation.result_delivered_at),
    );
    Value::Object(map)
}

const DELEGATION_ROOTS_DEFAULT_LIMIT: usize = 20;
const DELEGATION_ROOTS_MAX_LIMIT: usize = 100;

fn encode_roots_cursor(created_at: i64, id: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{created_at}:{id}").as_bytes())
}

fn decode_roots_cursor(raw: &str) -> Result<(i64, String), &'static str> {
    use base64::Engine as _;
    if raw.is_empty() || raw.len() > 256 {
        return Err("invalid_cursor");
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw.as_bytes())
        .map_err(|_| "invalid_cursor")?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "invalid_cursor")?;
    let (created_raw, id) = text.split_once(':').ok_or("invalid_cursor")?;
    if !is_valid_delegation_id(id) {
        return Err("invalid_cursor");
    }
    let created_at = created_raw.parse::<i64>().map_err(|_| "invalid_cursor")?;
    Ok((created_at, id.to_owned()))
}

struct DelegationRootsQuery {
    limit: usize,
    cursor: Option<(i64, String)>,
}

fn parse_delegation_roots_query(query: Option<&str>) -> Result<DelegationRootsQuery, &'static str> {
    let mut limit: Option<usize> = None;
    let mut raw_cursor: Option<&str> = None;
    let mut seen_keys: HashSet<&str> = HashSet::new();
    if let Some(query) = query
        && !query.is_empty()
    {
        for pair in query.split('&') {
            let Some((key, value)) = pair.split_once('=') else {
                return Err("invalid_query");
            };
            if !seen_keys.insert(key) {
                return Err("invalid_query");
            }
            match key {
                "limit" => {
                    let parsed = value.parse::<usize>().map_err(|_| "invalid_limit")?;
                    if !(1..=DELEGATION_ROOTS_MAX_LIMIT).contains(&parsed) {
                        return Err("invalid_limit");
                    }
                    limit = Some(parsed);
                }
                "cursor" => {
                    raw_cursor = Some(value);
                }
                _ => return Err("invalid_query"),
            }
        }
    }
    let cursor = match raw_cursor {
        Some(raw) => Some(decode_roots_cursor(raw)?),
        None => None,
    };
    Ok(DelegationRootsQuery {
        limit: limit.unwrap_or(DELEGATION_ROOTS_DEFAULT_LIMIT),
        cursor,
    })
}

fn queued_supplement_json(record: &DelegationQueuedSupplementRecord) -> Value {
    json!({
        "queue_id": record.queue_id,
        "seq": record.seq,
        "state": record.state,
        "text": record.text,
        "controller_epoch": record.controller_epoch,
        "error_code": record.error_code,
        "materialized_request_id": record.materialized_request_id,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

fn cancel_operation_json(record: &DelegationCancelOperationRecord) -> Value {
    json!({
        "cancel_id": record.cancel_id,
        "scope": record.scope,
        "status": record.status,
        "expected_controller_epoch": record.expected_controller_epoch,
        "error_code": record.error_code,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "targets": record.targets.iter().map(|target| json!({
            "delegation_id": target.delegation_id,
            "outcome": target.outcome,
        })).collect::<Vec<_>>(),
    })
}

fn delegation_read_node_json(node: &DelegationReadNode, include_references: bool) -> Value {
    let mut value = delegation_detail_json(&node.delegation, include_references);
    if let Some(map) = value.as_object_mut() {
        map.insert(
            "queued_supplements".into(),
            Value::Array(
                node.queued_supplements
                    .iter()
                    .map(queued_supplement_json)
                    .collect(),
            ),
        );
        map.insert(
            "cancel_operations".into(),
            Value::Array(
                node.cancel_operations
                    .iter()
                    .map(cancel_operation_json)
                    .collect(),
            ),
        );
        map.insert(
            "children".into(),
            Value::Array(
                node.children
                    .iter()
                    .map(|child| delegation_read_node_json(child, include_references))
                    .collect(),
            ),
        );
    }
    value
}

fn delegation_http_status(delegation: &DelegationRecord) -> StatusCode {
    if delegation.state.is_terminal() {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    }
}

fn delegation_detail_response(delegation: &DelegationRecord, include_references: bool) -> Response {
    (
        delegation_http_status(delegation),
        Json(delegation_detail_json(delegation, include_references)),
    )
        .into_response()
}

struct AuthoritativeTargetResolution {
    key: DirectoryCatalogKey,
    canonical_directory: String,
    generation: u64,
    revision: u64,
    digest: [u8; 32],
    tool: String,
    tool_source: ResolvedTargetToolSource,
    capabilities: ResolvedTargetCapabilities,
    selected_member: CatalogModelMember,
    resolved_target: ResolvedTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelegationProbeError {
    NotFound,
    EnvironmentRevoked,
    EnvironmentOffline,
    ExecutionAccountMismatch,
    EnvironmentMismatch,
    TargetUnavailable,
    ModelUnavailable,
    CapabilityUnsupported,
    GenerationMismatch,
    LimitExceeded { retry_after_secs: u64 },
    Internal,
}

impl DelegationProbeError {
    fn http_response(self) -> Response {
        match self {
            Self::NotFound => error_response(StatusCode::NOT_FOUND, "not_found"),
            Self::EnvironmentRevoked => error_response(StatusCode::CONFLICT, "environment_revoked"),
            Self::EnvironmentOffline => error_response(StatusCode::CONFLICT, "environment_offline"),
            Self::ExecutionAccountMismatch => {
                error_response(StatusCode::CONFLICT, "execution_account_mismatch")
            }
            Self::EnvironmentMismatch => {
                error_response(StatusCode::CONFLICT, "environment_mismatch")
            }
            Self::TargetUnavailable => error_response(StatusCode::CONFLICT, "target_unavailable"),
            Self::ModelUnavailable => {
                error_response(StatusCode::UNPROCESSABLE_ENTITY, "model_unavailable")
            }
            Self::CapabilityUnsupported => {
                error_response(StatusCode::UNPROCESSABLE_ENTITY, "capability_unsupported")
            }
            Self::GenerationMismatch => error_response(StatusCode::CONFLICT, "generation_mismatch"),
            Self::LimitExceeded { retry_after_secs } => delegation_rate_limited(retry_after_secs),
            Self::Internal => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        }
    }

    fn wss_code(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::EnvironmentRevoked => "environment_revoked",
            Self::EnvironmentOffline => "environment_offline",
            Self::ExecutionAccountMismatch => "execution_account_mismatch",
            Self::EnvironmentMismatch => "environment_mismatch",
            Self::TargetUnavailable | Self::ModelUnavailable => "target_unavailable",
            Self::CapabilityUnsupported => "capability_unsupported",
            Self::GenerationMismatch => "generation_mismatch",
            Self::LimitExceeded { .. } => "limit_exceeded",
            Self::Internal => "internal_error",
        }
    }

    fn retry_after_secs(self) -> Option<u64> {
        match self {
            Self::LimitExceeded { retry_after_secs } => Some(retry_after_secs.max(1)),
            _ => None,
        }
    }
}

/// Unified authoritative target resolver (v0.5 §5.1–§5.3), shared by HTTP
/// resolve, HTTP legacy `target` create, HTTP `target_handle` create, WSS
/// `delegation_target_resolve`, and WSS `delegate_task` (`target` / `target_handle`).
///
/// Runs completely outside any handle mutex, `generation_gate`, or SQLite
/// transaction during network I/O. Every failure, malformed projection,
/// over-limit catalog, timeout, or cancellation advances the directory catalog
/// pointer revision and clears the cached value via a synchronous drop guard.
async fn resolve_authoritative_target(
    state: &AppState,
    account_id: i64,
    target: &DelegationTargetSpec,
) -> Result<AuthoritativeTargetResolution, DelegationProbeError> {
    let record = match state
        .store
        .find_directory_for_account(&target.environment_id, account_id)
    {
        Ok(Some(record)) => record,
        Ok(None) => return Err(DelegationProbeError::NotFound),
        Err(_) => return Err(DelegationProbeError::Internal),
    };
    match record.identity_status.as_deref() {
        Some("active") => {}
        Some("revoked") => return Err(DelegationProbeError::EnvironmentRevoked),
        _ => return Err(DelegationProbeError::TargetUnavailable),
    }
    if record.system_account != target.system_account {
        return Err(DelegationProbeError::ExecutionAccountMismatch);
    }
    let Some(live_generation) = state.presence.current_generation(&record.id) else {
        return Err(DelegationProbeError::EnvironmentOffline);
    };
    if state
        .targets
        .daemon_capabilities(&record.id, live_generation)
        .is_ok_and(|caps| caps.windows_direct_chat)
    {
        return Err(DelegationProbeError::CapabilityUnsupported);
    }
    let Some(_probe_permit) = state.targets.try_acquire_delegation_probe_permit() else {
        return Err(DelegationProbeError::LimitExceeded {
            retry_after_secs: 1,
        });
    };

    let key = DirectoryCatalogKey {
        environment_id: record.id.clone(),
        connection_generation: live_generation,
        instance_id: target.instance_id.clone(),
        requested_directory: target.directory.clone(),
    };
    // Synchronous drop guard: if this future is cancelled or unwinds before
    // publishing, Drop acquires `generation_gate`, advances revision, and
    // writes an invalid pointer immediately (v0.5 §5.2).
    let mut invalidation_guard =
        DirectoryProbeInvalidationGuard::new(Arc::clone(&state.targets), key.clone());

    let (generation, response, capabilities_wire, capabilities_rejected) = match state
        .targets
        .check_directory_wire(
            &record.id,
            &target.instance_id,
            &target.directory,
            live_generation,
            &record.system_account,
        )
        .await
    {
        Ok(result) => result,
        Err(TargetError::GenerationMismatch) => {
            state.targets.publish_directory_catalog_invalid(&key);
            invalidation_guard.disarm();
            return Err(DelegationProbeError::GenerationMismatch);
        }
        Err(TargetError::Unavailable) => {
            state.targets.publish_directory_catalog_invalid(&key);
            invalidation_guard.disarm();
            return Err(DelegationProbeError::EnvironmentOffline);
        }
        Err(TargetError::ConcurrencyLimit) => {
            state.targets.publish_directory_catalog_invalid(&key);
            invalidation_guard.disarm();
            return Err(DelegationProbeError::LimitExceeded {
                retry_after_secs: 1,
            });
        }
        Err(_) => {
            state
                .targets
                .publish_directory_catalog_invalid_and_clear_instance(
                    &key,
                    &record.id,
                    live_generation,
                    &target.instance_id,
                );
            invalidation_guard.disarm();
            return Err(DelegationProbeError::TargetUnavailable);
        }
    };

    if generation != live_generation
        || state.presence.current_generation(&record.id) != Some(generation)
    {
        state
            .targets
            .publish_directory_catalog_invalid_and_clear_instance(
                &key,
                &record.id,
                generation,
                &target.instance_id,
            );
        invalidation_guard.disarm();
        return Err(DelegationProbeError::GenerationMismatch);
    }

    // Tri-state capabilities contract (v0.5 §5.1): PresentInvalid is
    // unconditionally rejected with `capability_unsupported` regardless of
    // `response.ok`, directory errors, over-limit catalogs, or any
    // same-generation catalog tool cache.
    if capabilities_rejected || capabilities_wire.is_present_invalid() {
        state
            .targets
            .publish_directory_catalog_invalid_and_block_instance(
                &key,
                &record.id,
                generation,
                &target.instance_id,
            );
        invalidation_guard.disarm();
        return Err(DelegationProbeError::CapabilityUnsupported);
    }
    if let TargetCapabilitiesWire::PresentValid(projection) = &capabilities_wire
        && (!is_known_tool(&projection.tool)
            || state.targets.instance_tool_mismatches_projection(
                &record.id,
                generation,
                &target.instance_id,
                &projection.tool,
            )
            || ResolvedTargetCapabilities::from_projection(projection).is_err())
    {
        state
            .targets
            .publish_directory_catalog_invalid_and_block_instance(
                &key,
                &record.id,
                generation,
                &target.instance_id,
            );
        invalidation_guard.disarm();
        return Err(DelegationProbeError::CapabilityUnsupported);
    }

    if !response.ok {
        let code = classify_target_error(response.error.as_deref());
        if code == "concurrency_limit_exceeded" {
            state.targets.publish_directory_catalog_invalid(&key);
            invalidation_guard.disarm();
            return Err(DelegationProbeError::LimitExceeded {
                retry_after_secs: 1,
            });
        }
        if code != "invalid_directory" {
            state
                .targets
                .publish_directory_catalog_invalid_and_clear_instance(
                    &key,
                    &record.id,
                    generation,
                    &target.instance_id,
                );
        } else {
            state.targets.publish_directory_catalog_invalid(&key);
        }
        invalidation_guard.disarm();
        return match code {
            "execution_account_mismatch" => Err(DelegationProbeError::ExecutionAccountMismatch),
            "environment_mismatch" => Err(DelegationProbeError::EnvironmentMismatch),
            _ => Err(DelegationProbeError::TargetUnavailable),
        };
    }

    let Some(canonical_directory) = response
        .canonical_directory
        .clone()
        .filter(|value| valid_canonical_directory(value) && is_valid_canonical_directory(value))
    else {
        state
            .targets
            .publish_directory_catalog_invalid_and_clear_instance(
                &key,
                &record.id,
                generation,
                &target.instance_id,
            );
        invalidation_guard.disarm();
        return Err(DelegationProbeError::TargetUnavailable);
    };

    let (verified_tool, tool_source, capabilities_presence, resolved_caps) =
        match &capabilities_wire {
            TargetCapabilitiesWire::PresentValid(projection) => {
                let Ok(caps) = ResolvedTargetCapabilities::from_projection(projection) else {
                    state
                        .targets
                        .publish_directory_catalog_invalid_and_block_instance(
                            &key,
                            &record.id,
                            generation,
                            &target.instance_id,
                        );
                    invalidation_guard.disarm();
                    return Err(DelegationProbeError::CapabilityUnsupported);
                };
                (
                    projection.tool.clone(),
                    ResolvedTargetToolSource::Projection,
                    CatalogCapabilitiesPresence::PresentValid,
                    caps,
                )
            }
            TargetCapabilitiesWire::Absent => {
                let Some(cached_tool) = state.targets.catalog_tool_for_instance(
                    &record.id,
                    generation,
                    &target.instance_id,
                ) else {
                    state.targets.publish_directory_catalog_invalid(&key);
                    invalidation_guard.disarm();
                    return Err(DelegationProbeError::CapabilityUnsupported);
                };
                (
                    cached_tool,
                    ResolvedTargetToolSource::CatalogCache,
                    CatalogCapabilitiesPresence::Absent,
                    ResolvedTargetCapabilities::all_blocked_catalog_cache(),
                )
            }
            TargetCapabilitiesWire::PresentInvalid(_) => unreachable!("handled above"),
        };

    if validate_model_catalog(&response).is_err() {
        state
            .targets
            .publish_directory_catalog_invalid_and_clear_instance(
                &key,
                &record.id,
                generation,
                &target.instance_id,
            );
        invalidation_guard.disarm();
        return Err(DelegationProbeError::TargetUnavailable);
    }

    // Enforce bounded directory snapshot limits (v0.5 §4.1 & §6.2):
    // <= 256 models, <= 32 variants/model, <= 64 KiB/snapshot, <= 8 MiB total.
    if response.models.len() > MAX_CATALOG_MODELS_PER_SNAPSHOT {
        state.targets.publish_directory_catalog_invalid(&key);
        invalidation_guard.disarm();
        return Err(DelegationProbeError::LimitExceeded {
            retry_after_secs: 60,
        });
    }
    let mut members: Vec<CatalogModelMember> = Vec::with_capacity(response.models.len());
    for model in &response.models {
        if model.variants.len() > MAX_CATALOG_VARIANTS_PER_MODEL {
            state.targets.publish_directory_catalog_invalid(&key);
            invalidation_guard.disarm();
            return Err(DelegationProbeError::LimitExceeded {
                retry_after_secs: 60,
            });
        }
        if model.variants.is_empty() {
            members.push(CatalogModelMember {
                provider_id: model.provider_id.clone(),
                model_id: model.id.clone(),
                variant: String::new(),
            });
        } else {
            for variant in &model.variants {
                members.push(CatalogModelMember {
                    provider_id: model.provider_id.clone(),
                    model_id: model.id.clone(),
                    variant: variant.clone(),
                });
            }
        }
    }
    members.sort_unstable();
    members.dedup();

    let estimated_bytes = DirectoryCatalogSnapshot::estimate_bytes(
        &key,
        &canonical_directory,
        &verified_tool,
        &members,
    );
    if estimated_bytes > MAX_CATALOG_SNAPSHOT_BYTES {
        state.targets.publish_directory_catalog_invalid(&key);
        invalidation_guard.disarm();
        return Err(DelegationProbeError::LimitExceeded {
            retry_after_secs: 60,
        });
    }

    if !response.supports_delegation {
        state
            .targets
            .publish_directory_catalog_invalid_and_set_delegation_false(
                &key,
                &record.id,
                generation,
                &target.instance_id,
                response.interactions.clone(),
                response.supports_interrupt,
                response.capabilities.clone(),
            );
        invalidation_guard.disarm();
        return Err(DelegationProbeError::CapabilityUnsupported);
    }

    let selected_member = CatalogModelMember {
        provider_id: target.provider_id.clone(),
        model_id: target.model_id.clone(),
        variant: target.variant.clone(),
    };
    if members.binary_search(&selected_member).is_err() {
        state
            .targets
            .publish_directory_catalog_invalid_and_clear_instance(
                &key,
                &record.id,
                generation,
                &target.instance_id,
            );
        invalidation_guard.disarm();
        return Err(DelegationProbeError::ModelUnavailable);
    }

    let Ok(digest) = compute_catalog_digest_bytes(CatalogDigestInput {
        environment_id: &record.id,
        connection_generation: generation,
        instance_id: &target.instance_id,
        requested_directory: &target.directory,
        canonical_directory: &canonical_directory,
        tool: &verified_tool,
        supports_delegation: true,
        capabilities_presence,
        capabilities: &resolved_caps,
        members: &members,
    }) else {
        state
            .targets
            .publish_directory_catalog_invalid_and_clear_instance(
                &key,
                &record.id,
                generation,
                &target.instance_id,
            );
        invalidation_guard.disarm();
        return Err(DelegationProbeError::CapabilityUnsupported);
    };
    let digest_hex = encode_hex_lower(&digest);

    let resolved_target = ResolvedTarget {
        environment_id: record.id.clone(),
        instance_id: target.instance_id.clone(),
        system_account: record.system_account.clone(),
        directory: target.directory.clone(),
        canonical_directory: canonical_directory.clone(),
        provider_id: target.provider_id.clone(),
        model_id: target.model_id.clone(),
        variant: target.variant.clone(),
        tool: verified_tool.clone(),
        status: ResolvedTargetStatus::Online,
        connection_generation: generation,
        catalog_digest: digest_hex.clone(),
        supports_delegation: true,
        capabilities: resolved_caps,
    };
    if validate_resolved_target(&resolved_target).is_err() {
        state
            .targets
            .publish_directory_catalog_invalid_and_clear_instance(
                &key,
                &record.id,
                generation,
                &target.instance_id,
            );
        invalidation_guard.disarm();
        return Err(DelegationProbeError::CapabilityUnsupported);
    }

    let snapshot = DirectoryCatalogSnapshot {
        canonical_directory: canonical_directory.clone(),
        revision: 0,
        digest,
        digest_hex,
        tool: verified_tool.clone(),
        tool_source,
        supports_delegation: true,
        capabilities_presence,
        capabilities: resolved_caps,
        members,
        estimated_bytes,
    };

    let revision = match state
        .targets
        .publish_directory_catalog_valid_with_capabilities(
            key.clone(),
            snapshot,
            response.interactions.clone(),
            response.supports_interrupt,
            response.capabilities.clone(),
        ) {
        Ok(rev) => {
            invalidation_guard.disarm();
            rev
        }
        Err(CatalogPublishError::GenerationMismatch) => {
            invalidation_guard.disarm();
            return Err(DelegationProbeError::GenerationMismatch);
        }
        Err(CatalogPublishError::LimitExceeded) => {
            invalidation_guard.disarm();
            return Err(DelegationProbeError::LimitExceeded {
                retry_after_secs: 60,
            });
        }
        Err(CatalogPublishError::CapabilityUnsupported) => {
            invalidation_guard.disarm();
            return Err(DelegationProbeError::CapabilityUnsupported);
        }
    };

    Ok(AuthoritativeTargetResolution {
        key,
        canonical_directory,
        generation,
        revision,
        digest,
        tool: verified_tool,
        tool_source,
        capabilities: resolved_caps,
        selected_member,
        resolved_target,
    })
}

fn map_directory_verify_error_to_db(err: DirectoryCatalogVerifyError) -> DelegationDbError {
    match err {
        DirectoryCatalogVerifyError::GenerationMismatch => DelegationDbError::GenerationMismatch,
        DirectoryCatalogVerifyError::CapabilityUnsupported => {
            DelegationDbError::InvalidStateTransition
        }
        DirectoryCatalogVerifyError::ModelUnavailable => DelegationDbError::InvalidRequest,
    }
}

/// Re-verify live target environment persistence record inside `generation_gate`
/// right before SQLite `IMMEDIATE` delegation creation.
fn verify_target_env_active_in_gate(
    state: &AppState,
    account_id: i64,
    target_environment_id: &str,
    expected_system_account: &str,
) -> Result<(), DelegationDbError> {
    let record = state
        .store
        .find_directory_for_account(target_environment_id, account_id)
        .map_err(|_| DelegationDbError::Internal("target lookup failed".into()))?;
    let Some(record) = record else {
        return Err(DelegationDbError::NotFound);
    };
    match record.identity_status.as_deref() {
        Some("active") => {}
        Some("revoked") => return Err(DelegationDbError::EnvironmentRevoked),
        _ => return Err(DelegationDbError::GenerationMismatch),
    }
    if record.system_account != expected_system_account {
        return Err(DelegationDbError::ExecutionAccountMismatch);
    }
    Ok(())
}

/// Build a `HandleRecord` from an authoritative target resolution and caller
/// binding.
#[allow(clippy::too_many_arguments)]
fn build_handle_record(
    account_id: i64,
    caller_kind: DelegationPrincipalKind,
    caller_id: String,
    parent_session_id: String,
    parent_environment_id: Option<String>,
    outer_delegation_id: Option<String>,
    outer_controller_epoch: Option<i64>,
    target: &DelegationTargetSpec,
    resolution: &AuthoritativeTargetResolution,
    now: i64,
) -> HandleRecord {
    let fingerprint_base = HandleRecord::compute_fingerprint_base(
        &parent_session_id,
        target,
        &resolution.canonical_directory,
    );
    HandleRecord {
        account_id,
        caller_kind,
        caller_id,
        parent_session_id,
        parent_environment_id,
        outer_delegation_id,
        outer_controller_epoch,
        environment_id: target.environment_id.clone(),
        instance_id: target.instance_id.clone(),
        system_account: target.system_account.clone(),
        directory: target.directory.clone(),
        canonical_directory: resolution.canonical_directory.clone(),
        provider_id: target.provider_id.clone(),
        model_id: target.model_id.clone(),
        variant: target.variant.clone(),
        tool: resolution.tool.clone(),
        capabilities: resolution.capabilities,
        tool_source: resolution.tool_source,
        connection_generation: resolution.generation,
        catalog_revision: resolution.revision,
        catalog_digest: resolution.digest,
        issued_at: now,
        expires_at: now.saturating_add(DELEGATION_HANDLE_TTL_SECS),
        used_at: None,
        redeeming_at: None,
        fingerprint_base,
    }
}

/// `POST /api/delegations/target/resolve` (S5 #195).
pub(crate) async fn resolve_delegation_target_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    // 1. Auth & CSRF / Bearer scope pre-check.
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    if uri.query().is_some() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_query");
    }
    if let Some(bearer) = context.bearer()
        && (!bearer.effective_scope.contains(&Capability::Delegation)
            || !bearer.effective_scope.contains(&Capability::WriteSessions))
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    let expected_controller_epoch = match parse_optional_controller_epoch(&headers) {
        Ok(epoch) => epoch,
        Err(response) => return response,
    };

    // 2. Bounded body size.
    let bytes = match read_bounded_http_body(&headers, body, MAX_RESOLVE_HTTP_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };

    // 3. Strict JSON body (`deny_unknown_fields`).
    let payload: ResolveDelegationTargetHttpRequest = match serde_json::from_slice(&bytes) {
        Ok(payload) => payload,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    if !is_valid_delegation_id(&payload.parent_session_id) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if payload.target.directory.len() > MAX_DELEGATION_DIRECTORY_BYTES {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "limit_exceeded");
    }
    if let Err(code) = validate_delegation_target_spec(&payload.target) {
        let status = if code == "limit_exceeded" {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::BAD_REQUEST
        };
        return error_response(status, code);
    }

    // 4. Owner capability, parent session ownership, and controller/epoch check.
    match state
        .store
        .account_has_capability(context.account_id, Capability::Delegation)
    {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::FORBIDDEN, "forbidden"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
    let parent_session = match state
        .store
        .find_chat_session_for_account(&payload.parent_session_id, context.account_id)
    {
        Ok(Some(session)) => session,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    if !state.targets.permits_delegation_parent(&parent_session) {
        return DelegationProbeError::CapabilityUnsupported.http_response();
    }
    let (caller_kind, caller_id, bearer_token_id) = controller_from_auth_context(&context);
    let now = state.delegation_handles.now();
    let initial_outer = match state.store.check_session_controller_access(
        &parent_session.id,
        context.account_id,
        Some(ControllerExpectation {
            identity: ControllerIdentity {
                kind: caller_kind,
                id: &caller_id,
            },
            expected_epoch: expected_controller_epoch,
            bearer_token_id,
        }),
        now,
    ) {
        Ok(outer) => outer,
        Err(err) => return delegation_db_error_response(err),
    };

    // 5. Shared rate ledger (account 30/60s, parent 8/60s).
    if let Err(retry_after_secs) = state
        .delegation_handles
        .check_and_record_rate(context.account_id, &payload.parent_session_id)
    {
        return delegation_rate_limited(retry_after_secs);
    }

    // 6. Authoritative target probe & catalog snapshot publication.
    let resolution =
        match resolve_authoritative_target(&state, context.account_id, &payload.target).await {
            Ok(res) => res,
            Err(err) => return err.http_response(),
        };

    // 7. Re-read outer delegation/controller right before issuing handle (v0.5 §4.2).
    let issue_now = state.delegation_handles.now();
    let verified_outer = match state.store.check_session_controller_access(
        &parent_session.id,
        context.account_id,
        Some(ControllerExpectation {
            identity: ControllerIdentity {
                kind: caller_kind,
                id: &caller_id,
            },
            expected_epoch: initial_outer
                .as_ref()
                .map(|o| o.controller_epoch)
                .or(expected_controller_epoch),
            bearer_token_id,
        }),
        issue_now,
    ) {
        Ok(outer) => outer,
        Err(err) => return delegation_db_error_response(err),
    };
    if initial_outer.as_ref().map(|o| (&o.id, o.controller_epoch))
        != verified_outer.as_ref().map(|o| (&o.id, o.controller_epoch))
    {
        return error_response(StatusCode::CONFLICT, "stale_controller_epoch");
    }

    if !state.targets.permits_delegation_parent(&parent_session) {
        return DelegationProbeError::CapabilityUnsupported.http_response();
    }
    let record = build_handle_record(
        context.account_id,
        caller_kind,
        caller_id,
        payload.parent_session_id,
        None,
        verified_outer.as_ref().map(|o| o.id.clone()),
        verified_outer.as_ref().map(|o| o.controller_epoch),
        &payload.target,
        &resolution,
        issue_now,
    );
    let (handle, expires_at) = match state.delegation_handles.insert_record(record) {
        Ok(res) => res,
        Err(err) => return err.http_response(),
    };

    let mut response = (
        StatusCode::OK,
        Json(json!({
            "target_handle": handle,
            "expires_at": expires_at as u64,
            "resolved_target": resolution.resolved_target,
        })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Dispatch `delegation_submit` for a newly created `submitting` delegation,
/// settle ACK / failure / uncertain without ever replaying, and optionally wait
/// for terminal completion up to `wait_timeout_secs`.
async fn dispatch_and_maybe_wait(
    state: &AppState,
    delegation: DelegationRecord,
    manual_interactions: bool,
    wait_timeout_secs: u64,
) -> (DelegationRecord, bool) {
    let references: Vec<DelegationChatReferenceWire> =
        parse_chat_references_json(&delegation.references_json)
            .unwrap_or_default()
            .into_iter()
            .map(DelegationChatReferenceWire::from)
            .collect();
    let submit = DelegationSubmit {
        manual_interactions,
        message_type: DELEGATION_SUBMIT_TYPE.to_owned(),
        delegation_id: delegation.id.clone(),
        child_request_id: delegation.child_request_id.clone(),
        child_session_id: delegation.reserved_child_session_id.clone(),
        parent_session_id: delegation.parent_session_id.clone(),
        environment_id: delegation.target_environment_id.clone(),
        instance_id: delegation.target_instance_id.clone(),
        directory: delegation.target_canonical_directory.clone(),
        expected_system_account: delegation.target_system_account.clone(),
        connection_generation: delegation.target_connection_generation,
        allow_create_session: true,
        provider_id: delegation.target_provider_id.clone(),
        model_id: delegation.target_model_id.clone(),
        variant: delegation.target_variant.clone(),
        task_text: delegation.task_text.clone(),
        references,
    };

    let mut updates = state.delegation_updates.subscribe();
    let now = auth::now_unix_secs();
    let result = state
        .targets
        .send_delegation_submit_and_settle(submit, |ack| {
            if ack.ok {
                state.store.confirm_delegation_child_session(
                    &delegation.id,
                    &delegation.child_request_id,
                    &delegation.reserved_child_session_id,
                    delegation.target_connection_generation,
                    now,
                )
            } else {
                state.store.fail_delegation_submit(
                    &delegation.id,
                    &delegation.child_request_id,
                    delegation.target_connection_generation,
                    ack.error.as_deref().unwrap_or("target_unavailable"),
                    now,
                )
            }
        })
        .await;
    let mut current = match result {
        Ok((ack, settled)) if ack.ok => {
            state.targets.set_capabilities(
                &delegation.target_environment_id,
                delegation.target_connection_generation,
                &delegation.target_instance_id,
                ack.interactions,
                ack.supports_interrupt,
            );
            state.targets.set_delegation_capability(
                &delegation.target_environment_id,
                delegation.target_connection_generation,
                &delegation.target_instance_id,
                ack.supports_delegation,
            );
            match settled {
                Ok(updated) => updated,
                Err(_) => state
                    .store
                    .mark_delegation_lifecycle_uncertain(
                        &delegation.id,
                        "session_binding_changed",
                        now,
                    )
                    .ok()
                    .flatten()
                    .unwrap_or(delegation),
            }
        }
        Ok((_, settled)) => {
            let updated = settled.unwrap_or(delegation);
            if let Ok(Some((delivered, chat_event))) = state
                .store
                .project_delegation_result_to_parent(&updated.id, now)
            {
                if let Some(chat_event) = chat_event {
                    broadcast_chat_record(state, delivered.account_id, chat_event);
                }
                delivered
            } else {
                updated
            }
        }
        Err(TargetError::Timeout) => state
            .store
            .mark_delegation_lifecycle_uncertain(&delegation.id, "submit_timeout", now)
            .ok()
            .flatten()
            .unwrap_or(delegation),
        Err(_) => state
            .store
            .mark_delegation_lifecycle_uncertain(&delegation.id, "target_disconnected", now)
            .ok()
            .flatten()
            .unwrap_or(delegation),
    };

    if current.state.is_terminal() || wait_timeout_secs == 0 {
        return (current, false);
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_timeout_secs);
    loop {
        if let Ok(Some(latest)) = state
            .store
            .find_delegation_for_account(&current.id, current.account_id)
        {
            current = latest;
            if current.state.is_terminal() {
                return (current, false);
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return (current, true);
        }
        match tokio::time::timeout(remaining, updates.recv()).await {
            Ok(Ok(id)) if id == current.id => continue,
            Ok(Ok(_)) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return (current, true),
            Err(_) => return (current, true),
        }
    }
}

/// Branch B: `POST /api/delegations`.
pub(crate) async fn create_delegation_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    // 1. Auth & CSRF / Bearer scope pre-check.
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    if let Some(bearer) = context.bearer()
        && (!bearer.effective_scope.contains(&Capability::Delegation)
            || !bearer.effective_scope.contains(&Capability::WriteSessions))
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    let expected_controller_epoch = match parse_optional_controller_epoch(&headers) {
        Ok(epoch) => epoch,
        Err(response) => return response,
    };

    // 2. Body size limit (81,920 B -> 413 frame_too_large).
    if let Some(cl) = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        && cl > MAX_DELEGATION_HTTP_BODY_BYTES
    {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "frame_too_large");
    }
    let bytes = match axum::body::to_bytes(body, MAX_DELEGATION_HTTP_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return error_response(StatusCode::PAYLOAD_TOO_LARGE, "frame_too_large"),
    };

    // 3. Required Idempotency-Key header.
    let request_key = match parse_required_idempotency_key(&headers) {
        Ok(key) => key,
        Err(response) => return response,
    };

    // 4. Strict JSON body deserialization (deny_unknown_fields + ChatReferenceHttp).
    let payload: CreateDelegationHttpRequest = match serde_json::from_slice(&bytes) {
        Ok(payload) => payload,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    if !is_valid_delegation_id(&payload.parent_session_id)
        || payload.wait_timeout_secs > MAX_SYNC_WAIT_TIMEOUT_SECS
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    enum HttpCreateTargetInput {
        Selector(DelegationTargetSpec),
        Handle(String),
    }
    let target_input = match (payload.target, payload.target_handle) {
        (Some(target), None) => {
            if target.directory.len() > MAX_DELEGATION_DIRECTORY_BYTES {
                return error_response(StatusCode::UNPROCESSABLE_ENTITY, "limit_exceeded");
            }
            if let Err(code) = validate_delegation_target_spec(&target) {
                let status = if code == "limit_exceeded" {
                    StatusCode::UNPROCESSABLE_ENTITY
                } else {
                    StatusCode::BAD_REQUEST
                };
                return error_response(status, code);
            }
            HttpCreateTargetInput::Selector(target)
        }
        (None, Some(handle)) => {
            if !is_valid_delegation_target_handle(&handle) {
                return error_response(StatusCode::BAD_REQUEST, "invalid_request");
            }
            HttpCreateTargetInput::Handle(handle)
        }
        _ => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    if payload.task_text.len() > MAX_DELEGATION_TASK_TEXT_BYTES {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "limit_exceeded");
    }
    if !is_valid_delegation_task_text(&payload.task_text) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }

    // 5. External Bearer non-empty references require Capability::Files BEFORE any DB/online read.
    let incoming_nonempty_refs = !payload.references.is_empty();
    if incoming_nonempty_refs && !has_files_scope(&context) {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }

    // 6. R2-A / R3 reference normalization and outer error mapping.
    let raw_refs = convert_http_references(payload.references);
    let (canonical_refs, references_json) = match canonical_delegation_references(&raw_refs) {
        Ok(result) => result,
        Err("limit_exceeded") => {
            return error_response(StatusCode::UNPROCESSABLE_ENTITY, "limit_exceeded");
        }
        Err("request_conflict") => {
            return error_response(StatusCode::CONFLICT, "request_conflict");
        }
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };

    // 7. Owner capability & parent session ownership check.
    match state
        .store
        .account_has_capability(context.account_id, Capability::Delegation)
    {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::FORBIDDEN, "forbidden"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
    let parent_session = match state
        .store
        .find_chat_session_for_account(&payload.parent_session_id, context.account_id)
    {
        Ok(Some(session)) => session,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    if !state.targets.permits_delegation_parent(&parent_session) {
        return DelegationProbeError::CapabilityUnsupported.http_response();
    }
    let (caller_kind, caller_id, bearer_token_id) = controller_from_auth_context(&context);
    let now = state.delegation_handles.now();
    let outer_delegation = match state.store.check_session_controller_access(
        &parent_session.id,
        context.account_id,
        Some(ControllerExpectation {
            identity: ControllerIdentity {
                kind: caller_kind,
                id: &caller_id,
            },
            expected_epoch: expected_controller_epoch,
            bearer_token_id,
        }),
        now,
    ) {
        Ok(outer) => outer,
        Err(error) => return delegation_db_error_response(error),
    };
    let caller_binding = HandleCallerBinding {
        account_id: context.account_id,
        caller_kind,
        caller_id: &caller_id,
        parent_session_id: &payload.parent_session_id,
        parent_environment_id: None,
        outer_delegation_id: outer_delegation.as_ref().map(|o| o.id.as_str()),
        outer_controller_epoch: outer_delegation.as_ref().map(|o| o.controller_epoch),
    };

    // 8. R4 Idempotency pre-check BEFORE rate limit, online parent verification,
    // target probe, or handle redemption. On handle create, peek the handle
    // without consuming it so an unused handle stays active on hit or conflict.
    match state.store.find_delegation_by_idempotency(
        context.account_id,
        caller_kind,
        &caller_id,
        &payload.parent_session_id,
        &request_key,
    ) {
        Ok(Some(existing)) => {
            if let Some(token_id) = bearer_token_id {
                let mut required = vec![Capability::Delegation, Capability::WriteSessions];
                if incoming_nonempty_refs || existing.references_json != "[]" {
                    required.push(Capability::Files);
                }
                if let Err(err) = state.store.authorize_delegation_bearer(
                    context.account_id,
                    Some(BearerControlAuth {
                        token_id,
                        capabilities: required,
                    }),
                    now,
                ) {
                    return delegation_db_error_response(err);
                }
            }
            let (fp_target, fp_canonical) = match &target_input {
                HttpCreateTargetInput::Selector(target) => {
                    (target.clone(), existing.target_canonical_directory.clone())
                }
                HttpCreateTargetInput::Handle(handle) => {
                    match state
                        .delegation_handles
                        .peek_for_idempotency(handle, &caller_binding)
                    {
                        Ok(rec) => (rec.target_spec(), rec.canonical_directory),
                        Err(err) => return err.http_response(),
                    }
                }
            };
            let Ok(computed_fp) = compute_delegation_fingerprint(DelegationFingerprintParams {
                parent_session_id: &payload.parent_session_id,
                target_environment_id: &fp_target.environment_id,
                target_instance_id: &fp_target.instance_id,
                target_system_account: &fp_target.system_account,
                target_directory: &fp_target.directory,
                target_canonical_directory: &fp_canonical,
                target_provider_id: &fp_target.provider_id,
                target_model_id: &fp_target.model_id,
                target_variant: &fp_target.variant,
                task_text: &payload.task_text,
                references: &canonical_refs,
            }) else {
                return error_response(StatusCode::BAD_REQUEST, "invalid_request");
            };
            if existing.fingerprint != computed_fp {
                return error_response(StatusCode::CONFLICT, "idempotency_conflict");
            }
            return delegation_detail_response(&existing, has_files_scope(&context));
        }
        Ok(None) => {}
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }

    // 9. Shared account/parent rate ledger (all HTTP/WSS resolve & create paths).
    if let Err(retry_after_secs) = state
        .delegation_handles
        .check_and_record_rate(context.account_id, &payload.parent_session_id)
    {
        return delegation_rate_limited(retry_after_secs);
    }

    // 10. Parent persistent environment ownership & status (NB-04: empty refs allow offline parent).
    let parent_env_record = match state
        .store
        .find_directory_for_account(&parent_session.environment_id, context.account_id)
    {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(StatusCode::CONFLICT, "binding_mismatch"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    match parent_env_record.identity_status.as_deref() {
        Some("active") => {}
        Some("revoked") => return error_response(StatusCode::CONFLICT, "environment_revoked"),
        _ => return error_response(StatusCode::CONFLICT, "binding_mismatch"),
    }

    // Step 1 of §6.3 for handle create: acquire handle mutex -> mark redeeming -> release mutex.
    let (mut redemption_guard, redeemed_record, selector_target) = match target_input {
        HttpCreateTargetInput::Selector(target) => (None, None, target),
        HttpCreateTargetInput::Handle(handle) => {
            let (hash, token, rec, lease) = match state
                .delegation_handles
                .begin_redeem(&handle, &caller_binding)
            {
                Ok(res) => res,
                Err(err) => return err.http_response(),
            };
            let guard = HandleRedemptionGuard::new(
                Arc::clone(&state.delegation_handles),
                hash,
                token,
                lease,
            );
            let spec = rec.target_spec();
            (Some(guard), Some(rec), spec)
        }
    };

    // R4: Non-empty references bind to parent_session and verify online against parent environment.
    if !canonical_refs.is_empty() {
        let Some(parent_generation) = state
            .presence
            .current_generation(&parent_session.environment_id)
        else {
            return error_response(StatusCode::CONFLICT, "environment_offline");
        };
        if let Err(err) = verify_new_references(
            &state,
            &context,
            &parent_session,
            &parent_env_record,
            parent_generation,
            &canonical_refs,
        )
        .await
        {
            return reference_verify_error_response(err);
        }
    }

    // Step 2 of §6.3: Lock-free online target probe & directory catalog publication.
    let probe =
        match resolve_authoritative_target(&state, context.account_id, &selector_target).await {
            Ok(outcome) => outcome,
            Err(err) => return err.http_response(),
        };

    // Detect handle drift against the fresh authoritative probe (never silently rebind).
    if let Some(rec) = redeemed_record.as_ref()
        && (probe.generation != rec.connection_generation
            || probe.canonical_directory != rec.canonical_directory
            || probe.digest != rec.catalog_digest
            || probe.tool != rec.tool
            || probe.tool_source != rec.tool_source
            || probe.capabilities != rec.capabilities)
    {
        return error_response(StatusCode::CONFLICT, "generation_mismatch");
    }

    // 11. Compute R1 canonical fingerprint and persist atomically under generation_gate -> IMMEDIATE tx.
    let Ok(fingerprint) = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: &payload.parent_session_id,
        target_environment_id: &selector_target.environment_id,
        target_instance_id: &selector_target.instance_id,
        target_system_account: &selector_target.system_account,
        target_directory: &selector_target.directory,
        target_canonical_directory: &probe.canonical_directory,
        target_provider_id: &selector_target.provider_id,
        target_model_id: &selector_target.model_id,
        target_variant: &selector_target.variant,
        task_text: &payload.task_text,
        references: &canonical_refs,
    }) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };

    let delegation_id = new_delegation_id();
    let child_request_id = new_child_request_id();
    let reserved_child_session_id = new_reserved_child_session_id();
    let create_now = state.delegation_handles.now();
    let gate_expected_epoch = redeemed_record
        .as_ref()
        .and_then(|rec| rec.outer_controller_epoch)
        .or(expected_controller_epoch);

    #[cfg(test)]
    run_async_redeem_hook(
        &state.delegation_handles,
        &state.targets,
        TestRedeemHookPoint::BeforeGenerationGate,
    )
    .await;

    // Steps 3 & 4 of §6.3: acquire `generation_gate` (handle mutex NOT held),
    // re-verify current pointer/revision/canonical/digest/member/tool/capabilities/generation/env,
    // and execute synchronous SQLite `IMMEDIATE` create/idempotency CAS inside the same gate.
    let created_result = state.targets.with_generation_gate(|| {
        if !state.targets.permits_delegation_parent(&parent_session) {
            return Err(DelegationDbError::InvalidStateTransition);
        }
        verify_target_env_active_in_gate(
            &state,
            context.account_id,
            &selector_target.environment_id,
            &selector_target.system_account,
        )?;
        state
            .targets
            .verify_directory_catalog_locked(
                &probe.key,
                probe.revision,
                &probe.canonical_directory,
                &probe.digest,
                &probe.selected_member,
                &probe.tool,
                probe.tool_source,
                &probe.capabilities,
            )
            .map_err(map_directory_verify_error_to_db)?;
        if let Some(rec) = redeemed_record.as_ref() {
            let current_outer = state.store.check_session_controller_access(
                &payload.parent_session_id,
                context.account_id,
                Some(ControllerExpectation {
                    identity: ControllerIdentity {
                        kind: caller_kind,
                        id: &caller_id,
                    },
                    expected_epoch: gate_expected_epoch,
                    bearer_token_id,
                }),
                create_now,
            )?;
            if current_outer.as_ref().map(|o| (&o.id, o.controller_epoch))
                != rec
                    .outer_delegation_id
                    .as_ref()
                    .zip(rec.outer_controller_epoch)
            {
                return Err(DelegationDbError::StaleControllerEpoch);
            }
        }
        #[cfg(test)]
        run_sync_redeem_hook(
            &state.delegation_handles,
            &state.targets,
            TestRedeemHookPoint::BeforeSqliteCommitInGate,
        );
        let db_outcome = state.store.create_delegation_with_controller(
            NewDelegation {
                id: &delegation_id,
                account_id: context.account_id,
                parent_session_id: &payload.parent_session_id,
                caller_kind,
                caller_id: &caller_id,
                parent_environment_id: None,
                request_key: &request_key,
                fingerprint: &fingerprint,
                target_environment_id: &selector_target.environment_id,
                target_instance_id: &selector_target.instance_id,
                target_system_account: &selector_target.system_account,
                target_directory: &selector_target.directory,
                target_canonical_directory: &probe.canonical_directory,
                target_provider_id: &selector_target.provider_id,
                target_model_id: &selector_target.model_id,
                target_variant: &selector_target.variant,
                task_text: &payload.task_text,
                references_json: &references_json,
                child_request_id: &child_request_id,
                reserved_child_session_id: &reserved_child_session_id,
                target_connection_generation: probe.generation,
            },
            gate_expected_epoch,
            bearer_token_id,
            create_now,
        );
        #[cfg(test)]
        run_sync_redeem_hook(
            &state.delegation_handles,
            &state.targets,
            TestRedeemHookPoint::AfterSqliteCommitInGate,
        );
        db_outcome
    });

    // Step 5 of §6.3: release gate first, then commit `used` (on SQLite commit)
    // or restore `active` (on failure).
    let created = match created_result {
        Ok(StartDelegationResult::Created(record)) => {
            if let Some(guard) = redemption_guard.as_mut() {
                guard.mark_committed();
            }
            #[cfg(test)]
            if redemption_guard.is_some() {
                run_async_redeem_hook(
                    &state.delegation_handles,
                    &state.targets,
                    TestRedeemHookPoint::AfterSqliteCommitBeforeUsed,
                )
                .await;
            }
            if let Some(guard) = redemption_guard.take() {
                guard.finish_used();
            }
            record
        }
        Ok(StartDelegationResult::IdempotencyHit(existing)) => {
            if let Some(guard) = redemption_guard.as_mut() {
                guard.mark_committed();
            }
            #[cfg(test)]
            if redemption_guard.is_some() {
                run_async_redeem_hook(
                    &state.delegation_handles,
                    &state.targets,
                    TestRedeemHookPoint::AfterSqliteCommitBeforeUsed,
                )
                .await;
            }
            if let Some(guard) = redemption_guard.take() {
                guard.finish_used();
            }
            return delegation_detail_response(&existing, has_files_scope(&context));
        }
        Err(DelegationDbError::InvalidStateTransition) => {
            if let Some(guard) = redemption_guard.take() {
                guard.finish_restore();
            }
            return error_response(StatusCode::UNPROCESSABLE_ENTITY, "capability_unsupported");
        }
        Err(DelegationDbError::InvalidRequest) => {
            if let Some(guard) = redemption_guard.take() {
                guard.finish_restore();
            }
            return error_response(StatusCode::UNPROCESSABLE_ENTITY, "model_unavailable");
        }
        Err(err) => {
            if let Some(guard) = redemption_guard.take() {
                guard.finish_restore();
            }
            return delegation_db_error_response(err);
        }
    };

    let interactions = probe.capabilities.interactions;
    let manual_interactions = created.manual_interactions_allowed()
        && probe.tool == clowder_protocol::TOOL_OPENCODE
        && [interactions.permission, interactions.question]
            .iter()
            .any(|entry| entry.state == clowder_protocol::ResolvedCapabilityState::Supported)
        && state
            .targets
            .daemon_capabilities(&created.target_environment_id, probe.generation)
            .is_ok_and(|caps| caps.delegation_interactions);
    let (final_record, _timed_out) = dispatch_and_maybe_wait(
        &state,
        created,
        manual_interactions,
        payload.wait_timeout_secs,
    )
    .await;
    delegation_detail_response(&final_record, has_files_scope(&context))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserLookup {
    parent_session_id: String,
}

pub(crate) async fn lookup_delegation_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    let Some(browser) = context.browser() else {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    };
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let key = match parse_required_idempotency_key(&headers) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let Ok(bytes) = axum::body::to_bytes(body, MAX_DELEGATION_HTTP_BODY_BYTES).await else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    // Serde also accepts a positional array for a struct. Only objects are valid here.
    if !bytes.trim_ascii_start().starts_with(b"{")
        || uri.query().is_some()
        || headers.contains_key("x-controller-epoch")
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let Ok(payload) = serde_json::from_slice::<BrowserLookup>(&bytes) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if !is_valid_delegation_id(&payload.parent_session_id) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }

    let (_, caller_id, _) = controller_from_auth_context(&context);
    match state.store.lookup_browser_delegation(
        context.account_id,
        browser.session_id,
        &browser.csrf_token,
        &caller_id,
        &payload.parent_session_id,
        &key,
    ) {
        Ok((id, state)) => Json(json!({"delegation_id": id, "state": state})).into_response(),
        Err(error) => delegation_db_error_response(error),
    }
}

/// Endpoint 2: `GET /api/delegations/{id}` (read-only, zero side effects).
pub(crate) async fn get_delegation_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !is_valid_delegation_id(&id) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_delegation");
    }
    if let Some(bearer) = context.bearer()
        && (!bearer.effective_scope.contains(&Capability::Delegation)
            || !bearer.effective_scope.contains(&Capability::ReadTargets))
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    match state
        .store
        .account_has_capability(context.account_id, Capability::Delegation)
    {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::FORBIDDEN, "forbidden"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
    let delegation = match state
        .store
        .find_delegation_for_account(&id, context.account_id)
    {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    (
        StatusCode::OK,
        Json(delegation_detail_json(
            &delegation,
            has_files_scope(&context),
        )),
    )
        .into_response()
}

fn parse_delegation_events_query(
    query: Option<&str>,
) -> Result<(DelegationEventCursor, usize), &'static str> {
    let mut after_seq: Option<i64> = None;
    let mut before_seq: Option<i64> = None;
    let mut limit: Option<usize> = None;
    let mut seen_keys: HashSet<&str> = HashSet::new();

    if let Some(query) = query
        && !query.is_empty()
    {
        for pair in query.split('&') {
            let Some((key, value)) = pair.split_once('=') else {
                return Err("invalid_query");
            };
            if !seen_keys.insert(key) {
                return Err("invalid_query");
            }
            match key {
                "after_seq" => {
                    let parsed = value.parse::<i64>().map_err(|_| "invalid_cursor")?;
                    if parsed < 0 {
                        return Err("invalid_cursor");
                    }
                    after_seq = Some(parsed);
                }
                "before_seq" => {
                    let parsed = value.parse::<i64>().map_err(|_| "invalid_cursor")?;
                    if parsed < 1 {
                        return Err("invalid_cursor");
                    }
                    before_seq = Some(parsed);
                }
                "limit" => {
                    let parsed = value.parse::<usize>().map_err(|_| "invalid_limit")?;
                    if !(1..=DELEGATION_EVENTS_MAX_LIMIT).contains(&parsed) {
                        return Err("invalid_limit");
                    }
                    limit = Some(parsed);
                }
                _ => return Err("invalid_query"),
            }
        }
    }
    let cursor = match (after_seq, before_seq) {
        (Some(_), Some(_)) => return Err("invalid_cursor"),
        (Some(k), None) => DelegationEventCursor::After(k),
        (None, Some(b)) => DelegationEventCursor::Before(b),
        (None, None) => DelegationEventCursor::Latest,
    };
    Ok((cursor, limit.unwrap_or(DELEGATION_EVENTS_DEFAULT_LIMIT)))
}

/// Read-only whole-tree projection of delegation roots anchored to a chat
/// session, keyset-paginated by `(created_at, id)` with an opaque cursor.
pub(crate) async fn get_session_delegations_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    uri: Uri,
) -> Response {
    if !is_valid_delegation_id(&id) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_session");
    }
    if let Some(bearer) = context.bearer()
        && (!bearer.effective_scope.contains(&Capability::Delegation)
            || !bearer.effective_scope.contains(&Capability::ReadTargets))
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    match state
        .store
        .account_has_capability(context.account_id, Capability::Delegation)
    {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::FORBIDDEN, "forbidden"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
    let query = match parse_delegation_roots_query(uri.query()) {
        Ok(query) => query,
        Err(code) => return error_response(StatusCode::BAD_REQUEST, code),
    };
    match state.store.delegation_roots_for_session_page(
        &id,
        context.account_id,
        query.cursor,
        query.limit,
    ) {
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found"),
        Ok(Some(page)) => {
            let next_cursor =
                page.roots.last().filter(|_| page.has_more).map(|node| {
                    encode_roots_cursor(node.delegation.created_at, &node.delegation.id)
                });
            let include_references = has_files_scope(&context);
            (
                StatusCode::OK,
                Json(json!({
                    "session_id": id,
                    "roots": page
                        .roots
                        .iter()
                        .map(|root| delegation_read_node_json(root, include_references))
                        .collect::<Vec<_>>(),
                    "has_more": page.has_more,
                    "next_cursor": next_cursor,
                })),
            )
                .into_response()
        }
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}

/// Read-only whole-tree projection for any delegation node, resolving to its
/// root delegation tree (depth <= 3), owner-scoped by the queried node.
pub(crate) async fn get_delegation_tree_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !is_valid_delegation_id(&id) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_delegation");
    }
    if let Some(bearer) = context.bearer()
        && (!bearer.effective_scope.contains(&Capability::Delegation)
            || !bearer.effective_scope.contains(&Capability::ReadTargets))
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    match state
        .store
        .account_has_capability(context.account_id, Capability::Delegation)
    {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::FORBIDDEN, "forbidden"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
    match state
        .store
        .delegation_tree_for_account_node(&id, context.account_id)
    {
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found"),
        Ok(Some(node)) => {
            let root_delegation_id = node.delegation.id.clone();
            let include_references = has_files_scope(&context);
            (
                StatusCode::OK,
                Json(json!({
                    "root_delegation_id": root_delegation_id,
                    "tree": delegation_read_node_json(&node, include_references),
                })),
            )
                .into_response()
        }
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}

/// Endpoint 3: `GET /api/delegations/{id}/events` (read-only, 512 FIFO window + 410 cursor_expired).
pub(crate) async fn get_delegation_events_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    uri: Uri,
) -> Response {
    if !is_valid_delegation_id(&id) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_delegation");
    }
    if let Some(bearer) = context.bearer()
        && (!bearer.effective_scope.contains(&Capability::Delegation)
            || !bearer.effective_scope.contains(&Capability::ReadTargets))
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    match state
        .store
        .account_has_capability(context.account_id, Capability::Delegation)
    {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::FORBIDDEN, "forbidden"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
    let (cursor, limit) = match parse_delegation_events_query(uri.query()) {
        Ok(parsed) => parsed,
        Err(code) => return error_response(StatusCode::BAD_REQUEST, code),
    };
    match state
        .store
        .delegation_event_page(&id, context.account_id, cursor, limit)
    {
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found"),
        Ok(Some(DelegationEventsQueryResult::CursorExpired {
            min_available_seq,
            last_seq,
        })) => (
            StatusCode::GONE,
            Json(json!({
                "error": "cursor_expired",
                "min_available_seq": min_available_seq,
                "last_seq": last_seq,
            })),
        )
            .into_response(),
        Ok(Some(DelegationEventsQueryResult::Page(page))) => {
            let events: Vec<Value> = page
                .events
                .into_iter()
                .map(|event| {
                    let mut payload: Value =
                        serde_json::from_str(&event.payload_json).unwrap_or(Value::Null);
                    if event.kind == "waiting"
                        && let Some(value) = payload.as_object_mut()
                    {
                        value.remove("digest");
                    }
                    json!({
                        "seq": event.seq,
                        "daemon_seq": event.daemon_seq,
                        "event_id": event.event_id,
                        "kind": event.kind,
                        "payload": payload,
                        "created_at": event.created_at,
                    })
                })
                .collect();
            (
                StatusCode::OK,
                Json(json!({
                    "delegation_id": id,
                    "events": events,
                    "min_available_seq": page.min_available_seq,
                    "last_seq": page.last_seq,
                    "has_more": page.has_more,
                    "next_cursor": page.next_cursor,
                    "cursor_expired": false,
                })),
            )
                .into_response()
        }
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}

/// Validate and serialize a `delegation_result` frame with parent generation
/// fencing and strict 32 KiB / 64-target reject semantics (never trims targets,
/// never truncates summary, never paginates). Preserves `limit_exceeded` and
/// `frame_too_large`; downgrades other structural validation errors to
/// `internal_error` (N2). Returns `None` if generation is stale.
fn encode_bounded_delegation_result(
    state: &AppState,
    environment_id: &str,
    generation: u64,
    result: DelegationResult,
) -> Option<String> {
    if state.presence.current_generation(environment_id) != Some(generation) {
        return None;
    }
    let to_send = match validate_delegation_result(&result) {
        Ok(()) => result,
        Err("limit_exceeded") => compact_delegation_result_error(
            result.call_id,
            result.environment_id,
            result.connection_generation,
            result.parent_session_id,
            "limit_exceeded",
        ),
        Err("frame_too_large") => compact_delegation_result_error(
            result.call_id,
            result.environment_id,
            result.connection_generation,
            result.parent_session_id,
            "frame_too_large",
        ),
        Err(_) => compact_delegation_result_error(
            result.call_id,
            result.environment_id,
            result.connection_generation,
            result.parent_session_id,
            "internal_error",
        ),
    };
    let serialized = serde_json::to_string(&to_send).ok()?;
    if serialized.len() > MAX_DELEGATION_RESULT_FRAME_BYTES {
        let fallback = compact_delegation_result_error(
            to_send.call_id,
            to_send.environment_id,
            to_send.connection_generation,
            to_send.parent_session_id,
            "frame_too_large",
        );
        return serde_json::to_string(&fallback).ok();
    }
    Some(serialized)
}

/// Send a `delegation_result` frame back to the parent Daemon, enforcing both
/// parent generation fencing and strict 32 KiB / 64-target reject semantics
/// (never trims targets, never truncates summary, never paginates).
fn send_bounded_delegation_result(
    state: &AppState,
    control: &mpsc::UnboundedSender<DaemonSocketControl>,
    environment_id: &str,
    generation: u64,
    result: DelegationResult,
) {
    if let Some(serialized) =
        encode_bounded_delegation_result(state, environment_id, generation, result)
    {
        let _ = control.send(DaemonSocketControl::Send(Message::Text(serialized.into())));
    }
}

/// Enqueue a `resolve_delegation` result into the per-connection bounded
/// outbound queue, closing the connection cleanly (`4429`) and stopping the
/// connection limiter if the queue is full (S5 #210 MEDIUM-2).
fn send_bounded_resolve_result(
    state: &AppState,
    resolve_outbound: &ResolveOutboundSender,
    resolve_limiter: &ResolveConnectionLimiter,
    environment_id: &str,
    generation: u64,
    result: DelegationResult,
) {
    let call_id = result.call_id.clone();
    let parent_session_id = result.parent_session_id.clone();
    let Some(serialized) =
        encode_bounded_delegation_result(state, environment_id, generation, result)
    else {
        return;
    };
    if let Err(ResolveQueueError::Full) = resolve_outbound.try_send_text(serialized) {
        resolve_limiter.close_and_clear();
        log_resolve_audit(
            &call_id,
            &parent_session_id,
            generation,
            "outbound_queue_full",
            Duration::ZERO,
        );
    }
}

/// Send a `delegation_target_resolved` frame back to the parent Daemon with
/// generation fencing and strict 32 KiB wire validation.
fn send_bounded_delegation_target_resolved(
    state: &AppState,
    control: &mpsc::UnboundedSender<DaemonSocketControl>,
    environment_id: &str,
    generation: u64,
    result: DelegationTargetResolved,
) {
    if state.presence.current_generation(environment_id) != Some(generation) {
        return;
    }
    let to_send = match validate_delegation_target_resolved(&result) {
        Ok(()) => result,
        Err("limit_exceeded") => compact_delegation_target_resolved_error(
            result.call_id,
            result.environment_id,
            result.connection_generation,
            result.parent_session_id,
            "limit_exceeded",
            Some(result.retry_after_secs.unwrap_or(1).max(1)),
        ),
        Err("frame_too_large") => compact_delegation_target_resolved_error(
            result.call_id,
            result.environment_id,
            result.connection_generation,
            result.parent_session_id,
            "frame_too_large",
            None,
        ),
        Err(_) => compact_delegation_target_resolved_error(
            result.call_id,
            result.environment_id,
            result.connection_generation,
            result.parent_session_id,
            "internal_error",
            None,
        ),
    };
    if let Ok(serialized) = serde_json::to_string(&to_send) {
        if serialized.len() > MAX_DELEGATION_RESULT_FRAME_BYTES {
            let fallback = compact_delegation_target_resolved_error(
                to_send.call_id,
                to_send.environment_id,
                to_send.connection_generation,
                to_send.parent_session_id,
                "frame_too_large",
                None,
            );
            if let Ok(fallback_str) = serde_json::to_string(&fallback) {
                let _ = control.send(DaemonSocketControl::Send(Message::Text(
                    fallback_str.into(),
                )));
            }
            return;
        }
        let _ = control.send(DaemonSocketControl::Send(Message::Text(serialized.into())));
    }
}

/// Parent Daemon WSS `delegation_target_resolve` handler (S5 #195).
/// Binds `environment_id`, `connection_generation`, and `system_account` strictly
/// from the trusted WSS connection; never trusts caller-supplied context.
pub(crate) async fn handle_delegation_target_resolve(
    state: AppState,
    conn_environment_id: String,
    _conn_system_account: String,
    conn_generation: u64,
    req: DelegationTargetResolve,
    control: mpsc::UnboundedSender<DaemonSocketControl>,
) {
    if state.presence.current_generation(&conn_environment_id) != Some(conn_generation) {
        return;
    }
    let reply_err = |code: &'static str, retry_after_secs: Option<u64>| {
        let frame = compact_delegation_target_resolved_error(
            req.call_id.clone(),
            conn_environment_id.clone(),
            conn_generation,
            req.parent_session_id.clone(),
            code,
            retry_after_secs,
        );
        send_bounded_delegation_target_resolved(
            &state,
            &control,
            &conn_environment_id,
            conn_generation,
            frame,
        );
    };

    if state
        .targets
        .daemon_capabilities(&conn_environment_id, conn_generation)
        .is_ok_and(|caps| caps.windows_direct_chat)
    {
        reply_err("capability_unsupported", None);
        return;
    }
    if let Err(code) = validate_delegation_target_resolve(&req) {
        reply_err(code, (code == "limit_exceeded").then_some(1));
        return;
    }

    let (account_id, _username, _parent_env_record) =
        match state.store.find_environment_owner(&conn_environment_id) {
            Ok(Some(owner)) => owner,
            Ok(None) => {
                reply_err("not_found", None);
                return;
            }
            Err(_) => {
                reply_err("internal_error", None);
                return;
            }
        };
    match state
        .store
        .account_has_capability(account_id, Capability::Delegation)
    {
        Ok(true) => {}
        Ok(false) => {
            reply_err("forbidden", None);
            return;
        }
        Err(_) => {
            reply_err("internal_error", None);
            return;
        }
    }
    let parent_session = match state
        .store
        .find_chat_session_for_account(&req.parent_session_id, account_id)
    {
        Ok(Some(session)) => session,
        Ok(None) => {
            reply_err("not_found", None);
            return;
        }
        Err(_) => {
            reply_err("internal_error", None);
            return;
        }
    };
    if parent_session.environment_id != conn_environment_id {
        reply_err("binding_mismatch", None);
        return;
    }
    if !state.targets.permits_delegation_parent(&parent_session) {
        reply_err("capability_unsupported", None);
        return;
    }
    let initial_outer = match state.store.check_nested_wss_parent_delegation(
        &req.parent_session_id,
        account_id,
        &conn_environment_id,
    ) {
        Ok(outer) => outer,
        Err(error) => {
            reply_err(delegation_db_error_code(&error), None);
            return;
        }
    };

    // Shared rate ledger across HTTP/WSS resolve and create.
    if let Err(retry_after_secs) = state
        .delegation_handles
        .check_and_record_rate(account_id, &req.parent_session_id)
    {
        reply_err("limit_exceeded", Some(retry_after_secs));
        return;
    }

    let resolution = match resolve_authoritative_target(&state, account_id, &req.target).await {
        Ok(res) => res,
        Err(err) => {
            reply_err(err.wss_code(), err.retry_after_secs());
            return;
        }
    };

    // Re-read nested parent outer delegation right before issuing handle (v0.5 §4.2).
    let verified_outer = match state.store.check_nested_wss_parent_delegation(
        &req.parent_session_id,
        account_id,
        &conn_environment_id,
    ) {
        Ok(outer) => outer,
        Err(error) => {
            reply_err(delegation_db_error_code(&error), None);
            return;
        }
    };
    if initial_outer.as_ref().map(|o| (&o.id, o.controller_epoch))
        != verified_outer.as_ref().map(|o| (&o.id, o.controller_epoch))
    {
        reply_err("stale_controller_epoch", None);
        return;
    }

    let issue_now = state.delegation_handles.now();
    let record = build_handle_record(
        account_id,
        DelegationPrincipalKind::ParentSession,
        req.parent_session_id.clone(),
        req.parent_session_id.clone(),
        Some(conn_environment_id.clone()),
        verified_outer.as_ref().map(|o| o.id.clone()),
        verified_outer.as_ref().map(|o| o.controller_epoch),
        &req.target,
        &resolution,
        issue_now,
    );
    let (handle, expires_at) = match state.delegation_handles.insert_record(record) {
        Ok(res) => res,
        Err(HandleStoreError::LimitExceeded { retry_after_secs }) => {
            reply_err("limit_exceeded", Some(retry_after_secs));
            return;
        }
        Err(err) => {
            reply_err(err.wss_code(), None);
            return;
        }
    };

    let frame = DelegationTargetResolved {
        message_type: DELEGATION_TARGET_RESOLVED_TYPE.to_owned(),
        call_id: req.call_id,
        environment_id: conn_environment_id.clone(),
        connection_generation: conn_generation,
        parent_session_id: req.parent_session_id,
        ok: true,
        target_handle: Some(handle),
        expires_at: Some(expires_at as u64),
        resolved_target: Some(resolution.resolved_target),
        error: None,
        retry_after_secs: None,
    };
    send_bounded_delegation_target_resolved(
        &state,
        &control,
        &conn_environment_id,
        conn_generation,
        frame,
    );
}

/// Branch A: Parent Daemon WSS `delegation_call` handler (standalone test entry point).
#[cfg(test)]
pub(crate) async fn handle_delegation_call(
    state: AppState,
    conn_environment_id: String,
    conn_system_account: String,
    conn_generation: u64,
    call: DelegationCall,
    control: mpsc::UnboundedSender<DaemonSocketControl>,
) {
    let (resolve_outbound, _resolve_rx) = resolve_outbound_channel(control.clone());
    handle_delegation_call_with_limiter(
        state,
        conn_environment_id,
        conn_system_account,
        conn_generation,
        call,
        control,
        ResolveConnectionContext {
            limiter: ResolveConnectionLimiter::new(),
            outbound: resolve_outbound,
        },
    )
    .await;
}

/// Branch A: Parent Daemon WSS `delegation_call` handler with per-connection
/// `resolve_delegation` concurrency/rate limiter and bounded outbound queue (S5 #210).
pub(crate) async fn handle_delegation_call_with_limiter(
    state: AppState,
    conn_environment_id: String,
    conn_system_account: String,
    conn_generation: u64,
    call: DelegationCall,
    control: mpsc::UnboundedSender<DaemonSocketControl>,
    resolve_ctx: ResolveConnectionContext,
) {
    let ResolveConnectionContext {
        limiter: resolve_limiter,
        outbound: resolve_outbound,
    } = resolve_ctx;
    let started_at = std::time::Instant::now();
    let is_resolve = call.action == DelegationCallAction::ResolveDelegation;

    // 1. Read-only generation fencing FIRST (N1: stale generation is always
    //    silently dropped before acquiring any Resolve rate/concurrency budget
    //    or touching owner/session/DB).
    if call.connection_generation != conn_generation
        || state.presence.current_generation(&conn_environment_id) != Some(conn_generation)
    {
        return;
    }
    if is_resolve && resolve_outbound.is_closed() {
        return;
    }
    let reply_err = |code: &'static str| {
        let frame = compact_delegation_result_error(
            call.call_id.clone(),
            conn_environment_id.clone(),
            conn_generation,
            call.parent_session_id.clone(),
            code,
        );
        if is_resolve {
            log_resolve_audit(
                &call.call_id,
                &call.parent_session_id,
                conn_generation,
                code,
                started_at.elapsed(),
            );
            send_bounded_resolve_result(
                &state,
                &resolve_outbound,
                &resolve_limiter,
                &conn_environment_id,
                conn_generation,
                frame,
            );
        } else {
            send_bounded_delegation_result(
                &state,
                &control,
                &conn_environment_id,
                conn_generation,
                frame,
            );
        }
    };

    if state
        .targets
        .daemon_capabilities(&conn_environment_id, conn_generation)
        .is_ok_and(|caps| caps.windows_direct_chat)
    {
        reply_err("capability_unsupported");
        return;
    }
    // 2. For `resolve_delegation`, acquire connection-scoped budget (max 4
    //    concurrent, max 30/sec) BEFORE any owner/session/Store/DB access.
    //    RAII `_resolve_permit` releases concurrency slot on every exit path.
    let _resolve_permit = if is_resolve {
        match resolve_limiter.try_acquire() {
            Some(permit) => Some(permit),
            None => {
                reply_err("limit_exceeded");
                return;
            }
        }
    } else {
        None
    };

    #[cfg(test)]
    if is_resolve {
        resolve_limiter.maybe_pause_for_test().await;
    }

    // Re-check live generation while permit guard is active (guard releases on drop).
    if state.presence.current_generation(&conn_environment_id) != Some(conn_generation) {
        return;
    }

    if call.environment_id != conn_environment_id {
        reply_err("environment_mismatch");
        return;
    }
    if call.expected_system_account != conn_system_account {
        reply_err("execution_account_mismatch");
        return;
    }
    if let Err(code) = validate_delegation_call(&call) {
        reply_err(code);
        return;
    }

    // 2b. `resolve_delegation` executes owner derivation, active environment
    //     identity check, `delegation` capability check, parent session
    //     account/environment check, and delegation lookup + EXISTS +
    //     constant-time fingerprint comparison atomically in ONE database
    //     mutex + SQLite read transaction (eliminating TOCTOU; B2), followed
    //     by a pre-send live generation check.
    if is_resolve {
        let (Some(request_key), Some(fingerprint)) =
            (call.request_key.as_deref(), call.fingerprint.as_deref())
        else {
            reply_err("invalid_request");
            return;
        };
        // Lock order: read-only generation check -> Store database mutex -> SQLite read tx.
        if state.presence.current_generation(&conn_environment_id) != Some(conn_generation) {
            return;
        }
        let outcome = state.store.authorize_and_find_delegation_for_resolve(
            &conn_environment_id,
            &call.parent_session_id,
            request_key,
            fingerprint,
        );
        #[cfg(test)]
        resolve_limiter.maybe_pause_before_send_for_test().await;
        // Re-verify live generation right before enqueueing so any revocation
        // or connection replacement during the query silently drops the result.
        if state.presence.current_generation(&conn_environment_id) != Some(conn_generation) {
            return;
        }
        match outcome {
            Ok(DelegationResolveLookup::Match(record)) => {
                let summary = record
                    .result_summary_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<DelegationResultSummary>(raw).ok());
                let next_action = if record.state == DelegationState::Uncertain
                    || record.result_delivery_state == DelegationResultDeliveryState::Uncertain
                {
                    Some("get_delegation".to_owned())
                } else {
                    None
                };
                let frame = DelegationResult {
                    message_type: DELEGATION_RESULT_TYPE.to_owned(),
                    call_id: call.call_id.clone(),
                    environment_id: conn_environment_id.clone(),
                    connection_generation: conn_generation,
                    parent_session_id: call.parent_session_id.clone(),
                    ok: true,
                    delegation_id: Some(record.id),
                    state: Some(record.state),
                    result_delivery_state: Some(record.result_delivery_state),
                    summary,
                    targets: None,
                    next_action,
                    error: None,
                };
                log_resolve_audit(
                    &call.call_id,
                    &call.parent_session_id,
                    conn_generation,
                    "match",
                    started_at.elapsed(),
                );
                send_bounded_resolve_result(
                    &state,
                    &resolve_outbound,
                    &resolve_limiter,
                    &conn_environment_id,
                    conn_generation,
                    frame,
                );
            }
            Ok(DelegationResolveLookup::Conflict) => {
                reply_err("idempotency_conflict");
            }
            Ok(DelegationResolveLookup::NoRow) => {
                reply_err("not_found");
            }
            Ok(DelegationResolveLookup::Forbidden) => {
                reply_err("forbidden");
            }
            Ok(DelegationResolveLookup::EnvironmentRevoked) => {
                reply_err("environment_revoked");
            }
            Err(_) => {
                reply_err("internal_error");
            }
        }
        return;
    }

    // 3. Owner account & parent_session binding to current parent WSS environment (legacy actions).
    let (account_id, username, parent_env_record) =
        match state.store.find_environment_owner(&conn_environment_id) {
            Ok(Some(owner)) => owner,
            Ok(None) => {
                reply_err("not_found");
                return;
            }
            Err(_) => {
                reply_err("internal_error");
                return;
            }
        };
    match state
        .store
        .account_has_capability(account_id, Capability::Delegation)
    {
        Ok(true) => {}
        Ok(false) => {
            reply_err("forbidden");
            return;
        }
        Err(_) => {
            reply_err("internal_error");
            return;
        }
    }
    let parent_session = match state
        .store
        .find_chat_session_for_account(&call.parent_session_id, account_id)
    {
        Ok(Some(session)) => session,
        Ok(None) => {
            reply_err("not_found");
            return;
        }
        Err(_) => {
            reply_err("internal_error");
            return;
        }
    };
    if parent_session.environment_id != conn_environment_id {
        reply_err("binding_mismatch");
        return;
    }
    if !state.targets.permits_delegation_parent(&parent_session) {
        reply_err("capability_unsupported");
        return;
    }

    match call.action {
        DelegationCallAction::ListTargets => {
            let targets = match build_delegation_target_list(&state, account_id).await {
                Ok(targets) => targets,
                Err(code) => {
                    reply_err(code);
                    return;
                }
            };
            if targets.len() > MAX_DELEGATION_LIST_TARGETS {
                reply_err("limit_exceeded");
                return;
            }
            let frame = DelegationResult {
                message_type: DELEGATION_RESULT_TYPE.to_owned(),
                call_id: call.call_id,
                environment_id: conn_environment_id.clone(),
                connection_generation: conn_generation,
                parent_session_id: call.parent_session_id,
                ok: true,
                delegation_id: None,
                state: None,
                result_delivery_state: None,
                summary: None,
                targets: Some(targets),
                next_action: None,
                error: None,
            };
            send_bounded_delegation_result(
                &state,
                &control,
                &conn_environment_id,
                conn_generation,
                frame,
            );
        }
        DelegationCallAction::GetDelegation => {
            let Some(delegation_id) = call.delegation_id.as_deref() else {
                reply_err("invalid_request");
                return;
            };
            let record = match state.store.find_delegation_for_parent_session(
                delegation_id,
                account_id,
                &call.parent_session_id,
                &conn_environment_id,
            ) {
                Ok(Some(record)) => record,
                Ok(None) => {
                    reply_err("not_found");
                    return;
                }
                Err(_) => {
                    reply_err("internal_error");
                    return;
                }
            };
            if record.parent_session_id != call.parent_session_id
                || record
                    .parent_environment_id
                    .as_deref()
                    .is_some_and(|env_id| env_id != conn_environment_id)
            {
                reply_err("not_found");
                return;
            }
            let summary = record
                .result_summary_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<DelegationResultSummary>(raw).ok());
            let next_action = if record.state == DelegationState::Uncertain
                || record.result_delivery_state == DelegationResultDeliveryState::Uncertain
            {
                Some("get_delegation".to_owned())
            } else {
                None
            };
            let frame = DelegationResult {
                message_type: DELEGATION_RESULT_TYPE.to_owned(),
                call_id: call.call_id,
                environment_id: conn_environment_id.clone(),
                connection_generation: conn_generation,
                parent_session_id: call.parent_session_id,
                ok: true,
                delegation_id: Some(record.id),
                state: Some(record.state),
                result_delivery_state: Some(record.result_delivery_state),
                summary,
                targets: None,
                next_action,
                error: record.error_code,
            };
            send_bounded_delegation_result(
                &state,
                &control,
                &conn_environment_id,
                conn_generation,
                frame,
            );
        }
        DelegationCallAction::ResolveDelegation => {
            // Handled atomically in step 2b above.
        }
        DelegationCallAction::DelegateTask => {
            let (Some(request_key), Some(task_text)) =
                (call.request_key.as_deref(), call.task_text.as_deref())
            else {
                reply_err("invalid_request");
                return;
            };
            enum WssCreateTargetInput<'a> {
                Selector(&'a DelegationTargetSpec),
                Handle(&'a str),
            }
            let target_input = match (call.target.as_ref(), call.target_handle.as_deref()) {
                (Some(target), None) => WssCreateTargetInput::Selector(target),
                (None, Some(handle)) => WssCreateTargetInput::Handle(handle),
                _ => {
                    reply_err("invalid_request");
                    return;
                }
            };
            let raw_refs: Vec<ChatReference> = call
                .references
                .unwrap_or_default()
                .into_iter()
                .map(ChatReference::from)
                .collect();
            let (canonical_refs, references_json) = match canonical_delegation_references(&raw_refs)
            {
                Ok(res) => res,
                Err(code) => {
                    reply_err(code);
                    return;
                }
            };
            let wait_timeout_secs = call
                .wait_timeout_secs
                .unwrap_or(DEFAULT_SYNC_WAIT_TIMEOUT_SECS);

            let outer_delegation = match state.store.check_nested_wss_parent_delegation(
                &call.parent_session_id,
                account_id,
                &conn_environment_id,
            ) {
                Ok(outer) => outer,
                Err(error) => {
                    reply_err(delegation_db_error_code(&error));
                    return;
                }
            };
            let caller_binding = HandleCallerBinding {
                account_id,
                caller_kind: DelegationPrincipalKind::ParentSession,
                caller_id: &call.parent_session_id,
                parent_session_id: &call.parent_session_id,
                parent_environment_id: Some(&conn_environment_id),
                outer_delegation_id: outer_delegation.as_ref().map(|o| o.id.as_str()),
                outer_controller_epoch: outer_delegation.as_ref().map(|o| o.controller_epoch),
            };

            // R4 Idempotency pre-check BEFORE rate limit, online reference verify,
            // target probe, or handle redemption.
            if let Ok(Some(existing)) = state.store.find_delegation_by_idempotency(
                account_id,
                DelegationPrincipalKind::ParentSession,
                &call.parent_session_id,
                &call.parent_session_id,
                request_key,
            ) {
                if existing.parent_environment_id.as_deref() != Some(conn_environment_id.as_str()) {
                    reply_err("binding_mismatch");
                    return;
                }
                let (fp_target, fp_canonical) = match target_input {
                    WssCreateTargetInput::Selector(target) => {
                        (target.clone(), existing.target_canonical_directory.clone())
                    }
                    WssCreateTargetInput::Handle(handle) => {
                        match state
                            .delegation_handles
                            .peek_for_idempotency(handle, &caller_binding)
                        {
                            Ok(rec) => (rec.target_spec(), rec.canonical_directory),
                            Err(err) => {
                                reply_err(err.wss_code());
                                return;
                            }
                        }
                    }
                };
                let Ok(fp) = compute_delegation_fingerprint(DelegationFingerprintParams {
                    parent_session_id: &call.parent_session_id,
                    target_environment_id: &fp_target.environment_id,
                    target_instance_id: &fp_target.instance_id,
                    target_system_account: &fp_target.system_account,
                    target_directory: &fp_target.directory,
                    target_canonical_directory: &fp_canonical,
                    target_provider_id: &fp_target.provider_id,
                    target_model_id: &fp_target.model_id,
                    target_variant: &fp_target.variant,
                    task_text,
                    references: &canonical_refs,
                }) else {
                    reply_err("invalid_request");
                    return;
                };
                if existing.fingerprint != fp {
                    reply_err("idempotency_conflict");
                    return;
                }
                let summary = existing
                    .result_summary_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<DelegationResultSummary>(raw).ok());
                let next_action = if existing.state == DelegationState::Uncertain
                    || existing.result_delivery_state == DelegationResultDeliveryState::Uncertain
                {
                    Some("get_delegation".to_owned())
                } else {
                    None
                };
                let frame = DelegationResult {
                    message_type: DELEGATION_RESULT_TYPE.to_owned(),
                    call_id: call.call_id,
                    environment_id: conn_environment_id.clone(),
                    connection_generation: conn_generation,
                    parent_session_id: call.parent_session_id,
                    ok: true,
                    delegation_id: Some(existing.id),
                    state: Some(existing.state),
                    result_delivery_state: Some(existing.result_delivery_state),
                    summary,
                    targets: None,
                    next_action,
                    error: existing.error_code,
                };
                send_bounded_delegation_result(
                    &state,
                    &control,
                    &conn_environment_id,
                    conn_generation,
                    frame,
                );
                return;
            }

            // Shared rate ledger: legacy WSS `delegation_call` returns strict
            // `delegation_result { ok: false, error: "limit_exceeded" }` with NO
            // `retry_after_secs` field (v0.5 §3.1, §6.1).
            if state
                .delegation_handles
                .check_and_record_rate(account_id, &call.parent_session_id)
                .is_err()
            {
                reply_err("limit_exceeded");
                return;
            }

            // Step 1 of §6.3 for handle create: acquire handle mutex -> mark redeeming -> release mutex.
            let (mut redemption_guard, redeemed_record, selector_target) = match target_input {
                WssCreateTargetInput::Selector(target) => (None, None, target.clone()),
                WssCreateTargetInput::Handle(handle) => {
                    let (hash, token, rec, lease) = match state
                        .delegation_handles
                        .begin_redeem(handle, &caller_binding)
                    {
                        Ok(res) => res,
                        Err(err) => {
                            reply_err(err.wss_code());
                            return;
                        }
                    };
                    let guard = HandleRedemptionGuard::new(
                        Arc::clone(&state.delegation_handles),
                        hash,
                        token,
                        lease,
                    );
                    let spec = rec.target_spec();
                    (Some(guard), Some(rec), spec)
                }
            };

            // R4: Non-empty references verify online against parent WSS generation.
            if !canonical_refs.is_empty() {
                let synth_context = AuthContext {
                    account_id,
                    username: username.clone(),
                    method: AuthMethod::Browser(crate::server::BrowserAuth {
                        transport: crate::server::Transport::Https,
                        session_id: 0,
                        csrf_token: String::new(),
                    }),
                };
                if let Err(err) = verify_new_references(
                    &state,
                    &synth_context,
                    &parent_session,
                    &parent_env_record,
                    conn_generation,
                    &canonical_refs,
                )
                .await
                {
                    reply_err(err.code());
                    return;
                }
            }

            // Step 2 of §6.3: Lock-free online target probe & directory catalog publication.
            let probe =
                match resolve_authoritative_target(&state, account_id, &selector_target).await {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        reply_err(err.wss_code());
                        return;
                    }
                };

            if let Some(rec) = redeemed_record.as_ref()
                && (probe.generation != rec.connection_generation
                    || probe.canonical_directory != rec.canonical_directory
                    || probe.digest != rec.catalog_digest
                    || probe.tool != rec.tool
                    || probe.tool_source != rec.tool_source
                    || probe.capabilities != rec.capabilities)
            {
                reply_err("generation_mismatch");
                return;
            }

            let Ok(fingerprint) = compute_delegation_fingerprint(DelegationFingerprintParams {
                parent_session_id: &call.parent_session_id,
                target_environment_id: &selector_target.environment_id,
                target_instance_id: &selector_target.instance_id,
                target_system_account: &selector_target.system_account,
                target_directory: &selector_target.directory,
                target_canonical_directory: &probe.canonical_directory,
                target_provider_id: &selector_target.provider_id,
                target_model_id: &selector_target.model_id,
                target_variant: &selector_target.variant,
                task_text,
                references: &canonical_refs,
            }) else {
                reply_err("invalid_request");
                return;
            };

            let delegation_id = new_delegation_id();
            let child_request_id = new_child_request_id();
            let reserved_child_session_id = new_reserved_child_session_id();
            let create_now = state.delegation_handles.now();

            #[cfg(test)]
            run_async_redeem_hook(
                &state.delegation_handles,
                &state.targets,
                TestRedeemHookPoint::BeforeGenerationGate,
            )
            .await;

            // Steps 3 & 4 of §6.3: `generation_gate` -> verify catalog/env/epoch -> SQLite IMMEDIATE.
            let created = state.targets.with_generation_gate(|| {
                if !state
                    .targets
                    .is_generation_current_locked(&conn_environment_id, conn_generation)
                {
                    return Err(DelegationDbError::GenerationMismatch);
                }
                verify_target_env_active_in_gate(
                    &state,
                    account_id,
                    &selector_target.environment_id,
                    &selector_target.system_account,
                )?;
                state
                    .targets
                    .verify_directory_catalog_locked(
                        &probe.key,
                        probe.revision,
                        &probe.canonical_directory,
                        &probe.digest,
                        &probe.selected_member,
                        &probe.tool,
                        probe.tool_source,
                        &probe.capabilities,
                    )
                    .map_err(map_directory_verify_error_to_db)?;
                if let Some(rec) = redeemed_record.as_ref() {
                    let current_outer = state.store.check_nested_wss_parent_delegation(
                        &call.parent_session_id,
                        account_id,
                        &conn_environment_id,
                    )?;
                    if current_outer.as_ref().map(|o| (&o.id, o.controller_epoch))
                        != rec
                            .outer_delegation_id
                            .as_ref()
                            .zip(rec.outer_controller_epoch)
                    {
                        return Err(DelegationDbError::StaleControllerEpoch);
                    }
                }
                #[cfg(test)]
                run_sync_redeem_hook(
                    &state.delegation_handles,
                    &state.targets,
                    TestRedeemHookPoint::BeforeSqliteCommitInGate,
                );
                let db_outcome = state.store.create_delegation_with_controller(
                    NewDelegation {
                        id: &delegation_id,
                        account_id,
                        parent_session_id: &call.parent_session_id,
                        caller_kind: DelegationPrincipalKind::ParentSession,
                        caller_id: &call.parent_session_id,
                        parent_environment_id: Some(&conn_environment_id),
                        request_key,
                        fingerprint: &fingerprint,
                        target_environment_id: &selector_target.environment_id,
                        target_instance_id: &selector_target.instance_id,
                        target_system_account: &selector_target.system_account,
                        target_directory: &selector_target.directory,
                        target_canonical_directory: &probe.canonical_directory,
                        target_provider_id: &selector_target.provider_id,
                        target_model_id: &selector_target.model_id,
                        target_variant: &selector_target.variant,
                        task_text,
                        references_json: &references_json,
                        child_request_id: &child_request_id,
                        reserved_child_session_id: &reserved_child_session_id,
                        target_connection_generation: probe.generation,
                    },
                    None,
                    None,
                    create_now,
                );
                #[cfg(test)]
                run_sync_redeem_hook(
                    &state.delegation_handles,
                    &state.targets,
                    TestRedeemHookPoint::AfterSqliteCommitInGate,
                );
                db_outcome
            });

            // Step 5 of §6.3: release gate first, then commit `used` or restore.
            let record = match created {
                Ok(StartDelegationResult::Created(record)) => {
                    if let Some(guard) = redemption_guard.as_mut() {
                        guard.mark_committed();
                    }
                    #[cfg(test)]
                    if redemption_guard.is_some() {
                        run_async_redeem_hook(
                            &state.delegation_handles,
                            &state.targets,
                            TestRedeemHookPoint::AfterSqliteCommitBeforeUsed,
                        )
                        .await;
                    }
                    if let Some(guard) = redemption_guard.take() {
                        guard.finish_used();
                    }
                    let (final_rec, timed_out) =
                        dispatch_and_maybe_wait(&state, record, false, wait_timeout_secs).await;
                    let summary = final_rec
                        .result_summary_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<DelegationResultSummary>(raw).ok());
                    let (reported_state, next_action) =
                        if timed_out && !final_rec.state.is_terminal() {
                            (
                                DelegationState::Uncertain,
                                Some("get_delegation".to_owned()),
                            )
                        } else {
                            let next = if final_rec.state == DelegationState::Uncertain
                                || final_rec.result_delivery_state
                                    == DelegationResultDeliveryState::Uncertain
                            {
                                Some("get_delegation".to_owned())
                            } else {
                                None
                            };
                            (final_rec.state, next)
                        };
                    let frame = DelegationResult {
                        message_type: DELEGATION_RESULT_TYPE.to_owned(),
                        call_id: call.call_id,
                        environment_id: conn_environment_id.clone(),
                        connection_generation: conn_generation,
                        parent_session_id: call.parent_session_id,
                        ok: true,
                        delegation_id: Some(final_rec.id),
                        state: Some(reported_state),
                        result_delivery_state: Some(final_rec.result_delivery_state),
                        summary,
                        targets: None,
                        next_action,
                        error: None,
                    };
                    send_bounded_delegation_result(
                        &state,
                        &control,
                        &conn_environment_id,
                        conn_generation,
                        frame,
                    );
                    return;
                }
                Ok(StartDelegationResult::IdempotencyHit(existing)) => {
                    if let Some(guard) = redemption_guard.as_mut() {
                        guard.mark_committed();
                    }
                    #[cfg(test)]
                    if redemption_guard.is_some() {
                        run_async_redeem_hook(
                            &state.delegation_handles,
                            &state.targets,
                            TestRedeemHookPoint::AfterSqliteCommitBeforeUsed,
                        )
                        .await;
                    }
                    if let Some(guard) = redemption_guard.take() {
                        guard.finish_used();
                    }
                    existing
                }
                Err(DelegationDbError::InvalidStateTransition) => {
                    if let Some(guard) = redemption_guard.take() {
                        guard.finish_restore();
                    }
                    reply_err("capability_unsupported");
                    return;
                }
                Err(DelegationDbError::InvalidRequest) => {
                    if let Some(guard) = redemption_guard.take() {
                        guard.finish_restore();
                    }
                    reply_err("target_unavailable");
                    return;
                }
                Err(err) => {
                    if let Some(guard) = redemption_guard.take() {
                        guard.finish_restore();
                    }
                    reply_err(delegation_db_error_code(&err));
                    return;
                }
            };
            let summary = record
                .result_summary_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<DelegationResultSummary>(raw).ok());
            let frame = DelegationResult {
                message_type: DELEGATION_RESULT_TYPE.to_owned(),
                call_id: call.call_id,
                environment_id: conn_environment_id.clone(),
                connection_generation: conn_generation,
                parent_session_id: call.parent_session_id,
                ok: true,
                delegation_id: Some(record.id),
                state: Some(record.state),
                result_delivery_state: Some(record.result_delivery_state),
                summary,
                targets: None,
                next_action: None,
                error: None,
            };
            send_bounded_delegation_result(
                &state,
                &control,
                &conn_environment_id,
                conn_generation,
                frame,
            );
        }
    }
}

/// Build the target summary list for `list_targets` following v0.6 §5.3.2 #3:
/// revoked environments are excluded; online instances map `available -> online`,
/// `not_installed | tool_unavailable -> unavailable`, offline envs project `offline`.
/// Enforces `MAX_DELEGATION_LIST_TARGETS` (64) strictly BEFORE each query/append so
/// memory and Daemon RPC fan-out never exceed the hard cap.
async fn build_delegation_target_list(
    state: &AppState,
    account_id: i64,
) -> Result<Vec<DelegationTargetSummary>, &'static str> {
    let environments: Vec<DirectoryRecord> = state
        .store
        .list_directory_for_account(account_id)
        .map_err(|_| "internal_error")?;
    let mut results = Vec::new();
    for env in environments {
        if env.identity_status.as_deref() != Some("active") {
            continue;
        }
        if results.len() >= MAX_DELEGATION_LIST_TARGETS {
            return Err("limit_exceeded");
        }
        if !state.presence.is_online(&env.id) {
            results.push(DelegationTargetSummary {
                environment_id: env.id,
                device_name: env.device_name,
                system_account: env.system_account,
                instance_id: "offline".to_owned(),
                tool: "unknown".to_owned(),
                status: DelegationTargetStatus::Offline,
                supports_delegation: false,
            });
            continue;
        }
        if state
            .presence
            .current_generation(&env.id)
            .is_some_and(|generation| {
                state
                    .targets
                    .daemon_capabilities(&env.id, generation)
                    .is_ok_and(|caps| caps.windows_direct_chat)
            })
        {
            continue;
        }
        match state
            .targets
            .request_instances(&env.id, &env.system_account)
            .await
        {
            Ok((generation, response)) if response.ok => {
                if state
                    .targets
                    .daemon_capabilities(&env.id, generation)
                    .is_ok_and(|caps| caps.windows_direct_chat)
                {
                    continue;
                }
                if let Ok(instances) = validate_instance_list(&response, &env.system_account) {
                    let catalog_entries: Vec<(String, String)> = instances
                        .iter()
                        .map(|inst| (inst.id.clone(), inst.tool.clone()))
                        .collect();
                    state.targets.reconcile_instance_tool_catalog(
                        &env.id,
                        generation,
                        &catalog_entries,
                    );
                    for instance in instances {
                        if results.len() >= MAX_DELEGATION_LIST_TARGETS {
                            return Err("limit_exceeded");
                        }
                        // v0.5 §5.2 & ADR-0030: `list_instances` updates ONLY the
                        // `(environment_id, generation, instance_id)` tool cache and
                        // NEVER grants `supports_delegation`. Without a live valid
                        // same-generation `check_directory` snapshot, `list_targets`
                        // fails closed (`supports_delegation: false`).
                        let (status, supports_delegation) = match instance.status.as_str() {
                            "available" => (
                                DelegationTargetStatus::Online,
                                state
                                    .targets
                                    .instance_supports_delegation_from_directory_snapshots(
                                        &env.id,
                                        generation,
                                        &instance.id,
                                    ),
                            ),
                            _ => (DelegationTargetStatus::Unavailable, false),
                        };
                        results.push(DelegationTargetSummary {
                            environment_id: env.id.clone(),
                            device_name: env.device_name.clone(),
                            system_account: env.system_account.clone(),
                            instance_id: instance.id,
                            tool: instance.tool,
                            status,
                            supports_delegation,
                        });
                    }
                }
            }
            _ => {
                if results.len() >= MAX_DELEGATION_LIST_TARGETS {
                    return Err("limit_exceeded");
                }
                results.push(DelegationTargetSummary {
                    environment_id: env.id,
                    device_name: env.device_name,
                    system_account: env.system_account,
                    instance_id: "unavailable".to_owned(),
                    tool: "unknown".to_owned(),
                    status: DelegationTargetStatus::Unavailable,
                    supports_delegation: false,
                });
            }
        }
    }
    Ok(results)
}

pub(crate) fn send_delegation_event_ack(
    control: &mpsc::UnboundedSender<DaemonSocketControl>,
    ack: DelegationEventAck,
) {
    if let Ok(serialized) = serde_json::to_string(&ack) {
        let _ = control.send(DaemonSocketControl::Send(Message::Text(serialized.into())));
    }
}

/// One connection-scoped delegation sync round. Conservative recovery only
/// creates this when expected cursors are non-empty; the round is single-use,
/// expects the exact expected delegation set in `done`, and is invalidated on
/// timeout, invalid/missing chunks, duplicate done or any invalid frame.
#[derive(Clone)]
pub(crate) struct DelegationSyncRound {
    pub(crate) environment_id: String,
    pub(crate) generation: u64,
    pub(crate) round_id: String,
    pub(crate) expected: Vec<DelegationSyncCursor>,
    expected_ids: HashSet<String>,
    pub(crate) receipts: bool,
    pub(crate) final_request_sent: bool,
    active: bool,
    deadline: tokio::time::Instant,
}

/// Production sync round wait timeout derived strictly from the frozen
/// protocol constants (default 30s, capped at 60s).
pub(crate) fn delegation_sync_wait_timeout() -> Duration {
    Duration::from_secs(DEFAULT_SYNC_WAIT_TIMEOUT_SECS.min(MAX_SYNC_WAIT_TIMEOUT_SECS))
}

impl DelegationSyncRound {
    pub(crate) fn new(
        environment_id: String,
        generation: u64,
        expected: Vec<DelegationSyncCursor>,
        timeout: Duration,
    ) -> Option<Self> {
        if expected.is_empty() || expected.len() > MAX_DELEGATION_SYNC_CURSORS {
            return None;
        }
        debug_assert!(expected.len() <= MAX_DELEGATION_SYNC_CURSORS);
        let round_id = format!("dsync_{}", &auth::generate_token()[..24]);
        debug_assert!(is_valid_delegation_id(&round_id));
        let expected_ids = expected
            .iter()
            .map(|cursor| cursor.delegation_id.clone())
            .collect();
        Some(Self {
            environment_id,
            generation,
            round_id,
            expected,
            expected_ids,
            receipts: false,
            final_request_sent: false,
            active: true,
            deadline: tokio::time::Instant::now() + timeout,
        })
    }

    pub(crate) fn mark_final_request_sent(&mut self) {
        self.final_request_sent = true;
    }

    pub(crate) fn invalidate(&mut self) {
        self.active = false;
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    pub(crate) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.active.then_some(self.deadline)
    }

    pub(crate) fn is_timed_out_at(&self, now: tokio::time::Instant) -> bool {
        self.active && now >= self.deadline
    }

    pub(crate) fn requests(&self, system_account: &str) -> Vec<DelegationSyncRequest> {
        let chunk_count = self.expected.len().div_ceil(MAX_DELEGATION_SYNC_CURSORS) as u32;
        let chunk_count = chunk_count.max(1);
        self.expected
            .chunks(MAX_DELEGATION_SYNC_CURSORS)
            .enumerate()
            .map(|(chunk_index, chunk)| DelegationSyncRequest {
                receipts: self.receipts,
                message_type: DELEGATION_SYNC_REQUEST_TYPE.to_owned(),
                environment_id: self.environment_id.clone(),
                connection_generation: self.generation,
                expected_system_account: system_account.to_owned(),
                sync_round_id: self.round_id.clone(),
                chunk_index: chunk_index as u32,
                chunk_count,
                final_chunk: chunk_index as u32 + 1 == chunk_count,
                delegations: chunk.to_vec(),
            })
            .collect()
    }

    pub(crate) fn exact_expected_match(&self, done: &DelegationSyncDone) -> bool {
        if done.delegations.len() != self.expected.len() {
            return false;
        }
        let mut seen = HashSet::new();
        done.delegations.iter().all(|status| {
            self.expected_ids.contains(&status.delegation_id)
                && seen.insert(status.delegation_id.as_str())
        })
    }
}

/// Process a Daemon `delegation_event` frame under `generation_gate -> IMMEDIATE tx`.
/// Returns `Some(DelegationEventAck)` only when inserted or an exact duplicate; returns
/// `None` (no ACK, zero mutation) on validation failure, conflict, or stale generation.
pub(crate) fn handle_delegation_event(
    state: &AppState,
    conn_environment_id: &str,
    conn_generation: u64,
    frame: DelegationEventFrame,
) -> Option<DelegationEventAck> {
    if validate_delegation_event_frame(&frame).is_err()
        || frame.environment_id != conn_environment_id
        || frame.connection_generation != conn_generation
    {
        tracing::warn!("delegation event rejected by protocol/binding guard");
        return None;
    }
    if let clowder_protocol::DelegationEventData::Interaction { interaction } = &frame.event {
        let child = state
            .store
            .find_delegation_by_child_session(&frame.child_session_id)
            .ok()??;
        let view = state.targets.session_capabilities_view(
            conn_environment_id,
            conn_generation,
            &child.target_instance_id,
            Some(&frame.child_session_id),
        );
        let kind = match interaction.as_ref() {
            clowder_protocol::ChatEventData::Permission { .. } => "permission",
            clowder_protocol::ChatEventData::Question { .. } => "question",
            _ => return None,
        };
        if view.delegation_request.as_deref() != Some(frame.child_request_id.as_str())
            || view.capabilities.tool != clowder_protocol::TOOL_OPENCODE
            || !view.interactions.iter().any(|entry| entry == kind)
        {
            return None;
        }
    }
    let now = auth::now_unix_secs();
    let result =
        state
            .targets
            .with_generation_current(conn_environment_id, conn_generation, || {
                state
                    .store
                    .append_daemon_delegation_event_with_chat_events(&frame, now)
            })?;
    match result {
        Ok((
            AppendDelegationEventResult::Inserted {
                delegation,
                became_terminal,
                ..
            },
            chat_events,
        )) => {
            for (account_id, chat_event) in chat_events {
                broadcast_chat_record(state, account_id, chat_event);
            }
            if became_terminal {
                state.targets.finish_delegated_turn(
                    conn_environment_id,
                    conn_generation,
                    &delegation.target_instance_id,
                    &frame.child_session_id,
                    &frame.child_request_id,
                );
                let _ = converge_delegation_result_delivery(state, &delegation.id, now);
            }
            let _ = state.delegation_updates.send(delegation.id);
            Some(DelegationEventAck {
                message_type: DELEGATION_EVENT_ACK_TYPE.to_owned(),
                environment_id: conn_environment_id.to_owned(),
                connection_generation: conn_generation,
                delegation_id: frame.delegation_id,
                child_request_id: frame.child_request_id,
                child_session_id: frame.child_session_id,
                event_id: frame.event_id,
                through_daemon_seq: frame.daemon_seq,
            })
        }
        Ok((AppendDelegationEventResult::Duplicate { .. }, _)) => Some(DelegationEventAck {
            message_type: DELEGATION_EVENT_ACK_TYPE.to_owned(),
            environment_id: conn_environment_id.to_owned(),
            connection_generation: conn_generation,
            delegation_id: frame.delegation_id,
            child_request_id: frame.child_request_id,
            child_session_id: frame.child_session_id,
            event_id: frame.event_id,
            through_daemon_seq: frame.daemon_seq,
        }),
        Ok((AppendDelegationEventResult::IgnoredStaleOrTerminal { .. }, _)) | Err(_) => None,
    }
}

/// Process a Daemon `delegation_sync_batch` frame.
/// Production conservative profile unconditionally rejects batches with zero
/// ACK and zero writes, even when `verified_delegation_id` is present.
pub(crate) fn handle_delegation_sync_batch(
    state: &AppState,
    conn_environment_id: &str,
    conn_system_account: &str,
    conn_generation: u64,
    round: &mut Option<DelegationSyncRound>,
    batch: &DelegationSyncBatch,
) -> Vec<DelegationEventAck> {
    let _ = (state, conn_system_account);
    tracing::warn!(
        environment_id = %conn_environment_id,
        "delegation sync batch rejected by conservative recovery profile"
    );
    if batch.environment_id == conn_environment_id
        && batch.connection_generation == conn_generation
        && let Some(active) = round.as_mut()
        && active.is_active()
        && active.environment_id == conn_environment_id
        && active.generation == conn_generation
    {
        active.invalidate();
    }
    Vec::new()
}

/// Process a Daemon `delegation_sync_done` frame.
/// Only the exact expected set is accepted once. A synced entry requires
/// a separately negotiated receipt for the same child.
/// A new generation advances atomically with lifecycle convergence inside the
/// same IMMEDIATE transaction; old-generation frames have zero side effects.
pub(crate) fn handle_delegation_sync_done(
    state: &AppState,
    conn_environment_id: &str,
    conn_system_account: &str,
    conn_generation: u64,
    round: &mut Option<DelegationSyncRound>,
    done: DelegationSyncDone,
) {
    // Binding guard runs before touching round state: a frame from another
    // environment/generation/account is zero side effect, including old-generation
    // frames arriving during a newer round.
    if done.environment_id != conn_environment_id
        || done.connection_generation != conn_generation
        || done.expected_system_account != conn_system_account
        || !validate_delegation_sync_done(&done)
    {
        if done.environment_id == conn_environment_id
            && done.connection_generation == conn_generation
            && let Some(active) = round.as_mut()
        {
            active.invalidate();
        }
        tracing::warn!("delegation sync done rejected by binding/schema guard");
        return;
    }
    let Some(active) = round.as_mut() else {
        return;
    };
    if !active.is_active() {
        return;
    }
    if active.is_timed_out_at(tokio::time::Instant::now()) {
        handle_delegation_sync_timeout(state, conn_environment_id, conn_generation, round);
        return;
    }
    if active.environment_id != conn_environment_id
        || active.generation != conn_generation
        || !active.final_request_sent
    {
        active.invalidate();
        tracing::warn!("delegation sync done rejected: round not ready");
        return;
    }
    if !active.exact_expected_match(&done) {
        active.invalidate();
        tracing::warn!("delegation sync done rejected: expected set mismatch");
        return;
    }
    for status in &done.delegations {
        if active.receipts && status.receipt.is_some() {
            continue;
        }
        if status.sync_state != DelegationSyncState::NeedsVerification
            || status.reason.is_none()
            || status.authoritative_state.is_some()
        {
            active.invalidate();
            tracing::warn!("delegation sync done rejected: unsupported sync state");
            return;
        }
        let reason = status.reason.expect("checked above").as_str();
        if !matches!(
            reason,
            "daemon_restarted"
                | "buffer_truncated"
                | "history_incomplete"
                | "session_mapping_missing"
                | "session_binding_changed"
                | "snapshot_unavailable"
        ) {
            active.invalidate();
            tracing::warn!("delegation sync done rejected: invalid verification reason");
            return;
        }
    }
    let now = auth::now_unix_secs();
    let outcome =
        state
            .targets
            .with_generation_current(conn_environment_id, conn_generation, || {
                state.store.apply_delegation_sync_with_events(
                    conn_environment_id,
                    conn_generation,
                    &done,
                    now,
                )
            });
    match outcome {
        Some(Ok(updates)) => {
            active.invalidate();
            // Merge duplicate updates for the same instance fail-closed (any
            // `false` wins) so capability state never depends on status order.
            let mut merged: BTreeMap<String, bool> = BTreeMap::new();
            for (owner, event) in updates.events {
                broadcast_chat_record(state, owner, event);
            }
            for id in updates.recovered {
                let _ = converge_delegation_result_delivery(state, &id, now);
            }
            for (instance_id, supports_delegation) in updates.capabilities {
                merged
                    .entry(instance_id)
                    .and_modify(|supports| *supports = *supports && supports_delegation)
                    .or_insert(supports_delegation);
            }
            for (instance_id, supports_delegation) in merged {
                state.targets.set_delegation_capability(
                    conn_environment_id,
                    conn_generation,
                    &instance_id,
                    supports_delegation,
                );
            }
            for status in &done.delegations {
                let _ = state.delegation_updates.send(status.delegation_id.clone());
            }
            tracing::info!(
                environment_id = %conn_environment_id,
                connection_generation = conn_generation,
                delegation_count = done.delegations.len(),
                "delegation sync round converged"
            );
        }
        Some(Err(_)) => {
            active.invalidate();
            tracing::warn!(
                environment_id = %conn_environment_id,
                connection_generation = conn_generation,
                "delegation sync done transaction failed and rolled back"
            );
        }
        None => {
            active.invalidate();
            tracing::warn!("delegation sync done rejected: stale connection generation");
        }
    }
}

/// Handle one expired delegation sync round: converge still-current non-terminal
/// expected delegations to `uncertain(sync_wait_timeout)`, invalidate the round
/// so any later done is rejected, and never touch a replaced generation.
pub(crate) fn handle_delegation_sync_timeout(
    state: &AppState,
    conn_environment_id: &str,
    conn_generation: u64,
    round: &mut Option<DelegationSyncRound>,
) {
    let Some(active) = round.as_mut() else {
        return;
    };
    if !active.is_active() {
        return;
    }
    let expected_ids: Vec<String> = active
        .expected
        .iter()
        .map(|cursor| cursor.delegation_id.clone())
        .collect();
    let now = auth::now_unix_secs();
    let outcome =
        state
            .targets
            .with_generation_current(conn_environment_id, conn_generation, || {
                state.store.converge_delegations_on_sync_timeout(
                    conn_environment_id,
                    conn_generation,
                    &expected_ids,
                    now,
                )
            });
    active.invalidate();
    match outcome {
        Some(Ok(count)) => {
            tracing::info!(
                environment_id = %conn_environment_id,
                connection_generation = conn_generation,
                converged_delegations = count,
                reason = "sync_wait_timeout",
                "delegation sync round timed out"
            );
        }
        Some(Err(_)) => {
            tracing::warn!(
                environment_id = %conn_environment_id,
                connection_generation = conn_generation,
                "delegation sync round timeout convergence failed"
            );
        }
        None => {
            tracing::info!(
                environment_id = %conn_environment_id,
                connection_generation = conn_generation,
                "delegation sync round timeout ignored for stale generation"
            );
        }
    }
}

#[cfg(test)]
mod target_handle_unit_tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn sample_handle_record(
        account_id: i64,
        parent_session_id: &str,
        issued_at: i64,
        directory: &str,
        canonical_directory: &str,
    ) -> HandleRecord {
        let target = DelegationTargetSpec {
            environment_id: "env_unit_0123456789".into(),
            instance_id: "opencode-work".into(),
            system_account: "devuser".into(),
            directory: directory.to_owned(),
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet".into(),
            variant: String::new(),
        };
        let fp_base =
            HandleRecord::compute_fingerprint_base(parent_session_id, &target, canonical_directory);
        HandleRecord {
            account_id,
            caller_kind: DelegationPrincipalKind::HttpBrowser,
            caller_id: format!("account:{account_id}"),
            parent_session_id: parent_session_id.to_owned(),
            parent_environment_id: None,
            outer_delegation_id: None,
            outer_controller_epoch: None,
            environment_id: target.environment_id,
            instance_id: target.instance_id,
            system_account: target.system_account,
            directory: target.directory,
            canonical_directory: canonical_directory.to_owned(),
            provider_id: target.provider_id,
            model_id: target.model_id,
            variant: target.variant,
            tool: "opencode".into(),
            capabilities: ResolvedTargetCapabilities::all_blocked_catalog_cache(),
            tool_source: ResolvedTargetToolSource::CatalogCache,
            connection_generation: 1,
            catalog_revision: 1,
            catalog_digest: [0xAB; 32],
            issued_at,
            expires_at: issued_at + DELEGATION_HANDLE_TTL_SECS,
            used_at: None,
            redeeming_at: None,
            fingerprint_base: fp_base,
        }
    }

    #[test]
    fn handle_store_ttl_120s_tombstone_300s_quotas_4kib_16mib_and_no_plaintext() {
        let mut store = DelegationHandleStore::new();
        let t0 = 1_700_000_000i64;
        let rec = sample_handle_record(1, "ses_parent_0000000000000001", t0, "/work", "/work");
        let (handle, expires_at) = store.insert_record(rec.clone(), t0).unwrap();
        assert_eq!(expires_at, t0 + 120);
        assert!(is_valid_delegation_target_handle(&handle));
        // Plaintext handle never appears in HandleRecord Debug or serialized bytes.
        let dbg_str = format!("{rec:?}");
        let json_str = serde_json::to_string(&rec).unwrap();
        assert!(!dbg_str.contains(&handle));
        assert!(!json_str.contains(&handle));

        let caller = HandleCallerBinding {
            account_id: 1,
            caller_kind: DelegationPrincipalKind::HttpBrowser,
            caller_id: "account:1",
            parent_session_id: "ses_parent_0000000000000001",
            parent_environment_id: None,
            outer_delegation_id: None,
            outer_controller_epoch: None,
        };

        // Valid at t0 + 119; expired at t0 + 120.
        assert!(
            store
                .peek_for_idempotency(&handle, &caller, t0 + 119)
                .is_ok()
        );
        assert_eq!(
            store.begin_redeem(&handle, &caller, t0 + 120).unwrap_err(),
            HandleStoreError::Expired
        );
        // Tombstone remains until t0 + 120 + 299; purged at t0 + 120 + 300 -> NotFound.
        assert_eq!(
            store
                .begin_redeem(&handle, &caller, t0 + 120 + 299)
                .unwrap_err(),
            HandleStoreError::Expired
        );
        assert_eq!(
            store
                .begin_redeem(&handle, &caller, t0 + 120 + 300)
                .unwrap_err(),
            HandleStoreError::NotFound
        );

        // Single record > 4 KiB (even though directory & canonical_directory <= 4096 each) -> 429 immediately.
        let dir_3k = format!("/{}", "a".repeat(2500));
        let canon_3k = format!("/{}", "b".repeat(2500));
        let oversized =
            sample_handle_record(1, "ses_parent_0000000000000001", t0, &dir_3k, &canon_3k);
        assert!(oversized.serialized_utf8_bytes().unwrap() > DELEGATION_HANDLE_MAX_RECORD_BYTES);
        assert!(matches!(
            store.insert_record(oversized, t0),
            Err(HandleStoreError::LimitExceeded { .. })
        ));

        // Per-parent active cap = 16; tombstones do NOT count toward per-parent/per-account active cap.
        let mut parent_handles = Vec::new();
        for _ in 0..DELEGATION_HANDLE_MAX_ACTIVE_PER_PARENT {
            let (h, _) = store
                .insert_record(
                    sample_handle_record(1, "ses_parent_quota_000000001", t0, "/work", "/work"),
                    t0,
                )
                .unwrap();
            parent_handles.push(h);
        }
        assert!(matches!(
            store.insert_record(
                sample_handle_record(1, "ses_parent_quota_000000001", t0, "/work", "/work"),
                t0,
            ),
            Err(HandleStoreError::LimitExceeded { .. })
        ));
        // Consume one handle -> becomes tombstone -> frees 1 active slot for this parent!
        let caller_q = HandleCallerBinding {
            account_id: 1,
            caller_kind: DelegationPrincipalKind::HttpBrowser,
            caller_id: "account:1",
            parent_session_id: "ses_parent_quota_000000001",
            parent_environment_id: None,
            outer_delegation_id: None,
            outer_controller_epoch: None,
        };
        let (hash0, tok0, _, _lease0) = store
            .begin_redeem(&parent_handles[0], &caller_q, t0)
            .unwrap();
        store.commit_redeem_used(hash0, tok0, t0);
        assert!(store.is_handle_used_tombstone(&parent_handles[0]));
        assert!(
            store
                .insert_record(
                    sample_handle_record(1, "ses_parent_quota_000000001", t0, "/work", "/work"),
                    t0,
                )
                .is_ok()
        );

        // Per-account active cap = 64 across 4 parents (16 * 4 = 64); 65th fails 429.
        let mut store2 = DelegationHandleStore::new();
        for p in 0..4 {
            let pid = format!("ses_parent_acc_quota_00000{p}");
            for _ in 0..16 {
                store2
                    .insert_record(sample_handle_record(2, &pid, t0, "/w", "/w"), t0)
                    .unwrap();
            }
        }
        assert!(matches!(
            store2.insert_record(
                sample_handle_record(2, "ses_parent_acc_quota_000005", t0, "/w", "/w"),
                t0,
            ),
            Err(HandleStoreError::LimitExceeded { .. })
        ));
    }

    #[test]
    fn handle_store_global_4096_active_tombstone_and_3mib_response_memory_budget() {
        let mut store = DelegationHandleStore::new();
        let t0 = 1_700_000_000i64;

        // Simulate a ~3 MiB TargetResponse payload: verify HandleRecord NEVER retains
        // the huge response/models/projection and stays bounded across all 4096 active handles.
        let huge_payload = "x".repeat(3 * 1024 * 1024);
        assert!(huge_payload.len() >= 3 * 1024 * 1024);
        let mut issued = Vec::with_capacity(DELEGATION_HANDLE_MAX_ACTIVE_GLOBAL);
        for i in 0..DELEGATION_HANDLE_MAX_ACTIVE_GLOBAL {
            let account_id = (i / 64) as i64 + 1;
            let parent_id = format!("ses_parent_mem_{:012}", i / 16);
            let rec = sample_handle_record(account_id, &parent_id, t0, "/work/repo", "/work/repo");
            let (h, _) = store.insert_record(rec, t0).unwrap();
            issued.push(h);
        }
        assert_eq!(store.active_len(), DELEGATION_HANDLE_MAX_ACTIVE_GLOBAL);
        assert!(store.total_active_bytes() < DELEGATION_HANDLE_MAX_TOTAL_BYTES);
        // 4097th active handle returns 429 and does NOT evict unexpired active handles.
        assert!(matches!(
            store.insert_record(
                sample_handle_record(999, "ses_parent_mem_overflow_01", t0, "/w", "/w"),
                t0,
            ),
            Err(HandleStoreError::LimitExceeded { .. })
        ));
        assert_eq!(store.active_len(), DELEGATION_HANDLE_MAX_ACTIVE_GLOBAL);
        assert!(store.is_handle_active(&issued[0]));

        // Advance clock to t0 + 120: all 4096 active handles expire into 4096 tombstones.
        store.cleanup(t0 + 120);
        assert_eq!(store.active_len(), 0);
        assert_eq!(
            store.tombstone_len(),
            DELEGATION_HANDLE_MAX_TOMBSTONE_GLOBAL
        );
        // Tombstone cap (4096) full within 300s window -> new insert returns 429 and does NOT evict tombstones!
        assert!(matches!(
            store.insert_record(
                sample_handle_record(999, "ses_parent_mem_overflow_01", t0 + 120, "/w", "/w"),
                t0 + 120,
            ),
            Err(HandleStoreError::LimitExceeded { retry_after_secs }) if retry_after_secs > 0
        ));
        assert_eq!(
            store.tombstone_len(),
            DELEGATION_HANDLE_MAX_TOMBSTONE_GLOBAL
        );

        // Advance clock to t0 + 120 + 300: tombstones purge and new insert succeeds.
        assert!(
            store
                .insert_record(
                    sample_handle_record(
                        999,
                        "ses_parent_mem_overflow_01",
                        t0 + 120 + 300,
                        "/w",
                        "/w"
                    ),
                    t0 + 120 + 300,
                )
                .is_ok()
        );
        assert_eq!(store.tombstone_len(), 0);

        // Verify real DELEGATION_HANDLE_MAX_TOTAL_BYTES (16 MiB) with 4096 max-bounded records
        // (~4000B each, <= 4 KiB per record): total approaches 16 MiB and never exceeds it.
        let mut store_16mib = DelegationHandleStore::new();
        let dir_1300 = format!("/{}", "a".repeat(1300));
        let canon_1300 = format!("/{}", "b".repeat(1300));
        let near_4k =
            sample_handle_record(1, "ses_parent_16m_0000000001", t0, &dir_1300, &canon_1300);
        let near_4k_bytes = near_4k.serialized_utf8_bytes().unwrap();
        assert!(
            near_4k_bytes > 3500 && near_4k_bytes <= DELEGATION_HANDLE_MAX_RECORD_BYTES,
            "near_4k record size {near_4k_bytes} must be in (3500, 4096]"
        );
        for i in 0..DELEGATION_HANDLE_MAX_ACTIVE_GLOBAL {
            let account_id = (i / 64) as i64 + 1;
            let parent_id = format!("ses_parent_16m_{:012}", i / 16);
            let rec = sample_handle_record(account_id, &parent_id, t0, &dir_1300, &canon_1300);
            store_16mib.insert_record(rec, t0).unwrap();
        }
        assert_eq!(
            store_16mib.active_len(),
            DELEGATION_HANDLE_MAX_ACTIVE_GLOBAL
        );
        assert!(store_16mib.total_active_bytes() > 14 * 1024 * 1024);
        assert!(store_16mib.total_active_bytes() <= DELEGATION_HANDLE_MAX_TOTAL_BYTES);
        assert!(matches!(
            store_16mib.insert_record(
                sample_handle_record(
                    999,
                    "ses_parent_16m_overflow_01",
                    t0,
                    &dir_1300,
                    &canon_1300
                ),
                t0,
            ),
            Err(HandleStoreError::LimitExceeded { .. })
        ));

        // Total active byte budget check when active_len < 4096 also triggers 429.
        let mut small_budget = DelegationHandleStore::with_max_total_bytes(2048);
        let r1 = sample_handle_record(1, "ses_parent_budget_0000001", t0, "/w", "/w");
        let sz = r1.serialized_utf8_bytes().unwrap();
        assert!(sz < 2048);
        small_budget.insert_record(r1.clone(), t0).unwrap();
        let mut hit_429 = false;
        for _ in 0..10 {
            if matches!(
                small_budget.insert_record(r1.clone(), t0),
                Err(HandleStoreError::LimitExceeded { .. })
            ) {
                hit_429 = true;
                break;
            }
        }
        assert!(hit_429, "total byte budget must enforce 429 limit_exceeded");
    }

    #[test]
    fn manager_default_clock_is_system_time_and_test_clock_is_instance_local() {
        let before = crate::auth::now_unix_secs();
        let default_manager = DelegationHandleManager::new();
        let observed = default_manager.now();
        let after = crate::auth::now_unix_secs();
        assert!(
            observed >= before && observed <= after,
            "production default clock must track system time"
        );

        default_manager.set_clock_for_test(Arc::new(|| 1_234_567));
        assert_eq!(default_manager.now(), 1_234_567);
        // Injection is scoped to the instance under test; another manager
        // (production constructor) must keep using the system clock.
        let other_manager = DelegationHandleManager::new();
        assert!(
            other_manager.now() > 1_234_567,
            "test clock injection must not affect other managers"
        );
    }

    #[test]
    fn handle_rate_ledger_and_poison_redeeming_recovery_with_injected_clock() {
        let clock_val = Arc::new(AtomicI64::new(2_000_000));
        let clock_ref = Arc::clone(&clock_val);
        let mgr = Arc::new(DelegationHandleManager::new());
        mgr.set_clock_for_test(Arc::new(move || clock_ref.load(Ordering::SeqCst)));

        // Per-parent limit: 8 per 60s.
        for _ in 0..8 {
            assert!(
                mgr.check_and_record_rate(1, "ses_p1_00000000000000001")
                    .is_ok()
            );
        }
        assert!(matches!(
            mgr.check_and_record_rate(1, "ses_p1_00000000000000001"),
            Err(secs) if secs == 60
        ));

        // Account limit: 30 per 60s across multiple parents (8 already used on p1).
        for p in 2..=4 {
            let pid = format!("ses_p{p}_00000000000000001");
            for _ in 0..7 {
                assert!(mgr.check_and_record_rate(1, &pid).is_ok());
            }
        }
        // 8 + 21 = 29 used so far; 30th succeeds on p5; 31st hits 429.
        assert!(
            mgr.check_and_record_rate(1, "ses_p5_00000000000000001")
                .is_ok()
        );
        assert!(matches!(
            mgr.check_and_record_rate(1, "ses_p5_00000000000000001"),
            Err(secs) if secs == 60
        ));

        // Advance injected clock by 60s -> window resets deterministically.
        clock_val.store(2_000_060, Ordering::SeqCst);
        assert!(
            mgr.check_and_record_rate(1, "ses_p1_00000000000000001")
                .is_ok()
        );

        // B1 regression: live HandleRedemptionGuard vs orphaned Redeeming across poison.
        // 1. Mint H1 (live redeeming), H2 (unexpired orphan redeeming), H3 (expired orphan redeeming).
        let now = mgr.now();
        let (h1, _) = mgr
            .insert_record(sample_handle_record(
                1,
                "ses_poison_0000000000001",
                now,
                "/work",
                "/work",
            ))
            .unwrap();
        let (h2_orphan, _) = mgr
            .insert_record(sample_handle_record(
                1,
                "ses_poison_0000000000001",
                now,
                "/work",
                "/work",
            ))
            .unwrap();
        let mut rec_h3 =
            sample_handle_record(1, "ses_poison_0000000000001", now - 110, "/work", "/work");
        rec_h3.expires_at = now + 5;
        let (h3_exp_orphan, _) = mgr.insert_record(rec_h3).unwrap();

        let caller = HandleCallerBinding {
            account_id: 1,
            caller_kind: DelegationPrincipalKind::HttpBrowser,
            caller_id: "account:1",
            parent_session_id: "ses_poison_0000000000001",
            parent_environment_id: None,
            outer_delegation_id: None,
            outer_controller_epoch: None,
        };

        // H1 holds a live HandleRedemptionGuard (in-flight redemption).
        let (h1_hash, h1_tok, _, h1_lease) = mgr.begin_redeem(&h1, &caller).unwrap();
        let mut h1_guard = HandleRedemptionGuard::new(Arc::clone(&mgr), h1_hash, h1_tok, h1_lease);
        // Concurrent second redeem of H1 -> immediate 409 target_handle_redeeming.
        assert_eq!(
            mgr.begin_redeem(&h1, &caller).unwrap_err(),
            HandleStoreError::Redeeming
        );

        // H2 and H3 enter Redeeming then drop their leases WITHOUT settling (panic orphans).
        {
            let (_h2_hash, _h2_tok, _, _h2_lease) = mgr.begin_redeem(&h2_orphan, &caller).unwrap();
            let (_h3_hash, _h3_tok, _, _h3_lease) =
                mgr.begin_redeem(&h3_exp_orphan, &caller).unwrap();
        }
        // Advance clock past H3's expires_at (still within H1 and H2 TTL).
        clock_val.store(now + 10, Ordering::SeqCst);

        // Deliberately poison the store mutex while H1 is actively redeeming and H2/H3 are orphans.
        let store_arc = mgr.store_arc();
        let poison_arc = Arc::clone(&store_arc);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = poison_arc.lock().unwrap();
            panic!("intentional poison test");
        }));
        assert!(store_arc.is_poisoned());

        // Another request runs check_and_record_rate + peek_for_idempotency:
        // - Poison recovery executes ONCE and clears poison flag!
        // - H1 (live guard) MUST STAY Redeeming (never revived to Active!).
        // - H2 (unexpired orphan) recovers to Active; H3 (expired orphan) transitions to Expired tombstone.
        assert!(
            mgr.check_and_record_rate(2, "ses_other_000000000000001")
                .is_ok()
        );
        assert!(
            !store_arc.is_poisoned(),
            "with_store MUST clear_poison after single recovery"
        );
        assert_eq!(mgr.with_store(|s, _| s.poison_recoveries()), 1);

        // Peek/cleanup/rate operations MUST NOT re-trigger poison recovery or revive H1!
        assert_eq!(
            mgr.peek_for_idempotency(&h1, &caller).unwrap_err(),
            HandleStoreError::Redeeming
        );
        assert_eq!(
            mgr.begin_redeem(&h1, &caller).unwrap_err(),
            HandleStoreError::Redeeming
        );
        mgr.cleanup_now();
        assert_eq!(mgr.with_store(|s, _| s.poison_recoveries()), 1);
        assert!(mgr.with_store(|s, _| s.is_handle_redeeming(&h1)));

        // H2 orphan recovered cleanly to Active; H3 expired orphan is Expired tombstone.
        assert!(mgr.with_store(|s, _| s.is_handle_active(&h2_orphan)));
        assert_eq!(
            mgr.begin_redeem(&h3_exp_orphan, &caller).unwrap_err(),
            HandleStoreError::Expired
        );
        let (h2_hash, h2_tok, _, _h2_lease2) = mgr
            .begin_redeem(&h2_orphan, &caller)
            .expect("orphan H2 recovered");
        mgr.commit_redeem_used(h2_hash, h2_tok);
        assert_eq!(
            mgr.begin_redeem(&h2_orphan, &caller).unwrap_err(),
            HandleStoreError::Used
        );

        // Even if clock advances past H1's TTL AFTER SQLite commits and BEFORE finish_used,
        // cleanup MUST NOT expire H1 or lose its Used tombstone!
        h1_guard.mark_committed();
        clock_val.store(now + DELEGATION_HANDLE_TTL_SECS + 5, Ordering::SeqCst);
        mgr.cleanup_now();
        assert!(
            mgr.with_store(|s, _| s.is_handle_redeeming(&h1)),
            "committed in-flight H1 must not be expired by cleanup before finish_used"
        );
        h1_guard.finish_used();
        assert!(mgr.with_store(|s, _| s.is_handle_used_tombstone(&h1)));
        assert_eq!(
            mgr.begin_redeem(&h1, &caller).unwrap_err(),
            HandleStoreError::Used
        );

        // Verify outer_epoch_min bounded cleanup after TTL + tombstone window.
        let epoch_t = mgr.now();
        mgr.record_outer_epoch("dlg_outer_prune_0123456789ab", 5);
        assert_eq!(
            mgr.with_store(|s, _| s.outer_epoch_min_for_test("dlg_outer_prune_0123456789ab")),
            Some(5)
        );
        clock_val.store(
            epoch_t + DELEGATION_HANDLE_TTL_SECS + DELEGATION_HANDLE_TOMBSTONE_TTL_SECS + 1,
            Ordering::SeqCst,
        );
        mgr.cleanup_now();
        assert_eq!(
            mgr.with_store(|s, _| s.outer_epoch_min_for_test("dlg_outer_prune_0123456789ab")),
            None
        );
    }

    #[tokio::test]
    async fn lock_order_probe_and_commit_point_pre_post_cancel_panic_recovery() {
        use crate::presence::Presence;
        use crate::targets::TargetBroker;
        use axum::http::HeaderValue;
        use clowder_protocol::{
            CapabilityEntry, CapabilitySource, InteractionCapabilityEntries, TARGET_RESPONSE_TYPE,
            TargetCapabilityProjection, TargetModelView, TargetResponse,
        };
        use tokio::sync::{Semaphore, broadcast};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("lock_order.db");
        let (store, _) = Store::open_for_init(&db_path).unwrap();
        store.create_initial_account("alice", "hash", 100).unwrap();
        let store = Arc::new(store);
        let account_id: i64 = 1;
        let env_id = "env_lock_0123456789abc";
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE accounts SET capabilities = ?1 WHERE id = ?2",
                rusqlite::params![
                    serde_json::to_string(&[
                        "delegation",
                        "write_sessions",
                        "read_targets",
                        "control_stop"
                    ])
                    .unwrap(),
                    account_id
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO environments (id, name, created_at) VALUES (?1, 'devbox', 100)",
                rusqlite::params![env_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO environment_identities
                    (environment_id, device_name, system_account, status, created_at)
                 VALUES (?1, 'devbox', 'alice', 'active', 100)",
                rusqlite::params![env_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pairing_invitations
                    (id, token_hash, created_by_account_id, created_at, expires_at,
                     status, environment_id)
                 VALUES ('pair_lock_01', x'00', ?1, 100, 999999, 'consumed', ?2)",
                rusqlite::params![account_id, env_id],
            )
            .unwrap();
        }

        let parent_ses = "ses_lock_parent_0123456789ab";
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO chat_sessions
                    (id, account_id, environment_id, instance_id, directory, canonical_directory,
                     provider_id, model_id, variant, created_at, updated_at, bot_id, bot_snapshot)
                 VALUES (?1, ?2, ?3, 'opencode-work', '/tmp/work', '/tmp/work', 'openai', 'gpt-5', 'default', 100, 100, NULL, NULL)",
                rusqlite::params![parent_ses, account_id, env_id],
            )
            .unwrap();

        let presence = Arc::new(Presence::new());
        let targets = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let mut conn = targets.connect(env_id).unwrap();
        let generation = conn.generation;
        let (revocations, _) = broadcast::channel(8);
        let (chat_events, _) = broadcast::channel(8);
        let (delegation_updates, _) = broadcast::channel(8);
        let state = AppState {
            web: crate::web::WebState {
                web_dir: Arc::new(dir.path().to_path_buf()),
            },
            store: Arc::clone(&store),
            session_ttl_secs: 60,
            pairing_ttl_secs: 60,
            limiter: Arc::new(crate::limiter::LoginRateLimiter::new(
                5,
                Duration::from_secs(60),
                16,
            )),
            token_create_limiter: Arc::new(crate::limiter::RateLimiter::new(
                16,
                Duration::from_secs(60),
                16,
            )),
            token_revoke_limiter: Arc::new(crate::limiter::RateLimiter::new(
                32,
                Duration::from_secs(60),
                16,
            )),
            token_validation_limiter: Arc::new(crate::limiter::RateLimiter::new(
                120,
                Duration::from_secs(60),
                16,
            )),
            device_create_limiter: Arc::new(crate::limiter::RateLimiter::new(
                30,
                Duration::from_secs(60),
                16,
            )),
            device_poll_limiter: Arc::new(crate::limiter::RateLimiter::new(
                120,
                Duration::from_secs(60),
                16,
            )),
            device_cancel_limiter: Arc::new(crate::limiter::RateLimiter::new(
                30,
                Duration::from_secs(60),
                16,
            )),
            device_secrets: Arc::new(Mutex::new(HashMap::new())),
            device_flow_gate: Arc::new(Mutex::new(())),
            dummy_hash: Arc::new("dummy".into()),
            hash_semaphore: Arc::new(Semaphore::new(1)),
            revocations,
            presence: Arc::clone(&presence),
            targets: Arc::clone(&targets),
            chat_events,
            delegation_updates,
            delegation_handles: Arc::new(DelegationHandleManager::new()),
            chat_stop_handoffs: Arc::new(ChatStopTimeoutHandoffs::new()),
            chat_attempts: Arc::new(ChatAttemptTracker::default()),
        };

        // Responder for target_request and delegation_submit.
        let targets_bg = Arc::clone(&targets);
        let pending_bg = Arc::clone(&conn.pending);
        let submit_pending_bg = Arc::clone(&conn.delegation_submit_pending);
        let env_bg = env_id.to_owned();
        let responder = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(req) = conn.outbound.recv() => {
                        let parsed: Value = serde_json::from_str(&req.payload).unwrap();
                        let request_id = parsed["request_id"].as_str().unwrap().to_owned();
                        let action = parsed["action"].as_str().unwrap().to_owned();
                        let resp = TargetResponse {
                            bot_memory_proof: None,
                            supports_bot_prompt: false,
                            message_type: TARGET_RESPONSE_TYPE.to_owned(),
                            request_id,
                            environment_id: env_bg.clone(),
                            action,
                            ok: true,
                            instances: Vec::new(),
                            instance_id: Some("opencode-work".into()),
                            directory: Some("/tmp/work".into()),
                            canonical_directory: Some("/tmp/work".into()),
                            models: vec![TargetModelView {
                                provider_id: "openai".into(),
                                id: "gpt-5".into(),
                                name: "GPT-5".into(),
                                variants: vec!["default".into()],
                                tools: true,
                            }],
                            interactions: vec!["permission".into()],
                            supports_interrupt: true,
                            supports_delegation: true,
                            capabilities: Some(TargetCapabilityProjection {
                                tool: "opencode".into(),
                                instance_id: "opencode-work".into(),
                                connection_generation: generation,
                                interactions: InteractionCapabilityEntries {
                                    permission: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
                                    question: CapabilityEntry::confirmed(false, CapabilitySource::Probe),
                                },
                                supports_interrupt: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
                                supports_history_replay: CapabilityEntry::BLOCKED,
                                supports_permission_reject_message: CapabilityEntry::BLOCKED,
                                supports_steer: CapabilityEntry::confirmed(false, CapabilitySource::AdapterProjection),
                                supports_tool_injection: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
                                supports_config_options: CapabilityEntry::BLOCKED,
                                config_options: Vec::new(),
                            }),
                            error: None,
                        };
                        targets_bg.complete(&pending_bg, resp);
                    }
                    Some(sub) = conn.delegation_submit_outbound.recv() => {
                        let parsed: DelegationSubmit = serde_json::from_str(&sub.payload).unwrap();
                        let ack = clowder_protocol::DelegationSubmitAck {
                            message_type: clowder_protocol::DELEGATION_SUBMIT_ACK_TYPE.into(),
                            delegation_id: parsed.delegation_id,
                            child_request_id: parsed.child_request_id,
                            child_session_id: parsed.child_session_id,
                            environment_id: env_bg.clone(),
                            connection_generation: generation,
                            ok: true,
                            error: None,
                            interactions: vec!["permission".into()],
                            supports_interrupt: true,
                            supports_delegation: true,
                        };
                        targets_bg.complete_delegation_submit(&submit_pending_bg, ack);
                    }
                    else => break,
                }
            }
        });

        let browser_ctx = || AuthContext {
            account_id,
            username: "alice".into(),
            method: AuthMethod::Browser(crate::server::BrowserAuth {
                transport: crate::server::Transport::Https,
                session_id: 1,
                csrf_token: "csrf_lock_tok".into(),
            }),
        };
        let mut_headers = |idem: Option<&str>| {
            let mut h = HeaderMap::new();
            h.insert("origin", HeaderValue::from_static("https://test.local"));
            h.insert("host", HeaderValue::from_static("test.local"));
            h.insert("x-csrf-token", HeaderValue::from_static("csrf_lock_tok"));
            if let Some(k) = idem {
                h.insert("idempotency-key", HeaderValue::from_str(k).unwrap());
            }
            h
        };
        let resolve_one = || {
            let st = state.clone();
            let ctx = browser_ctx();
            let hdrs = mut_headers(None);
            async move {
                let body = json!({
                    "parent_session_id": parent_ses,
                    "target": {
                        "environment_id": env_id,
                        "instance_id": "opencode-work",
                        "system_account": "alice",
                        "directory": "/tmp/work",
                        "provider_id": "openai",
                        "model_id": "gpt-5",
                        "variant": "default"
                    }
                })
                .to_string();
                let resp = resolve_delegation_target_http(
                    State(st),
                    Extension(ctx),
                    hdrs,
                    "https://test.local/api/delegations/target/resolve"
                        .parse()
                        .unwrap(),
                    Body::from(body),
                )
                .await;
                assert_eq!(resp.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                let val: Value = serde_json::from_slice(&bytes).unwrap();
                val["target_handle"].as_str().unwrap().to_owned()
            }
        };

        // Case 1: Pre-SQLite-commit panic inside generation_gate:
        // - verifies handle mutex is FREE inside generation_gate (lock order proof!)
        // - SQLite does NOT commit (0 delegations)
        // - HandleRedemptionGuard::drop restores handle back to Active!
        let handle1 = resolve_one().await;
        let hook_pre = TestRedeemHookHandle::install(
            &state.delegation_handles,
            TestRedeemHookPoint::BeforeSqliteCommitInGate,
            TestRedeemHookAction::Panic,
        );
        let st1 = state.clone();
        let h1 = handle1.clone();
        let hdrs1 = mut_headers(Some("idem-pre-panic"));
        let ctx1 = browser_ctx();
        let join_pre = tokio::spawn(async move {
            let body = json!({
                "parent_session_id": parent_ses,
                "target_handle": h1,
                "task_text": "pre panic task",
                "references": []
            })
            .to_string();
            create_delegation_http(
                State(st1),
                Extension(ctx1),
                hdrs1,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(body),
            )
            .await
        });
        assert!(join_pre.await.is_err(), "pre-commit hook must panic");
        assert!(
            hook_pre.handle_mutex_was_free(),
            "handle mutex MUST NOT be held inside generation_gate / SQLite tx"
        );
        assert!(
            hook_pre.generation_gate_was_locked(),
            "generation_gate MUST be held before SQLite IMMEDIATE tx"
        );
        let count_after_pre: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count_after_pre, 0);
        // Handle was restored to active and is NOT stuck in redeeming!
        assert!(
            state
                .delegation_handles
                .with_store(|s, _| s.is_handle_active(&handle1))
        );

        // Case 2: Post-SQLite-commit cancellation (drop task after SQLite commits, before finish_used):
        // - SQLite committed 1 delegation
        // - HandleRedemptionGuard::drop STILL commits handle to Used tombstone (never reverts to active!)
        // - Replay of handle1 MUST fail with 409 target_handle_used!
        let hook_post_cancel = TestRedeemHookHandle::install(
            &state.delegation_handles,
            TestRedeemHookPoint::AfterSqliteCommitBeforeUsed,
            TestRedeemHookAction::Pause,
        );
        let st2 = state.clone();
        let h1_cancel = handle1.clone();
        let hdrs2 = mut_headers(Some("idem-post-cancel"));
        let ctx2 = browser_ctx();
        let cancel_task = tokio::spawn(async move {
            let body = json!({
                "parent_session_id": parent_ses,
                "target_handle": h1_cancel,
                "task_text": "post cancel task",
                "references": []
            })
            .to_string();
            create_delegation_http(
                State(st2),
                Extension(ctx2),
                hdrs2,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(body),
            )
            .await
        });
        hook_post_cancel.wait_entered().await;
        // Abort (cancel) the future right after SQLite committed!
        cancel_task.abort();
        let _ = cancel_task.await;
        assert!(
            state
                .delegation_handles
                .with_store(|s, _| s.is_handle_used_tombstone(&handle1)),
            "post-commit cancel MUST commit handle as used tombstone, never revert to active"
        );
        let count_after_cancel: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count_after_cancel, 1);

        // Replay of handle1 with a new key MUST return 409 target_handle_used.
        let replay_resp = create_delegation_http(
            State(state.clone()),
            Extension(browser_ctx()),
            mut_headers(Some("idem-post-cancel-replay")),
            "https://test.local/api/delegations".parse().unwrap(),
            Body::from(
                json!({
                    "parent_session_id": parent_ses,
                    "target_handle": handle1,
                    "task_text": "replay after post-commit cancel",
                    "references": []
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(replay_resp.status(), StatusCode::CONFLICT);
        let rb = axum::body::to_bytes(replay_resp.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&rb).unwrap()["error"],
            "target_handle_used"
        );

        // Case 3: Post-SQLite-commit panic -> handle STILL transitions to used tombstone!
        let handle2 = resolve_one().await;
        let _hook_post_panic = TestRedeemHookHandle::install(
            &state.delegation_handles,
            TestRedeemHookPoint::AfterSqliteCommitBeforeUsed,
            TestRedeemHookAction::Panic,
        );
        let st3 = state.clone();
        let h2 = handle2.clone();
        let hdrs3 = mut_headers(Some("idem-post-panic"));
        let ctx3 = browser_ctx();
        let join_post_panic = tokio::spawn(async move {
            let body = json!({
                "parent_session_id": parent_ses,
                "target_handle": h2,
                "task_text": "post panic task",
                "references": []
            })
            .to_string();
            create_delegation_http(
                State(st3),
                Extension(ctx3),
                hdrs3,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(body),
            )
            .await
        });
        assert!(
            join_post_panic.await.is_err(),
            "post-commit hook must panic"
        );
        assert!(
            state
                .delegation_handles
                .with_store(|s, _| s.is_handle_used_tombstone(&handle2)),
            "post-commit panic MUST still mark handle used"
        );
        assert!(
            !state
                .delegation_handles
                .with_store(|s, _| s.is_handle_redeeming(&handle2))
        );

        responder.abort();
    }

    /// Reusable in-process production AppState + real SQLite v8 + real TargetBroker
    /// harness that executes the REAL production HTTP and WSS handlers while
    /// offering deterministic hooks, injected clocks, and controllable target replies.
    struct ProductionHarness {
        _dir: tempfile::TempDir,
        state: AppState,
        env_id: String,
        generation: u64,
        parent_ses: String,
        clock: Arc<AtomicI64>,
        target_cfg: Arc<Mutex<ProdTargetConfig>>,
        probe_count: Arc<std::sync::atomic::AtomicUsize>,
        submit_count: Arc<std::sync::atomic::AtomicUsize>,
        responder: tokio::task::JoinHandle<()>,
    }

    enum ProdCheckReplyMode {
        Valid,
        Failed(&'static str),
        MalformedCapsRaw(Value),
        RawWireJson(String),
    }

    struct ProdTargetConfig {
        canonical_directory: String,
        models: Vec<clowder_protocol::TargetModelView>,
        supports_delegation: bool,
        reply_mode: ProdCheckReplyMode,
        hold_next_check: bool,
        check_entered: Arc<tokio::sync::Notify>,
        check_release: Arc<tokio::sync::Notify>,
    }

    impl ProductionHarness {
        fn new(initial_clock: i64) -> Self {
            use crate::presence::Presence;
            use crate::targets::TargetBroker;
            use clowder_protocol::{
                CapabilityEntry, CapabilitySource, InteractionCapabilityEntries,
                TARGET_RESPONSE_TYPE, TargetCapabilityProjection, TargetModelView,
                parse_target_response,
            };
            use tokio::sync::{Semaphore, broadcast};

            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("prod_harness.db");
            let (store, _) = Store::open_for_init(&db_path).unwrap();
            store.create_initial_account("alice", "hash", 100).unwrap();
            let store = Arc::new(store);
            let env_id = "env_prod_0123456789abc".to_owned();
            let parent_ses = "ses_prod_parent_0123456789ab".to_owned();
            {
                let conn = store.conn.lock().unwrap();
                conn.execute(
                    "UPDATE accounts SET capabilities = ?1 WHERE id = 1",
                    rusqlite::params![
                        serde_json::to_string(&[
                            "delegation",
                            "write_sessions",
                            "read_targets",
                            "control_stop",
                            "files"
                        ])
                        .unwrap(),
                    ],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO environments (id, name, created_at) VALUES (?1, 'devbox', 100)",
                    rusqlite::params![&env_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO environment_identities
                        (environment_id, device_name, system_account, status, created_at)
                     VALUES (?1, 'devbox', 'alice', 'active', 100)",
                    rusqlite::params![&env_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO pairing_invitations
                        (id, token_hash, created_by_account_id, created_at, expires_at,
                         status, environment_id)
                     VALUES ('pair_prod_01', x'00', 1, 100, 999999, 'consumed', ?1)",
                    rusqlite::params![&env_id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO chat_sessions
                        (id, account_id, environment_id, instance_id, directory, canonical_directory,
                         provider_id, model_id, variant, created_at, updated_at, bot_id, bot_snapshot)
                     VALUES (?1, 1, ?2, 'opencode-work', '/work/link', '/real/c1', 'openai', 'gpt-5', 'default', 100, 100, NULL, NULL)",
                    rusqlite::params![&parent_ses, &env_id],
                )
                .unwrap();
            }

            let presence = Arc::new(Presence::new());
            let targets = Arc::new(TargetBroker::new(Arc::clone(&presence)));
            let mut conn = targets.connect(&env_id).unwrap();
            let generation = conn.generation;
            let clock = Arc::new(AtomicI64::new(initial_clock));
            let clock_ref = Arc::clone(&clock);
            let handles = Arc::new(DelegationHandleManager::new());
            handles.set_clock_for_test(Arc::new(move || clock_ref.load(Ordering::SeqCst)));

            let (revocations, _) = broadcast::channel(8);
            let (chat_events, _) = broadcast::channel(8);
            let (delegation_updates, _) = broadcast::channel(8);
            let state = AppState {
                web: crate::web::WebState {
                    web_dir: Arc::new(dir.path().to_path_buf()),
                },
                store: Arc::clone(&store),
                session_ttl_secs: 60,
                pairing_ttl_secs: 60,
                limiter: Arc::new(crate::limiter::LoginRateLimiter::new(
                    5,
                    Duration::from_secs(60),
                    16,
                )),
                token_create_limiter: Arc::new(crate::limiter::RateLimiter::new(
                    16,
                    Duration::from_secs(60),
                    16,
                )),
                token_revoke_limiter: Arc::new(crate::limiter::RateLimiter::new(
                    32,
                    Duration::from_secs(60),
                    16,
                )),
                token_validation_limiter: Arc::new(crate::limiter::RateLimiter::new(
                    120,
                    Duration::from_secs(60),
                    16,
                )),
                device_create_limiter: Arc::new(crate::limiter::RateLimiter::new(
                    30,
                    Duration::from_secs(60),
                    16,
                )),
                device_poll_limiter: Arc::new(crate::limiter::RateLimiter::new(
                    120,
                    Duration::from_secs(60),
                    16,
                )),
                device_cancel_limiter: Arc::new(crate::limiter::RateLimiter::new(
                    30,
                    Duration::from_secs(60),
                    16,
                )),
                device_secrets: Arc::new(Mutex::new(HashMap::new())),
                device_flow_gate: Arc::new(Mutex::new(())),
                dummy_hash: Arc::new("dummy".into()),
                hash_semaphore: Arc::new(Semaphore::new(1)),
                revocations,
                presence: Arc::clone(&presence),
                targets: Arc::clone(&targets),
                chat_events,
                delegation_updates,
                delegation_handles: handles,
                chat_stop_handoffs: Arc::new(ChatStopTimeoutHandoffs::new()),
                chat_attempts: Arc::new(ChatAttemptTracker::default()),
            };

            let target_cfg = Arc::new(Mutex::new(ProdTargetConfig {
                canonical_directory: "/real/c1".into(),
                models: vec![TargetModelView {
                    provider_id: "openai".into(),
                    id: "gpt-5".into(),
                    name: "GPT-5".into(),
                    variants: vec!["default".into()],
                    tools: true,
                }],
                supports_delegation: true,
                reply_mode: ProdCheckReplyMode::Valid,
                hold_next_check: false,
                check_entered: Arc::new(tokio::sync::Notify::new()),
                check_release: Arc::new(tokio::sync::Notify::new()),
            }));
            let probe_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let submit_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

            let cfg_bg = Arc::clone(&target_cfg);
            let p_cnt = Arc::clone(&probe_count);
            let s_cnt = Arc::clone(&submit_count);
            let targets_bg = Arc::clone(&targets);
            let pending_bg = Arc::clone(&conn.pending);
            let submit_pending_bg = Arc::clone(&conn.delegation_submit_pending);
            let env_bg = env_id.clone();

            let responder = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        Some(req) = conn.outbound.recv() => {
                            let parsed: Value = serde_json::from_str(&req.payload).unwrap();
                            let request_id = parsed["request_id"].as_str().unwrap().to_owned();
                            let action = parsed["action"].as_str().unwrap().to_owned();
                            let req_dir = parsed["directory"].as_str().unwrap_or("/work/link").to_owned();
                            let req_inst = parsed["instance_id"].as_str().unwrap_or("opencode-work").to_owned();
                            p_cnt.fetch_add(1, Ordering::SeqCst);

                            let (hold, entered, release) = {
                                let mut g = cfg_bg.lock().unwrap();
                                let hold = g.hold_next_check;
                                g.hold_next_check = false;
                                (hold, Arc::clone(&g.check_entered), Arc::clone(&g.check_release))
                            };
                            let cfg_reply = Arc::clone(&cfg_bg);
                            let targets_reply = Arc::clone(&targets_bg);
                            let pending_reply = Arc::clone(&pending_bg);
                            let env_reply = env_bg.clone();
                            tokio::spawn(async move {
                                if hold {
                                    let waiter = release.notified();
                                    tokio::pin!(waiter);
                                    waiter.as_mut().enable();
                                    entered.notify_one();
                                    waiter.await;
                                }

                                let raw_json = {
                                    let g = cfg_reply.lock().unwrap();
                                    match &g.reply_mode {
                                        ProdCheckReplyMode::Valid => {
                                            let proj = TargetCapabilityProjection {
                                                tool: "opencode".into(),
                                                instance_id: req_inst.clone(),
                                                connection_generation: generation,
                                                interactions: InteractionCapabilityEntries {
                                                    permission: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
                                                    question: CapabilityEntry::confirmed(false, CapabilitySource::Probe),
                                                },
                                                supports_interrupt: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
                                                supports_history_replay: CapabilityEntry::BLOCKED,
                                                supports_permission_reject_message: CapabilityEntry::BLOCKED,
                                                supports_steer: CapabilityEntry::confirmed(false, CapabilitySource::AdapterProjection),
                                                supports_tool_injection: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
                                                supports_config_options: CapabilityEntry::BLOCKED,
                                                config_options: Vec::new(),
                                            };
                                            json!({
                                                "type": TARGET_RESPONSE_TYPE,
                                                "request_id": request_id,
                                                "environment_id": env_reply,
                                                "action": action,
                                                "ok": true,
                                                "instances": [],
                                                "instance_id": req_inst,
                                                "directory": req_dir,
                                                "canonical_directory": g.canonical_directory,
                                                "models": g.models,
                                                "interactions": ["permission"],
                                                "supports_interrupt": true,
                                                "supports_delegation": g.supports_delegation,
                                                "capabilities": proj,
                                            }).to_string()
                                        }
                                        ProdCheckReplyMode::Failed(err_code) => {
                                            json!({
                                                "type": TARGET_RESPONSE_TYPE,
                                                "request_id": request_id,
                                                "environment_id": env_reply,
                                                "action": action,
                                                "ok": false,
                                                "instances": [],
                                                "instance_id": req_inst,
                                                "directory": req_dir,
                                                "error": err_code,
                                            }).to_string()
                                        }
                                        ProdCheckReplyMode::MalformedCapsRaw(bad_caps) => {
                                            json!({
                                                "type": TARGET_RESPONSE_TYPE,
                                                "request_id": request_id,
                                                "environment_id": env_reply,
                                                "action": action,
                                                "ok": true,
                                                "instances": [],
                                                "instance_id": req_inst,
                                                "directory": req_dir,
                                                "canonical_directory": g.canonical_directory,
                                                "models": g.models,
                                                "interactions": ["permission"],
                                                "supports_interrupt": true,
                                                "supports_delegation": true,
                                                "capabilities": bad_caps,
                                            }).to_string()
                                        }
                                        ProdCheckReplyMode::RawWireJson(template) => {
                                            template.replace("__REQ_ID__", &request_id)
                                        }
                                    }
                                };
                                let wire = parse_target_response(&raw_json).expect("valid wire frame");
                                targets_reply.complete_wire(&pending_reply, wire);
                            });
                        }
                        Some(sub) = conn.delegation_submit_outbound.recv() => {
                            s_cnt.fetch_add(1, Ordering::SeqCst);
                            let parsed: DelegationSubmit = serde_json::from_str(&sub.payload).unwrap();
                            let ack = clowder_protocol::DelegationSubmitAck {
                                message_type: clowder_protocol::DELEGATION_SUBMIT_ACK_TYPE.into(),
                                delegation_id: parsed.delegation_id,
                                child_request_id: parsed.child_request_id,
                                child_session_id: parsed.child_session_id,
                                environment_id: env_bg.clone(),
                                connection_generation: generation,
                                ok: true,
                                error: None,
                                interactions: vec!["permission".into()],
                                supports_interrupt: true,
                                supports_delegation: true,
                            };
                            targets_bg.complete_delegation_submit(&submit_pending_bg, ack);
                        }
                        else => break,
                    }
                }
            });

            Self {
                _dir: dir,
                state,
                env_id,
                generation,
                parent_ses,
                clock,
                target_cfg,
                probe_count,
                submit_count,
                responder,
            }
        }

        fn add_parent_session(&self, ses_id: &str) {
            self.state
                .store
                .conn
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO chat_sessions
                        (id, account_id, environment_id, instance_id, directory, canonical_directory,
                         provider_id, model_id, variant, created_at, updated_at, bot_id, bot_snapshot)
                     VALUES (?1, 1, ?2, 'opencode-work', '/work/link', '/real/c1', 'openai', 'gpt-5', 'default', 100, 100, NULL, NULL)",
                    rusqlite::params![ses_id, &self.env_id],
                )
                .unwrap();
        }

        fn browser_ctx(&self) -> AuthContext {
            AuthContext {
                account_id: 1,
                username: "alice".into(),
                method: AuthMethod::Browser(crate::server::BrowserAuth {
                    transport: crate::server::Transport::Https,
                    session_id: 1,
                    csrf_token: "csrf_prod_tok".into(),
                }),
            }
        }

        fn headers(&self, idem: Option<&str>, epoch: Option<i64>) -> HeaderMap {
            let mut h = HeaderMap::new();
            h.insert("origin", HeaderValue::from_static("https://test.local"));
            h.insert("host", HeaderValue::from_static("test.local"));
            h.insert("x-csrf-token", HeaderValue::from_static("csrf_prod_tok"));
            if let Some(k) = idem {
                h.insert("idempotency-key", HeaderValue::from_str(k).unwrap());
            }
            if let Some(e) = epoch {
                h.insert(
                    "x-controller-epoch",
                    HeaderValue::from_str(&e.to_string()).unwrap(),
                );
            }
            h
        }

        fn target_json(&self, dir: &str) -> Value {
            json!({
                "environment_id": self.env_id,
                "instance_id": "opencode-work",
                "system_account": "alice",
                "directory": dir,
                "provider_id": "openai",
                "model_id": "gpt-5",
                "variant": "default"
            })
        }

        fn target_spec(&self, dir: &str) -> DelegationTargetSpec {
            DelegationTargetSpec {
                environment_id: self.env_id.clone(),
                instance_id: "opencode-work".into(),
                system_account: "alice".into(),
                directory: dir.to_owned(),
                provider_id: "openai".into(),
                model_id: "gpt-5".into(),
                variant: "default".into(),
            }
        }

        async fn http_resolve(
            &self,
            parent_ses: &str,
            dir: &str,
            epoch: Option<i64>,
        ) -> (StatusCode, HeaderMap, Value) {
            let body = json!({
                "parent_session_id": parent_ses,
                "target": self.target_json(dir)
            })
            .to_string();
            let resp = resolve_delegation_target_http(
                State(self.state.clone()),
                Extension(self.browser_ctx()),
                self.headers(None, epoch),
                "https://test.local/api/delegations/target/resolve"
                    .parse()
                    .unwrap(),
                Body::from(body),
            )
            .await;
            let status = resp.status();
            let hdrs = resp.headers().clone();
            let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            let val: Value = serde_json::from_slice(&bytes).unwrap();
            (status, hdrs, val)
        }

        async fn http_create_body(
            &self,
            idem: &str,
            epoch: Option<i64>,
            body: Value,
        ) -> (StatusCode, HeaderMap, Value) {
            let resp = create_delegation_http(
                State(self.state.clone()),
                Extension(self.browser_ctx()),
                self.headers(Some(idem), epoch),
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(body.to_string()),
            )
            .await;
            let status = resp.status();
            let hdrs = resp.headers().clone();
            let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            let val: Value = serde_json::from_slice(&bytes).unwrap();
            (status, hdrs, val)
        }

        async fn wss_resolve(&self, parent_ses: &str, dir: &str, call_id: &str) -> Value {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let req = DelegationTargetResolve {
                message_type: clowder_protocol::DELEGATION_TARGET_RESOLVE_TYPE.into(),
                call_id: call_id.to_owned(),
                parent_session_id: parent_ses.to_owned(),
                target: self.target_spec(dir),
            };
            handle_delegation_target_resolve(
                self.state.clone(),
                self.env_id.clone(),
                "alice".into(),
                self.generation,
                req,
                tx,
            )
            .await;
            match rx.recv().await.expect("wss resolved frame") {
                DaemonSocketControl::Send(Message::Text(txt)) => {
                    serde_json::from_str(txt.as_str()).unwrap()
                }
                _ => panic!("expected text ws frame"),
            }
        }

        async fn wss_create_call(&self, call: DelegationCall) -> Value {
            let (tx, mut rx) = mpsc::unbounded_channel();
            handle_delegation_call(
                self.state.clone(),
                self.env_id.clone(),
                "alice".into(),
                self.generation,
                call,
                tx,
            )
            .await;
            match rx.recv().await.expect("wss result frame") {
                DaemonSocketControl::Send(Message::Text(txt)) => {
                    serde_json::from_str(txt.as_str()).unwrap()
                }
                _ => panic!("expected text ws frame"),
            }
        }

        fn delegation_row_count(&self) -> i64 {
            self.state
                .store
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
                .unwrap()
        }
    }

    impl Drop for ProductionHarness {
        fn drop(&mut self) {
            self.responder.abort();
        }
    }

    #[tokio::test]
    async fn windows_direct_chat_excludes_both_ends_of_delegation() {
        let mut h = ProductionHarness::new(1_800_000_000);
        let env = "env_win_0123456789abc";
        let parent = "ses_windows_0123456789abc";
        h.add_parent_session(parent);
        h.state.store.conn.lock().unwrap().execute_batch(
            r"INSERT INTO environments (id, name, created_at) VALUES ('env_win_0123456789abc', 'trial', 100);
              INSERT INTO environment_identities (environment_id, device_name, system_account, status, created_at)
                  VALUES ('env_win_0123456789abc', 'trial', 'alice', 'active', 100);
              INSERT INTO pairing_invitations (id, token_hash, created_by_account_id, created_at, expires_at, status, environment_id)
                  VALUES ('pair_win_01', x'01', 1, 100, 999999, 'consumed', 'env_win_0123456789abc');
              UPDATE chat_sessions SET environment_id = 'env_win_0123456789abc', directory = 'C:\work', canonical_directory = 'C:\work'
                  WHERE id = 'ses_windows_0123456789abc';"
        ).unwrap();
        let mut windows = h
            .state
            .targets
            .connect_with_capabilities(
                env,
                crate::targets::DaemonCapabilities {
                    windows_direct_chat: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut target = h.target_spec("/work/link");
        target.environment_id = env.into();
        assert!(matches!(
            resolve_authoritative_target(&h.state, 1, &target).await,
            Err(DelegationProbeError::CapabilityUnsupported)
        ));
        assert!(windows.outbound.try_recv().is_err());

        let target = h.target_spec("/work/link");
        let (status, _, resolved) = h.http_resolve(parent, "/work/link", None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(resolved["error"], "capability_unsupported");
        let (status, _, created) = h.http_create_body("idem-win-parent", None, json!({
            "parent_session_id":parent, "target":target, "task_text":"test", "wait_timeout_secs":0
        })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(created["error"], "capability_unsupported");

        h.env_id = env.into();
        h.generation = windows.generation;
        for action in [
            DelegationCallAction::ListTargets,
            DelegationCallAction::DelegateTask,
        ] {
            let create = action == DelegationCallAction::DelegateTask;
            let result = h
                .wss_create_call(DelegationCall {
                    message_type: clowder_protocol::DELEGATION_CALL_TYPE.into(),
                    call_id: "call_win_0123456789abc".into(),
                    environment_id: env.into(),
                    connection_generation: windows.generation,
                    parent_session_id: parent.into(),
                    expected_system_account: "alice".into(),
                    action,
                    request_key: create.then(|| "idem-win-wss".into()),
                    fingerprint: None,
                    delegation_id: None,
                    target: create.then(|| target.clone()),
                    target_handle: None,
                    task_text: create.then(|| "test".into()),
                    wait_timeout_secs: None,
                    references: None,
                })
                .await;
            assert_eq!(result["error"], "capability_unsupported");
        }
        assert_eq!(h.probe_count.load(Ordering::SeqCst), 0);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 0);
        assert_eq!(h.delegation_row_count(), 0);
        assert!(windows.outbound.try_recv().is_err());
    }

    #[tokio::test]
    async fn delegation_http_rejects_duplicate_keys_including_reference_bindings() {
        let h = ProductionHarness::new(1_800_000_000);
        let body = json!({
            "parent_session_id": "ses_missing_0123456789abcdef",
            "target_handle": format!("th_{}", "a".repeat(43)),
            "task_text": "hello",
            "references": [{
                "kind": "file", "path": "a.txt", "digest": "a".repeat(64),
                "binding": {
                    "account": "alice", "session_id": "ses_missing_0123456789abcdef",
                    "environment_id": h.env_id, "instance_id": "opencode-work",
                    "system_account": "alice", "connection_generation": 1, "root": "/work"
                }
            }]
        })
        .to_string();
        let send = |body: String| {
            create_delegation_http(
                State(h.state.clone()),
                Extension(h.browser_ctx()),
                h.headers(Some("idem-duplicate-keys"), None),
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(body),
            )
        };
        // A unique body at the byte limit reaches the missing-parent lookup.
        let padded = body.clone() + &" ".repeat(MAX_DELEGATION_HTTP_BODY_BYTES - body.len());
        assert_eq!(send(padded.clone()).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            send(padded + " ").await.status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        for (key, first) in [
            ("parent_session_id", r#""ses_other_0123456789abcdef""#),
            ("target_handle", "null"),
            ("path", r#""b.txt""#),
            ("connection_generation", "2"),
        ] {
            let member = format!(r#""{key}":"#);
            let duplicate = body.replacen(&member, &format!("{member}{first},{member}"), 1);
            let response = send(duplicate).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{key}");
            let bytes = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap()["error"],
                "invalid_request"
            );
        }
        assert_eq!(h.delegation_row_count(), 0);
    }

    /// B1 + B5 #9: Real production HTTP & WSS handlers verify:
    /// 1. API-level `target_handle_expired` (120s) and tombstone purge -> `not_found` (420s)
    ///    with injected clock on BOTH HTTP and WSS handlers.
    /// 2. Mutex poison while H1 is actively redeeming via real `create_delegation_http`:
    ///    another real HTTP request triggers single poison recovery & clears poison,
    ///    H1 remains `Redeeming`, second concurrent `create_delegation_http(H1)` returns
    ///    `409 target_handle_redeeming`, then H1 commits to `Used` (1 DB row, 1 submit)
    ///    and replay returns `409 target_handle_used`.
    /// 3. Pre-commit cancellation at `BeforeGenerationGate` restores handle to `Active`
    ///    with 0 DB rows / 0 submit, allowing subsequent redemption to succeed.
    #[tokio::test]
    async fn production_handler_b1_poison_preserves_live_redeeming_api_expiry_and_precommit_cancel()
    {
        let t0 = 1_800_000_000i64;
        let h = ProductionHarness::new(t0);
        let ses_exp = "ses_prod_exp_0123456789abcde";
        h.add_parent_session(ses_exp);

        // 1. API-level expiry (HTTP + WSS) via injected clock.
        let (st, _, body_http) = h.http_resolve(ses_exp, "/work/link", None).await;
        assert_eq!(st, StatusCode::OK);
        let h_http_exp = body_http["target_handle"].as_str().unwrap().to_owned();
        let wss_res = h
            .wss_resolve(ses_exp, "/work/link", "call_exp_wss_0123456789ab")
            .await;
        assert_eq!(wss_res["ok"], true);
        let h_wss_exp = wss_res["target_handle"].as_str().unwrap().to_owned();

        // Advance injected clock to exact 120s expiry boundary.
        h.clock
            .store(t0 + DELEGATION_HANDLE_TTL_SECS, Ordering::SeqCst);
        let (st_exp, _, err_exp) = h
            .http_create_body(
                "idem-api-exp-http",
                None,
                json!({
                    "parent_session_id": ses_exp,
                    "target_handle": h_http_exp,
                    "task_text": "expired http",
                    "references": []
                }),
            )
            .await;
        assert_eq!(st_exp, StatusCode::CONFLICT);
        assert_eq!(err_exp["error"], "target_handle_expired");

        let wss_exp_reply = h
            .wss_create_call(DelegationCall {
                message_type: clowder_protocol::DELEGATION_CALL_TYPE.into(),
                call_id: "call_exp_create_0123456789".into(),
                environment_id: h.env_id.clone(),
                connection_generation: h.generation,
                parent_session_id: ses_exp.into(),
                expected_system_account: "alice".into(),
                action: DelegationCallAction::DelegateTask,
                request_key: Some("idem-api-exp-wss".into()),
                fingerprint: None,
                delegation_id: None,
                target: None,
                target_handle: Some(h_wss_exp.clone()),
                task_text: Some("expired wss".into()),
                wait_timeout_secs: Some(0),
                references: None,
            })
            .await;
        assert_eq!(wss_exp_reply["ok"], false);
        assert_eq!(wss_exp_reply["error"], "target_handle_expired");

        // Advance past 300s tombstone retention -> 404 not_found on HTTP and WSS.
        h.clock.store(
            t0 + DELEGATION_HANDLE_TTL_SECS + DELEGATION_HANDLE_TOMBSTONE_TTL_SECS,
            Ordering::SeqCst,
        );
        let (st_gone, _, err_gone) = h
            .http_create_body(
                "idem-api-gone-http",
                None,
                json!({
                    "parent_session_id": ses_exp,
                    "target_handle": h_http_exp,
                    "task_text": "purged http",
                    "references": []
                }),
            )
            .await;
        assert_eq!(st_gone, StatusCode::NOT_FOUND);
        assert_eq!(err_gone["error"], "not_found");
        assert_eq!(h.delegation_row_count(), 0);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 0);

        // 2. Real handler poison while H1 is actively redeeming inside probe:
        let (st_h1, _, body_h1) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_h1, StatusCode::OK);
        let handle_h1 = body_h1["target_handle"].as_str().unwrap().to_owned();

        let (entered, release) = {
            let mut g = h.target_cfg.lock().unwrap();
            g.hold_next_check = true;
            (Arc::clone(&g.check_entered), Arc::clone(&g.check_release))
        };
        let st_task = h.state.clone();
        let ctx_task = h.browser_ctx();
        let hdrs_task = h.headers(Some("idem-b1-live-1"), None);
        let ps_task = h.parent_ses.clone();
        let h1_clone = handle_h1.clone();
        let in_flight = tokio::spawn(async move {
            create_delegation_http(
                State(st_task),
                Extension(ctx_task),
                hdrs_task,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(
                    json!({
                        "parent_session_id": ps_task,
                        "target_handle": h1_clone,
                        "task_text": "live redeeming across poison",
                        "wait_timeout_secs": 0,
                        "references": []
                    })
                    .to_string(),
                ),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("H1 entered lock-free probe while Redeeming");

        // Poison the store mutex while H1 is Redeeming!
        let store_arc = h.state.delegation_handles.store_arc();
        let poison_arc = Arc::clone(&store_arc);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = poison_arc.lock().unwrap();
            panic!("poison during live redemption");
        }));
        assert!(store_arc.is_poisoned());

        // Another real HTTP request triggers check_and_record_rate -> single poison recovery & clear_poison.
        let (st_other, _, _) = h.http_resolve(ses_exp, "/work/link", None).await;
        assert_eq!(st_other, StatusCode::OK);
        assert!(!store_arc.is_poisoned());
        assert_eq!(
            h.state
                .delegation_handles
                .with_store(|s, _| s.poison_recoveries()),
            1
        );

        // Second concurrent HTTP create on H1 with a DIFFERENT Idempotency-Key MUST return 409 target_handle_redeeming!
        let (st_dup, _, err_dup) = h
            .http_create_body(
                "idem-b1-live-2",
                None,
                json!({
                    "parent_session_id": h.parent_ses,
                    "target_handle": handle_h1,
                    "task_text": "must fail redeeming",
                    "wait_timeout_secs": 0,
                    "references": []
                }),
            )
            .await;
        assert_eq!(st_dup, StatusCode::CONFLICT);
        assert_eq!(err_dup["error"], "target_handle_redeeming");
        assert_eq!(
            h.state
                .delegation_handles
                .with_store(|s, _| s.poison_recoveries()),
            1,
            "poison recovery must NOT repeat on subsequent operations"
        );

        // Release in-flight H1 -> commits cleanly to Used (1 row, 1 submit).
        release.notify_one();
        let resp_h1 = in_flight.await.unwrap();
        assert_eq!(resp_h1.status(), StatusCode::ACCEPTED);
        assert_eq!(h.delegation_row_count(), 1);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 1);

        // Replay of H1 returns 409 target_handle_used.
        let (st_rep, _, err_rep) = h
            .http_create_body(
                "idem-b1-live-replay",
                None,
                json!({
                    "parent_session_id": h.parent_ses,
                    "target_handle": handle_h1,
                    "task_text": "replay after used",
                    "references": []
                }),
            )
            .await;
        assert_eq!(st_rep, StatusCode::CONFLICT);
        assert_eq!(err_rep["error"], "target_handle_used");

        // 3. Pre-commit cancellation (abort right before generation_gate): restores handle to Active!
        let (st_c, _, body_c) = h.http_resolve(ses_exp, "/work/link", None).await;
        assert_eq!(st_c, StatusCode::OK);
        let h_cancel = body_c["target_handle"].as_str().unwrap().to_owned();
        let pre_hook = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeGenerationGate,
            TestRedeemHookAction::Pause,
        );
        let st_c_task = h.state.clone();
        let ctx_c = h.browser_ctx();
        let hdrs_c = h.headers(Some("idem-precommit-cancel"), None);
        let h_cancel_clone = h_cancel.clone();
        let cancel_handle = tokio::spawn(async move {
            create_delegation_http(
                State(st_c_task),
                Extension(ctx_c),
                hdrs_c,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(
                    json!({
                        "parent_session_id": ses_exp,
                        "target_handle": h_cancel_clone,
                        "task_text": "precommit cancel",
                        "wait_timeout_secs": 0,
                        "references": []
                    })
                    .to_string(),
                ),
            )
            .await
        });
        pre_hook.wait_entered().await;
        cancel_handle.abort();
        let _ = cancel_handle.await;
        drop(pre_hook);
        assert_eq!(h.delegation_row_count(), 1);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 1);
        assert!(
            h.state
                .delegation_handles
                .with_store(|s, _| s.is_handle_active(&h_cancel)),
            "pre-commit cancellation MUST restore handle to Active"
        );
        // Redeeming the restored handle now succeeds!
        let (st_retry, _, _) = h
            .http_create_body(
                "idem-precommit-retry-ok",
                None,
                json!({
                    "parent_session_id": ses_exp,
                    "target_handle": h_cancel,
                    "task_text": "retry after precommit cancel",
                    "wait_timeout_secs": 0,
                    "references": []
                }),
            )
            .await;
        assert_eq!(st_retry, StatusCode::ACCEPTED);
        assert_eq!(h.delegation_row_count(), 2);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 2);
        assert!(h.probe_count.load(Ordering::SeqCst) >= 5);
    }

    /// B2 + B5 #11: Proves:
    /// 1. `generation_gate` is continuously LOCKED and handle store mutex is FREE
    ///    both BEFORE and AFTER SQLite `IMMEDIATE` execution inside the gate.
    /// 2. `takeover_delegation_http` acquires `generation_gate` before committing SQLite CAS
    ///    and cannot bypass an active gate; illegal/competing takeover does NOT update `outer_epoch_min`.
    /// 3. Concurrent `takeover_delegation_http` and `revoke_with` while a handle redemption is
    ///    paused right before `generation_gate` cause the stale redemption to be rejected INSIDE
    ///    the gate with 0 new delegation rows and 0 submit.
    #[tokio::test]
    async fn production_handler_b2_concurrent_takeover_and_revoke_linearized_in_generation_gate() {
        let h = ProductionHarness::new(1_810_000_000);

        // 1. Create outer delegation + prove lock-order across full SQLite IMMEDIATE tx!
        let hook_before = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeSqliteCommitInGate,
            TestRedeemHookAction::Observe,
        );
        let hook_after = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::AfterSqliteCommitInGate,
            TestRedeemHookAction::Observe,
        );
        let (st_outer, _, outer_body) = h
            .http_create_body(
                "idem-b2-outer",
                None,
                json!({
                    "parent_session_id": h.parent_ses,
                    "target": h.target_json("/work/link"),
                    "task_text": "outer delegation",
                    "wait_timeout_secs": 0,
                    "references": []
                }),
            )
            .await;
        assert_eq!(st_outer, StatusCode::ACCEPTED);
        assert!(hook_before.handle_mutex_was_free());
        assert!(hook_before.generation_gate_was_locked());
        assert!(hook_after.handle_mutex_was_free());
        assert!(hook_after.generation_gate_was_locked());
        drop(hook_before);
        drop(hook_after);

        let outer_id = outer_body["delegation_id"].as_str().unwrap().to_owned();
        let nested_ses = outer_body["child_session_id"].as_str().unwrap().to_owned();
        assert_eq!(h.delegation_row_count(), 1);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 1);

        // Takeover outer delegation 1 -> 2 (browser becomes active controller).
        let take_1_2 = takeover_delegation_http(
            State(h.state.clone()),
            Extension(h.browser_ctx()),
            AxumPath(outer_id.clone()),
            h.headers(None, None),
            format!("https://test.local/api/delegations/{outer_id}/takeover")
                .parse()
                .unwrap(),
            Body::from(json!({"expected_controller_epoch": 1}).to_string()),
        )
        .await;
        assert_eq!(take_1_2.status(), StatusCode::OK);
        assert_eq!(
            h.state
                .delegation_handles
                .with_store(|s, _| s.outer_epoch_min_for_test(&outer_id)),
            Some(2)
        );

        // Illegal/competing takeover (stale expected_controller_epoch=1) fails 409 and MUST NOT alter outer_epoch_min!
        let bad_take = takeover_delegation_http(
            State(h.state.clone()),
            Extension(h.browser_ctx()),
            AxumPath(outer_id.clone()),
            h.headers(None, None),
            format!("https://test.local/api/delegations/{outer_id}/takeover")
                .parse()
                .unwrap(),
            Body::from(json!({"expected_controller_epoch": 1}).to_string()),
        )
        .await;
        assert_eq!(bad_take.status(), StatusCode::CONFLICT);
        assert_eq!(
            h.state
                .delegation_handles
                .with_store(|s, _| s.outer_epoch_min_for_test(&outer_id)),
            Some(2)
        );

        // 2. Mint nested handle at epoch 2, start redemption and pause right BEFORE generation_gate.
        let (st_res, _, res_body) = h.http_resolve(&nested_ses, "/work/link", Some(2)).await;
        assert_eq!(st_res, StatusCode::OK);
        let h_epoch2 = res_body["target_handle"].as_str().unwrap().to_owned();

        let gate_hook = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeGenerationGate,
            TestRedeemHookAction::Pause,
        );
        let st_r = h.state.clone();
        let ctx_r = h.browser_ctx();
        let hdrs_r = h.headers(Some("idem-b2-race-takeover"), Some(2));
        let ns_r = nested_ses.clone();
        let h2_r = h_epoch2.clone();
        let redeem_task = tokio::spawn(async move {
            create_delegation_http(
                State(st_r),
                Extension(ctx_r),
                hdrs_r,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(
                    json!({
                        "parent_session_id": ns_r,
                        "target_handle": h2_r,
                        "task_text": "raced by takeover",
                        "wait_timeout_secs": 0,
                        "references": []
                    })
                    .to_string(),
                ),
            )
            .await
        });
        gate_hook.wait_entered().await;

        // While redemption is paused after begin_redeem & probe (before gate),
        // another task commits takeover (epoch 2 -> 3) inside generation_gate!
        let take_2_3 = takeover_delegation_http(
            State(h.state.clone()),
            Extension(h.browser_ctx()),
            AxumPath(outer_id.clone()),
            h.headers(None, None),
            format!("https://test.local/api/delegations/{outer_id}/takeover")
                .parse()
                .unwrap(),
            Body::from(json!({"expected_controller_epoch": 2}).to_string()),
        )
        .await;
        assert_eq!(take_2_3.status(), StatusCode::OK);
        assert_eq!(
            h.state
                .delegation_handles
                .with_store(|s, _| s.outer_epoch_min_for_test(&outer_id)),
            Some(3)
        );

        // Release paused redemption -> enters generation_gate -> REJECTED inside gate!
        gate_hook.release();
        let race_resp = redeem_task.await.unwrap();
        assert_eq!(race_resp.status(), StatusCode::CONFLICT);
        let race_bytes = axum::body::to_bytes(race_resp.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&race_bytes).unwrap()["error"],
            "stale_controller_epoch"
        );
        assert_eq!(h.delegation_row_count(), 1);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 1);

        // 3. Prove takeover_delegation_http blocks while another redemption holds generation_gate!
        let (st_res3, _, res3_body) = h.http_resolve(&nested_ses, "/work/link", Some(3)).await;
        assert_eq!(st_res3, StatusCode::OK);
        let h_epoch3 = res3_body["target_handle"].as_str().unwrap().to_owned();
        let in_gate_pause = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeSqliteCommitInGate,
            TestRedeemHookAction::Pause,
        );
        let st_hold = h.state.clone();
        let ctx_hold = h.browser_ctx();
        let hdrs_hold = h.headers(Some("idem-b2-gate-hold"), Some(3));
        let ns_hold = nested_ses.clone();
        let holder_task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(create_delegation_http(
                State(st_hold),
                Extension(ctx_hold),
                hdrs_hold,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(
                    json!({
                        "parent_session_id": ns_hold,
                        "target_handle": h_epoch3,
                        "task_text": "holds gate before takeover",
                        "wait_timeout_secs": 0,
                        "references": []
                    })
                    .to_string(),
                ),
            ))
        });
        in_gate_pause.wait_entered().await;
        assert!(in_gate_pause.generation_gate_was_locked());
        assert!(in_gate_pause.handle_mutex_was_free());

        // Spawn takeover on a blocking thread: it MUST block on generation_gate until holder releases!
        let takeover_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let takeover_done_clone = Arc::clone(&takeover_done);
        let st_t = h.state.clone();
        let ctx_t = h.browser_ctx();
        let hdrs_t = h.headers(None, None);
        let oid_t = outer_id.clone();
        let takeover_task = tokio::task::spawn_blocking(move || {
            let resp = tokio::runtime::Handle::current().block_on(takeover_delegation_http(
                State(st_t),
                Extension(ctx_t),
                AxumPath(oid_t.clone()),
                hdrs_t,
                format!("https://test.local/api/delegations/{oid_t}/takeover")
                    .parse()
                    .unwrap(),
                Body::from(json!({"expected_controller_epoch": 3}).to_string()),
            ));
            takeover_done_clone.store(true, Ordering::SeqCst);
            resp
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !takeover_done.load(Ordering::SeqCst),
            "takeover_delegation_http MUST wait for generation_gate to release"
        );
        in_gate_pause.release();
        let holder_resp = holder_task.await.unwrap();
        assert_eq!(holder_resp.status(), StatusCode::ACCEPTED);
        let take_3_4 = takeover_task.await.unwrap();
        assert_eq!(take_3_4.status(), StatusCode::OK);
        assert_eq!(h.delegation_row_count(), 2);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 2);

        // 4. Concurrent revoke_with while a handle redemption is paused before generation_gate:
        let (st_rev_res, _, rev_res_body) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_rev_res, StatusCode::OK);
        let h_rev = rev_res_body["target_handle"].as_str().unwrap().to_owned();
        let rev_hook = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeGenerationGate,
            TestRedeemHookAction::Pause,
        );
        let st_rv = h.state.clone();
        let ctx_rv = h.browser_ctx();
        let hdrs_rv = h.headers(Some("idem-b2-race-revoke"), None);
        let ps_rv = h.parent_ses.clone();
        let rev_redeem_task = tokio::spawn(async move {
            create_delegation_http(
                State(st_rv),
                Extension(ctx_rv),
                hdrs_rv,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(
                    json!({
                        "parent_session_id": ps_rv,
                        "target_handle": h_rev,
                        "task_text": "raced by revoke",
                        "wait_timeout_secs": 0,
                        "references": []
                    })
                    .to_string(),
                ),
            )
            .await
        });
        rev_hook.wait_entered().await;

        // Revoke target environment atomically inside generation_gate via revoke_with!
        h.state
            .targets
            .revoke_with(&h.env_id, || {
                let conn = h.state.store.conn.lock().unwrap();
                conn.execute(
                    "UPDATE environment_identities SET status = 'revoked' WHERE environment_id = ?1",
                    rusqlite::params![&h.env_id],
                )
                .map_err(|_| "db err")
            })
            .unwrap();

        rev_hook.release();
        let rev_resp = rev_redeem_task.await.unwrap();
        assert_eq!(rev_resp.status(), StatusCode::CONFLICT);
        let rev_bytes = axum::body::to_bytes(rev_resp.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&rev_bytes).unwrap()["error"],
            "environment_revoked"
        );
        assert_eq!(h.delegation_row_count(), 2);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 2);
    }

    /// B4 (§8.2 #5): Real production HTTP & WSS entry tests for:
    /// 1. Same generation + same requested_directory concurrent canonical C1 -> C2:
    ///    old outcome holding C1 revision is rejected inside `generation_gate` with
    ///    `generation_mismatch`, 0 new delegation rows, 0 submit (HTTP & WSS).
    /// 2. Cancelled real probe (HTTP & WSS futures aborted while `check_directory` is held):
    ///    proves synchronous `DirectoryProbeInvalidationGuard::drop` advances revision,
    ///    clears canonical/value, and rejects paused old outcome in gate (0 DB / 0 submit).
    /// 3. Malformed, failed, and over-limit probes through production resolver advance
    ///    revision + publish invalid pointer, rejecting paused old outcome in gate (0 DB / 0 submit).
    #[tokio::test]
    async fn production_handler_b4_concurrent_c1_c2_cancelled_and_failed_probe_reject_old_gate() {
        let h = ProductionHarness::new(1_820_000_000);
        let key = DirectoryCatalogKey {
            environment_id: h.env_id.clone(),
            connection_generation: h.generation,
            instance_id: "opencode-work".into(),
            requested_directory: "/work/link".into(),
        };

        // --- 1A. HTTP concurrent canonical C1 -> C2 ---
        let hook_c1 = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeGenerationGate,
            TestRedeemHookAction::Pause,
        );
        let st1 = h.state.clone();
        let ctx1 = h.browser_ctx();
        let hdrs1 = h.headers(Some("idem-b4-http-c1"), None);
        let ps1 = h.parent_ses.clone();
        let target1 = h.target_json("/work/link");
        let task_c1 = tokio::spawn(async move {
            create_delegation_http(
                State(st1),
                Extension(ctx1),
                hdrs1,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(
                    json!({
                        "parent_session_id": ps1,
                        "target": target1,
                        "task_text": "c1 stale http",
                        "wait_timeout_secs": 0,
                        "references": []
                    })
                    .to_string(),
                ),
            )
            .await
        });
        hook_c1.wait_entered().await;
        let (rev_c1, canon_c1, valid_c1) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key)
            .expect("C1 pointer published");
        assert_eq!(canon_c1.as_deref(), Some("/real/c1"));
        assert!(valid_c1);

        // Concurrent production HTTP resolve on SAME generation & SAME requested_directory publishes C2!
        h.target_cfg.lock().unwrap().canonical_directory = "/real/c2".into();
        let (st_c2, _, body_c2) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_c2, StatusCode::OK);
        assert_eq!(
            body_c2["resolved_target"]["canonical_directory"],
            "/real/c2"
        );
        let (rev_c2, canon_c2, valid_c2) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key)
            .unwrap();
        assert!(rev_c2 > rev_c1);
        assert_eq!(canon_c2.as_deref(), Some("/real/c2"));
        assert!(valid_c2);

        // Release paused C1 create -> rejected inside generation_gate as 409 generation_mismatch!
        hook_c1.release();
        let resp_c1 = task_c1.await.unwrap();
        assert_eq!(resp_c1.status(), StatusCode::CONFLICT);
        let b1 = axum::body::to_bytes(resp_c1.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&b1).unwrap()["error"],
            "generation_mismatch"
        );
        assert_eq!(h.delegation_row_count(), 0);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 0);

        // --- 1B. WSS concurrent canonical C2 -> C3 ---
        let hook_wss_c2 = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeGenerationGate,
            TestRedeemHookAction::Pause,
        );
        let (tx_w, mut rx_w) = mpsc::unbounded_channel();
        let call_c2 = DelegationCall {
            message_type: clowder_protocol::DELEGATION_CALL_TYPE.into(),
            call_id: "call_b4_wss_c2_0123456789".into(),
            environment_id: h.env_id.clone(),
            connection_generation: h.generation,
            parent_session_id: h.parent_ses.clone(),
            expected_system_account: "alice".into(),
            action: DelegationCallAction::DelegateTask,
            request_key: Some("idem-b4-wss-c2".into()),
            fingerprint: None,
            delegation_id: None,
            target: Some(h.target_spec("/work/link")),
            target_handle: None,
            task_text: Some("c2 stale wss".into()),
            wait_timeout_secs: Some(0),
            references: None,
        };
        let st_w = h.state.clone();
        let env_w = h.env_id.clone();
        let gen_w = h.generation;
        let wss_create_task = tokio::spawn(async move {
            handle_delegation_call(st_w, env_w, "alice".into(), gen_w, call_c2, tx_w).await;
        });
        hook_wss_c2.wait_entered().await;

        // Concurrent WSS resolve publishes C3!
        h.target_cfg.lock().unwrap().canonical_directory = "/real/c3".into();
        let res_c3 = h
            .wss_resolve(&h.parent_ses, "/work/link", "call_b4_wss_res_c3_012345")
            .await;
        assert_eq!(res_c3["ok"], true);
        assert_eq!(res_c3["resolved_target"]["canonical_directory"], "/real/c3");

        hook_wss_c2.release();
        wss_create_task.await.unwrap();
        let wss_c2_reply: Value = match rx_w.recv().await.unwrap() {
            DaemonSocketControl::Send(Message::Text(txt)) => {
                serde_json::from_str(txt.as_str()).unwrap()
            }
            _ => panic!("expected ws text"),
        };
        assert_eq!(wss_c2_reply["ok"], false);
        assert_eq!(wss_c2_reply["error"], "generation_mismatch");
        assert_eq!(h.delegation_row_count(), 0);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 0);

        // --- 2A. Cancelled REAL HTTP probe via future abort triggers synchronous Drop guard ---
        h.clock.fetch_add(65, Ordering::SeqCst);
        let hook_cancel_http = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeGenerationGate,
            TestRedeemHookAction::Pause,
        );
        let st_ch = h.state.clone();
        let ctx_ch = h.browser_ctx();
        let hdrs_ch = h.headers(Some("idem-b4-cancel-http"), None);
        let ps_ch = h.parent_ses.clone();
        let tgt_ch = h.target_json("/work/link");
        let old_create_http = tokio::spawn(async move {
            create_delegation_http(
                State(st_ch),
                Extension(ctx_ch),
                hdrs_ch,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(
                    json!({
                        "parent_session_id": ps_ch,
                        "target": tgt_ch,
                        "task_text": "invalidated by cancelled http probe",
                        "wait_timeout_secs": 0,
                        "references": []
                    })
                    .to_string(),
                ),
            )
            .await
        });
        hook_cancel_http.wait_entered().await;
        let (rev_before_abort, _, valid_before_abort) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key)
            .unwrap();
        assert!(valid_before_abort);

        // Hold next check_directory and abort the REAL HTTP resolve future!
        let (entered_abort, release_abort) = {
            let mut g = h.target_cfg.lock().unwrap();
            g.hold_next_check = true;
            (Arc::clone(&g.check_entered), Arc::clone(&g.check_release))
        };
        let st_ab = h.state.clone();
        let ctx_ab = h.browser_ctx();
        let hdrs_ab = h.headers(None, None);
        let ps_ab = h.parent_ses.clone();
        let tgt_ab = h.target_json("/work/link");
        let abortable_http_probe = tokio::spawn(async move {
            resolve_delegation_target_http(
                State(st_ab),
                Extension(ctx_ab),
                hdrs_ab,
                "https://test.local/api/delegations/target/resolve"
                    .parse()
                    .unwrap(),
                Body::from(json!({"parent_session_id": ps_ab, "target": tgt_ab}).to_string()),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered_abort.notified())
            .await
            .expect("abortable HTTP probe reached check_directory");
        abortable_http_probe.abort();
        let _ = abortable_http_probe.await;

        // Synchronous Drop guard MUST have immediately advanced revision & cleared canonical/value!
        let (rev_after_abort, canon_after_abort, valid_after_abort) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key)
            .unwrap();
        assert!(rev_after_abort > rev_before_abort);
        assert_eq!(canon_after_abort, None);
        assert!(!valid_after_abort);
        assert_eq!(h.state.targets.directory_catalog_total_bytes(), 0);
        release_abort.notify_one();

        // Release old create -> rejected inside generation_gate as 409 generation_mismatch!
        hook_cancel_http.release();
        let resp_ab = old_create_http.await.unwrap();
        assert_eq!(resp_ab.status(), StatusCode::CONFLICT);
        let ab_bytes = axum::body::to_bytes(resp_ab.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&ab_bytes).unwrap()["error"],
            "generation_mismatch"
        );
        assert_eq!(h.delegation_row_count(), 0);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 0);

        // --- 2B. Cancelled REAL WSS probe via future abort triggers synchronous Drop guard ---
        h.clock.fetch_add(65, Ordering::SeqCst);
        let hook_cancel_wss = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeGenerationGate,
            TestRedeemHookAction::Pause,
        );
        let (tx_cw, mut rx_cw) = mpsc::unbounded_channel();
        let call_cw = DelegationCall {
            message_type: clowder_protocol::DELEGATION_CALL_TYPE.into(),
            call_id: "call_b4_cancel_wss_0123456".into(),
            environment_id: h.env_id.clone(),
            connection_generation: h.generation,
            parent_session_id: h.parent_ses.clone(),
            expected_system_account: "alice".into(),
            action: DelegationCallAction::DelegateTask,
            request_key: Some("idem-b4-cancel-wss".into()),
            fingerprint: None,
            delegation_id: None,
            target: Some(h.target_spec("/work/link")),
            target_handle: None,
            task_text: Some("invalidated by cancelled wss probe".into()),
            wait_timeout_secs: Some(0),
            references: None,
        };
        let st_cw = h.state.clone();
        let env_cw = h.env_id.clone();
        let gen_cw = h.generation;
        let old_create_wss = tokio::spawn(async move {
            handle_delegation_call(st_cw, env_cw, "alice".into(), gen_cw, call_cw, tx_cw).await;
        });
        hook_cancel_wss.wait_entered().await;
        let (rev_wss_before, _, _) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key)
            .unwrap();

        let (entered_wab, release_wab) = {
            let mut g = h.target_cfg.lock().unwrap();
            g.hold_next_check = true;
            (Arc::clone(&g.check_entered), Arc::clone(&g.check_release))
        };
        let (tx_ab_w, _rx_ab_w) = mpsc::unbounded_channel();
        let st_wab = h.state.clone();
        let env_wab = h.env_id.clone();
        let gen_wab = h.generation;
        let req_wab = DelegationTargetResolve {
            message_type: clowder_protocol::DELEGATION_TARGET_RESOLVE_TYPE.into(),
            call_id: "call_b4_abort_wss_res_0123".into(),
            parent_session_id: h.parent_ses.clone(),
            target: h.target_spec("/work/link"),
        };
        let abortable_wss_probe = tokio::spawn(async move {
            handle_delegation_target_resolve(
                st_wab,
                env_wab,
                "alice".into(),
                gen_wab,
                req_wab,
                tx_ab_w,
            )
            .await;
        });
        tokio::time::timeout(Duration::from_secs(5), entered_wab.notified())
            .await
            .expect("abortable WSS probe reached check_directory");
        abortable_wss_probe.abort();
        let _ = abortable_wss_probe.await;

        let (rev_wss_after, canon_wss_after, valid_wss_after) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key)
            .unwrap();
        assert!(rev_wss_after > rev_wss_before);
        assert_eq!(canon_wss_after, None);
        assert!(!valid_wss_after);
        release_wab.notify_one();

        hook_cancel_wss.release();
        old_create_wss.await.unwrap();
        let wss_ab_reply: Value = match rx_cw.recv().await.unwrap() {
            DaemonSocketControl::Send(Message::Text(txt)) => {
                serde_json::from_str(txt.as_str()).unwrap()
            }
            _ => panic!("expected ws text"),
        };
        assert_eq!(wss_ab_reply["ok"], false);
        assert_eq!(wss_ab_reply["error"], "generation_mismatch");
        assert_eq!(h.delegation_row_count(), 0);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 0);

        // --- 3. Failed, over-limit, and malformed probes via production resolver invalidate old gate ---
        for (idx, mode_kind) in ["failed", "overlimit", "malformed"].iter().enumerate() {
            h.clock.fetch_add(65, Ordering::SeqCst);
            {
                let mut g = h.target_cfg.lock().unwrap();
                g.reply_mode = ProdCheckReplyMode::Valid;
                g.models = vec![clowder_protocol::TargetModelView {
                    provider_id: "openai".into(),
                    id: "gpt-5".into(),
                    name: "GPT-5".into(),
                    variants: vec!["default".into()],
                    tools: true,
                }];
            }
            let hook_f = TestRedeemHookHandle::install(
                &h.state.delegation_handles,
                TestRedeemHookPoint::BeforeGenerationGate,
                TestRedeemHookAction::Pause,
            );
            let st_f = h.state.clone();
            let ctx_f = h.browser_ctx();
            let hdrs_f = h.headers(Some(&format!("idem-b4-inv-{idx}")), None);
            let ps_f = h.parent_ses.clone();
            let tgt_f = h.target_json("/work/link");
            let old_task = tokio::spawn(async move {
                create_delegation_http(
                    State(st_f),
                    Extension(ctx_f),
                    hdrs_f,
                    "https://test.local/api/delegations".parse().unwrap(),
                    Body::from(
                        json!({
                            "parent_session_id": ps_f,
                            "target": tgt_f,
                            "task_text": "invalidated by bad probe",
                            "wait_timeout_secs": 0,
                            "references": []
                        })
                        .to_string(),
                    ),
                )
                .await
            });
            hook_f.wait_entered().await;
            let (rev_pre, _, valid_pre) = h
                .state
                .targets
                .directory_catalog_pointer_state(&key)
                .unwrap();
            assert!(valid_pre);

            match *mode_kind {
                "failed" => {
                    h.target_cfg.lock().unwrap().reply_mode =
                        ProdCheckReplyMode::Failed("invalid_directory");
                    let (st, _, body) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
                    assert_eq!(st, StatusCode::CONFLICT);
                    assert_eq!(body["error"], "target_unavailable");
                }
                "overlimit" => {
                    {
                        let mut g = h.target_cfg.lock().unwrap();
                        g.reply_mode = ProdCheckReplyMode::Valid;
                        g.models = (0..257)
                            .map(|i| clowder_protocol::TargetModelView {
                                provider_id: "openai".into(),
                                id: format!("m-{i}"),
                                name: format!("M {i}"),
                                variants: vec!["default".into()],
                                tools: true,
                            })
                            .collect();
                    }
                    let (st, hdrs, body) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
                    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
                    assert!(hdrs.contains_key(header::RETRY_AFTER));
                    assert_eq!(body["error"], "limit_exceeded");
                }
                "malformed" => {
                    h.target_cfg.lock().unwrap().reply_mode =
                        ProdCheckReplyMode::MalformedCapsRaw(json!({"bad": "shape"}));
                    let (st, _, body) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
                    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
                    assert_eq!(body["error"], "capability_unsupported");
                }
                _ => unreachable!(),
            }

            let (rev_post, canon_post, valid_post) = h
                .state
                .targets
                .directory_catalog_pointer_state(&key)
                .unwrap();
            assert!(rev_post > rev_pre, "{mode_kind} must advance revision");
            assert_eq!(canon_post, None);
            assert!(!valid_post);

            hook_f.release();
            let old_resp = old_task.await.unwrap();
            assert!(
                old_resp.status() == StatusCode::CONFLICT
                    || old_resp.status() == StatusCode::UNPROCESSABLE_ENTITY,
                "{mode_kind} must reject old gate, got {}",
                old_resp.status()
            );
            assert_eq!(h.delegation_row_count(), 0);
            assert_eq!(h.submit_count.load(Ordering::SeqCst), 0);
        }
    }

    /// B5 #10 + B6: Real production HTTP & WSS entry tests with injected clock covering:
    /// - Real ~3 MiB max legal `TargetResponse` parsed via `parse_target_response` & resolved
    ///   through `resolve_delegation_target_http` (HandleRecord <= 4 KiB, no models/projection/payload saved)
    /// - Real 4 KiB single-record cap via HTTP (429+Retry-After) & WSS (`retry_after_secs`)
    /// - Real 32 variants/model boundary (32 OK, 33 -> 429), real 64 KiB snapshot cap (>64KiB -> 429),
    ///   and real 8 MiB `MAX_CATALOG_TOTAL_BYTES` budget via HTTP & WSS (without shrinking budget!)
    /// - Real HTTP/WSS 30/60s account rate limit, per-parent 16 active, per-account 64 active,
    ///   tombstone 4096 full 429, and cleanup boundaries via injected clock!
    #[tokio::test]
    async fn production_handler_b5_b6_injected_clock_quotas_3mib_response_4kib_16mib_32var_64kib_8mib()
     {
        use clowder_protocol::{
            CapabilityEntry, CapabilitySource, ConfigOptionChoiceProjection,
            ConfigOptionProjection, ConfigOptionSource, DAEMON_WS_MAX_MESSAGE_BYTES,
            InteractionCapabilityEntries, MAX_CONFIG_OPTION_CHOICES, MAX_CONFIG_OPTIONS,
            TARGET_RESPONSE_TYPE, TargetCapabilityProjection, TargetModelView,
        };

        let t0 = 1_830_000_000i64;
        let h = ProductionHarness::new(t0);

        // 1. Construct a REAL ~3 MiB valid TargetResponse JSON (<= DAEMON_WS_MAX_MESSAGE_BYTES):
        //    32 config_options * 64 choices * ~1400B descriptions + 256 models with long names!
        let desc_chunk = "中".repeat(455); // 455 chars <= 512 chars, 1365 UTF-8 bytes!
        let config_options: Vec<ConfigOptionProjection> = (0..MAX_CONFIG_OPTIONS)
            .map(|o| ConfigOptionProjection {
                id: format!("opt_{o:02}"),
                label: format!("Option {o:02}"),
                kind: "select".into(),
                current_value: Some("c_00".into()),
                choices: (0..MAX_CONFIG_OPTION_CHOICES)
                    .map(|c| ConfigOptionChoiceProjection {
                        value: format!("c_{c:02}"),
                        label: format!("Choice {c:02}"),
                        description: desc_chunk.clone(),
                    })
                    .collect(),
                source: ConfigOptionSource::Native,
            })
            .collect();
        let proj_3mib = TargetCapabilityProjection {
            tool: "opencode".into(),
            instance_id: "opencode-work".into(),
            connection_generation: h.generation,
            interactions: InteractionCapabilityEntries {
                permission: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
                question: CapabilityEntry::confirmed(false, CapabilitySource::Probe),
            },
            supports_interrupt: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
            supports_history_replay: CapabilityEntry::confirmed(
                true,
                CapabilitySource::AdapterProjection,
            ),
            supports_permission_reject_message: CapabilityEntry::BLOCKED,
            supports_steer: CapabilityEntry::confirmed(false, CapabilitySource::AdapterProjection),
            supports_tool_injection: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
            supports_config_options: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
            config_options,
        };
        let mut models_3mib: Vec<TargetModelView> = vec![TargetModelView {
            provider_id: "openai".into(),
            id: "gpt-5".into(),
            name: "N".repeat(250),
            variants: vec!["default".into()],
            tools: true,
        }];
        for i in 1..MAX_CATALOG_MODELS_PER_SNAPSHOT {
            models_3mib.push(TargetModelView {
                provider_id: "openai".into(),
                id: format!("m-{i:03}"),
                name: "M".repeat(250),
                variants: vec!["v1".into()],
                tools: true,
            });
        }
        let wire_3mib = json!({
            "type": TARGET_RESPONSE_TYPE,
            "request_id": "__REQ_ID__",
            "environment_id": h.env_id,
            "action": "check_directory",
            "ok": true,
            "instances": [],
            "instance_id": "opencode-work",
            "directory": "/work/link",
            "canonical_directory": "/real/c1",
            "models": models_3mib,
            "interactions": ["permission"],
            "supports_interrupt": true,
            "supports_delegation": true,
            "capabilities": proj_3mib,
        })
        .to_string();
        assert!(
            wire_3mib.len() >= 2_800_000 && wire_3mib.len() <= DAEMON_WS_MAX_MESSAGE_BYTES,
            "real 3 MiB TargetResponse wire len {} must be in [2.8MiB, DAEMON_WS_MAX_MESSAGE_BYTES={}]",
            wire_3mib.len(),
            DAEMON_WS_MAX_MESSAGE_BYTES
        );
        h.target_cfg.lock().unwrap().reply_mode = ProdCheckReplyMode::RawWireJson(wire_3mib);

        let (st_3m, _, body_3m) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_3m, StatusCode::OK);
        let h_3m = body_3m["target_handle"].as_str().unwrap().to_owned();
        assert!(is_valid_delegation_target_handle(&h_3m));
        // Stored HandleRecord MUST stay <= 4 KiB (actually < 2 KiB) and NOT retain 3 MiB payload/models/config_options!
        let stored_bytes = h
            .state
            .delegation_handles
            .with_store(|s, _| s.total_active_bytes());
        assert!(
            stored_bytes <= DELEGATION_HANDLE_MAX_RECORD_BYTES,
            "HandleRecord from 3 MiB TargetResponse must not exceed 4 KiB, got {stored_bytes}B"
        );
        assert!(
            stored_bytes < 2048,
            "HandleRecord from 3 MiB TargetResponse must stay well below 2 KiB, got {stored_bytes}B"
        );
        let cat_bytes = h.state.targets.directory_catalog_total_bytes();
        assert!(
            cat_bytes > 0 && cat_bytes <= MAX_CATALOG_SNAPSHOT_BYTES,
            "DirectoryCatalogSnapshot from 3 MiB response must drop config_options/names and stay <=64KiB, got {cat_bytes}B"
        );

        // Reset to normal Valid mode for boundary checks.
        h.target_cfg.lock().unwrap().reply_mode = ProdCheckReplyMode::Valid;

        // 2. Real 4 KiB single-record cap via HTTP & WSS production entry!
        let dir_2k = format!("/{}", "d".repeat(2100));
        let canon_2k = format!("/{}", "c".repeat(2100));
        h.target_cfg.lock().unwrap().canonical_directory = canon_2k;
        let (st_4k, hdrs_4k, body_4k) = h.http_resolve(&h.parent_ses, &dir_2k, None).await;
        assert_eq!(st_4k, StatusCode::TOO_MANY_REQUESTS);
        assert!(hdrs_4k.contains_key(header::RETRY_AFTER));
        assert_eq!(body_4k["error"], "limit_exceeded");

        let wss_4k = h
            .wss_resolve(&h.parent_ses, &dir_2k, "call_b6_4kib_wss_01234567")
            .await;
        assert_eq!(wss_4k["type"], DELEGATION_TARGET_RESOLVED_TYPE);
        assert_eq!(wss_4k["ok"], false);
        assert_eq!(wss_4k["error"], "limit_exceeded");
        assert!(wss_4k["retry_after_secs"].as_u64().is_some_and(|s| s >= 1));

        // 3. Real 32 variants/model boundary (32 OK, 33 -> 429) & 64 KiB snapshot boundary via HTTP!
        h.clock.fetch_add(65, Ordering::SeqCst);
        h.target_cfg.lock().unwrap().canonical_directory = "/real/c1".into();
        let vars_32: Vec<String> = (0..MAX_CATALOG_VARIANTS_PER_MODEL)
            .map(|i| {
                if i == 0 {
                    "default".into()
                } else {
                    format!("v{i:02}")
                }
            })
            .collect();
        h.target_cfg.lock().unwrap().models = vec![TargetModelView {
            provider_id: "openai".into(),
            id: "gpt-5".into(),
            name: "GPT-5".into(),
            variants: vars_32.clone(),
            tools: true,
        }];
        let (st_32, _, _) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_32, StatusCode::OK);

        let mut vars_33 = vars_32;
        vars_33.push("v32_overflow".into());
        h.target_cfg.lock().unwrap().models = vec![TargetModelView {
            provider_id: "openai".into(),
            id: "gpt-5".into(),
            name: "GPT-5".into(),
            variants: vars_33,
            tools: true,
        }];
        let (st_33, hdrs_33, body_33) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_33, StatusCode::TOO_MANY_REQUESTS);
        assert!(hdrs_33.contains_key(header::RETRY_AFTER));
        assert_eq!(body_33["error"], "limit_exceeded");

        // > 64 KiB single snapshot through real HTTP resolve -> 429 + Retry-After.
        let mut models_over64k: Vec<TargetModelView> = (0..220)
            .map(|i| TargetModelView {
                provider_id: format!("prov_{:0>120}", i),
                id: format!("model_{:0>120}", i),
                name: "M".into(),
                variants: vec![format!("var_{:0>60}", i)],
                tools: true,
            })
            .collect();
        models_over64k[0] = TargetModelView {
            provider_id: "openai".into(),
            id: "gpt-5".into(),
            name: "GPT-5".into(),
            variants: vec!["default".into()],
            tools: true,
        };
        h.target_cfg.lock().unwrap().models = models_over64k;
        let (st_64k, hdrs_64k, body_64k) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_64k, StatusCode::TOO_MANY_REQUESTS);
        assert!(hdrs_64k.contains_key(header::RETRY_AFTER));
        assert_eq!(body_64k["error"], "limit_exceeded");

        // 4. Real 8 MiB MAX_CATALOG_TOTAL_BYTES budget via HTTP & WSS production entry (NO shrunk budget!).
        let mut big_members: Vec<CatalogModelMember> = (0..200)
            .map(|i| CatalogModelMember {
                provider_id: format!("prov_{:0>120}", i),
                model_id: format!("model_{:0>120}", i),
                variant: format!("var_{:0>40}", i),
            })
            .collect();
        big_members.sort_unstable();
        let dummy_caps = ResolvedTargetCapabilities::all_blocked_catalog_cache();
        for idx in 0..200 {
            let dir = format!("/fill8m/{idx:04}");
            let key = DirectoryCatalogKey {
                environment_id: h.env_id.clone(),
                connection_generation: h.generation,
                instance_id: "opencode-work".into(),
                requested_directory: dir.clone(),
            };
            let est =
                DirectoryCatalogSnapshot::estimate_bytes(&key, &dir, "opencode", &big_members);
            let snap = DirectoryCatalogSnapshot {
                canonical_directory: dir,
                revision: 0,
                digest: [0x11; 32],
                digest_hex: "11".repeat(32),
                tool: "opencode".into(),
                tool_source: ResolvedTargetToolSource::CatalogCache,
                supports_delegation: true,
                capabilities_presence: CatalogCapabilitiesPresence::Absent,
                capabilities: dummy_caps,
                members: big_members.clone(),
                estimated_bytes: est,
            };
            if h.state
                .targets
                .publish_directory_catalog_valid(key, snap)
                .is_err()
            {
                break;
            }
        }
        // Now catalog is within <64KiB of real 8 MiB! A ~63KiB HTTP & WSS resolve MUST return 429!
        let mut models_63k: Vec<TargetModelView> = (0..200)
            .map(|i| TargetModelView {
                provider_id: format!("prov_{:0>120}", i),
                id: format!("model_{:0>120}", i),
                name: "M".into(),
                variants: vec![format!("var_{:0>40}", i)],
                tools: true,
            })
            .collect();
        models_63k[0] = TargetModelView {
            provider_id: "openai".into(),
            id: "gpt-5".into(),
            name: "GPT-5".into(),
            variants: vec!["default".into()],
            tools: true,
        };
        h.target_cfg.lock().unwrap().models = models_63k;
        h.clock.fetch_add(65, Ordering::SeqCst);
        let (st_8m, hdrs_8m, body_8m) = h
            .http_resolve(&h.parent_ses, "/overflow_8mib_http", None)
            .await;
        assert_eq!(st_8m, StatusCode::TOO_MANY_REQUESTS);
        assert!(hdrs_8m.contains_key(header::RETRY_AFTER));
        assert_eq!(body_8m["error"], "limit_exceeded");
        let wss_8m = h
            .wss_resolve(
                &h.parent_ses,
                "/overflow_8mib_wss",
                "call_b6_8mib_wss_01234567",
            )
            .await;
        assert_eq!(wss_8m["type"], DELEGATION_TARGET_RESOLVED_TYPE);
        assert_eq!(wss_8m["ok"], false);
        assert_eq!(wss_8m["error"], "limit_exceeded");
        assert!(wss_8m["retry_after_secs"].as_u64().is_some_and(|s| s >= 1));

        // 5. Real HTTP/WSS 30/60s account rate limit, per-parent 16 active, per-account 64 active,
        //    tombstone 4096 cap & injected-clock cleanup boundaries!
        let h2 = ProductionHarness::new(1_840_000_000);
        let mut parents = Vec::new();
        for p in 1..=5 {
            let pid = format!("ses_prod_q_p{p}_0123456789abcd");
            h2.add_parent_session(&pid);
            parents.push(pid);
        }
        // Account 30/60s rate limit across 4 parents (8 + 8 + 8 + 6 = 30 via HTTP+WSS):
        for p in &parents[0..3] {
            for i in 0..4 {
                let (st, _, _) = h2.http_resolve(p, "/work/link", None).await;
                assert_eq!(st, StatusCode::OK);
                let wr = h2
                    .wss_resolve(p, "/work/link", &format!("call_r30_{p}_{i}"))
                    .await;
                assert_eq!(wr["ok"], true);
            }
        }
        for _ in 0..6 {
            let (st, _, _) = h2.http_resolve(&parents[3], "/work/link", None).await;
            assert_eq!(st, StatusCode::OK);
        }
        // 31st attempt on fresh parent 5 hits account 30/60s cap on BOTH HTTP and WSS!
        let (st_31, hdrs_31, body_31) = h2.http_resolve(&parents[4], "/work/link", None).await;
        assert_eq!(st_31, StatusCode::TOO_MANY_REQUESTS);
        assert!(hdrs_31.contains_key(header::RETRY_AFTER));
        assert_eq!(body_31["error"], "limit_exceeded");
        let wr_31 = h2
            .wss_resolve(&parents[4], "/work/link", "call_r31_wss_0123456789ab")
            .await;
        assert_eq!(wr_31["ok"], false);
        assert_eq!(wr_31["error"], "limit_exceeded");
        assert!(wr_31["retry_after_secs"].as_u64().is_some_and(|s| s >= 1));

        // Advance clock +60s -> rate window resets, handles still active!
        h2.clock.fetch_add(60, Ordering::SeqCst);
        let (st_reset, _, _) = h2.http_resolve(&parents[4], "/work/link", None).await;
        assert_eq!(st_reset, StatusCode::OK);

        // Per-parent active cap = 16 via real HTTP resolve (seed 16 active on fresh parent, 17th -> 429):
        let p_cap16 = "ses_prod_cap16_0123456789abc";
        h2.add_parent_session(p_cap16);
        let now_q = h2.state.delegation_handles.now();
        let mut p16_handles = Vec::new();
        for _ in 0..DELEGATION_HANDLE_MAX_ACTIVE_PER_PARENT {
            let (hd, _) = h2
                .state
                .delegation_handles
                .insert_record(sample_handle_record(
                    1,
                    p_cap16,
                    now_q,
                    "/work/link",
                    "/real/c1",
                ))
                .unwrap();
            p16_handles.push(hd);
        }
        let (st_p17, hdrs_p17, body_p17) = h2.http_resolve(p_cap16, "/work/link", None).await;
        assert_eq!(st_p17, StatusCode::TOO_MANY_REQUESTS);
        assert!(hdrs_p17.contains_key(header::RETRY_AFTER));
        assert_eq!(body_p17["error"], "limit_exceeded");

        // Per-account active cap = 64 via real HTTP resolve:
        let h3 = ProductionHarness::new(1_850_000_000);
        let p_acc65 = "ses_prod_acc65_0123456789abc";
        h3.add_parent_session(p_acc65);
        let now3 = h3.state.delegation_handles.now();
        for p in 0..4 {
            let pid = format!("ses_prod_seed_{p:014}");
            for _ in 0..16 {
                h3.state
                    .delegation_handles
                    .insert_record(sample_handle_record(
                        1,
                        &pid,
                        now3,
                        "/work/link",
                        "/real/c1",
                    ))
                    .unwrap();
            }
        }
        let (st_a65, hdrs_a65, body_a65) = h3.http_resolve(p_acc65, "/work/link", None).await;
        assert_eq!(st_a65, StatusCode::TOO_MANY_REQUESTS);
        assert!(hdrs_a65.contains_key(header::RETRY_AFTER));
        assert_eq!(body_a65["error"], "limit_exceeded");
        // Advance clock +120s -> all 64 expire into tombstones -> HTTP resolve succeeds!
        h3.clock
            .store(now3 + DELEGATION_HANDLE_TTL_SECS, Ordering::SeqCst);
        let (st_a_ok, _, _) = h3.http_resolve(p_acc65, "/work/link", None).await;
        assert_eq!(st_a_ok, StatusCode::OK);

        // Global tombstone 4096 cap + cleanup boundary via real HTTP & WSS resolve:
        let h4 = ProductionHarness::new(1_860_000_000);
        let now4 = h4.state.delegation_handles.now();
        for i in 0..DELEGATION_HANDLE_MAX_ACTIVE_GLOBAL {
            let acc = (i / 64) as i64 + 10;
            let pid = format!("ses_prod_tomb_{:012}", i / 16);
            h4.state
                .delegation_handles
                .insert_record(sample_handle_record(acc, &pid, now4, "/w", "/w"))
                .unwrap();
        }
        // Advance clock +120s -> 4096 active handles turn into 4096 unexpired tombstones!
        h4.clock
            .store(now4 + DELEGATION_HANDLE_TTL_SECS, Ordering::SeqCst);
        let (st_tomb_http, hdrs_tomb, body_tomb) =
            h4.http_resolve(&h4.parent_ses, "/work/link", None).await;
        assert_eq!(st_tomb_http, StatusCode::TOO_MANY_REQUESTS);
        assert!(hdrs_tomb.contains_key(header::RETRY_AFTER));
        assert_eq!(body_tomb["error"], "limit_exceeded");
        let wr_tomb = h4
            .wss_resolve(&h4.parent_ses, "/work/link", "call_tomb_4096_012345678")
            .await;
        assert_eq!(wr_tomb["ok"], false);
        assert_eq!(wr_tomb["error"], "limit_exceeded");
        assert!(wr_tomb["retry_after_secs"].as_u64().is_some_and(|s| s >= 1));
        assert_eq!(
            h4.state
                .delegation_handles
                .with_store(|s, _| s.tombstone_len()),
            DELEGATION_HANDLE_MAX_TOMBSTONE_GLOBAL
        );

        // Advance clock +300s (exact tombstone purge boundary) -> lazy cleanup purges tombstones and resolve succeeds!
        h4.clock.store(
            now4 + DELEGATION_HANDLE_TTL_SECS + DELEGATION_HANDLE_TOMBSTONE_TTL_SECS,
            Ordering::SeqCst,
        );
        let (st_purged, _, _) = h4.http_resolve(&h4.parent_ses, "/work/link", None).await;
        assert_eq!(st_purged, StatusCode::OK);
        assert_eq!(
            h4.state
                .delegation_handles
                .with_store(|s, _| s.tombstone_len()),
            0
        );
    }

    /// H-01: Regardless of `response.ok` (`ok:false` with `invalid_directory` or
    /// `query_failed`), any PresentInvalid `capabilities` (`null`, wrong-type,
    /// malformed/unknown enum, invalid projection, or catalog-tool mismatch,
    /// including when combined with over-limit models or unregistered instance)
    /// MUST unconditionally publish an invalid directory pointer, block instance
    /// capabilities (preventing fallback to old cache), reject old gates, map to
    /// HTTP 422 `capability_unsupported` / WSS `capability_unsupported`, never
    /// leak raw payload values, and produce 0 DB rows / 0 submits — while
    /// preserving `ok:false` + absent/valid semantics and stale-generation fencing.
    #[tokio::test]
    async fn production_handler_h01_ok_false_present_invalid_unconditionally_422_blocks_cache_and_rejects_old_gate()
     {
        use crate::targets::DirectoryCatalogKey;
        use clowder_protocol::{
            CapabilityEntry, CapabilitySource, InteractionCapabilityEntries,
            TARGET_ACTION_CHECK_DIRECTORY, TARGET_RESPONSE_TYPE, TargetCapabilityProjection,
            TargetModelView,
        };

        let h = ProductionHarness::new(1_870_000_000);
        let key = DirectoryCatalogKey {
            environment_id: h.env_id.clone(),
            connection_generation: h.generation,
            instance_id: "opencode-work".into(),
            requested_directory: "/work/link".into(),
        };
        let raw_secret = "RAW_CAP_SECRET_DO_NOT_LEAK_H01";

        let valid_proj = TargetCapabilityProjection {
            tool: "opencode".into(),
            instance_id: "opencode-work".into(),
            connection_generation: h.generation,
            interactions: InteractionCapabilityEntries {
                permission: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
                question: CapabilityEntry::confirmed(false, CapabilitySource::Probe),
            },
            supports_interrupt: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
            supports_history_replay: CapabilityEntry::BLOCKED,
            supports_permission_reject_message: CapabilityEntry::BLOCKED,
            supports_steer: CapabilityEntry::BLOCKED,
            supports_tool_injection: CapabilityEntry::BLOCKED,
            supports_config_options: CapabilityEntry::BLOCKED,
            config_options: Vec::new(),
        };
        let mut bad_gen_proj = valid_proj.clone();
        bad_gen_proj.connection_generation = h.generation + 77;
        let mut bad_inst_proj = valid_proj.clone();
        bad_inst_proj.instance_id = "other-instance".into();
        let mut wrong_tool_proj = valid_proj.clone();
        wrong_tool_proj.tool = "claude_code".into();

        let h01_cases: Vec<(&str, &str, Value, bool)> = vec![
            (
                "ok_false_null_invalid_dir",
                "invalid_directory",
                Value::Null,
                false,
            ),
            (
                "ok_false_wrong_type_str",
                "invalid_directory",
                json!(raw_secret),
                false,
            ),
            (
                "ok_false_wrong_type_int",
                "query_failed",
                json!(12345),
                false,
            ),
            (
                "ok_false_malformed_obj",
                "invalid_directory",
                json!({"tool": "opencode", "leak": raw_secret, "supports_interrupt": {"state": "unknown_enum", "source": "probe"}}),
                false,
            ),
            (
                "ok_false_bad_gen_projection",
                "invalid_directory",
                serde_json::to_value(&bad_gen_proj).unwrap(),
                false,
            ),
            (
                "ok_false_bad_inst_projection",
                "query_failed",
                serde_json::to_value(&bad_inst_proj).unwrap(),
                false,
            ),
            (
                "ok_false_tool_mismatch_projection",
                "invalid_directory",
                serde_json::to_value(&wrong_tool_proj).unwrap(),
                false,
            ),
            (
                "ok_false_present_invalid_plus_overlimit_models",
                "invalid_directory",
                json!({"bad": raw_secret}),
                true,
            ),
        ];

        for (idx, (label, err_code, bad_caps, with_overlimit)) in h01_cases.into_iter().enumerate()
        {
            h.clock.fetch_add(65, Ordering::SeqCst);
            // Seed same-generation list_instances tool cache and a valid directory snapshot.
            h.state
                .targets
                .set_instance_tool(&h.env_id, h.generation, "opencode-work", "opencode");
            {
                let mut g = h.target_cfg.lock().unwrap();
                g.reply_mode = ProdCheckReplyMode::Valid;
                g.models = vec![TargetModelView {
                    provider_id: "openai".into(),
                    id: "gpt-5".into(),
                    name: "GPT-5".into(),
                    variants: vec!["default".into()],
                    tools: true,
                }];
            }

            // Mint a valid handle (establishing a live valid snapshot + instance capabilities).
            let (st_seed, _, body_seed) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
            assert_eq!(st_seed, StatusCode::OK, "{label}: seed resolve");
            let seeded_handle = body_seed["target_handle"].as_str().unwrap().to_owned();

            // Pause an in-flight create holding the valid snapshot right before generation_gate.
            let hook = TestRedeemHookHandle::install(
                &h.state.delegation_handles,
                TestRedeemHookPoint::BeforeGenerationGate,
                TestRedeemHookAction::Pause,
            );
            let st_c = h.state.clone();
            let ctx_c = h.browser_ctx();
            let hdrs_c = h.headers(Some(&format!("idem-h01-old-{idx}")), None);
            let ps_c = h.parent_ses.clone();
            let tgt_c = h.target_json("/work/link");
            let old_create = tokio::spawn(async move {
                create_delegation_http(
                    State(st_c),
                    Extension(ctx_c),
                    hdrs_c,
                    "https://test.local/api/delegations".parse().unwrap(),
                    Body::from(
                        json!({
                            "parent_session_id": ps_c,
                            "target": tgt_c,
                            "task_text": "old outcome invalidated by h01",
                            "wait_timeout_secs": 0,
                            "references": []
                        })
                        .to_string(),
                    ),
                )
                .await
            });
            hook.wait_entered().await;
            let (rev_before, canon_before, valid_before) = h
                .state
                .targets
                .directory_catalog_pointer_state(&key)
                .unwrap();
            assert_eq!(canon_before.as_deref(), Some("/real/c1"), "{label}");
            assert!(valid_before, "{label}");

            // Build ok:false + PresentInvalid wire frame (optionally with 257 over-limit models).
            let models_json: Vec<TargetModelView> = if with_overlimit {
                (0..257)
                    .map(|i| TargetModelView {
                        provider_id: "openai".into(),
                        id: format!("m-{i}"),
                        name: format!("M {i}"),
                        variants: vec!["default".into()],
                        tools: true,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let raw_ok_false_invalid = json!({
                "type": TARGET_RESPONSE_TYPE,
                "request_id": "__REQ_ID__",
                "environment_id": h.env_id,
                "action": TARGET_ACTION_CHECK_DIRECTORY,
                "ok": false,
                "instances": [],
                "instance_id": "opencode-work",
                "directory": "/work/link",
                "models": models_json,
                "interactions": ["permission"],
                "supports_interrupt": true,
                "supports_delegation": true,
                "capabilities": bad_caps,
                "error": err_code,
            })
            .to_string();
            h.target_cfg.lock().unwrap().reply_mode =
                ProdCheckReplyMode::RawWireJson(raw_ok_false_invalid);

            // 1) HTTP resolve -> 422 capability_unsupported (never 409 target_unavailable / 429).
            let (st_res, _, body_res) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
            assert_eq!(
                st_res,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{label} HTTP resolve"
            );
            assert_eq!(
                body_res["error"], "capability_unsupported",
                "{label} HTTP resolve"
            );
            assert!(
                !body_res.to_string().contains(raw_secret),
                "{label}: raw leak in HTTP"
            );

            // Pointer invalidated with EXACT single revision advance & instance blocked!
            let (rev_after, canon_after, valid_after) = h
                .state
                .targets
                .directory_catalog_pointer_state(&key)
                .unwrap();
            assert_eq!(
                rev_after,
                rev_before + 1,
                "{label}: single revision advance"
            );
            assert_eq!(canon_after, None, "{label}: canonical cleared");
            assert!(!valid_after, "{label}: value cleared");
            assert_eq!(
                h.state.targets.directory_catalog_total_bytes(),
                0,
                "{label}"
            );
            assert!(
                !h.state
                    .targets
                    .supports_delegation(&h.env_id, h.generation, "opencode-work"),
                "{label}: instance supports_delegation must be blocked"
            );
            assert_eq!(
                h.state
                    .targets
                    .catalog_tool_for_instance(&h.env_id, h.generation, "opencode-work"),
                None,
                "{label}: blocked instance must NOT expose old catalog_tool cache"
            );

            // Release old create -> rejected inside generation_gate!
            hook.release();
            let old_resp = old_create.await.unwrap();
            assert!(
                old_resp.status() == StatusCode::CONFLICT
                    || old_resp.status() == StatusCode::UNPROCESSABLE_ENTITY,
                "{label}: old gate must reject, got {}",
                old_resp.status()
            );

            // 2) HTTP legacy `target` create -> 422 capability_unsupported.
            let (st_leg, _, body_leg) = h
                .http_create_body(
                    &format!("idem-h01-leg-{idx}"),
                    None,
                    json!({
                        "parent_session_id": h.parent_ses,
                        "target": h.target_json("/work/link"),
                        "task_text": "must reject",
                        "wait_timeout_secs": 0,
                        "references": []
                    }),
                )
                .await;
            assert_eq!(
                st_leg,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{label} HTTP legacy"
            );
            assert_eq!(
                body_leg["error"], "capability_unsupported",
                "{label} HTTP legacy"
            );

            // 3) HTTP `target_handle` create -> 422 capability_unsupported.
            let (st_hdl, _, body_hdl) = h
                .http_create_body(
                    &format!("idem-h01-hdl-{idx}"),
                    None,
                    json!({
                        "parent_session_id": h.parent_ses,
                        "target_handle": seeded_handle,
                        "task_text": "must reject",
                        "wait_timeout_secs": 0,
                        "references": []
                    }),
                )
                .await;
            assert_eq!(
                st_hdl,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{label} HTTP handle"
            );
            assert_eq!(
                body_hdl["error"], "capability_unsupported",
                "{label} HTTP handle"
            );

            // 4) WSS `delegation_target_resolve` -> ok:false, error: capability_unsupported.
            let wss_res = h
                .wss_resolve(
                    &h.parent_ses,
                    "/work/link",
                    &format!("call_h01_wss_res_{idx:08}"),
                )
                .await;
            assert_eq!(wss_res["ok"], false, "{label} WSS resolve");
            assert_eq!(
                wss_res["error"], "capability_unsupported",
                "{label} WSS resolve"
            );
            assert!(
                !wss_res.to_string().contains(raw_secret),
                "{label}: raw leak in WSS"
            );

            // 5) WSS `delegation_call(delegate_task)` with legacy `target` -> capability_unsupported.
            let (tx_wl, mut rx_wl) = mpsc::unbounded_channel();
            handle_delegation_call(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                h.generation,
                DelegationCall {
                    message_type: clowder_protocol::DELEGATION_CALL_TYPE.into(),
                    call_id: format!("call_h01_wss_leg_{idx:08}"),
                    environment_id: h.env_id.clone(),
                    connection_generation: h.generation,
                    parent_session_id: h.parent_ses.clone(),
                    expected_system_account: "alice".into(),
                    action: DelegationCallAction::DelegateTask,
                    request_key: Some(format!("rk-h01-wss-leg-{idx}")),
                    fingerprint: None,
                    delegation_id: None,
                    target: Some(h.target_spec("/work/link")),
                    target_handle: None,
                    task_text: Some("must reject".into()),
                    wait_timeout_secs: Some(0),
                    references: None,
                },
                tx_wl,
            )
            .await;
            let wl_reply: Value = match rx_wl.recv().await.unwrap() {
                DaemonSocketControl::Send(Message::Text(txt)) => {
                    serde_json::from_str(txt.as_str()).unwrap()
                }
                _ => panic!("expected ws text"),
            };
            assert_eq!(wl_reply["ok"], false, "{label} WSS legacy create");
            assert_eq!(
                wl_reply["error"], "capability_unsupported",
                "{label} WSS legacy create"
            );

            // 6) Subsequent ok:true + ABSENT capabilities probe MUST NOT fall back to old
            //    `list_instances` tool cache because the instance is blocked fail-closed!
            let raw_absent_ok = json!({
                "type": TARGET_RESPONSE_TYPE,
                "request_id": "__REQ_ID__",
                "environment_id": h.env_id,
                "action": TARGET_ACTION_CHECK_DIRECTORY,
                "ok": true,
                "instances": [],
                "instance_id": "opencode-work",
                "directory": "/work/link",
                "canonical_directory": "/real/c1",
                "models": [{"provider_id":"openai","id":"gpt-5","name":"GPT-5","variants":["default"],"tools":true}],
                "interactions": ["permission"],
                "supports_interrupt": true,
                "supports_delegation": true,
            })
            .to_string();
            h.target_cfg.lock().unwrap().reply_mode =
                ProdCheckReplyMode::RawWireJson(raw_absent_ok);
            let (st_no_fb, _, body_no_fb) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
            assert_eq!(
                st_no_fb,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{label}: subsequent Absent probe must NOT fall back to old cache"
            );
            assert_eq!(body_no_fb["error"], "capability_unsupported", "{label}");

            assert_eq!(h.delegation_row_count(), 0, "{label}: 0 DB rows");
            assert_eq!(
                h.submit_count.load(Ordering::SeqCst),
                0,
                "{label}: 0 submits"
            );
        }

        // Unregistered instance (no list_instances tool cache at all) + ok:false + PresentInvalid -> 422!
        h.clock.fetch_add(65, Ordering::SeqCst);
        h.state
            .targets
            .evict_instance_tool_cache(&h.env_id, h.generation, "opencode-work");
        let raw_unreg = json!({
            "type": TARGET_RESPONSE_TYPE,
            "request_id": "__REQ_ID__",
            "environment_id": h.env_id,
            "action": TARGET_ACTION_CHECK_DIRECTORY,
            "ok": false,
            "instances": [],
            "instance_id": "opencode-work",
            "directory": "/work/link",
            "capabilities": Value::Null,
            "error": "invalid_directory",
        })
        .to_string();
        h.target_cfg.lock().unwrap().reply_mode = ProdCheckReplyMode::RawWireJson(raw_unreg);
        let (st_unreg, _, body_unreg) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_unreg, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_unreg["error"], "capability_unsupported");

        // Preservation checks: ok:false + Absent OR ok:false + valid PresentValid MUST preserve
        // existing target_unavailable / invalid_directory / execution_account_mismatch semantics!
        h.clock.fetch_add(65, Ordering::SeqCst);
        h.state
            .targets
            .set_instance_tool(&h.env_id, h.generation, "opencode-work", "opencode");
        h.target_cfg.lock().unwrap().reply_mode = ProdCheckReplyMode::Valid;
        let (st_ok, _, _) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_ok, StatusCode::OK);
        assert!(
            h.state
                .targets
                .supports_delegation(&h.env_id, h.generation, "opencode-work")
        );

        // ok:false + invalid_directory + ABSENT capabilities -> 409 target_unavailable, pointer invalidated,
        // existing instance capability preserved!
        let (rev_pre_abs, _, _) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key)
            .unwrap();
        h.target_cfg.lock().unwrap().reply_mode = ProdCheckReplyMode::Failed("invalid_directory");
        let (st_abs, _, body_abs) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_abs, StatusCode::CONFLICT);
        assert_eq!(body_abs["error"], "target_unavailable");
        let (rev_post_abs, canon_post_abs, valid_post_abs) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key)
            .unwrap();
        assert_eq!(rev_post_abs, rev_pre_abs + 1);
        assert_eq!(canon_post_abs, None);
        assert!(!valid_post_abs);
        assert!(
            h.state
                .targets
                .supports_delegation(&h.env_id, h.generation, "opencode-work"),
            "ok:false invalid_directory with absent capabilities preserves instance capability"
        );
        let wss_abs = h
            .wss_resolve(&h.parent_ses, "/work/link", "call_h01_okf_abs_0123456")
            .await;
        assert_eq!(wss_abs["ok"], false);
        assert_eq!(wss_abs["error"], "target_unavailable");

        // ok:false + invalid_directory + VALID projection -> 409 target_unavailable, WSS target_unavailable!
        let raw_ok_false_valid = json!({
            "type": TARGET_RESPONSE_TYPE,
            "request_id": "__REQ_ID__",
            "environment_id": h.env_id,
            "action": TARGET_ACTION_CHECK_DIRECTORY,
            "ok": false,
            "instances": [],
            "instance_id": "opencode-work",
            "directory": "/work/link",
            "capabilities": valid_proj,
            "error": "invalid_directory",
        })
        .to_string();
        h.target_cfg.lock().unwrap().reply_mode =
            ProdCheckReplyMode::RawWireJson(raw_ok_false_valid);
        let (st_val, _, body_val) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_val, StatusCode::CONFLICT);
        assert_eq!(body_val["error"], "target_unavailable");
        let wss_val = h
            .wss_resolve(&h.parent_ses, "/work/link", "call_h01_okf_val_0123456")
            .await;
        assert_eq!(wss_val["ok"], false);
        assert_eq!(wss_val["error"], "target_unavailable");

        // ok:false + execution_account_mismatch + ABSENT -> 409 execution_account_mismatch!
        h.target_cfg.lock().unwrap().reply_mode =
            ProdCheckReplyMode::Failed("execution_account_mismatch");
        let (st_eam, _, body_eam) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_eam, StatusCode::CONFLICT);
        assert_eq!(body_eam["error"], "execution_account_mismatch");

        // Also test WSS `delegation_call(delegate_task)` with `target_handle` under ok:false + PresentInvalid!
        h.clock.fetch_add(65, Ordering::SeqCst);
        h.target_cfg.lock().unwrap().reply_mode = ProdCheckReplyMode::Valid;
        let wss_seed = h
            .wss_resolve(&h.parent_ses, "/work/link", "call_h01_wss_seed_012345")
            .await;
        assert_eq!(wss_seed["ok"], true);
        let wss_handle = wss_seed["target_handle"].as_str().unwrap().to_owned();
        let raw_wss_hdl_bad = json!({
            "type": TARGET_RESPONSE_TYPE,
            "request_id": "__REQ_ID__",
            "environment_id": h.env_id,
            "action": TARGET_ACTION_CHECK_DIRECTORY,
            "ok": false,
            "instances": [],
            "instance_id": "opencode-work",
            "directory": "/work/link",
            "capabilities": Value::Null,
            "error": "invalid_directory",
        })
        .to_string();
        h.target_cfg.lock().unwrap().reply_mode = ProdCheckReplyMode::RawWireJson(raw_wss_hdl_bad);
        let (tx_wh, mut rx_wh) = mpsc::unbounded_channel();
        handle_delegation_call(
            h.state.clone(),
            h.env_id.clone(),
            "alice".into(),
            h.generation,
            DelegationCall {
                message_type: clowder_protocol::DELEGATION_CALL_TYPE.into(),
                call_id: "call_h01_wss_hdl_0123456".into(),
                environment_id: h.env_id.clone(),
                connection_generation: h.generation,
                parent_session_id: h.parent_ses.clone(),
                expected_system_account: "alice".into(),
                action: DelegationCallAction::DelegateTask,
                request_key: Some("rk-h01-wss-hdl".into()),
                fingerprint: None,
                delegation_id: None,
                target: None,
                target_handle: Some(wss_handle),
                task_text: Some("must reject wss handle".into()),
                wait_timeout_secs: Some(0),
                references: None,
            },
            tx_wh,
        )
        .await;
        let wh_reply: Value = match rx_wh.recv().await.unwrap() {
            DaemonSocketControl::Send(Message::Text(txt)) => {
                serde_json::from_str(txt.as_str()).unwrap()
            }
            _ => panic!("expected ws text"),
        };
        assert_eq!(wh_reply["ok"], false);
        assert_eq!(wh_reply["error"], "capability_unsupported");

        // Generation change during an in-flight probe MUST return GenerationMismatch and MUST NOT
        // poison the new generation's capabilities!
        h.clock.fetch_add(65, Ordering::SeqCst);
        let (entered_g, release_g) = {
            let mut g = h.target_cfg.lock().unwrap();
            g.hold_next_check = true;
            g.reply_mode = ProdCheckReplyMode::RawWireJson(
                json!({
                    "type": TARGET_RESPONSE_TYPE,
                    "request_id": "__REQ_ID__",
                    "environment_id": h.env_id,
                    "action": TARGET_ACTION_CHECK_DIRECTORY,
                    "ok": false,
                    "instances": [],
                    "instance_id": "opencode-work",
                    "directory": "/work/link",
                    "capabilities": Value::Null,
                    "error": "invalid_directory",
                })
                .to_string(),
            );
            (Arc::clone(&g.check_entered), Arc::clone(&g.check_release))
        };
        let st_g = h.state.clone();
        let ctx_g = h.browser_ctx();
        let hdrs_g = h.headers(None, None);
        let ps_g = h.parent_ses.clone();
        let tgt_g = h.target_json("/work/link");
        let stale_probe = tokio::spawn(async move {
            resolve_delegation_target_http(
                State(st_g),
                Extension(ctx_g),
                hdrs_g,
                "https://test.local/api/delegations/target/resolve"
                    .parse()
                    .unwrap(),
                Body::from(json!({"parent_session_id": ps_g, "target": tgt_g}).to_string()),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered_g.notified())
            .await
            .expect("stale probe entered check_directory");
        let new_conn = h.state.targets.connect(&h.env_id).expect("new generation");
        let new_gen = new_conn.generation;
        assert!(new_gen > h.generation);
        h.state
            .targets
            .set_instance_tool(&h.env_id, new_gen, "opencode-work", "opencode");
        h.state
            .targets
            .set_delegation_capability(&h.env_id, new_gen, "opencode-work", true);
        release_g.notify_one();
        let stale_resp = stale_probe.await.unwrap();
        assert_eq!(stale_resp.status(), StatusCode::CONFLICT);
        let stale_bytes = axum::body::to_bytes(stale_resp.into_body(), 4096)
            .await
            .unwrap();
        let stale_err = serde_json::from_slice::<Value>(&stale_bytes).unwrap()["error"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            stale_err == "generation_mismatch" || stale_err == "environment_offline",
            "stale generation probe must fail with generation_mismatch/environment_offline, not capability_unsupported: {stale_err}"
        );
        // New generation capabilities MUST remain intact (unblocked)!
        assert!(
            h.state
                .targets
                .supports_delegation(&h.env_id, new_gen, "opencode-work")
        );
        assert_eq!(
            h.state
                .targets
                .catalog_tool_for_instance(&h.env_id, new_gen, "opencode-work")
                .as_deref(),
            Some("opencode")
        );
        drop(new_conn);

        assert_eq!(h.delegation_row_count(), 0);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 0);
    }

    /// M-03: After establishing a valid directory snapshot via real resolve,
    /// requesting a non-existent model MUST return HTTP 422 `model_unavailable`
    /// (WSS `target_unavailable`), advance the pointer revision by EXACTLY 1 (no
    /// intermediate valid publish and no double invalid), clear canonical/value
    /// and instance capabilities (while preserving `list_instances` tool cache
    /// and unrelated instance snapshots/capabilities), reject any in-flight old
    /// gate outcome, persist 0 DB rows / 0 submits, and recover cleanly on a
    /// subsequent valid probe.
    #[tokio::test]
    async fn production_handler_m03_model_unavailable_invalidates_pointer_clears_caps_rejects_old_gate_without_double_invalid_or_unrelated_damage()
     {
        use crate::targets::DirectoryCatalogKey;

        let h = ProductionHarness::new(1_880_000_000);
        h.state
            .targets
            .set_instance_tool(&h.env_id, h.generation, "opencode-work", "opencode");
        h.state
            .targets
            .set_instance_tool(&h.env_id, h.generation, "opencode-other", "opencode");

        let key_primary = DirectoryCatalogKey {
            environment_id: h.env_id.clone(),
            connection_generation: h.generation,
            instance_id: "opencode-work".into(),
            requested_directory: "/work/link".into(),
        };
        let key_other = DirectoryCatalogKey {
            environment_id: h.env_id.clone(),
            connection_generation: h.generation,
            instance_id: "opencode-other".into(),
            requested_directory: "/work/other".into(),
        };

        // 1. Seed a valid snapshot on UNRELATED instance `opencode-other` via real HTTP resolve.
        let other_resolve_resp = resolve_delegation_target_http(
            State(h.state.clone()),
            Extension(h.browser_ctx()),
            h.headers(None, None),
            "https://test.local/api/delegations/target/resolve"
                .parse()
                .unwrap(),
            Body::from(
                json!({
                    "parent_session_id": h.parent_ses,
                    "target": {
                        "environment_id": h.env_id,
                        "instance_id": "opencode-other",
                        "system_account": "alice",
                        "directory": "/work/other",
                        "provider_id": "openai",
                        "model_id": "gpt-5",
                        "variant": "default"
                    }
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(other_resolve_resp.status(), StatusCode::OK);
        let (other_rev_before, other_canon_before, other_valid_before) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key_other)
            .unwrap();
        assert!(other_valid_before);
        assert_eq!(other_canon_before.as_deref(), Some("/real/c1"));

        // 2. Establish a valid snapshot on `opencode-work` via real HTTP resolve, and pause an
        //    in-flight create holding that valid outcome right before `generation_gate`.
        let hook = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeGenerationGate,
            TestRedeemHookAction::Pause,
        );
        let st_c = h.state.clone();
        let ctx_c = h.browser_ctx();
        let hdrs_c = h.headers(Some("idem-m03-old-http"), None);
        let ps_c = h.parent_ses.clone();
        let tgt_c = h.target_json("/work/link");
        let old_create_http = tokio::spawn(async move {
            create_delegation_http(
                State(st_c),
                Extension(ctx_c),
                hdrs_c,
                "https://test.local/api/delegations".parse().unwrap(),
                Body::from(
                    json!({
                        "parent_session_id": ps_c,
                        "target": tgt_c,
                        "task_text": "old outcome invalidated by m03",
                        "wait_timeout_secs": 0,
                        "references": []
                    })
                    .to_string(),
                ),
            )
            .await
        });
        hook.wait_entered().await;

        let (rev_r1, canon_r1, valid_r1) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key_primary)
            .unwrap();
        assert!(valid_r1);
        assert_eq!(canon_r1.as_deref(), Some("/real/c1"));
        assert!(
            h.state
                .targets
                .supports_delegation(&h.env_id, h.generation, "opencode-work")
        );

        // 3. Request a NON-EXISTENT model on `opencode-work` via REAL HTTP resolve.
        let mut missing_model_target = h.target_json("/work/link");
        missing_model_target["model_id"] = json!("does-not-exist");
        let missing_resp = resolve_delegation_target_http(
            State(h.state.clone()),
            Extension(h.browser_ctx()),
            h.headers(None, None),
            "https://test.local/api/delegations/target/resolve"
                .parse()
                .unwrap(),
            Body::from(
                json!({
                    "parent_session_id": h.parent_ses,
                    "target": missing_model_target
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(missing_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let missing_bytes = axum::body::to_bytes(missing_resp.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&missing_bytes).unwrap()["error"],
            "model_unavailable"
        );

        // Assert exact single revision advance (no intermediate valid publish, no double invalid!),
        // canonical/value cleared, instance capabilities cleared, catalog_tool preserved,
        // and unrelated `opencode-other` state completely untouched!
        let (rev_r2, canon_r2, valid_r2) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key_primary)
            .unwrap();
        assert_eq!(
            rev_r2,
            rev_r1 + 1,
            "ModelUnavailable must advance revision exactly once (no double invalid)"
        );
        assert_eq!(canon_r2, None);
        assert!(!valid_r2);
        assert!(
            !h.state
                .targets
                .supports_delegation(&h.env_id, h.generation, "opencode-work")
        );
        assert!(
            !h.state
                .targets
                .instance_supports_delegation_from_directory_snapshots(
                    &h.env_id,
                    h.generation,
                    "opencode-work"
                )
        );
        assert_eq!(
            h.state
                .targets
                .catalog_tool_for_instance(&h.env_id, h.generation, "opencode-work")
                .as_deref(),
            Some("opencode"),
            "list_instances tool cache must remain intact after ModelUnavailable"
        );

        // Unrelated instance MUST remain completely intact!
        assert_eq!(
            h.state.targets.directory_catalog_pointer_state(&key_other),
            Some((other_rev_before, other_canon_before, true))
        );
        assert!(
            h.state
                .targets
                .supports_delegation(&h.env_id, h.generation, "opencode-other")
        );

        // 4. Release old create -> rejected inside `generation_gate`, 0 DB rows, 0 submit!
        hook.release();
        let old_resp = old_create_http.await.unwrap();
        assert!(
            old_resp.status() == StatusCode::CONFLICT
                || old_resp.status() == StatusCode::UNPROCESSABLE_ENTITY,
            "old outcome must be rejected in gate after ModelUnavailable, got {}",
            old_resp.status()
        );
        assert_eq!(h.delegation_row_count(), 0);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 0);

        // 5. Recover cleanly via real HTTP resolve, then repeat M-03 via REAL WSS resolve + gate!
        h.clock.fetch_add(65, Ordering::SeqCst);
        let (st_rec, _, _) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(st_rec, StatusCode::OK);

        let hook_w = TestRedeemHookHandle::install(
            &h.state.delegation_handles,
            TestRedeemHookPoint::BeforeGenerationGate,
            TestRedeemHookAction::Pause,
        );
        let (tx_old_w, mut rx_old_w) = mpsc::unbounded_channel();
        let st_ow = h.state.clone();
        let env_ow = h.env_id.clone();
        let gen_ow = h.generation;
        let call_ow = DelegationCall {
            message_type: clowder_protocol::DELEGATION_CALL_TYPE.into(),
            call_id: "call_m03_old_wss_0123456".into(),
            environment_id: h.env_id.clone(),
            connection_generation: h.generation,
            parent_session_id: h.parent_ses.clone(),
            expected_system_account: "alice".into(),
            action: DelegationCallAction::DelegateTask,
            request_key: Some("rk-m03-old-wss".into()),
            fingerprint: None,
            delegation_id: None,
            target: Some(h.target_spec("/work/link")),
            target_handle: None,
            task_text: Some("old wss outcome invalidated by m03".into()),
            wait_timeout_secs: Some(0),
            references: None,
        };
        let old_wss_task = tokio::spawn(async move {
            handle_delegation_call(st_ow, env_ow, "alice".into(), gen_ow, call_ow, tx_old_w).await;
        });
        hook_w.wait_entered().await;
        let (rev_w1, _, valid_w1) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key_primary)
            .unwrap();
        assert!(valid_w1);

        let mut missing_spec = h.target_spec("/work/link");
        missing_spec.model_id = "missing-wss-model".into();
        let (tx_wr, mut rx_wr) = mpsc::unbounded_channel();
        handle_delegation_target_resolve(
            h.state.clone(),
            h.env_id.clone(),
            "alice".into(),
            h.generation,
            DelegationTargetResolve {
                message_type: clowder_protocol::DELEGATION_TARGET_RESOLVE_TYPE.into(),
                call_id: "call_m03_miss_wss_012345".into(),
                parent_session_id: h.parent_ses.clone(),
                target: missing_spec,
            },
            tx_wr,
        )
        .await;
        let wss_miss_reply: Value = match rx_wr.recv().await.unwrap() {
            DaemonSocketControl::Send(Message::Text(txt)) => {
                serde_json::from_str(txt.as_str()).unwrap()
            }
            _ => panic!("expected ws text"),
        };
        assert_eq!(wss_miss_reply["ok"], false);
        assert_eq!(wss_miss_reply["error"], "target_unavailable");

        let (rev_w2, canon_w2, valid_w2) = h
            .state
            .targets
            .directory_catalog_pointer_state(&key_primary)
            .unwrap();
        assert_eq!(rev_w2, rev_w1 + 1);
        assert_eq!(canon_w2, None);
        assert!(!valid_w2);

        hook_w.release();
        old_wss_task.await.unwrap();
        let old_wss_reply: Value = match rx_old_w.recv().await.unwrap() {
            DaemonSocketControl::Send(Message::Text(txt)) => {
                serde_json::from_str(txt.as_str()).unwrap()
            }
            _ => panic!("expected ws text"),
        };
        assert_eq!(old_wss_reply["ok"], false);
        assert!(
            old_wss_reply["error"] == "capability_unsupported"
                || old_wss_reply["error"] == "generation_mismatch",
            "unexpected old wss gate reply: {old_wss_reply}"
        );
        assert_eq!(h.delegation_row_count(), 0);
        assert_eq!(h.submit_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn send_bounded_delegation_result_preserves_limit_and_frame_and_downgrades_other_errors()
    {
        let h = ProductionHarness::new(1_890_000_000);
        let recv_result =
            |rx: &mut mpsc::UnboundedReceiver<DaemonSocketControl>| -> DelegationResult {
                match rx.try_recv().expect("expected outbound delegation_result") {
                    DaemonSocketControl::Send(Message::Text(text)) => {
                        serde_json::from_str(text.as_str()).unwrap()
                    }
                    _ => panic!("unexpected control message"),
                }
            };

        // 1. Valid ok=true uncertain & failed projections with error=None pass through intact.
        let (tx, mut rx) = mpsc::unbounded_channel();
        send_bounded_delegation_result(
            &h.state,
            &tx,
            &h.env_id,
            h.generation,
            DelegationResult {
                message_type: DELEGATION_RESULT_TYPE.into(),
                call_id: "call_n2_ok_uncertain_0123".into(),
                environment_id: h.env_id.clone(),
                connection_generation: h.generation,
                parent_session_id: h.parent_ses.clone(),
                ok: true,
                delegation_id: Some("dlg_n2_ok_0123456789abcdef".into()),
                state: Some(DelegationState::Uncertain),
                result_delivery_state: Some(DelegationResultDeliveryState::Uncertain),
                summary: None,
                targets: None,
                next_action: Some("get_delegation".into()),
                error: None,
            },
        );
        let ok_uncertain = recv_result(&mut rx);
        assert!(ok_uncertain.ok);
        assert_eq!(ok_uncertain.state, Some(DelegationState::Uncertain));
        assert_eq!(ok_uncertain.next_action.as_deref(), Some("get_delegation"));
        assert_eq!(ok_uncertain.error, None);

        // 2. limit_exceeded (>64 targets and >16 KiB summary) is preserved verbatim.
        let too_many_targets: Vec<DelegationTargetSummary> = (0..=MAX_DELEGATION_LIST_TARGETS)
            .map(|i| DelegationTargetSummary {
                environment_id: format!("env_lim_{i:02}"),
                device_name: "dev".into(),
                system_account: "alice".into(),
                instance_id: "oc-1".into(),
                tool: "opencode".into(),
                status: DelegationTargetStatus::Online,
                supports_delegation: true,
            })
            .collect();
        send_bounded_delegation_result(
            &h.state,
            &tx,
            &h.env_id,
            h.generation,
            DelegationResult {
                message_type: DELEGATION_RESULT_TYPE.into(),
                call_id: "call_n2_limit_targets_01".into(),
                environment_id: h.env_id.clone(),
                connection_generation: h.generation,
                parent_session_id: h.parent_ses.clone(),
                ok: true,
                delegation_id: None,
                state: None,
                result_delivery_state: None,
                summary: None,
                targets: Some(too_many_targets),
                next_action: None,
                error: None,
            },
        );
        let lim_targets = recv_result(&mut rx);
        assert!(!lim_targets.ok);
        assert_eq!(lim_targets.error.as_deref(), Some("limit_exceeded"));

        send_bounded_delegation_result(
            &h.state,
            &tx,
            &h.env_id,
            h.generation,
            DelegationResult {
                message_type: DELEGATION_RESULT_TYPE.into(),
                call_id: "call_n2_limit_summary_01".into(),
                environment_id: h.env_id.clone(),
                connection_generation: h.generation,
                parent_session_id: h.parent_ses.clone(),
                ok: true,
                delegation_id: Some("dlg_n2_lim_0123456789abcde".into()),
                state: Some(DelegationState::Succeeded),
                result_delivery_state: Some(DelegationResultDeliveryState::Delivered),
                summary: Some(DelegationResultSummary {
                    text: "x".repeat(clowder_protocol::MAX_DELEGATION_RESULT_SUMMARY_BYTES + 1),
                    truncated: false,
                    error_code: None,
                }),
                targets: None,
                next_action: None,
                error: None,
            },
        );
        let lim_summary = recv_result(&mut rx);
        assert!(!lim_summary.ok);
        assert_eq!(lim_summary.error.as_deref(), Some("limit_exceeded"));

        // 3. frame_too_large (>32 KiB with valid <=64 targets + valid <=16 KiB summary) is preserved verbatim.
        let huge_targets: Vec<DelegationTargetSummary> = (0..MAX_DELEGATION_LIST_TARGETS)
            .map(|i| DelegationTargetSummary {
                environment_id: format!("env_big_{i:02}_{}", "a".repeat(48)),
                device_name: "d".repeat(120),
                system_account: "s".repeat(60),
                instance_id: format!("oc_{i:02}_{}", "b".repeat(50)),
                tool: "t".repeat(60),
                status: DelegationTargetStatus::Online,
                supports_delegation: true,
            })
            .collect();
        let big_frame = DelegationResult {
            message_type: DELEGATION_RESULT_TYPE.into(),
            call_id: "call_n2_frame_large_0123".into(),
            environment_id: h.env_id.clone(),
            connection_generation: h.generation,
            parent_session_id: h.parent_ses.clone(),
            ok: true,
            delegation_id: None,
            state: None,
            result_delivery_state: None,
            summary: Some(DelegationResultSummary {
                text: "z".repeat(12_000),
                truncated: false,
                error_code: None,
            }),
            targets: Some(huge_targets),
            next_action: None,
            error: None,
        };
        assert_eq!(
            validate_delegation_result(&big_frame).unwrap_err(),
            "frame_too_large"
        );
        send_bounded_delegation_result(&h.state, &tx, &h.env_id, h.generation, big_frame);
        let big_out = recv_result(&mut rx);
        assert!(!big_out.ok);
        assert_eq!(big_out.error.as_deref(), Some("frame_too_large"));

        // 4. Other structural validation errors downgrade to `internal_error` (NOT frame_too_large).
        let structural_cases = [
            // ok=true with non-null error
            DelegationResult {
                message_type: DELEGATION_RESULT_TYPE.into(),
                call_id: "call_n2_struct_err_01234".into(),
                environment_id: h.env_id.clone(),
                connection_generation: h.generation,
                parent_session_id: h.parent_ses.clone(),
                ok: true,
                delegation_id: Some("dlg_n2_str_0123456789abcde".into()),
                state: Some(DelegationState::Failed),
                result_delivery_state: Some(DelegationResultDeliveryState::Delivered),
                summary: None,
                targets: None,
                next_action: None,
                error: Some("query_failed".into()),
            },
            // Invalid next_action
            DelegationResult {
                message_type: DELEGATION_RESULT_TYPE.into(),
                call_id: "call_n2_struct_next_0123".into(),
                environment_id: h.env_id.clone(),
                connection_generation: h.generation,
                parent_session_id: h.parent_ses.clone(),
                ok: true,
                delegation_id: Some("dlg_n2_str_0123456789abcde".into()),
                state: Some(DelegationState::Uncertain),
                result_delivery_state: Some(DelegationResultDeliveryState::None),
                summary: None,
                targets: None,
                next_action: Some("unexpected_action".into()),
                error: None,
            },
            // Invalid delegation_id
            DelegationResult {
                message_type: DELEGATION_RESULT_TYPE.into(),
                call_id: "call_n2_struct_id_012345".into(),
                environment_id: h.env_id.clone(),
                connection_generation: h.generation,
                parent_session_id: h.parent_ses.clone(),
                ok: true,
                delegation_id: Some("short".into()),
                state: Some(DelegationState::Running),
                result_delivery_state: Some(DelegationResultDeliveryState::None),
                summary: None,
                targets: None,
                next_action: None,
                error: None,
            },
            // Non-whitelisted error code on ok=false
            DelegationResult {
                message_type: DELEGATION_RESULT_TYPE.into(),
                call_id: "call_n2_struct_code_0123".into(),
                environment_id: h.env_id.clone(),
                connection_generation: h.generation,
                parent_session_id: h.parent_ses.clone(),
                ok: false,
                delegation_id: None,
                state: None,
                result_delivery_state: None,
                summary: None,
                targets: None,
                next_action: None,
                error: Some("not_a_real_error_code".into()),
            },
        ];
        for bad in structural_cases {
            send_bounded_delegation_result(&h.state, &tx, &h.env_id, h.generation, bad);
            let out = recv_result(&mut rx);
            assert!(!out.ok);
            assert_eq!(out.error.as_deref(), Some("internal_error"));
        }

        // 5. Stale generation sends 0 frames.
        send_bounded_delegation_result(
            &h.state,
            &tx,
            &h.env_id,
            h.generation + 99,
            compact_delegation_result_error(
                "call_n2_stale_gen_012345",
                &h.env_id,
                h.generation + 99,
                &h.parent_ses,
                "not_found",
            ),
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn resolve_delegation_concurrency_4_rate_30_n1_generation_priority_and_permit_release() {
        let h = ProductionHarness::new(1_891_000_000);
        let fp = "a".repeat(64);
        let rk = "rk-unit-resolve-1";
        let dlg_id = "dlg_unit_res_0123456789abcde";
        let new_dlg = NewDelegation {
            id: dlg_id,
            account_id: 1,
            parent_session_id: &h.parent_ses,
            caller_kind: DelegationPrincipalKind::ParentSession,
            caller_id: &h.parent_ses,
            parent_environment_id: Some(&h.env_id),
            request_key: rk,
            fingerprint: &fp,
            target_environment_id: &h.env_id,
            target_instance_id: "opencode-work",
            target_system_account: "alice",
            target_directory: "/work/link",
            target_canonical_directory: "/real/c1",
            target_provider_id: "openai",
            target_model_id: "gpt-5",
            target_variant: "default",
            target_connection_generation: h.generation,
            task_text: "resolve unit test",
            references_json: "[]",
            child_request_id: "creq_unit_res_0123456789abcd",
            reserved_child_session_id: "ses_child_u_0123456789abcdef",
        };
        assert!(matches!(
            h.state.store.create_delegation(new_dlg, None, 10).unwrap(),
            StartDelegationResult::Created(_)
        ));
        // Transition row to uncertain with a non-null error_code to also verify ok=true, error=null.
        {
            let conn = h.state.store.conn.lock().unwrap();
            conn.execute(
                "UPDATE delegations SET state = 'uncertain', needs_verification = 1, uncertain_reason = 'sync_wait_timeout', result_delivery_state = 'none', error_code = 'sync_wait_timeout' WHERE id = ?1",
                rusqlite::params![dlg_id],
            )
            .unwrap();
        }

        let make_resolve = |call_id: &str, gen_val: u64, key: &str, f: &str| DelegationCall {
            message_type: clowder_protocol::DELEGATION_CALL_TYPE.into(),
            call_id: call_id.to_owned(),
            environment_id: h.env_id.clone(),
            connection_generation: gen_val,
            parent_session_id: h.parent_ses.clone(),
            expected_system_account: "alice".into(),
            action: DelegationCallAction::ResolveDelegation,
            request_key: Some(key.to_owned()),
            fingerprint: Some(f.to_owned()),
            delegation_id: None,
            target: None,
            target_handle: None,
            task_text: None,
            wait_timeout_secs: None,
            references: None,
        };

        // --- Part A: 4 concurrent permits, 5th returns limit_exceeded with 0 DB access,
        //     N1 stale generation silently drops even when saturated, abort & finish release permits ---
        let base_instant = std::time::Instant::now();
        let offset_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let clock_offset = Arc::clone(&offset_ms);
        let limiter = ResolveConnectionLimiter::with_clock(Arc::new(move || {
            base_instant + Duration::from_millis(clock_offset.load(Ordering::SeqCst))
        }));
        let (entered, release) = limiter.install_pause_hook();

        let (tx, _ctrl_rx) = mpsc::unbounded_channel();
        let (resolve_tx, mut resolve_rx) = resolve_outbound_channel(tx.clone());
        let mut tasks = Vec::new();
        for i in 0..RESOLVE_DELEGATION_MAX_CONCURRENT_PER_CONN {
            let st = h.state.clone();
            let env = h.env_id.clone();
            let g = h.generation;
            let tx_i = tx.clone();
            let ctx = ResolveConnectionContext {
                limiter: limiter.clone(),
                outbound: resolve_tx.clone(),
            };
            let call = make_resolve(&format!("call_conc_{i:014}"), g, rk, &fp);
            tasks.push(tokio::spawn(async move {
                handle_delegation_call_with_limiter(st, env, "alice".into(), g, call, tx_i, ctx)
                    .await;
            }));
            tokio::time::timeout(Duration::from_secs(2), entered.notified())
                .await
                .expect("concurrent resolve task entered pause hook");
        }
        assert_eq!(limiter.in_flight(), 4);

        let hold_db_lock = |store: &Arc<Store>| {
            let store = Arc::clone(store);
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let _guard = store.conn.lock().unwrap();
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
            locked_rx.recv().unwrap();
            (release_tx, thread)
        };

        // Hold Store database mutex on another OS thread to PROVE 5th over-limit call
        // and N1 stale call do 0 DB access!
        {
            let (release_db, db_thread) = hold_db_lock(&h.state.store);
            let (tx5, _ctrl5) = mpsc::unbounded_channel();
            let (out5, mut rx5) = resolve_outbound_channel(tx5.clone());
            handle_delegation_call_with_limiter(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                h.generation,
                make_resolve("call_conc_5th_0123456789", h.generation, rk, &fp),
                tx5,
                ResolveConnectionContext {
                    limiter: limiter.clone(),
                    outbound: out5,
                },
            )
            .await;
            let Message::Text(txt) = rx5.try_recv().expect("5th must reply limit_exceeded") else {
                panic!("expected text frame");
            };
            let res5: DelegationResult = serde_json::from_str(txt.as_str()).unwrap();
            assert!(!res5.ok);
            assert_eq!(res5.error.as_deref(), Some("limit_exceeded"));

            // N1: stale call.connection_generation while saturated -> silently dropped (0 frames).
            let (tx_stale, mut ctrl_stale) = mpsc::unbounded_channel();
            let (out_stale, mut rx_stale) = resolve_outbound_channel(tx_stale.clone());
            handle_delegation_call_with_limiter(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                h.generation,
                make_resolve("call_conc_stale_01234567", h.generation - 1, rk, &fp),
                tx_stale,
                ResolveConnectionContext {
                    limiter: limiter.clone(),
                    outbound: out_stale,
                },
            )
            .await;
            assert!(
                rx_stale.try_recv().is_err() && ctrl_stale.try_recv().is_err(),
                "N1: stale generation must be silently dropped even when concurrency is saturated"
            );
            let _ = release_db.send(());
            db_thread.join().unwrap();
        }

        // Abort 1 paused task -> permit released immediately (in_flight 4 -> 3).
        let aborted = tasks.pop().unwrap();
        aborted.abort();
        let _ = aborted.await;
        assert_eq!(limiter.in_flight(), 3);

        // Release remaining 3 tasks -> all succeed with ok=true, error=None, next_action=get_delegation!
        limiter.clear_pause_hook();
        release.notify_waiters();
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(limiter.in_flight(), 0);
        for _ in 0..3 {
            let Message::Text(txt) = resolve_rx.try_recv().expect("expected match result") else {
                panic!("expected text frame");
            };
            let res: DelegationResult = serde_json::from_str(txt.as_str()).unwrap();
            assert!(res.ok);
            assert_eq!(res.delegation_id.as_deref(), Some(dlg_id));
            assert_eq!(res.state, Some(DelegationState::Uncertain));
            assert_eq!(
                res.result_delivery_state,
                Some(DelegationResultDeliveryState::None)
            );
            assert_eq!(res.next_action.as_deref(), Some("get_delegation"));
            assert_eq!(res.error, None);
        }

        // --- Part B: 30/sec sliding window + early-exit release + N1 live generation drop ---
        offset_ms.store(2_000, Ordering::SeqCst);
        let mut expected_ok = 0;
        for i in 0..RESOLVE_DELEGATION_MAX_PER_SEC_PER_CONN {
            let (tx_i, _ctrl_i) = mpsc::unbounded_channel();
            let (out_i, mut rx_i) = resolve_outbound_channel(tx_i.clone());
            let call = match i % 5 {
                0 => make_resolve(&format!("call_win_{i:015}"), h.generation, rk, &fp),
                1 => make_resolve(&format!("call_win_{i:015}"), h.generation, "rk-none", &fp),
                2 => make_resolve(
                    &format!("call_win_{i:015}"),
                    h.generation,
                    rk,
                    &"f".repeat(64),
                ),
                3 => {
                    let mut c = make_resolve(&format!("call_win_{i:015}"), h.generation, rk, &fp);
                    c.fingerprint = Some("bad".into());
                    c
                }
                _ => {
                    let mut c = make_resolve(&format!("call_win_{i:015}"), h.generation, rk, &fp);
                    c.expected_system_account = "wrong".into();
                    c
                }
            };
            handle_delegation_call_with_limiter(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                h.generation,
                call,
                tx_i,
                ResolveConnectionContext {
                    limiter: limiter.clone(),
                    outbound: out_i,
                },
            )
            .await;
            let Message::Text(txt) = rx_i.try_recv().unwrap() else {
                panic!("expected text frame");
            };
            let res: DelegationResult = serde_json::from_str(txt.as_str()).unwrap();
            if i % 5 == 0 {
                assert!(res.ok);
                expected_ok += 1;
            } else {
                assert!(!res.ok);
                assert_ne!(res.error.as_deref(), Some("limit_exceeded"));
            }
            assert_eq!(
                limiter.in_flight(),
                0,
                "early exit/success must release permit"
            );
        }
        assert_eq!(expected_ok, 6);

        // 31st call at +500ms hits 30/sec limit -> limit_exceeded with 0 DB access!
        offset_ms.store(2_500, Ordering::SeqCst);
        {
            let (release_db, db_thread) = hold_db_lock(&h.state.store);
            let (tx31, _ctrl31) = mpsc::unbounded_channel();
            let (out31, mut rx31) = resolve_outbound_channel(tx31.clone());
            handle_delegation_call_with_limiter(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                h.generation,
                make_resolve("call_win_31_0123456789ab", h.generation, rk, &fp),
                tx31,
                ResolveConnectionContext {
                    limiter: limiter.clone(),
                    outbound: out31,
                },
            )
            .await;
            let Message::Text(txt) = rx31.try_recv().unwrap() else {
                panic!("expected text frame");
            };
            let res31: DelegationResult = serde_json::from_str(txt.as_str()).unwrap();
            assert!(!res31.ok);
            assert_eq!(res31.error.as_deref(), Some("limit_exceeded"));

            // N1: live generation replaced/disconnected while 30/sec is exhausted -> silent drop!
            let (tx_old_live, mut ctrl_old_live) = mpsc::unbounded_channel();
            let (out_old_live, mut rx_old_live) = resolve_outbound_channel(tx_old_live.clone());
            let old_gen = h.generation;
            // Temporarily register a newer generation for h.env_id in targets/presence.
            let _new_conn = h.state.targets.connect(&h.env_id).unwrap();
            let new_gen = _new_conn.generation;
            assert_ne!(new_gen, old_gen);
            handle_delegation_call_with_limiter(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                old_gen,
                make_resolve("call_win_n1_live_0123456", old_gen, rk, &fp),
                tx_old_live,
                ResolveConnectionContext {
                    limiter: limiter.clone(),
                    outbound: out_old_live,
                },
            )
            .await;
            assert!(
                rx_old_live.try_recv().is_err() && ctrl_old_live.try_recv().is_err(),
                "N1: replaced live generation must silently drop even when 30/sec is exhausted"
            );

            // Advance window by 1s (t0 + 1000ms) -> new generation call succeeds after DB lock released.
            offset_ms.store(3_000, Ordering::SeqCst);
            let _ = release_db.send(());
            db_thread.join().unwrap();
            let (tx_after, _ctrl_after) = mpsc::unbounded_channel();
            let (out_after, mut rx_after) = resolve_outbound_channel(tx_after.clone());
            handle_delegation_call_with_limiter(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                new_gen,
                make_resolve("call_win_after_012345678", new_gen, rk, &fp),
                tx_after,
                ResolveConnectionContext {
                    limiter: limiter.clone(),
                    outbound: out_after,
                },
            )
            .await;
            let Message::Text(txt) = rx_after.try_recv().unwrap() else {
                panic!("expected text frame");
            };
            let res_after: DelegationResult = serde_json::from_str(txt.as_str()).unwrap();
            assert!(res_after.ok);
            assert_eq!(res_after.delegation_id.as_deref(), Some(dlg_id));
            assert_eq!(res_after.error, None);
        }

        // --- Part C: Failed row with error_code + summary still returns ok=true, error=None ---
        {
            let conn = h.state.store.conn.lock().unwrap();
            conn.execute(
                "UPDATE delegations SET state = 'failed', needs_verification = 0, uncertain_reason = NULL, result_delivery_state = 'delivered', result_event_id = id || ':result', result_delivered_at = 21, error_code = 'query_failed', result_summary_json = ?1, terminal_at = 20 WHERE id = ?2",
                rusqlite::params![
                    serde_json::to_string(&DelegationResultSummary {
                        text: "child failed cleanly".into(),
                        truncated: false,
                        error_code: Some("query_failed".into()),
                    })
                    .unwrap(),
                    dlg_id
                ],
            )
            .unwrap();
        }
        let live_gen = h.state.presence.current_generation(&h.env_id).unwrap();
        let (tx_fail, _ctrl_fail) = mpsc::unbounded_channel();
        let (out_fail, mut rx_fail) = resolve_outbound_channel(tx_fail.clone());
        handle_delegation_call_with_limiter(
            h.state.clone(),
            h.env_id.clone(),
            "alice".into(),
            live_gen,
            make_resolve("call_failed_proj_0123456", live_gen, rk, &fp),
            tx_fail,
            ResolveConnectionContext {
                limiter: limiter.clone(),
                outbound: out_fail,
            },
        )
        .await;
        let Message::Text(txt) = rx_fail.try_recv().unwrap() else {
            panic!("expected text frame");
        };
        let res_fail: DelegationResult = serde_json::from_str(txt.as_str()).unwrap();
        assert!(res_fail.ok);
        assert_eq!(res_fail.state, Some(DelegationState::Failed));
        assert_eq!(
            res_fail.result_delivery_state,
            Some(DelegationResultDeliveryState::Delivered)
        );
        assert_eq!(res_fail.next_action, None);
        assert_eq!(res_fail.error, None);
        assert_eq!(
            res_fail.summary.as_ref().map(|s| s.text.as_str()),
            Some("child failed cleanly")
        );

        // --- Part D: Panic unwinding releases permit; disconnect guard clears window ---
        let lim_panic = limiter.clone();
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _permit = lim_panic.try_acquire().expect("permit available");
            assert_eq!(lim_panic.in_flight(), 1);
            panic!("simulated task panic");
        }));
        assert!(panic_res.is_err());
        assert_eq!(limiter.in_flight(), 0);

        let guard = ResolveLimiterConnectionGuard::new();
        let guard_lim = guard.limiter();
        {
            let _p = guard_lim.try_acquire().unwrap();
            assert_eq!(guard_lim.in_flight(), 1);
            assert_eq!(guard_lim.window_len(), 1);
        }
        assert_eq!(guard_lim.in_flight(), 0);
        drop(guard);
        assert!(guard_lim.is_closed());
        assert_eq!(guard_lim.window_len(), 0);
        assert!(guard_lim.try_acquire().is_none());
    }

    #[tokio::test]
    async fn resolve_delegation_b2_atomic_toctou_races_fail_closed_without_leak() {
        let h = ProductionHarness::new(1_892_000_000);
        let fp = "c".repeat(64);
        let rk = "rk-b2-toctou-1";
        let dlg_id = "dlg_b2_toctou_0123456789abcd";
        let secret_summary = "sensitive-b2-summary-must-never-leak";
        let new_dlg = NewDelegation {
            id: dlg_id,
            account_id: 1,
            parent_session_id: &h.parent_ses,
            caller_kind: DelegationPrincipalKind::ParentSession,
            caller_id: &h.parent_ses,
            parent_environment_id: Some(&h.env_id),
            request_key: rk,
            fingerprint: &fp,
            target_environment_id: &h.env_id,
            target_instance_id: "opencode-work",
            target_system_account: "alice",
            target_directory: "/work/link",
            target_canonical_directory: "/real/c1",
            target_provider_id: "openai",
            target_model_id: "gpt-5",
            target_variant: "default",
            target_connection_generation: h.generation,
            task_text: "b2 race task",
            references_json: "[]",
            child_request_id: "creq_b2_race_0123456789abcde",
            reserved_child_session_id: "ses_child_b2_0123456789abcde",
        };
        assert!(matches!(
            h.state.store.create_delegation(new_dlg, None, 10).unwrap(),
            StartDelegationResult::Created(_)
        ));
        {
            let conn = h.state.store.conn.lock().unwrap();
            conn.execute(
                "UPDATE delegations SET state = 'succeeded', result_delivery_state = 'delivered',
                 result_event_id = id || ':result', result_delivered_at = 21, terminal_at = 20,
                 result_summary_json = ?1 WHERE id = ?2",
                rusqlite::params![
                    serde_json::to_string(&DelegationResultSummary {
                        text: secret_summary.into(),
                        truncated: false,
                        error_code: None,
                    })
                    .unwrap(),
                    dlg_id
                ],
            )
            .unwrap();
        }

        let make_resolve = |call_id: &str, gen_val: u64| DelegationCall {
            message_type: clowder_protocol::DELEGATION_CALL_TYPE.into(),
            call_id: call_id.to_owned(),
            environment_id: h.env_id.clone(),
            connection_generation: gen_val,
            parent_session_id: h.parent_ses.clone(),
            expected_system_account: "alice".into(),
            action: DelegationCallAction::ResolveDelegation,
            request_key: Some(rk.to_owned()),
            fingerprint: Some(fp.clone()),
            delegation_id: None,
            target: None,
            target_handle: None,
            task_text: None,
            wait_timeout_secs: None,
            references: None,
        };

        let assert_no_leak = |raw: &str| {
            assert!(!raw.contains(dlg_id), "leaked delegation_id: {raw}");
            assert!(!raw.contains(secret_summary), "leaked summary: {raw}");
            assert!(!raw.contains(&fp), "leaked fingerprint: {raw}");
        };

        // --- Race 1: Capability revoke commits BEFORE atomic read tx acquires DB mutex ---
        // Linearization order: Resolve enters handler & acquires permit -> capability revoke
        // commits while paused -> Resolve runs single atomic read tx -> fail-closed `forbidden`.
        {
            let limiter = ResolveConnectionLimiter::new();
            let (entered, release) = limiter.install_pause_hook();
            let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
            let (out_tx, mut out_rx) = resolve_outbound_channel(ctrl_tx.clone());
            let task = tokio::spawn(handle_delegation_call_with_limiter(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                h.generation,
                make_resolve("call_b2_cap_rev_01234567", h.generation),
                ctrl_tx,
                ResolveConnectionContext {
                    limiter: limiter.clone(),
                    outbound: out_tx,
                },
            ));
            tokio::time::timeout(Duration::from_secs(2), entered.notified())
                .await
                .expect("entered pause hook");
            // Commit capability revoke before Resolve enters DB transaction.
            {
                let conn = h.state.store.conn.lock().unwrap();
                conn.execute(
                    "UPDATE accounts SET capabilities = '[\"read_targets\"]' WHERE id = 1",
                    [],
                )
                .unwrap();
            }
            let changes_before = h.state.store.conn.lock().unwrap().total_changes();
            limiter.clear_pause_hook();
            release.notify_one();
            task.await.unwrap();
            assert_eq!(
                h.state.store.conn.lock().unwrap().total_changes(),
                changes_before,
                "Resolve must remain strictly read-only"
            );
            assert_eq!(limiter.in_flight(), 0);
            let Message::Text(raw) = out_rx.try_recv().expect("expected forbidden reply") else {
                panic!("expected text");
            };
            assert_no_leak(raw.as_str());
            let parsed: DelegationResult = serde_json::from_str(raw.as_str()).unwrap();
            assert!(!parsed.ok);
            assert_eq!(parsed.error.as_deref(), Some("forbidden"));
            assert!(parsed.delegation_id.is_none());
            assert!(parsed.summary.is_none());
            assert!(ctrl_rx.try_recv().is_err());

            // Restore capability for subsequent races.
            h.state
                .store
                .conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE accounts SET capabilities = '[\"read_targets\",\"write_sessions\",\"delegation\",\"files\"]' WHERE id = 1",
                    [],
                )
                .unwrap();
        }

        // --- Race 2: Environment identity DB revoke commits BEFORE atomic read tx ---
        {
            let limiter = ResolveConnectionLimiter::new();
            let (entered, release) = limiter.install_pause_hook();
            let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
            let (out_tx, mut out_rx) = resolve_outbound_channel(ctrl_tx.clone());
            let task = tokio::spawn(handle_delegation_call_with_limiter(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                h.generation,
                make_resolve("call_b2_env_db_rev_01234", h.generation),
                ctrl_tx,
                ResolveConnectionContext {
                    limiter: limiter.clone(),
                    outbound: out_tx,
                },
            ));
            tokio::time::timeout(Duration::from_secs(2), entered.notified())
                .await
                .expect("entered pause hook");
            h.state
                .store
                .conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE environment_identities SET status = 'revoked' WHERE environment_id = ?1",
                    rusqlite::params![&h.env_id],
                )
                .unwrap();
            limiter.clear_pause_hook();
            release.notify_one();
            task.await.unwrap();
            assert_eq!(limiter.in_flight(), 0);
            let Message::Text(raw) = out_rx
                .try_recv()
                .expect("expected environment_revoked reply")
            else {
                panic!("expected text");
            };
            assert_no_leak(raw.as_str());
            let parsed: DelegationResult = serde_json::from_str(raw.as_str()).unwrap();
            assert!(!parsed.ok);
            assert_eq!(parsed.error.as_deref(), Some("environment_revoked"));
            assert!(ctrl_rx.try_recv().is_err());

            h.state
                .store
                .conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE environment_identities SET status = 'active' WHERE environment_id = ?1",
                    rusqlite::params![&h.env_id],
                )
                .unwrap();
        }

        // --- Race 3: Revocation / generation invalidation DURING query (after read tx, before send) ---
        // Even though the atomic read tx returned Match, live generation is invalidated before
        // sending -> pre-send fencing MUST silently drop (0 frames sent, 0 leak).
        {
            let limiter = ResolveConnectionLimiter::new();
            let (entered, release) = limiter.install_before_send_hook();
            let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
            let (out_tx, mut out_rx) = resolve_outbound_channel(ctrl_tx.clone());
            let old_gen = h.state.presence.current_generation(&h.env_id).unwrap();
            let task = tokio::spawn(handle_delegation_call_with_limiter(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                old_gen,
                make_resolve("call_b2_during_rev_01234", old_gen),
                ctrl_tx,
                ResolveConnectionContext {
                    limiter: limiter.clone(),
                    outbound: out_tx,
                },
            ));
            tokio::time::timeout(Duration::from_secs(2), entered.notified())
                .await
                .expect("entered before_send hook after Match");
            // Replace live generation (simulating disconnect/revoke/takeover during query).
            let _replacement = h.state.targets.connect(&h.env_id).unwrap();
            assert_ne!(
                h.state.presence.current_generation(&h.env_id),
                Some(old_gen)
            );
            limiter.clear_before_send_hook();
            release.notify_one();
            task.await.unwrap();
            assert_eq!(limiter.in_flight(), 0);
            assert!(
                out_rx.try_recv().is_err() && ctrl_rx.try_recv().is_err(),
                "invalidated generation before send MUST silently drop Match without leaking"
            );
        }

        // --- Race 4: Parent session deleted BEFORE atomic read tx (delegation row still exists) ---
        {
            let live_gen = h.state.presence.current_generation(&h.env_id).unwrap();
            let limiter = ResolveConnectionLimiter::new();
            let (entered, release) = limiter.install_pause_hook();
            let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
            let (out_tx, mut out_rx) = resolve_outbound_channel(ctrl_tx.clone());
            let task = tokio::spawn(handle_delegation_call_with_limiter(
                h.state.clone(),
                h.env_id.clone(),
                "alice".into(),
                live_gen,
                make_resolve("call_b2_ses_del_01234567", live_gen),
                ctrl_tx,
                ResolveConnectionContext {
                    limiter: limiter.clone(),
                    outbound: out_tx,
                },
            ));
            tokio::time::timeout(Duration::from_secs(2), entered.notified())
                .await
                .expect("entered pause hook");
            {
                let conn = h.state.store.conn.lock().unwrap();
                conn.execute(
                    "DELETE FROM chat_sessions WHERE id = ?1",
                    rusqlite::params![&h.parent_ses],
                )
                .unwrap();
                let remaining_sessions: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM chat_sessions WHERE id = ?1",
                        rusqlite::params![&h.parent_ses],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(remaining_sessions, 0);
            }
            let changes_before = h.state.store.conn.lock().unwrap().total_changes();
            limiter.clear_pause_hook();
            release.notify_one();
            task.await.unwrap();
            assert_eq!(
                h.state.store.conn.lock().unwrap().total_changes(),
                changes_before
            );
            assert_eq!(limiter.in_flight(), 0);
            let Message::Text(raw) = out_rx.try_recv().expect("expected not_found reply") else {
                panic!("expected text");
            };
            assert_no_leak(raw.as_str());
            let parsed: DelegationResult = serde_json::from_str(raw.as_str()).unwrap();
            assert!(!parsed.ok);
            assert_eq!(parsed.error.as_deref(), Some("not_found"));
            assert!(parsed.delegation_id.is_none());
            assert!(parsed.summary.is_none());
            assert!(ctrl_rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn resolve_outbound_bounded_queue_enforces_message_and_byte_caps_without_panic() {
        // 1. Message cap (RESOLVE_RESULT_QUEUE_MAX_MESSAGES = 8): 9th overflows, emits exactly
        //    ONE Close(4429, "resolve_queue_full"), and 100 further sends never grow memory or panic.
        {
            let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
            let (tx, rx) = resolve_outbound_channel(ctrl_tx);
            let small_payload = "{\"ok\":true}".to_owned();
            for i in 0..RESOLVE_RESULT_QUEUE_MAX_MESSAGES {
                tx.try_send_text(small_payload.clone())
                    .unwrap_or_else(|e| panic!("msg {i} within cap must succeed: {e:?}"));
            }
            assert_eq!(tx.queued_messages(), RESOLVE_RESULT_QUEUE_MAX_MESSAGES);
            assert_eq!(
                tx.queued_bytes(),
                RESOLVE_RESULT_QUEUE_MAX_MESSAGES * small_payload.len()
            );
            assert!(!tx.is_overflowed());
            assert!(ctrl_rx.try_recv().is_err());

            // 9th overflows -> Err(Full), single Close(4429) on control.
            assert_eq!(
                tx.try_send_text(small_payload.clone()),
                Err(ResolveQueueError::Full)
            );
            assert!(tx.is_overflowed());
            assert!(rx.is_overflowed());
            assert!(tx.is_closed());
            match ctrl_rx.try_recv().expect("expected single close signal") {
                DaemonSocketControl::Close { code, reason } => {
                    assert_eq!(code, RESOLVE_QUEUE_FULL_CLOSE_CODE);
                    assert_eq!(reason, RESOLVE_QUEUE_FULL_CLOSE_REASON);
                }
                _ => panic!("expected Close control message"),
            }

            // 100 more sends after overflow -> all Err(Closed), 0 queue growth, 0 extra control msgs.
            for _ in 0..100 {
                assert_eq!(
                    tx.try_send_text(small_payload.clone()),
                    Err(ResolveQueueError::Closed)
                );
            }
            assert_eq!(tx.queued_messages(), RESOLVE_RESULT_QUEUE_MAX_MESSAGES);
            assert_eq!(
                tx.queued_bytes(),
                RESOLVE_RESULT_QUEUE_MAX_MESSAGES * small_payload.len()
            );
            assert!(
                ctrl_rx.try_recv().is_err(),
                "overflow must emit at most ONE coalesced Close control message"
            );

            // Dropping receiver clears counters cleanly.
            drop(rx);
            assert_eq!(tx.queued_messages(), 0);
            assert_eq!(tx.queued_bytes(), 0);
        }

        // 2. Byte cap (RESOLVE_RESULT_QUEUE_MAX_BYTES = 128 KiB = 4 * 32 KiB):
        //    4 max-size 32 KiB frames succeed; 5th (even tiny) hits byte cap and closes 4429.
        {
            let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
            let (tx, mut rx) = resolve_outbound_channel(ctrl_tx);
            let max_frame = "x".repeat(MAX_DELEGATION_RESULT_FRAME_BYTES);
            for i in 0..4 {
                tx.try_send_text(max_frame.clone())
                    .unwrap_or_else(|e| panic!("max frame {i} within 128 KiB cap: {e:?}"));
            }
            assert_eq!(tx.queued_messages(), 4);
            assert_eq!(tx.queued_bytes(), RESOLVE_RESULT_QUEUE_MAX_BYTES);

            // 5th frame (1 byte) exceeds byte cap -> Err(Full) + Close(4429).
            assert_eq!(
                tx.try_send_text("!".to_owned()),
                Err(ResolveQueueError::Full)
            );
            assert_eq!(tx.queued_messages(), 4);
            assert_eq!(tx.queued_bytes(), RESOLVE_RESULT_QUEUE_MAX_BYTES);
            match ctrl_rx.try_recv().expect("expected Close(4429)") {
                DaemonSocketControl::Close { code, reason } => {
                    assert_eq!(code, RESOLVE_QUEUE_FULL_CLOSE_CODE);
                    assert_eq!(reason, RESOLVE_QUEUE_FULL_CLOSE_REASON);
                }
                _ => panic!("expected Close"),
            }
            assert!(ctrl_rx.try_recv().is_err());

            // Draining updates both counts accurately.
            let _ = rx.try_recv().unwrap();
            assert_eq!(tx.queued_messages(), 3);
            assert_eq!(tx.queued_bytes(), 3 * MAX_DELEGATION_RESULT_FRAME_BYTES);
        }

        // 3. Normal disconnect (receiver dropped without overflow) -> clean Err(Closed), 0 Close sent.
        {
            let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
            let (tx, rx) = resolve_outbound_channel(ctrl_tx);
            tx.try_send_text("hello".to_owned()).unwrap();
            assert_eq!(tx.queued_messages(), 1);
            assert_eq!(tx.queued_bytes(), 5);
            drop(rx);
            assert!(tx.is_closed());
            assert_eq!(tx.queued_messages(), 0);
            assert_eq!(tx.queued_bytes(), 0);
            assert_eq!(
                tx.try_send_text("after-drop".to_owned()),
                Err(ResolveQueueError::Closed)
            );
            assert!(ctrl_rx.try_recv().is_err());
        }
    }
    #[tokio::test]
    async fn concurrency_limit_returns_429_and_preserves_confirmed_instance_capabilities() {
        let h = ProductionHarness::new(1_900_000_000);
        h.state.targets.set_instance_capabilities(
            &h.env_id,
            h.generation,
            "opencode-work",
            vec!["permission".to_owned()],
            true,
            None,
        );
        {
            let mut cfg = h.target_cfg.lock().unwrap();
            cfg.reply_mode = ProdCheckReplyMode::Failed("concurrency_limit_exceeded");
        }
        let (status, headers, body) = h.http_resolve(&h.parent_ses, "/work/link", None).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            headers
                .get("retry-after")
                .and_then(|value| value.to_str().ok()),
            Some("1")
        );
        assert_eq!(body["error"], "limit_exceeded");
        let view =
            h.state
                .targets
                .target_capabilities_view(&h.env_id, h.generation, "opencode-work");
        assert_eq!(view.interactions, vec!["permission".to_owned()]);
        assert!(view.supports_interrupt);
        assert_eq!(view.interrupt_capability, "supported");
    }
}
