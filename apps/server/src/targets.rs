//! Server-side routing of target selection requests to the one current Daemon
//! WebSocket for an authorized, online environment. Requests and responses are
//! bound by request id, environment id, action and (for directory checks)
//! generation, instance and directory, so a late or cross-target reply is
//! never accepted.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clowder_protocol::{
    CHAT_ACK_TYPE, CHAT_SUBMIT_TYPE, ChatAck, ChatSubmit, TARGET_ACTION_CHECK_DIRECTORY,
    TARGET_ACTION_LIST_INSTANCES, TARGET_REQUEST_TYPE, TARGET_RESPONSE_TYPE, TargetRequest,
    TargetResponse,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::auth;
use crate::presence::Presence;

const TARGET_REQUEST_TIMEOUT: Duration = Duration::from_secs(40);
static REGISTRATION_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_registration_id() -> String {
    format!("reg_{}", REGISTRATION_SEQ.fetch_add(1, Ordering::Relaxed))
}

/// Fixed whitelist for externally supplied error categories. Unknown or
/// malformed values collapse to `query_failed` before logging or responding.
pub fn classify_target_error(raw: Option<&str>) -> &'static str {
    match raw {
        Some("invalid_directory") => "invalid_directory",
        Some("instance_not_found") => "instance_not_found",
        Some("account_mismatch") => "account_mismatch",
        Some("invalid_request") => "invalid_request",
        Some("environment_mismatch") => "environment_mismatch",
        Some("not_installed") => "not_installed",
        Some("tool_unavailable") => "tool_unavailable",
        Some("execution_account_mismatch") => "execution_account_mismatch",
        Some("execution_account_unavailable") => "execution_account_unavailable",
        Some("login_unavailable") => "login_unavailable",
        Some("rate_limited") => "rate_limited",
        Some("query_failed") => "query_failed",
        _ => "query_failed",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetError {
    Unavailable,
    Timeout,
    GenerationMismatch,
    Mismatch,
    InvalidResponse,
}

pub struct PendingRequest {
    registration_id: String,
    sender: oneshot::Sender<TargetResponse>,
    cancel: watch::Sender<bool>,
}

pub type PendingResponses = Arc<Mutex<HashMap<String, PendingRequest>>>;
type PendingMap = PendingResponses;

pub struct ChatPendingRequest {
    registration_id: String,
    sender: oneshot::Sender<ChatAck>,
    cancel: watch::Sender<bool>,
}

pub type ChatPendingResponses = Arc<Mutex<HashMap<String, ChatPendingRequest>>>;
type ChatPendingMap = ChatPendingResponses;

struct PendingRequestGuard {
    gate: Arc<Mutex<()>>,
    pending: PendingMap,
    request_id: String,
    registration_id: String,
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        // Cancellation cleanup shares the generation gate with send polling;
        // lock order is always generation gate -> pending table.
        let _gate = self
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = {
            let mut waiters = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if waiters
                .get(&self.request_id)
                .is_some_and(|entry| entry.registration_id == self.registration_id)
            {
                waiters.remove(&self.request_id)
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            let _ = entry.cancel.send(true);
        }
    }
}

/// One queued Server -> Daemon request. Both the connection generation and
/// request id travel with the payload and are re-checked immediately before
/// writing to the socket. Waiter cancellation only skips a send that has not
/// started. The connection owns an in-progress write until it finishes or expires.
pub struct TargetOutbound {
    pub request_id: String,
    pub generation: u64,
    pub payload: String,
    pub cancelled: watch::Receiver<bool>,
}

/// Per-connection handles owned by the Daemon WebSocket handler.
pub struct ChatOutbound {
    pub request_id: String,
    pub generation: u64,
    pub payload: String,
    pub cancelled: watch::Receiver<bool>,
}

pub struct TargetConnection {
    pub outbound: mpsc::UnboundedReceiver<TargetOutbound>,
    pub pending: PendingResponses,
    pub chat_outbound: mpsc::UnboundedReceiver<ChatOutbound>,
    pub chat_pending: ChatPendingResponses,
    pub invalidated: watch::Receiver<bool>,
    pub generation: u64,
}

struct ConnectionEntry {
    generation: u64,
    outbound: mpsc::UnboundedSender<TargetOutbound>,
    pending: PendingMap,
    chat_outbound: mpsc::UnboundedSender<ChatOutbound>,
    chat_pending: ChatPendingMap,
    invalidated: watch::Sender<bool>,
}

pub struct TargetBroker {
    connections: Mutex<HashMap<String, ConnectionEntry>>,
    timeout: Duration,
    /// Serializes Presence + Broker registration/release/revocation with
    /// request enqueue so both generation views switch atomically.
    generation_gate: Arc<Mutex<()>>,
    presence: Arc<Presence>,
}

impl TargetBroker {
    pub fn new(presence: Arc<Presence>) -> Self {
        Self::with_timeout(TARGET_REQUEST_TIMEOUT, presence)
    }

    /// Construct a broker with an explicit request timeout for deterministic tests.
    pub fn with_timeout(timeout: Duration, presence: Arc<Presence>) -> Self {
        Self {
            connections: Mutex::new(HashMap::new()),
            timeout,
            generation_gate: Arc::new(Mutex::new(())),
            presence,
        }
    }

    fn lock_gate(&self) -> std::sync::MutexGuard<'_, ()> {
        self.generation_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn clear_pending(pending: &PendingMap) {
        let entries: Vec<PendingRequest> = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            let _ = entry.cancel.send(true);
        }
    }

    fn clear_chat_pending(pending: &ChatPendingMap) {
        let entries: Vec<ChatPendingRequest> = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            let _ = entry.cancel.send(true);
        }
    }

    fn register_locked(&self, environment_id: &str, generation: u64) -> Option<TargetConnection> {
        let mut guard = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.get(environment_id)
            && existing.generation >= generation
        {
            return None;
        }
        if let Some(previous) = guard.remove(environment_id) {
            let _ = previous.invalidated.send(true);
            Self::clear_pending(&previous.pending);
            Self::clear_chat_pending(&previous.chat_pending);
        }
        let (outbound, receiver) = mpsc::unbounded_channel();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (chat_outbound, chat_receiver) = mpsc::unbounded_channel();
        let chat_pending: ChatPendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (invalidated, invalidated_rx) = watch::channel(false);
        guard.insert(
            environment_id.to_owned(),
            ConnectionEntry {
                generation,
                outbound,
                pending: Arc::clone(&pending),
                chat_outbound,
                chat_pending: Arc::clone(&chat_pending),
                invalidated,
            },
        );
        Some(TargetConnection {
            outbound: receiver,
            pending,
            chat_outbound: chat_receiver,
            chat_pending,
            invalidated: invalidated_rx,
            generation,
        })
    }

    /// Atomically register a new Presence generation and its Broker entry.
    /// Older generations are invalidated and their waiters cancelled.
    pub fn connect(&self, environment_id: &str) -> Option<TargetConnection> {
        let _gate = self.lock_gate();
        let generation = self.presence.register(environment_id);
        let connection = self.register_locked(environment_id, generation);
        if connection.is_none() {
            // Strictly increasing generations make this unreachable under the
            // shared gate, but never leave a registered Presence entry behind.
            self.presence.release(environment_id, generation);
        }
        connection
    }

    /// Atomically remove the matching Broker generation and Presence entry.
    pub fn release_connection(&self, environment_id: &str, generation: u64) {
        let _gate = self.lock_gate();
        self.unregister_locked(environment_id, generation);
        self.presence.release(environment_id, generation);
    }

    fn unregister_locked(&self, environment_id: &str, generation: u64) {
        let mut guard = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .get(environment_id)
            .is_some_and(|entry| entry.generation == generation)
            && let Some(entry) = guard.remove(environment_id)
        {
            let _ = entry.invalidated.send(true);
            Self::clear_pending(&entry.pending);
            Self::clear_chat_pending(&entry.chat_pending);
        }
    }

    fn revoke_environment_locked(&self, environment_id: &str) {
        let removed = {
            let mut guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(environment_id)
        };
        if let Some(entry) = removed {
            let _ = entry.invalidated.send(true);
            Self::clear_pending(&entry.pending);
            Self::clear_chat_pending(&entry.chat_pending);
        }
        self.presence.revoke(environment_id);
    }

    /// Run a synchronous database revocation inside the same generation gate as
    /// Broker/Presence invalidation. If the database revocation fails, the
    /// existing connection and waiters are left untouched.
    pub fn revoke_with<T, E>(
        &self,
        environment_id: &str,
        revoke_database: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let _gate = self.lock_gate();
        let result = revoke_database()?;
        self.revoke_environment_locked(environment_id);
        Ok(result)
    }

    /// Atomically revoke Presence and Broker state, interrupting in-flight sends
    /// and cancelling all waiting requests without waiting for handler exit.
    pub fn revoke_environment(&self, environment_id: &str) {
        let _gate = self.lock_gate();
        self.revoke_environment_locked(environment_id);
    }

    /// Run a short synchronous critical section under the shared Presence/Broker
    /// generation gate. Callers must not hold the gate across an await.
    pub(crate) fn with_generation_gate<R>(&self, f: impl FnOnce() -> R) -> R {
        let _gate = self.lock_gate();
        f()
    }

    /// Generation/request check for callers already holding `generation_gate`.
    pub(crate) fn is_active_locked(
        &self,
        environment_id: &str,
        generation: u64,
        request_id: &str,
    ) -> bool {
        if self.presence.current_generation(environment_id) != Some(generation) {
            return false;
        }
        let guard = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = guard.get(environment_id) else {
            return false;
        };
        if entry.generation != generation {
            return false;
        }
        entry
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(request_id)
            .is_some_and(|pending| !pending.sender.is_closed())
    }

    /// True only while Presence and Broker agree on this generation, the
    /// connection is current and the waiting request's receiver is still alive.
    pub fn is_active(&self, environment_id: &str, generation: u64, request_id: &str) -> bool {
        self.with_generation_gate(|| self.is_active_locked(environment_id, generation, request_id))
    }

    /// Route a response frame from a Daemon connection to its waiting caller.
    /// Acquires the generation gate first so cancellation/completion/send can
    /// never interleave on the pending table.
    pub fn complete(&self, pending: &PendingMap, response: TargetResponse) -> bool {
        let _gate = self.lock_gate();
        let waiter = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(&response.request_id)
        };
        match waiter {
            Some(entry) => entry.sender.send(response).is_ok(),
            None => false,
        }
    }

    pub async fn request_instances(
        &self,
        environment_id: &str,
        expected_system_account: &str,
    ) -> Result<(u64, TargetResponse), TargetError> {
        let (generation, response) = self
            .request(
                environment_id,
                TARGET_ACTION_LIST_INSTANCES,
                None,
                None,
                None,
                expected_system_account.to_owned(),
            )
            .await?;
        if response.action != TARGET_ACTION_LIST_INSTANCES
            || response.instance_id.is_some()
            || response.directory.is_some()
        {
            tracing::warn!(
                environment_id,
                request_id = %response.request_id,
                "target response binding mismatch"
            );
            return Err(TargetError::Mismatch);
        }
        Ok((generation, response))
    }

    pub async fn check_directory(
        &self,
        environment_id: &str,
        instance_id: &str,
        directory: &str,
        expected_generation: u64,
        expected_system_account: &str,
    ) -> Result<(u64, TargetResponse), TargetError> {
        let (generation, response) = self
            .request(
                environment_id,
                TARGET_ACTION_CHECK_DIRECTORY,
                Some(instance_id.to_owned()),
                Some(directory.to_owned()),
                Some(expected_generation),
                expected_system_account.to_owned(),
            )
            .await?;
        if response.action != TARGET_ACTION_CHECK_DIRECTORY
            || response.instance_id.as_deref() != Some(instance_id)
            || response.directory.as_deref() != Some(directory)
            || (response.ok && response.canonical_directory.is_none())
        {
            tracing::warn!(
                environment_id,
                request_id = %response.request_id,
                instance_id,
                "target directory response binding mismatch"
            );
            return Err(TargetError::Mismatch);
        }
        Ok((generation, response))
    }

    async fn request(
        &self,
        environment_id: &str,
        action: &str,
        instance_id: Option<String>,
        directory: Option<String>,
        expected_generation: Option<u64>,
        expected_system_account: String,
    ) -> Result<(u64, TargetResponse), TargetError> {
        let request_id = format!("tgt_{}", &auth::generate_token()[..20]);
        let request = TargetRequest {
            message_type: TARGET_REQUEST_TYPE.to_owned(),
            request_id: request_id.clone(),
            environment_id: environment_id.to_owned(),
            action: action.to_owned(),
            instance_id,
            directory,
            expected_system_account: Some(expected_system_account),
        };
        let serialized =
            serde_json::to_string(&request).map_err(|_| TargetError::InvalidResponse)?;
        let (sender, mut receiver) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (pending, generation, registration_id) = {
            // Registration of the waiter and enqueue happen under the shared
            // generation gate and connection-table lock. Presence and Broker
            // cannot disagree here, and replacement/unregister cannot interleave.
            let _gate = self.lock_gate();
            let presence_generation = self.presence.current_generation(environment_id);
            if let Some(expected) = expected_generation
                && presence_generation != Some(expected)
            {
                return Err(TargetError::GenerationMismatch);
            }
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(environment_id) else {
                return Err(TargetError::Unavailable);
            };
            if presence_generation != Some(entry.generation) {
                return Err(if expected_generation.is_some() {
                    TargetError::GenerationMismatch
                } else {
                    TargetError::Unavailable
                });
            }
            if let Some(expected) = expected_generation
                && entry.generation != expected
            {
                return Err(TargetError::GenerationMismatch);
            }
            let registration_id = next_registration_id();
            {
                let mut waiters = entry
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if waiters.contains_key(&request_id) {
                    return Err(TargetError::Unavailable);
                }
                waiters.insert(
                    request_id.clone(),
                    PendingRequest {
                        registration_id: registration_id.clone(),
                        sender,
                        cancel: cancel_tx,
                    },
                );
            }
            let queued = TargetOutbound {
                request_id: request_id.clone(),
                generation: entry.generation,
                payload: serialized,
                cancelled: cancel_rx,
            };
            if entry.outbound.send(queued).is_err() {
                let mut waiters = entry
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = waiters.remove(&request_id) {
                    let _ = entry.cancel.send(true);
                }
                return Err(TargetError::Unavailable);
            }
            (
                Arc::clone(&entry.pending),
                entry.generation,
                registration_id,
            )
        };
        let _pending_guard = PendingRequestGuard {
            gate: Arc::clone(&self.generation_gate),
            pending: Arc::clone(&pending),
            request_id: request_id.clone(),
            registration_id,
        };
        tracing::info!(
            request_id = %request_id,
            environment_id,
            action,
            "target request dispatched"
        );
        // Borrow the receiver so cancellation cleanup and receiver lifetime stay
        // ordered around the same guard/gate critical section.
        let response = match tokio::time::timeout(self.timeout, &mut receiver).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => {
                tracing::info!(
                    request_id = %request_id,
                    environment_id,
                    action,
                    "target request cancelled"
                );
                return Err(TargetError::Unavailable);
            }
            Err(_) => {
                tracing::info!(
                    request_id = %request_id,
                    environment_id,
                    action,
                    "target request timed out"
                );
                return Err(TargetError::Timeout);
            }
        };
        if response.message_type != TARGET_RESPONSE_TYPE
            || response.request_id != request_id
            || response.environment_id != environment_id
        {
            tracing::warn!(
                request_id = %request_id,
                environment_id,
                "target response did not match request binding"
            );
            return Err(TargetError::Mismatch);
        }
        let still_current = {
            let _gate = self.lock_gate();
            let presence_current = self.presence.current_generation(environment_id);
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            presence_current == Some(generation)
                && guard
                    .get(environment_id)
                    .is_some_and(|entry| entry.generation == generation)
        };
        if !still_current {
            tracing::info!(
                request_id = %request_id,
                environment_id,
                action,
                "discarding target response from replaced connection"
            );
            return Err(TargetError::Unavailable);
        }
        let safe_error = if response.ok {
            "none"
        } else {
            classify_target_error(response.error.as_deref())
        };
        tracing::info!(
            request_id = %request_id,
            environment_id,
            action,
            ok = response.ok,
            error = safe_error,
            "target response received"
        );
        Ok((generation, response))
    }

    fn is_generation_current_locked(&self, environment_id: &str, generation: u64) -> bool {
        if self.presence.current_generation(environment_id) != Some(generation) {
            return false;
        }
        let guard = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(environment_id)
            .is_some_and(|entry| entry.generation == generation)
    }

    /// True only while Presence and Broker both still point at the given
    /// connection generation. Used to authenticate chat event senders.
    pub fn is_generation_current(&self, environment_id: &str, generation: u64) -> bool {
        self.with_generation_gate(|| self.is_generation_current_locked(environment_id, generation))
    }

    /// Execute a synchronous critical section only if Presence and Broker still
    /// agree on the given connection generation, while holding the shared
    /// generation gate across the whole closure. Lock order is always
    /// generation gate -> pending table / connection table / store operation.
    pub fn with_generation_current<R>(
        &self,
        environment_id: &str,
        generation: u64,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        let _gate = self.lock_gate();
        if !self.is_generation_current_locked(environment_id, generation) {
            return None;
        }
        Some(f())
    }

    pub fn complete_chat(&self, pending: &ChatPendingMap, ack: ChatAck) -> bool {
        let _gate = self.lock_gate();
        let waiter = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(&ack.request_id)
        };
        match waiter {
            Some(entry) => entry.sender.send(ack).is_ok(),
            None => false,
        }
    }

    pub(crate) fn is_chat_active_locked(
        &self,
        environment_id: &str,
        generation: u64,
        request_id: &str,
    ) -> bool {
        if self.presence.current_generation(environment_id) != Some(generation) {
            return false;
        }
        let guard = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = guard.get(environment_id) else {
            return false;
        };
        if entry.generation != generation {
            return false;
        }
        entry
            .chat_pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(request_id)
            .is_some_and(|pending| !pending.sender.is_closed())
    }

    pub fn is_chat_active(&self, environment_id: &str, generation: u64, request_id: &str) -> bool {
        self.with_generation_gate(|| {
            self.is_chat_active_locked(environment_id, generation, request_id)
        })
    }

    fn valid_chat_ack_semantics(ack: &ChatAck) -> bool {
        match (ack.ok, ack.error.as_deref()) {
            (true, None) => true,
            (false, Some(error)) => matches!(
                error,
                "invalid_directory"
                    | "instance_not_found"
                    | "account_mismatch"
                    | "environment_mismatch"
                    | "execution_account_mismatch"
                    | "execution_account_unavailable"
                    | "login_unavailable"
                    | "rate_limited"
                    | "tool_unavailable"
                    | "request_conflict"
                    | "request_in_progress"
                    | "request_unverified"
                    | "session_mismatch"
                    | "session_binding_changed"
                    | "session_not_owned"
                    | "session_mapping_missing"
                    | "invalid_request"
                    | "query_failed"
            ),
            _ => false,
        }
    }

    /// Submit one chat turn to the current authorized Daemon connection and
    /// wait for its acceptance acknowledgement. The caller-supplied request id
    /// travels unchanged so a retransmit can be de-duplicated on the Daemon.
    pub async fn submit_chat(
        &self,
        environment_id: &str,
        expected_generation: u64,
        expected_system_account: &str,
        mut submit: ChatSubmit,
    ) -> Result<(u64, ChatAck), TargetError> {
        submit.message_type = CHAT_SUBMIT_TYPE.to_owned();
        submit.environment_id = environment_id.to_owned();
        submit.expected_system_account = Some(expected_system_account.to_owned());
        let request_id = submit.request_id.clone();
        let expected_session_id = submit.session_id.clone();
        let serialized =
            serde_json::to_string(&submit).map_err(|_| TargetError::InvalidResponse)?;
        let (sender, mut receiver) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (pending, generation, registration_id) = {
            let _gate = self.lock_gate();
            let presence_generation = self.presence.current_generation(environment_id);
            if presence_generation != Some(expected_generation) {
                return Err(TargetError::GenerationMismatch);
            }
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(environment_id) else {
                return Err(TargetError::Unavailable);
            };
            if entry.generation != expected_generation {
                return Err(TargetError::GenerationMismatch);
            }
            let registration_id = next_registration_id();
            {
                let mut waiters = entry
                    .chat_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if waiters.contains_key(&request_id) {
                    return Err(TargetError::Unavailable);
                }
                waiters.insert(
                    request_id.clone(),
                    ChatPendingRequest {
                        registration_id: registration_id.clone(),
                        sender,
                        cancel: cancel_tx,
                    },
                );
            }
            let queued = ChatOutbound {
                request_id: request_id.clone(),
                generation: entry.generation,
                payload: serialized,
                cancelled: cancel_rx,
            };
            if entry.chat_outbound.send(queued).is_err() {
                let mut waiters = entry
                    .chat_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = waiters.remove(&request_id) {
                    let _ = entry.cancel.send(true);
                }
                return Err(TargetError::Unavailable);
            }
            (
                Arc::clone(&entry.chat_pending),
                entry.generation,
                registration_id,
            )
        };
        struct ChatPendingGuard {
            gate: Arc<Mutex<()>>,
            pending: ChatPendingMap,
            request_id: String,
            registration_id: String,
        }
        impl Drop for ChatPendingGuard {
            fn drop(&mut self) {
                let _gate = self
                    .gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let removed = {
                    let mut waiters = self
                        .pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if waiters
                        .get(&self.request_id)
                        .is_some_and(|entry| entry.registration_id == self.registration_id)
                    {
                        waiters.remove(&self.request_id)
                    } else {
                        None
                    }
                };
                if let Some(entry) = removed {
                    let _ = entry.cancel.send(true);
                }
            }
        }
        let _guard = ChatPendingGuard {
            gate: Arc::clone(&self.generation_gate),
            pending: Arc::clone(&pending),
            request_id: request_id.clone(),
            registration_id,
        };
        tracing::info!(
            request_id = %request_id,
            environment_id,
            "chat request dispatched"
        );
        let ack = match tokio::time::timeout(self.timeout, &mut receiver).await {
            Ok(Ok(ack)) => ack,
            Ok(Err(_)) => return Err(TargetError::Unavailable),
            Err(_) => return Err(TargetError::Timeout),
        };
        if ack.message_type != CHAT_ACK_TYPE
            || ack.request_id != request_id
            || ack.environment_id != environment_id
            || ack.session_id != expected_session_id
        {
            tracing::warn!(
                request_id = %request_id,
                environment_id,
                "chat ack binding mismatch"
            );
            return Err(TargetError::Mismatch);
        }
        if !Self::valid_chat_ack_semantics(&ack) {
            tracing::warn!(
                request_id = %request_id,
                environment_id,
                "chat ack semantic invalid"
            );
            return Err(TargetError::InvalidResponse);
        }
        let still_current = {
            let _gate = self.lock_gate();
            let presence_current = self.presence.current_generation(environment_id);
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            presence_current == Some(generation)
                && guard
                    .get(environment_id)
                    .is_some_and(|entry| entry.generation == generation)
        };
        if !still_current {
            return Err(TargetError::Unavailable);
        }
        Ok((generation, ack))
    }
}

#[cfg(test)]
mod chat_waiter_tests {
    use super::*;
    use crate::presence::Presence;
    use std::sync::Arc;

    #[tokio::test]
    async fn duplicate_chat_waiter_does_not_replace_or_remove_first_registration() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let connection = broker.connect("env_waiter").expect("connection");
        let generation = connection.generation;
        let TargetConnection {
            mut chat_outbound,
            chat_pending,
            ..
        } = connection;
        let submit = ChatSubmit {
            message_type: CHAT_SUBMIT_TYPE.into(),
            request_id: "req_duplicate_waiter_01".into(),
            session_id: "clw_ses_waiter".into(),
            environment_id: "env_waiter".into(),
            instance_id: "opencode-work".into(),
            directory: "/tmp/work".into(),
            expected_system_account: None,
            allow_create_session: true,
            provider_id: "litellm".into(),
            model_id: "glm--glm-5.4".into(),
            variant: "default".into(),
            text: "hello".into(),
        };
        let first_broker = Arc::clone(&broker);
        let first_submit = submit.clone();
        let first = tokio::spawn(async move {
            first_broker
                .submit_chat("env_waiter", generation, "alice", first_submit)
                .await
        });
        let _queued = chat_outbound.recv().await.expect("queued chat submit");
        let second = broker
            .submit_chat("env_waiter", generation, "alice", submit.clone())
            .await;
        assert_eq!(second.unwrap_err(), TargetError::Unavailable);
        assert!(broker.complete_chat(
            &chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: submit.request_id,
                environment_id: "env_waiter".into(),
                session_id: "clw_ses_waiter".into(),
                ok: true,
                error: None,
            }
        ));
        let first_result = first.await.unwrap().expect("first waiter completes");
        assert!(first_result.1.ok);
        assert_eq!(first_result.0, generation);
    }
}

#[cfg(test)]
mod generation_gate_tests {
    use super::*;
    use crate::presence::Presence;
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::Duration;

    #[test]
    fn event_critical_section_blocks_replacement_and_revocation() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let conn = broker.connect("env_gate").expect("connection");
        let gen1 = conn.generation;
        drop(conn);

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker_broker = Arc::clone(&broker);
        let worker_entered = Arc::clone(&entered);
        let worker_release = Arc::clone(&release);
        let worker = std::thread::spawn(move || {
            worker_broker.with_generation_current("env_gate", gen1, || {
                worker_entered.wait();
                worker_release.wait();
                7
            })
        });
        entered.wait();
        // Replacement cannot register while the event critical section owns the gate.
        let (tx, rx) = mpsc::channel();
        let replace_broker = Arc::clone(&broker);
        let replacer = std::thread::spawn(move || {
            let replacement = replace_broker.connect("env_gate").expect("replacement");
            let _ = tx.send(replacement.generation);
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "replacement must wait for the event generation gate"
        );
        release.wait();
        assert_eq!(worker.join().unwrap(), Some(7));
        let gen2 = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(gen2 > gen1);
        replacer.join().unwrap();
        assert!(
            broker
                .with_generation_current("env_gate", gen1, || ())
                .is_none(),
            "old generation cannot commit after replacement completed"
        );
        assert!(
            broker
                .with_generation_current("env_gate", gen2, || ())
                .is_some()
        );

        // Revocation also waits for the critical section and then blocks old commits.
        let conn = broker.connect("env_revoke").expect("connection");
        let revoke_gen = conn.generation;
        drop(conn);
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker_broker = Arc::clone(&broker);
        let worker_entered = Arc::clone(&entered);
        let worker_release = Arc::clone(&release);
        let worker = std::thread::spawn(move || {
            worker_broker.with_generation_current("env_revoke", revoke_gen, || {
                worker_entered.wait();
                worker_release.wait();
                9
            })
        });
        entered.wait();
        let (tx, rx) = mpsc::channel();
        let revoke_broker = Arc::clone(&broker);
        let revoker = std::thread::spawn(move || {
            revoke_broker.revoke_environment("env_revoke");
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "revocation must wait for the event generation gate"
        );
        release.wait();
        assert_eq!(worker.join().unwrap(), Some(9));
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        revoker.join().unwrap();
        assert!(
            broker
                .with_generation_current("env_revoke", revoke_gen, || ())
                .is_none(),
            "revoked generation cannot commit after revocation completed"
        );
    }
}
