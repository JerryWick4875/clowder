//! Protocol identifiers and pairing messages shared by the Server and Daemon.
//!
//! Secrets such as invitation codes and daemon credentials are never placed in
//! URL paths or query strings; they travel only in HTTPS request bodies or the
//! WebSocket `Authorization` header.

use serde::{Deserialize, Serialize};

pub mod candidate;
pub mod review;
pub use review::*;
pub mod commit;
pub mod push;
pub use commit::*;
pub use push::*;
mod strict_json;
pub use candidate::*;
pub mod patch;
pub mod worktree;
pub use patch::*;
pub use strict_json::{StrictJson, StrictValue};
pub use worktree::*;

pub mod delegation;
pub use delegation::*;

/// Protocol revision reported for local diagnostics, independent of package versions.
pub const PROTOCOL_VERSION: u16 = 1;

/// HTTPS endpoints used by a Daemon while pairing.
pub const DAEMON_CLAIM_PATH: &str = "/api/daemon/pairing/claim";
pub const DAEMON_STATUS_PATH: &str = "/api/daemon/pairing/status";
pub const DAEMON_COMPLETE_PATH: &str = "/api/daemon/pairing/complete";
/// WSS endpoint used by an already paired Daemon.
pub const DAEMON_WS_PATH: &str = "/api/daemon/ws";

/// Daemon -> Server WebSocket upgrade capability declaration header.
pub const DAEMON_CAPABILITIES_HEADER: &str = "x-clowder-daemon-capabilities";
pub const DAEMON_CAPABILITY_BOT_MEMORY: &str = "bot_memory";
pub const DAEMON_CAPABILITY_BOT_PROMPT: &str = "bot_prompt";
pub const DAEMON_CAPABILITY_DELEGATION_INTERACTIONS: &str = "delegation_interactions";
pub const DAEMON_CAPABILITY_DELEGATION_SUPPLEMENT: &str = "delegation_supplement";
pub const DAEMON_CAPABILITY_CHAT_REFERENCES: &str = "chat_references";
pub const DAEMON_CAPABILITY_WINDOWS_DIRECT_CHAT: &str = "windows_direct_chat";

/// Wire spelling only. The Daemon must still verify the local volume and directory handles.
pub fn is_windows_direct_chat_directory(text: &str) -> bool {
    matches!(text.as_bytes(), [letter, b':', b'\\', ..] if letter.is_ascii_alphabetic())
        && text.len() <= 4096
        && text[3..].split('\\').all(|part| {
            let base = part
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_ascii_uppercase();
            !part.is_empty()
                && !part.ends_with([' ', '.'])
                && !part.contains(['/', ':', '?', '*', '"', '<', '>', '|'])
                && !part.chars().any(char::is_control)
                && !matches!(
                    base.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                )
                && !base
                    .strip_prefix("COM")
                    .or_else(|| base.strip_prefix("LPT"))
                    .is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
        })
}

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
    /// Optional Server-assigned connection generation for this WebSocket
    /// session. New Servers populate a positive generation so the Daemon can
    /// gate `chat_event_ack` and sync frames to the active Server generation
    /// even when `sync_required` is false. Older Servers omit this field and
    /// older Daemons ignore unknown fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_generation: Option<u64>,
    /// When true, the Server will immediately follow with one or more
    /// `chat_sync_request` frames so the Daemon can pause live event emission
    /// until buffered events are replayed in order. Older Daemons ignore this
    /// field and older Servers omit it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sync_required: bool,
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

/// Built-in Agent tool identifiers shared by Daemon, Server and Web (#92).
pub const TOOL_OPENCODE: &str = "opencode";
pub const TOOL_CODEX: &str = "codex";
pub const TOOL_HERMES: &str = "hermes";

/// The single `(tool, tool_label)` table every instance catalog, adapter
/// factory and HTTP projection must use. Unknown tools return `None` so
/// callers fail closed instead of scheduling by guesswork.
pub fn tool_label(tool: &str) -> Option<&'static str> {
    match tool {
        TOOL_OPENCODE => Some("OpenCode"),
        TOOL_CODEX => Some("Codex"),
        TOOL_HERMES => Some("Hermes"),
        _ => None,
    }
}

pub fn is_known_tool(tool: &str) -> bool {
    tool_label(tool).is_some()
}

/// Server -> Daemon target directory request. Every frame names the
/// environment, action and (when applicable) instance and directory so a
/// response can only satisfy the exact target it was bound to.
pub const TARGET_REQUEST_TYPE: &str = "target_request";
pub const TARGET_RESPONSE_TYPE: &str = "target_response";
pub const TARGET_CANCEL_TYPE: &str = "target_cancel";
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

/// Server -> Daemon cancellation for a started target probe. Additive on
/// `PROTOCOL_VERSION = 1`: older Daemons ignore unknown frame types and newer
/// Daemons ignore cancels for unknown requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetCancel {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub environment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_generation: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetInstanceView {
    pub id: String,
    pub tool: String,
    pub tool_label: String,
    pub system_account: String,
    pub status: String,
    /// Whether this instance advertises delegation capability. Older Daemons
    /// omit this field and fail closed as `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_delegation: bool,
    /// Separate from the eight delegation capabilities. Only a successful
    /// check_directory can authorize a prompt for this specific target.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_bot_prompt: bool,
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

/// Hard limits of the tri-state capability projection. Additive to
/// `PROTOCOL_VERSION = 1`; every breach collapses the projection to `blocked`.
pub const MAX_CAPABILITY_STRING_CHARS: usize = 128;
pub const MAX_CONFIG_VALUE_CHARS: usize = 512;
pub const MAX_CONFIG_OPTIONS: usize = 32;
pub const MAX_CONFIG_OPTION_CHOICES: usize = 64;
pub const MAX_CONFIG_OPTION_LABEL_CHARS: usize = 128;
pub const MAX_CONFIG_OPTION_DESCRIPTION_CHARS: usize = 512;
/// Interaction kinds a projection can describe: `permission` and `question`.
pub const MAX_INTERACTION_CAPABILITIES: usize = 2;

/// Tri-state capability. `Blocked` means missing evidence, a failed probe or a
/// stale connection generation; consumers must hide or refuse the control.
/// Unknown wire values deserialize to `Blocked` so a newer Daemon can never
/// widen what this Server accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    Supported,
    Unsupported,
    #[serde(other)]
    Blocked,
}

impl CapabilityState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Unsupported => "unsupported",
            Self::Blocked => "blocked",
        }
    }

    /// Map a confirmed boolean capability bit onto the tri-state.
    pub fn from_confirmed(confirmed: bool) -> Self {
        if confirmed {
            Self::Supported
        } else {
            Self::Unsupported
        }
    }
}

/// Where a capability state's evidence came from. Unknown wire values
/// deserialize to `Unknown`, which can only accompany a `Blocked` state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySource {
    Probe,
    AdapterProjection,
    #[serde(other)]
    Unknown,
}

impl CapabilitySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::AdapterProjection => "adapter_projection",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigOptionSource {
    Native,
    AdapterProjection,
}

/// One tri-state capability entry. Generation lives on the projection, never
/// on the entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityEntry {
    pub state: CapabilityState,
    pub source: CapabilitySource,
}

impl Default for CapabilityEntry {
    fn default() -> Self {
        Self::BLOCKED
    }
}

impl CapabilityEntry {
    pub const BLOCKED: Self = Self {
        state: CapabilityState::Blocked,
        source: CapabilitySource::Unknown,
    };

    /// Confirmed by a live probe or projected by the adapter.
    pub fn confirmed(confirmed: bool, source: CapabilitySource) -> Self {
        Self {
            state: CapabilityState::from_confirmed(confirmed),
            source,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOptionChoiceProjection {
    pub value: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOptionProjection {
    pub id: String,
    pub label: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_value: Option<String>,
    #[serde(default)]
    pub choices: Vec<ConfigOptionChoiceProjection>,
    pub source: ConfigOptionSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionCapabilityEntries {
    pub permission: CapabilityEntry,
    pub question: CapabilityEntry,
}

impl InteractionCapabilityEntries {
    pub const BLOCKED: Self = Self {
        permission: CapabilityEntry::BLOCKED,
        question: CapabilityEntry::BLOCKED,
    };

    /// Supported interaction kinds in the stable wire order.
    pub fn supported_kinds(&self) -> Vec<String> {
        let mut kinds = Vec::with_capacity(MAX_INTERACTION_CAPABILITIES);
        if self.permission.state == CapabilityState::Supported {
            kinds.push("permission".to_owned());
        }
        if self.question.state == CapabilityState::Supported {
            kinds.push("question".to_owned());
        }
        kinds
    }
}

/// Tool-neutral capability projection shared by `TargetResponse`, `ChatAck`
/// and `ChatSyncSessionStatus`. Carries no native IDs, stderr, raw payloads,
/// URLs or credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetCapabilityProjection {
    pub tool: String,
    pub instance_id: String,
    pub connection_generation: u64,
    pub interactions: InteractionCapabilityEntries,
    pub supports_interrupt: CapabilityEntry,
    pub supports_history_replay: CapabilityEntry,
    pub supports_permission_reject_message: CapabilityEntry,
    pub supports_steer: CapabilityEntry,
    pub supports_tool_injection: CapabilityEntry,
    pub supports_config_options: CapabilityEntry,
    #[serde(default)]
    pub config_options: Vec<ConfigOptionProjection>,
}

impl TargetCapabilityProjection {
    /// All-blocked projection for unknown, failed, stale or unprobed targets.
    pub fn blocked(tool: &str, instance_id: &str, connection_generation: u64) -> Self {
        Self {
            tool: tool.to_owned(),
            instance_id: instance_id.to_owned(),
            connection_generation,
            interactions: InteractionCapabilityEntries::BLOCKED,
            supports_interrupt: CapabilityEntry::BLOCKED,
            supports_history_replay: CapabilityEntry::BLOCKED,
            supports_permission_reject_message: CapabilityEntry::BLOCKED,
            supports_steer: CapabilityEntry::BLOCKED,
            supports_tool_injection: CapabilityEntry::BLOCKED,
            supports_config_options: CapabilityEntry::BLOCKED,
            config_options: Vec::new(),
        }
    }

    pub fn is_blocked(&self) -> bool {
        *self == Self::blocked(&self.tool, &self.instance_id, self.connection_generation)
    }

    /// True only when every entry carries a definitive state with evidence.
    pub fn is_fully_confirmed(&self) -> bool {
        let definitive = |entry: &CapabilityEntry| {
            matches!(
                entry.state,
                CapabilityState::Supported | CapabilityState::Unsupported
            ) && entry.source != CapabilitySource::Unknown
        };
        definitive(&self.interactions.permission)
            && definitive(&self.interactions.question)
            && definitive(&self.supports_interrupt)
            && definitive(&self.supports_history_replay)
            && definitive(&self.supports_permission_reject_message)
            && definitive(&self.supports_steer)
            && definitive(&self.supports_tool_injection)
            && definitive(&self.supports_config_options)
    }
}

fn valid_capability_string(value: &str, max_chars: usize) -> bool {
    !value.is_empty()
        && value.chars().count() <= max_chars
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn valid_capability_entry(entry: &CapabilityEntry) -> bool {
    match entry.state {
        // A definitive state needs evidence; `unknown` cannot back a claim.
        CapabilityState::Supported | CapabilityState::Unsupported => {
            entry.source != CapabilitySource::Unknown
        }
        CapabilityState::Blocked => true,
    }
}

/// Structural validation of a projection received on the wire, bound to the
/// frame it travels in. Array limits, duplicate ids/choices, invalid enums
/// (already folded to `Blocked`/`Unknown`) and generation or instance
/// mismatch all fail closed.
pub fn validate_target_capability_projection(
    projection: &TargetCapabilityProjection,
    expected_instance_id: &str,
    expected_generation: u64,
) -> bool {
    if !is_known_tool(&projection.tool)
        || !is_valid_instance_id(&projection.instance_id)
        || projection.instance_id != expected_instance_id
        || projection.connection_generation == 0
        || projection.connection_generation != expected_generation
        || !valid_capability_entry(&projection.interactions.permission)
        || !valid_capability_entry(&projection.interactions.question)
        || !valid_capability_entry(&projection.supports_interrupt)
        || !valid_capability_entry(&projection.supports_history_replay)
        || !valid_capability_entry(&projection.supports_permission_reject_message)
        || !valid_capability_entry(&projection.supports_steer)
        || !valid_capability_entry(&projection.supports_tool_injection)
        || !valid_capability_entry(&projection.supports_config_options)
        || projection.config_options.len() > MAX_CONFIG_OPTIONS
        || (projection.supports_config_options.state != CapabilityState::Supported
            && !projection.config_options.is_empty())
    {
        return false;
    }
    let mut seen_ids = std::collections::HashSet::new();
    for option in &projection.config_options {
        if !valid_capability_string(&option.id, MAX_CAPABILITY_STRING_CHARS)
            || !seen_ids.insert(option.id.as_str())
            || !valid_capability_string(&option.label, MAX_CONFIG_OPTION_LABEL_CHARS)
            || !valid_capability_string(&option.kind, MAX_CAPABILITY_STRING_CHARS)
            || option
                .current_value
                .as_deref()
                .is_some_and(|value| !valid_capability_string(value, MAX_CONFIG_VALUE_CHARS))
            || option.choices.len() > MAX_CONFIG_OPTION_CHOICES
        {
            return false;
        }
        let mut seen_values = std::collections::HashSet::new();
        for choice in &option.choices {
            if !valid_capability_string(&choice.value, MAX_CAPABILITY_STRING_CHARS)
                || !seen_values.insert(choice.value.as_str())
                || !valid_capability_string(&choice.label, MAX_CAPABILITY_STRING_CHARS)
                || choice.description.chars().count() > MAX_CONFIG_OPTION_DESCRIPTION_CHARS
                || choice.description.trim() != choice.description
                || choice.description.chars().any(char::is_control)
            {
                return false;
            }
        }
    }
    true
}

/// Bounded reason why a present `TargetResponse.capabilities` field failed
/// wire parsing or validation. Never retains arbitrary raw payload text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityParseErrorKind {
    NullValue,
    WrongType,
    MalformedShape,
    ValidationFailed,
}

/// Bounded diagnostic for `TargetCapabilitiesWire::PresentInvalid`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityProjectionInvalid {
    pub raw_present: bool,
    pub parse_error_kind: CapabilityParseErrorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// Tri-state parse result for `TargetResponse.capabilities` on the wire.
/// Preserves the distinction between `Absent` (legacy Daemon compatibility
/// path) and `PresentInvalid` (must fail closed, never falling back to cache).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetCapabilitiesWire {
    Absent,
    PresentValid(TargetCapabilityProjection),
    PresentInvalid(CapabilityProjectionInvalid),
}

impl TargetCapabilitiesWire {
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    pub fn is_present_invalid(&self) -> bool {
        matches!(self, Self::PresentInvalid(_))
    }

    pub fn as_valid(&self) -> Option<&TargetCapabilityProjection> {
        match self {
            Self::PresentValid(projection) => Some(projection),
            Self::Absent | Self::PresentInvalid(_) => None,
        }
    }
}

/// `TargetResponse` paired with the exact wire tri-state of its `capabilities`
/// field. Server WSS ingress and `TargetBroker` use this wrapper so malformed
/// or unknown-shaped projections are never silently normalized into `Absent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetResponseWire {
    pub response: TargetResponse,
    pub capabilities_wire: TargetCapabilitiesWire,
}

impl TargetResponseWire {
    /// Lift an already-constructed `TargetResponse` (e.g. from unit tests) into
    /// a tri-state wire wrapper.
    pub fn from_response(response: TargetResponse) -> Self {
        let capabilities_wire = match response.capabilities.clone() {
            Some(projection) => TargetCapabilitiesWire::PresentValid(projection),
            None => TargetCapabilitiesWire::Absent,
        };
        Self {
            response,
            capabilities_wire,
        }
    }

    /// Projection visible to consumers: `None` for `!ok` or non-`PresentValid`.
    pub fn effective_capabilities(&self) -> Option<&TargetCapabilityProjection> {
        self.response
            .ok
            .then_some(self.capabilities_wire.as_valid())
            .flatten()
    }
}

fn validate_raw_capability_entry(value: &serde_json::Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj.len() != 2 {
        return false;
    }
    let Some(state) = obj.get("state").and_then(|v| v.as_str()) else {
        return false;
    };
    let Some(source) = obj.get("source").and_then(|v| v.as_str()) else {
        return false;
    };
    match state {
        "supported" | "unsupported" => matches!(source, "probe" | "adapter_projection"),
        "blocked" => source == "unknown",
        _ => false,
    }
}

fn validate_raw_capability_projection_shape(
    map: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    const ALLOWED_TOP_KEYS: &[&str] = &[
        "tool",
        "instance_id",
        "connection_generation",
        "interactions",
        "supports_interrupt",
        "supports_history_replay",
        "supports_permission_reject_message",
        "supports_steer",
        "supports_tool_injection",
        "supports_config_options",
        "config_options",
    ];
    for key in map.keys() {
        if !ALLOWED_TOP_KEYS.contains(&key.as_str()) {
            return false;
        }
    }
    let Some(interactions) = map.get("interactions").and_then(|v| v.as_object()) else {
        return false;
    };
    if interactions.len() != 2
        || !interactions
            .get("permission")
            .is_some_and(validate_raw_capability_entry)
        || !interactions
            .get("question")
            .is_some_and(validate_raw_capability_entry)
    {
        return false;
    }
    for key in [
        "supports_interrupt",
        "supports_history_replay",
        "supports_permission_reject_message",
        "supports_steer",
        "supports_tool_injection",
        "supports_config_options",
    ] {
        if !map.get(key).is_some_and(validate_raw_capability_entry) {
            return false;
        }
    }
    true
}

/// Parse a `TargetResponse` JSON value while preserving the tri-state wire
/// semantics of `capabilities`: `Absent`, `PresentValid`, or `PresentInvalid`.
pub fn parse_target_response_value(
    value: serde_json::Value,
) -> Result<TargetResponseWire, serde_json::Error> {
    let Some(mut obj) = value.as_object().cloned() else {
        // Delegate to `TargetResponse` so serde produces its standard error.
        let response: TargetResponse = serde_json::from_value(value)?;
        return Ok(TargetResponseWire::from_response(response));
    };
    // Only literal true can enable prompt delivery, including on mixed versions.
    if obj
        .get("supports_bot_prompt")
        .is_some_and(|value| !value.is_boolean())
    {
        obj.remove("supports_bot_prompt");
    }
    let bounded_request_id = obj
        .get("request_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
        .map(str::to_owned);
    let capabilities_wire = match obj.remove("capabilities") {
        None => TargetCapabilitiesWire::Absent,
        Some(serde_json::Value::Null) => {
            TargetCapabilitiesWire::PresentInvalid(CapabilityProjectionInvalid {
                raw_present: true,
                parse_error_kind: CapabilityParseErrorKind::NullValue,
                request_id: bounded_request_id,
            })
        }
        Some(serde_json::Value::Object(cap_map)) => {
            if !validate_raw_capability_projection_shape(&cap_map) {
                TargetCapabilitiesWire::PresentInvalid(CapabilityProjectionInvalid {
                    raw_present: true,
                    parse_error_kind: CapabilityParseErrorKind::MalformedShape,
                    request_id: bounded_request_id,
                })
            } else {
                match serde_json::from_value::<TargetCapabilityProjection>(
                    serde_json::Value::Object(cap_map),
                ) {
                    Ok(projection) => TargetCapabilitiesWire::PresentValid(projection),
                    Err(_) => TargetCapabilitiesWire::PresentInvalid(CapabilityProjectionInvalid {
                        raw_present: true,
                        parse_error_kind: CapabilityParseErrorKind::MalformedShape,
                        request_id: bounded_request_id,
                    }),
                }
            }
        }
        Some(_) => TargetCapabilitiesWire::PresentInvalid(CapabilityProjectionInvalid {
            raw_present: true,
            parse_error_kind: CapabilityParseErrorKind::WrongType,
            request_id: bounded_request_id,
        }),
    };
    let mut response: TargetResponse = serde_json::from_value(serde_json::Value::Object(obj))?;
    response.capabilities = capabilities_wire.as_valid().cloned();
    Ok(TargetResponseWire {
        response,
        capabilities_wire,
    })
}

/// Parse a `TargetResponse` JSON string while preserving tri-state `capabilities`.
pub fn parse_target_response(text: &str) -> Result<TargetResponseWire, serde_json::Error> {
    parse_target_response_value(serde_json::from_str::<StrictValue>(text)?.into_inner())
}

/// Deserialize the optional projection field tolerantly on standalone
/// `TargetResponse` values. Server ingress must use `parse_target_response`
/// to distinguish `Absent` from `PresentInvalid`.
fn deserialize_optional_capability_projection<'de, D>(
    deserializer: D,
) -> Result<Option<TargetCapabilityProjection>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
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
    /// Whether the checked instance supports delegation execution. Older
    /// Daemons omit this field and therefore remain fail-closed (`false`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_delegation: bool,
    /// Separate from the eight delegation capabilities. Only a successful
    /// check_directory can authorize a prompt for this specific target.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_bot_prompt: bool,
    /// Opaque identity for the verified memory implementation on this target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_memory_proof: Option<String>,
    /// Tri-state capability projection for `check_directory`. Omitted by older
    /// Daemons and by every `!ok` response; consumers project `blocked`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_capability_projection"
    )]
    pub capabilities: Option<TargetCapabilityProjection>,
    #[serde(default)]
    pub error: Option<String>,
}

impl TargetResponse {
    /// Projection visible to consumers: `None` for every `!ok` response so a
    /// failed probe can never advertise capabilities.
    pub fn effective_capabilities(&self) -> Option<&TargetCapabilityProjection> {
        self.ok.then_some(self.capabilities.as_ref()).flatten()
    }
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

pub const MAX_BOT_PROMPT_BYTES: usize = 4096;

pub fn valid_bot_prompt(prompt: &str) -> bool {
    prompt.len() <= MAX_BOT_PROMPT_BYTES && !prompt.contains('\0')
}

fn deserialize_bot_prompt<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<String>, D::Error> {
    // A missing field is compatible, an explicit null is not a string.
    String::deserialize(input).map(Some)
}

fn empty_prompt(value: &Option<String>) -> bool {
    value.as_deref().is_none_or(str::is_empty)
}

fn deserialize_delegation_generation<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<u64>, D::Error> {
    std::num::NonZeroU64::deserialize(input).map(|generation| Some(generation.get()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotMemoryMode {
    Native,
    Off,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotMemory {
    pub mode: BotMemoryMode,
    pub scope: String,
    pub proof: String,
}

impl BotMemory {
    pub fn is_valid(&self) -> bool {
        [&self.scope, &self.proof].into_iter().all(|key| {
            key.len() == 64
                && key
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSubmit {
    /// Set only for a queued delegation supplement on the negotiated connection.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_delegation_generation"
    )]
    pub delegation_generation: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "empty_prompt",
        deserialize_with = "deserialize_bot_prompt"
    )]
    pub bot_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_memory: Option<BotMemory>,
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
    /// Canonical chat references. Older Daemons omit this field and receive
    /// only empty reference arrays from compatible Servers.
    #[serde(default)]
    pub references: Vec<ChatReference>,
}

impl std::fmt::Debug for ChatSubmit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatSubmit")
            .field("request_id", &self.request_id)
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

/// Hard limits for chat references (design v0.3 M3).
pub const MAX_CHAT_REFERENCES: usize = 8;
pub const MAX_CHAT_REFERENCE_JSON_BYTES: usize = 8 * 1024;
pub const MAX_CHAT_REFERENCES_JSON_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceKind {
    File,
    Diff,
}

impl ReferenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Diff => "diff",
        }
    }
}

/// One complete chat reference. Null optional fields are always serialized so
/// fingerprints and projections stay stable.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatReference {
    pub kind: ReferenceKind,
    pub path: String,
    pub digest: String,
    pub binding: FileSessionBinding,
    pub diff_scope: Option<GitDiffScope>,
    pub baseline: Option<String>,
}

fn valid_binding_account(value: &str) -> bool {
    (1..=128).contains(&value.chars().count())
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

/// Structural validation of one chat reference (shape, path, digest, scope,
/// baseline and binding field formats). Equality against live state is checked
/// separately by Server and Daemon.
pub fn validate_chat_reference(reference: &ChatReference) -> Result<(), &'static str> {
    match reference.kind {
        ReferenceKind::File => {
            if reference.diff_scope.is_some()
                || reference.baseline.is_some()
                || validate_relative_file_path(&reference.path, false).is_err()
            {
                return Err("invalid_request");
            }
        }
        ReferenceKind::Diff => {
            let Some(scope) = reference.diff_scope else {
                return Err("invalid_request");
            };
            if reference.baseline.as_deref() != Some(scope.baseline_str())
                || validate_relative_file_path(&reference.path, true).is_err()
            {
                return Err("invalid_request");
            }
        }
    }
    if !is_valid_sha256_hex(&reference.digest) {
        return Err("invalid_request");
    }
    let binding = &reference.binding;
    if !valid_binding_account(&binding.account)
        || !valid_interaction_id(&binding.session_id)
        || !valid_interaction_id(&binding.environment_id)
        || !is_valid_instance_id(&binding.instance_id)
        || !valid_binding_account(&binding.system_account)
        || binding.connection_generation == 0
        || !valid_file_root(&binding.root)
    {
        return Err("invalid_request");
    }
    Ok(())
}

/// Exact cross-language canonical ordering:
/// kind UTF-8 bytes, path, diff_scope, baseline, digest, binding fields in
/// declared order, numeric connection_generation, root.
pub fn compare_chat_references(a: &ChatReference, b: &ChatReference) -> std::cmp::Ordering {
    a.kind
        .as_str()
        .as_bytes()
        .cmp(b.kind.as_str().as_bytes())
        .then_with(|| a.path.as_bytes().cmp(b.path.as_bytes()))
        .then_with(|| {
            a.diff_scope
                .map(GitDiffScope::as_str)
                .unwrap_or("")
                .as_bytes()
                .cmp(
                    b.diff_scope
                        .map(GitDiffScope::as_str)
                        .unwrap_or("")
                        .as_bytes(),
                )
        })
        .then_with(|| {
            a.baseline
                .as_deref()
                .unwrap_or("")
                .as_bytes()
                .cmp(b.baseline.as_deref().unwrap_or("").as_bytes())
        })
        .then_with(|| a.digest.as_bytes().cmp(b.digest.as_bytes()))
        .then_with(|| {
            a.binding
                .account
                .as_bytes()
                .cmp(b.binding.account.as_bytes())
        })
        .then_with(|| {
            a.binding
                .session_id
                .as_bytes()
                .cmp(b.binding.session_id.as_bytes())
        })
        .then_with(|| {
            a.binding
                .environment_id
                .as_bytes()
                .cmp(b.binding.environment_id.as_bytes())
        })
        .then_with(|| {
            a.binding
                .instance_id
                .as_bytes()
                .cmp(b.binding.instance_id.as_bytes())
        })
        .then_with(|| {
            a.binding
                .system_account
                .as_bytes()
                .cmp(b.binding.system_account.as_bytes())
        })
        .then_with(|| {
            a.binding
                .connection_generation
                .cmp(&b.binding.connection_generation)
        })
        .then_with(|| a.binding.root.as_bytes().cmp(b.binding.root.as_bytes()))
}

/// Validate all references, reject duplicate logical targets
/// `(kind, path, diff_scope)` with `request_conflict`, enforce per-item/total
/// normalized JSON byte limits, sort canonically and return both the sorted
/// array and its deterministic JSON form.
pub fn canonical_chat_references(
    references: &[ChatReference],
) -> Result<(Vec<ChatReference>, String), &'static str> {
    if references.len() > MAX_CHAT_REFERENCES {
        return Err("invalid_request");
    }
    let mut seen = std::collections::HashSet::new();
    for reference in references {
        validate_chat_reference(reference)?;
        let target = (
            reference.kind.as_str(),
            reference.path.as_str(),
            reference.diff_scope.map(GitDiffScope::as_str),
        );
        if !seen.insert(target) {
            return Err("request_conflict");
        }
    }
    let mut canonical = references.to_vec();
    canonical.sort_by(compare_chat_references);
    for reference in &canonical {
        let bytes = serde_json::to_vec(reference).map_err(|_| "invalid_request")?;
        if bytes.len() > MAX_CHAT_REFERENCE_JSON_BYTES {
            return Err("invalid_request");
        }
    }
    let json = serde_json::to_string(&canonical).map_err(|_| "invalid_request")?;
    if json.len() > MAX_CHAT_REFERENCES_JSON_BYTES {
        return Err("invalid_request");
    }
    Ok((canonical, json))
}

/// Parse and revalidate the canonical JSON persisted in both databases. Any
/// non-canonical or out-of-policy stored value fails closed.
pub fn parse_chat_references_json(
    references_json: &str,
) -> Result<Vec<ChatReference>, &'static str> {
    if references_json.len() > MAX_CHAT_REFERENCES_JSON_BYTES {
        return Err("invalid_request");
    }
    let StrictJson(parsed): StrictJson<Vec<ChatReference>> =
        serde_json::from_str(references_json).map_err(|_| "invalid_request")?;
    let (canonical, json) = canonical_chat_references(&parsed)?;
    if json != references_json {
        return Err("invalid_request");
    }
    Ok(canonical)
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
    /// Tri-state projection of the bound instance/session. Only present on an
    /// `ok` acknowledgement; `!ok` frames omit it so consumers project `blocked`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_capability_projection"
    )]
    pub capabilities: Option<TargetCapabilityProjection>,
}

impl ChatAck {
    /// Projection visible to consumers: `None` for every `!ok` acknowledgement.
    pub fn effective_capabilities(&self) -> Option<&TargetCapabilityProjection> {
        self.ok.then_some(self.capabilities.as_ref()).flatten()
    }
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
                        | "server_restarted"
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
    /// Stable Daemon deduplication key (`<request_id>:<daemon_seq>`). Older
    /// Daemons omit both `event_id` and `daemon_seq`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    /// Monotonic per-Daemon sequence number (`>= 1`) assigned when the event
    /// was persisted in the local outbound buffer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_seq: Option<u64>,
    pub event: ChatEventData,
}

pub const CHAT_SYNC_REQUEST_TYPE: &str = "chat_sync_request";
pub const CHAT_SYNC_BATCH_TYPE: &str = "chat_sync_batch";
pub const CHAT_SYNC_DONE_TYPE: &str = "chat_sync_done";
pub const CHAT_EVENT_ACK_TYPE: &str = "chat_event_ack";

pub const MAX_CHAT_SYNC_SESSIONS: usize = 512;
pub const MAX_CHAT_SYNC_BATCH_EVENTS: usize = 128;
pub const MAX_CHAT_SYNC_ACTIVE_INTERACTIONS: usize = 128;

/// Server -> Daemon per-session synchronization cursor sent after `daemon_ready`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSyncSessionCursor {
    pub session_id: String,
    /// Highest `daemon_seq` already persisted by Server for this session (`0` if none).
    pub last_daemon_seq: u64,
    /// Oldest accepted request on Server that has no terminal event yet, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_request_id: Option<String>,
    /// A prior conservative verification that remains unresolved. This is
    /// retained across reconnects until the same request is re-verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unverified_request_id: Option<String>,
    /// Whether Server has at least one accepted request persisted for this session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_accepted_request: bool,
}

/// Server -> Daemon reconnect sync request bound to the current connection generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSyncRequest {
    #[serde(rename = "type")]
    pub message_type: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub expected_system_account: String,
    /// Optional round metadata. Older protocol-v1 peers omit all four fields
    /// and retain the original single-request semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_round_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_chunk: Option<bool>,
    pub sessions: Vec<ChatSyncSessionCursor>,
}

/// One buffered or snapshot-recovered whitelisted event inside `ChatSyncBatch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSyncEvent {
    pub request_id: String,
    pub session_id: String,
    pub event_id: String,
    pub daemon_seq: u64,
    pub event: ChatEventData,
}

/// Daemon -> Server replay batch for events missing after Server's `last_daemon_seq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSyncBatch {
    #[serde(rename = "type")]
    pub message_type: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub expected_system_account: String,
    /// Present only for a snapshot-verified recovery replay. The Server uses
    /// this proof together with the persisted conservative terminal to allow
    /// the one recovery transition for the same request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_request_id: Option<String>,
    pub events: Vec<ChatSyncEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatSyncSessionState {
    Synced,
    NeedsVerification,
}

/// Daemon -> Server per-session completion status after reconnect sync/snapshot check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSyncSessionStatus {
    pub session_id: String,
    pub state: ChatSyncSessionState,
    /// Whitelisted safe reason when `state == NeedsVerification`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional open request id that could not be confirmed via replay or
    /// conservative upstream history snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unverified_request_id: Option<String>,
    /// Interaction ids (`permission:<id>` / `question:<id>`) still pending in
    /// this live Daemon process so Server can re-bind matching `pending` rows
    /// to the current connection generation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_interactions: Vec<String>,
    /// Interaction capabilities supported by this session's instance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interactions: Vec<String>,
    /// Whether this session's instance supports active turn interruption.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_interrupt: bool,
    /// Tri-state projection of this session's instance. Its
    /// `connection_generation` must equal the enclosing frame's generation and
    /// only `Synced` sessions may carry it; `NeedsVerification` omits it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_capability_projection"
    )]
    pub capabilities: Option<TargetCapabilityProjection>,
}

impl ChatSyncSessionStatus {
    /// Projection visible to consumers: only a `Synced` session may carry one;
    /// `NeedsVerification` always projects `blocked`.
    pub fn effective_capabilities(&self) -> Option<&TargetCapabilityProjection> {
        matches!(self.state, ChatSyncSessionState::Synced)
            .then_some(self.capabilities.as_ref())
            .flatten()
    }
}

/// Daemon -> Server reconnect sync completion frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSyncDone {
    #[serde(rename = "type")]
    pub message_type: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub expected_system_account: String,
    pub sessions: Vec<ChatSyncSessionStatus>,
}

/// Server -> Daemon durable persistence acknowledgement for one exact local
/// buffer row. The sequence is a non-destructive identity component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEventAck {
    #[serde(rename = "type")]
    pub message_type: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub session_id: String,
    /// Exact buffered event identity. When present, only this one row may be
    /// removed. The numeric field remains for protocol-v1 decoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    pub through_daemon_seq: u64,
}

pub fn is_valid_chat_request_id(value: &str) -> bool {
    (16..=128).contains(&value.len())
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

pub fn is_valid_verification_reason(value: &str) -> bool {
    matches!(
        value,
        "buffer_truncated"
            | "daemon_restarted"
            | "history_incomplete"
            | "session_mapping_missing"
            | "session_binding_changed"
            | "snapshot_unavailable"
    )
}

pub fn is_valid_daemon_event_identity(request_id: &str, event_id: &str, daemon_seq: u64) -> bool {
    is_valid_chat_request_id(request_id)
        && daemon_seq > 0
        && daemon_seq <= i64::MAX as u64
        && event_id == format!("{request_id}:{daemon_seq}")
}

fn valid_sync_header(
    environment_id: &str,
    connection_generation: u64,
    expected_system_account: &str,
) -> bool {
    connection_generation > 0
        && valid_interaction_id(environment_id)
        && valid_interaction_id(expected_system_account)
}

fn valid_sync_capabilities(capabilities: &[String]) -> bool {
    if capabilities.len() > MAX_INTERACTION_CAPABILITIES {
        return false;
    }
    let mut seen = std::collections::HashSet::new();
    capabilities.iter().all(|capability| {
        matches!(capability.as_str(), "permission" | "question") && seen.insert(capability.as_str())
    })
}

fn valid_daemon_chat_event_kind(data: &ChatEventData) -> bool {
    match data {
        ChatEventData::Status { status } => status == "running",
        ChatEventData::Delta { message_id, delta }
        | ChatEventData::Text {
            message_id,
            text: delta,
        } => valid_interaction_id(message_id) && delta.len() <= MAX_CHAT_EVENT_TEXT_BYTES,
        ChatEventData::Tool {
            message_id,
            tool_call_id,
            name,
            state,
        } => {
            valid_interaction_id(message_id)
                && valid_interaction_id(tool_call_id)
                && name.as_deref().is_none_or(valid_interaction_id)
                && matches!(
                    state.as_str(),
                    "pending" | "called" | "succeeded" | "failed"
                )
        }
        ChatEventData::Permission {
            permission_id,
            action,
            resources,
            message,
            source_tool,
            working_directory,
            options,
        } => {
            let legacy = resources.is_empty()
                && message.is_none()
                && source_tool.is_none()
                && working_directory.is_empty()
                && options.is_empty();
            valid_interaction_id(permission_id)
                && matches!(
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
                && (legacy || validate_interaction_event(data))
        }
        ChatEventData::Question { form_id, .. } => {
            valid_interaction_id(form_id) && validate_interaction_event(data)
        }
        ChatEventData::Terminal { status, error } => match status.as_str() {
            "succeeded" => error.is_none(),
            "failed" | "interrupted" | "incomplete" => {
                error.as_deref().is_none_or(valid_interaction_id)
            }
            _ => false,
        },
        // Server-authoritative events must never be sent by a Daemon.
        ChatEventData::InteractionClaimed { .. }
        | ChatEventData::InteractionResolved { .. }
        | ChatEventData::StopRequested
        | ChatEventData::StopFailed { .. } => false,
    }
}

pub fn validate_chat_sync_request(request: &ChatSyncRequest) -> bool {
    if request.message_type != CHAT_SYNC_REQUEST_TYPE
        || !valid_sync_header(
            &request.environment_id,
            request.connection_generation,
            &request.expected_system_account,
        )
        || request.sessions.len() > MAX_CHAT_SYNC_SESSIONS
    {
        return false;
    }
    let round_fields_present = request.sync_round_id.is_some()
        || request.chunk_index.is_some()
        || request.chunk_count.is_some()
        || request.final_chunk.is_some();
    if round_fields_present
        && (!request
            .sync_round_id
            .as_deref()
            .is_some_and(valid_interaction_id)
            || request.chunk_index.is_none()
            || request.chunk_count.is_none()
            || request.final_chunk.is_none()
            || request.chunk_count == Some(0)
            || request.chunk_index >= request.chunk_count
            || request.final_chunk
                != Some(
                    request.chunk_index.unwrap().checked_add(1)
                        == Some(request.chunk_count.unwrap()),
                ))
    {
        return false;
    }
    let mut seen = std::collections::HashSet::new();
    for session in &request.sessions {
        if !valid_interaction_id(&session.session_id)
            || !seen.insert(session.session_id.as_str())
            || session.last_daemon_seq > i64::MAX as u64
            || session
                .active_request_id
                .as_deref()
                .is_some_and(|id| !is_valid_chat_request_id(id))
            || session
                .unverified_request_id
                .as_deref()
                .is_some_and(|id| !is_valid_chat_request_id(id))
        {
            return false;
        }
    }
    true
}

struct ByteLimitWriter {
    written: usize,
    limit: usize,
}

impl std::io::Write for ByteLimitWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.written = self.written.saturating_add(buf.len());
        if self.written > self.limit {
            return Err(std::io::Error::other(
                "serialized frame exceeds maximum wire size",
            ));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn validate_chat_sync_batch(batch: &ChatSyncBatch) -> bool {
    if batch.message_type != CHAT_SYNC_BATCH_TYPE
        || !valid_sync_header(
            &batch.environment_id,
            batch.connection_generation,
            &batch.expected_system_account,
        )
        || batch.events.is_empty()
        || batch.events.len() > MAX_CHAT_SYNC_BATCH_EVENTS
    {
        return false;
    }
    let mut last_seq_by_session: std::collections::HashMap<&str, u64> =
        std::collections::HashMap::new();
    if let Some(verified_request_id) = batch.verified_request_id.as_deref()
        && !is_valid_chat_request_id(verified_request_id)
    {
        return false;
    }
    for item in &batch.events {
        if !valid_interaction_id(&item.session_id)
            || !is_valid_daemon_event_identity(&item.request_id, &item.event_id, item.daemon_seq)
            || !valid_daemon_chat_event_kind(&item.event)
        {
            return false;
        }
        if batch
            .verified_request_id
            .as_deref()
            .is_some_and(|request_id| item.request_id != request_id)
        {
            return false;
        }
        if let Some(previous) =
            last_seq_by_session.insert(item.session_id.as_str(), item.daemon_seq)
            && item.daemon_seq <= previous
        {
            return false;
        }
    }
    let mut writer = ByteLimitWriter {
        written: 0,
        limit: DAEMON_WS_MAX_MESSAGE_BYTES,
    };
    serde_json::to_writer(&mut writer, batch).is_ok()
}

pub fn validate_chat_sync_done(done: &ChatSyncDone) -> bool {
    if done.message_type != CHAT_SYNC_DONE_TYPE
        || !valid_sync_header(
            &done.environment_id,
            done.connection_generation,
            &done.expected_system_account,
        )
        || done.sessions.len() > MAX_CHAT_SYNC_SESSIONS
    {
        return false;
    }
    let mut seen_sessions = std::collections::HashSet::new();
    for status in &done.sessions {
        if !valid_interaction_id(&status.session_id)
            || !seen_sessions.insert(status.session_id.as_str())
            || !valid_sync_capabilities(&status.interactions)
            || status.active_interactions.len() > MAX_CHAT_SYNC_ACTIVE_INTERACTIONS
        {
            return false;
        }
        match status.state {
            ChatSyncSessionState::Synced => {
                if status.reason.is_some() {
                    return false;
                }
                if status
                    .unverified_request_id
                    .as_deref()
                    .is_some_and(|id| !is_valid_chat_request_id(id))
                {
                    return false;
                }
            }
            ChatSyncSessionState::NeedsVerification => {
                if !status
                    .reason
                    .as_deref()
                    .is_some_and(is_valid_verification_reason)
                {
                    return false;
                }
                if status
                    .unverified_request_id
                    .as_deref()
                    .is_some_and(|id| !is_valid_chat_request_id(id))
                {
                    return false;
                }
            }
        }
        let mut seen_interactions = std::collections::HashSet::new();
        for interaction_id in &status.active_interactions {
            let valid_prefix = interaction_id
                .strip_prefix("permission:")
                .or_else(|| interaction_id.strip_prefix("question:"))
                .is_some_and(|item| !item.is_empty());
            if !valid_interaction_id(interaction_id)
                || !valid_prefix
                || !seen_interactions.insert(interaction_id.as_str())
            {
                return false;
            }
        }
        // A projection must belong to the frame's generation and may only
        // travel on a `Synced` status; `NeedsVerification` fails closed. The
        // instance binding is checked against the Server's session record.
        if let Some(projection) = status.capabilities.as_ref() {
            let bound_instance = projection.instance_id.clone();
            if status.state != ChatSyncSessionState::Synced
                || !validate_target_capability_projection(
                    projection,
                    &bound_instance,
                    done.connection_generation,
                )
            {
                return false;
            }
        }
    }
    true
}

pub fn validate_chat_event_ack(ack: &ChatEventAck) -> bool {
    ack.message_type == CHAT_EVENT_ACK_TYPE
        && ack.connection_generation > 0
        && valid_interaction_id(&ack.environment_id)
        && valid_interaction_id(&ack.session_id)
        && ack.through_daemon_seq > 0
        && ack.through_daemon_seq <= i64::MAX as u64
        && ack.event_id.as_deref().is_none_or(|event_id| {
            event_id.ends_with(&format!(":{}", ack.through_daemon_seq))
                && valid_interaction_id(event_id)
        })
}

/// Safe read-only file tree/read frames and common envelope contract (ADR-0022).
/// Additive to `PROTOCOL_VERSION = 1`: older Daemons ignore `file_request` frames
/// and Server times out fail-closed without touching the workspace or launching Agents.
pub const FILE_REQUEST_TYPE: &str = "file_request";
pub const FILE_RESPONSE_TYPE: &str = "file_response";
pub const FILE_ACTION_TREE: &str = "tree";
pub const FILE_ACTION_READ: &str = "read";

/// Hard limits for S3-1 safe read-only file access (ADR-0022).
pub const FILE_TREE_MAX_DEPTH: usize = 8;
pub const FILE_TREE_MAX_NODES: usize = 1000;
pub const FILE_READ_MAX_BYTES: usize = 512 * 1024;
pub const FILE_RESPONSE_MAX_BYTES: usize = DAEMON_WS_MAX_MESSAGE_BYTES;
pub const FILE_REQUEST_TIMEOUT_SECS: u64 = 5;
pub const FILE_MAX_CONCURRENT_PER_SESSION: usize = 4;
pub const FILE_MAX_CONCURRENT_GLOBAL: usize = 16;
pub const FILE_MAX_PATH_BYTES: usize = 4096;
pub const FILE_MAX_PATH_COMPONENTS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileContentKind {
    Tree,
    Text,
    Binary,
    InvalidUtf8,
}

impl FileContentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Text => "text",
            Self::Binary => "binary",
            Self::InvalidUtf8 => "invalid_utf8",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileTreeNodeKind {
    File,
    Directory,
    InvalidUtf8,
}

impl FileTreeNodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::InvalidUtf8 => "invalid_utf8",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTreeNode {
    /// Relative workspace path for valid UTF-8 entries; `None` for non-UTF-8 names
    /// so filenames are never lossily decoded.
    pub path: Option<String>,
    /// Parent relative workspace path (`""` for direct children of root).
    pub parent_path: String,
    /// Entry basename for valid UTF-8 entries; `None` for non-UTF-8 names.
    pub name: Option<String>,
    pub kind: FileTreeNodeKind,
    pub depth: usize,
    pub size_bytes: Option<u64>,
    pub readable: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Authoritative session/workspace binding echoed by S3 REST file envelopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSessionBinding {
    pub account: String,
    pub session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub system_account: String,
    pub connection_generation: u64,
    pub root: String,
}

/// Common REST response envelope owned by S3-1 for file tree/read (and reused by S3-2/S3-3a/b).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEnvelope {
    pub request_id: String,
    pub action: String,
    pub ok: bool,
    pub binding: Option<FileSessionBinding>,
    pub path: String,
    pub complete: bool,
    pub truncated: bool,
    pub truncation_reason: Option<String>,
    pub content_kind: Option<FileContentKind>,
    pub nodes: Vec<FileTreeNode>,
    pub content: Option<String>,
    pub size_bytes: Option<u64>,
    pub digest: Option<String>,
    pub error: Option<String>,
}

/// Server -> Daemon safe read-only file request. Bound to persisted session
/// environment, instance, system account, connection generation and canonical root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRequest {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    /// Request-only system account from Server pairing record; verified against
    /// Daemon local pairing and effective UID, never echoed in `FileResponse`.
    pub expected_system_account: String,
    pub expected_generation: u64,
    pub root: String,
    pub action: String,
    #[serde(default)]
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<usize>,
}

/// Daemon -> Server safe read-only file response. Echoes full session/generation/root
/// binding so Server can verify no cross-session or stale-generation response slips through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileResponse {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub connection_generation: u64,
    pub root: String,
    pub action: String,
    pub path: String,
    pub ok: bool,
    pub complete: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_kind: Option<FileContentKind>,
    #[serde(default)]
    pub nodes: Vec<FileTreeNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Validate a relative workspace path for `files/tree` or `files/read`.
/// Rejects traversal (`..`), `.`, leading/trailing/empty segments, backslashes,
/// NUL/control characters, oversized paths, and any `.git` path component.
pub fn validate_relative_file_path(
    path: &str,
    allow_empty: bool,
) -> Result<Vec<&str>, &'static str> {
    if path.len() > FILE_MAX_PATH_BYTES {
        return Err("invalid_path");
    }
    if path
        .chars()
        .any(|ch| ch == '\0' || ch == '\\' || ch.is_control())
    {
        return Err("invalid_path");
    }
    if path.is_empty() {
        return if allow_empty {
            Ok(Vec::new())
        } else {
            Err("invalid_path")
        };
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err("invalid_path");
    }
    let mut components = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err("invalid_path");
        }
        if segment == ".git" {
            return Err("git_path_forbidden");
        }
        components.push(segment);
        if components.len() > FILE_MAX_PATH_COMPONENTS {
            return Err("invalid_path");
        }
    }
    Ok(components)
}

pub fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_valid_file_truncation_reason(value: &str) -> bool {
    matches!(value, "max_depth" | "max_nodes" | "max_bytes")
}

pub fn is_valid_daemon_file_error(code: &str) -> bool {
    matches!(
        code,
        "invalid_request"
            | "invalid_path"
            | "git_path_forbidden"
            | "file_not_found"
            | "symlink_not_allowed"
            | "non_regular_file"
            | "not_a_directory"
            | "permission_denied"
            | "unreadable"
            | "response_too_large"
            | "concurrency_limit_exceeded"
            | "timeout"
            | "unsupported_platform"
            | "generation_mismatch"
            | "session_binding_mismatch"
            | "instance_not_found"
            | "account_mismatch"
            | "execution_account_mismatch"
            | "execution_account_unavailable"
            | "environment_mismatch"
            | "invalid_directory"
    )
}

fn valid_file_root(root: &str) -> bool {
    !root.is_empty()
        && root.len() <= FILE_MAX_PATH_BYTES
        && root.starts_with('/')
        && !root.chars().any(|ch| ch == '\0' || ch.is_control())
}

pub fn validate_file_request(request: &FileRequest) -> bool {
    if request.message_type != FILE_REQUEST_TYPE
        || !is_valid_chat_request_id(&request.request_id)
        || !valid_interaction_id(&request.session_id)
        || !valid_interaction_id(&request.environment_id)
        || !is_valid_instance_id(&request.instance_id)
        || !valid_interaction_id(&request.expected_system_account)
        || request.expected_generation == 0
        || !valid_file_root(&request.root)
    {
        return false;
    }
    match request.action.as_str() {
        FILE_ACTION_TREE => {
            let depth_ok = request
                .max_depth
                .is_none_or(|depth| (1..=FILE_TREE_MAX_DEPTH).contains(&depth));
            depth_ok && validate_relative_file_path(&request.path, true).is_ok()
        }
        FILE_ACTION_READ => {
            request.max_depth.is_none() && validate_relative_file_path(&request.path, false).is_ok()
        }
        _ => false,
    }
}

fn valid_file_tree_node(node: &FileTreeNode) -> bool {
    if !(1..=FILE_TREE_MAX_DEPTH).contains(&node.depth) {
        return false;
    }
    if validate_relative_file_path(&node.parent_path, true).is_err() {
        return false;
    }
    match node.kind {
        FileTreeNodeKind::File => {
            let Some(path) = node.path.as_deref() else {
                return false;
            };
            let Some(name) = node.name.as_deref() else {
                return false;
            };
            let error_ok = if node.readable {
                node.error.is_none()
            } else {
                node.error
                    .as_deref()
                    .is_some_and(|e| matches!(e, "unreadable" | "permission_denied"))
            };
            validate_relative_file_path(path, false).is_ok()
                && !name.is_empty()
                && !name.contains('/')
                && name != ".git"
                && !node.truncated
                && error_ok
        }
        FileTreeNodeKind::Directory => {
            let Some(path) = node.path.as_deref() else {
                return false;
            };
            let Some(name) = node.name.as_deref() else {
                return false;
            };
            let error_ok = if node.readable {
                node.error.is_none()
            } else {
                node.error
                    .as_deref()
                    .is_some_and(|e| matches!(e, "unreadable" | "permission_denied"))
            };
            validate_relative_file_path(path, false).is_ok()
                && !name.is_empty()
                && !name.contains('/')
                && name != ".git"
                && node.size_bytes.is_none()
                && error_ok
        }
        FileTreeNodeKind::InvalidUtf8 => {
            node.path.is_none()
                && node.name.is_none()
                && node.size_bytes.is_none()
                && !node.readable
                && !node.truncated
                && node.error.as_deref() == Some("invalid_utf8")
        }
    }
}

pub fn validate_file_response(response: &FileResponse) -> bool {
    validate_file_response_with_limit(response, FILE_RESPONSE_MAX_BYTES)
}

pub fn validate_file_response_with_limit(response: &FileResponse, max_bytes: usize) -> bool {
    if response.message_type != FILE_RESPONSE_TYPE
        || !is_valid_chat_request_id(&response.request_id)
        || !valid_interaction_id(&response.session_id)
        || !valid_interaction_id(&response.environment_id)
        || !is_valid_instance_id(&response.instance_id)
        || response.connection_generation == 0
        || !valid_file_root(&response.root)
    {
        return false;
    }
    let path_valid = match response.action.as_str() {
        FILE_ACTION_TREE => {
            if response.ok {
                validate_relative_file_path(&response.path, true).is_ok()
            } else {
                response.path.len() <= FILE_MAX_PATH_BYTES
                    && !response
                        .path
                        .chars()
                        .any(|ch| ch == '\0' || ch.is_control())
            }
        }
        FILE_ACTION_READ => {
            if response.ok {
                validate_relative_file_path(&response.path, false).is_ok()
            } else {
                response.path.len() <= FILE_MAX_PATH_BYTES
                    && !response
                        .path
                        .chars()
                        .any(|ch| ch == '\0' || ch.is_control())
            }
        }
        _ => return false,
    };
    if !path_valid {
        return false;
    }
    if response.ok {
        if response.error.is_some() {
            return false;
        }
        if response.complete && (response.truncated || response.truncation_reason.is_some()) {
            return false;
        }
        if response.truncated {
            if !response
                .truncation_reason
                .as_deref()
                .is_some_and(is_valid_file_truncation_reason)
            {
                return false;
            }
        } else if response.truncation_reason.is_some() {
            return false;
        }
        match response.action.as_str() {
            FILE_ACTION_TREE => {
                if !response.nodes.iter().all(valid_file_tree_node) {
                    return false;
                }
                let has_unreadable_dir = response
                    .nodes
                    .iter()
                    .any(|n| n.kind == FileTreeNodeKind::Directory && !n.readable);
                if response.content_kind != Some(FileContentKind::Tree)
                    || response.content.is_some()
                    || response.size_bytes.is_some()
                    || response.digest.is_some()
                    || response.nodes.len() > FILE_TREE_MAX_NODES
                    || response.complete != (!response.truncated && !has_unreadable_dir)
                {
                    return false;
                }
                if response.truncated
                    && !matches!(
                        response.truncation_reason.as_deref(),
                        Some("max_depth" | "max_nodes")
                    )
                {
                    return false;
                }
            }
            FILE_ACTION_READ => {
                if !response.nodes.is_empty() {
                    return false;
                }
                if response.truncated && response.truncation_reason.as_deref() != Some("max_bytes")
                {
                    return false;
                }
                match response.content_kind {
                    Some(FileContentKind::Text) => {
                        let Some(content) = response.content.as_deref() else {
                            return false;
                        };
                        if content.len() > FILE_READ_MAX_BYTES {
                            return false;
                        }
                        if response.complete {
                            if response.truncated
                                || !response.digest.as_deref().is_some_and(is_valid_sha256_hex)
                            {
                                return false;
                            }
                        } else if !response.truncated || response.digest.is_some() {
                            return false;
                        }
                    }
                    Some(FileContentKind::Binary | FileContentKind::InvalidUtf8) => {
                        if response.complete
                            || response.content.is_some()
                            || response.digest.is_some()
                        {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
    } else if response.complete
        || response.truncated
        || response.truncation_reason.is_some()
        || response.content_kind.is_some()
        || !response.nodes.is_empty()
        || response.content.is_some()
        || response.size_bytes.is_some()
        || response.digest.is_some()
        || !response
            .error
            .as_deref()
            .is_some_and(is_valid_daemon_file_error)
    {
        return false;
    }
    serde_json::to_vec(response).is_ok_and(|bytes| bytes.len() <= max_bytes)
}

/// Safe read-only Git status/diff frames and REST envelope contract (ADR-0023).
/// Additive to `PROTOCOL_VERSION = 1`: older Daemons ignore `git_request` frames
/// and Server times out fail-closed without touching the repository or launching Agents.
pub const GIT_REQUEST_TYPE: &str = "git_request";
pub const GIT_RESPONSE_TYPE: &str = "git_response";
pub const GIT_ACTION_STATUS: &str = "git_status";
pub const GIT_ACTION_DIFF: &str = "git_diff";

/// Hard limits for S3-2 safe read-only Git status/diff access (ADR-0023).
pub const GIT_STATUS_MAX_ENTRIES: usize = 1000;
pub const GIT_DIFF_MAX_BYTES: usize = 512 * 1024;
pub const GIT_RESPONSE_MAX_BYTES: usize = DAEMON_WS_MAX_MESSAGE_BYTES;
pub const GIT_REQUEST_TIMEOUT_SECS: u64 = 5;
pub const GIT_MAX_CONCURRENT_PER_SESSION: usize = 4;
pub const GIT_MAX_CONCURRENT_GLOBAL: usize = 16;
pub const GIT_CONFIG_SCAN_MAX_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitDiffScope {
    Staged,
    Unstaged,
}

impl GitDiffScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
        }
    }

    pub fn baseline_str(self) -> &'static str {
        match self {
            Self::Staged => "head_to_index",
            Self::Unstaged => "index_to_worktree",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitContentKind {
    GitStatus,
    Diff,
    Binary,
    InvalidUtf8,
}

impl GitContentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GitStatus => "git_status",
            Self::Diff => "diff",
            Self::Binary => "binary",
            Self::InvalidUtf8 => "invalid_utf8",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitChangeKind {
    Unmodified,
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Unmerged,
    Untracked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRepoInfo {
    pub is_worktree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_oid: Option<String>,
    pub unborn: bool,
    pub clean: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusEntry {
    /// Relative path inside the bound workspace; `None` if non-UTF-8 or unsafe.
    pub path: Option<String>,
    /// Original relative path for renames/copies (`None` otherwise or if non-UTF-8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orig_path: Option<String>,
    /// HEAD -> index staged status.
    pub staged: GitChangeKind,
    /// index -> worktree unstaged status.
    pub unstaged: GitChangeKind,
    pub untracked: bool,
    pub renamed: bool,
    pub binary: bool,
    pub submodule: bool,
    pub invalid_utf8: bool,
}

/// REST response envelope for S3-2 Git status/diff reusing S3-1 common envelope
/// fields and `FileSessionBinding` (ADR-0022, ADR-0023).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitEnvelope {
    pub request_id: String,
    pub action: String,
    pub ok: bool,
    pub binding: Option<FileSessionBinding>,
    pub path: String,
    pub complete: bool,
    pub truncated: bool,
    pub truncation_reason: Option<String>,
    pub content_kind: Option<GitContentKind>,
    pub repo: Option<GitRepoInfo>,
    pub diff_scope: Option<GitDiffScope>,
    pub baseline: Option<String>,
    pub status_entries: Vec<GitStatusEntry>,
    pub content: Option<String>,
    pub size_bytes: Option<u64>,
    pub digest: Option<String>,
    pub binary: bool,
    pub submodule: bool,
    pub renamed: bool,
    pub error: Option<String>,
}

/// Server -> Daemon safe read-only Git request bound to persisted session
/// environment, instance, system account, connection generation and canonical root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRequest {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    /// Request-only system account from Server pairing record; verified against
    /// Daemon local pairing and effective UID, never echoed in `GitResponse`.
    pub expected_system_account: String,
    pub expected_generation: u64,
    pub root: String,
    pub action: String,
    #[serde(default)]
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<GitDiffScope>,
}

/// Daemon -> Server safe read-only Git response echoing full binding and sanitized results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitResponse {
    #[serde(rename = "type")]
    pub message_type: String,
    pub request_id: String,
    pub session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub connection_generation: u64,
    pub root: String,
    pub action: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<GitDiffScope>,
    pub ok: bool,
    pub complete: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_kind: Option<GitContentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<GitRepoInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<String>,
    #[serde(default)]
    pub status_entries: Vec<GitStatusEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default)]
    pub binary: bool,
    #[serde(default)]
    pub submodule: bool,
    #[serde(default)]
    pub renamed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn is_valid_git_truncation_reason(value: &str) -> bool {
    matches!(value, "max_entries" | "max_bytes")
}

pub fn is_valid_daemon_git_error(code: &str) -> bool {
    is_valid_daemon_file_error(code)
        || matches!(
            code,
            "not_a_git_repository"
                | "git_metadata_outside_root"
                | "git_config_forbidden"
                | "invalid_git_metadata"
                | "git_unavailable"
                | "git_failed"
        )
}

fn is_valid_git_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64)
        && oid
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_git_repo_info(repo: &GitRepoInfo) -> bool {
    let branch_ok = repo
        .branch
        .as_deref()
        .is_none_or(|b| !b.is_empty() && b.len() <= 1024 && !b.chars().any(char::is_control));
    let head_ok = if repo.unborn {
        repo.head_oid.is_none()
    } else {
        repo.head_oid.as_deref().is_some_and(is_valid_git_oid)
    };
    branch_ok && head_ok
}

fn valid_git_status_entry(entry: &GitStatusEntry) -> bool {
    if let Some(path) = entry.path.as_deref()
        && validate_relative_file_path(path, false).is_err()
    {
        return false;
    }
    if let Some(orig) = entry.orig_path.as_deref()
        && validate_relative_file_path(orig, false).is_err()
    {
        return false;
    }
    if !entry.invalid_utf8 && entry.path.is_none() {
        return false;
    }
    if entry.untracked
        && (entry.staged != GitChangeKind::Unmodified
            || entry.unstaged != GitChangeKind::Untracked
            || entry.renamed
            || entry.orig_path.is_some())
    {
        return false;
    }
    let expected_renamed =
        entry.staged == GitChangeKind::Renamed || entry.unstaged == GitChangeKind::Renamed;
    if entry.renamed != expected_renamed {
        return false;
    }
    let allows_orig = matches!(entry.staged, GitChangeKind::Renamed | GitChangeKind::Copied)
        || matches!(
            entry.unstaged,
            GitChangeKind::Renamed | GitChangeKind::Copied
        );
    allows_orig || entry.orig_path.is_none()
}

pub fn validate_git_request(request: &GitRequest) -> bool {
    if request.message_type != GIT_REQUEST_TYPE
        || !is_valid_chat_request_id(&request.request_id)
        || !valid_interaction_id(&request.session_id)
        || !valid_interaction_id(&request.environment_id)
        || !is_valid_instance_id(&request.instance_id)
        || !valid_interaction_id(&request.expected_system_account)
        || request.expected_generation == 0
        || !valid_file_root(&request.root)
    {
        return false;
    }
    match request.action.as_str() {
        GIT_ACTION_STATUS => request.path.is_empty() && request.scope.is_none(),
        GIT_ACTION_DIFF => {
            request.scope.is_some() && validate_relative_file_path(&request.path, true).is_ok()
        }
        _ => false,
    }
}

pub fn validate_git_response(response: &GitResponse) -> bool {
    validate_git_response_with_limit(response, GIT_RESPONSE_MAX_BYTES)
}

pub fn validate_git_response_with_limit(response: &GitResponse, max_bytes: usize) -> bool {
    if response.message_type != GIT_RESPONSE_TYPE
        || !is_valid_chat_request_id(&response.request_id)
        || !valid_interaction_id(&response.session_id)
        || !valid_interaction_id(&response.environment_id)
        || !is_valid_instance_id(&response.instance_id)
        || response.connection_generation == 0
        || !valid_file_root(&response.root)
    {
        return false;
    }
    let path_and_scope_ok = match response.action.as_str() {
        GIT_ACTION_STATUS => {
            response.scope.is_none()
                && if response.ok {
                    response.path.is_empty()
                } else {
                    response.path.len() <= FILE_MAX_PATH_BYTES
                        && !response
                            .path
                            .chars()
                            .any(|ch| ch == '\0' || ch.is_control())
                }
        }
        GIT_ACTION_DIFF => {
            response.scope.is_some()
                && if response.ok {
                    validate_relative_file_path(&response.path, true).is_ok()
                } else {
                    response.path.len() <= FILE_MAX_PATH_BYTES
                        && !response
                            .path
                            .chars()
                            .any(|ch| ch == '\0' || ch.is_control())
                }
        }
        _ => return false,
    };
    if !path_and_scope_ok {
        return false;
    }
    if response.ok {
        if response.error.is_some() || !response.repo.as_ref().is_some_and(valid_git_repo_info) {
            return false;
        }
        if response.complete && (response.truncated || response.truncation_reason.is_some()) {
            return false;
        }
        if response.truncated {
            if !response
                .truncation_reason
                .as_deref()
                .is_some_and(is_valid_git_truncation_reason)
            {
                return false;
            }
        } else if response.truncation_reason.is_some() {
            return false;
        }
        match response.action.as_str() {
            GIT_ACTION_STATUS => {
                if response.content_kind != Some(GitContentKind::GitStatus)
                    || response.baseline.is_some()
                    || response.content.is_some()
                    || response.size_bytes.is_some()
                    || response.digest.is_some()
                    || response.binary
                    || response.status_entries.len() > GIT_STATUS_MAX_ENTRIES
                    || !response.status_entries.iter().all(valid_git_status_entry)
                    || response.complete != !response.truncated
                    || response.submodule != response.status_entries.iter().any(|e| e.submodule)
                    || response.renamed != response.status_entries.iter().any(|e| e.renamed)
                {
                    return false;
                }
                if response.truncated
                    && response.truncation_reason.as_deref() != Some("max_entries")
                {
                    return false;
                }
            }
            GIT_ACTION_DIFF => {
                let Some(scope) = response.scope else {
                    return false;
                };
                if !response.status_entries.is_empty()
                    || response.baseline.as_deref() != Some(scope.baseline_str())
                {
                    return false;
                }
                if response.truncated && response.truncation_reason.as_deref() != Some("max_bytes")
                {
                    return false;
                }
                match response.content_kind {
                    Some(GitContentKind::Diff) => {
                        let Some(content) = response.content.as_deref() else {
                            return false;
                        };
                        if response.binary
                            || response.size_bytes.is_none()
                            || content.len() > GIT_DIFF_MAX_BYTES
                        {
                            return false;
                        }
                        if response.complete {
                            if response.truncated
                                || !response.digest.as_deref().is_some_and(is_valid_sha256_hex)
                            {
                                return false;
                            }
                        } else if !response.truncated || response.digest.is_some() {
                            return false;
                        }
                    }
                    Some(GitContentKind::Binary) => {
                        if !response.binary
                            || response.complete
                            || response.content.is_some()
                            || response.digest.is_some()
                        {
                            return false;
                        }
                    }
                    Some(GitContentKind::InvalidUtf8) => {
                        if response.binary
                            || response.complete
                            || response.content.is_some()
                            || response.digest.is_some()
                        {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
    } else if response.complete
        || response.truncated
        || response.truncation_reason.is_some()
        || response.content_kind.is_some()
        || response.repo.is_some()
        || response.baseline.is_some()
        || !response.status_entries.is_empty()
        || response.content.is_some()
        || response.size_bytes.is_some()
        || response.digest.is_some()
        || response.binary
        || response.submodule
        || response.renamed
        || !response
            .error
            .as_deref()
            .is_some_and(is_valid_daemon_git_error)
    {
        return false;
    }
    serde_json::to_vec(response).is_ok_and(|bytes| bytes.len() <= max_bytes)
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

    #[test]
    fn protocol_sync_frames_enforce_bounds_dedup_keys_and_backward_compatibility() {
        // Legacy DaemonReady and ChatEventFrame without optional sync fields remain valid.
        let old_ready: DaemonReady = serde_json::from_value(serde_json::json!({
            "type": "daemon_ready",
            "protocol": 1,
            "environment_id": "env_sync",
        }))
        .unwrap();
        assert_eq!(old_ready.connection_generation, None);
        assert!(!old_ready.sync_required);
        let ready_json = serde_json::to_value(&old_ready).unwrap();
        assert!(ready_json.get("connection_generation").is_none());
        assert!(ready_json.get("sync_required").is_none());

        let new_ready: DaemonReady = serde_json::from_value(serde_json::json!({
            "type": "daemon_ready",
            "protocol": 1,
            "environment_id": "env_sync",
            "connection_generation": 4,
            "sync_required": true,
        }))
        .unwrap();
        assert_eq!(new_ready.connection_generation, Some(4));
        assert!(new_ready.sync_required);

        let old_event: ChatEventFrame = serde_json::from_value(serde_json::json!({
            "type": "chat_event",
            "request_id": "req_legacy_event_0001",
            "environment_id": "env_sync",
            "session_id": "ses_sync",
            "event": {"kind": "status", "status": "running"}
        }))
        .unwrap();
        assert_eq!(old_event.event_id, None);
        assert_eq!(old_event.daemon_seq, None);

        let sync_req = ChatSyncRequest {
            message_type: CHAT_SYNC_REQUEST_TYPE.into(),
            environment_id: "env_sync".into(),
            connection_generation: 2,
            expected_system_account: "alice".into(),
            sync_round_id: None,
            chunk_index: None,
            chunk_count: None,
            final_chunk: None,
            sessions: vec![ChatSyncSessionCursor {
                session_id: "ses_sync".into(),
                last_daemon_seq: 5,
                active_request_id: Some("req_sync_active_0001".into()),
                unverified_request_id: None,
                has_accepted_request: true,
            }],
        };
        assert!(validate_chat_sync_request(&sync_req));
        let mut round_req = sync_req.clone();
        round_req.sync_round_id = Some("sync-round".into());
        round_req.chunk_index = Some(0);
        round_req.chunk_count = Some(2);
        round_req.final_chunk = Some(false);
        assert!(validate_chat_sync_request(&round_req));
        round_req.chunk_index = Some(2);
        assert!(!validate_chat_sync_request(&round_req));
        let mut early_final = sync_req.clone();
        early_final.sync_round_id = Some("sync-round".into());
        early_final.chunk_index = Some(0);
        early_final.chunk_count = Some(2);
        early_final.final_chunk = Some(true);
        assert!(!validate_chat_sync_request(&early_final));
        let mut non_final_last = early_final.clone();
        non_final_last.chunk_index = Some(1);
        non_final_last.final_chunk = Some(false);
        assert!(!validate_chat_sync_request(&non_final_last));
        let mut bad_req = sync_req.clone();
        bad_req.connection_generation = 0;
        assert!(!validate_chat_sync_request(&bad_req));
        let mut dup_req = sync_req.clone();
        dup_req.sessions.push(sync_req.sessions[0].clone());
        assert!(!validate_chat_sync_request(&dup_req));
        let mut bad_cursor_req = sync_req.clone();
        bad_cursor_req.sessions[0].active_request_id = Some("short".into());
        assert!(!validate_chat_sync_request(&bad_cursor_req));
        bad_cursor_req.sessions[0].active_request_id = None;
        bad_cursor_req.sessions[0].unverified_request_id = Some("short".into());
        assert!(!validate_chat_sync_request(&bad_cursor_req));

        let batch = ChatSyncBatch {
            message_type: CHAT_SYNC_BATCH_TYPE.into(),
            environment_id: "env_sync".into(),
            connection_generation: 2,
            expected_system_account: "alice".into(),
            verified_request_id: None,
            events: vec![
                ChatSyncEvent {
                    request_id: "req_sync_active_0001".into(),
                    session_id: "ses_sync".into(),
                    event_id: "req_sync_active_0001:6".into(),
                    daemon_seq: 6,
                    event: ChatEventData::Delta {
                        message_id: "msg_1".into(),
                        delta: "hello".into(),
                    },
                },
                ChatSyncEvent {
                    request_id: "req_sync_active_0001".into(),
                    session_id: "ses_sync".into(),
                    event_id: "req_sync_active_0001:7".into(),
                    daemon_seq: 7,
                    event: ChatEventData::Terminal {
                        status: "succeeded".into(),
                        error: None,
                    },
                },
            ],
        };
        assert!(validate_chat_sync_batch(&batch));
        let mut mismatch_id = batch.clone();
        mismatch_id.events[0].event_id = "req_sync_active_0001:99".into();
        assert!(!validate_chat_sync_batch(&mismatch_id));
        let mut non_monotonic = batch.clone();
        non_monotonic.events[1].daemon_seq = 6;
        non_monotonic.events[1].event_id = "req_sync_active_0001:6".into();
        assert!(!validate_chat_sync_batch(&non_monotonic));
        let mut forged_server_event = batch.clone();
        forged_server_event.events[0].event = ChatEventData::StopRequested;
        assert!(!validate_chat_sync_batch(&forged_server_event));
        let mut empty_batch = batch.clone();
        empty_batch.events.clear();
        assert!(!validate_chat_sync_batch(&empty_batch));

        let done = ChatSyncDone {
            message_type: CHAT_SYNC_DONE_TYPE.into(),
            environment_id: "env_sync".into(),
            connection_generation: 2,
            expected_system_account: "alice".into(),
            sessions: vec![
                ChatSyncSessionStatus {
                    session_id: "ses_sync".into(),
                    state: ChatSyncSessionState::Synced,
                    reason: None,
                    unverified_request_id: None,
                    active_interactions: vec!["permission:per_1".into()],
                    interactions: vec!["permission".into(), "question".into()],
                    supports_interrupt: true,
                    capabilities: None,
                },
                ChatSyncSessionStatus {
                    session_id: "ses_verify".into(),
                    state: ChatSyncSessionState::NeedsVerification,
                    reason: Some("history_incomplete".into()),
                    unverified_request_id: Some("req_sync_verify_0001".into()),
                    active_interactions: Vec::new(),
                    interactions: Vec::new(),
                    supports_interrupt: false,
                    capabilities: None,
                },
            ],
        };
        assert!(validate_chat_sync_done(&done));
        let mut synced_with_reason = done.clone();
        synced_with_reason.sessions[0].reason = Some("buffer_truncated".into());
        assert!(!validate_chat_sync_done(&synced_with_reason));
        let mut bad_reason = done.clone();
        bad_reason.sessions[1].reason = Some("raw upstream error".into());
        assert!(!validate_chat_sync_done(&bad_reason));
        let mut bad_interaction = done.clone();
        bad_interaction.sessions[0].active_interactions = vec!["invalid:1".into()];
        assert!(!validate_chat_sync_done(&bad_interaction));

        let ack = ChatEventAck {
            message_type: CHAT_EVENT_ACK_TYPE.into(),
            environment_id: "env_sync".into(),
            connection_generation: 2,
            session_id: "ses_sync".into(),
            event_id: None,
            through_daemon_seq: 7,
        };
        assert!(validate_chat_event_ack(&ack));
        let mut zero_ack = ack.clone();
        zero_ack.through_daemon_seq = 0;
        assert!(!validate_chat_event_ack(&zero_ack));

        let resolved_restart = ChatEventData::InteractionResolved {
            interaction_kind: InteractionKind::Permission,
            item_id: "per_1".into(),
            state: InteractionResolutionState::Uncertain,
            outcome: "server_restarted".into(),
            decision: Some(InteractionDecision::Once),
            answer_summary: None,
        };
        assert!(validate_interaction_event(&resolved_restart));
    }

    #[test]
    fn validate_chat_sync_batch_rejects_oversized_encoded_batches() {
        let make_batch = |count: usize, ch: char| {
            let chunk: String = std::iter::repeat_n(ch, MAX_CHAT_EVENT_TEXT_BYTES).collect();
            ChatSyncBatch {
                message_type: CHAT_SYNC_BATCH_TYPE.into(),
                environment_id: "env_sync".into(),
                connection_generation: 2,
                expected_system_account: "alice".into(),
                verified_request_id: None,
                events: (1..=count)
                    .map(|seq| ChatSyncEvent {
                        request_id: "req_sync_size_000001".into(),
                        session_id: "ses_sync".into(),
                        event_id: format!("req_sync_size_000001:{seq}"),
                        daemon_seq: seq as u64,
                        event: ChatEventData::Text {
                            message_id: format!("msg_{seq}"),
                            text: chunk.clone(),
                        },
                    })
                    .collect(),
            }
        };

        // 6 * 512 KiB ASCII events + JSON overhead fit within 6 * 512 KiB + 4 KiB.
        let fits = make_batch(6, 'a');
        assert!(serde_json::to_vec(&fits).unwrap().len() <= DAEMON_WS_MAX_MESSAGE_BYTES);
        assert!(validate_chat_sync_batch(&fits));

        // 7 * 512 KiB ASCII events stay far below MAX_CHAT_SYNC_BATCH_EVENTS (128)
        // and each event is individually valid, yet the encoded batch exceeds
        // DAEMON_WS_MAX_MESSAGE_BYTES and must be rejected.
        let oversized_ascii = make_batch(7, 'a');
        assert!(serde_json::to_vec(&oversized_ascii).unwrap().len() > DAEMON_WS_MAX_MESSAGE_BYTES);
        assert!(!validate_chat_sync_batch(&oversized_ascii));

        // JSON escaping expansion (`"` -> `\"`, 2x size) also pushes a 4-event
        // batch over DAEMON_WS_MAX_MESSAGE_BYTES and must be rejected.
        let oversized_escaped = make_batch(4, '"');
        assert!(
            serde_json::to_vec(&oversized_escaped).unwrap().len() > DAEMON_WS_MAX_MESSAGE_BYTES
        );
        assert!(!validate_chat_sync_batch(&oversized_escaped));
    }

    #[test]
    fn sync_round_metadata_covers_513_sessions_without_an_early_final_chunk() {
        let sessions = (0..513)
            .map(|index| ChatSyncSessionCursor {
                session_id: format!("session-{index}"),
                last_daemon_seq: 0,
                active_request_id: None,
                unverified_request_id: None,
                has_accepted_request: false,
            })
            .collect::<Vec<_>>();
        let chunks = sessions.chunks(MAX_CHAT_SYNC_SESSIONS).collect::<Vec<_>>();
        assert_eq!(chunks.len(), 2);
        for (index, chunk) in chunks.iter().enumerate() {
            let request = ChatSyncRequest {
                message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                environment_id: "env_round".into(),
                connection_generation: 1,
                expected_system_account: "alice".into(),
                sync_round_id: Some("round-513".into()),
                chunk_index: Some(index as u32),
                chunk_count: Some(2),
                final_chunk: Some(index == 1),
                sessions: (*chunk).to_vec(),
            };
            assert!(validate_chat_sync_request(&request));
        }
    }

    #[test]
    fn file_path_validation_rejects_traversal_git_and_control_chars() {
        assert_eq!(validate_relative_file_path("", true), Ok(vec![]));
        assert_eq!(validate_relative_file_path("", false), Err("invalid_path"));
        assert_eq!(
            validate_relative_file_path("src/lib.rs", false),
            Ok(vec!["src", "lib.rs"])
        );
        assert_eq!(
            validate_relative_file_path(".github/workflows/ci.yml", false),
            Ok(vec![".github", "workflows", "ci.yml"])
        );
        for bad in [
            "/etc/passwd",
            "src/",
            "src//lib.rs",
            ".",
            "..",
            "../secret",
            "src/../../secret",
            "src/./lib.rs",
            "src\\lib.rs",
            "src/\0bad",
            "src/\nnewline",
        ] {
            assert_eq!(
                validate_relative_file_path(bad, true),
                Err("invalid_path"),
                "path {bad:?}"
            );
        }
        for git_path in [".git", ".git/config", "sub/.git", "sub/.git/HEAD"] {
            assert_eq!(
                validate_relative_file_path(git_path, true),
                Err("git_path_forbidden"),
                "git path {git_path:?}"
            );
        }
    }

    #[test]
    fn file_request_and_response_enforce_binding_limits_and_semantics() {
        let req = FileRequest {
            message_type: FILE_REQUEST_TYPE.into(),
            request_id: "fil_req_0123456789abcdef".into(),
            session_id: "ses_1".into(),
            environment_id: "env_1".into(),
            instance_id: "opencode-work".into(),
            expected_system_account: "alice".into(),
            expected_generation: 3,
            root: "/tmp/workspace".into(),
            action: FILE_ACTION_READ.into(),
            path: "src/main.rs".into(),
            max_depth: None,
        };
        assert!(validate_file_request(&req));

        let mut zero_gen = req.clone();
        zero_gen.expected_generation = 0;
        assert!(!validate_file_request(&zero_gen));

        let mut git_req = req.clone();
        git_req.path = ".git/HEAD".into();
        assert!(!validate_file_request(&git_req));

        let mut rel_root = req.clone();
        rel_root.root = "relative/path".into();
        assert!(!validate_file_request(&rel_root));

        let digest = "a".repeat(64);
        let resp = FileResponse {
            message_type: FILE_RESPONSE_TYPE.into(),
            request_id: req.request_id.clone(),
            session_id: req.session_id.clone(),
            environment_id: req.environment_id.clone(),
            instance_id: req.instance_id.clone(),
            connection_generation: 3,
            root: req.root.clone(),
            action: FILE_ACTION_READ.into(),
            path: req.path.clone(),
            ok: true,
            complete: true,
            truncated: false,
            truncation_reason: None,
            content_kind: Some(FileContentKind::Text),
            nodes: Vec::new(),
            content: Some("hello\n".into()),
            size_bytes: Some(6),
            digest: Some(digest),
            error: None,
        };
        assert!(validate_file_response(&resp));

        // Truncated text must not claim complete or attach a digest.
        let mut truncated_with_digest = resp.clone();
        truncated_with_digest.complete = false;
        truncated_with_digest.truncated = true;
        truncated_with_digest.truncation_reason = Some("max_bytes".into());
        assert!(!validate_file_response(&truncated_with_digest));
        truncated_with_digest.digest = None;
        assert!(validate_file_response(&truncated_with_digest));

        // Invalid UTF-8 / binary must never carry content or digest or complete=true.
        let invalid_utf8 = FileResponse {
            complete: false,
            content_kind: Some(FileContentKind::InvalidUtf8),
            content: None,
            digest: None,
            ..resp.clone()
        };
        assert!(validate_file_response(&invalid_utf8));

        // Serialized response limit is enforced.
        let mut big = resp.clone();
        big.content = Some("\u{0001}".repeat(FILE_READ_MAX_BYTES));
        assert!(serde_json::to_vec(&big).unwrap().len() <= FILE_RESPONSE_MAX_BYTES);
        assert!(validate_file_response(&big));
        assert!(!validate_file_response_with_limit(&big, 1024));

        // Tree with unreadable directory must have complete=false; unreadable regular file
        // carries readable=false and permission_denied/unreadable.
        let mut tree_resp = FileResponse {
            action: FILE_ACTION_TREE.into(),
            path: String::new(),
            ok: true,
            complete: true,
            truncated: false,
            truncation_reason: None,
            content_kind: Some(FileContentKind::Tree),
            nodes: vec![
                FileTreeNode {
                    path: Some("locked.txt".into()),
                    parent_path: String::new(),
                    name: Some("locked.txt".into()),
                    kind: FileTreeNodeKind::File,
                    depth: 1,
                    size_bytes: Some(5),
                    readable: false,
                    truncated: false,
                    error: Some("permission_denied".into()),
                },
                FileTreeNode {
                    path: Some("secret_dir".into()),
                    parent_path: String::new(),
                    name: Some("secret_dir".into()),
                    kind: FileTreeNodeKind::Directory,
                    depth: 1,
                    size_bytes: None,
                    readable: false,
                    truncated: false,
                    error: Some("permission_denied".into()),
                },
            ],
            content: None,
            size_bytes: None,
            digest: None,
            ..resp
        };
        assert!(!validate_file_response(&tree_resp));
        tree_resp.complete = false;
        assert!(validate_file_response(&tree_resp));
    }

    #[test]
    fn git_request_and_response_enforce_binding_baseline_limits_and_semantics() {
        let status_req = GitRequest {
            message_type: GIT_REQUEST_TYPE.into(),
            request_id: "git_req_0123456789abcdef".into(),
            session_id: "ses_1".into(),
            environment_id: "env_1".into(),
            instance_id: "opencode-work".into(),
            expected_system_account: "alice".into(),
            expected_generation: 2,
            root: "/tmp/workspace".into(),
            action: GIT_ACTION_STATUS.into(),
            path: String::new(),
            scope: None,
        };
        assert!(validate_git_request(&status_req));

        let mut status_with_path = status_req.clone();
        status_with_path.path = "a.txt".into();
        assert!(!validate_git_request(&status_with_path));

        let mut status_with_scope = status_req.clone();
        status_with_scope.scope = Some(GitDiffScope::Staged);
        assert!(!validate_git_request(&status_with_scope));

        let diff_req = GitRequest {
            action: GIT_ACTION_DIFF.into(),
            path: "src/lib.rs".into(),
            scope: Some(GitDiffScope::Staged),
            ..status_req.clone()
        };
        assert!(validate_git_request(&diff_req));

        let mut diff_missing_scope = diff_req.clone();
        diff_missing_scope.scope = None;
        assert!(!validate_git_request(&diff_missing_scope));

        let mut diff_git_path = diff_req.clone();
        diff_git_path.path = ".git/config".into();
        assert!(!validate_git_request(&diff_git_path));

        let mut diff_traversal = diff_req.clone();
        diff_traversal.path = "../outside.txt".into();
        assert!(!validate_git_request(&diff_traversal));

        let repo = GitRepoInfo {
            is_worktree: true,
            branch: Some("main".into()),
            head_oid: Some("1".repeat(40)),
            unborn: false,
            clean: false,
        };
        let status_resp = GitResponse {
            message_type: GIT_RESPONSE_TYPE.into(),
            request_id: status_req.request_id.clone(),
            session_id: status_req.session_id.clone(),
            environment_id: status_req.environment_id.clone(),
            instance_id: status_req.instance_id.clone(),
            connection_generation: 2,
            root: status_req.root.clone(),
            action: GIT_ACTION_STATUS.into(),
            path: String::new(),
            scope: None,
            ok: true,
            complete: true,
            truncated: false,
            truncation_reason: None,
            content_kind: Some(GitContentKind::GitStatus),
            repo: Some(repo.clone()),
            baseline: None,
            status_entries: vec![
                GitStatusEntry {
                    path: Some("renamed.txt".into()),
                    orig_path: Some("old.txt".into()),
                    staged: GitChangeKind::Renamed,
                    unstaged: GitChangeKind::Unmodified,
                    untracked: false,
                    renamed: true,
                    binary: false,
                    submodule: false,
                    invalid_utf8: false,
                },
                GitStatusEntry {
                    path: Some("libs/sub".into()),
                    orig_path: None,
                    staged: GitChangeKind::Unmodified,
                    unstaged: GitChangeKind::Modified,
                    untracked: false,
                    renamed: false,
                    binary: false,
                    submodule: true,
                    invalid_utf8: false,
                },
            ],
            content: None,
            size_bytes: None,
            digest: None,
            binary: false,
            submodule: true,
            renamed: true,
            error: None,
        };
        assert!(validate_git_response(&status_resp));

        // Summary flags must agree with status entries.
        let mut wrong_flags = status_resp.clone();
        wrong_flags.submodule = false;
        assert!(!validate_git_response(&wrong_flags));

        // Status must never attach a digest.
        let mut status_with_digest = status_resp.clone();
        status_with_digest.digest = Some("a".repeat(64));
        assert!(!validate_git_response(&status_with_digest));

        // Diff response enforces fixed baseline and complete-only digest.
        let diff_resp = GitResponse {
            action: GIT_ACTION_DIFF.into(),
            path: "src/lib.rs".into(),
            scope: Some(GitDiffScope::Staged),
            content_kind: Some(GitContentKind::Diff),
            repo: Some(repo),
            baseline: Some("head_to_index".into()),
            status_entries: Vec::new(),
            content: Some("diff --git a/src/lib.rs b/src/lib.rs\n".into()),
            size_bytes: Some(37),
            digest: Some("b".repeat(64)),
            binary: false,
            submodule: false,
            renamed: false,
            ..status_resp.clone()
        };
        assert!(validate_git_response(&diff_resp));

        // Mismatched baseline is rejected.
        let mut bad_baseline = diff_resp.clone();
        bad_baseline.baseline = Some("index_to_worktree".into());
        assert!(!validate_git_response(&bad_baseline));

        // Truncated diff must never carry digest or complete=true.
        let mut truncated_diff = diff_resp.clone();
        truncated_diff.complete = false;
        truncated_diff.truncated = true;
        truncated_diff.truncation_reason = Some("max_bytes".into());
        assert!(!validate_git_response(&truncated_diff));
        truncated_diff.digest = None;
        assert!(validate_git_response(&truncated_diff));

        // Binary diff must never carry content, digest, or complete=true.
        let binary_diff = GitResponse {
            complete: false,
            content_kind: Some(GitContentKind::Binary),
            content: None,
            digest: None,
            binary: true,
            ..diff_resp.clone()
        };
        assert!(validate_git_response(&binary_diff));

        // Serialized limit check.
        assert!(!validate_git_response_with_limit(&diff_resp, 128));

        // Error response rejects unknown error codes and non-empty payloads.
        let err_resp = GitResponse {
            ok: false,
            complete: false,
            truncated: false,
            truncation_reason: None,
            content_kind: None,
            repo: None,
            baseline: None,
            status_entries: Vec::new(),
            content: None,
            size_bytes: None,
            digest: None,
            binary: false,
            submodule: false,
            renamed: false,
            error: Some("git_config_forbidden".into()),
            ..status_resp
        };
        assert!(validate_git_response(&err_resp));
        let mut raw_stderr_err = err_resp;
        raw_stderr_err.error = Some("fatal: raw stderr leaked".into());
        assert!(!validate_git_response(&raw_stderr_err));
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn windows_direct_chat_directory_requires_an_unambiguous_drive_path() {
        for path in [r"C:\试用 工作\repo", r"d:\work\.cache"] {
            assert!(is_windows_direct_chat_directory(path));
            assert!(!valid_file_root(path));
        }
        for path in [
            "",
            "/",
            "C:",
            r"C:\",
            r"C:work",
            r"\work",
            r"\\server\share",
            r"\\?\C:\work",
            r"\\.\C:\work",
            "C:/work",
            r"C:\a/b",
            r"C:\a\\b",
            r"C:\a\",
            r"C:\.",
            r"C:\work\..\a",
            r"C:\a:stream",
            r"C:\a.",
            r"C:\a ",
            r"C:\a?",
            r"C:\COM¹.txt",
            r"C:\lpt3",
            r"C:\NuL .txt",
            "C:\\a\n",
            r"无:\a",
        ] {
            assert!(!is_windows_direct_chat_directory(path), "{path:?}");
        }
        let limit = format!("C:\\x{}", "中".repeat(1364));
        assert!(is_windows_direct_chat_directory(&limit));
        assert!(!is_windows_direct_chat_directory(&(limit + "x")));
    }

    fn confirmed_projection() -> TargetCapabilityProjection {
        TargetCapabilityProjection {
            tool: TOOL_OPENCODE.into(),
            instance_id: "oc-demo".into(),
            connection_generation: 7,
            interactions: InteractionCapabilityEntries {
                permission: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
                question: CapabilityEntry::confirmed(false, CapabilitySource::Probe),
            },
            supports_interrupt: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
            supports_history_replay: CapabilityEntry::confirmed(
                true,
                CapabilitySource::AdapterProjection,
            ),
            supports_permission_reject_message: CapabilityEntry::confirmed(
                true,
                CapabilitySource::Probe,
            ),
            supports_steer: CapabilityEntry::confirmed(false, CapabilitySource::AdapterProjection),
            supports_tool_injection: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
            supports_config_options: CapabilityEntry::confirmed(
                true,
                CapabilitySource::AdapterProjection,
            ),
            config_options: vec![ConfigOptionProjection {
                id: "reasoning_effort".into(),
                label: "Reasoning Effort".into(),
                kind: "select".into(),
                current_value: Some("medium".into()),
                choices: vec![
                    ConfigOptionChoiceProjection {
                        value: "medium".into(),
                        label: "Medium".into(),
                        description: String::new(),
                    },
                    ConfigOptionChoiceProjection {
                        value: "high".into(),
                        label: "High".into(),
                        description: "Deeper analysis".into(),
                    },
                ],
                source: ConfigOptionSource::Native,
            }],
        }
    }

    #[test]
    fn bot_memory_rejects_unknown_modes_and_noncanonical_directory_keys() {
        let mut data =
            serde_json::json!({"mode":"native","scope":"a".repeat(64),"proof":"b".repeat(64)});
        let parse = |v| serde_json::from_value::<BotMemory>(v);
        assert!(parse(data.clone()).unwrap().is_valid());
        data["scope"] = "../other".into();
        assert!(!parse(data.clone()).unwrap().is_valid());
        data["mode"] = "external".into();
        assert!(parse(data).is_err());
    }

    #[test]
    fn capability_frames_project_tri_state_and_fail_closed() {
        // Tri-state wire names and `#[serde(other)]` folding of unknown states.
        for (state, name) in [
            (CapabilityState::Supported, "supported"),
            (CapabilityState::Unsupported, "unsupported"),
            (CapabilityState::Blocked, "blocked"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), name);
        }
        assert_eq!(
            serde_json::from_str::<CapabilityState>("\"totally-new\"").unwrap(),
            CapabilityState::Blocked
        );
        assert_eq!(
            serde_json::from_str::<CapabilitySource>("\"mystery\"").unwrap(),
            CapabilitySource::Unknown
        );
        assert_eq!(
            serde_json::from_str::<InteractionCapabilityEntries>(
                r#"{"permission":{"state":"supported","source":"probe"},"question":{"state":"brand-new","source":"probe"}}"#
            )
            .unwrap()
            .supported_kinds(),
            vec!["permission".to_owned()]
        );

        let projection = confirmed_projection();
        assert!(validate_target_capability_projection(
            &projection,
            "oc-demo",
            7
        ));
        assert!(projection.is_fully_confirmed());
        assert!(!projection.is_blocked());
        let blocked = TargetCapabilityProjection::blocked(TOOL_CODEX, "cx-demo", 3);
        assert!(blocked.is_blocked());
        assert!(!blocked.is_fully_confirmed());
        assert!(validate_target_capability_projection(
            &blocked, "cx-demo", 3
        ));
        assert_eq!(blocked.interactions.supported_kinds(), Vec::<String>::new());

        // Validation fails closed on binding, evidence and limit breaches.
        assert!(!validate_target_capability_projection(
            &projection,
            "other",
            7
        ));
        assert!(!validate_target_capability_projection(
            &projection,
            "oc-demo",
            8
        ));
        let mut unknown_tool = projection.clone();
        unknown_tool.tool = "shell".into();
        assert!(!validate_target_capability_projection(
            &unknown_tool,
            "oc-demo",
            7
        ));
        let mut unsupported_evidence = projection.clone();
        unsupported_evidence.supports_interrupt = CapabilityEntry::BLOCKED;
        assert!(validate_target_capability_projection(
            &unsupported_evidence,
            "oc-demo",
            7
        ));
        let mut claimed_without_evidence = projection.clone();
        claimed_without_evidence.supports_interrupt.source = CapabilitySource::Unknown;
        assert!(!validate_target_capability_projection(
            &claimed_without_evidence,
            "oc-demo",
            7
        ));
        let mut options_without_support = projection.clone();
        options_without_support.supports_config_options.state = CapabilityState::Unsupported;
        assert!(!validate_target_capability_projection(
            &options_without_support,
            "oc-demo",
            7
        ));
        options_without_support.config_options.clear();
        assert!(validate_target_capability_projection(
            &options_without_support,
            "oc-demo",
            7
        ));
        let mut duplicate_ids = projection.clone();
        duplicate_ids.config_options = vec![
            projection.config_options[0].clone(),
            projection.config_options[0].clone(),
        ];
        assert!(!validate_target_capability_projection(
            &duplicate_ids,
            "oc-demo",
            7
        ));
        let mut duplicate_choice = projection.clone();
        duplicate_choice.config_options[0].choices[1].value = "medium".into();
        assert!(!validate_target_capability_projection(
            &duplicate_choice,
            "oc-demo",
            7
        ));
        let mut too_many_options = projection.clone();
        too_many_options.config_options = (0..=MAX_CONFIG_OPTIONS)
            .map(|index| ConfigOptionProjection {
                id: format!("option-{index}"),
                ..projection.config_options[0].clone()
            })
            .collect();
        assert!(!validate_target_capability_projection(
            &too_many_options,
            "oc-demo",
            7
        ));
        let mut too_many_choices = projection.clone();
        too_many_choices.config_options[0].choices = (0..=MAX_CONFIG_OPTION_CHOICES)
            .map(|index| ConfigOptionChoiceProjection {
                value: format!("choice-{index}"),
                ..projection.config_options[0].choices[0].clone()
            })
            .collect();
        assert!(!validate_target_capability_projection(
            &too_many_choices,
            "oc-demo",
            7
        ));
        for bad in [" padded", "line\nbreak", "tab\tchar"] {
            let mut bad_string = projection.clone();
            bad_string.config_options[0].label = bad.into();
            assert!(!validate_target_capability_projection(
                &bad_string,
                "oc-demo",
                7
            ));
        }
        let mut zero_generation = projection.clone();
        zero_generation.connection_generation = 0;
        assert!(!validate_target_capability_projection(
            &zero_generation,
            "oc-demo",
            0
        ));

        // TargetResponse: additive optional field, omitted when absent or !ok.
        let mut response = TargetResponse {
            bot_memory_proof: None,
            supports_bot_prompt: false,
            message_type: TARGET_RESPONSE_TYPE.into(),
            request_id: "tgt_abc".into(),
            environment_id: "env-demo".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            ok: true,
            instances: Vec::new(),
            instance_id: Some("oc-demo".into()),
            directory: Some("/workspace/demo".into()),
            canonical_directory: Some("/workspace/demo".into()),
            models: Vec::new(),
            interactions: vec!["permission".into()],
            supports_interrupt: true,
            supports_delegation: false,
            capabilities: Some(projection.clone()),
            error: None,
        };
        let wire = serde_json::to_value(&response).unwrap();
        assert_eq!(wire["capabilities"]["connection_generation"], 7);
        assert_eq!(
            wire["capabilities"]["supports_config_options"]["state"],
            "supported"
        );
        assert_eq!(
            wire["capabilities"]["config_options"][0]["choices"][0]["description"],
            ""
        );
        assert!(
            wire.get("config_options").is_none(),
            "projection must not be flattened"
        );
        assert_eq!(
            serde_json::from_value::<TargetResponse>(wire)
                .unwrap()
                .capabilities,
            Some(projection.clone())
        );
        assert_eq!(
            response
                .effective_capabilities()
                .map(|value| value.tool.as_str()),
            Some(TOOL_OPENCODE)
        );
        response.ok = false;
        assert!(response.effective_capabilities().is_none());
        response.capabilities = None;
        let legacy = serde_json::to_value(&response).unwrap();
        assert!(legacy.get("capabilities").is_none());
        let mut legacy_json = legacy.clone();
        legacy_json
            .as_object_mut()
            .unwrap()
            .remove("supports_interrupt");
        legacy_json.as_object_mut().unwrap().remove("interactions");
        let legacy_response: TargetResponse = serde_json::from_value(legacy_json).unwrap();
        assert!(legacy_response.capabilities.is_none());
        assert!(!legacy_response.supports_interrupt);

        // A malformed or newer-shaped projection never breaks the frame.
        let mut malformed = serde_json::to_value(&TargetResponse {
            capabilities: Some(projection.clone()),
            ok: true,
            ..response.clone()
        })
        .unwrap();
        malformed["capabilities"] = serde_json::json!({
            "tool": "opencode",
            "instance_id": "oc-demo",
            "connection_generation": "7",
            "supports_interrupt": {"state": "supported"},
            "brand_new_field": true
        });
        let tolerant: TargetResponse = serde_json::from_value(malformed).unwrap();
        assert!(tolerant.capabilities.is_none());
        let mut newer_state = serde_json::to_value(&TargetResponse {
            capabilities: Some(projection.clone()),
            ok: true,
            ..response.clone()
        })
        .unwrap();
        newer_state["capabilities"]["supports_steer"]["state"] = serde_json::json!("someday");
        let folded: TargetResponse = serde_json::from_value(newer_state).unwrap();
        assert_eq!(
            folded
                .capabilities
                .as_ref()
                .map(|value| value.supports_steer.state),
            Some(CapabilityState::Blocked)
        );

        // ChatAck carries the projection only for the bound instance/session.
        let mut ack = ChatAck {
            message_type: CHAT_ACK_TYPE.into(),
            request_id: "req_capability_0001".into(),
            environment_id: "env-demo".into(),
            session_id: "ses_demo".into(),
            ok: true,
            error: None,
            interactions: vec!["permission".into()],
            supports_interrupt: true,
            capabilities: Some(projection.clone()),
        };
        assert_eq!(ack.effective_capabilities(), Some(&projection));
        let ack_wire = serde_json::to_value(&ack).unwrap();
        assert_eq!(ack_wire["capabilities"]["instance_id"], "oc-demo");
        let mut failed = ack.clone();
        failed.ok = false;
        failed.error = Some("query_failed".into());
        assert!(failed.effective_capabilities().is_none());
        let mut legacy_ack = serde_json::to_value(&ChatAck {
            capabilities: None,
            ..ack.clone()
        })
        .unwrap();
        legacy_ack.as_object_mut().unwrap().remove("interactions");
        legacy_ack
            .as_object_mut()
            .unwrap()
            .remove("supports_interrupt");
        let legacy_ack: ChatAck = serde_json::from_value(legacy_ack).unwrap();
        assert!(legacy_ack.capabilities.is_none());
        ack.capabilities = None;
        assert!(
            serde_json::to_value(&ack)
                .unwrap()
                .get("capabilities")
                .is_none()
        );

        // ChatSyncSessionStatus: projection bound to the frame generation and
        // only allowed on `Synced`.
        let status = ChatSyncSessionStatus {
            session_id: "ses_sync".into(),
            state: ChatSyncSessionState::Synced,
            reason: None,
            unverified_request_id: None,
            active_interactions: Vec::new(),
            interactions: vec!["permission".into()],
            supports_interrupt: true,
            capabilities: Some(projection.clone()),
        };
        let mut done = ChatSyncDone {
            message_type: CHAT_SYNC_DONE_TYPE.into(),
            environment_id: "env-demo".into(),
            connection_generation: 7,
            expected_system_account: "alice".into(),
            sessions: vec![status.clone()],
        };
        assert!(validate_chat_sync_done(&done));
        assert_eq!(status.effective_capabilities(), Some(&projection));
        done.sessions[0].state = ChatSyncSessionState::NeedsVerification;
        done.sessions[0].reason = Some("history_incomplete".into());
        assert!(!validate_chat_sync_done(&done));
        assert!(done.sessions[0].effective_capabilities().is_none());
        done.sessions[0].capabilities = None;
        assert!(validate_chat_sync_done(&done));
        done.sessions[0] = status.clone();
        done.connection_generation = 8;
        assert!(!validate_chat_sync_done(&done));
        done.connection_generation = 7;
        let mut cross_instance = status.clone();
        cross_instance.capabilities = Some(TargetCapabilityProjection {
            instance_id: "../escape".into(),
            ..projection.clone()
        });
        done.sessions[0] = cross_instance;
        assert!(!validate_chat_sync_done(&done));
        done.sessions[0] = status;
        let status_wire = serde_json::to_value(&done).unwrap();
        assert_eq!(
            status_wire["sessions"][0]["capabilities"]["tool"],
            "opencode"
        );
        let mut stale_generation = serde_json::to_value(&done).unwrap();
        stale_generation["sessions"][0]["capabilities"]["connection_generation"] =
            serde_json::json!(6);
        let stale: ChatSyncDone = serde_json::from_value(stale_generation).unwrap();
        assert_eq!(
            stale.sessions[0]
                .capabilities
                .as_ref()
                .map(|value| value.connection_generation),
            Some(6)
        );
        assert!(!validate_chat_sync_done(&stale));
    }
}

#[cfg(test)]
mod chat_reference_tests {
    use super::*;

    fn binding(generation: u64) -> FileSessionBinding {
        FileSessionBinding {
            account: "alice".into(),
            session_id: "ses_000000000000000000000001".into(),
            environment_id: "env_000000000000000000000001".into(),
            instance_id: "opencode-work".into(),
            system_account: "alice_os".into(),
            connection_generation: generation,
            root: "/workspace".into(),
        }
    }

    fn file_reference(path: &str, generation: u64) -> ChatReference {
        ChatReference {
            kind: ReferenceKind::File,
            path: path.into(),
            digest: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            binding: binding(generation),
            diff_scope: None,
            baseline: None,
        }
    }

    fn diff_reference(path: &str, scope: GitDiffScope, generation: u64) -> ChatReference {
        ChatReference {
            kind: ReferenceKind::Diff,
            path: path.into(),
            digest: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            binding: binding(generation),
            diff_scope: Some(scope),
            baseline: Some(scope.baseline_str().into()),
        }
    }

    #[test]
    fn chat_reference_wire_keeps_null_fields_and_protocol_binding_is_forward_compatible() {
        let reference = file_reference("src/lib.rs", 1);
        let value = serde_json::to_value(&reference).unwrap();
        assert_eq!(value["kind"], "file");
        assert!(value.get("diff_scope").unwrap().is_null());
        assert!(value.get("baseline").unwrap().is_null());
        let round_trip: ChatReference = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip, reference);

        // Protocol-level binding remains forward-compatible for non-HTTP frames.
        let mut future = serde_json::to_value(binding(1)).unwrap();
        future["future_field"] = serde_json::json!("ignored");
        let parsed: FileSessionBinding = serde_json::from_value(future).unwrap();
        assert_eq!(parsed, binding(1));

        // Old ChatSubmit frames without references default to the empty array.
        let legacy = serde_json::json!({
            "type": "chat_submit",
            "request_id": "req_000000000000000000001",
            "session_id": "ses_000000000000000000000001",
            "environment_id": "env_000000000000000000000001",
            "instance_id": "opencode-work",
            "directory": "/workspace",
            "provider_id": "litellm",
            "model_id": "glm",
            "variant": "default",
            "text": "hello"
        });
        let submit: ChatSubmit = serde_json::from_value(legacy).unwrap();
        assert!(submit.references.is_empty());
        let encoded = serde_json::to_string(&submit).unwrap();
        assert!(!encoded.contains("delegation_generation"));
        let marked = |value: &str| {
            encoded.replacen('{', &format!(r#"{{"delegation_generation":{value},"#), 1)
        };
        for value in [
            "null",
            "0",
            "-1",
            "1.5",
            r#""3""#,
            r#"1,"delegation_generation":2"#,
        ] {
            assert!(
                serde_json::from_str::<ChatSubmit>(&marked(value)).is_err(),
                "{value}"
            );
        }
        let marked: ChatSubmit = serde_json::from_str(&marked("3")).unwrap();
        assert_eq!(
            serde_json::to_value(marked).unwrap()["delegation_generation"],
            3
        );
    }

    #[test]
    fn chat_reference_validation_enforces_kind_path_digest_scope_and_baseline() {
        assert!(validate_chat_reference(&file_reference("src/lib.rs", 1)).is_ok());
        assert!(validate_chat_reference(&diff_reference("", GitDiffScope::Staged, 1)).is_ok());

        let mut bad = file_reference("", 1);
        assert!(validate_chat_reference(&bad).is_err());
        bad = file_reference("../escape", 1);
        assert!(validate_chat_reference(&bad).is_err());
        bad = file_reference(".git/config", 1);
        assert!(validate_chat_reference(&bad).is_err());
        bad = file_reference("src/lib.rs", 1);
        bad.digest = "A".repeat(64);
        assert!(validate_chat_reference(&bad).is_err());
        bad.digest = "a".repeat(63);
        assert!(validate_chat_reference(&bad).is_err());
        bad = file_reference("src/lib.rs", 1);
        bad.diff_scope = Some(GitDiffScope::Staged);
        assert!(validate_chat_reference(&bad).is_err());
        bad = file_reference("src/lib.rs", 1);
        bad.baseline = Some("head_to_index".into());
        assert!(validate_chat_reference(&bad).is_err());

        let mut bad_diff = diff_reference("src/lib.rs", GitDiffScope::Unstaged, 1);
        bad_diff.baseline = Some("head_to_index".into());
        assert!(validate_chat_reference(&bad_diff).is_err());
        bad_diff.baseline = None;
        assert!(validate_chat_reference(&bad_diff).is_err());
        bad_diff = diff_reference("src/lib.rs", GitDiffScope::Unstaged, 1);
        bad_diff.diff_scope = None;
        assert!(validate_chat_reference(&bad_diff).is_err());

        let mut bad_binding = file_reference("src/lib.rs", 1);
        bad_binding.binding.connection_generation = 0;
        assert!(validate_chat_reference(&bad_binding).is_err());
        bad_binding = file_reference("src/lib.rs", 1);
        bad_binding.binding.account = " ".into();
        assert!(validate_chat_reference(&bad_binding).is_err());
        bad_binding = file_reference("src/lib.rs", 1);
        bad_binding.binding.root = "relative".into();
        assert!(validate_chat_reference(&bad_binding).is_err());
    }

    #[test]
    fn chat_reference_sort_and_duplicate_rules_are_deterministic() {
        let older = file_reference("a.txt", 2);
        let later = file_reference("b.txt", 10);
        let diff = diff_reference("z.txt", GitDiffScope::Staged, 1);
        // diff sorts before file regardless of path; generation compares numerically.
        let (canonical, json) =
            canonical_chat_references(&[later.clone(), diff.clone(), older.clone()]).unwrap();
        assert_eq!(
            canonical
                .iter()
                .map(|r| (
                    r.kind.as_str(),
                    r.path.as_str(),
                    r.binding.connection_generation
                ))
                .collect::<Vec<_>>(),
            vec![
                ("diff", "z.txt", 1),
                ("file", "a.txt", 2),
                ("file", "b.txt", 10)
            ]
        );
        assert!(json.contains("\"connection_generation\":2"));
        // Numeric (not decimal text) generation ordering: 2 < 10.
        let gen2 = file_reference("same.txt", 2);
        let gen10 = file_reference("same.txt", 10);
        assert_eq!(
            compare_chat_references(&gen2, &gen10),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_chat_references(&diff, &file_reference("a.txt", 1)),
            std::cmp::Ordering::Less
        );
        // kind literal order is also validated against serde wire names.
        let parsed: Vec<ChatReference> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, canonical);
        assert!(parse_chat_references_json(&json).is_ok());

        // Same logical target is rejected even with a different digest.
        let mut different_digest = older.clone();
        different_digest.digest = "0".repeat(64);
        assert_eq!(
            canonical_chat_references(&[older.clone(), different_digest]).unwrap_err(),
            "request_conflict"
        );
        assert_eq!(
            canonical_chat_references(&[older.clone(), older.clone()]).unwrap_err(),
            "request_conflict"
        );
        // Different diff_scope is a different logical target.
        let staged = diff_reference("z.txt", GitDiffScope::Staged, 1);
        let unstaged = diff_reference("z.txt", GitDiffScope::Unstaged, 1);
        assert!(canonical_chat_references(&[staged, unstaged]).is_ok());
    }

    #[test]
    fn chat_reference_limits_enforce_count_item_and_total_bytes() {
        let refs = (0..MAX_CHAT_REFERENCES + 1)
            .map(|i| file_reference(&format!("f{i}.txt"), 1))
            .collect::<Vec<_>>();
        assert_eq!(
            canonical_chat_references(&refs).unwrap_err(),
            "invalid_request"
        );

        let mut huge = file_reference("a.txt", 1);
        huge.binding.root = format!("/{}", "a".repeat(9000));
        assert_eq!(
            canonical_chat_references(&[huge]).unwrap_err(),
            "invalid_request"
        );

        // 8 individually valid references whose concatenated JSON exceeds 32 KiB.
        let mut total = Vec::new();
        for i in 0..8 {
            let mut reference = file_reference(&format!("{i}.txt"), 1);
            reference.binding.root = format!("/{}", "r".repeat(3900));
            total.push(reference);
        }
        assert_eq!(
            canonical_chat_references(&total).unwrap_err(),
            "invalid_request"
        );
    }

    #[test]
    fn target_response_rejects_duplicate_keys_before_capability_fallback() {
        let base = r#"{"type":"target_response","request_id":"req","environment_id":"env","action":"check_directory","ok":true}"#;
        assert!(parse_target_response(base).is_ok());
        for fields in [
            r#""type":"target_response""#,
            r#""\u0074ype":"target_response""#,
            r#""capabilities":null,"capabilities":{}"#,
            r#""capabilities":{"connection_generation":1,"connection_generation":2}"#,
            r#""extra":[{"outer":{"🚀":0,"\ud83d\ude80":1}}]"#,
        ] {
            let text = format!("{},{fields}}}", &base[..base.len() - 1]);
            assert!(parse_target_response(&text).is_err(), "{fields}");
        }
    }

    #[test]
    fn target_response_wire_preserves_tristate_capabilities_without_raw_payload() {
        let base_json = serde_json::json!({
            "type": TARGET_RESPONSE_TYPE,
            "request_id": "tgt_tri_0001",
            "environment_id": "env-demo",
            "action": TARGET_ACTION_CHECK_DIRECTORY,
            "ok": true,
            "instance_id": "oc-demo",
            "directory": "/workspace/demo",
            "canonical_directory": "/workspace/demo",
            "models": [],
            "interactions": ["permission"],
            "supports_interrupt": true,
            "supports_delegation": true
        });

        // 1. Absent: legacy Daemon without capabilities field.
        let absent = parse_target_response_value(base_json.clone()).unwrap();
        assert_eq!(absent.capabilities_wire, TargetCapabilitiesWire::Absent);
        assert!(absent.response.capabilities.is_none());
        assert!(absent.effective_capabilities().is_none());

        // 2. PresentValid: full valid projection.
        let valid_projection = TargetCapabilityProjection {
            tool: TOOL_OPENCODE.into(),
            instance_id: "oc-demo".into(),
            connection_generation: 3,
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
            supports_config_options: CapabilityEntry::BLOCKED,
            config_options: Vec::new(),
        };
        let mut valid_json = base_json.clone();
        valid_json["capabilities"] = serde_json::to_value(&valid_projection).unwrap();
        let present_valid = parse_target_response_value(valid_json).unwrap();
        assert_eq!(
            present_valid.capabilities_wire,
            TargetCapabilitiesWire::PresentValid(valid_projection.clone())
        );
        assert_eq!(
            present_valid.effective_capabilities(),
            Some(&valid_projection)
        );

        // 3. PresentInvalid: null, wrong type, malformed shape, unknown field,
        // unknown state enum, or blocked+non-unknown source all stay PresentInvalid.
        let cases = [
            (serde_json::Value::Null, CapabilityParseErrorKind::NullValue),
            (
                serde_json::json!("secret_raw_payload_never_retained"),
                CapabilityParseErrorKind::WrongType,
            ),
            (serde_json::json!(42), CapabilityParseErrorKind::WrongType),
            (
                serde_json::json!({
                    "tool": "opencode",
                    "instance_id": "oc-demo",
                    "connection_generation": "3",
                    "brand_new_field": "secret_value"
                }),
                CapabilityParseErrorKind::MalformedShape,
            ),
            (
                {
                    let mut bad_enum = serde_json::to_value(&valid_projection).unwrap();
                    bad_enum["supports_steer"]["state"] = serde_json::json!("someday");
                    bad_enum
                },
                CapabilityParseErrorKind::MalformedShape,
            ),
            (
                {
                    let mut bad_blocked = serde_json::to_value(&valid_projection).unwrap();
                    bad_blocked["supports_config_options"] =
                        serde_json::json!({"state": "blocked", "source": "probe"});
                    bad_blocked
                },
                CapabilityParseErrorKind::MalformedShape,
            ),
            (
                {
                    let mut extra_key = serde_json::to_value(&valid_projection).unwrap();
                    extra_key["extra"] = serde_json::json!(true);
                    extra_key
                },
                CapabilityParseErrorKind::MalformedShape,
            ),
        ];

        for (bad_cap, expected_kind) in cases {
            let mut malformed = base_json.clone();
            malformed["capabilities"] = bad_cap;
            let parsed = parse_target_response(&malformed.to_string()).unwrap();
            assert_eq!(
                parsed.capabilities_wire,
                TargetCapabilitiesWire::PresentInvalid(CapabilityProjectionInvalid {
                    raw_present: true,
                    parse_error_kind: expected_kind,
                    request_id: Some("tgt_tri_0001".into()),
                })
            );
            assert!(parsed.capabilities_wire.is_present_invalid());
            assert!(parsed.response.capabilities.is_none());
            assert!(parsed.effective_capabilities().is_none());
            let debug_repr = format!("{:?}", parsed.capabilities_wire);
            assert!(!debug_repr.contains("secret_raw_payload"));
            assert!(!debug_repr.contains("secret_value"));
        }
    }
}

#[cfg(test)]
mod target_cancel_tests {
    use super::*;

    #[test]
    fn target_cancel_wire_roundtrip_and_unknown_field_tolerance() {
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(TARGET_CANCEL_TYPE, "target_cancel");

        let full = TargetCancel {
            message_type: TARGET_CANCEL_TYPE.to_owned(),
            request_id: "tgt_cancel_0001".to_owned(),
            environment_id: "env_demo".to_owned(),
            connection_generation: Some(7),
        };
        let wire = serde_json::to_value(&full).unwrap();
        assert_eq!(wire["type"], "target_cancel");
        assert_eq!(wire["request_id"], "tgt_cancel_0001");
        assert_eq!(wire["environment_id"], "env_demo");
        assert_eq!(wire["connection_generation"], 7);
        assert_eq!(serde_json::from_value::<TargetCancel>(wire).unwrap(), full);

        let legacy = TargetCancel {
            message_type: TARGET_CANCEL_TYPE.to_owned(),
            request_id: "tgt_cancel_0002".to_owned(),
            environment_id: "env_demo".to_owned(),
            connection_generation: None,
        };
        let wire = serde_json::to_value(&legacy).unwrap();
        assert!(wire.get("connection_generation").is_none());
        assert_eq!(
            serde_json::from_value::<TargetCancel>(wire).unwrap(),
            legacy
        );

        // Unknown fields are tolerated on decode (forward compatible additive frame).
        let tolerant: TargetCancel = serde_json::from_value(serde_json::json!({
            "type": "target_cancel",
            "request_id": "tgt_cancel_0003",
            "environment_id": "env_demo",
            "connection_generation": 9,
            "future_field": {"ignored": true}
        }))
        .unwrap();
        assert_eq!(tolerant.message_type, TARGET_CANCEL_TYPE);
        assert_eq!(tolerant.request_id, "tgt_cancel_0003");
        assert_eq!(tolerant.connection_generation, Some(9));
    }
}
