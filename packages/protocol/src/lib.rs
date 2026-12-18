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
/// instance_id, directory, canonical_directory, models and error. The request's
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
    },
    Terminal {
        status: String,
        #[serde(default)]
        error: Option<String>,
    },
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
