//! Protocol identifiers and pairing messages shared by the Server and Daemon.
//!
//! Secrets such as invitation codes and daemon credentials are never placed in
//! URL paths or query strings; they travel only in HTTPS request bodies or the
//! WebSocket `Authorization` header.

use serde::{Deserialize, Serialize};

/// Protocol revision reported for local diagnostics, independent of package versions.
pub const PROTOCOL_VERSION: u16 = 1;

/// HTTPS endpoints used by a Daemon while pairing.
pub const DAEMON_CLAIM_PATH: &str = "/api/daemon/pairing/claim";
pub const DAEMON_STATUS_PATH: &str = "/api/daemon/pairing/status";
pub const DAEMON_COMPLETE_PATH: &str = "/api/daemon/pairing/complete";
/// WSS endpoint used by an already paired Daemon.
pub const DAEMON_WS_PATH: &str = "/api/daemon/ws";

/// Effective pairing invitation status values returned over HTTPS.
pub const PAIRING_STATUS_PENDING: &str = "pending";
pub const PAIRING_STATUS_CLAIMED: &str = "claimed";
pub const PAIRING_STATUS_APPROVED: &str = "approved";
pub const PAIRING_STATUS_CONSUMED: &str = "consumed";
pub const PAIRING_STATUS_REJECTED: &str = "rejected";
pub const PAIRING_STATUS_EXPIRED: &str = "expired";

/// Environment status values projected into the user directory.
pub const ENVIRONMENT_STATUS_ONLINE: &str = "online";
pub const ENVIRONMENT_STATUS_OFFLINE: &str = "offline";
pub const ENVIRONMENT_STATUS_REVOKED: &str = "revoked";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonClaimRequest {
    pub invite: String,
    pub device_name: String,
    pub system_account: String,
}

/// Successful claim response: the accepted requester receives one independent
/// random claim credential for later status/completion calls. The original
/// invitation code is never accepted again for those calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonClaimResponse {
    pub status: String,
    pub claim_credential: String,
}

/// Authenticates follow-up status/completion calls after a successful claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonClaimAuthRequest {
    pub claim_credential: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonCompleteResponse {
    pub environment_id: String,
    pub credential: String,
    pub device_name: String,
    pub system_account: String,
}

/// First text frame sent by the Server after a Daemon WebSocket is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonReady {
    #[serde(rename = "type")]
    pub message_type: String,
    pub protocol: u16,
    pub environment_id: String,
}

/// Shared instance identifier validation for Server and Daemon. Instance ids
/// must be one ordinary path-safe component and may not be `.` or `..`.
pub fn is_valid_instance_id(value: &str) -> bool {
    let count = value.chars().count();
    (1..=64).contains(&count)
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

/// Server -> Daemon target directory request. Every frame names the
/// environment, action and (when applicable) instance and directory so a
/// response can only satisfy the exact target it was bound to.
pub const TARGET_REQUEST_TYPE: &str = "target_request";
pub const TARGET_RESPONSE_TYPE: &str = "target_response";
pub const TARGET_ACTION_LIST_INSTANCES: &str = "list_instances";
pub const TARGET_ACTION_CHECK_DIRECTORY: &str = "check_directory";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetRequest {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub environment_id: String,
    pub action: String,
    #[serde(default)]
    pub instance_id: Option<String>,
    #[serde(default)]
    pub directory: Option<String>,
    /// System account expected by the Server for this paired environment.
    /// Request-only: supplied by the Server from its pairing record (never by
    /// the browser), and never echoed in `TargetResponse`. The Daemon must match
    /// it against its local pairing and effective OS account before any probe.
    #[serde(default)]
    pub expected_system_account: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetInstanceView {
    pub id: String,
    pub tool: String,
    pub tool_label: String,
    pub system_account: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetModelView {
    pub provider_id: String,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub variants: Vec<String>,
    pub tools: bool,
}

/// Daemon response echoes JSON `type` (Rust `message_type`), request_id, environment_id, action, ok, instances,
/// instance_id, directory, canonical_directory, models, interactions and error. The request's
/// `expected_system_account` is intentionally not part of this response shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetResponse {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub environment_id: String,
    pub action: String,
    pub ok: bool,
    #[serde(default)]
    pub instances: Vec<TargetInstanceView>,
    #[serde(default)]
    pub instance_id: Option<String>,
    #[serde(default)]
    pub directory: Option<String>,
    #[serde(default)]
    pub canonical_directory: Option<String>,
    #[serde(default)]
    pub models: Vec<TargetModelView>,
    /// Interaction kinds supported by the checked instance. Missing or empty
    /// means no interaction controls may be dispatched to this Daemon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interactions: Vec<String>,
    /// Whether the checked instance supports actively stopping an active turn.
    /// Older Daemons omit this field and therefore remain fail-closed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_interrupt: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// Chat delivery frames shared by Server and Daemon. The browser never sends
/// these frames directly; Server binds each submission to the logged-in
/// account, authorized environment, connection generation and validated target.
pub const CHAT_SUBMIT_TYPE: &str = "chat_submit";
pub const CHAT_ACK_TYPE: &str = "chat_ack";
pub const CHAT_EVENT_TYPE: &str = "chat_event";

pub const MAX_CHAT_EVENT_TEXT_BYTES: usize = 512 * 1024;
/// JSON can escape one control byte as six ASCII bytes. The remaining
/// 4 KiB covers the bounded identifiers and JSON envelope.
pub const DAEMON_WS_MAX_MESSAGE_BYTES: usize = 6 * MAX_CHAT_EVENT_TEXT_BYTES + 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSubmit {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub directory: String,
    #[serde(default)]
    pub expected_system_account: Option<String>,
    /// Server decides from persisted session/request history whether this
    /// submission may create the first native mapping. Continuations must fail
    /// closed when the Daemon has no local mapping.
    #[serde(default)]
    pub allow_create_session: bool,
    pub provider_id: String,
    pub model_id: String,
    pub variant: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAck {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub environment_id: String,
    pub session_id: String,
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    /// Capabilities advertised by a current Daemon connection. Older
    /// Daemons omit this field and therefore remain fail-closed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interactions: Vec<String>,
    /// Whether the active Daemon instance supports active turn interruption.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_interrupt: bool,
}

pub const MAX_INTERACTION_STRING_BYTES: usize = 8 * 1024;
pub const MAX_INTERACTION_EVENT_TEXT_BYTES: usize = 32 * 1024;
pub const MAX_INTERACTION_ANSWER_BYTES: usize = 32 * 1024;
pub const MAX_INTERACTION_ANSWER_SUMMARY_BYTES: usize = 256;
pub const MAX_PERMISSION_RESOURCES: usize = 64;
pub const MAX_QUESTION_FIELDS: usize = 32;
pub const MAX_QUESTION_OPTIONS: usize = 64;
pub const MAX_INTERACTION_ID_CHARS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionResource {
    pub raw: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside_workspace: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionField {
    pub key: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub custom: bool,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionKind {
    Permission,
    Question,
}

impl InteractionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionDecision {
    Once,
    Reject,
    Reply,
    Cancel,
}

impl InteractionDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Reject => "reject",
            Self::Reply => "reply",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionOutcome {
    Applied,
    NotPending,
    Expired,
    Unsupported,
    Unauthorized,
    Conflict,
    Failed,
}

impl InteractionOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::NotPending => "not_pending",
            Self::Expired => "expired",
            Self::Unsupported => "unsupported",
            Self::Unauthorized => "unauthorized",
            Self::Conflict => "conflict",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionResolutionState {
    Applied,
    Expired,
    NotPending,
    Failed,
    Uncertain,
}

impl InteractionResolutionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Expired => "expired",
            Self::NotPending => "not_pending",
            Self::Failed => "failed",
            Self::Uncertain => "uncertain",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InteractionAnswerValue {
    Text(String),
    Options(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChatEventData {
    Status {
        status: String,
    },
    Delta {
        message_id: String,
        delta: String,
    },
    Text {
        message_id: String,
        text: String,
    },
    Tool {
        message_id: String,
        tool_call_id: String,
        #[serde(default)]
        name: Option<String>,
        state: String,
    },
    Permission {
        permission_id: String,
        action: String,
        #[serde(default)]
        resources: Vec<PermissionResource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_tool: Option<String>,
        #[serde(default)]
        working_directory: String,
        #[serde(default)]
        options: Vec<String>,
    },
    Question {
        form_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        cancellable: bool,
        #[serde(default)]
        unsupported: bool,
        fields: Vec<QuestionField>,
    },
    InteractionClaimed {
        interaction_kind: InteractionKind,
        item_id: String,
        by: String,
    },
    InteractionResolved {
        interaction_kind: InteractionKind,
        item_id: String,
        state: InteractionResolutionState,
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<InteractionDecision>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer_summary: Option<String>,
    },
    /// Server-authoritative marker persisted when a stop request was accepted
    /// for delivery to the Daemon. Daemons may not send this kind.
    StopRequested,
    /// Server-authoritative marker persisted when forwarding or acknowledging
    /// a stop request failed before any terminal confirmation.
    StopFailed {
        error: String,
    },
    Terminal {
        status: String,
        #[serde(default)]
        error: Option<String>,
    },
}

pub const CHAT_INTERACTION_REPLY_TYPE: &str = "chat_interaction_reply";
pub const CHAT_INTERACTION_ACK_TYPE: &str = "chat_interaction_ack";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatInteractionReply {
    #[serde(rename = "type")]
    pub message_type: String,
    pub interaction_id: String,
    pub request_id: String,
    pub session_id: String,
    pub environment_id: String,
    pub expected_system_account: String,
    pub kind: InteractionKind,
    pub decision: InteractionDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<std::collections::BTreeMap<String, InteractionAnswerValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatInteractionAck {
    #[serde(rename = "type")]
    pub message_type: String,
    pub interaction_id: String,
    pub request_id: String,
    pub session_id: String,
    pub environment_id: String,
    pub expected_system_account: String,
    pub kind: InteractionKind,
    pub decision: InteractionDecision,
    pub ok: bool,
    pub outcome: InteractionOutcome,
}

pub const CHAT_STOP_TYPE: &str = "chat_stop";
pub const CHAT_STOP_ACK_TYPE: &str = "chat_stop_ack";

/// Result of forwarding a stop request to the upstream agent. `accepted` only
/// means the interrupt call was forwarded; the turn becomes interrupted only
/// when a later whitelist `terminal(interrupted)` event confirms it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopOutcome {
    Accepted,
    NotActive,
    Unauthorized,
    Conflict,
    Failed,
}

impl StopOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::NotActive => "not_active",
            Self::Unauthorized => "unauthorized",
            Self::Conflict => "conflict",
            Self::Failed => "failed",
        }
    }
}

/// Server -> Daemon stop request bound to one active turn and the current
/// connection generation. The Daemon must re-check every binding field before
/// calling the upstream interrupt endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatStop {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub session_id: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub expected_system_account: String,
}

/// Daemon -> Server acknowledgement echoing the complete stop binding. `ok`
/// only records that the stop was received/forwarded, never that the task has
/// already become interrupted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatStopAck {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub session_id: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub expected_system_account: String,
    pub ok: bool,
    pub outcome: StopOutcome,
}

fn valid_interaction_id(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_INTERACTION_ID_CHARS
        && !value.chars().any(char::is_control)
}

fn bounded_interaction_text(value: &str, max_bytes: usize) -> bool {
    value.len() <= max_bytes
        && !value
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
}

fn account_event_text(total: &mut usize, value: &str) -> bool {
    if !bounded_interaction_text(value, MAX_INTERACTION_STRING_BYTES) {
        return false;
    }
    *total = total.saturating_add(value.len());
    *total <= MAX_INTERACTION_EVENT_TEXT_BYTES
}

fn valid_answer(answer: &std::collections::BTreeMap<String, InteractionAnswerValue>) -> bool {
    let mut total = 0usize;
    for (key, value) in answer {
        if !valid_interaction_id(key)
            || !bounded_interaction_text(key, MAX_INTERACTION_STRING_BYTES)
        {
            return false;
        }
        total = total.saturating_add(key.len());
        match value {
            InteractionAnswerValue::Text(text) => {
                if !bounded_interaction_text(text, MAX_INTERACTION_STRING_BYTES) {
                    return false;
                }
                total = total.saturating_add(text.len());
            }
            InteractionAnswerValue::Options(options) => {
                if options.len() > MAX_QUESTION_OPTIONS {
                    return false;
                }
                for option in options {
                    if !bounded_interaction_text(option, MAX_INTERACTION_STRING_BYTES) {
                        return false;
                    }
                    total = total.saturating_add(option.len());
                }
            }
        }
        if total > MAX_INTERACTION_ANSWER_BYTES {
            return false;
        }
    }
    true
}

fn valid_interaction_binding(
    interaction_id: &str,
    request_id: &str,
    session_id: &str,
    environment_id: &str,
    expected_system_account: &str,
) -> bool {
    valid_interaction_id(interaction_id)
        && valid_interaction_id(request_id)
        && valid_interaction_id(session_id)
        && valid_interaction_id(environment_id)
        && valid_interaction_id(expected_system_account)
}

fn valid_kind_decision(kind: InteractionKind, decision: InteractionDecision) -> bool {
    matches!(
        (kind, decision),
        (
            InteractionKind::Permission,
            InteractionDecision::Once | InteractionDecision::Reject
        ) | (
            InteractionKind::Question,
            InteractionDecision::Reply | InteractionDecision::Cancel
        )
    )
}

pub fn validate_interaction_reply(reply: &ChatInteractionReply) -> bool {
    if reply.message_type != CHAT_INTERACTION_REPLY_TYPE
        || !valid_interaction_binding(
            &reply.interaction_id,
            &reply.request_id,
            &reply.session_id,
            &reply.environment_id,
            &reply.expected_system_account,
        )
        || !valid_kind_decision(reply.kind, reply.decision)
    {
        return false;
    }
    let message_valid = reply
        .message
        .as_deref()
        .is_none_or(|message| bounded_interaction_text(message, MAX_INTERACTION_STRING_BYTES));
    if !message_valid {
        return false;
    }
    match (reply.kind, reply.decision) {
        (InteractionKind::Permission, InteractionDecision::Once) => {
            reply.answer.is_none() && reply.message.is_none()
        }
        (InteractionKind::Permission, InteractionDecision::Reject)
        | (InteractionKind::Question, InteractionDecision::Cancel) => reply.answer.is_none(),
        (InteractionKind::Question, InteractionDecision::Reply) => {
            reply.message.is_none() && reply.answer.as_ref().is_some_and(valid_answer)
        }
        _ => false,
    }
}

pub fn validate_interaction_ack(ack: &ChatInteractionAck) -> bool {
    ack.message_type == CHAT_INTERACTION_ACK_TYPE
        && valid_interaction_binding(
            &ack.interaction_id,
            &ack.request_id,
            &ack.session_id,
            &ack.environment_id,
            &ack.expected_system_account,
        )
        && valid_kind_decision(ack.kind, ack.decision)
        && ack.ok == matches!(ack.outcome, InteractionOutcome::Applied)
}

fn valid_stop_binding(
    request_id: &str,
    session_id: &str,
    environment_id: &str,
    connection_generation: u64,
    expected_system_account: &str,
) -> bool {
    connection_generation > 0
        && valid_interaction_id(request_id)
        && valid_interaction_id(session_id)
        && valid_interaction_id(environment_id)
        && valid_interaction_id(expected_system_account)
}

pub fn validate_chat_stop(stop: &ChatStop) -> bool {
    stop.message_type == CHAT_STOP_TYPE
        && valid_stop_binding(
            &stop.request_id,
            &stop.session_id,
            &stop.environment_id,
            stop.connection_generation,
            &stop.expected_system_account,
        )
}

pub fn validate_chat_stop_ack(ack: &ChatStopAck) -> bool {
    ack.message_type == CHAT_STOP_ACK_TYPE
        && valid_stop_binding(
            &ack.request_id,
            &ack.session_id,
            &ack.environment_id,
            ack.connection_generation,
            &ack.expected_system_account,
        )
        && ack.ok == matches!(ack.outcome, StopOutcome::Accepted)
}

/// Validate the bounded, sanitized interaction event payloads shared with Server.
/// Server-generated claimed/resolved events are included so their wire shape has
/// the same limits; Daemon inbound handling separately excludes those kinds.
pub fn validate_interaction_event(data: &ChatEventData) -> bool {
    let mut total = 0usize;
    match data {
        ChatEventData::Permission {
            permission_id,
            action,
            resources,
            message,
            source_tool,
            working_directory,
            options,
        } => {
            if !valid_interaction_id(permission_id)
                || !matches!(
                    action.as_str(),
                    "read"
                        | "write"
                        | "edit"
                        | "patch"
                        | "delete"
                        | "command"
                        | "webfetch"
                        | "unknown"
                )
                || resources.len() > MAX_PERMISSION_RESOURCES
                || options != &["once".to_owned(), "reject".to_owned()]
                || !account_event_text(&mut total, permission_id)
                || !account_event_text(&mut total, action)
                || !account_event_text(&mut total, working_directory)
                || working_directory.is_empty()
            {
                return false;
            }
            for resource in resources {
                if resource.raw.is_empty()
                    || !account_event_text(&mut total, &resource.raw)
                    || resource.outside_workspace == Some(false) && resource.resolved.is_none()
                {
                    return false;
                }
                if let Some(resolved) = &resource.resolved
                    && (resolved.is_empty() || !account_event_text(&mut total, resolved))
                {
                    return false;
                }
            }
            for text in [message, source_tool].into_iter().flatten() {
                if !account_event_text(&mut total, text) {
                    return false;
                }
            }
            true
        }
        ChatEventData::Question {
            form_id,
            title,
            description,
            unsupported,
            fields,
            ..
        } => {
            if !valid_interaction_id(form_id)
                || fields.len() > MAX_QUESTION_FIELDS
                || !account_event_text(&mut total, form_id)
            {
                return false;
            }
            for text in [title, description].into_iter().flatten() {
                if !account_event_text(&mut total, text) {
                    return false;
                }
            }
            let mut keys = std::collections::HashSet::new();
            for field in fields {
                if !valid_interaction_id(&field.key)
                    || !keys.insert(&field.key)
                    || field.options.len() > MAX_QUESTION_OPTIONS
                    || !matches!(field.kind.as_str(), "string" | "multiselect") && !unsupported
                    || !account_event_text(&mut total, &field.key)
                    || !account_event_text(&mut total, &field.kind)
                {
                    return false;
                }
                for text in [&field.title, &field.description].into_iter().flatten() {
                    if !account_event_text(&mut total, text) {
                        return false;
                    }
                }
                let mut values = std::collections::HashSet::new();
                for option in &field.options {
                    if !values.insert(&option.value)
                        || !account_event_text(&mut total, &option.value)
                        || !account_event_text(&mut total, &option.label)
                    {
                        return false;
                    }
                    if let Some(description) = &option.description
                        && !account_event_text(&mut total, description)
                    {
                        return false;
                    }
                }
            }
            true
        }
        ChatEventData::InteractionClaimed { item_id, by, .. } => {
            valid_interaction_id(item_id)
                && valid_interaction_id(by)
                && account_event_text(&mut total, item_id)
                && account_event_text(&mut total, by)
        }
        ChatEventData::InteractionResolved {
            interaction_kind,
            item_id,
            outcome,
            decision,
            answer_summary,
            ..
        } => {
            valid_interaction_id(item_id)
                && matches!(
                    outcome.as_str(),
                    "applied"
                        | "not_pending"
                        | "expired"
                        | "unsupported"
                        | "unauthorized"
                        | "conflict"
                        | "failed"
                        | "timeout"
                )
                && decision.is_none_or(|value| valid_kind_decision(*interaction_kind, value))
                && answer_summary.as_deref().is_none_or(|summary| {
                    bounded_interaction_text(summary, MAX_INTERACTION_ANSWER_SUMMARY_BYTES)
                })
                && account_event_text(&mut total, item_id)
        }
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEventFrame {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub environment_id: String,
    pub session_id: String,
    pub event: ChatEventData,
}

#[cfg(test)]
mod interaction_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn permission_event() -> ChatEventData {
        ChatEventData::Permission {
            permission_id: "per_1".into(),
            action: "write".into(),
            resources: vec![PermissionResource {
                raw: "src/main.rs".into(),
                resolved: Some("/work/src/main.rs".into()),
                outside_workspace: Some(false),
            }],
            message: Some("Write the requested file".into()),
            source_tool: Some("call_1".into()),
            working_directory: "/work".into(),
            options: vec!["once".into(), "reject".into()],
        }
    }

    fn reply(decision: InteractionDecision) -> ChatInteractionReply {
        ChatInteractionReply {
            message_type: CHAT_INTERACTION_REPLY_TYPE.into(),
            interaction_id: "permission:per_1".into(),
            request_id: "req_interaction_0001".into(),
            session_id: "clw_ses_interaction".into(),
            environment_id: "env_interaction".into(),
            expected_system_account: "alice".into(),
            kind: InteractionKind::Permission,
            decision,
            answer: None,
            message: None,
        }
    }

    #[test]
    fn protocol_interaction_frames_enforce_whitelist_and_size_bounds() {
        let event = permission_event();
        assert!(validate_interaction_event(&event));
        let mut unknown_action = event.clone();
        if let ChatEventData::Permission {
            action, resources, ..
        } = &mut unknown_action
        {
            *action = "unknown".into();
            resources[0].resolved = None;
            resources[0].outside_workspace = None;
        }
        assert!(validate_interaction_event(&unknown_action));
        let encoded = serde_json::to_string(&event).unwrap();
        assert_eq!(
            serde_json::from_str::<ChatEventData>(&encoded).unwrap(),
            event
        );
        let mut outside = permission_event();
        {
            let ChatEventData::Permission { resources, .. } = &mut outside else {
                unreachable!()
            };
            resources[0].resolved = None;
            resources[0].outside_workspace = Some(true);
        }
        assert!(validate_interaction_event(&outside));
        {
            let ChatEventData::Permission { resources, .. } = &mut outside else {
                unreachable!()
            };
            resources[0].outside_workspace = Some(false);
        }
        assert!(!validate_interaction_event(&outside));

        let mut too_many = permission_event();
        let ChatEventData::Permission { resources, .. } = &mut too_many else {
            unreachable!()
        };
        *resources = (0..=MAX_PERMISSION_RESOURCES)
            .map(|index| PermissionResource {
                raw: format!("file-{index}"),
                resolved: None,
                outside_workspace: None,
            })
            .collect();
        assert!(!validate_interaction_event(&too_many));

        let mut long_text = permission_event();
        let ChatEventData::Permission { resources, .. } = &mut long_text else {
            unreachable!()
        };
        resources[0].raw = "x".repeat(MAX_INTERACTION_STRING_BYTES + 1);
        assert!(!validate_interaction_event(&long_text));

        let question = ChatEventData::Question {
            form_id: "frm_1".into(),
            title: Some("Choose".into()),
            description: None,
            cancellable: true,
            unsupported: false,
            fields: vec![QuestionField {
                key: "color".into(),
                kind: "string".into(),
                title: Some("Color".into()),
                description: None,
                required: true,
                custom: false,
                options: vec![QuestionOption {
                    value: "blue".into(),
                    label: "Blue".into(),
                    description: None,
                }],
            }],
        };
        assert!(validate_interaction_event(&question));
        let mut unknown_field = question.clone();
        {
            let ChatEventData::Question { fields, .. } = &mut unknown_field else {
                unreachable!()
            };
            fields[0].kind = "external".into();
        }
        assert!(!validate_interaction_event(&unknown_field));
        let ChatEventData::Question { unsupported, .. } = &mut unknown_field else {
            unreachable!()
        };
        *unsupported = true;
        assert!(validate_interaction_event(&unknown_field));

        let mut too_many_fields = question.clone();
        let ChatEventData::Question { fields, .. } = &mut too_many_fields else {
            unreachable!()
        };
        *fields = (0..=MAX_QUESTION_FIELDS)
            .map(|index| QuestionField {
                key: format!("field_{index}"),
                kind: "string".into(),
                title: None,
                description: None,
                required: false,
                custom: true,
                options: Vec::new(),
            })
            .collect();
        assert!(!validate_interaction_event(&too_many_fields));
        let mut too_many_options = question.clone();
        let ChatEventData::Question { fields, .. } = &mut too_many_options else {
            unreachable!()
        };
        fields[0].options = (0..=MAX_QUESTION_OPTIONS)
            .map(|index| QuestionOption {
                value: format!("option_{index}"),
                label: format!("Option {index}"),
                description: None,
            })
            .collect();
        assert!(!validate_interaction_event(&too_many_options));
        let resolved = ChatEventData::InteractionResolved {
            interaction_kind: InteractionKind::Question,
            item_id: "frm_1".into(),
            state: InteractionResolutionState::Applied,
            outcome: "applied".into(),
            decision: Some(InteractionDecision::Reply),
            answer_summary: Some("x".repeat(MAX_INTERACTION_ANSWER_SUMMARY_BYTES + 1)),
        };
        assert!(!validate_interaction_event(&resolved));

        let once = reply(InteractionDecision::Once);
        assert!(validate_interaction_reply(&once));
        let always = serde_json::to_string(&once)
            .unwrap()
            .replace("\"decision\":\"once\"", "\"decision\":\"always\"");
        assert!(serde_json::from_str::<ChatInteractionReply>(&always).is_err());
        let mut mismatched = once.clone();
        mismatched.kind = InteractionKind::Question;
        assert!(!validate_interaction_reply(&mismatched));

        let mut answer = BTreeMap::new();
        answer.insert("color".into(), InteractionAnswerValue::Text("blue".into()));
        let mut answered = reply(InteractionDecision::Reply);
        answered.kind = InteractionKind::Question;
        answered.answer = Some(answer);
        assert!(validate_interaction_reply(&answered));
        let mut answer_overflow = answered.clone();
        answer_overflow.answer.as_mut().unwrap().insert(
            "color".into(),
            InteractionAnswerValue::Text("x".repeat(MAX_INTERACTION_STRING_BYTES + 1)),
        );
        assert!(!validate_interaction_reply(&answer_overflow));

        let ack = ChatInteractionAck {
            message_type: CHAT_INTERACTION_ACK_TYPE.into(),
            interaction_id: once.interaction_id.clone(),
            request_id: once.request_id.clone(),
            session_id: once.session_id.clone(),
            environment_id: once.environment_id.clone(),
            expected_system_account: once.expected_system_account.clone(),
            kind: once.kind,
            decision: once.decision,
            ok: true,
            outcome: InteractionOutcome::Applied,
        };
        assert!(validate_interaction_ack(&ack));
        let mut bad_ack = ack.clone();
        bad_ack.ok = false;
        assert!(!validate_interaction_ack(&bad_ack));
        let mut oversized_ack = ack.clone();
        oversized_ack.expected_system_account = "x".repeat(MAX_INTERACTION_ID_CHARS + 1);
        assert!(!validate_interaction_ack(&oversized_ack));
    }

    #[test]
    fn protocol_stop_frames_enforce_binding_and_whitelist() {
        let stop = ChatStop {
            message_type: CHAT_STOP_TYPE.into(),
            request_id: "req_stop_protocol_001".into(),
            session_id: "clw_ses_stop".into(),
            environment_id: "env_stop".into(),
            connection_generation: 3,
            expected_system_account: "alice".into(),
        };
        assert!(validate_chat_stop(&stop));
        let encoded = serde_json::to_string(&stop).unwrap();
        assert_eq!(serde_json::from_str::<ChatStop>(&encoded).unwrap(), stop);

        let mut wrong_type = stop.clone();
        wrong_type.message_type = "chat_submit".into();
        assert!(!validate_chat_stop(&wrong_type));
        let mut zero_generation = stop.clone();
        zero_generation.connection_generation = 0;
        assert!(!validate_chat_stop(&zero_generation));
        let mut control_account = stop.clone();
        control_account.expected_system_account = "ali\nce".into();
        assert!(!validate_chat_stop(&control_account));
        let mut oversized = stop.clone();
        oversized.session_id = "s".repeat(MAX_INTERACTION_ID_CHARS + 1);
        assert!(!validate_chat_stop(&oversized));

        let ack = ChatStopAck {
            message_type: CHAT_STOP_ACK_TYPE.into(),
            request_id: stop.request_id.clone(),
            session_id: stop.session_id.clone(),
            environment_id: stop.environment_id.clone(),
            connection_generation: stop.connection_generation,
            expected_system_account: stop.expected_system_account.clone(),
            ok: true,
            outcome: StopOutcome::Accepted,
        };
        assert!(validate_chat_stop_ack(&ack));
        let mut impossible_ok = ack.clone();
        impossible_ok.outcome = StopOutcome::NotActive;
        assert!(!validate_chat_stop_ack(&impossible_ok));
        let mut impossible_failure = ack.clone();
        impossible_failure.ok = false;
        impossible_failure.outcome = StopOutcome::Failed;
        assert!(validate_chat_stop_ack(&impossible_failure));
        let mut unknown_outcome = serde_json::to_value(&ack).unwrap();
        unknown_outcome["outcome"] = serde_json::json!("interrupted");
        assert!(serde_json::from_value::<ChatStopAck>(unknown_outcome).is_err());
        let mut unknown_field = serde_json::to_value(&stop).unwrap();
        unknown_field["unexpected"] = serde_json::json!(true);
        // Unknown wire fields stay ignored for forward compatibility; the
        // explicit binding fields remain strictly required.
        assert!(serde_json::from_value::<ChatStop>(unknown_field).is_ok());

        assert_eq!(
            serde_json::to_value(ChatEventData::StopRequested).unwrap(),
            serde_json::json!({"kind": "stop_requested"})
        );
        assert_eq!(
            serde_json::to_value(ChatEventData::StopFailed {
                error: "not_active".into()
            })
            .unwrap(),
            serde_json::json!({"kind": "stop_failed", "error": "not_active"})
        );

        let old_response: TargetResponse = serde_json::from_value(serde_json::json!({
            "type": "target_response",
            "request_id": "tgt_1",
            "environment_id": "env_stop",
            "action": "check_directory",
            "ok": true
        }))
        .unwrap();
        assert!(!old_response.supports_interrupt);
        let old_ack: ChatAck = serde_json::from_value(serde_json::json!({
            "type": "chat_ack",
            "request_id": "req_stop_protocol_001",
            "environment_id": "env_stop",
            "session_id": "clw_ses_stop",
            "ok": true
        }))
        .unwrap();
        assert!(!old_ack.supports_interrupt);
    }
}
