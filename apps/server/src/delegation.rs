//! Server-side delegation HTTP routes, WSS `delegation_call`/event/sync handlers,
//! dual-branch validation (Branch A WSS / Branch B HTTP), R1–R4 reference
//! verification & projection, and fail-closed capability gating (S5 #100).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::Message;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use clowder_protocol::{
    CHAT_STOP_TYPE, CHAT_SUBMIT_TYPE, ChatReference, ChatStop, ChatSubmit,
    DEFAULT_SYNC_WAIT_TIMEOUT_SECS, DELEGATION_EVENT_ACK_TYPE, DELEGATION_EVENTS_DEFAULT_LIMIT,
    DELEGATION_EVENTS_MAX_LIMIT, DELEGATION_RESULT_TYPE, DELEGATION_SUBMIT_TYPE,
    DELEGATION_SYNC_REQUEST_TYPE, DelegationCall, DelegationCallAction, DelegationCancel,
    DelegationCancelAck, DelegationCancelScope, DelegationChatReferenceWire, DelegationEventAck,
    DelegationEventFrame, DelegationFingerprintParams, DelegationPrincipalKind, DelegationResult,
    DelegationResultDeliveryState, DelegationResultSummary, DelegationState, DelegationSubmit,
    DelegationSyncBatch, DelegationSyncCursor, DelegationSyncDone, DelegationSyncRequest,
    DelegationSyncState, DelegationTargetSpec, DelegationTargetStatus, DelegationTargetSummary,
    FileSessionBinding, MAX_DELEGATION_DIRECTORY_BYTES, MAX_DELEGATION_HTTP_BODY_BYTES,
    MAX_DELEGATION_LIST_TARGETS, MAX_DELEGATION_RESULT_FRAME_BYTES, MAX_DELEGATION_SYNC_CURSORS,
    MAX_DELEGATION_TASK_TEXT_BYTES, MAX_QUEUED_SUPPLEMENT_TEXT_BYTES, MAX_SYNC_WAIT_TIMEOUT_SECS,
    canonical_delegation_references, compact_delegation_result_error,
    compute_delegation_fingerprint, is_valid_delegation_id, is_valid_delegation_task_text,
    is_valid_request_key, parse_chat_references_json, validate_delegation_call,
    validate_delegation_cancel_ack, validate_delegation_event_frame, validate_delegation_result,
    validate_delegation_sync_done, validate_delegation_target_spec,
};
use serde::Deserialize;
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
    DelegationRecord, EnqueueSupplementError, EnqueueSupplementParams, NewDelegation,
    StartDelegationResult, map_chat_ack_error_to_delegation_code,
};
use crate::server::{
    AppState, AuthContext, AuthMethod, ChatAttemptTracker, ChatReferenceHttp, DaemonSocketControl,
    broadcast_chat_record, classify_chat_error, error_response, has_files_scope,
    require_browser_mutation, valid_canonical_directory, validate_instance_list,
    validate_model_catalog,
};
use crate::targets::{TargetError, classify_target_error};
use crate::token::Capability;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateDelegationHttpRequest {
    parent_session_id: String,
    target: DelegationTargetSpec,
    task_text: String,
    #[serde(default)]
    wait_timeout_secs: u64,
    #[serde(default)]
    references: Vec<ChatReferenceHttp>,
}

fn new_delegation_id() -> String {
    format!("dlg_{}", &auth::generate_token()[..24])
}

fn new_child_request_id() -> String {
    format!("creq_{}", &auth::generate_token()[..24])
}

fn new_reserved_child_session_id() -> String {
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

        let result = state
            .targets
            .submit_chat(
                &claimed.delegation.target_environment_id,
                claimed.live_generation,
                &claimed.delegation.target_system_account,
                submit,
            )
            .await;
        let settle_now = auth::now_unix_secs();

        let settled = match result {
            Ok((_generation, ack)) if ack.ok => {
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
            Ok((_generation, ack)) => {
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
                    let res = state.store.settle_dispatching_supplement_failed(
                        &claimed.queue_id,
                        &claimed.materialized_request_id,
                        claimed.delegation.account_id,
                        &claimed.attempt_id,
                        chat_code,
                        dlg_code,
                        settle_now,
                    );
                    if matches!(res, Ok(true))
                        && matches!(
                            chat_code,
                            "session_mapping_missing" | "session_binding_changed"
                        )
                    {
                        let _ = state.store.mark_session_continuation_unavailable(
                            &claimed.child_session_id,
                            chat_code,
                            settle_now,
                        );
                    }
                    res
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

pub(crate) async fn cancel_delegation_http(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(delegation_id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    // 1. Browser CSRF & same-origin strictly before Idempotency-Key and JSON parsing.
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

    if !dispatch_plan.is_empty() {
        let mut join_set = tokio::task::JoinSet::new();
        for (idx, item) in dispatch_plan.into_iter().enumerate() {
            let targets = Arc::clone(&state.targets);
            let op_cancel_id = created_detail.cancel_id.clone();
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
                        let input = match targets
                            .stop_chat(connection_generation, &expected_system_account, stop)
                            .await
                        {
                            Ok(ack) => CancelTargetSettlementInput::ChatStopAck(ack.outcome),
                            Err(err) => CancelTargetSettlementInput::ChatStopTransportError(
                                map_target_error_to_cancel_transport(err),
                            ),
                        };
                        (idx, target_dlg_id, input)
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
                            Err(err) => {
                                CancelTargetSettlementInput::DelegationCancelTransportError(
                                    map_target_error_to_cancel_transport(err),
                                )
                            }
                        };
                        (idx, target_dlg_id, input)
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
                        cancel_id = %created_detail.cancel_id,
                        "cancel dispatch task aborted unexpectedly"
                    );
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
                }
            }
        }
        // Settle in deterministic plan order; each target runs in its own atomic
        // IMMEDIATE transaction. Any write failure returns 500 (never stale Stage-2 snapshot).
        results.sort_by_key(|(idx, _, _)| *idx);
        for (_, target_dlg_id, input) in results {
            match state.store.settle_cancel_operation_target(
                &created_detail.cancel_id,
                &target_dlg_id,
                input,
                auth::now_unix_secs(),
            ) {
                Ok(settled) => {
                    if let Some((account_id, chat_event)) = settled.stop_failed_event {
                        broadcast_chat_record(&state, account_id, chat_event);
                    }
                }
                Err(_) => {
                    tracing::error!(
                        cancel_id = %created_detail.cancel_id,
                        delegation_id = %target_dlg_id,
                        "cancel target settlement persistence failed"
                    );
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
                }
            }
        }
    }

    let _ = state
        .delegation_updates
        .send(created_detail.target_delegation_id.clone());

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
    match state.store.takeover_delegation(
        &delegation_id,
        context.account_id,
        ControllerIdentity {
            kind,
            id: &controller_id,
        },
        payload.expected_controller_epoch,
        token_id,
        auth::now_unix_secs(),
    ) {
        Ok(outcome) => (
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
            .into_response(),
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

struct TargetProbeOutcome {
    canonical_directory: String,
    generation: u64,
}

enum DelegationProbeError {
    NotFound,
    EnvironmentRevoked,
    EnvironmentOffline,
    ExecutionAccountMismatch,
    EnvironmentMismatch,
    TargetUnavailable,
    CapabilityUnsupported,
    GenerationMismatch,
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
            Self::CapabilityUnsupported => {
                error_response(StatusCode::UNPROCESSABLE_ENTITY, "capability_unsupported")
            }
            Self::GenerationMismatch => error_response(StatusCode::CONFLICT, "generation_mismatch"),
            Self::Internal => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::EnvironmentRevoked => "environment_revoked",
            Self::EnvironmentOffline => "environment_offline",
            Self::ExecutionAccountMismatch => "execution_account_mismatch",
            Self::EnvironmentMismatch => "environment_mismatch",
            Self::TargetUnavailable => "target_unavailable",
            Self::CapabilityUnsupported => "capability_unsupported",
            Self::GenerationMismatch => "generation_mismatch",
            Self::Internal => "internal_error",
        }
    }
}

/// Online target probe for delegation creation (shared by Branch A and Branch B).
/// Verifies owner, active identity, `system_account`, online generation, refreshes
/// Server capability cache via `check_directory`, and enforces fail-closed
/// `TargetBroker::supports_delegation`.
async fn probe_delegation_target(
    state: &AppState,
    account_id: i64,
    target: &DelegationTargetSpec,
) -> Result<TargetProbeOutcome, DelegationProbeError> {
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
    let (generation, response, capabilities_rejected) = match state
        .targets
        .check_directory(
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
            return Err(DelegationProbeError::GenerationMismatch);
        }
        Err(TargetError::Unavailable) => {
            return Err(DelegationProbeError::EnvironmentOffline);
        }
        Err(_) => {
            state.targets.clear_instance_capabilities(
                &record.id,
                live_generation,
                &target.instance_id,
            );
            return Err(DelegationProbeError::TargetUnavailable);
        }
    };
    if state.presence.current_generation(&record.id) != Some(generation) {
        state
            .targets
            .clear_instance_capabilities(&record.id, generation, &target.instance_id);
        return Err(DelegationProbeError::GenerationMismatch);
    }
    if !response.ok {
        let code = classify_target_error(response.error.as_deref());
        if code != "invalid_directory" {
            state
                .targets
                .clear_instance_capabilities(&record.id, generation, &target.instance_id);
        }
        return match code {
            "execution_account_mismatch" => Err(DelegationProbeError::ExecutionAccountMismatch),
            "environment_mismatch" => Err(DelegationProbeError::EnvironmentMismatch),
            _ => Err(DelegationProbeError::TargetUnavailable),
        };
    }
    let Some(canonical_directory) = response
        .canonical_directory
        .clone()
        .filter(|value| valid_canonical_directory(value))
    else {
        state
            .targets
            .clear_instance_capabilities(&record.id, generation, &target.instance_id);
        return Err(DelegationProbeError::TargetUnavailable);
    };
    if validate_model_catalog(&response).is_err() {
        state
            .targets
            .clear_instance_capabilities(&record.id, generation, &target.instance_id);
        return Err(DelegationProbeError::TargetUnavailable);
    }
    if capabilities_rejected {
        state.targets.set_instance_capabilities_blocked(
            &record.id,
            generation,
            &target.instance_id,
        );
        return Err(DelegationProbeError::CapabilityUnsupported);
    }
    state.targets.set_instance_capabilities(
        &record.id,
        generation,
        &target.instance_id,
        response.interactions.clone(),
        response.supports_interrupt,
        response.capabilities.clone(),
    );
    state.targets.set_delegation_capability(
        &record.id,
        generation,
        &target.instance_id,
        response.supports_delegation,
    );
    if !state
        .targets
        .supports_delegation(&record.id, generation, &target.instance_id)
    {
        return Err(DelegationProbeError::CapabilityUnsupported);
    }
    Ok(TargetProbeOutcome {
        canonical_directory,
        generation,
    })
}

/// Dispatch `delegation_submit` for a newly created `submitting` delegation,
/// settle ACK / failure / uncertain without ever replaying, and optionally wait
/// for terminal completion up to `wait_timeout_secs`.
async fn dispatch_and_maybe_wait(
    state: &AppState,
    delegation: DelegationRecord,
    wait_timeout_secs: u64,
) -> (DelegationRecord, bool) {
    let references: Vec<DelegationChatReferenceWire> =
        parse_chat_references_json(&delegation.references_json)
            .unwrap_or_default()
            .into_iter()
            .map(DelegationChatReferenceWire::from)
            .collect();
    let submit = DelegationSubmit {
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
    let mut current = match state.targets.send_delegation_submit(submit).await {
        Ok(ack) if ack.ok => {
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
            match state.store.confirm_delegation_child_session(
                &delegation.id,
                &delegation.child_request_id,
                &delegation.reserved_child_session_id,
                delegation.target_connection_generation,
                now,
            ) {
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
        Ok(ack) => {
            let err_code = ack.error.as_deref().unwrap_or("target_unavailable");
            let updated = state
                .store
                .fail_delegation_submit(
                    &delegation.id,
                    &delegation.child_request_id,
                    delegation.target_connection_generation,
                    err_code,
                    now,
                )
                .unwrap_or(delegation);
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
    let (caller_kind, caller_id, bearer_token_id) = controller_from_auth_context(&context);
    if let Err(error) = state.store.check_session_controller_access(
        &parent_session.id,
        context.account_id,
        Some(crate::delegation_db::ControllerExpectation {
            identity: ControllerIdentity {
                kind: caller_kind,
                id: &caller_id,
            },
            expected_epoch: expected_controller_epoch,
            bearer_token_id,
        }),
        auth::now_unix_secs(),
    ) {
        return delegation_db_error_response(error);
    }

    // 8. R4 Idempotency pre-check BEFORE online parent verification or target probe:
    // recheck Bearer Files scope first, then compare R1 generation-free fingerprint,
    // and return persisted delegation without re-reading parent online.
    let now = auth::now_unix_secs();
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
            let Ok(computed_fp) = compute_delegation_fingerprint(DelegationFingerprintParams {
                parent_session_id: &payload.parent_session_id,
                target_environment_id: &payload.target.environment_id,
                target_instance_id: &payload.target.instance_id,
                target_system_account: &payload.target.system_account,
                target_directory: &payload.target.directory,
                target_canonical_directory: &existing.target_canonical_directory,
                target_provider_id: &payload.target.provider_id,
                target_model_id: &payload.target.model_id,
                target_variant: &payload.target.variant,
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

    // 9. Parent persistent environment ownership & status (NB-04: empty refs allow offline parent).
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

    // 10. Online target probe + fail-closed supports_delegation gate.
    let probe = match probe_delegation_target(&state, context.account_id, &payload.target).await {
        Ok(outcome) => outcome,
        Err(err) => return err.http_response(),
    };

    // 11. Compute R1 canonical fingerprint and persist atomically under generation_gate -> IMMEDIATE tx.
    let Ok(fingerprint) = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: &payload.parent_session_id,
        target_environment_id: &payload.target.environment_id,
        target_instance_id: &payload.target.instance_id,
        target_system_account: &payload.target.system_account,
        target_directory: &payload.target.directory,
        target_canonical_directory: &probe.canonical_directory,
        target_provider_id: &payload.target.provider_id,
        target_model_id: &payload.target.model_id,
        target_variant: &payload.target.variant,
        task_text: &payload.task_text,
        references: &canonical_refs,
    }) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };

    let delegation_id = new_delegation_id();
    let child_request_id = new_child_request_id();
    let reserved_child_session_id = new_reserved_child_session_id();
    let create_now = auth::now_unix_secs();

    let created_result = state.targets.with_generation_gate(|| {
        if state
            .presence
            .current_generation(&payload.target.environment_id)
            != Some(probe.generation)
        {
            return Err(DelegationDbError::GenerationMismatch);
        }
        if !state.targets.supports_delegation_locked(
            &payload.target.environment_id,
            probe.generation,
            &payload.target.instance_id,
        ) {
            return Err(DelegationDbError::InvalidStateTransition);
        }
        state.store.create_delegation_with_controller(
            NewDelegation {
                id: &delegation_id,
                account_id: context.account_id,
                parent_session_id: &payload.parent_session_id,
                caller_kind,
                caller_id: &caller_id,
                parent_environment_id: None,
                request_key: &request_key,
                fingerprint: &fingerprint,
                target_environment_id: &payload.target.environment_id,
                target_instance_id: &payload.target.instance_id,
                target_system_account: &payload.target.system_account,
                target_directory: &payload.target.directory,
                target_canonical_directory: &probe.canonical_directory,
                target_provider_id: &payload.target.provider_id,
                target_model_id: &payload.target.model_id,
                target_variant: &payload.target.variant,
                task_text: &payload.task_text,
                references_json: &references_json,
                child_request_id: &child_request_id,
                reserved_child_session_id: &reserved_child_session_id,
                target_connection_generation: probe.generation,
            },
            expected_controller_epoch,
            bearer_token_id,
            create_now,
        )
    });

    let created = match created_result {
        Ok(StartDelegationResult::Created(record)) => record,
        Ok(StartDelegationResult::IdempotencyHit(existing)) => {
            return delegation_detail_response(&existing, has_files_scope(&context));
        }
        Err(DelegationDbError::InvalidStateTransition) => {
            return error_response(StatusCode::UNPROCESSABLE_ENTITY, "capability_unsupported");
        }
        Err(err) => return delegation_db_error_response(err),
    };

    let (final_record, _timed_out) =
        dispatch_and_maybe_wait(&state, created, payload.wait_timeout_secs).await;
    delegation_detail_response(&final_record, has_files_scope(&context))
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
                    let payload: Value =
                        serde_json::from_str(&event.payload_json).unwrap_or(Value::Null);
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
    if state.presence.current_generation(environment_id) != Some(generation) {
        return;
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
    if let Ok(serialized) = serde_json::to_string(&to_send) {
        if serialized.len() > MAX_DELEGATION_RESULT_FRAME_BYTES {
            let fallback = compact_delegation_result_error(
                to_send.call_id,
                to_send.environment_id,
                to_send.connection_generation,
                to_send.parent_session_id,
                "frame_too_large",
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

/// Branch A: Parent Daemon WSS `delegation_call` handler.
pub(crate) async fn handle_delegation_call(
    state: AppState,
    conn_environment_id: String,
    conn_system_account: String,
    conn_generation: u64,
    call: DelegationCall,
    control: mpsc::UnboundedSender<DaemonSocketControl>,
) {
    // 1. Dual-end generation & identity fencing.
    if call.connection_generation != conn_generation {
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
        send_bounded_delegation_result(
            &state,
            &control,
            &conn_environment_id,
            conn_generation,
            frame,
        );
    };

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

    // 2. Owner account & parent_session binding to current parent WSS environment.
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
        DelegationCallAction::DelegateTask => {
            let (Some(request_key), Some(target), Some(task_text)) = (
                call.request_key.as_deref(),
                call.target.as_ref(),
                call.task_text.as_deref(),
            ) else {
                reply_err("invalid_request");
                return;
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

            if let Err(error) = state.store.check_nested_wss_parent_delegation(
                &call.parent_session_id,
                account_id,
                &conn_environment_id,
            ) {
                reply_err(delegation_db_error_code(&error));
                return;
            }

            // Idempotency pre-check BEFORE online reference verify or target probe.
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
                let Ok(fp) = compute_delegation_fingerprint(DelegationFingerprintParams {
                    parent_session_id: &call.parent_session_id,
                    target_environment_id: &target.environment_id,
                    target_instance_id: &target.instance_id,
                    target_system_account: &target.system_account,
                    target_directory: &target.directory,
                    target_canonical_directory: &existing.target_canonical_directory,
                    target_provider_id: &target.provider_id,
                    target_model_id: &target.model_id,
                    target_variant: &target.variant,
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

            // R4: Non-empty references verify online against parent WSS generation.
            if !canonical_refs.is_empty() {
                let synth_context = AuthContext {
                    account_id,
                    username: username.clone(),
                    method: AuthMethod::Browser(crate::server::BrowserAuth {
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

            let probe = match probe_delegation_target(&state, account_id, target).await {
                Ok(outcome) => outcome,
                Err(err) => {
                    reply_err(err.code());
                    return;
                }
            };
            let Ok(fingerprint) = compute_delegation_fingerprint(DelegationFingerprintParams {
                parent_session_id: &call.parent_session_id,
                target_environment_id: &target.environment_id,
                target_instance_id: &target.instance_id,
                target_system_account: &target.system_account,
                target_directory: &target.directory,
                target_canonical_directory: &probe.canonical_directory,
                target_provider_id: &target.provider_id,
                target_model_id: &target.model_id,
                target_variant: &target.variant,
                task_text,
                references: &canonical_refs,
            }) else {
                reply_err("invalid_request");
                return;
            };

            let delegation_id = new_delegation_id();
            let child_request_id = new_child_request_id();
            let reserved_child_session_id = new_reserved_child_session_id();
            let create_now = auth::now_unix_secs();

            let created = state.targets.with_generation_gate(|| {
                if state.presence.current_generation(&target.environment_id)
                    != Some(probe.generation)
                {
                    return Err(DelegationDbError::GenerationMismatch);
                }
                if !state.targets.supports_delegation_locked(
                    &target.environment_id,
                    probe.generation,
                    &target.instance_id,
                ) {
                    return Err(DelegationDbError::InvalidStateTransition);
                }
                state.store.create_delegation_with_controller(
                    NewDelegation {
                        id: &delegation_id,
                        account_id,
                        parent_session_id: &call.parent_session_id,
                        caller_kind: DelegationPrincipalKind::ParentSession,
                        caller_id: &call.parent_session_id,
                        parent_environment_id: Some(&conn_environment_id),
                        request_key,
                        fingerprint: &fingerprint,
                        target_environment_id: &target.environment_id,
                        target_instance_id: &target.instance_id,
                        target_system_account: &target.system_account,
                        target_directory: &target.directory,
                        target_canonical_directory: &probe.canonical_directory,
                        target_provider_id: &target.provider_id,
                        target_model_id: &target.model_id,
                        target_variant: &target.variant,
                        task_text,
                        references_json: &references_json,
                        child_request_id: &child_request_id,
                        reserved_child_session_id: &reserved_child_session_id,
                        target_connection_generation: probe.generation,
                    },
                    None,
                    None,
                    create_now,
                )
            });

            let record = match created {
                Ok(StartDelegationResult::Created(record)) => {
                    let (final_rec, timed_out) =
                        dispatch_and_maybe_wait(&state, record, wait_timeout_secs).await;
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
                Ok(StartDelegationResult::IdempotencyHit(existing)) => existing,
                Err(DelegationDbError::InvalidStateTransition) => {
                    reply_err("capability_unsupported");
                    return;
                }
                Err(err) => {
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
        match state
            .targets
            .request_instances(&env.id, &env.system_account)
            .await
        {
            Ok((generation, response)) if response.ok => {
                if let Ok(instances) = validate_instance_list(&response, &env.system_account) {
                    for instance in instances {
                        if results.len() >= MAX_DELEGATION_LIST_TARGETS {
                            return Err("limit_exceeded");
                        }
                        state.targets.set_instance_tool(
                            &env.id,
                            generation,
                            &instance.id,
                            &instance.tool,
                        );
                        let declared_delegation =
                            instance.status == "available" && instance.supports_delegation;
                        state.targets.set_delegation_capability(
                            &env.id,
                            generation,
                            &instance.id,
                            declared_delegation,
                        );
                        let (status, supports_delegation) = match instance.status.as_str() {
                            "available" => (
                                DelegationTargetStatus::Online,
                                state.targets.supports_delegation(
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
/// Only the exact current-round expected set with `needs_verification` is
/// accepted once; `done(synced)` and any extra/missing delegation are rejected.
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
                state.store.apply_delegation_sync_done(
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
            for (instance_id, supports_delegation) in updates {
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
                "delegation sync round converged conservatively"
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
