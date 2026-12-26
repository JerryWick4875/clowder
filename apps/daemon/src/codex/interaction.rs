//! Private Codex 0.179.0 approval interaction state (#105).
//!
//! Only `item/commandExecution/requestApproval` is surfaced as a `permission`
//! interaction. Every other server request (including `question`) stays
//! fail-closed in the private client (`-32601`). Native thread/turn/item IDs,
//! raw payloads, stderr and credentials never leave this module: public
//! interaction IDs are sequential opaque values and errors use static text.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::adapter::{AdapterFuture, StdioWritePolicy};
use crate::opencode::{AdapterError, PermissionDecision, PermissionRequest};

use super::client::SendGate;
use super::types::{CodexClientError, CodexTransport};

/// The single verified Codex server-request method for #105.
pub(super) const APPROVAL_METHOD: &str = "item/commandExecution/requestApproval";
const MAX_PENDING_INTERACTIONS: usize = 64;
const MAX_COMMAND_BYTES: usize = 8 * 1024;
const MAX_BINDING_CHARS: usize = 256;
const SIGNAL_CAPACITY: usize = 256;

#[derive(Clone)]
struct PendingPermission {
    public_id: String,
    native_session_id: String,
    turn_id: String,
    item_id: String,
    native_request_id: Value,
    request: PermissionRequest,
}

impl std::fmt::Debug for PendingPermission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingPermission")
            .field("public_id", &self.public_id)
            .field("native_fields", &"<redacted>")
            .finish()
    }
}

/// Approval received while `turn/start` is still in flight (before the
/// response turn id can be bound). Staged entries carry no `public_id`, are
/// not visible to `get_permission`/`reply_permission`, and are only promoted
/// by `bind_turn` when their `turn_id` matches the confirmed turn.
#[derive(Clone)]
struct StagedApproval {
    native_session_id: String,
    turn_id: String,
    item_id: String,
    native_request_id: Value,
    command: String,
}

impl std::fmt::Debug for StagedApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedApproval")
            .field("native_fields", &"<redacted>")
            .finish()
    }
}

#[derive(Default)]
struct InteractionState {
    /// `(native_session_id, public_id)` -> pending approval.
    pending: HashMap<(String, String), PendingPermission>,
    /// `native_session_id` -> active turn id; `None` while `turn/start` is
    /// still in flight (the response has not returned the turn id yet).
    turns: HashMap<String, Option<String>>,
    /// Bounded queue of approvals that arrived during the `turn/start`
    /// in-flight window and have no public id yet.
    staged: VecDeque<StagedApproval>,
    next_seq: u64,
    turn_deadline: Option<Instant>,
}

/// Per-adapter registry for pending Codex approvals and their turn bindings.
pub(super) struct InteractionRegistry {
    inner: Arc<dyn CodexTransport>,
    gate: Arc<SendGate>,
    state: Mutex<InteractionState>,
    signals: broadcast::Sender<String>,
    probe_mode: bool,
    request_timeout: Duration,
}

impl std::fmt::Debug for InteractionRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InteractionRegistry")
            .field("pending", &self.pending_len())
            .finish()
    }
}

impl InteractionRegistry {
    #[cfg(test)]
    pub(super) fn new(inner: Arc<dyn CodexTransport>) -> Self {
        Self::new_with_probe_mode(
            inner,
            super::client::new_send_gate(),
            false,
            Duration::from_secs(30),
        )
    }

    pub(super) fn new_with_probe_mode(
        inner: Arc<dyn CodexTransport>,
        gate: Arc<SendGate>,
        probe_mode: bool,
        request_timeout: Duration,
    ) -> Self {
        let (signals, _) = broadcast::channel(SIGNAL_CAPACITY);
        Self {
            inner,
            gate,
            state: Mutex::new(InteractionState::default()),
            signals,
            probe_mode,
            request_timeout,
        }
    }

    fn reply_deadline(&self) -> Instant {
        let request = Instant::now() + self.request_timeout;
        self.lock()
            .turn_deadline
            .map_or(request, |turn| turn.min(request))
    }

    /// Direct approval/fail-closed responses share the connection send gate
    /// with client requests: once stop/close publishes the closed state, no
    /// response may reach the transport stdin while the stop worker is pending.
    fn send_response(&self, frame: Value) -> Result<(), CodexClientError> {
        let deadline = self.reply_deadline();
        super::client::send_direct_blocking(
            Arc::clone(&self.inner),
            frame,
            deadline,
            Arc::clone(&self.gate),
        )
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, InteractionState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn pending_len(&self) -> usize {
        self.lock().pending.len()
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<String> {
        self.signals.subscribe()
    }

    /// Record that `turn/start` is in flight for an owned session. Any stale
    /// staged/pending state for the same session is discarded without reply.
    #[cfg(test)]
    fn begin_turn(&self, native_session_id: &str) {
        self.begin_turn_until(native_session_id, Instant::now() + self.request_timeout);
    }

    pub(super) fn begin_turn_until(&self, native_session_id: &str, deadline: Instant) {
        let mut state = self.lock();
        state.turn_deadline = Some(deadline);
        state.turns.insert(native_session_id.to_owned(), None);
        state
            .staged
            .retain(|entry| entry.native_session_id != native_session_id);
        state
            .pending
            .retain(|(session, _), _| session != native_session_id);
    }

    /// Bind the response turn id. Staged approvals with an exact turn-id match
    /// are promoted (quota/unique public id required) and broadcast; every
    /// other staged entry for this session is fail-closed with `-32601`.
    #[cfg(test)]
    pub(super) fn bind_turn(
        &self,
        native_session_id: &str,
        turn_id: &str,
    ) -> Result<(), CodexClientError> {
        let mut fail_closed = Vec::new();
        let mut promoted = false;
        {
            let mut state = self.lock();
            state
                .turns
                .insert(native_session_id.to_owned(), Some(turn_id.to_owned()));
            let mut remaining = VecDeque::new();
            while let Some(entry) = state.staged.pop_front() {
                if entry.native_session_id != native_session_id {
                    remaining.push_back(entry);
                    continue;
                }
                if entry.turn_id != turn_id {
                    fail_closed.push(entry.native_request_id);
                    continue;
                }
                let duplicate = state.pending.values().any(|pending| {
                    pending.native_session_id == native_session_id
                        && pending.native_request_id == entry.native_request_id
                });
                let session_pending = state
                    .pending
                    .values()
                    .filter(|pending| pending.native_session_id == native_session_id)
                    .count();
                if duplicate
                    || session_pending >= MAX_PENDING_INTERACTIONS
                    || state.pending.len() >= MAX_PENDING_INTERACTIONS
                {
                    fail_closed.push(entry.native_request_id);
                    continue;
                }
                let Some(next_seq) = state.next_seq.checked_add(1) else {
                    fail_closed.push(entry.native_request_id);
                    continue;
                };
                let public_id = format!("codex-permission-{next_seq}");
                let key = (native_session_id.to_owned(), public_id.clone());
                if state.pending.contains_key(&key)
                    || state
                        .pending
                        .values()
                        .any(|pending| pending.public_id == public_id)
                {
                    fail_closed.push(entry.native_request_id);
                    continue;
                }
                state.next_seq = next_seq;
                let request = permission_request(&public_id, native_session_id, &entry.command);
                state.pending.insert(
                    key,
                    PendingPermission {
                        public_id,
                        native_session_id: native_session_id.to_owned(),
                        turn_id: entry.turn_id,
                        item_id: entry.item_id,
                        native_request_id: entry.native_request_id,
                        request,
                    },
                );
                promoted = true;
            }
            state.staged = remaining;
        }
        for request_id in fail_closed {
            self.send_response(fail_closed_response(request_id))
                .map_err(|_| CodexClientError::WriteFailed)?;
        }
        if promoted {
            let _ = self.signals.send(native_session_id.to_owned());
        }
        Ok(())
    }

    /// Async variant used by the runtime adapter: all fail-closed replies go
    /// through the transport's single bounded async writer boundary.
    pub(super) async fn bind_turn_async(
        &self,
        native_session_id: &str,
        turn_id: &str,
    ) -> Result<(), CodexClientError> {
        let mut fail_closed = Vec::new();
        let mut promoted = false;
        {
            let mut state = self.lock();
            state
                .turns
                .insert(native_session_id.to_owned(), Some(turn_id.to_owned()));
            let mut remaining = VecDeque::new();
            while let Some(entry) = state.staged.pop_front() {
                if entry.native_session_id != native_session_id {
                    remaining.push_back(entry);
                    continue;
                }
                if entry.turn_id != turn_id {
                    fail_closed.push(entry.native_request_id);
                    continue;
                }
                let duplicate = state.pending.values().any(|pending| {
                    pending.native_session_id == native_session_id
                        && pending.native_request_id == entry.native_request_id
                });
                let session_pending = state
                    .pending
                    .values()
                    .filter(|pending| pending.native_session_id == native_session_id)
                    .count();
                if duplicate
                    || session_pending >= MAX_PENDING_INTERACTIONS
                    || state.pending.len() >= MAX_PENDING_INTERACTIONS
                {
                    fail_closed.push(entry.native_request_id);
                    continue;
                }
                let Some(next_seq) = state.next_seq.checked_add(1) else {
                    fail_closed.push(entry.native_request_id);
                    continue;
                };
                let public_id = format!("codex-permission-{next_seq}");
                let key = (native_session_id.to_owned(), public_id.clone());
                if state.pending.contains_key(&key)
                    || state
                        .pending
                        .values()
                        .any(|pending| pending.public_id == public_id)
                {
                    fail_closed.push(entry.native_request_id);
                    continue;
                }
                state.next_seq = next_seq;
                let request = permission_request(&public_id, native_session_id, &entry.command);
                state.pending.insert(
                    key,
                    PendingPermission {
                        public_id,
                        native_session_id: native_session_id.to_owned(),
                        turn_id: entry.turn_id,
                        item_id: entry.item_id,
                        native_request_id: entry.native_request_id,
                        request,
                    },
                );
                promoted = true;
            }
            state.staged = remaining;
        }
        for request_id in fail_closed {
            super::client::send_transport_blocking(
                self.inner.clone(),
                fail_closed_response(request_id),
                self.reply_deadline(),
                self.gate.clone(),
                self.probe_mode,
            )
            .await
            .map_err(|_| CodexClientError::WriteFailed)?;
        }
        if promoted {
            let _ = self.signals.send(native_session_id.to_owned());
        }
        Ok(())
    }

    /// Only the currently bound turn may move the cap on reverse RPC writes.
    /// A concurrent stop or cleanup must never recreate a cleared binding.
    pub(super) fn set_idle_deadline(
        &self,
        native_session_id: &str,
        turn_id: &str,
        deadline: Instant,
    ) {
        let mut state = self.lock();
        if matches!(state.turns.get(native_session_id), Some(Some(active)) if active == turn_id) {
            state.turn_deadline = Some(deadline);
        }
    }

    /// Abort or finish a turn: drop its binding, pending approvals and staged
    /// in-flight approvals with no automatic reply (late replies become
    /// NotPending and zero wire side effect).
    pub(super) fn clear_turn(&self, native_session_id: &str, turn_id: &str) {
        let mut state = self.lock();
        if matches!(
            state.turns.get(native_session_id),
            Some(Some(active)) if active == turn_id
        ) {
            state.turns.remove(native_session_id);
            state.turn_deadline = None;
        }
        state.pending.retain(|(session, _), entry| {
            !(session == native_session_id && entry.turn_id == turn_id)
        });
        state.staged.retain(|entry| {
            !(entry.native_session_id == native_session_id && entry.turn_id == turn_id)
        });
    }

    /// Called on fail-closed retirement/shutdown: all pending and staged
    /// approvals are discarded without replying or allowing anything.
    pub(super) fn clear_all(&self) {
        let mut state = self.lock();
        state.turns.clear();
        state.turn_deadline = None;
        state.pending.clear();
        state.staged.clear();
    }

    /// Pending permissions bound to the given session/turn for public event
    /// projection. Results are clones; the turn layer deduplicates by public id.
    pub(super) fn pending_for_turn(
        &self,
        native_session_id: &str,
        turn_id: &str,
    ) -> Vec<PermissionRequest> {
        let state = self.lock();
        let bound = matches!(
            state.turns.get(native_session_id),
            Some(Some(active)) if active == turn_id
        );
        if !bound {
            return Vec::new();
        }
        let mut requests: Vec<PermissionRequest> = state
            .pending
            .values()
            .filter(|entry| {
                entry.native_session_id == native_session_id && entry.turn_id == turn_id
            })
            .map(|entry| entry.request.clone())
            .collect();
        requests.sort_by(|left, right| left.id.cmp(&right.id));
        requests
    }

    /// Verify a pending public approval by exact session/public-id binding and
    /// a still-active matching turn binding.
    pub(super) fn get_permission(
        &self,
        native_session_id: &str,
        public_id: &str,
    ) -> Result<PermissionRequest, AdapterError> {
        let state = self.lock();
        if let Some(entry) = state
            .pending
            .get(&(native_session_id.to_owned(), public_id.to_owned()))
        {
            let bound = matches!(
                state.turns.get(native_session_id),
                Some(Some(active)) if active == &entry.turn_id
            );
            if !bound {
                return Err(AdapterError::InteractionNotPending);
            }
            return Ok(entry.request.clone());
        }
        if state
            .pending
            .values()
            .any(|entry| entry.public_id == public_id)
        {
            return Err(AdapterError::SessionNotOwned(
                "codex approval belongs to a different session".into(),
            ));
        }
        Err(AdapterError::InteractionNotPending)
    }

    /// Single-winner CAS reply: exactly one caller removes the pending entry
    /// and writes the upstream response; duplicates/late replies get
    /// `InteractionNotPending` without any wire side effect.
    #[cfg(test)]
    pub(super) fn reply_permission(
        &self,
        native_session_id: &str,
        public_id: &str,
        decision: PermissionDecision,
        message: Option<&str>,
    ) -> Result<(), AdapterError> {
        if message.is_some() {
            return Err(AdapterError::Unsupported(
                "codex permission reject message is not supported".into(),
            ));
        }
        let wire_decision = match decision {
            PermissionDecision::Once => "accept",
            PermissionDecision::Reject => "decline",
            PermissionDecision::Always => {
                return Err(AdapterError::Unsupported(
                    "codex permission always is not supported".into(),
                ));
            }
        };
        let native_request_id = {
            let mut state = self.lock();
            let key = (native_session_id.to_owned(), public_id.to_owned());
            let pending = match state.pending.get(&key) {
                Some(entry) => entry,
                None => {
                    if state
                        .pending
                        .values()
                        .any(|entry| entry.public_id == public_id)
                    {
                        return Err(AdapterError::SessionNotOwned(
                            "codex approval belongs to a different session".into(),
                        ));
                    }
                    return Err(AdapterError::InteractionNotPending);
                }
            };
            let bound = matches!(
                state.turns.get(native_session_id),
                Some(Some(active)) if active == &pending.turn_id
            );
            if !bound {
                return Err(AdapterError::InteractionNotPending);
            }
            let entry = state.pending.remove(&key).expect("pending entry vanished");
            entry.native_request_id
        };
        let response = json!({
            "jsonrpc": "2.0",
            "id": native_request_id,
            "result": {"decision": wire_decision}
        });
        self.send_response(response).map_err(|_| {
            // An upstream write error maps to Failed via the public whitelist
            // rather than Conflict/NotPending; never retry or duplicate.
            AdapterError::Unknown("codex approval reply could not be delivered".into())
        })
    }

    pub(super) async fn reply_permission_async(
        &self,
        native_session_id: &str,
        public_id: &str,
        decision: PermissionDecision,
        message: Option<&str>,
    ) -> Result<(), AdapterError> {
        if message.is_some() {
            return Err(AdapterError::Unsupported(
                "codex permission reject message is not supported".into(),
            ));
        }
        let wire_decision = match decision {
            PermissionDecision::Once => "accept",
            PermissionDecision::Reject => "decline",
            PermissionDecision::Always => {
                return Err(AdapterError::Unsupported(
                    "codex permission always is not supported".into(),
                ));
            }
        };
        let native_request_id = {
            let mut state = self.lock();
            let key = (native_session_id.to_owned(), public_id.to_owned());
            let pending = match state.pending.get(&key) {
                Some(entry) => entry,
                None => {
                    if state
                        .pending
                        .values()
                        .any(|entry| entry.public_id == public_id)
                    {
                        return Err(AdapterError::SessionNotOwned(
                            "codex approval belongs to a different session".into(),
                        ));
                    }
                    return Err(AdapterError::InteractionNotPending);
                }
            };
            let bound = matches!(
                state.turns.get(native_session_id),
                Some(Some(active)) if active == &pending.turn_id
            );
            if !bound {
                return Err(AdapterError::InteractionNotPending);
            }
            let entry = state.pending.remove(&key).expect("pending entry vanished");
            entry.native_request_id
        };
        let response = json!({
            "jsonrpc": "2.0",
            "id": native_request_id,
            "result": {"decision": wire_decision}
        });
        super::client::send_transport_blocking(
            self.inner.clone(),
            response,
            self.reply_deadline(),
            self.gate.clone(),
            self.probe_mode,
        )
        .await
        .map_err(|_| AdapterError::Unknown("codex approval reply could not be delivered".into()))
    }

    /// Upstream settlement notification (`serverRequest/resolved`): atomically
    /// remove the pending approval matching `(native_session_id, requestId)`
    /// and return its public id for `PermissionReplied`. Also discards any
    /// matching staged entry without promoting it.
    pub(super) fn resolve_request(
        &self,
        native_session_id: &str,
        native_request_id: &Value,
    ) -> Option<String> {
        let mut state = self.lock();
        state.staged.retain(|entry| {
            !(entry.native_session_id == native_session_id
                && &entry.native_request_id == native_request_id)
        });
        let keys: Vec<(String, String)> = state
            .pending
            .iter()
            .filter(|((session, _), entry)| {
                session == native_session_id && &entry.native_request_id == native_request_id
            })
            .map(|(key, _)| key.clone())
            .collect();
        let mut public_id = None;
        for key in keys {
            if let Some(entry) = state.pending.remove(&key)
                && public_id.is_none()
            {
                public_id = Some(entry.public_id);
            }
        }
        public_id
    }

    /// Fallback settlement by command item (`item/completed`): remove every
    /// pending approval matching session/turn/item and return public ids.
    pub(super) fn resolve_item(
        &self,
        native_session_id: &str,
        turn_id: &str,
        item_id: &str,
    ) -> Vec<String> {
        let mut state = self.lock();
        state.staged.retain(|entry| {
            !(entry.native_session_id == native_session_id
                && entry.turn_id == turn_id
                && entry.item_id == item_id)
        });
        let keys: Vec<(String, String)> = state
            .pending
            .iter()
            .filter(|((session, _), entry)| {
                session == native_session_id && entry.turn_id == turn_id && entry.item_id == item_id
            })
            .map(|(key, _)| key.clone())
            .collect();
        let mut public_ids = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(entry) = state.pending.remove(&key) {
                public_ids.push(entry.public_id);
            }
        }
        public_ids.sort();
        public_ids
    }

    /// Inbound server-request filter. `Ok(true)` means the frame was consumed
    /// here (interactive approval or its fail-closed rejection) and must not be
    /// forwarded to `CodexClient`; `Ok(false)` lets other server requests pass
    /// through to the frozen fail-closed client. Invalid JSON-RPC ids are
    /// dropped silently (never answered with a forged response).
    pub(super) fn intercept_server_request(&self, frame: &Value) -> Result<bool, CodexClientError> {
        let Some(object) = frame.as_object() else {
            return Ok(false);
        };
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return Ok(false);
        };
        if method != APPROVAL_METHOD {
            return Ok(false);
        }
        let Some(request_id) = object.get("id").cloned() else {
            // Approval without a request id cannot be answered safely; do not
            // surface it as a notification or pending interaction.
            return Ok(true);
        };
        if !valid_request_id(&request_id) {
            // `null`/bool/array/object/float/out-of-range ids: refuse to
            // register, never fabricate a wire response with an invalid id.
            return Ok(true);
        }
        let params = object.get("params").unwrap_or(&Value::Null);
        let thread_id = params.get("threadId").and_then(Value::as_str);
        let turn_id = params.get("turnId").and_then(Value::as_str);
        let item_id = params.get("itemId").and_then(Value::as_str);
        let command = params.get("command").and_then(Value::as_str);
        let valid_params = thread_id.is_some_and(valid_binding)
            && turn_id.is_some_and(valid_binding)
            && item_id.is_some_and(valid_binding)
            && command.is_some_and(valid_command);
        if !valid_params {
            self.send_response(fail_closed_response(request_id))
                .map_err(|_| CodexClientError::WriteFailed)?;
            return Ok(true);
        }
        let thread = thread_id.expect("validated thread id");
        let turn = turn_id.expect("validated turn id");
        let item = item_id.expect("validated item id");
        let command = command.expect("validated command");

        let mut fail_closed = false;
        let mut staged = false;
        let mut registered_session = None;
        {
            let mut state = self.lock();
            let duplicate_request = state.pending.values().any(|entry| {
                entry.native_session_id == thread && entry.native_request_id == request_id
            }) || state.staged.iter().any(|entry| {
                entry.native_session_id == thread && entry.native_request_id == request_id
            });
            if duplicate_request {
                // Keep the original single pending/staged request without a
                // second public id, overwrite or broadcast; no wire reply here
                // so the same native id can only ever produce one response.
                return Ok(true);
            }
            let binding = state.turns.get(thread).cloned();
            match binding {
                Some(None) => {
                    let session_staged = state
                        .staged
                        .iter()
                        .filter(|entry| entry.native_session_id == thread)
                        .count();
                    let total = state.pending.len() + state.staged.len();
                    if session_staged >= MAX_PENDING_INTERACTIONS
                        || total >= MAX_PENDING_INTERACTIONS
                    {
                        fail_closed = true;
                    } else {
                        state.staged.push_back(StagedApproval {
                            native_session_id: thread.to_owned(),
                            turn_id: turn.to_owned(),
                            item_id: item.to_owned(),
                            native_request_id: request_id.clone(),
                            command: command.to_owned(),
                        });
                        staged = true;
                    }
                }
                Some(Some(active)) if active == turn => {
                    let session_pending = state
                        .pending
                        .values()
                        .filter(|entry| entry.native_session_id == thread)
                        .count();
                    let total = state.pending.len() + state.staged.len();
                    if session_pending >= MAX_PENDING_INTERACTIONS
                        || total >= MAX_PENDING_INTERACTIONS
                    {
                        fail_closed = true;
                    } else if let Some(next_seq) = state.next_seq.checked_add(1) {
                        let public_id = format!("codex-permission-{next_seq}");
                        let key = (thread.to_owned(), public_id.clone());
                        if state.pending.contains_key(&key)
                            || state
                                .pending
                                .values()
                                .any(|entry| entry.public_id == public_id)
                        {
                            fail_closed = true;
                        } else {
                            state.next_seq = next_seq;
                            let request = permission_request(&public_id, thread, command);
                            state.pending.insert(
                                key,
                                PendingPermission {
                                    public_id,
                                    native_session_id: thread.to_owned(),
                                    turn_id: turn.to_owned(),
                                    item_id: item.to_owned(),
                                    native_request_id: request_id.clone(),
                                    request,
                                },
                            );
                            registered_session = Some(thread.to_owned());
                        }
                    } else {
                        fail_closed = true;
                    }
                }
                _ => fail_closed = true,
            }
        }
        if staged {
            // In-flight approval: no public id, no signal, no wire reply until
            // `bind_turn` confirms or rejects the exact turn id.
            return Ok(true);
        }
        if let Some(session) = registered_session {
            let _ = self.signals.send(session);
            return Ok(true);
        }
        if fail_closed {
            self.send_response(fail_closed_response(request_id))
                .map_err(|_| CodexClientError::WriteFailed)?;
        }
        Ok(true)
    }
}

fn valid_request_id(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.is_i64() || number.is_u64(),
        Value::String(text) => valid_binding(text),
        _ => false,
    }
}

fn permission_request(
    public_id: &str,
    native_session_id: &str,
    command: &str,
) -> PermissionRequest {
    PermissionRequest {
        id: public_id.to_owned(),
        session_id: native_session_id.to_owned(),
        action: "command".to_owned(),
        resources: vec![command.to_owned()],
        save: Vec::new(),
        metadata: None,
        source: None,
        message: None,
    }
}

fn fail_closed_response(request_id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "error": {
            "code": -32601,
            "message": "Method not found: unsupported server request"
        }
    })
}

fn valid_binding(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_BINDING_CHARS
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn valid_command(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_COMMAND_BYTES
        && !value
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
}

/// Transport decorator that filters the single interactive Codex approval
/// server request before the frozen client sees it. Every other frame,
/// including all other server requests, passes through unchanged.
pub(super) struct InteractionTransport {
    inner: Arc<dyn CodexTransport>,
    registry: Arc<InteractionRegistry>,
}

impl InteractionTransport {
    pub(super) fn new(inner: Arc<dyn CodexTransport>, registry: Arc<InteractionRegistry>) -> Self {
        Self { inner, registry }
    }
}

impl std::fmt::Debug for InteractionTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InteractionTransport")
            .field("pid", &self.inner.pid())
            .finish()
    }
}

impl CodexTransport for InteractionTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn send_cancellable(
        &self,
        frame: Value,
        cancelled: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), CodexClientError> {
        self.inner.send_cancellable(frame, cancelled)
    }

    fn send_with_policy<'a>(
        &'a self,
        frame: Value,
        policy: StdioWritePolicy,
    ) -> AdapterFuture<'a, Result<(), CodexClientError>> {
        self.inner.send_with_policy(frame, policy)
    }

    fn send_with_policy_deadline<'a>(
        &'a self,
        frame: Value,
        policy: StdioWritePolicy,
        deadline: Option<std::time::Instant>,
    ) -> AdapterFuture<'a, Result<(), CodexClientError>> {
        let deadline = if frame.get("method").is_none() {
            let reply = self.registry.reply_deadline();
            Some(deadline.map_or(reply, |limit| limit.min(reply)))
        } else {
            deadline
        };
        self.inner
            .send_with_policy_deadline(frame, policy, deadline)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        loop {
            match self.inner.recv()? {
                Some(frame) => match self.registry.intercept_server_request(&frame) {
                    Ok(true) => continue,
                    Ok(false) => return Ok(Some(frame)),
                    Err(error) => return Err(error),
                },
                None => return Ok(None),
            }
        }
    }

    fn identity_lost(&self) -> bool {
        self.inner.identity_lost()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn shutdown_confirmed<'a>(&'a self) -> AdapterFuture<'a, bool> {
        self.inner.shutdown_confirmed()
    }

    fn stop_blocking(&self) {
        self.inner.stop_blocking();
    }

    fn stop_blocking_confirmed(&self) -> bool {
        self.inner.stop_blocking_confirmed()
    }

    fn stop_blocking_confirmed_until(&self, deadline: std::time::Instant) -> bool {
        self.inner.stop_blocking_confirmed_until(deadline)
    }
}

/// Question interaction remains blocked without wire evidence (#105).
pub(super) fn form_unavailable(detail: &'static str) -> AdapterError {
    AdapterError::Unsupported(detail.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::fake_transport::FakeTransport;

    fn approval(id: Value, thread: &str, turn: &str, item: &str, command: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": APPROVAL_METHOD,
            "params": {
                "threadId": thread,
                "turnId": turn,
                "itemId": item,
                "command": command
            }
        })
    }

    fn pending_entry(public_id: &str, native_request_id: u64) -> PendingPermission {
        PendingPermission {
            public_id: public_id.to_owned(),
            native_session_id: "thread".to_owned(),
            turn_id: "turn".to_owned(),
            item_id: "item-existing".to_owned(),
            native_request_id: json!(native_request_id),
            request: permission_request(public_id, "thread", "existing-command"),
        }
    }

    #[test]
    fn interaction_registry_stages_inflight_approval_until_bind() {
        let (transport, handle) = FakeTransport::new();
        let registry = InteractionRegistry::new(transport);
        registry.begin_turn("thread");
        let mismatch = approval(json!(10), "thread", "turn-mismatch", "item-1", "cmd");
        assert_eq!(registry.intercept_server_request(&mismatch), Ok(true));
        assert_eq!(registry.pending_len(), 0);
        assert!(handle.sent_frames().is_empty());
        assert!(matches!(
            registry.get_permission("thread", "codex-permission-1"),
            Err(AdapterError::InteractionNotPending)
        ));
        assert!(matches!(
            registry.reply_permission(
                "thread",
                "codex-permission-1",
                PermissionDecision::Once,
                None
            ),
            Err(AdapterError::InteractionNotPending)
        ));
        assert!(handle.sent_frames().is_empty());
        assert!(registry.lock().staged.len() == 1);
        registry.bind_turn("thread", "turn-correct").unwrap();
        let sent = handle.sent_frames();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].get("id"), Some(&json!(10)));
        assert_eq!(sent[0].pointer("/error/code"), Some(&json!(-32601)));
        assert!(sent[0].get("result").is_none());
        assert_eq!(registry.pending_len(), 0);
        assert!(registry.lock().staged.is_empty());

        // A correctly-bound in-flight approval is promoted only after bind.
        let (transport, handle) = FakeTransport::new();
        let registry = InteractionRegistry::new(transport);
        registry.begin_turn("thread");
        assert_eq!(
            registry.intercept_server_request(&approval(
                json!(11),
                "thread",
                "turn-ok",
                "item-2",
                "cmd"
            )),
            Ok(true)
        );
        assert_eq!(registry.pending_len(), 0);
        assert!(handle.sent_frames().is_empty());
        registry.bind_turn("thread", "turn-ok").unwrap();
        assert_eq!(registry.pending_len(), 1);
        assert!(
            registry
                .get_permission("thread", "codex-permission-1")
                .is_ok()
        );
        assert_eq!(registry.pending_for_turn("thread", "turn-ok").len(), 1);
        registry
            .reply_permission(
                "thread",
                "codex-permission-1",
                PermissionDecision::Reject,
                None,
            )
            .unwrap();
        let sent = handle.sent_frames();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].get("id"), Some(&json!(11)));
        assert_eq!(sent[0].pointer("/result/decision"), Some(&json!("decline")));

        // clear_turn and clear_all discard staged approvals without reply.
        let (transport, _handle) = FakeTransport::new();
        let registry = InteractionRegistry::new(transport);
        registry.begin_turn("thread");
        assert_eq!(
            registry.intercept_server_request(&approval(
                json!(12),
                "thread",
                "turn-clear",
                "item-3",
                "cmd"
            )),
            Ok(true)
        );
        assert_eq!(registry.lock().staged.len(), 1);
        registry.clear_turn("thread", "turn-clear");
        assert!(registry.lock().staged.is_empty());
        assert_eq!(registry.pending_len(), 0);
        registry.begin_turn("thread");
        assert_eq!(
            registry.intercept_server_request(&approval(
                json!(13),
                "thread",
                "turn-clear",
                "item-4",
                "cmd"
            )),
            Ok(true)
        );
        registry.clear_all();
        assert!(registry.lock().staged.is_empty());
        assert!(registry.lock().turns.is_empty());
        assert_eq!(registry.pending_len(), 0);
    }

    #[test]
    fn interaction_registry_seq_overflow_and_public_id_collision_fail_closed() {
        let (transport, handle) = FakeTransport::new();
        let registry = InteractionRegistry::new(transport);
        registry.begin_turn("thread");
        registry.bind_turn("thread", "turn").unwrap();
        registry.lock().next_seq = u64::MAX;
        assert_eq!(
            registry.intercept_server_request(&approval(
                json!(20),
                "thread",
                "turn",
                "item-1",
                "cmd"
            )),
            Ok(true)
        );
        assert_eq!(registry.pending_len(), 0);
        let sent = handle.sent_frames();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].get("id"), Some(&json!(20)));
        assert_eq!(sent[0].pointer("/error/code"), Some(&json!(-32601)));
        assert!(sent[0].get("result").is_none());

        let (transport, handle) = FakeTransport::new();
        let registry = InteractionRegistry::new(transport);
        registry.begin_turn("thread");
        registry.bind_turn("thread", "turn").unwrap();
        {
            let mut state = registry.lock();
            state.next_seq = 1;
            state.pending.insert(
                ("thread".to_owned(), "codex-permission-2".to_owned()),
                pending_entry("codex-permission-2", 1),
            );
        }
        assert_eq!(
            registry.intercept_server_request(&approval(
                json!(21),
                "thread",
                "turn",
                "item-2",
                "new-command"
            )),
            Ok(true)
        );
        assert_eq!(registry.pending_len(), 1);
        {
            let state = registry.lock();
            let existing = state
                .pending
                .get(&("thread".to_owned(), "codex-permission-2".to_owned()))
                .expect("existing pending must not be overwritten");
            assert_eq!(existing.native_request_id, json!(1));
            assert_eq!(existing.item_id, "item-existing");
            assert_eq!(existing.request.resources, vec!["existing-command"]);
        }
        let sent = handle.sent_frames();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].get("id"), Some(&json!(21)));
        assert_eq!(sent[0].pointer("/error/code"), Some(&json!(-32601)));
    }

    #[test]
    fn interaction_registry_rejects_duplicate_and_invalid_request_ids() {
        let (transport, handle) = FakeTransport::new();
        let registry = InteractionRegistry::new(transport);
        registry.begin_turn("thread");
        registry.bind_turn("thread", "turn").unwrap();
        assert_eq!(
            registry.intercept_server_request(&approval(
                json!(30),
                "thread",
                "turn",
                "item-1",
                "first-command"
            )),
            Ok(true)
        );
        assert_eq!(registry.pending_len(), 1);
        // Duplicate native id: keep the original single pending, no overwrite,
        // no second public id, no wire response.
        assert_eq!(
            registry.intercept_server_request(&approval(
                json!(30),
                "thread",
                "turn",
                "item-2",
                "second-command"
            )),
            Ok(true)
        );
        assert_eq!(registry.pending_len(), 1);
        assert!(matches!(
            registry.get_permission("thread", "codex-permission-2"),
            Err(AdapterError::InteractionNotPending)
        ));
        let original = registry
            .get_permission("thread", "codex-permission-1")
            .unwrap();
        assert_eq!(original.resources, vec!["first-command"]);
        assert!(handle.sent_frames().is_empty());

        // Invalid ids are dropped without registering or forging a response.
        for invalid in [
            Value::Null,
            json!(true),
            json!([]),
            json!({}),
            json!(1.5),
            json!(" bad "),
        ] {
            assert_eq!(
                registry.intercept_server_request(&approval(
                    invalid,
                    "thread",
                    "turn",
                    "item-invalid",
                    "bad-command"
                )),
                Ok(true)
            );
        }
        assert_eq!(registry.pending_len(), 1);
        assert!(handle.sent_frames().is_empty());

        // The original pending still replies exactly once.
        registry
            .reply_permission(
                "thread",
                "codex-permission-1",
                PermissionDecision::Once,
                None,
            )
            .unwrap();
        let sent = handle.sent_frames();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].get("id"), Some(&json!(30)));
        assert_eq!(sent[0].pointer("/result/decision"), Some(&json!("accept")));
    }
}
