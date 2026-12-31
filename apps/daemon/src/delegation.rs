//! Target Daemon delegation service (#104).
//!
//! It consumes structurally validated `delegation_submit` frames, performs the
//! second-stage binding/capability checks, drives the child-only `ChatService`
//! seam, maps adapter events onto negotiated Daemon delegation event variants,
//! owns a bounded per-connection outbox with exact single-row acknowledgement
//! cleanup, implements conservative bounded sync recovery, and drops all
//! unconfirmed outbox rows on disconnect. Only native terminal receipts
//! can outlive a connection, without replaying prompts or progress.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clowder_protocol::{
    ChatReference, DAEMON_WS_MAX_MESSAGE_BYTES, DELEGATION_CANCEL_ACK_TYPE, DELEGATION_CANCEL_TYPE,
    DELEGATION_EVENT_ACK_TYPE, DELEGATION_EVENT_TYPE, DELEGATION_SUBMIT_ACK_TYPE,
    DELEGATION_SUBMIT_TYPE, DELEGATION_SYNC_DONE_TYPE, DELEGATION_SYNC_REQUEST_TYPE,
    DelegationCancel, DelegationCancelAck, DelegationCancelAckOutcome, DelegationDaemonStatus,
    DelegationEventAck, DelegationEventData, DelegationEventFrame, DelegationReceipt,
    DelegationResultSummary, DelegationSubmit, DelegationSubmitAck, DelegationSyncCursor,
    DelegationSyncDone, DelegationSyncRequest, DelegationSyncState, DelegationSyncStatus,
    DelegationTerminalState, DelegationVerificationReason, MAX_ACTIVE_CHILDREN_PER_PARENT,
    MAX_DELEGATION_EVENT_PAYLOAD_BYTES, MAX_DELEGATION_EVENTS_PER_DELEGATION,
    MAX_DELEGATION_PROGRESS_SUMMARY_BYTES, MAX_DELEGATION_RESULT_SUMMARY_BYTES,
    MAX_DELEGATION_SYNC_CURSORS, StrictValue, canonical_delegation_references,
    is_valid_delegation_error_code, validate_delegation_cancel, validate_delegation_cancel_ack,
    validate_delegation_event_ack, validate_delegation_event_data, validate_delegation_event_frame,
    validate_delegation_result_summary, validate_delegation_submit, validate_delegation_submit_ack,
    validate_delegation_sync_done, validate_delegation_sync_request,
};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

use crate::chat::{
    ChatError, ChatService, ChildChatSubmit, DelegationChildPreparation, DelegationChildTurn,
    DelegationChildWrite, DelegationEventCallback, DelegationSyncMapping,
};
use crate::opencode::{AdapterEvent, TurnResult, TurnStatus};

/// Per-child worst-case outbox byte budget computed only from frozen protocol
/// constants (never a hand-written literal).
pub const MAX_DELEGATION_CHILD_OUTBOX_BYTES: usize = MAX_DELEGATION_EVENTS_PER_DELEGATION
    * MAX_DELEGATION_EVENT_PAYLOAD_BYTES
    + MAX_DELEGATION_RESULT_SUMMARY_BYTES
    + MAX_DELEGATION_PROGRESS_SUMMARY_BYTES;

/// Per-WSS-connection worst-case outbox budget: four active children maximum.
pub const MAX_DELEGATION_CONNECTION_OUTBOX_BYTES: usize =
    MAX_ACTIVE_CHILDREN_PER_PARENT * MAX_DELEGATION_CHILD_OUTBOX_BYTES;

const DEFAULT_REPLAY_WINDOW: usize = 64;

/// First-stage strict decode result for one inbound WSS text frame. Any
/// malformed/unknown/oversized/invalid delegation frame collapses to `Ignore`
/// so the connection stays alive with zero ACK or side effects.
#[derive(Debug, Clone)]
pub enum DelegationInbound {
    Submit(DelegationSubmit),
    Cancel(DelegationCancel),
    EventAck(DelegationEventAck),
    SyncRequest(DelegationSyncRequest),
    Ignore,
}

pub fn parse_delegation_inbound_text(text: &str) -> DelegationInbound {
    serde_json::from_str(text)
        .map(parse_delegation_inbound)
        .unwrap_or(DelegationInbound::Ignore)
}

/// Dispatch only a frame that passed the connection-wide duplicate key check.
pub fn parse_delegation_inbound(value: StrictValue) -> DelegationInbound {
    let value = value.into_inner();
    let Some(frame_type) = value.get("type").and_then(serde_json::Value::as_str) else {
        return DelegationInbound::Ignore;
    };
    match frame_type {
        DELEGATION_CANCEL_TYPE => match serde_json::from_value::<DelegationCancel>(value) {
            Ok(cancel) if validate_delegation_cancel(&cancel).is_ok() => {
                DelegationInbound::Cancel(cancel)
            }
            _ => DelegationInbound::Ignore,
        },
        DELEGATION_SUBMIT_TYPE => match serde_json::from_value::<DelegationSubmit>(value) {
            Ok(submit) if validate_delegation_submit(&submit).is_ok() => {
                DelegationInbound::Submit(submit)
            }
            _ => DelegationInbound::Ignore,
        },
        DELEGATION_EVENT_ACK_TYPE => match serde_json::from_value::<DelegationEventAck>(value) {
            Ok(ack) if validate_delegation_event_ack(&ack) => DelegationInbound::EventAck(ack),
            _ => DelegationInbound::Ignore,
        },
        DELEGATION_SYNC_REQUEST_TYPE => {
            match serde_json::from_value::<DelegationSyncRequest>(value) {
                Ok(request) if validate_delegation_sync_request(&request) => {
                    DelegationInbound::SyncRequest(request)
                }
                _ => DelegationInbound::Ignore,
            }
        }
        _ => DelegationInbound::Ignore,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SubmitFingerprint {
    /// SHA-256 over the length-framed canonical fields of the submit (including
    /// raw task text and canonical references JSON). Keeping only the digest
    /// bounds per-child replay memory while preserving full comparison
    /// strength: any payload/binding difference changes the digest.
    digest: [u8; 32],
    /// Bounded protocol identifiers used to build event frames for replay.
    delegation_id: String,
    child_session_id: String,
}

impl SubmitFingerprint {
    fn new(submit: &DelegationSubmit, references_json: &str) -> Self {
        Self {
            digest: Self::digest(submit, references_json),
            delegation_id: submit.delegation_id.clone(),
            child_session_id: submit.child_session_id.clone(),
        }
    }

    fn digest(submit: &DelegationSubmit, references_json: &str) -> [u8; 32] {
        use sha2::{Digest, Sha256};

        fn field(hasher: &mut Sha256, bytes: &[u8]) {
            hasher.update((bytes.len() as u64).to_be_bytes());
            hasher.update(bytes);
        }
        let mut hasher = Sha256::new();
        hasher.update(b"clowder-delegation-submit-fingerprint-v1\0");
        field(&mut hasher, submit.delegation_id.as_bytes());
        field(&mut hasher, submit.child_request_id.as_bytes());
        field(&mut hasher, submit.child_session_id.as_bytes());
        field(&mut hasher, submit.parent_session_id.as_bytes());
        field(&mut hasher, submit.environment_id.as_bytes());
        field(&mut hasher, submit.instance_id.as_bytes());
        field(&mut hasher, submit.directory.as_bytes());
        field(&mut hasher, submit.expected_system_account.as_bytes());
        hasher.update(submit.connection_generation.to_be_bytes());
        hasher.update([
            u8::from(submit.allow_create_session),
            u8::from(submit.manual_interactions),
        ]);
        field(&mut hasher, submit.provider_id.as_bytes());
        field(&mut hasher, submit.model_id.as_bytes());
        field(&mut hasher, submit.variant.as_bytes());
        field(&mut hasher, submit.task_text.as_bytes());
        field(&mut hasher, references_json.as_bytes());
        hasher.finalize().into()
    }
}

#[derive(Debug, Clone)]
struct ChildState {
    fingerprint: SubmitFingerprint,
    ack: DelegationSubmitAck,
    terminal: bool,
    terminal_claimed: bool,
    terminal_state: Option<DelegationTerminalState>,
    next_seq: u64,
    outbox_bytes: usize,
    text_progress_sent: bool,
    cancel_requested: bool,
}

#[derive(Debug, Clone)]
struct OutboxRow {
    environment_id: String,
    connection_generation: u64,
    delegation_id: String,
    child_request_id: String,
    child_session_id: String,
    event_id: String,
    daemon_seq: u64,
    payload_bytes: usize,
}

/// Redacted snapshot of one pending outbox row for local diagnostics/tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationOutboxRowSnapshot {
    pub environment_id: String,
    pub connection_generation: u64,
    pub delegation_id: String,
    pub child_request_id: String,
    pub child_session_id: String,
    pub event_id: String,
    pub daemon_seq: u64,
    pub payload_bytes: usize,
}

/// Memory-only terminal evidence shared by reconnects. A single weak timer
/// evicts expired content even when nobody asks for it, without keeping the
/// owning service or a copy of a sensitive answer alive.
pub struct ReceiptCache<T, const LIMIT: usize>(Mutex<VecDeque<(tokio::time::Instant, T)>>);

impl<T, const LIMIT: usize> Default for ReceiptCache<T, LIMIT> {
    fn default() -> Self {
        const { assert!(LIMIT > 0) };
        Self(Mutex::default())
    }
}

impl<T: Send + 'static, const LIMIT: usize> ReceiptCache<T, LIMIT> {
    pub fn insert(self: &Arc<Self>, receipt: T) {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if entries.is_empty() {
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                while let Some(expiry) = weak.upgrade().and_then(|cache| cache.next_expiry()) {
                    tokio::time::sleep_until(expiry).await;
                }
            });
        }
        if entries.len() == LIMIT {
            entries.pop_front();
        }
        entries.push_back((
            tokio::time::Instant::now() + Duration::from_secs(600),
            receipt,
        ));
    }

    fn next_expiry(&self) -> Option<tokio::time::Instant> {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = tokio::time::Instant::now();
        entries.retain(|(expiry, _)| *expiry > now);
        entries.front().map(|(expiry, _)| *expiry)
    }

    pub fn find<R>(&self, select: impl Fn(&T) -> Option<R>) -> Option<R> {
        let entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = tokio::time::Instant::now();
        entries
            .iter()
            .rev()
            .filter(|(expiry, _)| *expiry > now)
            .find_map(|(_, value)| select(value))
    }
}

pub(crate) type Receipts = Arc<ReceiptCache<ChildReceipt, 32>>;

pub(crate) struct ChildReceipt {
    generation: u64,
    delegation_id: String,
    terminal: DelegationReceipt,
}

impl ReceiptCache<ChildReceipt, 32> {
    fn record(
        self: &Arc<Self>,
        submit: &DelegationSubmit,
        state: DelegationTerminalState,
        summary: Option<DelegationResultSummary>,
    ) {
        self.insert(ChildReceipt {
            generation: submit.connection_generation,
            delegation_id: submit.delegation_id.clone(),
            terminal: DelegationReceipt {
                child_request_id: submit.child_request_id.clone(),
                child_session_id: submit.child_session_id.clone(),
                parent_session_id: submit.parent_session_id.clone(),
                instance_id: submit.instance_id.clone(),
                state,
                summary,
            },
        });
    }

    fn lookup(&self, cursor: &DelegationSyncCursor, generation: u64) -> Option<DelegationReceipt> {
        self.find(|entry| {
            (entry.generation < generation
                && entry.delegation_id == cursor.delegation_id
                && entry.terminal.child_request_id == cursor.child_request_id
                && entry.terminal.child_session_id == cursor.child_session_id)
                .then(|| entry.terminal.clone())
        })
    }
}

struct SyncRoundContext {
    receipts: bool,
    round_id: String,
    chunk_count: u32,
    next_chunk: u32,
    cursors: Vec<DelegationSyncCursor>,
    seen_ids: HashSet<String>,
}

struct ServiceState {
    connected: bool,
    server_generation: Option<u64>,
    children: HashMap<String, ChildState>,
    terminal_order: VecDeque<String>,
    active: HashSet<String>,
    outbox: Vec<OutboxRow>,
    outbox_bytes_total: usize,
    replay_window: usize,
    last_local_diagnostic: Option<&'static str>,
    sync_round: Option<SyncRoundContext>,
    sync_used: bool,
}

pub struct DelegationService {
    chat: Arc<ChatService>,
    environment_id: String,
    paired_system_account: String,
    state: Mutex<ServiceState>,
    out_tx: tokio::sync::Mutex<Option<mpsc::Sender<Message>>>,
    submit_lock: tokio::sync::Mutex<()>,
    cancel_tx: watch::Sender<bool>,
    cancel_permits: Arc<tokio::sync::Semaphore>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

const MAX_IN_FLIGHT_CANCEL_TASKS: usize = 32;

impl DelegationService {
    pub fn new(
        chat: Arc<ChatService>,
        server_generation: Option<u64>,
        out_tx: mpsc::Sender<Message>,
    ) -> Self {
        let environment_id = chat.delegation_environment_id().to_owned();
        let paired_system_account = chat.delegation_paired_system_account().to_owned();
        let (cancel_tx, _) = watch::channel(false);
        Self {
            chat,
            environment_id,
            paired_system_account,
            state: Mutex::new(ServiceState {
                connected: true,
                server_generation: server_generation.filter(|value| *value > 0),
                children: HashMap::new(),
                terminal_order: VecDeque::new(),
                active: HashSet::new(),
                outbox: Vec::new(),
                outbox_bytes_total: 0,
                replay_window: DEFAULT_REPLAY_WINDOW,
                last_local_diagnostic: None,
                sync_round: None,
                sync_used: false,
            }),
            out_tx: tokio::sync::Mutex::new(Some(out_tx)),
            submit_lock: tokio::sync::Mutex::new(()),
            cancel_tx,
            cancel_permits: Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT_CANCEL_TASKS)),
            tasks: Mutex::new(Vec::new()),
        }
    }

    /// Bounded terminal/active replay window size (default 64). Tests may use
    /// a smaller window to exercise deterministic cleanup.
    pub fn with_replay_window(mut self, limit: usize) -> Self {
        assert!(limit > 0, "replay window must be positive");
        self.state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replay_window = limit;
        self
    }

    /// Spawn processing of one already structurally validated `delegation_submit`.
    pub fn spawn_submit(self: &Arc<Self>, submit: DelegationSubmit) {
        let service = Arc::clone(self);
        let handle = tokio::spawn(async move {
            service.handle_submit(submit).await;
        });
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
    }

    pub fn spawn_cancel(self: &Arc<Self>, cancel: DelegationCancel) {
        if !self.is_connected() || *self.cancel_tx.borrow() {
            return;
        }
        let Ok(permit) = Arc::clone(&self.cancel_permits).try_acquire_owned() else {
            eprintln!(
                "delegation_cancel rejected: in-flight cancel concurrency limit exceeded (cancel_id={})",
                cancel.cancel_id
            );
            let ack = DelegationCancelAck {
                message_type: DELEGATION_CANCEL_ACK_TYPE.to_owned(),
                cancel_id: cancel.cancel_id,
                delegation_id: cancel.delegation_id,
                environment_id: cancel.environment_id,
                connection_generation: cancel.connection_generation,
                ok: false,
                outcome: DelegationCancelAckOutcome::Rejected,
                error: Some("limit_exceeded".to_owned()),
            };
            if validate_delegation_cancel_ack(&ack)
                && let Ok(text) = serde_json::to_string(&ack)
            {
                let _ = self.try_send_sync_done(Message::Text(text.into()));
            }
            return;
        };
        let service = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let _permit = permit;
            service.handle_cancel(cancel).await;
        });
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
    }

    async fn handle_cancel(&self, cancel: DelegationCancel) {
        if !self.is_connected() || *self.cancel_tx.borrow() {
            return;
        }
        if cancel.environment_id != self.environment_id {
            self.send_cancel_ack(
                &cancel,
                false,
                DelegationCancelAckOutcome::Rejected,
                Some("environment_mismatch"),
            )
            .await;
            return;
        }
        if self.chat.delegation_account_status().is_err()
            || cancel.expected_system_account != self.paired_system_account
        {
            self.send_cancel_ack(
                &cancel,
                false,
                DelegationCancelAckOutcome::Rejected,
                Some("execution_account_mismatch"),
            )
            .await;
            return;
        }
        let generation_ok = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .server_generation
            == Some(cancel.connection_generation);
        if !generation_ok {
            self.send_cancel_ack(
                &cancel,
                false,
                DelegationCancelAckOutcome::Rejected,
                Some("generation_mismatch"),
            )
            .await;
            return;
        }
        let child = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .children
            .get(&cancel.child_request_id)
            .cloned();
        let Some(child) = child else {
            self.send_cancel_ack(&cancel, true, DelegationCancelAckOutcome::NotFound, None)
                .await;
            return;
        };
        if child.ack.delegation_id != cancel.delegation_id
            || child.ack.child_session_id != cancel.child_session_id
        {
            self.send_cancel_ack(
                &cancel,
                false,
                DelegationCancelAckOutcome::Rejected,
                Some("binding_mismatch"),
            )
            .await;
            return;
        }
        if child.terminal {
            let outcome = if child.terminal_state == Some(DelegationTerminalState::Cancelled) {
                DelegationCancelAckOutcome::Cancelled
            } else {
                DelegationCancelAckOutcome::AlreadyTerminal
            };
            self.send_cancel_ack(&cancel, true, outcome, None).await;
            return;
        }
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .children
            .get_mut(&cancel.child_request_id)
            .expect("child was checked above")
            .cancel_requested = true;
        match self
            .chat
            .interrupt_delegation_child(
                &cancel.child_session_id,
                &cancel.child_request_id,
                &mut self.cancel_tx.subscribe(),
            )
            .await
        {
            Ok(true) => {
                self.send_cancel_ack(&cancel, true, DelegationCancelAckOutcome::Cancelling, None)
                    .await
            }
            Ok(false) => {
                // Re-check child.terminal in case the turn finished concurrently.
                let latest_terminal = self
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .children
                    .get(&cancel.child_request_id)
                    .filter(|c| c.terminal)
                    .map(|c| c.terminal_state);
                let outcome = match latest_terminal {
                    Some(Some(DelegationTerminalState::Cancelled)) => {
                        DelegationCancelAckOutcome::Cancelled
                    }
                    Some(_) => DelegationCancelAckOutcome::AlreadyTerminal,
                    None => DelegationCancelAckOutcome::NotFound,
                };
                self.send_cancel_ack(&cancel, true, outcome, None).await
            }
            Err(ChatError::Cancelled) => {}
            Err(ChatError::CapabilityUnsupported) => {
                self.send_cancel_ack(
                    &cancel,
                    false,
                    DelegationCancelAckOutcome::Rejected,
                    Some("capability_unsupported"),
                )
                .await
            }
            Err(_) => {
                self.send_cancel_ack(
                    &cancel,
                    false,
                    DelegationCancelAckOutcome::Rejected,
                    Some("query_failed"),
                )
                .await
            }
        }
    }

    async fn send_cancel_ack(
        &self,
        cancel: &DelegationCancel,
        ok: bool,
        outcome: DelegationCancelAckOutcome,
        error: Option<&str>,
    ) {
        if !self.is_connected() || *self.cancel_tx.borrow() {
            return;
        }
        let ack = DelegationCancelAck {
            message_type: DELEGATION_CANCEL_ACK_TYPE.to_owned(),
            cancel_id: cancel.cancel_id.clone(),
            delegation_id: cancel.delegation_id.clone(),
            environment_id: cancel.environment_id.clone(),
            connection_generation: cancel.connection_generation,
            ok,
            outcome,
            error: error.map(str::to_owned),
        };
        if validate_delegation_cancel_ack(&ack)
            && let Ok(text) = serde_json::to_string(&ack)
        {
            let _ = self.send_out(Message::Text(text.into())).await;
        }
    }

    /// Second-stage validation and full child lifecycle for one valid submit.
    pub async fn handle_submit(self: &Arc<Self>, submit: DelegationSubmit) {
        let mut cancel_rx = self.cancel_tx.subscribe();
        if *cancel_rx.borrow() {
            return;
        }
        let submit_guard = tokio::select! {
            biased;
            () = wait_for_watch_true(&mut cancel_rx) => return,
            guard = self.submit_lock.lock() => guard,
        };
        if !self.is_connected() || *cancel_rx.borrow() {
            return;
        }
        if submit.environment_id != self.environment_id {
            self.send_failure_ack(&submit, "environment_mismatch").await;
            return;
        }
        if self.chat.delegation_account_status().is_err()
            || submit.expected_system_account != self.paired_system_account
        {
            self.send_failure_ack(&submit, "execution_account_mismatch")
                .await;
            return;
        }
        let generation_mismatch = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.server_generation != Some(submit.connection_generation)
        };
        if generation_mismatch {
            // Missing/stale Server generation fails closed without clearing
            // any existing delegation outbox rows.
            self.send_failure_ack(&submit, "generation_mismatch").await;
            return;
        }
        let converted: Vec<ChatReference> = submit
            .references
            .iter()
            .cloned()
            .map(ChatReference::from)
            .collect();
        let Ok((_canonical_refs, references_json)) = canonical_delegation_references(&converted)
        else {
            // Structurally invalid references are a first-stage failure and
            // must never receive an ACK. Connection dispatch already rejects
            // them before reaching this service.
            return;
        };
        let fingerprint = SubmitFingerprint::new(&submit, &references_json);
        let replay = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .children
                .get(&submit.child_request_id)
                .map(|existing| (existing.fingerprint.clone(), existing.ack.clone()))
        };
        if let Some((existing_fingerprint, ack)) = replay {
            if existing_fingerprint == fingerprint {
                let _ = self.send_ack(ack).await;
            } else {
                self.send_failure_ack(&submit, "request_key_conflict").await;
            }
            return;
        }
        match self.chat.delegation_has_request(&submit.child_request_id) {
            Ok(true) => {
                // A persisted child request row means this ID was already
                // cleaned up or belongs to a prior process: never execute twice.
                self.send_failure_ack(&submit, "request_key_conflict").await;
                return;
            }
            Ok(false) => {}
            Err(_) => {
                self.send_failure_ack(&submit, "query_failed").await;
                return;
            }
        }
        let child_submit = ChildChatSubmit {
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            environment_id: submit.environment_id.clone(),
            instance_id: submit.instance_id.clone(),
            directory: submit.directory.clone(),
            expected_system_account: submit.expected_system_account.clone(),
            allow_create_session: submit.allow_create_session,
            provider_id: submit.provider_id.clone(),
            model_id: submit.model_id.clone(),
            variant: submit.variant.clone(),
            task_text: submit.task_text.clone(),
        };
        if let Err(error) = self.chat.delegation_preflight(&child_submit).await {
            self.send_failure_ack(&submit, chat_error_wire_code(error))
                .await;
            return;
        }
        let limit_exceeded = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.active.len() >= MAX_ACTIVE_CHILDREN_PER_PARENT {
                true
            } else {
                state.active.insert(submit.child_request_id.clone());
                false
            }
        };
        if limit_exceeded {
            self.send_failure_ack(&submit, "limit_exceeded").await;
            return;
        }
        let mut preparation = DelegationChildPreparation::default();
        let write = match self
            .chat
            .begin_delegation_child(child_submit, &references_json, &mut preparation)
            .await
        {
            Ok(write) => write,
            Err(error) => {
                self.fail_pending_child(&submit, preparation, error).await;
                return;
            }
        };
        let effective = self
            .chat
            .effective_capabilities(&submit.instance_id, Some(&submit.child_session_id));
        if !effective.supports_delegation {
            self.fail_pending_child(&submit, preparation, ChatError::CapabilityUnsupported)
                .await;
            return;
        }
        let success_ack = DelegationSubmitAck {
            message_type: DELEGATION_SUBMIT_ACK_TYPE.to_owned(),
            delegation_id: submit.delegation_id.clone(),
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            environment_id: submit.environment_id.clone(),
            connection_generation: submit.connection_generation,
            ok: true,
            error: None,
            interactions: effective.interactions.clone(),
            supports_interrupt: effective.supports_interrupt,
            supports_delegation: true,
        };
        if !validate_delegation_submit_ack(&success_ack)
            || self
                .chat
                .finish_delegation_child_accepted(
                    &submit.child_request_id,
                    &write.native_session_id,
                    write.session_row.as_ref(),
                )
                .is_err()
        {
            self.fail_pending_child(&submit, preparation, ChatError::QueryFailed)
                .await;
            return;
        }
        // Reserve the cancellable request before publishing the ACK or the
        // running status and hold its RAII cleanup guard across ACK, Status,
        // native_turn_lock wait, and turn execution.
        let active_guard = self.chat.register_delegation_child_active(
            submit.environment_id.clone(),
            submit.instance_id.clone(),
            write.native_session_id.clone(),
            submit.child_session_id.clone(),
            submit.child_request_id.clone(),
        );
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.children.insert(
                submit.child_request_id.clone(),
                ChildState {
                    fingerprint,
                    ack: success_ack.clone(),
                    terminal: false,
                    terminal_claimed: false,
                    terminal_state: None,
                    next_seq: 1,
                    outbox_bytes: 0,
                    text_progress_sent: false,
                    cancel_requested: false,
                },
            );
        }
        if !self.send_ack(success_ack).await {
            drop(active_guard);
            self.rollback_child(
                &submit.child_request_id,
                preparation,
                Some(write),
                "query_failed",
            )
            .await;
            return;
        }
        // The first event after a successful ACK must always be Status(running)
        // so the Server can complete child-session confirmation before terminal.
        if self
            .enqueue_event(
                &submit.child_request_id,
                DelegationEventData::Status {
                    state: DelegationDaemonStatus::Running,
                },
            )
            .await
            .is_err()
        {
            drop(active_guard);
            self.rollback_child(
                &submit.child_request_id,
                preparation,
                Some(write),
                "query_failed",
            )
            .await;
            return;
        }
        // Serialize submit admission only; the turn itself runs concurrently
        // with other active children.
        drop(preparation);
        drop(submit_guard);
        let child_turn = DelegationChildTurn {
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            environment_id: submit.environment_id.clone(),
            instance_id: submit.instance_id.clone(),
            directory: submit.directory.clone(),
            provider_id: submit.provider_id.clone(),
            model_id: submit.model_id.clone(),
            variant: submit.variant.clone(),
            task_text: submit.task_text.clone(),
            native_session_id: write.native_session_id.clone(),
            cancel: self.cancel_tx.subscribe(),
        };
        let child_id = submit.child_request_id.clone();
        let service = Arc::clone(self);
        let sink = move |event: AdapterEvent| -> DelegationEventCallback {
            let service = Arc::clone(&service);
            let child_id = child_id.clone();
            Box::pin(async move { service.handle_adapter_event(&child_id, event).await })
        };
        let interaction_sink = submit.manual_interactions.then(|| {
            let service = Arc::clone(self);
            let child_id = submit.child_request_id.clone();
            move |interaction| -> DelegationEventCallback {
                let service = Arc::clone(&service);
                let child_id = child_id.clone();
                Box::pin(async move {
                    service
                        .enqueue_event(
                            &child_id,
                            DelegationEventData::Interaction {
                                interaction: Box::new(interaction),
                            },
                        )
                        .await
                })
            }
        });
        let result = self
            .chat
            .run_delegation_child_turn_with_guard(child_turn, active_guard, sink, interaction_sink)
            .await;
        self.complete_child_turn(&submit, result).await;
    }

    async fn complete_child_turn(
        &self,
        submit: &DelegationSubmit,
        result: Result<TurnResult, ChatError>,
    ) {
        let child_request_id = &submit.child_request_id;
        let receipts = &self.chat.delegation_receipts;
        match result {
            Ok(turn_result) => {
                if matches!(turn_result.status, TurnStatus::Succeeded) {
                    if let Some(final_text) = turn_result.final_text() {
                        let summary = DelegationResultSummary {
                            text: sanitize_delegation_summary(final_text),
                            truncated: false,
                            error_code: None,
                        };
                        if validate_delegation_result_summary(&summary).is_err() {
                            self.emit_limit_exceeded_terminal(child_request_id).await;
                            return;
                        }
                        receipts.record(
                            submit,
                            DelegationTerminalState::Succeeded,
                            Some(summary.clone()),
                        );
                        match self
                            .enqueue_event(
                                child_request_id,
                                DelegationEventData::ResultSummary {
                                    summary: summary.clone(),
                                },
                            )
                            .await
                        {
                            Ok(()) => {}
                            Err(ChatError::Cancelled) => return,
                            Err(_) => {
                                self.emit_limit_exceeded_terminal(child_request_id).await;
                                return;
                            }
                        }
                    } else {
                        receipts.record(submit, DelegationTerminalState::Succeeded, None);
                    }
                    let _ = self
                        .emit_terminal(
                            child_request_id,
                            DelegationEventData::Terminal {
                                state: DelegationTerminalState::Succeeded,
                                error_code: None,
                                summary: None,
                            },
                        )
                        .await;
                } else if matches!(turn_result.status, TurnStatus::Interrupted { .. }) {
                    receipts.record(submit, DelegationTerminalState::Cancelled, None);
                    let _ = self
                        .emit_terminal(
                            child_request_id,
                            DelegationEventData::Terminal {
                                state: DelegationTerminalState::Cancelled,
                                error_code: None,
                                summary: None,
                            },
                        )
                        .await;
                } else {
                    if matches!(turn_result.status, TurnStatus::Failed { .. }) {
                        receipts.record(submit, DelegationTerminalState::Failed, None);
                    }
                    let _ = self
                        .emit_terminal(
                            child_request_id,
                            DelegationEventData::Terminal {
                                state: DelegationTerminalState::Failed,
                                error_code: Some("query_failed".to_owned()),
                                summary: None,
                            },
                        )
                        .await;
                }
            }
            Err(ChatError::LimitExceeded) => {
                self.emit_limit_exceeded_terminal(child_request_id).await;
            }
            Err(ChatError::Cancelled) => {
                let explicitly_cancelled = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .children
                    .get(child_request_id)
                    .is_some_and(|child| {
                        child.cancel_requested && !child.terminal && !child.terminal_claimed
                    });
                if explicitly_cancelled {
                    let _ = self
                        .emit_terminal(
                            child_request_id,
                            DelegationEventData::Terminal {
                                state: DelegationTerminalState::Cancelled,
                                error_code: None,
                                summary: None,
                            },
                        )
                        .await;
                } else {
                    self.release_active(child_request_id);
                }
            }
            Err(_) => {
                let _ = self
                    .emit_terminal(
                        child_request_id,
                        DelegationEventData::Terminal {
                            state: DelegationTerminalState::Failed,
                            error_code: Some("query_failed".to_owned()),
                            summary: None,
                        },
                    )
                    .await;
            }
        }
    }

    async fn emit_limit_exceeded_terminal(&self, child_request_id: &str) {
        let _ = self
            .emit_terminal(child_request_id, compact_limit_terminal())
            .await;
    }

    async fn emit_terminal(
        &self,
        child_request_id: &str,
        event: DelegationEventData,
    ) -> Result<(), ChatError> {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match state.children.get_mut(child_request_id) {
                Some(child) if !child.terminal && !child.terminal_claimed => {
                    child.terminal_claimed = true;
                }
                _ => return Ok(()),
            }
        }
        let terminal_state = match &event {
            DelegationEventData::Terminal { state, .. } => Some(*state),
            _ => None,
        };
        let result = self.enqueue_event(child_request_id, event).await;
        self.mark_child_terminal(child_request_id, terminal_state);
        result
    }

    fn mark_child_terminal(
        &self,
        child_request_id: &str,
        terminal_state: Option<DelegationTerminalState>,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active.remove(child_request_id);
        let mut became_terminal = false;
        if let Some(child) = state.children.get_mut(child_request_id)
            && !child.terminal
        {
            child.terminal = true;
            child.terminal_claimed = true;
            child.terminal_state = terminal_state;
            became_terminal = true;
        }
        if became_terminal {
            state.terminal_order.push_back(child_request_id.to_owned());
        }
        let limit = state.replay_window;
        while state.terminal_order.len() > limit {
            let Some(evict) = state.terminal_order.pop_front() else {
                break;
            };
            if state
                .children
                .get(&evict)
                .is_some_and(|child| child.terminal)
            {
                state.children.remove(&evict);
            }
        }
    }

    fn release_active(&self, child_request_id: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active.remove(child_request_id);
    }

    async fn fail_pending_child(
        self: &Arc<Self>,
        submit: &DelegationSubmit,
        preparation: DelegationChildPreparation,
        error: ChatError,
    ) {
        if preparation.pending {
            self.rollback_child(
                &submit.child_request_id,
                preparation,
                None,
                chat_error_local_code(error),
            )
            .await;
        } else {
            self.release_active(&submit.child_request_id);
        }
        self.send_failure_ack(submit, chat_error_wire_code(error))
            .await;
    }

    /// Hand off the pre-turn rollback before awaiting anything. A disconnect
    /// may abort this submit's wait while SQLite or shutdown is still pending.
    async fn rollback_child(
        self: &Arc<Self>,
        request_id: &str,
        preparation: DelegationChildPreparation,
        accepted: Option<DelegationChildWrite>,
        pending_error: &'static str,
    ) {
        let service = Arc::clone(self);
        let child_request_id = request_id.to_owned();
        let task = self.chat.spawn_delegation_rollback(async move {
            let chat = Arc::clone(&service.chat);
            let db_request_id = child_request_id.clone();
            let diagnostic = if accepted.is_some() {
                "accept_rollback_failed"
            } else {
                "pending_rollback_failed"
            };
            let rollback = tokio::task::spawn_blocking(move || {
                if let Some(write) = accepted {
                    chat.finish_delegation_child_failed_after_accept(
                        &db_request_id,
                        write.session_row.as_ref(),
                    )
                } else {
                    chat.finish_delegation_child_failed(&db_request_id, pending_error)
                }
            })
            .await
            .unwrap_or(Err(ChatError::QueryFailed));
            if let Err(error) = rollback {
                service
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .last_local_diagnostic = Some(diagnostic);
                let category = chat_error_local_code(error);
                eprintln!(
                    "delegation rollback persistence failed (child_request_id={child_request_id}, diagnostic={diagnostic}, category={category})"
                );
            }
            if service.chat.rollback_delegation_child_resources(preparation).await.is_err() {
                eprintln!("delegation rollback directory cleanup failed (child_request_id={child_request_id})");
            }
            service.discard_rolled_back_child(&child_request_id);
        });
        let _ = task.await;
    }

    fn discard_rolled_back_child(&self, child_request_id: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active.remove(child_request_id);
        state.children.remove(child_request_id);
        state.terminal_order.retain(|id| id != child_request_id);
        let mut removed_bytes = 0usize;
        state.outbox.retain(|row| {
            if row.child_request_id == child_request_id {
                removed_bytes = removed_bytes.saturating_add(row.payload_bytes);
                false
            } else {
                true
            }
        });
        state.outbox_bytes_total = state.outbox_bytes_total.saturating_sub(removed_bytes);
    }

    async fn handle_adapter_event(
        &self,
        child_request_id: &str,
        event: AdapterEvent,
    ) -> Result<(), ChatError> {
        let data = match event {
            AdapterEvent::TextDelta { .. } | AdapterEvent::TextEnded { .. } => {
                let claimed = {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match state.children.get_mut(child_request_id) {
                        Some(child)
                            if !child.terminal
                                && !child.terminal_claimed
                                && !child.text_progress_sent =>
                        {
                            child.text_progress_sent = true;
                            true
                        }
                        _ => false,
                    }
                };
                if !claimed {
                    return Ok(());
                }
                DelegationEventData::Progress {
                    summary: "generating_response".to_owned(),
                }
            }
            AdapterEvent::ToolInputStarted { .. } => DelegationEventData::Progress {
                summary: "tool_call_started".to_owned(),
            },
            AdapterEvent::ToolCalled { .. } => DelegationEventData::Progress {
                summary: "tool_call_called".to_owned(),
            },
            AdapterEvent::ToolSuccess { .. } => DelegationEventData::Progress {
                summary: "tool_call_succeeded".to_owned(),
            },
            AdapterEvent::ToolFailed { .. } => DelegationEventData::Progress {
                summary: "tool_call_failed".to_owned(),
            },
            _ => return Ok(()),
        };
        self.enqueue_event(child_request_id, data).await
    }

    async fn enqueue_event(
        &self,
        child_request_id: &str,
        event: DelegationEventData,
    ) -> Result<(), ChatError> {
        let is_terminal = matches!(event, DelegationEventData::Terminal { .. });
        let frame = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.connected {
                return Err(ChatError::Cancelled);
            }
            let child_row_count = state
                .outbox
                .iter()
                .filter(|row| row.child_request_id == child_request_id)
                .count();
            let Some(child) = state.children.get(child_request_id) else {
                return Ok(());
            };
            if child.terminal || (!is_terminal && child.terminal_claimed) {
                return Ok(());
            }
            if validate_delegation_event_data(&event).is_err() {
                state.last_local_diagnostic = Some("buffer_truncated");
                return Err(ChatError::LimitExceeded);
            }
            let Ok(payload_json) = serde_json::to_string(&event) else {
                state.last_local_diagnostic = Some("buffer_truncated");
                return Err(ChatError::LimitExceeded);
            };
            if payload_json.len() > MAX_DELEGATION_EVENT_PAYLOAD_BYTES {
                state.last_local_diagnostic = Some("buffer_truncated");
                return Err(ChatError::LimitExceeded);
            }
            let max_non_terminal_rows = MAX_DELEGATION_EVENTS_PER_DELEGATION - 1;
            if !is_terminal && child_row_count >= max_non_terminal_rows {
                state.last_local_diagnostic = Some("buffer_truncated");
                return Err(ChatError::LimitExceeded);
            }
            if is_terminal && child_row_count >= MAX_DELEGATION_EVENTS_PER_DELEGATION {
                // No reserved slot left for the compact terminal: only local
                // cleanup is possible and no wire frame is forged.
                state.last_local_diagnostic = Some("buffer_truncated");
                return Err(ChatError::LimitExceeded);
            }
            let child_bytes = child.outbox_bytes + payload_json.len();
            if child_bytes > MAX_DELEGATION_CHILD_OUTBOX_BYTES
                || state.outbox_bytes_total + payload_json.len()
                    > MAX_DELEGATION_CONNECTION_OUTBOX_BYTES
            {
                state.last_local_diagnostic = Some("buffer_truncated");
                return Err(ChatError::LimitExceeded);
            }
            let sequence = child.next_seq;
            if sequence == 0 || sequence > i64::MAX as u64 {
                state.last_local_diagnostic = Some("buffer_truncated");
                return Err(ChatError::LimitExceeded);
            }
            let event_id = format!("{child_request_id}:{sequence}");
            let frame = DelegationEventFrame {
                message_type: DELEGATION_EVENT_TYPE.to_owned(),
                delegation_id: child.fingerprint.delegation_id.clone(),
                child_request_id: child_request_id.to_owned(),
                child_session_id: child.fingerprint.child_session_id.clone(),
                environment_id: self.environment_id.clone(),
                connection_generation: child.ack.connection_generation,
                event_id: event_id.clone(),
                daemon_seq: sequence,
                event: event.clone(),
            };
            if validate_delegation_event_frame(&frame).is_err() {
                state.last_local_diagnostic = Some("buffer_truncated");
                return Err(ChatError::LimitExceeded);
            }
            // All validation and size checks passed: only now consume a sequence.
            let child = state
                .children
                .get_mut(child_request_id)
                .expect("child checked above");
            child.next_seq = sequence.checked_add(1).ok_or(ChatError::LimitExceeded)?;
            child.outbox_bytes = child_bytes;
            state.outbox_bytes_total += payload_json.len();
            state.outbox.push(OutboxRow {
                environment_id: frame.environment_id.clone(),
                connection_generation: frame.connection_generation,
                delegation_id: frame.delegation_id.clone(),
                child_request_id: frame.child_request_id.clone(),
                child_session_id: frame.child_session_id.clone(),
                event_id,
                daemon_seq: sequence,
                payload_bytes: payload_json.len(),
            });
            frame
        };
        let Ok(serialized) = serde_json::to_string(&frame) else {
            return Err(ChatError::QueryFailed);
        };
        if serialized.len() > DAEMON_WS_MAX_MESSAGE_BYTES {
            return Err(ChatError::LimitExceeded);
        }
        if self.send_out(Message::Text(serialized.into())).await {
            Ok(())
        } else {
            Err(ChatError::Cancelled)
        }
    }

    /// Exact single-row deletion only when the full six-tuple and sequence
    /// identity match; repeats, stale/unknown/cross-child/generation ACKs are
    /// no-ops and never infer a prefix.
    pub fn handle_event_ack(&self, ack: DelegationEventAck) {
        if !validate_delegation_event_ack(&ack) || ack.environment_id != self.environment_id {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.connected || state.server_generation != Some(ack.connection_generation) {
            return;
        }
        let Some(index) = state.outbox.iter().position(|row| {
            row.environment_id == ack.environment_id
                && row.connection_generation == ack.connection_generation
                && row.delegation_id == ack.delegation_id
                && row.child_request_id == ack.child_request_id
                && row.child_session_id == ack.child_session_id
                && row.event_id == ack.event_id
                && row.daemon_seq == ack.through_daemon_seq
        }) else {
            return;
        };
        let removed = state.outbox.remove(index);
        state.outbox_bytes_total = state
            .outbox_bytes_total
            .saturating_sub(removed.payload_bytes);
        if let Some(child) = state.children.get_mut(&removed.child_request_id) {
            child.outbox_bytes = child.outbox_bytes.saturating_sub(removed.payload_bytes);
        }
    }

    /// One bounded sync round. A missing receipt never implies cancellation.
    pub async fn handle_sync_request(&self, request: DelegationSyncRequest) {
        let finalized = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.connected
                || !validate_delegation_sync_request(&request)
                || request.environment_id != self.environment_id
                || request.expected_system_account != self.paired_system_account
                || state.server_generation != Some(request.connection_generation)
                || self.chat.delegation_account_status().is_err()
            {
                return;
            }
            if state.sync_used {
                return;
            }
            if state.sync_round.is_none() {
                if request.chunk_index != 0 {
                    state.sync_used = true;
                    return;
                }
                let mut seen_ids = HashSet::new();
                if request.delegations.len() > MAX_DELEGATION_SYNC_CURSORS {
                    state.sync_used = true;
                    return;
                }
                for cursor in &request.delegations {
                    if !seen_ids.insert(cursor.delegation_id.clone()) {
                        state.sync_used = true;
                        return;
                    }
                }
                state.sync_round = Some(SyncRoundContext {
                    receipts: request.receipts,
                    round_id: request.sync_round_id.clone(),
                    chunk_count: request.chunk_count,
                    next_chunk: 1,
                    cursors: request.delegations.clone(),
                    seen_ids,
                });
            } else {
                let valid_chunk = {
                    let ctx = state
                        .sync_round
                        .as_mut()
                        .expect("checked sync round present");
                    ctx.receipts == request.receipts
                        && ctx.round_id == request.sync_round_id
                        && ctx.chunk_count == request.chunk_count
                        && ctx.next_chunk == request.chunk_index
                        && ctx.cursors.len() + request.delegations.len()
                            <= MAX_DELEGATION_SYNC_CURSORS
                        && request
                            .delegations
                            .iter()
                            .all(|cursor| !ctx.seen_ids.contains(&cursor.delegation_id))
                };
                if !valid_chunk {
                    state.sync_round = None;
                    state.sync_used = true;
                    return;
                }
                let ctx = state
                    .sync_round
                    .as_mut()
                    .expect("checked sync round present");
                for cursor in &request.delegations {
                    ctx.seen_ids.insert(cursor.delegation_id.clone());
                }
                ctx.cursors.extend(request.delegations.clone());
                ctx.next_chunk = ctx.next_chunk.saturating_add(1);
            }
            let ctx = state
                .sync_round
                .as_ref()
                .expect("sync round context exists");
            if !request.final_chunk {
                return;
            }
            if ctx.next_chunk != ctx.chunk_count {
                state.sync_round = None;
                state.sync_used = true;
                return;
            }
            let final_ctx = state.sync_round.take().expect("sync round context exists");
            state.sync_used = true;
            if final_ctx.cursors.is_empty() {
                return;
            }
            (final_ctx.cursors, request.connection_generation)
        };
        let (cursors, connection_generation) = finalized;
        let mut statuses = Vec::with_capacity(cursors.len());
        for cursor in cursors {
            let (reason, child_confirmed, supports_delegation) = match self
                .chat
                .delegation_sync_mapping(&cursor.child_request_id, &cursor.child_session_id)
            {
                DelegationSyncMapping::Proven {
                    child_confirmed,
                    supports_delegation,
                } => (
                    DelegationVerificationReason::HistoryIncomplete,
                    child_confirmed,
                    supports_delegation,
                ),
                DelegationSyncMapping::Missing => (
                    DelegationVerificationReason::SessionMappingMissing,
                    false,
                    false,
                ),
                DelegationSyncMapping::BindingChanged => (
                    DelegationVerificationReason::SessionBindingChanged,
                    false,
                    false,
                ),
                DelegationSyncMapping::Unavailable => (
                    DelegationVerificationReason::SnapshotUnavailable,
                    false,
                    false,
                ),
            };
            let receipt = if request.receipts && child_confirmed {
                self.chat
                    .delegation_receipts
                    .lookup(&cursor, connection_generation)
            } else {
                None
            };
            statuses.push(DelegationSyncStatus {
                sync_state: if receipt.is_some() {
                    DelegationSyncState::Synced
                } else {
                    DelegationSyncState::NeedsVerification
                },
                reason: receipt.is_none().then_some(reason),
                receipt,
                delegation_id: cursor.delegation_id,
                authoritative_state: None,
                child_confirmed,
                supports_delegation,
            });
        }
        let done = DelegationSyncDone {
            message_type: DELEGATION_SYNC_DONE_TYPE.to_owned(),
            environment_id: self.environment_id.clone(),
            connection_generation,
            expected_system_account: self.paired_system_account.clone(),
            delegations: statuses,
        };
        if !validate_delegation_sync_done(&done) {
            return;
        }
        let Ok(serialized) = serde_json::to_string(&done) else {
            return;
        };
        // Non-blocking fail-closed send: this runs on the connection read loop
        // whose select! also drains `delegation_out_tx`, so awaiting a full
        // bounded queue here could self-deadlock. Dropping the done lets the
        // Server round time out and converge conservatively instead.
        let _ = self.try_send_sync_done(Message::Text(serialized.into()));
    }

    /// Drop the sender, outbox and all unconfirmed rows immediately; running
    /// child turns observe cancellation and clean per-session resources without
    /// emitting anything to the dead connection. No persistence or replay.
    pub async fn disconnect(&self) {
        self.cancel_tx.send(true).ok();
        if let Ok(mut out_tx) =
            tokio::time::timeout(Duration::from_millis(250), self.out_tx.lock()).await
        {
            out_tx.take();
        }
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.connected = false;
            state.children.clear();
            state.terminal_order.clear();
            state.active.clear();
            state.outbox.clear();
            state.outbox_bytes_total = 0;
            state.server_generation = None;
            state.sync_round = None;
            state.sync_used = false;
        }
        let handles = {
            let mut tasks = self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *tasks)
        };
        let abort_handles: Vec<tokio::task::AbortHandle> = handles
            .iter()
            .map(tokio::task::JoinHandle::abort_handle)
            .collect();
        if tokio::time::timeout(Duration::from_secs(5), async {
            for handle in handles {
                let _ = handle.await;
            }
        })
        .await
        .is_err()
        {
            for abort_handle in abort_handles {
                abort_handle.abort();
            }
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.children.clear();
        state.terminal_order.clear();
        state.active.clear();
        state.outbox.clear();
        state.outbox_bytes_total = 0;
    }

    pub async fn shutdown(&self) {
        self.disconnect().await;
    }

    pub fn is_connected(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .connected
    }

    pub fn pending_outbox_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .outbox
            .len()
    }

    pub fn pending_outbox_rows(&self) -> Vec<DelegationOutboxRowSnapshot> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .outbox
            .iter()
            .map(|row| DelegationOutboxRowSnapshot {
                environment_id: row.environment_id.clone(),
                connection_generation: row.connection_generation,
                delegation_id: row.delegation_id.clone(),
                child_request_id: row.child_request_id.clone(),
                child_session_id: row.child_session_id.clone(),
                event_id: row.event_id.clone(),
                daemon_seq: row.daemon_seq,
                payload_bytes: row.payload_bytes,
            })
            .collect()
    }

    pub fn active_child_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
            .len()
    }

    pub fn last_local_diagnostic(&self) -> Option<&'static str> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_local_diagnostic
    }

    async fn send_ack(&self, ack: DelegationSubmitAck) -> bool {
        if !validate_delegation_submit_ack(&ack) {
            return false;
        }
        let Ok(serialized) = serde_json::to_string(&ack) else {
            return false;
        };
        self.send_out(Message::Text(serialized.into())).await
    }

    async fn send_failure_ack(&self, submit: &DelegationSubmit, error: &'static str) {
        debug_assert!(is_valid_delegation_error_code(error));
        let ack = DelegationSubmitAck {
            message_type: DELEGATION_SUBMIT_ACK_TYPE.to_owned(),
            delegation_id: submit.delegation_id.clone(),
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            environment_id: submit.environment_id.clone(),
            connection_generation: submit.connection_generation,
            ok: false,
            error: Some(error.to_owned()),
            interactions: Vec::new(),
            supports_interrupt: false,
            supports_delegation: false,
        };
        let _ = self.send_ack(ack).await;
    }

    fn try_send_sync_done(&self, message: Message) -> bool {
        // Fail-closed non-blocking path for frames built inside the read loop:
        // never await the async outbox lock or bounded queue capacity.
        let Ok(out_tx) = self.out_tx.try_lock() else {
            return false;
        };
        let Some(sender) = out_tx.as_ref() else {
            return false;
        };
        sender.try_send(message).is_ok()
    }

    async fn send_out(&self, message: Message) -> bool {
        // Serialize sends with disconnect: once disconnect signals cancel_tx or
        // takes the sender no in-flight clone can enqueue a later frame, and
        // full-outbox backpressure cannot block disconnect teardown.
        let mut cancel_rx = self.cancel_tx.subscribe();
        if *cancel_rx.borrow() {
            return false;
        }
        let out_tx = tokio::select! {
            biased;
            () = wait_for_watch_true(&mut cancel_rx) => return false,
            guard = self.out_tx.lock() => guard,
        };
        if *cancel_rx.borrow() {
            return false;
        }
        let Some(sender) = out_tx.as_ref() else {
            return false;
        };
        let send_result = tokio::select! {
            biased;
            () = wait_for_watch_true(&mut cancel_rx) => return false,
            res = sender.send(message) => res,
        };
        if send_result.is_ok() {
            return true;
        }
        drop(out_tx);
        if *cancel_rx.borrow() {
            return false;
        }
        tokio::select! {
            biased;
            () = wait_for_watch_true(&mut cancel_rx) => return false,
            mut out_tx = self.out_tx.lock() => {
                out_tx.take();
            }
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.connected = false;
        state.children.clear();
        state.terminal_order.clear();
        state.active.clear();
        state.outbox.clear();
        state.outbox_bytes_total = 0;
        false
    }
}

async fn wait_for_watch_true(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn chat_error_wire_code(error: ChatError) -> &'static str {
    match error {
        ChatError::InvalidRequest => "invalid_request",
        ChatError::EnvironmentMismatch => "environment_mismatch",
        ChatError::ExecutionAccountMismatch => "execution_account_mismatch",
        ChatError::TargetUnavailable => "target_unavailable",
        ChatError::CapabilityUnsupported => "capability_unsupported",
        ChatError::RequestKeyConflict | ChatError::SessionMappingMissing => "request_key_conflict",
        ChatError::QueryFailed | ChatError::Cancelled => "query_failed",
        ChatError::LimitExceeded => "limit_exceeded",
    }
}

fn chat_error_local_code(error: ChatError) -> &'static str {
    match error {
        ChatError::SessionMappingMissing => "session_mapping_missing",
        other => chat_error_wire_code(other),
    }
}

fn sanitize_delegation_summary(raw: &str) -> String {
    let mut tokens = Vec::new();
    let mut redact_next = false;
    for token in raw.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let credential_word = lower.contains("secret")
            || lower.contains("password")
            || lower.contains("canary")
            || lower.contains("api_key")
            || lower.contains("token=")
            || lower.contains("bearer")
            || lower.contains("authorization");
        let credential_prefix = token.starts_with("sk-")
            || token.starts_with("clw_")
            || token.starts_with("ghp_")
            || token.starts_with("gho_")
            || token.starts_with("github_pat_")
            || token.starts_with("AKIA")
            || token.starts_with("xoxb-");
        let path_like = token.starts_with('/')
            || token.starts_with("~/")
            || token.contains("/home/")
            || token.contains("/Users/")
            || token.contains("/root/")
            || token.contains("/tmp/")
            || token.contains(":\\");
        let cleaned = if path_like {
            redact_next = false;
            "[redacted-path]".to_owned()
        } else if credential_word && lower == "bearer" {
            redact_next = true;
            "[redacted-credential]".to_owned()
        } else if redact_next || credential_word || credential_prefix {
            redact_next = false;
            "[redacted-credential]".to_owned()
        } else {
            token
                .chars()
                .map(|ch| {
                    if ch == '\0' || (ch.is_control() && ch != '\n' && ch != '\t') {
                        ' '
                    } else {
                        ch
                    }
                })
                .collect()
        };
        tokens.push(cleaned);
    }
    tokens.join(" ")
}

/// Local diagnostic only; the frozen wire `truncated` flag is never forged to
/// hide an over-limit summary.
fn compact_limit_terminal() -> DelegationEventData {
    DelegationEventData::Terminal {
        state: DelegationTerminalState::Incomplete,
        error_code: Some("limit_exceeded".to_owned()),
        summary: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::targets::current_system_account;

    #[tokio::test(start_paused = true)]
    async fn terminal_cache_drops_replaced_and_expired_answers_even_when_idle() {
        let cache = Arc::new(ReceiptCache::<Arc<()>, 1>::default());
        let first = Arc::new(());
        let last = Arc::new(());
        cache.insert(first.clone());
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        cache.insert(last.clone());
        assert_eq!(Arc::strong_count(&first), 1);
        tokio::time::advance(Duration::from_secs(540)).await;
        tokio::task::yield_now().await;
        assert_eq!(Arc::strong_count(&last), 2);
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        assert_eq!(Arc::strong_count(&last), 1);
    }

    #[test]
    fn delegation_cancel_rejects_duplicate_keys_before_dispatch() {
        let cancel = r#"{"type":"delegation_cancel","cancel_id":"can_d14_0123456789abcdef0123",
            "delegation_id":"dlg_0123456789abcdef01234567","child_request_id":"creq_0123456789abcdef0123456",
            "child_session_id":"ses_child0123456789abcdef012","environment_id":"env_delegation_test",
            "connection_generation":1,"expected_system_account":"alice","scope":"child"}"#;
        assert!(matches!(
            parse_delegation_inbound_text(cancel),
            DelegationInbound::Cancel(_)
        ));
        for field in [r#""type":"unknown""#, r#""connection_\u0067eneration":0"#] {
            let text = format!("{{{field},{}", &cancel[1..]);
            assert!(matches!(
                parse_delegation_inbound_text(&text),
                DelegationInbound::Ignore
            ));
        }
    }

    #[tokio::test]
    async fn emit_terminal_concurrent_calls_emit_at_most_one_frame() {
        let work = tempfile::tempdir().unwrap();
        let account = current_system_account().unwrap();
        let chat =
            Arc::new(ChatService::new("env_unit", account, Vec::new(), work.path()).unwrap());
        // Capacity 1 pre-filled with a sentinel forces the first emit_terminal
        // call to suspend inside send_out after releasing self.state lock and
        // before mark_child_terminal runs, exposing any non-atomic claim race.
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(Message::Text("sentinel".into())).unwrap();

        let service = DelegationService::new(chat, Some(1), tx);
        let child_request_id = "creq_unit_0123456789abcdef01";
        let delegation_id = "dlg_unit_0123456789abcdef012";
        let child_session_id = "ses_unit_0123456789abcdef012";
        let ack = DelegationSubmitAck {
            message_type: DELEGATION_SUBMIT_ACK_TYPE.to_owned(),
            delegation_id: delegation_id.to_owned(),
            child_request_id: child_request_id.to_owned(),
            child_session_id: child_session_id.to_owned(),
            environment_id: "env_unit".to_owned(),
            connection_generation: 1,
            ok: true,
            error: None,
            interactions: Vec::new(),
            supports_interrupt: true,
            supports_delegation: true,
        };
        {
            let mut state = service.state.lock().unwrap();
            state.active.insert(child_request_id.to_owned());
            state.children.insert(
                child_request_id.to_owned(),
                ChildState {
                    fingerprint: SubmitFingerprint {
                        digest: [0u8; 32],
                        delegation_id: delegation_id.to_owned(),
                        child_session_id: child_session_id.to_owned(),
                    },
                    ack,
                    terminal: false,
                    terminal_claimed: false,
                    terminal_state: None,
                    next_seq: 1,
                    outbox_bytes: 0,
                    text_progress_sent: false,
                    cancel_requested: false,
                },
            );
        }

        let terminal_a = DelegationEventData::Terminal {
            state: DelegationTerminalState::Succeeded,
            error_code: None,
            summary: None,
        };
        let terminal_b = DelegationEventData::Terminal {
            state: DelegationTerminalState::Cancelled,
            error_code: None,
            summary: None,
        };
        let progress = DelegationEventData::Progress {
            summary: "generating_response".to_owned(),
        };

        let drain_task = tokio::spawn(async move {
            // Yield so concurrent emit_terminal calls race while the channel
            // is full, then drain the sentinel and collect every emitted frame.
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(25)).await;
            let sentinel = rx.recv().await.expect("sentinel frame");
            assert_eq!(sentinel.into_text().unwrap().as_str(), "sentinel");
            let mut emitted = Vec::new();
            while let Ok(Some(msg)) =
                tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            {
                emitted.push(msg.into_text().unwrap().to_string());
            }
            emitted
        });

        let (res_a, res_b, res_progress) = tokio::join!(
            service.emit_terminal(child_request_id, terminal_a),
            service.emit_terminal(child_request_id, terminal_b),
            async {
                tokio::task::yield_now().await;
                service.enqueue_event(child_request_id, progress).await
            },
        );
        assert!(res_a.is_ok());
        assert!(res_b.is_ok());
        assert!(res_progress.is_ok());

        let emitted = drain_task.await.unwrap();
        assert_eq!(
            emitted.len(),
            1,
            "concurrent emit_terminal calls must emit exactly one frame, got {emitted:?}"
        );
        let frame: DelegationEventFrame = serde_json::from_str(&emitted[0]).unwrap();
        assert_eq!(frame.message_type, DELEGATION_EVENT_TYPE);
        assert_eq!(frame.daemon_seq, 1);
        assert!(matches!(frame.event, DelegationEventData::Terminal { .. }));

        let state = service.state.lock().unwrap();
        let child = state.children.get(child_request_id).expect("child state");
        assert!(child.terminal);
        assert!(child.terminal_claimed);
        assert_eq!(child.next_seq, 2, "must consume exactly one daemon_seq");
        assert!(!state.active.contains(child_request_id));
    }
}
