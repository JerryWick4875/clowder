//! Server-side routing of target selection requests to the one current Daemon
//! WebSocket for an authorized, online environment. Requests and responses are
//! bound by request id, environment id, action and (for directory checks)
//! generation, instance and directory, so a late or cross-target reply is
//! never accepted.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clowder_protocol::{
    TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES, TARGET_REQUEST_TYPE,
    TARGET_RESPONSE_TYPE, TargetRequest, TargetResponse,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::auth;
use crate::presence::Presence;

const TARGET_REQUEST_TIMEOUT: Duration = Duration::from_secs(40);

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
    sender: oneshot::Sender<TargetResponse>,
    cancel: watch::Sender<bool>,
}

pub type PendingResponses = Arc<Mutex<HashMap<String, PendingRequest>>>;
type PendingMap = PendingResponses;

struct PendingRequestGuard {
    gate: Arc<Mutex<()>>,
    pending: PendingMap,
    request_id: String,
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        // Cancellation cleanup shares the generation gate with send polling;
        // lock order is always generation gate -> pending table.
        let _gate = self
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.request_id);
        if let Some(entry) = removed {
            let _ = entry.cancel.send(true);
        }
    }
}

/// One queued Server -> Daemon request. Both the connection generation and
/// request id travel with the payload and are re-checked immediately before
/// writing to the socket; `cancelled` interrupts an in-progress send when the
/// waiting HTTP request future is dropped or times out.
#[derive(Debug)]
pub struct TargetOutbound {
    pub request_id: String,
    pub generation: u64,
    pub payload: String,
    pub cancelled: watch::Receiver<bool>,
}

/// Per-connection handles owned by the Daemon WebSocket handler.
pub struct TargetConnection {
    pub outbound: mpsc::UnboundedReceiver<TargetOutbound>,
    pub pending: PendingResponses,
    pub invalidated: watch::Receiver<bool>,
    pub generation: u64,
}

struct ConnectionEntry {
    generation: u64,
    outbound: mpsc::UnboundedSender<TargetOutbound>,
    pending: PendingMap,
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
        }
        let (outbound, receiver) = mpsc::unbounded_channel();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (invalidated, invalidated_rx) = watch::channel(false);
        guard.insert(
            environment_id.to_owned(),
            ConnectionEntry {
                generation,
                outbound,
                pending: Arc::clone(&pending),
                invalidated,
            },
        );
        Some(TargetConnection {
            outbound: receiver,
            pending,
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
        let (pending, generation) = {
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
            {
                let mut waiters = entry
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                waiters.insert(
                    request_id.clone(),
                    PendingRequest {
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
            (Arc::clone(&entry.pending), entry.generation)
        };
        let _pending_guard = PendingRequestGuard {
            gate: Arc::clone(&self.generation_gate),
            pending: Arc::clone(&pending),
            request_id: request_id.clone(),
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
}
