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
