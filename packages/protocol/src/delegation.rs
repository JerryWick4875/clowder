//! Delegation wire frames, nested DTOs, canonical fingerprint, strict reference
//! wrappers and bounded validation helpers (S5 #100, additive to
//! `PROTOCOL_VERSION = 1`).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::{
    ChatReference, DAEMON_WS_MAX_MESSAGE_BYTES, FileSessionBinding, GitDiffScope, ReferenceKind,
    canonical_chat_references, is_valid_chat_request_id, is_valid_instance_id,
    validate_chat_reference,
};

/// Top-level WSS frame `type` tags for delegation (11 frames total).
pub const DELEGATION_CALL_TYPE: &str = "delegation_call";
pub const DELEGATION_RESULT_TYPE: &str = "delegation_result";
pub const DELEGATION_SUBMIT_TYPE: &str = "delegation_submit";
pub const DELEGATION_SUBMIT_ACK_TYPE: &str = "delegation_submit_ack";
pub const DELEGATION_EVENT_TYPE: &str = "delegation_event";
pub const DELEGATION_EVENT_ACK_TYPE: &str = "delegation_event_ack";
pub const DELEGATION_SYNC_REQUEST_TYPE: &str = "delegation_sync_request";
pub const DELEGATION_SYNC_BATCH_TYPE: &str = "delegation_sync_batch";
pub const DELEGATION_SYNC_DONE_TYPE: &str = "delegation_sync_done";
pub const DELEGATION_CANCEL_TYPE: &str = "delegation_cancel";
pub const DELEGATION_CANCEL_ACK_TYPE: &str = "delegation_cancel_ack";

/// Unified hard limits for S5 delegation (v0.6 R2-A; strict reject, never truncate/trim).
pub const MAX_DELEGATION_RESULT_SUMMARY_BYTES: usize = 16_384;
pub const MAX_DELEGATION_RESULT_FRAME_BYTES: usize = 32_768;
pub const MAX_DELEGATION_LIST_TARGETS: usize = 64;
pub const MAX_DELEGATION_HTTP_BODY_BYTES: usize = 81_920;
pub const MAX_DELEGATION_TASK_TEXT_BYTES: usize = 6_000;
pub const MAX_QUEUED_SUPPLEMENT_TEXT_BYTES: usize = 6_000;
pub const MAX_DELEGATION_PROGRESS_SUMMARY_BYTES: usize = 2_048;
pub const MAX_DELEGATION_EVENT_PAYLOAD_BYTES: usize = 16_896;
pub const MAX_DELEGATION_DIRECTORY_BYTES: usize = 4_096;
pub const MAX_DELEGATION_REFERENCES: usize = 8;
pub const MAX_DELEGATION_REFERENCE_JSON_BYTES: usize = 8_192;
pub const MAX_DELEGATION_REFERENCES_JSON_BYTES: usize = 32_768;
pub const MIN_DELEGATION_ID_CHARS: usize = 16;
pub const MAX_DELEGATION_ID_CHARS: usize = 64;
pub const MIN_CHILD_REQUEST_ID_CHARS: usize = 16;
pub const MAX_CHILD_REQUEST_ID_CHARS: usize = 128;
pub const MIN_REQUEST_KEY_CHARS: usize = 1;
pub const MAX_REQUEST_KEY_CHARS: usize = 200;
pub const MAX_DELEGATION_EVENT_ID_CHARS: usize = 160;
pub const MAX_PRINCIPAL_ID_CHARS: usize = 128;
pub const MAX_MODEL_LABEL_CHARS: usize = 256;
pub const MAX_VARIANT_CHARS: usize = 128;
pub const MAX_SHORT_IDENTIFIER_CHARS: usize = 64;
pub const MAX_DELEGATION_DEVICE_NAME_CHARS: usize = 128;
pub const MAX_DELEGATION_DEPTH: i64 = 3;
pub const MAX_ACTIVE_CHILDREN_PER_PARENT: usize = 4;
pub const MAX_TOTAL_DELEGATIONS_PER_PARENT: usize = 16;
pub const MAX_QUEUED_SUPPLEMENTS_PER_DELEGATION: usize = 16;
pub const MAX_DELEGATION_EVENTS_PER_DELEGATION: usize = 512;
pub const MAX_DELEGATION_SYNC_CURSORS: usize = 512;
pub const MAX_DELEGATION_SYNC_BATCH_EVENTS: usize = 128;
pub const DEFAULT_SYNC_WAIT_TIMEOUT_SECS: u64 = 30;
pub const MAX_SYNC_WAIT_TIMEOUT_SECS: u64 = 60;
pub const DELEGATION_EVENTS_DEFAULT_LIMIT: usize = 50;
pub const DELEGATION_EVENTS_MAX_LIMIT: usize = 200;

/// Returns true when `frame_type` is one of the 11 recognized delegation WSS frame types.
pub fn is_delegation_frame_type(frame_type: &str) -> bool {
    matches!(
        frame_type,
        DELEGATION_CALL_TYPE
            | DELEGATION_RESULT_TYPE
            | DELEGATION_SUBMIT_TYPE
            | DELEGATION_SUBMIT_ACK_TYPE
            | DELEGATION_EVENT_TYPE
            | DELEGATION_EVENT_ACK_TYPE
            | DELEGATION_SYNC_REQUEST_TYPE
            | DELEGATION_SYNC_BATCH_TYPE
            | DELEGATION_SYNC_DONE_TYPE
            | DELEGATION_CANCEL_TYPE
            | DELEGATION_CANCEL_ACK_TYPE
    )
}

/// Unified caller/controller principal kind (S5 permanently excludes external CLI / `cli_user`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationPrincipalKind {
    ParentSession,
    HttpBrowser,
    HttpToken,
}

impl DelegationPrincipalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ParentSession => "parent_session",
            Self::HttpBrowser => "http_browser",
            Self::HttpToken => "http_token",
        }
    }

    pub fn from_db_str(value: &str) -> Option<Self> {
        match value {
            "parent_session" => Some(Self::ParentSession),
            "http_browser" => Some(Self::HttpBrowser),
            "http_token" => Some(Self::HttpToken),
            _ => None,
        }
    }
}

/// Unified cancel scope shared by `cancel_operations.scope` and `delegation_cancel.scope`.
/// Wire `delegation_cancel` forbids `CurrentTurn` (which reuses ADR-0018 `chat_stop`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationCancelScope {
    CurrentTurn,
    Child,
    Tree,
}

impl DelegationCancelScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CurrentTurn => "current_turn",
            Self::Child => "child",
            Self::Tree => "tree",
        }
    }
}

/// Eight-state delegation lifecycle enum. Only terminal states are irreversible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationState {
    Submitting,
    Running,
    Waiting,
    Uncertain,
    Succeeded,
    Failed,
    Cancelled,
    Incomplete,
}

impl DelegationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submitting => "submitting",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Uncertain => "uncertain",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Incomplete => "incomplete",
        }
    }

    pub fn from_db_str(value: &str) -> Option<Self> {
        match value {
            "submitting" => Some(Self::Submitting),
            "running" => Some(Self::Running),
            "waiting" => Some(Self::Waiting),
            "uncertain" => Some(Self::Uncertain),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "incomplete" => Some(Self::Incomplete),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Incomplete
        )
    }
}

/// Six-state parent result projection delivery dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationResultDeliveryState {
    None,
    Pending,
    Delivering,
    Delivered,
    Uncertain,
    Failed,
}

impl DelegationResultDeliveryState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pending => "pending",
            Self::Delivering => "delivering",
            Self::Delivered => "delivered",
            Self::Uncertain => "uncertain",
            Self::Failed => "failed",
        }
    }

    pub fn from_db_str(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "pending" => Some(Self::Pending),
            "delivering" => Some(Self::Delivering),
            "delivered" => Some(Self::Delivered),
            "uncertain" => Some(Self::Uncertain),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationCallAction {
    ListTargets,
    DelegateTask,
    GetDelegation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationTargetStatus {
    Online,
    Offline,
    Unavailable,
}

impl DelegationTargetStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationDaemonStatus {
    Running,
    Waiting,
}

impl DelegationDaemonStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationTerminalState {
    Succeeded,
    Failed,
    Cancelled,
    Incomplete,
}

impl DelegationTerminalState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Incomplete => "incomplete",
        }
    }

    pub fn to_delegation_state(self) -> DelegationState {
        match self {
            Self::Succeeded => DelegationState::Succeeded,
            Self::Failed => DelegationState::Failed,
            Self::Cancelled => DelegationState::Cancelled,
            Self::Incomplete => DelegationState::Incomplete,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationSyncState {
    Synced,
    NeedsVerification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationVerificationReason {
    DaemonRestarted,
    BufferTruncated,
    HistoryIncomplete,
    SessionMappingMissing,
    SessionBindingChanged,
    SnapshotUnavailable,
}

impl DelegationVerificationReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DaemonRestarted => "daemon_restarted",
            Self::BufferTruncated => "buffer_truncated",
            Self::HistoryIncomplete => "history_incomplete",
            Self::SessionMappingMissing => "session_mapping_missing",
            Self::SessionBindingChanged => "session_binding_changed",
            Self::SnapshotUnavailable => "snapshot_unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationAuthoritativeState {
    Running,
    Waiting,
    Succeeded,
    Failed,
    Cancelled,
    Incomplete,
}

impl DelegationAuthoritativeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Incomplete => "incomplete",
        }
    }

    pub fn to_delegation_state(self) -> DelegationState {
        match self {
            Self::Running => DelegationState::Running,
            Self::Waiting => DelegationState::Waiting,
            Self::Succeeded => DelegationState::Succeeded,
            Self::Failed => DelegationState::Failed,
            Self::Cancelled => DelegationState::Cancelled,
            Self::Incomplete => DelegationState::Incomplete,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationCancelAckOutcome {
    Cancelled,
    Cancelling,
    AlreadyTerminal,
    NotFound,
    Rejected,
}

impl DelegationCancelAckOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Cancelling => "cancelling",
            Self::AlreadyTerminal => "already_terminal",
            Self::NotFound => "not_found",
            Self::Rejected => "rejected",
        }
    }
}

/// Whitelist of stable delegation protocol error codes (v0.6 §5.4).
pub fn is_valid_delegation_error_code(code: &str) -> bool {
    matches!(
        code,
        "unauthenticated"
            | "bearer_cookie_conflict"
            | "cross_origin"
            | "invalid_csrf"
            | "forbidden"
            | "not_found"
            | "invalid_idempotency_key"
            | "invalid_request"
            | "invalid_delegation"
            | "invalid_cursor"
            | "invalid_limit"
            | "invalid_query"
            | "cursor_expired"
            | "binding_mismatch"
            | "environment_mismatch"
            | "execution_account_mismatch"
            | "environment_offline"
            | "environment_revoked"
            | "target_unavailable"
            | "request_conflict"
            | "query_failed"
            | "capability_unsupported"
            | "idempotency_conflict"
            | "request_key_conflict"
            | "generation_mismatch"
            | "stale_controller_epoch"
            | "epoch_fenced"
            | "delegation_uncertain"
            | "limit_exceeded"
            | "frame_too_large"
            | "invalid_state_transition"
            | "already_terminal"
            | "cancel_unconfirmed"
            | "internal_error"
    )
}

/// R3 strict WSS wire wrapper for `FileSessionBinding` (`deny_unknown_fields`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationFileSessionBindingWire {
    pub account: String,
    pub session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub system_account: String,
    pub connection_generation: u64,
    pub root: String,
}

/// R3 strict WSS wire wrapper for `ChatReference` (`deny_unknown_fields`).
/// Optional fields serialize as `null` when absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationChatReferenceWire {
    pub kind: ReferenceKind,
    pub path: String,
    pub digest: String,
    pub binding: DelegationFileSessionBindingWire,
    pub diff_scope: Option<GitDiffScope>,
    pub baseline: Option<String>,
}

impl From<DelegationFileSessionBindingWire> for FileSessionBinding {
    fn from(value: DelegationFileSessionBindingWire) -> Self {
        Self {
            account: value.account,
            session_id: value.session_id,
            environment_id: value.environment_id,
            instance_id: value.instance_id,
            system_account: value.system_account,
            connection_generation: value.connection_generation,
            root: value.root,
        }
    }
}

impl From<FileSessionBinding> for DelegationFileSessionBindingWire {
    fn from(value: FileSessionBinding) -> Self {
        Self {
            account: value.account,
            session_id: value.session_id,
            environment_id: value.environment_id,
            instance_id: value.instance_id,
            system_account: value.system_account,
            connection_generation: value.connection_generation,
            root: value.root,
        }
    }
}

impl From<DelegationChatReferenceWire> for ChatReference {
    fn from(value: DelegationChatReferenceWire) -> Self {
        Self {
            kind: value.kind,
            path: value.path,
            digest: value.digest,
            binding: value.binding.into(),
            diff_scope: value.diff_scope,
            baseline: value.baseline,
        }
    }
}

impl From<ChatReference> for DelegationChatReferenceWire {
    fn from(value: ChatReference) -> Self {
        Self {
            kind: value.kind,
            path: value.path,
            digest: value.digest,
            binding: value.binding.into(),
            diff_scope: value.diff_scope,
            baseline: value.baseline,
        }
    }
}

/// R2-A / R3 outer delegation reference validator and canonicalizer.
/// Maps count/per-item/total size breaches to `limit_exceeded`, structural
/// errors to `invalid_request`, duplicate logical targets `(kind, path, diff_scope)`
/// to `request_conflict`, and delegates final persistence normalization to `#94`
/// `canonical_chat_references`.
pub fn canonical_delegation_references(
    references: &[ChatReference],
) -> Result<(Vec<ChatReference>, String), &'static str> {
    if references.len() > MAX_DELEGATION_REFERENCES {
        return Err("limit_exceeded");
    }
    let mut seen = HashSet::new();
    for reference in references {
        validate_chat_reference(reference).map_err(|_| "invalid_request")?;
        let logical = (
            reference.kind.as_str(),
            reference.path.as_str(),
            reference.diff_scope.map(GitDiffScope::as_str),
        );
        if !seen.insert(logical) {
            return Err("request_conflict");
        }
        let item_bytes = serde_json::to_vec(reference).map_err(|_| "invalid_request")?;
        if item_bytes.len() > MAX_DELEGATION_REFERENCE_JSON_BYTES {
            return Err("limit_exceeded");
        }
    }
    let mut sorted = references.to_vec();
    sorted.sort_by(crate::compare_chat_references);
    let total_json = serde_json::to_string(&sorted).map_err(|_| "invalid_request")?;
    if total_json.len() > MAX_DELEGATION_REFERENCES_JSON_BYTES {
        return Err("limit_exceeded");
    }
    let (canonical, json) = canonical_chat_references(references)?;
    debug_assert_eq!(json, total_json);
    Ok((canonical, json))
}

/// R1 generation-free reference binding projection for delegation canonical fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CanonicalDelegationReferenceBinding<'a> {
    pub account: &'a str,
    pub session_id: &'a str,
    pub environment_id: &'a str,
    pub instance_id: &'a str,
    pub system_account: &'a str,
    pub root: &'a str,
}

/// R1 generation-free reference projection for delegation canonical fingerprint.
/// Fixed 11 logical fields; `None` always serializes as `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CanonicalDelegationReference<'a> {
    pub kind: ReferenceKind,
    pub path: &'a str,
    pub digest: &'a str,
    pub binding: CanonicalDelegationReferenceBinding<'a>,
    pub diff_scope: Option<GitDiffScope>,
    pub baseline: Option<&'a str>,
}

impl<'a> From<&'a ChatReference> for CanonicalDelegationReference<'a> {
    fn from(reference: &'a ChatReference) -> Self {
        Self {
            kind: reference.kind,
            path: reference.path.as_str(),
            digest: reference.digest.as_str(),
            binding: CanonicalDelegationReferenceBinding {
                account: reference.binding.account.as_str(),
                session_id: reference.binding.session_id.as_str(),
                environment_id: reference.binding.environment_id.as_str(),
                instance_id: reference.binding.instance_id.as_str(),
                system_account: reference.binding.system_account.as_str(),
                root: reference.binding.root.as_str(),
            },
            diff_scope: reference.diff_scope,
            baseline: reference.baseline.as_deref(),
        }
    }
}

/// R1 strict 11-tuple UTF-8 byte-order comparator (generation-free).
/// Must never reuse `#94` `compare_chat_references` for fingerprint ordering.
pub fn compare_canonical_delegation_references(
    a: &CanonicalDelegationReference<'_>,
    b: &CanonicalDelegationReference<'_>,
) -> Ordering {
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
                .unwrap_or("")
                .as_bytes()
                .cmp(b.baseline.unwrap_or("").as_bytes())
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
        .then_with(|| a.binding.root.as_bytes().cmp(b.binding.root.as_bytes()))
}

/// Fixed 11-field canonical JSON payload for delegation fingerprint (v0.6 §5.1 C).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CanonicalDelegationFingerprintInput<'a> {
    pub parent_session_id: &'a str,
    pub target_environment_id: &'a str,
    pub target_instance_id: &'a str,
    pub target_system_account: &'a str,
    pub target_directory: &'a str,
    pub target_canonical_directory: &'a str,
    pub target_provider_id: &'a str,
    pub target_model_id: &'a str,
    pub target_variant: &'a str,
    pub task_text: &'a str,
    pub references: Vec<CanonicalDelegationReference<'a>>,
}

/// Parameters required to compute a generation-free delegation canonical fingerprint.
#[derive(Debug, Clone, Copy)]
pub struct DelegationFingerprintParams<'a> {
    pub parent_session_id: &'a str,
    pub target_environment_id: &'a str,
    pub target_instance_id: &'a str,
    pub target_system_account: &'a str,
    pub target_directory: &'a str,
    pub target_canonical_directory: &'a str,
    pub target_provider_id: &'a str,
    pub target_model_id: &'a str,
    pub target_variant: &'a str,
    pub task_text: &'a str,
    pub references: &'a [ChatReference],
}

/// Produce the compact canonical UTF-8 JSON bytes used for delegation fingerprinting.
pub fn canonical_delegation_fingerprint_json(
    params: DelegationFingerprintParams<'_>,
) -> Result<Vec<u8>, &'static str> {
    let mut projected: Vec<CanonicalDelegationReference<'_>> = params
        .references
        .iter()
        .map(CanonicalDelegationReference::from)
        .collect();
    projected.sort_by(compare_canonical_delegation_references);
    let input = CanonicalDelegationFingerprintInput {
        parent_session_id: params.parent_session_id,
        target_environment_id: params.target_environment_id,
        target_instance_id: params.target_instance_id,
        target_system_account: params.target_system_account,
        target_directory: params.target_directory,
        target_canonical_directory: params.target_canonical_directory,
        target_provider_id: params.target_provider_id,
        target_model_id: params.target_model_id,
        target_variant: params.target_variant,
        task_text: params.task_text,
        references: projected,
    };
    serde_json::to_vec(&input).map_err(|_| "invalid_request")
}

/// Compute the 64-character lowercase SHA-256 hex canonical fingerprint (R1).
pub fn compute_delegation_fingerprint(
    params: DelegationFingerprintParams<'_>,
) -> Result<String, &'static str> {
    let bytes = canonical_delegation_fingerprint_json(params)?;
    Ok(sha256_hex(&bytes))
}

/// Pure-Rust FIPS 180-4 SHA-256 hex encoder so `clowder-protocol` computes the
/// authoritative delegation fingerprint without adding crate dependencies.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for word in h {
        for byte in word.to_be_bytes() {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Nested DTO 1: request input `target` (`deny_unknown_fields`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationTargetSpec {
    pub environment_id: String,
    pub instance_id: String,
    pub system_account: String,
    pub directory: String,
    pub provider_id: String,
    pub model_id: String,
    pub variant: String,
}

/// Nested DTO 2: authoritative immutable 8-field target snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationTargetSnapshot {
    pub environment_id: String,
    pub instance_id: String,
    pub system_account: String,
    pub directory: String,
    pub canonical_directory: String,
    pub provider_id: String,
    pub model_id: String,
    pub variant: String,
}

/// Nested DTO 3: target list entry in `delegation_result.targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationTargetSummary {
    pub environment_id: String,
    pub device_name: String,
    pub system_account: String,
    pub instance_id: String,
    pub tool: String,
    pub status: DelegationTargetStatus,
    pub supports_delegation: bool,
}

/// Nested DTO 4: bounded redacted result summary (`<= 16,384 B`, strict reject).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationResultSummary {
    pub text: String,
    pub truncated: bool,
    #[serde(default)]
    pub error_code: Option<String>,
}

/// Nested DTO 6: Daemon-side delegation event payload (only 4 Daemon variants).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DelegationEventData {
    Status {
        state: DelegationDaemonStatus,
    },
    Progress {
        summary: String,
    },
    ResultSummary {
        summary: DelegationResultSummary,
    },
    Terminal {
        state: DelegationTerminalState,
        #[serde(default)]
        error_code: Option<String>,
        #[serde(default)]
        summary: Option<DelegationResultSummary>,
    },
}

impl DelegationEventData {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Status { .. } => "status",
            Self::Progress { .. } => "progress",
            Self::ResultSummary { .. } => "result_summary",
            Self::Terminal { .. } => "terminal",
        }
    }
}

/// Nested DTO 7: `delegation_sync_request.delegations` cursor element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationSyncCursor {
    pub delegation_id: String,
    pub child_request_id: String,
    pub child_session_id: String,
    pub child_confirmed: bool,
    pub last_daemon_seq: u64,
    pub state: DelegationState,
    pub needs_verification: bool,
}

/// Nested DTO 8: `delegation_sync_batch.events` element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationSyncEvent {
    pub delegation_id: String,
    pub child_request_id: String,
    pub child_session_id: String,
    pub event_id: String,
    pub daemon_seq: u64,
    pub event: DelegationEventData,
}

/// Nested DTO 9: `delegation_sync_done.delegations` element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationSyncStatus {
    pub delegation_id: String,
    pub sync_state: DelegationSyncState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<DelegationVerificationReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoritative_state: Option<DelegationAuthoritativeState>,
    pub child_confirmed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_delegation: bool,
}

/// Frame 1/11: Parent Daemon -> Server `delegation_call`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationCall {
    #[serde(rename = "type")]
    pub message_type: String,
    pub call_id: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub parent_session_id: String,
    pub expected_system_account: String,
    pub action: DelegationCallAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<DelegationTargetSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<DelegationChatReferenceWire>>,
}

/// Frame 2/11: Server -> Parent Daemon `delegation_result`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationResult {
    #[serde(rename = "type")]
    pub message_type: String,
    pub call_id: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub parent_session_id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<DelegationState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_delivery_state: Option<DelegationResultDeliveryState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<DelegationResultSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<DelegationTargetSummary>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Frame 3/11: Server -> Target Daemon `delegation_submit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationSubmit {
    #[serde(rename = "type")]
    pub message_type: String,
    pub delegation_id: String,
    pub child_request_id: String,
    pub child_session_id: String,
    pub parent_session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub directory: String,
    pub expected_system_account: String,
    pub connection_generation: u64,
    pub allow_create_session: bool,
    pub provider_id: String,
    pub model_id: String,
    pub variant: String,
    pub task_text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<DelegationChatReferenceWire>,
}

/// Frame 4/11: Target Daemon -> Server `delegation_submit_ack`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationSubmitAck {
    #[serde(rename = "type")]
    pub message_type: String,
    pub delegation_id: String,
    pub child_request_id: String,
    pub child_session_id: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub interactions: Vec<String>,
    #[serde(default)]
    pub supports_interrupt: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_delegation: bool,
}

/// Frame 5/11: Target Daemon -> Server `delegation_event`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationEventFrame {
    #[serde(rename = "type")]
    pub message_type: String,
    pub delegation_id: String,
    pub child_request_id: String,
    pub child_session_id: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub event_id: String,
    pub daemon_seq: u64,
    pub event: DelegationEventData,
}

/// Frame 6/11: Server -> Target Daemon `delegation_event_ack`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationEventAck {
    #[serde(rename = "type")]
    pub message_type: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub delegation_id: String,
    pub child_request_id: String,
    pub child_session_id: String,
    pub event_id: String,
    pub through_daemon_seq: u64,
}

/// Frame 7/11: Server -> Target Daemon `delegation_sync_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationSyncRequest {
    #[serde(rename = "type")]
    pub message_type: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub expected_system_account: String,
    pub sync_round_id: String,
    pub chunk_index: u32,
    pub chunk_count: u32,
    pub final_chunk: bool,
    pub delegations: Vec<DelegationSyncCursor>,
}

/// Frame 8/11: Target Daemon -> Server `delegation_sync_batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationSyncBatch {
    #[serde(rename = "type")]
    pub message_type: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub expected_system_account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_delegation_id: Option<String>,
    pub events: Vec<DelegationSyncEvent>,
}

/// Frame 9/11: Target Daemon -> Server `delegation_sync_done`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationSyncDone {
    #[serde(rename = "type")]
    pub message_type: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub expected_system_account: String,
    pub delegations: Vec<DelegationSyncStatus>,
}

/// Frame 10/11: Server -> Target Daemon `delegation_cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationCancel {
    #[serde(rename = "type")]
    pub message_type: String,
    pub cancel_id: String,
    pub delegation_id: String,
    pub child_request_id: String,
    pub child_session_id: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub expected_system_account: String,
    pub scope: DelegationCancelScope,
}

/// Frame 11/11: Target Daemon -> Server `delegation_cancel_ack`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationCancelAck {
    #[serde(rename = "type")]
    pub message_type: String,
    pub cancel_id: String,
    pub delegation_id: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub ok: bool,
    pub outcome: DelegationCancelAckOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn is_valid_delegation_id(value: &str) -> bool {
    let len = value.len();
    (MIN_DELEGATION_ID_CHARS..=MAX_DELEGATION_ID_CHARS).contains(&len)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn is_valid_environment_id(value: &str) -> bool {
    let len = value.len();
    (1..=MAX_SHORT_IDENTIFIER_CHARS).contains(&len)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn is_valid_system_account(value: &str) -> bool {
    let count = value.chars().count();
    (1..=MAX_SHORT_IDENTIFIER_CHARS).contains(&count)
        && value.trim() == value
        && !value.chars().any(|ch| ch == '\0' || ch.is_control())
}

pub fn is_valid_request_key(value: &str) -> bool {
    let count = value.chars().count();
    (MIN_REQUEST_KEY_CHARS..=MAX_REQUEST_KEY_CHARS).contains(&count)
        && value.trim() == value
        && !value.chars().any(|ch| ch == '\0' || ch.is_control())
}

pub fn is_valid_delegation_directory(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_DELEGATION_DIRECTORY_BYTES
        && !value.chars().any(|ch| ch == '\0' || ch.is_control())
}

pub fn is_valid_delegation_task_text(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_DELEGATION_TASK_TEXT_BYTES
        && !value.contains('\0')
}

pub fn is_valid_delegation_label(value: &str, max_chars: usize) -> bool {
    let count = value.chars().count();
    (1..=max_chars).contains(&count)
        && value.trim() == value
        && !value.chars().any(|ch| ch == '\0' || ch.is_control())
}

pub fn is_valid_delegation_variant(value: &str) -> bool {
    value.chars().count() <= MAX_VARIANT_CHARS
        && !value.chars().any(|ch| ch == '\0' || ch.is_control())
}

pub fn is_valid_delegation_event_identity(
    child_request_id: &str,
    event_id: &str,
    daemon_seq: u64,
) -> bool {
    if !is_valid_chat_request_id(child_request_id)
        || daemon_seq == 0
        || daemon_seq > i64::MAX as u64
        || event_id.len() > MAX_DELEGATION_EVENT_ID_CHARS
    {
        return false;
    }
    event_id == format!("{child_request_id}:{daemon_seq}")
}

pub fn validate_delegation_target_spec(spec: &DelegationTargetSpec) -> Result<(), &'static str> {
    if !is_valid_environment_id(&spec.environment_id)
        || !is_valid_instance_id(&spec.instance_id)
        || !is_valid_system_account(&spec.system_account)
        || !is_valid_delegation_label(&spec.provider_id, MAX_MODEL_LABEL_CHARS)
        || !is_valid_delegation_label(&spec.model_id, MAX_MODEL_LABEL_CHARS)
        || !is_valid_delegation_variant(&spec.variant)
    {
        return Err("invalid_request");
    }
    if spec.directory.len() > MAX_DELEGATION_DIRECTORY_BYTES {
        return Err("limit_exceeded");
    }
    if !is_valid_delegation_directory(&spec.directory) {
        return Err("invalid_request");
    }
    Ok(())
}

pub fn validate_delegation_result_summary(
    summary: &DelegationResultSummary,
) -> Result<(), &'static str> {
    if summary.text.contains('\0') {
        return Err("invalid_request");
    }
    if let Some(code) = summary.error_code.as_deref()
        && !is_valid_delegation_error_code(code)
    {
        return Err("invalid_request");
    }
    let bytes = serde_json::to_vec(summary).map_err(|_| "invalid_request")?;
    if bytes.len() > MAX_DELEGATION_RESULT_SUMMARY_BYTES {
        return Err("limit_exceeded");
    }
    Ok(())
}

pub fn validate_delegation_event_data(data: &DelegationEventData) -> Result<(), &'static str> {
    match data {
        DelegationEventData::Status { .. } => Ok(()),
        DelegationEventData::Progress { summary } => {
            if summary.len() > MAX_DELEGATION_PROGRESS_SUMMARY_BYTES {
                return Err("limit_exceeded");
            }
            if summary.trim().is_empty()
                || summary
                    .chars()
                    .any(|ch| ch == '\0' || (ch.is_control() && ch != '\n' && ch != '\t'))
            {
                return Err("invalid_request");
            }
            Ok(())
        }
        DelegationEventData::ResultSummary { summary } => {
            validate_delegation_result_summary(summary)
        }
        DelegationEventData::Terminal {
            state,
            error_code,
            summary,
        } => {
            if *state == DelegationTerminalState::Succeeded && error_code.is_some() {
                return Err("invalid_request");
            }
            if let Some(code) = error_code.as_deref()
                && !is_valid_delegation_error_code(code)
            {
                return Err("invalid_request");
            }
            if let Some(summary) = summary {
                if *state == DelegationTerminalState::Succeeded && summary.error_code.is_some() {
                    return Err("invalid_request");
                }
                validate_delegation_result_summary(summary)?;
            }
            Ok(())
        }
    }
}

pub fn validate_delegation_call(call: &DelegationCall) -> Result<(), &'static str> {
    if call.message_type != DELEGATION_CALL_TYPE
        || !is_valid_delegation_id(&call.call_id)
        || !is_valid_environment_id(&call.environment_id)
        || call.connection_generation == 0
        || !is_valid_delegation_id(&call.parent_session_id)
        || !is_valid_system_account(&call.expected_system_account)
    {
        return Err("invalid_request");
    }
    if call
        .wait_timeout_secs
        .is_some_and(|secs| secs > MAX_SYNC_WAIT_TIMEOUT_SECS)
    {
        return Err("invalid_request");
    }
    match call.action {
        DelegationCallAction::ListTargets => {
            if call.request_key.is_some()
                || call.delegation_id.is_some()
                || call.target.is_some()
                || call.task_text.is_some()
                || call.references.is_some()
            {
                return Err("invalid_request");
            }
        }
        DelegationCallAction::DelegateTask => {
            if call.delegation_id.is_some() {
                return Err("invalid_request");
            }
            let Some(request_key) = call.request_key.as_deref() else {
                return Err("invalid_request");
            };
            if !is_valid_request_key(request_key) {
                return Err("invalid_request");
            }
            let Some(target) = call.target.as_ref() else {
                return Err("invalid_request");
            };
            validate_delegation_target_spec(target)?;
            let Some(task_text) = call.task_text.as_deref() else {
                return Err("invalid_request");
            };
            if task_text.len() > MAX_DELEGATION_TASK_TEXT_BYTES {
                return Err("limit_exceeded");
            }
            if !is_valid_delegation_task_text(task_text) {
                return Err("invalid_request");
            }
            if let Some(refs) = call.references.as_ref() {
                let converted: Vec<ChatReference> =
                    refs.iter().cloned().map(ChatReference::from).collect();
                canonical_delegation_references(&converted)?;
            }
        }
        DelegationCallAction::GetDelegation => {
            if call.request_key.is_some()
                || call.target.is_some()
                || call.task_text.is_some()
                || call.references.is_some()
            {
                return Err("invalid_request");
            }
            let Some(delegation_id) = call.delegation_id.as_deref() else {
                return Err("invalid_request");
            };
            if !is_valid_delegation_id(delegation_id) {
                return Err("invalid_delegation");
            }
        }
    }
    let bytes = serde_json::to_vec(call).map_err(|_| "invalid_request")?;
    if bytes.len() > DAEMON_WS_MAX_MESSAGE_BYTES {
        return Err("frame_too_large");
    }
    Ok(())
}

/// Validate `delegation_result` including the 64-target and 32 KiB frame limits.
/// Strict reject: never trims targets or truncates summary.
pub fn validate_delegation_result(result: &DelegationResult) -> Result<(), &'static str> {
    if result.message_type != DELEGATION_RESULT_TYPE
        || !is_valid_delegation_id(&result.call_id)
        || !is_valid_environment_id(&result.environment_id)
        || result.connection_generation == 0
        || !is_valid_delegation_id(&result.parent_session_id)
    {
        return Err("invalid_request");
    }
    if result.ok {
        if result.error.is_some() {
            return Err("invalid_request");
        }
    } else if !result
        .error
        .as_deref()
        .is_some_and(is_valid_delegation_error_code)
    {
        return Err("invalid_request");
    }
    if let Some(id) = result.delegation_id.as_deref()
        && !is_valid_delegation_id(id)
    {
        return Err("invalid_delegation");
    }
    if let Some(next_action) = result.next_action.as_deref()
        && next_action != "get_delegation"
    {
        return Err("invalid_request");
    }
    if let Some(summary) = result.summary.as_ref() {
        validate_delegation_result_summary(summary)?;
    }
    if let Some(targets) = result.targets.as_ref() {
        if targets.len() > MAX_DELEGATION_LIST_TARGETS {
            return Err("limit_exceeded");
        }
        for target in targets {
            if !is_valid_environment_id(&target.environment_id)
                || !is_valid_delegation_label(&target.device_name, MAX_DELEGATION_DEVICE_NAME_CHARS)
                || !is_valid_system_account(&target.system_account)
                || !is_valid_instance_id(&target.instance_id)
                || !is_valid_delegation_label(&target.tool, MAX_SHORT_IDENTIFIER_CHARS)
            {
                return Err("invalid_request");
            }
        }
    }
    let bytes = serde_json::to_vec(result).map_err(|_| "invalid_request")?;
    if bytes.len() > MAX_DELEGATION_RESULT_FRAME_BYTES {
        return Err("frame_too_large");
    }
    Ok(())
}

/// Build a compact error `delegation_result` frame when a full result breaches
/// `MAX_DELEGATION_LIST_TARGETS` (`limit_exceeded`) or `MAX_DELEGATION_RESULT_FRAME_BYTES`
/// (`frame_too_large`).
pub fn compact_delegation_result_error(
    call_id: impl Into<String>,
    environment_id: impl Into<String>,
    connection_generation: u64,
    parent_session_id: impl Into<String>,
    error: &'static str,
) -> DelegationResult {
    DelegationResult {
        message_type: DELEGATION_RESULT_TYPE.to_owned(),
        call_id: call_id.into(),
        environment_id: environment_id.into(),
        connection_generation,
        parent_session_id: parent_session_id.into(),
        ok: false,
        delegation_id: None,
        state: None,
        result_delivery_state: None,
        summary: None,
        targets: None,
        next_action: None,
        error: Some(error.to_owned()),
    }
}

pub fn validate_delegation_submit(submit: &DelegationSubmit) -> Result<(), &'static str> {
    if submit.message_type != DELEGATION_SUBMIT_TYPE
        || !is_valid_delegation_id(&submit.delegation_id)
        || !is_valid_chat_request_id(&submit.child_request_id)
        || !is_valid_delegation_id(&submit.child_session_id)
        || !is_valid_delegation_id(&submit.parent_session_id)
        || !is_valid_environment_id(&submit.environment_id)
        || !is_valid_instance_id(&submit.instance_id)
        || !is_valid_system_account(&submit.expected_system_account)
        || submit.connection_generation == 0
        || !is_valid_delegation_label(&submit.provider_id, MAX_MODEL_LABEL_CHARS)
        || !is_valid_delegation_label(&submit.model_id, MAX_MODEL_LABEL_CHARS)
        || !is_valid_delegation_variant(&submit.variant)
    {
        return Err("invalid_request");
    }
    if submit.directory.len() > MAX_DELEGATION_DIRECTORY_BYTES {
        return Err("limit_exceeded");
    }
    if !is_valid_delegation_directory(&submit.directory) {
        return Err("invalid_request");
    }
    if submit.task_text.len() > MAX_DELEGATION_TASK_TEXT_BYTES {
        return Err("limit_exceeded");
    }
    if !is_valid_delegation_task_text(&submit.task_text) {
        return Err("invalid_request");
    }
    if !submit.references.is_empty() {
        let converted: Vec<ChatReference> = submit
            .references
            .iter()
            .cloned()
            .map(ChatReference::from)
            .collect();
        canonical_delegation_references(&converted)?;
    }
    let bytes = serde_json::to_vec(submit).map_err(|_| "invalid_request")?;
    if bytes.len() > DAEMON_WS_MAX_MESSAGE_BYTES {
        return Err("frame_too_large");
    }
    Ok(())
}

pub fn validate_delegation_submit_ack(ack: &DelegationSubmitAck) -> bool {
    if ack.message_type != DELEGATION_SUBMIT_ACK_TYPE
        || !is_valid_delegation_id(&ack.delegation_id)
        || !is_valid_chat_request_id(&ack.child_request_id)
        || !is_valid_delegation_id(&ack.child_session_id)
        || !is_valid_environment_id(&ack.environment_id)
        || ack.connection_generation == 0
    {
        return false;
    }
    if ack.ok {
        if ack.error.is_some() {
            return false;
        }
    } else if !ack
        .error
        .as_deref()
        .is_some_and(is_valid_delegation_error_code)
    {
        return false;
    }
    let mut seen = HashSet::new();
    for kind in &ack.interactions {
        if !matches!(kind.as_str(), "permission" | "question") || !seen.insert(kind.as_str()) {
            return false;
        }
    }
    true
}

pub fn validate_delegation_event_frame(frame: &DelegationEventFrame) -> Result<(), &'static str> {
    if frame.message_type != DELEGATION_EVENT_TYPE
        || !is_valid_delegation_id(&frame.delegation_id)
        || !is_valid_chat_request_id(&frame.child_request_id)
        || !is_valid_delegation_id(&frame.child_session_id)
        || !is_valid_environment_id(&frame.environment_id)
        || frame.connection_generation == 0
        || !is_valid_delegation_event_identity(
            &frame.child_request_id,
            &frame.event_id,
            frame.daemon_seq,
        )
    {
        return Err("invalid_request");
    }
    validate_delegation_event_data(&frame.event)?;
    let payload_bytes = serde_json::to_vec(&frame.event).map_err(|_| "invalid_request")?;
    if payload_bytes.len() > MAX_DELEGATION_EVENT_PAYLOAD_BYTES {
        return Err("limit_exceeded");
    }
    let bytes = serde_json::to_vec(frame).map_err(|_| "invalid_request")?;
    if bytes.len() > DAEMON_WS_MAX_MESSAGE_BYTES {
        return Err("frame_too_large");
    }
    Ok(())
}

pub fn validate_delegation_event_ack(ack: &DelegationEventAck) -> bool {
    ack.message_type == DELEGATION_EVENT_ACK_TYPE
        && is_valid_environment_id(&ack.environment_id)
        && ack.connection_generation > 0
        && is_valid_delegation_id(&ack.delegation_id)
        && is_valid_chat_request_id(&ack.child_request_id)
        && is_valid_delegation_id(&ack.child_session_id)
        && is_valid_delegation_event_identity(
            &ack.child_request_id,
            &ack.event_id,
            ack.through_daemon_seq,
        )
}

pub fn validate_delegation_sync_request(req: &DelegationSyncRequest) -> bool {
    if req.message_type != DELEGATION_SYNC_REQUEST_TYPE
        || !is_valid_environment_id(&req.environment_id)
        || req.connection_generation == 0
        || !is_valid_system_account(&req.expected_system_account)
        || !is_valid_delegation_id(&req.sync_round_id)
        || req.chunk_count == 0
        || req.chunk_index >= req.chunk_count
        || req.final_chunk != (req.chunk_index + 1 == req.chunk_count)
        || req.delegations.len() > MAX_DELEGATION_SYNC_CURSORS
    {
        return false;
    }
    let mut seen = HashSet::new();
    for cursor in &req.delegations {
        if !is_valid_delegation_id(&cursor.delegation_id)
            || !seen.insert(cursor.delegation_id.as_str())
            || !is_valid_chat_request_id(&cursor.child_request_id)
            || !is_valid_delegation_id(&cursor.child_session_id)
            || cursor.last_daemon_seq > i64::MAX as u64
        {
            return false;
        }
    }
    serde_json::to_vec(req).is_ok_and(|bytes| bytes.len() <= DAEMON_WS_MAX_MESSAGE_BYTES)
}

pub fn validate_delegation_sync_batch(batch: &DelegationSyncBatch) -> bool {
    if batch.message_type != DELEGATION_SYNC_BATCH_TYPE
        || !is_valid_environment_id(&batch.environment_id)
        || batch.connection_generation == 0
        || !is_valid_system_account(&batch.expected_system_account)
        || batch.events.is_empty()
        || batch.events.len() > MAX_DELEGATION_SYNC_BATCH_EVENTS
    {
        return false;
    }
    if let Some(verified) = batch.verified_delegation_id.as_deref()
        && !is_valid_delegation_id(verified)
    {
        return false;
    }
    let mut last_seq_by_delegation: HashMap<&str, u64> = HashMap::new();
    for item in &batch.events {
        if !is_valid_delegation_id(&item.delegation_id)
            || !is_valid_chat_request_id(&item.child_request_id)
            || !is_valid_delegation_id(&item.child_session_id)
            || !is_valid_delegation_event_identity(
                &item.child_request_id,
                &item.event_id,
                item.daemon_seq,
            )
            || validate_delegation_event_data(&item.event).is_err()
        {
            return false;
        }
        if let Some(verified) = batch.verified_delegation_id.as_deref()
            && item.delegation_id != verified
        {
            return false;
        }
        if let Some(prev) =
            last_seq_by_delegation.insert(item.delegation_id.as_str(), item.daemon_seq)
            && item.daemon_seq <= prev
        {
            return false;
        }
    }
    serde_json::to_vec(batch).is_ok_and(|bytes| bytes.len() <= DAEMON_WS_MAX_MESSAGE_BYTES)
}

pub fn validate_delegation_sync_done(done: &DelegationSyncDone) -> bool {
    if done.message_type != DELEGATION_SYNC_DONE_TYPE
        || !is_valid_environment_id(&done.environment_id)
        || done.connection_generation == 0
        || !is_valid_system_account(&done.expected_system_account)
        || done.delegations.len() > MAX_DELEGATION_SYNC_CURSORS
    {
        return false;
    }
    let mut seen = HashSet::new();
    for status in &done.delegations {
        if !is_valid_delegation_id(&status.delegation_id)
            || !seen.insert(status.delegation_id.as_str())
        {
            return false;
        }
        match status.sync_state {
            DelegationSyncState::Synced => {
                if status.reason.is_some() {
                    return false;
                }
            }
            DelegationSyncState::NeedsVerification => {
                if status.reason.is_none() || status.authoritative_state.is_some() {
                    return false;
                }
            }
        }
    }
    serde_json::to_vec(done).is_ok_and(|bytes| bytes.len() <= DAEMON_WS_MAX_MESSAGE_BYTES)
}

/// Wire `delegation_cancel` only permits `child | tree`; `current_turn` must
/// reuse ADR-0018 `chat_stop` and is rejected here (NB-06).
pub fn validate_delegation_cancel(cancel: &DelegationCancel) -> Result<(), &'static str> {
    if cancel.message_type != DELEGATION_CANCEL_TYPE
        || !is_valid_delegation_id(&cancel.cancel_id)
        || !is_valid_delegation_id(&cancel.delegation_id)
        || !is_valid_chat_request_id(&cancel.child_request_id)
        || !is_valid_delegation_id(&cancel.child_session_id)
        || !is_valid_environment_id(&cancel.environment_id)
        || cancel.connection_generation == 0
        || !is_valid_system_account(&cancel.expected_system_account)
        || cancel.scope == DelegationCancelScope::CurrentTurn
    {
        return Err("invalid_request");
    }
    Ok(())
}

pub fn validate_delegation_cancel_ack(ack: &DelegationCancelAck) -> bool {
    if ack.message_type != DELEGATION_CANCEL_ACK_TYPE
        || !is_valid_delegation_id(&ack.cancel_id)
        || !is_valid_delegation_id(&ack.delegation_id)
        || !is_valid_environment_id(&ack.environment_id)
        || ack.connection_generation == 0
    {
        return false;
    }
    if ack.ok {
        ack.error.is_none() && ack.outcome != DelegationCancelAckOutcome::Rejected
    } else {
        ack.outcome == DelegationCancelAckOutcome::Rejected
            && ack
                .error
                .as_deref()
                .is_some_and(is_valid_delegation_error_code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_ref_file(generation: u64) -> ChatReference {
        ChatReference {
            kind: ReferenceKind::File,
            path: "src/lib.rs".into(),
            digest: "a".repeat(64),
            binding: FileSessionBinding {
                account: "owner".into(),
                session_id: "ses_parent0123456789abcdef01".into(),
                environment_id: "env_parent0123456789".into(),
                instance_id: "opencode-parent".into(),
                system_account: "owneruser".into(),
                connection_generation: generation,
                root: "/workspace/parent".into(),
            },
            diff_scope: None,
            baseline: None,
        }
    }

    fn sample_ref_diff(generation: u64) -> ChatReference {
        ChatReference {
            kind: ReferenceKind::Diff,
            path: "src/lib.rs".into(),
            digest: "b".repeat(64),
            binding: FileSessionBinding {
                account: "owner".into(),
                session_id: "ses_parent0123456789abcdef01".into(),
                environment_id: "env_parent0123456789".into(),
                instance_id: "opencode-parent".into(),
                system_account: "owneruser".into(),
                connection_generation: generation,
                root: "/workspace/parent".into(),
            },
            diff_scope: Some(GitDiffScope::Staged),
            baseline: Some("head_to_index".into()),
        }
    }

    fn golden_params<'a>(refs: &'a [ChatReference]) -> DelegationFingerprintParams<'a> {
        DelegationFingerprintParams {
            parent_session_id: "ses_parent0123456789abcdef01",
            target_environment_id: "env_0123456789abcdef",
            target_instance_id: "opencode-work",
            target_system_account: "devuser",
            target_directory: "/workspace/repo",
            target_canonical_directory: "/workspace/repo",
            target_provider_id: "anthropic",
            target_model_id: "claude-sonnet",
            target_variant: "",
            task_text: "Inspect the failing test",
            references: refs,
        }
    }

    #[test]
    fn delegation_fingerprint_golden_vector_strips_generations_and_is_order_invariant() {
        const EXPECTED_SHA: &str =
            "1faf4613fb6ea79951a4ecde9cd081503f341bfa1e2de3dc35e5e507bbbfd406";

        // Deliberately pass [file, diff] in reverse canonical order with different generations.
        let refs_rev = vec![sample_ref_file(7), sample_ref_diff(19)];
        let json_bytes = canonical_delegation_fingerprint_json(golden_params(&refs_rev)).unwrap();
        let json_str = String::from_utf8(json_bytes).unwrap();
        assert!(!json_str.contains("connection_generation"));
        let sha = compute_delegation_fingerprint(golden_params(&refs_rev)).unwrap();
        assert_eq!(sha, EXPECTED_SHA);

        // Changing any reference generation keeps canonical array and SHA identical.
        let refs_gen_changed = vec![sample_ref_file(99), sample_ref_diff(1234)];
        assert_eq!(
            compute_delegation_fingerprint(golden_params(&refs_gen_changed)).unwrap(),
            EXPECTED_SHA
        );

        // Swapping input order and swapping generations yields identical SHA.
        let refs_swapped = vec![sample_ref_diff(7), sample_ref_file(19)];
        assert_eq!(
            compute_delegation_fingerprint(golden_params(&refs_swapped)).unwrap(),
            EXPECTED_SHA
        );

        // Mutating any scalar field (including target_system_account) changes SHA.
        let mut p = golden_params(&refs_rev);
        p.parent_session_id = "ses_parent0123456789abcdef02";
        assert_ne!(compute_delegation_fingerprint(p).unwrap(), EXPECTED_SHA);

        let mut p = golden_params(&refs_rev);
        p.target_environment_id = "env_0123456789abcde0";
        assert_ne!(compute_delegation_fingerprint(p).unwrap(), EXPECTED_SHA);

        let mut p = golden_params(&refs_rev);
        p.target_instance_id = "opencode-alt";
        assert_ne!(compute_delegation_fingerprint(p).unwrap(), EXPECTED_SHA);

        let mut p = golden_params(&refs_rev);
        p.target_system_account = "otheruser";
        assert_ne!(compute_delegation_fingerprint(p).unwrap(), EXPECTED_SHA);

        let mut p = golden_params(&refs_rev);
        p.target_directory = "/workspace/repo2";
        assert_ne!(compute_delegation_fingerprint(p).unwrap(), EXPECTED_SHA);

        let mut p = golden_params(&refs_rev);
        p.target_canonical_directory = "/workspace/repo2";
        assert_ne!(compute_delegation_fingerprint(p).unwrap(), EXPECTED_SHA);

        let mut p = golden_params(&refs_rev);
        p.target_provider_id = "openai";
        assert_ne!(compute_delegation_fingerprint(p).unwrap(), EXPECTED_SHA);

        let mut p = golden_params(&refs_rev);
        p.target_model_id = "claude-opus";
        assert_ne!(compute_delegation_fingerprint(p).unwrap(), EXPECTED_SHA);

        let mut p = golden_params(&refs_rev);
        p.target_variant = "high";
        assert_ne!(compute_delegation_fingerprint(p).unwrap(), EXPECTED_SHA);

        let mut p = golden_params(&refs_rev);
        p.task_text = "Inspect the other failing test";
        assert_ne!(compute_delegation_fingerprint(p).unwrap(), EXPECTED_SHA);

        // Mutating any of the 11 retained reference fields changes SHA.
        for mutate in [
            |r: &mut ChatReference| r.path = "src/other.rs".into(),
            |r: &mut ChatReference| r.digest = "c".repeat(64),
            |r: &mut ChatReference| r.binding.account = "owner2".into(),
            |r: &mut ChatReference| r.binding.session_id = "ses_parent0123456789abcdef99".into(),
            |r: &mut ChatReference| r.binding.environment_id = "env_parent0123456799".into(),
            |r: &mut ChatReference| r.binding.instance_id = "opencode-other".into(),
            |r: &mut ChatReference| r.binding.system_account = "owneruser2".into(),
            |r: &mut ChatReference| r.binding.root = "/workspace/other".into(),
        ] {
            let mut refs = refs_rev.clone();
            mutate(&mut refs[0]);
            assert_ne!(
                compute_delegation_fingerprint(golden_params(&refs)).unwrap(),
                EXPECTED_SHA
            );
        }

        // Mutating diff_scope / baseline / kind also changes SHA.
        let mut refs_diff_scope = refs_rev.clone();
        refs_diff_scope[1].diff_scope = Some(GitDiffScope::Unstaged);
        assert_ne!(
            compute_delegation_fingerprint(golden_params(&refs_diff_scope)).unwrap(),
            EXPECTED_SHA
        );
        let mut refs_baseline = refs_rev.clone();
        refs_baseline[1].baseline = Some("index_to_worktree".into());
        assert_ne!(
            compute_delegation_fingerprint(golden_params(&refs_baseline)).unwrap(),
            EXPECTED_SHA
        );
        let mut refs_kind = refs_rev.clone();
        refs_kind[1].kind = ReferenceKind::File;
        assert_ne!(
            compute_delegation_fingerprint(golden_params(&refs_kind)).unwrap(),
            EXPECTED_SHA
        );
    }

    #[test]
    fn delegation_protocol_all_11_frames_and_nested_dtos_roundtrip_and_bounds() {
        let target_spec = DelegationTargetSpec {
            environment_id: "env_0123456789abcdef".into(),
            instance_id: "opencode-work".into(),
            system_account: "devuser".into(),
            directory: "/workspace/repo".into(),
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet".into(),
            variant: "".into(),
        };
        let wire_ref: DelegationChatReferenceWire = sample_ref_file(4).into();

        // 1. delegation_call
        let call = DelegationCall {
            message_type: DELEGATION_CALL_TYPE.into(),
            call_id: "call_0123456789abcdef0123456".into(),
            environment_id: "env_parent0123456789".into(),
            connection_generation: 4,
            parent_session_id: "ses_parent0123456789abcdef01".into(),
            expected_system_account: "owneruser".into(),
            action: DelegationCallAction::DelegateTask,
            request_key: Some("biz-task-2026-001".into()),
            delegation_id: None,
            target: Some(target_spec),
            task_text: Some("Inspect failing test".into()),
            wait_timeout_secs: Some(30),
            references: Some(vec![wire_ref.clone()]),
        };
        validate_delegation_call(&call).unwrap();
        let rt: DelegationCall =
            serde_json::from_str(&serde_json::to_string(&call).unwrap()).unwrap();
        assert_eq!(rt, call);

        // 2. delegation_result
        let result = DelegationResult {
            message_type: DELEGATION_RESULT_TYPE.into(),
            call_id: call.call_id.clone(),
            environment_id: call.environment_id.clone(),
            connection_generation: 4,
            parent_session_id: call.parent_session_id.clone(),
            ok: true,
            delegation_id: Some("dlg_0123456789abcdef01234567".into()),
            state: Some(DelegationState::Succeeded),
            result_delivery_state: Some(DelegationResultDeliveryState::Delivered),
            summary: Some(DelegationResultSummary {
                text: "All tests pass".into(),
                truncated: false,
                error_code: None,
            }),
            targets: Some(vec![DelegationTargetSummary {
                environment_id: "env_0123456789abcdef".into(),
                device_name: "workstation".into(),
                system_account: "devuser".into(),
                instance_id: "opencode-work".into(),
                tool: "opencode".into(),
                status: DelegationTargetStatus::Online,
                supports_delegation: true,
            }]),
            next_action: None,
            error: None,
        };
        validate_delegation_result(&result).unwrap();
        let rt: DelegationResult =
            serde_json::from_str(&serde_json::to_string(&result).unwrap()).unwrap();
        assert_eq!(rt, result);

        // 3. delegation_submit
        let submit = DelegationSubmit {
            message_type: DELEGATION_SUBMIT_TYPE.into(),
            delegation_id: "dlg_0123456789abcdef01234567".into(),
            child_request_id: "creq_0123456789abcdef0123456".into(),
            child_session_id: "ses_child0123456789abcdef012".into(),
            parent_session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: "env_0123456789abcdef".into(),
            instance_id: "opencode-work".into(),
            directory: "/workspace/repo".into(),
            expected_system_account: "devuser".into(),
            connection_generation: 3,
            allow_create_session: true,
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet".into(),
            variant: "".into(),
            task_text: "Inspect failing test".into(),
            references: vec![wire_ref],
        };
        validate_delegation_submit(&submit).unwrap();
        let rt: DelegationSubmit =
            serde_json::from_str(&serde_json::to_string(&submit).unwrap()).unwrap();
        assert_eq!(rt, submit);

        // 4. delegation_submit_ack
        let submit_ack = DelegationSubmitAck {
            message_type: DELEGATION_SUBMIT_ACK_TYPE.into(),
            delegation_id: submit.delegation_id.clone(),
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            environment_id: submit.environment_id.clone(),
            connection_generation: 3,
            ok: true,
            error: None,
            interactions: vec!["permission".into()],
            supports_interrupt: true,
            supports_delegation: true,
        };
        assert!(validate_delegation_submit_ack(&submit_ack));
        let rt: DelegationSubmitAck =
            serde_json::from_str(&serde_json::to_string(&submit_ack).unwrap()).unwrap();
        assert_eq!(rt, submit_ack);

        // 5. delegation_event
        let event_frame = DelegationEventFrame {
            message_type: DELEGATION_EVENT_TYPE.into(),
            delegation_id: submit.delegation_id.clone(),
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            environment_id: submit.environment_id.clone(),
            connection_generation: 3,
            event_id: format!("{}:1", submit.child_request_id),
            daemon_seq: 1,
            event: DelegationEventData::Progress {
                summary: "Running cargo test".into(),
            },
        };
        validate_delegation_event_frame(&event_frame).unwrap();
        let rt: DelegationEventFrame =
            serde_json::from_str(&serde_json::to_string(&event_frame).unwrap()).unwrap();
        assert_eq!(rt, event_frame);

        // 6. delegation_event_ack
        let event_ack = DelegationEventAck {
            message_type: DELEGATION_EVENT_ACK_TYPE.into(),
            environment_id: submit.environment_id.clone(),
            connection_generation: 3,
            delegation_id: submit.delegation_id.clone(),
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            event_id: event_frame.event_id.clone(),
            through_daemon_seq: 1,
        };
        assert!(validate_delegation_event_ack(&event_ack));
        let rt: DelegationEventAck =
            serde_json::from_str(&serde_json::to_string(&event_ack).unwrap()).unwrap();
        assert_eq!(rt, event_ack);

        // 7. delegation_sync_request
        let sync_req = DelegationSyncRequest {
            message_type: DELEGATION_SYNC_REQUEST_TYPE.into(),
            environment_id: submit.environment_id.clone(),
            connection_generation: 4,
            expected_system_account: "devuser".into(),
            sync_round_id: "dsync_0123456789abcdef012345".into(),
            chunk_index: 0,
            chunk_count: 1,
            final_chunk: true,
            delegations: vec![DelegationSyncCursor {
                delegation_id: submit.delegation_id.clone(),
                child_request_id: submit.child_request_id.clone(),
                child_session_id: submit.child_session_id.clone(),
                child_confirmed: true,
                last_daemon_seq: 1,
                state: DelegationState::Running,
                needs_verification: false,
            }],
        };
        assert!(validate_delegation_sync_request(&sync_req));
        let rt: DelegationSyncRequest =
            serde_json::from_str(&serde_json::to_string(&sync_req).unwrap()).unwrap();
        assert_eq!(rt, sync_req);

        // 8. delegation_sync_batch
        let sync_batch = DelegationSyncBatch {
            message_type: DELEGATION_SYNC_BATCH_TYPE.into(),
            environment_id: submit.environment_id.clone(),
            connection_generation: 4,
            expected_system_account: "devuser".into(),
            verified_delegation_id: Some(submit.delegation_id.clone()),
            events: vec![DelegationSyncEvent {
                delegation_id: submit.delegation_id.clone(),
                child_request_id: submit.child_request_id.clone(),
                child_session_id: submit.child_session_id.clone(),
                event_id: format!("{}:2", submit.child_request_id),
                daemon_seq: 2,
                event: DelegationEventData::Terminal {
                    state: DelegationTerminalState::Succeeded,
                    error_code: None,
                    summary: Some(DelegationResultSummary {
                        text: "Done".into(),
                        truncated: false,
                        error_code: None,
                    }),
                },
            }],
        };
        assert!(validate_delegation_sync_batch(&sync_batch));
        let rt: DelegationSyncBatch =
            serde_json::from_str(&serde_json::to_string(&sync_batch).unwrap()).unwrap();
        assert_eq!(rt, sync_batch);

        // 9. delegation_sync_done
        let sync_done = DelegationSyncDone {
            message_type: DELEGATION_SYNC_DONE_TYPE.into(),
            environment_id: submit.environment_id.clone(),
            connection_generation: 4,
            expected_system_account: "devuser".into(),
            delegations: vec![DelegationSyncStatus {
                delegation_id: submit.delegation_id.clone(),
                sync_state: DelegationSyncState::Synced,
                reason: None,
                authoritative_state: Some(DelegationAuthoritativeState::Succeeded),
                child_confirmed: true,
                supports_delegation: true,
            }],
        };
        assert!(validate_delegation_sync_done(&sync_done));
        let rt: DelegationSyncDone =
            serde_json::from_str(&serde_json::to_string(&sync_done).unwrap()).unwrap();
        assert_eq!(rt, sync_done);

        // 10. delegation_cancel
        let cancel = DelegationCancel {
            message_type: DELEGATION_CANCEL_TYPE.into(),
            cancel_id: "can_0123456789abcdef01234567".into(),
            delegation_id: submit.delegation_id.clone(),
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            environment_id: submit.environment_id.clone(),
            connection_generation: 4,
            expected_system_account: "devuser".into(),
            scope: DelegationCancelScope::Tree,
        };
        validate_delegation_cancel(&cancel).unwrap();
        let rt: DelegationCancel =
            serde_json::from_str(&serde_json::to_string(&cancel).unwrap()).unwrap();
        assert_eq!(rt, cancel);

        // 11. delegation_cancel_ack
        let cancel_ack = DelegationCancelAck {
            message_type: DELEGATION_CANCEL_ACK_TYPE.into(),
            cancel_id: cancel.cancel_id.clone(),
            delegation_id: cancel.delegation_id.clone(),
            environment_id: cancel.environment_id.clone(),
            connection_generation: 4,
            ok: true,
            outcome: DelegationCancelAckOutcome::Cancelling,
            error: None,
        };
        assert!(validate_delegation_cancel_ack(&cancel_ack));
        let rt: DelegationCancelAck =
            serde_json::from_str(&serde_json::to_string(&cancel_ack).unwrap()).unwrap();
        assert_eq!(rt, cancel_ack);

        // Principal enum excludes cli_user; cancel scope excludes tree_node and rejects current_turn on wire.
        assert!(serde_json::from_value::<DelegationPrincipalKind>(json!("cli_user")).is_err());
        assert!(serde_json::from_value::<DelegationCancelScope>(json!("tree_node")).is_err());
        let mut bad_cancel = cancel;
        bad_cancel.scope = DelegationCancelScope::CurrentTurn;
        assert_eq!(
            validate_delegation_cancel(&bad_cancel).unwrap_err(),
            "invalid_request"
        );
    }

    #[test]
    fn delegation_result_summary_and_wire_wrappers_enforce_exact_bounds_and_deny_unknown_fields() {
        // Exact 16,384 B summary passes; 16,385 B fails with limit_exceeded (never truncates).
        let overhead = serde_json::to_vec(&DelegationResultSummary {
            text: String::new(),
            truncated: false,
            error_code: None,
        })
        .unwrap()
        .len();
        let exact = DelegationResultSummary {
            text: "a".repeat(MAX_DELEGATION_RESULT_SUMMARY_BYTES - overhead),
            truncated: false,
            error_code: None,
        };
        assert_eq!(
            serde_json::to_vec(&exact).unwrap().len(),
            MAX_DELEGATION_RESULT_SUMMARY_BYTES
        );
        validate_delegation_result_summary(&exact).unwrap();

        let over = DelegationResultSummary {
            text: "a".repeat(MAX_DELEGATION_RESULT_SUMMARY_BYTES - overhead + 1),
            truncated: false,
            error_code: None,
        };
        assert_eq!(
            serde_json::to_vec(&over).unwrap().len(),
            MAX_DELEGATION_RESULT_SUMMARY_BYTES + 1
        );
        assert_eq!(
            validate_delegation_result_summary(&over).unwrap_err(),
            "limit_exceeded"
        );

        // WSS strict reference wrapper rejects unknown fields on both outer and binding.
        let mut wire =
            serde_json::to_value(DelegationChatReferenceWire::from(sample_ref_file(1))).unwrap();
        wire["unknown_outer"] = json!(true);
        assert!(serde_json::from_value::<DelegationChatReferenceWire>(wire).is_err());

        let mut wire =
            serde_json::to_value(DelegationChatReferenceWire::from(sample_ref_file(1))).unwrap();
        wire["binding"]["unknown_binding"] = json!(true);
        assert!(serde_json::from_value::<DelegationChatReferenceWire>(wire).is_err());

        // Outer reference validator enforces 8/9 -> limit_exceeded and duplicate -> request_conflict.
        let nine: Vec<ChatReference> = (0..9)
            .map(|i| {
                let mut r = sample_ref_file(1);
                r.path = format!("src/f{i}.rs");
                r
            })
            .collect();
        assert_eq!(
            canonical_delegation_references(&nine).unwrap_err(),
            "limit_exceeded"
        );
        let dup = vec![sample_ref_file(1), sample_ref_file(2)];
        assert_eq!(
            canonical_delegation_references(&dup).unwrap_err(),
            "request_conflict"
        );
    }
}
