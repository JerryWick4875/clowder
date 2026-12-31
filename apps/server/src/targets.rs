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
    CHAT_ACK_TYPE, CHAT_INTERACTION_REPLY_TYPE, CHAT_STOP_TYPE, CHAT_SUBMIT_TYPE,
    CapabilityParseErrorKind, CapabilityProjectionInvalid, CapabilityState,
    CatalogCapabilitiesPresence, CatalogModelMember, ChatAck, ChatInteractionAck,
    ChatInteractionReply, ChatStop, ChatStopAck, ChatSubmit, DelegationCancel, DelegationCancelAck,
    DelegationSubmit, DelegationSubmitAck, FILE_MAX_CONCURRENT_PER_SESSION,
    FILE_REQUEST_TIMEOUT_SECS, FILE_REQUEST_TYPE, FILE_RESPONSE_MAX_BYTES, FILE_RESPONSE_TYPE,
    FileRequest, FileResponse, GIT_MAX_CONCURRENT_PER_SESSION, GIT_REQUEST_TIMEOUT_SECS,
    GIT_REQUEST_TYPE, GIT_RESPONSE_MAX_BYTES, GIT_RESPONSE_TYPE, GitRequest, GitResponse,
    ResolvedTargetCapabilities, ResolvedTargetToolSource, TARGET_ACTION_CHECK_DIRECTORY,
    TARGET_ACTION_LIST_INSTANCES, TARGET_CANCEL_TYPE, TARGET_REQUEST_TYPE, TARGET_RESPONSE_TYPE,
    TargetCancel, TargetCapabilitiesWire, TargetCapabilityProjection, TargetRequest,
    TargetResponse, TargetResponseWire, WorktreeFrame, WorktreeInspection, WorktreeProbe,
    WorktreeVersion, validate_chat_stop, validate_chat_stop_ack, validate_delegation_cancel,
    validate_delegation_cancel_ack, validate_delegation_submit, validate_delegation_submit_ack,
    validate_file_request, validate_file_response, validate_git_request, validate_git_response,
    validate_interaction_ack, validate_interaction_reply, validate_target_capability_projection,
};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

use crate::auth;
use crate::presence::Presence;

const TARGET_REQUEST_TIMEOUT: Duration = Duration::from_secs(40);
const INTERACTION_ACK_TIMEOUT: Duration = Duration::from_secs(20);
const FILE_REQUEST_TIMEOUT: Duration = Duration::from_secs(FILE_REQUEST_TIMEOUT_SECS);
const GIT_REQUEST_TIMEOUT: Duration = Duration::from_secs(GIT_REQUEST_TIMEOUT_SECS);
pub const MAX_CATALOG_MODELS_PER_SNAPSHOT: usize = 256;
pub const MAX_CATALOG_VARIANTS_PER_MODEL: usize = 32;
pub const MAX_CATALOG_SNAPSHOT_BYTES: usize = 64 * 1024;
pub const MAX_CATALOG_TOTAL_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_CONCURRENT_DELEGATION_PROBES: usize = 64;
pub const TARGET_MAX_IN_FLIGHT_GLOBAL: usize = 128;
pub const TARGET_MAX_CHECK_IN_FLIGHT_PER_CONN: usize = 16;
pub const TARGET_MAX_LIST_IN_FLIGHT_PER_CONN: usize = 4;
pub const TARGET_OUTBOUND_QUEUE_CAPACITY: usize = 32;
pub const TARGET_CANCEL_QUEUE_CAPACITY: usize = 32;
static REGISTRATION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Frozen target-probe capacity limits. Production uses the constants above;
/// unit tests may inject smaller values with `with_target_limits`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TargetBrokerLimits {
    pub(crate) global_in_flight: usize,
    pub(crate) check_in_flight_per_conn: usize,
    pub(crate) list_in_flight_per_conn: usize,
    pub(crate) outbound_capacity: usize,
    pub(crate) cancel_capacity: usize,
}

impl Default for TargetBrokerLimits {
    fn default() -> Self {
        Self {
            global_in_flight: TARGET_MAX_IN_FLIGHT_GLOBAL,
            check_in_flight_per_conn: TARGET_MAX_CHECK_IN_FLIGHT_PER_CONN,
            list_in_flight_per_conn: TARGET_MAX_LIST_IN_FLIGHT_PER_CONN,
            outbound_capacity: TARGET_OUTBOUND_QUEUE_CAPACITY,
            cancel_capacity: TARGET_CANCEL_QUEUE_CAPACITY,
        }
    }
}

/// Logical directory catalog key (v0.5 §5.2). Canonical directory is stored in
/// the pointer/value, never in the key, so canonical changes overwrite the
/// single current pointer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DirectoryCatalogKey {
    pub(crate) environment_id: String,
    pub(crate) connection_generation: u64,
    pub(crate) instance_id: String,
    pub(crate) requested_directory: String,
}

/// Validated directory catalog snapshot value for one `DirectoryCatalogKey`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirectoryCatalogSnapshot {
    pub(crate) canonical_directory: String,
    pub(crate) revision: u64,
    pub(crate) digest: [u8; 32],
    pub(crate) digest_hex: String,
    pub(crate) tool: String,
    pub(crate) tool_source: ResolvedTargetToolSource,
    pub(crate) supports_delegation: bool,
    pub(crate) capabilities_presence: CatalogCapabilitiesPresence,
    pub(crate) capabilities: ResolvedTargetCapabilities,
    /// Sorted and deduplicated verified `(provider_id, model_id, variant)` tuples.
    pub(crate) members: Vec<CatalogModelMember>,
    pub(crate) estimated_bytes: usize,
}

impl DirectoryCatalogSnapshot {
    pub(crate) fn estimate_bytes(
        key: &DirectoryCatalogKey,
        canonical_directory: &str,
        tool: &str,
        members: &[CatalogModelMember],
    ) -> usize {
        let mut total = 256usize
            .saturating_add(key.environment_id.len())
            .saturating_add(key.instance_id.len())
            .saturating_add(key.requested_directory.len())
            .saturating_add(canonical_directory.len())
            .saturating_add(tool.len());
        for member in members {
            total = total
                .saturating_add(member.provider_id.len())
                .saturating_add(member.model_id.len())
                .saturating_add(member.variant.len())
                .saturating_add(24);
        }
        total
    }
}

#[derive(Debug, Clone)]
struct DirectoryCatalogPointer {
    canonical_directory: Option<String>,
    revision: u64,
    value: Option<DirectoryCatalogSnapshot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogPublishError {
    GenerationMismatch,
    LimitExceeded,
    CapabilityUnsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectoryCatalogVerifyError {
    GenerationMismatch,
    CapabilityUnsupported,
    ModelUnavailable,
}

const MAX_INVALID_DIRECTORY_POINTERS: usize = 4096;

struct DirectoryCatalogStore {
    pointers: HashMap<DirectoryCatalogKey, DirectoryCatalogPointer>,
    total_bytes: usize,
    max_total_bytes: usize,
    next_revision: u64,
}

impl DirectoryCatalogStore {
    fn new(max_total_bytes: usize) -> Self {
        Self {
            pointers: HashMap::new(),
            total_bytes: 0,
            max_total_bytes,
            next_revision: 1,
        }
    }

    fn alloc_revision(&mut self) -> u64 {
        let rev = self.next_revision;
        self.next_revision = self.next_revision.saturating_add(1).max(1);
        rev
    }

    fn clear_existing_value(&mut self, key: &DirectoryCatalogKey) {
        if let Some(existing) = self.pointers.get_mut(key) {
            if let Some(old) = existing.value.take() {
                self.total_bytes = self.total_bytes.saturating_sub(old.estimated_bytes);
            }
            existing.canonical_directory = None;
        }
    }

    fn prune_excess_invalid_pointers(&mut self) {
        let invalid_count = self
            .pointers
            .values()
            .filter(|pointer| pointer.value.is_none())
            .count();
        if invalid_count <= MAX_INVALID_DIRECTORY_POINTERS {
            return;
        }
        let excess = invalid_count - MAX_INVALID_DIRECTORY_POINTERS;
        let mut invalid_by_rev: Vec<(u64, DirectoryCatalogKey)> = self
            .pointers
            .iter()
            .filter(|(_, pointer)| pointer.value.is_none())
            .map(|(key, pointer)| (pointer.revision, key.clone()))
            .collect();
        invalid_by_rev.sort_unstable_by_key(|(rev, _)| *rev);
        for (_, key) in invalid_by_rev.into_iter().take(excess) {
            self.pointers.remove(&key);
        }
    }

    fn publish_valid(
        &mut self,
        key: DirectoryCatalogKey,
        mut snapshot: DirectoryCatalogSnapshot,
    ) -> Result<u64, CatalogPublishError> {
        let revision = self.alloc_revision();
        self.clear_existing_value(&key);
        if snapshot.estimated_bytes > MAX_CATALOG_SNAPSHOT_BYTES
            || self.total_bytes.saturating_add(snapshot.estimated_bytes) > self.max_total_bytes
        {
            self.pointers.insert(
                key,
                DirectoryCatalogPointer {
                    canonical_directory: None,
                    revision,
                    value: None,
                },
            );
            self.prune_excess_invalid_pointers();
            return Err(CatalogPublishError::LimitExceeded);
        }
        snapshot.revision = revision;
        let canonical = snapshot.canonical_directory.clone();
        self.total_bytes = self.total_bytes.saturating_add(snapshot.estimated_bytes);
        self.pointers.insert(
            key,
            DirectoryCatalogPointer {
                canonical_directory: Some(canonical),
                revision,
                value: Some(snapshot),
            },
        );
        Ok(revision)
    }

    fn publish_invalid(&mut self, key: DirectoryCatalogKey) -> u64 {
        let revision = self.alloc_revision();
        self.clear_existing_value(&key);
        self.pointers.insert(
            key,
            DirectoryCatalogPointer {
                canonical_directory: None,
                revision,
                value: None,
            },
        );
        self.prune_excess_invalid_pointers();
        revision
    }

    fn invalidate_instance(&mut self, environment_id: &str, generation: u64, instance_id: &str) {
        let matching_keys: Vec<DirectoryCatalogKey> = self
            .pointers
            .keys()
            .filter(|k| {
                k.environment_id == environment_id
                    && k.connection_generation == generation
                    && k.instance_id == instance_id
            })
            .cloned()
            .collect();
        for key in matching_keys {
            self.publish_invalid(key);
        }
    }

    fn purge_environment_generation(&mut self, environment_id: &str, generation: u64) {
        self.pointers.retain(|k, pointer| {
            let remove =
                k.environment_id == environment_id && k.connection_generation == generation;
            if remove && let Some(val) = &pointer.value {
                self.total_bytes = self.total_bytes.saturating_sub(val.estimated_bytes);
            }
            !remove
        });
    }

    fn purge_environment(&mut self, environment_id: &str) {
        self.pointers.retain(|k, pointer| {
            let remove = k.environment_id == environment_id;
            if remove && let Some(val) = &pointer.value {
                self.total_bytes = self.total_bytes.saturating_sub(val.estimated_bytes);
            }
            !remove
        });
    }
}

/// Synchronous drop guard that publishes an invalid directory catalog pointer
/// (advancing revision and clearing any cached value) if a probe future is
/// cancelled or unwinds before publishing its outcome (v0.5 §5.2).
pub(crate) struct DirectoryProbeInvalidationGuard {
    targets: Arc<TargetBroker>,
    key: DirectoryCatalogKey,
    armed: bool,
}

impl DirectoryProbeInvalidationGuard {
    pub(crate) fn new(targets: Arc<TargetBroker>, key: DirectoryCatalogKey) -> Self {
        Self {
            targets,
            key,
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DirectoryProbeInvalidationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.targets.publish_directory_catalog_invalid(&self.key);
        }
    }
}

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
        Some("concurrency_limit_exceeded") => "concurrency_limit_exceeded",
        Some("query_failed") => "query_failed",
        _ => "query_failed",
    }
}

fn valid_interaction_capabilities(capabilities: &[String]) -> bool {
    let mut seen = HashMap::new();
    capabilities.iter().all(|capability| {
        matches!(capability.as_str(), "permission" | "question")
            && seen.insert(capability.as_str(), ()).is_none()
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetError {
    Unavailable,
    Timeout,
    GenerationMismatch,
    Mismatch,
    InvalidResponse,
    ConcurrencyLimit,
}

pub struct PendingRequest {
    registration_id: String,
    sender: oneshot::Sender<TargetResponseWire>,
    cancel: watch::Sender<bool>,
    dispatched: bool,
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

pub struct InteractionPendingRequest {
    registration_id: String,
    sender: oneshot::Sender<ChatInteractionAck>,
    expected: ChatInteractionReply,
    cancel: watch::Sender<bool>,
}

pub type InteractionPendingResponses = Arc<Mutex<HashMap<String, InteractionPendingRequest>>>;
type InteractionPendingMap = InteractionPendingResponses;

pub struct StopPendingRequest {
    registration_id: String,
    sender: oneshot::Sender<ChatStopAck>,
    expected: ChatStop,
}

pub type StopPendingResponses = Arc<Mutex<HashMap<String, StopPendingRequest>>>;
type StopPendingMap = StopPendingResponses;

pub struct FilePendingRequest {
    registration_id: String,
    sender: oneshot::Sender<FileResponse>,
    cancel: watch::Sender<bool>,
}

pub type FilePendingResponses = Arc<Mutex<HashMap<String, FilePendingRequest>>>;
type FilePendingMap = FilePendingResponses;

#[derive(PartialEq)]
enum RepositoryAction {
    Delivery,
    Review,
    Creation,
    Release,
    Patch,
    Development,
    Push,
    Commit,
    Git,
    Inspect,
    Sample,
    Check,
    Candidate,
}

enum RepositoryReply {
    Delivery(Box<clowder_protocol::DeliveryReply>),
    Review(Box<clowder_protocol::ReviewReply>),
    Creation(Box<clowder_protocol::WorktreeReply>),
    Release(Box<clowder_protocol::ReleaseReply>),
    Patch(Box<clowder_protocol::PatchReply>),
    Development(Box<clowder_protocol::DevelopmentInspection>),
    Push(Box<clowder_protocol::PushReply>),
    Commit(Box<clowder_protocol::CommitReply>),
    Check(Box<clowder_protocol::ProjectReceipt>),
    Git(GitResponse),
    Inspection(WorktreeInspection),
    Sample(Box<clowder_protocol::ResourceReply>),
    Candidate(Box<clowder_protocol::CandidateComparison>),
}

pub struct GitPendingRequest {
    registration_id: String,
    sender: oneshot::Sender<RepositoryReply>,
    cancel: watch::Sender<bool>,
}

pub type GitPendingResponses = Arc<Mutex<HashMap<String, GitPendingRequest>>>;
type GitPendingMap = GitPendingResponses;

pub struct DelegationSubmitPendingRequest {
    deadline: tokio::time::Instant,
    registration_id: String,
    sender: oneshot::Sender<(DelegationSubmitAck, oneshot::Sender<()>)>,
    expected_delegation_id: String,
    expected_child_session_id: String,
    expected_environment_id: String,
    expected_generation: u64,
    cancel: watch::Sender<bool>,
}

impl DelegationSubmitPendingRequest {
    fn is_active(&self) -> bool {
        !self.sender.is_closed() && tokio::time::Instant::now() < self.deadline
    }
}

pub type DelegationSubmitPendingResponses =
    Arc<Mutex<HashMap<String, DelegationSubmitPendingRequest>>>;
type DelegationSubmitPendingMap = DelegationSubmitPendingResponses;

pub struct DelegationCancelPendingRequest {
    registration_id: String,
    sender: oneshot::Sender<DelegationCancelAck>,
    expected_cancel_id: String,
    expected_delegation_id: String,
    expected_environment_id: String,
    expected_generation: u64,
    cancel: watch::Sender<bool>,
}

pub type DelegationCancelPendingResponses =
    Arc<Mutex<HashMap<String, DelegationCancelPendingRequest>>>;
type DelegationCancelPendingMap = DelegationCancelPendingResponses;

struct PendingRequestGuard {
    gate: Arc<Mutex<()>>,
    pending: PendingMap,
    request_id: String,
    registration_id: String,
    environment_id: String,
    action: String,
    generation: u64,
    cancel_outbound: mpsc::Sender<TargetCancelOutbound>,
    _conn_permit: OwnedSemaphorePermit,
    _global_permit: OwnedSemaphorePermit,
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        // Cancellation cleanup shares the generation gate with send polling;
        // lock order here is generation gate -> pending table. Release both
        // locks before attempting a non-blocking cancel enqueue and before
        // dropping the concurrency permits.
        let removed = {
            let _gate = self
                .gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        let Some(entry) = removed else {
            return;
        };
        let _ = entry.cancel.send(true);
        if !entry.dispatched {
            return;
        }
        let cancel = TargetCancel {
            message_type: TARGET_CANCEL_TYPE.to_owned(),
            request_id: self.request_id.clone(),
            environment_id: self.environment_id.clone(),
            connection_generation: Some(self.generation),
        };
        let Ok(payload) = serde_json::to_string(&cancel) else {
            return;
        };
        let item = TargetCancelOutbound {
            request_id: self.request_id.clone(),
            environment_id: self.environment_id.clone(),
            generation: self.generation,
            payload,
        };
        match self.cancel_outbound.try_send(item) {
            Ok(()) => tracing::info!(
                request_id = %self.request_id,
                environment_id = %self.environment_id,
                connection_generation = self.generation,
                action = %self.action,
                "target cancel queued"
            ),
            Err(TrySendError::Full(_)) => tracing::warn!(
                request_id = %self.request_id,
                environment_id = %self.environment_id,
                connection_generation = self.generation,
                action = %self.action,
                "target cancel outbound queue full; relying on daemon deadline"
            ),
            Err(TrySendError::Closed(_)) => {}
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

/// One queued Server -> Daemon target cancellation frame on the independent
/// high-priority bounded cancel channel.
pub struct TargetCancelOutbound {
    pub request_id: String,
    pub environment_id: String,
    pub generation: u64,
    pub payload: String,
}

/// Per-connection handles owned by the Daemon WebSocket handler.
pub struct ChatOutbound {
    pub request_id: String,
    pub generation: u64,
    pub payload: String,
    pub cancelled: watch::Receiver<bool>,
}

pub struct InteractionOutbound {
    pub request_id: String,
    pub session_id: String,
    pub interaction_id: String,
    pub generation: u64,
    pub payload: String,
    pub cancelled: watch::Receiver<bool>,
}

pub struct StopOutbound {
    pub request_id: String,
    pub session_id: String,
    pub generation: u64,
    pub payload: String,
}

pub struct FileOutbound {
    pub request_id: String,
    pub generation: u64,
    pub payload: String,
    pub cancelled: watch::Receiver<bool>,
}

pub struct GitOutbound {
    pub request_id: String,
    pub generation: u64,
    pub payload: String,
    pub cancelled: watch::Receiver<bool>,
}

pub struct DelegationSubmitOutbound {
    pub delegation_id: String,
    pub child_request_id: String,
    pub generation: u64,
    pub payload: String,
    pub cancelled: watch::Receiver<bool>,
}

pub struct DelegationCancelOutbound {
    pub cancel_id: String,
    pub delegation_id: String,
    pub generation: u64,
    pub payload: String,
    pub cancelled: watch::Receiver<bool>,
}

impl DelegationCancelOutbound {
    pub(crate) fn wait_key(&self) -> String {
        delegation_cancel_wait_key(&self.cancel_id, &self.delegation_id)
    }
}

fn delegation_cancel_wait_key(cancel_id: &str, delegation_id: &str) -> String {
    format!("{cancel_id}\0{delegation_id}")
}

fn interaction_wait_key(request_id: &str, session_id: &str, interaction_id: &str) -> String {
    // Protocol identifier validation excludes control characters, so NUL is an
    // unambiguous internal delimiter and is never serialized to the wire.
    format!("{request_id}\0{session_id}\0{interaction_id}")
}

fn stop_wait_key(request_id: &str, session_id: &str) -> String {
    format!("{request_id}\0{session_id}")
}

impl InteractionOutbound {
    pub(crate) fn wait_key(&self) -> String {
        interaction_wait_key(&self.request_id, &self.session_id, &self.interaction_id)
    }
}

pub struct TargetConnection {
    pub outbound: mpsc::Receiver<TargetOutbound>,
    pub target_cancel_outbound: mpsc::Receiver<TargetCancelOutbound>,
    pub pending: PendingResponses,
    pub chat_outbound: mpsc::UnboundedReceiver<ChatOutbound>,
    pub chat_pending: ChatPendingResponses,
    pub interaction_outbound: mpsc::UnboundedReceiver<InteractionOutbound>,
    pub interaction_pending: InteractionPendingResponses,
    pub stop_outbound: mpsc::UnboundedReceiver<StopOutbound>,
    pub stop_pending: StopPendingResponses,
    pub file_outbound: mpsc::UnboundedReceiver<FileOutbound>,
    pub file_pending: FilePendingResponses,
    pub git_outbound: mpsc::UnboundedReceiver<GitOutbound>,
    pub git_pending: GitPendingResponses,
    pub delegation_submit_outbound: mpsc::UnboundedReceiver<DelegationSubmitOutbound>,
    pub delegation_submit_pending: DelegationSubmitPendingResponses,
    pub delegation_cancel_outbound: mpsc::UnboundedReceiver<DelegationCancelOutbound>,
    pub delegation_cancel_pending: DelegationCancelPendingResponses,
    pub invalidated: watch::Receiver<bool>,
    pub generation: u64,
}

/// HTTP view of the compat fields plus the nested tri-state projection.
/// `interrupt_capability` keeps the ADR-0018 `unknown` string for a new
/// generation whose interrupt capability has not been confirmed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionTargetCapabilitiesView {
    #[serde(skip)]
    pub(crate) unconfirmed: Vec<String>,
    #[serde(skip)]
    pub(crate) delegation_request: Option<String>,
    pub interactions: Vec<String>,
    pub supports_interrupt: bool,
    pub interrupt_capability: &'static str,
    pub capabilities: TargetCapabilityProjection,
}

fn interrupt_capability_label(supports_interrupt: Option<bool>) -> &'static str {
    match supports_interrupt {
        Some(true) => "supported",
        Some(false) => "unsupported",
        None => "unknown",
    }
}

/// Per-instance, generation-scoped record. The compat fields are the
/// historical `interactions`/`supports_interrupt`; `projection` is the
/// instance-level tri-state projection. Reads always intersect both so a
/// stale or malformed projection can only narrow, never widen. `blocked`
/// records an explicit fail-closed answer (malformed projection, tool/catalog
/// mismatch).
#[derive(Clone, Default)]
struct InstanceCapabilities {
    recovery_superseded: bool,
    interactions: Vec<String>,
    supports_interrupt: Option<bool>,
    supports_delegation: Option<bool>,
    tool: Option<String>,
    /// Verified tool from `list_instances` for this exact `(env, generation, instance)`.
    /// Separate from projection-derived `tool` so `absent` legacy Daemons only
    /// trust confirmed `list_instances` entries and lose trust on eviction/re-registration.
    catalog_tool: Option<String>,
    projection: Option<TargetCapabilityProjection>,
    blocked: bool,
}

impl InstanceCapabilities {
    fn interaction_source<'a>(&'a self, session: Option<&'a SessionCapabilities>) -> &'a Self {
        if !self.blocked
            && self.projection.is_none()
            && self.interactions.is_empty()
            && let Some(probe) = session
                .and_then(|session| session.pending_probe.as_deref())
                .map(|slot| &slot.capabilities)
            && probe.projection.is_some()
            && (self.tool.is_none() || self.tool == probe.tool)
        {
            return probe;
        }
        self
    }

    fn is_confirmed(&self) -> bool {
        self.blocked || self.supports_interrupt.is_some() || self.projection.is_some()
    }

    /// Combine the instance record with an optional session record.
    ///
    /// Fail-closed rules: a `blocked` record yields empty interactions and
    /// `None` (unknown). The tri-state projection maps `Supported` to the
    /// compat declaration, `Unsupported` to `Some(false)` and `Blocked` to
    /// `None` ("unknown", `supports_interrupt: false`). Session records only
    /// narrow: they can drop interaction kinds and turn interrupt off/unknown,
    /// never enable anything the instance record does not allow.
    fn session_effective(
        &self,
        session: Option<&SessionCapabilities>,
        daemon: DaemonCapabilities,
    ) -> (Vec<String>, Option<bool>) {
        if daemon.windows_direct_chat {
            return (Vec::new(), Some(false));
        }
        if self.blocked {
            return (Vec::new(), None);
        }
        let source = self.interaction_source(session);
        let instance_kinds = source
            .projection
            .as_ref()
            .map(|projection| projection.interactions.supported_kinds());
        let mut interactions: Vec<String> = source
            .interactions
            .iter()
            .filter(|kind| {
                instance_kinds
                    .as_ref()
                    .is_none_or(|kinds| kinds.iter().any(|item| item == *kind))
            })
            .cloned()
            .collect();
        let instance_state = self
            .projection
            .as_ref()
            .map(|projection| projection.supports_interrupt.state)
            .unwrap_or(CapabilityState::Supported);
        let base_interrupt = match instance_state {
            CapabilityState::Supported => self.supports_interrupt,
            CapabilityState::Unsupported => Some(false),
            CapabilityState::Blocked => None,
        };
        let Some(session) = session else {
            return (interactions, base_interrupt);
        };
        if session.blocked {
            return (Vec::new(), None);
        }
        session.narrow_interactions(&mut interactions);
        let session_state = session
            .projection
            .as_ref()
            .map(|projection| projection.supports_interrupt.state)
            .unwrap_or(CapabilityState::Supported);
        let effective_state = narrow(instance_state, session_state);
        let mut supports_interrupt = match effective_state {
            CapabilityState::Supported => base_interrupt,
            CapabilityState::Unsupported => Some(false),
            CapabilityState::Blocked => None,
        };
        // Only a Supported effective state may be downgraded by the session
        // compat declaration; Blocked must stay `None` ("unknown") even when
        // the wire compat boolean is `false` (real Daemons always send false
        // alongside a blocked interrupt capability).
        if effective_state == CapabilityState::Supported
            && session.supports_interrupt == Some(false)
        {
            supports_interrupt = Some(false);
        }
        (interactions, supports_interrupt)
    }

    /// Effective projection, further narrowed by an optional session record.
    fn effective_projection(
        &self,
        instance_id: &str,
        generation: u64,
        session: Option<&SessionCapabilities>,
    ) -> TargetCapabilityProjection {
        let tool = self.tool.as_deref().unwrap_or("unknown");
        if self.blocked {
            return TargetCapabilityProjection::blocked(tool, instance_id, generation);
        }
        let Some(instance) = &self.interaction_source(session).projection else {
            return TargetCapabilityProjection::blocked(tool, instance_id, generation);
        };
        if session.is_some_and(|session| session.blocked) {
            return TargetCapabilityProjection::blocked(tool, instance_id, generation);
        }
        let mut effective = instance.clone();
        if let Some(session) = session.and_then(|session| session.projection.as_ref()) {
            // A session may only narrow the instance-level projection.
            effective.interactions.permission.state = narrow(
                effective.interactions.permission.state,
                session.interactions.permission.state,
            );
            effective.interactions.question.state = narrow(
                effective.interactions.question.state,
                session.interactions.question.state,
            );
            effective.supports_interrupt.state = narrow(
                effective.supports_interrupt.state,
                session.supports_interrupt.state,
            );
            effective.supports_history_replay.state = narrow(
                effective.supports_history_replay.state,
                session.supports_history_replay.state,
            );
            effective.supports_permission_reject_message.state = narrow(
                effective.supports_permission_reject_message.state,
                session.supports_permission_reject_message.state,
            );
            effective.supports_steer.state =
                narrow(effective.supports_steer.state, session.supports_steer.state);
            effective.supports_tool_injection.state = narrow(
                effective.supports_tool_injection.state,
                session.supports_tool_injection.state,
            );
            effective.supports_config_options.state = narrow(
                effective.supports_config_options.state,
                session.supports_config_options.state,
            );
            if effective.supports_config_options.state != CapabilityState::Supported {
                effective.config_options.clear();
            }
        }
        effective.connection_generation = generation;
        effective
    }
}

/// Session-level capability record keyed by `(instance_id, session_id)`. It
/// carries the session-effective compat view plus the narrowing projection,
/// or an explicit fail-closed `blocked` marker.
#[derive(Clone, Default)]
struct SessionCapabilities {
    // A live instance probe for this session's bound directory only. Kept
    // separate from the session projection, which can only narrow it.
    pending_probe: Option<Box<PendingProbeSlot>>,
    interactions: Option<Vec<String>>,
    supports_interrupt: Option<bool>,
    projection: Option<TargetCapabilityProjection>,
    blocked: bool,
}

impl SessionCapabilities {
    fn allows_pending(&self, turn: &PendingTurn) -> bool {
        let mut kinds = turn.kinds.clone();
        self.narrow_interactions(&mut kinds);
        !self.blocked && !kinds.is_empty()
    }

    fn narrow_interactions(&self, interactions: &mut Vec<String>) {
        if let Some(session_kinds) = self
            .projection
            .as_ref()
            .map(|projection| projection.interactions.supported_kinds())
        {
            interactions.retain(|kind| session_kinds.iter().any(|item| item == kind));
        }
        if let Some(session_interactions) = &self.interactions {
            interactions.retain(|kind| session_interactions.iter().any(|item| item == kind));
        }
    }
}

// Automatic checks share an identity across chunks. A manual check must
// still match the selected interaction and controller on every retry.
#[derive(Default)]
pub(crate) struct PendingProbeGroup {
    pub selection: Option<(String, Option<i64>)>,
}

pub(crate) struct PendingTurn {
    pub request_id: String,
    pub kinds: Vec<String>,
}

#[derive(Clone)]
struct PendingProbeSlot {
    group: Arc<PendingProbeGroup>,
    request_id: String,
    capabilities: InstanceCapabilities,
}

pub(crate) struct PendingProbeCheck<'a> {
    pub group: &'a Arc<PendingProbeGroup>,
    pub active_requests: &'a (dyn Fn() -> Option<HashMap<String, PendingTurn>> + Sync),
}

pub(crate) enum PendingProbeUpdate<'a> {
    Reserve(&'a Arc<PendingProbeGroup>, &'a PendingTurn),
    Invalidate,
    Confirm(&'a Arc<PendingProbeGroup>, &'a TargetResponse),
}

/// Session-level capability update from a `chat_ack` or `chat_sync_done`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCapabilityUpdate {
    /// Drop the session record and fall back to the instance record.
    Clear,
    /// Fail closed for this session only (`NeedsVerification`, malformed
    /// capabilities-carrying frame): projects empty interactions, unknown
    /// interrupt and a blocked projection without touching other sessions.
    Blocked,
    /// Session-effective compat plus an optional narrowing projection from a
    /// capabilities-carrying frame of a current Daemon.
    Scoped {
        interactions: Vec<String>,
        supports_interrupt: bool,
        projection: Option<TargetCapabilityProjection>,
    },
}

/// Session-level entries can only restrict the instance-level state:
/// `Supported` may drop to `Unsupported`/`Blocked`, anything else stays.
fn narrow(instance: CapabilityState, session: CapabilityState) -> CapabilityState {
    match (instance, session) {
        (CapabilityState::Supported, other) => other,
        (instance, _) => instance,
    }
}

/// Validate a projection received from the Daemon for the exact binding it
/// claims. Invalid, cross-instance or cross-generation projections are dropped
/// (`None`) so consumers project `blocked` instead of trusting them.
fn validated_projection(
    projection: Option<TargetCapabilityProjection>,
    instance_id: &str,
    generation: u64,
) -> Option<TargetCapabilityProjection> {
    projection.filter(|projection| {
        validate_target_capability_projection(projection, instance_id, generation)
    })
}

#[derive(Default, Clone, Copy)]
pub struct DaemonCapabilities {
    pub review: bool,
    pub review_delivery: bool,
    pub review_lookup: bool,
    pub review_receipt: bool,
    pub creation: bool,
    pub release: bool,
    pub development: bool,
    pub patch: bool,
    pub candidate_diff: bool,
    pub worktree_inspection: bool,
    pub resource_sample: bool,
    pub project_check: bool,
    pub project_lookup: bool,
    pub candidate_commit: bool,
    pub candidate_push: bool,
    pub windows_direct_chat: bool,
    pub delegation_supplement: bool,
    pub chat_references: bool,
    pub bot_prompt: bool,
    pub bot_memory: bool,
    pub delegation_interactions: bool,
    pub delegation_receipts: bool,
}

enum WindowsProbe {
    Pending(String),
    Confirmed { instance: String, directory: String },
}

struct ConnectionEntry {
    windows_probe: Option<WindowsProbe>,
    generation: u64,
    daemon_capabilities: DaemonCapabilities,
    outbound: mpsc::Sender<TargetOutbound>,
    target_cancel_outbound: mpsc::Sender<TargetCancelOutbound>,
    check_in_flight: Arc<Semaphore>,
    list_in_flight: Arc<Semaphore>,
    pending: PendingMap,
    chat_outbound: mpsc::UnboundedSender<ChatOutbound>,
    chat_pending: ChatPendingMap,
    interaction_outbound: mpsc::UnboundedSender<InteractionOutbound>,
    interaction_pending: InteractionPendingMap,
    stop_outbound: mpsc::UnboundedSender<StopOutbound>,
    stop_pending: StopPendingMap,
    file_outbound: mpsc::UnboundedSender<FileOutbound>,
    file_pending: FilePendingMap,
    git_outbound: mpsc::UnboundedSender<GitOutbound>,
    git_pending: GitPendingMap,
    delegation_submit_outbound: mpsc::UnboundedSender<DelegationSubmitOutbound>,
    delegation_submit_pending: DelegationSubmitPendingMap,
    delegation_cancel_outbound: mpsc::UnboundedSender<DelegationCancelOutbound>,
    delegation_cancel_pending: DelegationCancelPendingMap,
    capabilities: HashMap<String, InstanceCapabilities>,
    /// Session-level records keyed by `(instance_id, session_id)`. They can
    /// only narrow the instance-level record of the same generation.
    session_capabilities: HashMap<(String, String), SessionCapabilities>,
    // Ownership lasts from the initial ACK to the matching terminal. An
    // ordinary capability refresh must not erase or replace this binding.
    delegation_requests: HashMap<(String, String), String>,
    invalidated: watch::Sender<bool>,
}

impl ConnectionEntry {
    // A Windows connection can publish only the restricted directory answer.
    // In particular, ACK, sync and recovery frames cannot expand that grant.
    fn accepts_capability_refresh(&self, generation: u64) -> bool {
        self.generation == generation && !self.daemon_capabilities.windows_direct_chat
    }

    fn permits_chat_directory(&self, instance_id: &str, canonical: &str) -> bool {
        if self.daemon_capabilities.windows_direct_chat {
            self.windows_open_code(instance_id)
                && matches!(
                    &self.windows_probe,
                    Some(WindowsProbe::Confirmed { instance, directory })
                        if instance == instance_id && directory == canonical
                )
        } else {
            crate::server::valid_canonical_directory(canonical)
        }
    }

    fn windows_open_code(&self, instance: &str) -> bool {
        self.daemon_capabilities.windows_direct_chat
            && self.capabilities.get(instance).is_some_and(|record| {
                record.catalog_tool.as_deref() == Some(clowder_protocol::TOOL_OPENCODE)
            })
    }

    // A full instance answer supersedes both completed and in-flight
    // recovery checks, even if the new answer has no capability projection.
    fn invalidate_pending_probes(&mut self, instance_id: &str) {
        // This connection only recovers its initial sync round. A fresh
        // instance check takes precedence even before a later chunk arrives.
        self.capabilities
            .entry(instance_id.to_owned())
            .or_default()
            .recovery_superseded = true;
        for ((instance, _), session) in &mut self.session_capabilities {
            if instance == instance_id {
                session.pending_probe = None;
            }
        }
    }
}

pub struct TargetBroker {
    connections: Mutex<HashMap<String, ConnectionEntry>>,
    directory_catalog: Mutex<DirectoryCatalogStore>,
    delegation_probe_semaphore: Arc<Semaphore>,
    global_in_flight: Arc<Semaphore>,
    limits: TargetBrokerLimits,
    timeout: Duration,
    interaction_timeout: Duration,
    file_timeout: Duration,
    file_in_flight: Arc<Mutex<HashMap<String, usize>>>,
    git_timeout: Duration,
    git_in_flight: Arc<Mutex<HashMap<String, usize>>>,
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
        let limits = TargetBrokerLimits::default();
        Self {
            connections: Mutex::new(HashMap::new()),
            directory_catalog: Mutex::new(DirectoryCatalogStore::new(MAX_CATALOG_TOTAL_BYTES)),
            delegation_probe_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DELEGATION_PROBES)),
            global_in_flight: Arc::new(Semaphore::new(limits.global_in_flight)),
            limits,
            timeout,
            interaction_timeout: INTERACTION_ACK_TIMEOUT,
            file_timeout: FILE_REQUEST_TIMEOUT,
            file_in_flight: Arc::new(Mutex::new(HashMap::new())),
            git_timeout: GIT_REQUEST_TIMEOUT,
            git_in_flight: Arc::new(Mutex::new(HashMap::new())),
            generation_gate: Arc::new(Mutex::new(())),
            presence,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_file_timeout(timeout: Duration, presence: Arc<Presence>) -> Self {
        let mut broker = Self::with_timeout(TARGET_REQUEST_TIMEOUT, presence);
        broker.file_timeout = timeout;
        broker
    }

    #[cfg(test)]
    pub(crate) fn with_git_timeout(timeout: Duration, presence: Arc<Presence>) -> Self {
        let mut broker = Self::with_timeout(TARGET_REQUEST_TIMEOUT, presence);
        broker.git_timeout = timeout;
        broker
    }

    #[cfg(test)]
    pub(crate) fn with_interaction_timeout(timeout: Duration, presence: Arc<Presence>) -> Self {
        let mut broker = Self::with_timeout(timeout, presence);
        broker.interaction_timeout = timeout;
        broker
    }

    #[cfg(test)]
    pub(crate) fn with_target_limits(mut self, limits: TargetBrokerLimits) -> Self {
        self.global_in_flight = Arc::new(Semaphore::new(limits.global_in_flight));
        self.limits = limits;
        self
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

    fn clear_interaction_pending(pending: &InteractionPendingMap) {
        let entries: Vec<InteractionPendingRequest> = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            let _ = entry.cancel.send(true);
        }
    }

    fn clear_stop_pending(pending: &StopPendingMap) {
        pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    fn clear_file_pending(pending: &FilePendingMap) {
        let entries: Vec<FilePendingRequest> = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            let _ = entry.cancel.send(true);
        }
    }

    fn clear_git_pending(pending: &GitPendingMap) {
        let entries: Vec<GitPendingRequest> = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            let _ = entry.cancel.send(true);
        }
    }

    fn clear_delegation_submit_pending(pending: &DelegationSubmitPendingMap) {
        let entries: Vec<DelegationSubmitPendingRequest> = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            let _ = entry.cancel.send(true);
        }
    }

    fn clear_delegation_cancel_pending(pending: &DelegationCancelPendingMap) {
        let entries: Vec<DelegationCancelPendingRequest> = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            let _ = entry.cancel.send(true);
        }
    }

    fn register_locked(
        &self,
        environment_id: &str,
        generation: u64,
        daemon_capabilities: DaemonCapabilities,
    ) -> Option<TargetConnection> {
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
            Self::clear_interaction_pending(&previous.interaction_pending);
            Self::clear_stop_pending(&previous.stop_pending);
            Self::clear_file_pending(&previous.file_pending);
            Self::clear_git_pending(&previous.git_pending);
            Self::clear_delegation_submit_pending(&previous.delegation_submit_pending);
            Self::clear_delegation_cancel_pending(&previous.delegation_cancel_pending);
            self.directory_catalog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .purge_environment_generation(environment_id, previous.generation);
        }
        let limits = self.limits;
        let (outbound, receiver) = mpsc::channel(limits.outbound_capacity);
        let (target_cancel_outbound, target_cancel_receiver) =
            mpsc::channel(limits.cancel_capacity);
        let check_in_flight = Arc::new(Semaphore::new(limits.check_in_flight_per_conn));
        let list_in_flight = Arc::new(Semaphore::new(limits.list_in_flight_per_conn));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (chat_outbound, chat_receiver) = mpsc::unbounded_channel();
        let chat_pending: ChatPendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (interaction_outbound, interaction_receiver) = mpsc::unbounded_channel();
        let interaction_pending: InteractionPendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (stop_outbound, stop_receiver) = mpsc::unbounded_channel();
        let stop_pending: StopPendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (file_outbound, file_receiver) = mpsc::unbounded_channel();
        let file_pending: FilePendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (git_outbound, git_receiver) = mpsc::unbounded_channel();
        let git_pending: GitPendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (delegation_submit_outbound, delegation_submit_receiver) = mpsc::unbounded_channel();
        let delegation_submit_pending: DelegationSubmitPendingMap =
            Arc::new(Mutex::new(HashMap::new()));
        let (delegation_cancel_outbound, delegation_cancel_receiver) = mpsc::unbounded_channel();
        let delegation_cancel_pending: DelegationCancelPendingMap =
            Arc::new(Mutex::new(HashMap::new()));
        let (invalidated, invalidated_rx) = watch::channel(false);
        guard.insert(
            environment_id.to_owned(),
            ConnectionEntry {
                windows_probe: None,
                generation,
                daemon_capabilities,
                outbound,
                target_cancel_outbound,
                check_in_flight,
                list_in_flight,
                pending: Arc::clone(&pending),
                chat_outbound,
                chat_pending: Arc::clone(&chat_pending),
                interaction_outbound,
                interaction_pending: Arc::clone(&interaction_pending),
                stop_outbound,
                stop_pending: Arc::clone(&stop_pending),
                file_outbound,
                file_pending: Arc::clone(&file_pending),
                git_outbound,
                git_pending: Arc::clone(&git_pending),
                delegation_submit_outbound,
                delegation_submit_pending: Arc::clone(&delegation_submit_pending),
                delegation_cancel_outbound,
                delegation_cancel_pending: Arc::clone(&delegation_cancel_pending),
                capabilities: HashMap::new(),
                session_capabilities: HashMap::new(),
                delegation_requests: HashMap::new(),
                invalidated,
            },
        );
        Some(TargetConnection {
            outbound: receiver,
            target_cancel_outbound: target_cancel_receiver,
            pending,
            chat_outbound: chat_receiver,
            chat_pending,
            interaction_outbound: interaction_receiver,
            interaction_pending,
            stop_outbound: stop_receiver,
            stop_pending,
            file_outbound: file_receiver,
            file_pending,
            git_outbound: git_receiver,
            git_pending,
            delegation_submit_outbound: delegation_submit_receiver,
            delegation_submit_pending,
            delegation_cancel_outbound: delegation_cancel_receiver,
            delegation_cancel_pending,
            invalidated: invalidated_rx,
            generation,
        })
    }

    /// Atomically register a new Presence generation and its Broker entry.
    /// Older generations are invalidated and their waiters cancelled. The
    /// capability bit belongs to this connection entry only and is replaced
    /// atomically with the connection.
    pub fn connect(&self, environment_id: &str) -> Option<TargetConnection> {
        self.connect_with_capabilities(environment_id, DaemonCapabilities::default())
    }

    /// Atomically register a new connection with its negotiated Upgrade
    /// capability declaration.
    pub fn connect_with_capabilities(
        &self,
        environment_id: &str,
        daemon_capabilities: DaemonCapabilities,
    ) -> Option<TargetConnection> {
        let _gate = self.lock_gate();
        let generation = self.presence.register(environment_id);
        let connection = self.register_locked(environment_id, generation, daemon_capabilities);
        if connection.is_none() {
            // Strictly increasing generations make this unreachable under the
            // shared gate, but never leave a registered Presence entry behind.
            self.presence.release(environment_id, generation);
        }
        connection
    }

    /// Three-way capability check for the exact connection generation:
    /// - `Ok(capabilities)`: the current online connection IS this exact
    ///   generation, with capabilities from its own handshake.
    /// - `Err(TargetError::GenerationMismatch)`: a newer generation is current.
    /// - `Err(TargetError::Unavailable)`: offline or the broker entry is gone.
    ///
    /// Never conflates "old Daemon on the current generation lacks the
    /// capability" with disconnect/generation replacement.
    pub fn daemon_capabilities(
        &self,
        environment_id: &str,
        generation: u64,
    ) -> Result<DaemonCapabilities, TargetError> {
        self.with_generation_gate(|| {
            let current = self.presence.current_generation(environment_id);
            match current {
                None => return Err(TargetError::Unavailable),
                Some(current) if current != generation => {
                    return Err(TargetError::GenerationMismatch);
                }
                Some(_) => {}
            }
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(environment_id) else {
                return Err(TargetError::Unavailable);
            };
            if entry.generation != generation {
                return Err(TargetError::GenerationMismatch);
            }
            Ok(entry.daemon_capabilities)
        })
    }

    // HTTP allows offline Linux parents. The stored canonical root must
    // still meet the Linux contract even after disconnect or replacement.
    pub(crate) fn permits_delegation_parent(&self, parent: &crate::db::ChatSessionRecord) -> bool {
        crate::server::valid_canonical_directory(&parent.canonical_directory)
            && !self
                .connections
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&parent.environment_id)
                .is_some_and(|entry| entry.daemon_capabilities.windows_direct_chat)
    }

    /// Publish only the newest, fully validated answer of this generation.
    pub(crate) fn confirm_windows_directory(
        &self,
        environment_id: &str,
        generation: u64,
        response: &TargetResponse,
    ) -> Result<(), TargetError> {
        let _gate = self.lock_gate();
        let mut connections = self.connections.lock().unwrap_or_else(|p| p.into_inner());
        let entry = connections
            .get_mut(environment_id)
            .filter(|e| {
                e.generation == generation
                    && self.presence.current_generation(environment_id) == Some(generation)
            })
            .ok_or(TargetError::GenerationMismatch)?;
        let instance = response
            .instance_id
            .as_deref()
            .ok_or(TargetError::Mismatch)?;
        let directory = response.directory.as_deref().ok_or(TargetError::Mismatch)?;
        if !matches!(&entry.windows_probe, Some(WindowsProbe::Pending(id)) if id == &response.request_id)
            || !entry.windows_open_code(instance)
            || !response.ok
            || response.canonical_directory.as_deref() != Some(directory)
            || !clowder_protocol::is_windows_direct_chat_directory(directory)
        {
            return Err(TargetError::Mismatch);
        }
        // A Windows directory answer grants direct chat only. Publish the
        // restricted capability view and directory in one critical section.
        entry.invalidate_pending_probes(instance);
        let record = entry
            .capabilities
            .get_mut(instance)
            .ok_or(TargetError::Mismatch)?;
        record.blocked = false;
        record.interactions.clear();
        record.supports_interrupt = Some(false);
        record.supports_delegation = Some(false);
        record.projection = response.capabilities.clone().map(|mut projection| {
            for bit in [
                &mut projection.interactions.permission,
                &mut projection.interactions.question,
                &mut projection.supports_interrupt,
                &mut projection.supports_history_replay,
                &mut projection.supports_permission_reject_message,
                &mut projection.supports_steer,
                &mut projection.supports_tool_injection,
                &mut projection.supports_config_options,
            ] {
                if bit.state == CapabilityState::Supported {
                    *bit = clowder_protocol::CapabilityEntry::BLOCKED;
                }
            }
            projection.config_options.clear();
            projection
        });
        entry.windows_probe = Some(WindowsProbe::Confirmed {
            instance: instance.to_owned(),
            directory: directory.to_owned(),
        });
        Ok(())
    }

    /// Keep a Windows probe current through the request transaction. Legacy
    /// direct chat keeps its original commit path outside the generation gate.
    pub(crate) fn with_chat_directory<R>(
        &self,
        session: &crate::db::ChatSessionRecord,
        generation: u64,
        commit: impl FnOnce() -> R,
    ) -> Result<R, TargetError> {
        let gate = self.lock_gate();
        let windows = {
            let connections = self.connections.lock().unwrap_or_else(|p| p.into_inner());
            let entry = connections
                .get(&session.environment_id)
                .filter(|e| {
                    e.generation == generation
                        && self.presence.current_generation(&session.environment_id)
                            == Some(generation)
                })
                .ok_or(TargetError::GenerationMismatch)?;
            // A browser takeover transfers control, not the child turn.
            // This also covers the interval before the first prompt exists.
            if entry
                .delegation_requests
                .contains_key(&(session.instance_id.clone(), session.id.clone()))
            {
                return Err(TargetError::ConcurrencyLimit);
            }
            let windows = entry.daemon_capabilities.windows_direct_chat;
            if !entry.permits_chat_directory(&session.instance_id, &session.canonical_directory)
                || windows
                    && (session.directory != session.canonical_directory
                        || session.bot_id.is_some())
            {
                return Err(TargetError::Mismatch);
            }
            windows
        };
        if !windows && session.bot_id.is_none() {
            drop(gate);
        }
        Ok(commit())
    }

    pub fn supports_chat_references(
        &self,
        environment_id: &str,
        generation: u64,
    ) -> Result<bool, TargetError> {
        self.daemon_capabilities(environment_id, generation)
            .map(|caps| caps.chat_references)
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
            Self::clear_interaction_pending(&entry.interaction_pending);
            Self::clear_stop_pending(&entry.stop_pending);
            Self::clear_file_pending(&entry.file_pending);
            Self::clear_git_pending(&entry.git_pending);
            Self::clear_delegation_submit_pending(&entry.delegation_submit_pending);
            Self::clear_delegation_cancel_pending(&entry.delegation_cancel_pending);
            self.directory_catalog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .purge_environment_generation(environment_id, generation);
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
            Self::clear_interaction_pending(&entry.interaction_pending);
            Self::clear_stop_pending(&entry.stop_pending);
            Self::clear_file_pending(&entry.file_pending);
            Self::clear_git_pending(&entry.git_pending);
            Self::clear_delegation_submit_pending(&entry.delegation_submit_pending);
            Self::clear_delegation_cancel_pending(&entry.delegation_cancel_pending);
        }
        self.directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .purge_environment(environment_id);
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

    /// Mark a queued target request as dispatched once the connection write
    /// loop is about to poll its first socket send. Callers must hold the
    /// shared generation gate; lock order is generation gate -> connections ->
    /// pending.
    pub(crate) fn mark_target_dispatched_locked(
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
        let mut waiters = entry
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(pending) = waiters.get_mut(request_id) {
            pending.dispatched = true;
            true
        } else {
            false
        }
    }

    /// True only while Presence and Broker agree on this generation, the
    /// connection is current and the waiting request's receiver is still alive.
    pub fn is_active(&self, environment_id: &str, generation: u64, request_id: &str) -> bool {
        self.with_generation_gate(|| self.is_active_locked(environment_id, generation, request_id))
    }

    /// Route a tri-state parsed response frame from a Daemon connection to its
    /// waiting caller. Acquires the generation gate first so cancellation,
    /// completion, and send can never interleave on the pending table.
    pub fn complete_wire(&self, pending: &PendingMap, response: TargetResponseWire) -> bool {
        let _gate = self.lock_gate();
        let waiter = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(&response.response.request_id)
        };
        match waiter {
            Some(entry) => entry.sender.send(response).is_ok(),
            None => false,
        }
    }

    /// Compatibility wrapper for callers that already hold a `TargetResponse`.
    pub fn complete(&self, pending: &PendingMap, response: TargetResponse) -> bool {
        self.complete_wire(pending, TargetResponseWire::from_response(response))
    }

    pub async fn request_instances(
        &self,
        environment_id: &str,
        expected_system_account: &str,
    ) -> Result<(u64, TargetResponse), TargetError> {
        let (generation, wire) = self
            .request_wire(
                environment_id,
                TARGET_ACTION_LIST_INSTANCES,
                None,
                None,
                expected_system_account.to_owned(),
                None,
            )
            .await?;
        let response = wire.response;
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

    /// Send `check_directory` and return the response together with the exact
    /// tri-state `TargetCapabilitiesWire` (`Absent`, `PresentValid`, or
    /// `PresentInvalid`) and fail-closed `capabilities_rejected` flag.
    pub async fn check_directory_wire(
        &self,
        environment_id: &str,
        instance_id: &str,
        directory: &str,
        expected_generation: u64,
        expected_system_account: &str,
    ) -> Result<(u64, TargetResponse, TargetCapabilitiesWire, bool), TargetError> {
        self.check_directory_wire_if_pending(
            environment_id,
            instance_id,
            directory,
            expected_generation,
            expected_system_account,
            None,
        )
        .await
    }

    pub(crate) async fn check_directory_wire_if_pending(
        &self,
        environment_id: &str,
        instance_id: &str,
        directory: &str,
        expected_generation: u64,
        expected_system_account: &str,
        pending: Option<PendingProbeCheck<'_>>,
    ) -> Result<(u64, TargetResponse, TargetCapabilitiesWire, bool), TargetError> {
        let (generation, wire) = self
            .request_wire(
                environment_id,
                TARGET_ACTION_CHECK_DIRECTORY,
                Some((instance_id, directory)),
                Some(expected_generation),
                expected_system_account.to_owned(),
                pending,
            )
            .await?;
        let mut response = wire.response;
        // 1) Request/response identity binding is checked first: a frame for a
        // different action/instance/directory is never allowed to mutate
        // capability state.
        if response.action != TARGET_ACTION_CHECK_DIRECTORY
            || response.instance_id.as_deref() != Some(instance_id)
            || response.directory.as_deref() != Some(directory)
        {
            tracing::warn!(
                environment_id,
                request_id = %response.request_id,
                instance_id,
                "target directory response binding mismatch"
            );
            return Err(TargetError::Mismatch);
        }
        // Content validity is evaluated together with anomalous capability
        // projection so a malformed content field cannot hide a rejected
        // projection and clear the fail-closed `blocked` marker.
        let valid_capabilities = valid_interaction_capabilities(&response.interactions);
        let missing_canonical = response.ok && response.canonical_directory.is_none();
        let mut capabilities_rejected = false;
        let capabilities_wire = match wire.capabilities_wire {
            TargetCapabilitiesWire::PresentValid(projection)
                if validate_target_capability_projection(&projection, instance_id, generation)
                    && !self.instance_tool_mismatches_projection(
                        environment_id,
                        generation,
                        instance_id,
                        &projection.tool,
                    ) =>
            {
                response.capabilities = if response.ok {
                    Some(projection.clone())
                } else {
                    None
                };
                TargetCapabilitiesWire::PresentValid(projection)
            }
            TargetCapabilitiesWire::PresentValid(projection) => {
                // Same-generation catalog-tool binding is checked before the
                // raw wire is discarded, regardless of `response.ok`. A
                // cross-tool projection therefore fails closed even when the
                // frame is a 429/concurrency-limit rejection, aligning with
                // the delegation resolve path.
                let tool_mismatch =
                    validate_target_capability_projection(&projection, instance_id, generation)
                        && self.instance_tool_mismatches_projection(
                            environment_id,
                            generation,
                            instance_id,
                            &projection.tool,
                        );
                tracing::warn!(
                    environment_id,
                    request_id = %response.request_id,
                    instance_id,
                    reason = if tool_mismatch {
                        "tool_mismatch"
                    } else {
                        "validation_failed"
                    },
                    "target capability projection rejected"
                );
                response.interactions.clear();
                response.supports_interrupt = false;
                response.supports_delegation = false;
                response.capabilities = None;
                capabilities_rejected = true;
                TargetCapabilitiesWire::PresentInvalid(CapabilityProjectionInvalid {
                    raw_present: true,
                    parse_error_kind: CapabilityParseErrorKind::ValidationFailed,
                    request_id: Some(response.request_id.clone()),
                })
            }
            TargetCapabilitiesWire::PresentInvalid(invalid) => {
                tracing::warn!(
                    environment_id,
                    request_id = %response.request_id,
                    instance_id,
                    parse_error_kind = ?invalid.parse_error_kind,
                    "target capability projection rejected: malformed wire payload"
                );
                response.interactions.clear();
                response.supports_interrupt = false;
                response.supports_delegation = false;
                response.capabilities = None;
                capabilities_rejected = true;
                TargetCapabilitiesWire::PresentInvalid(invalid)
            }
            TargetCapabilitiesWire::Absent => {
                response.capabilities = None;
                TargetCapabilitiesWire::Absent
            }
        };
        if missing_canonical || !valid_capabilities {
            if capabilities_rejected {
                self.set_instance_capabilities_blocked(environment_id, generation, instance_id);
            }
            tracing::warn!(
                environment_id,
                request_id = %response.request_id,
                instance_id,
                "target directory response content mismatch"
            );
            return Err(TargetError::Mismatch);
        }
        if !response.ok
            || capabilities_rejected
            || !self
                .daemon_capabilities(environment_id, generation)
                .is_ok_and(|caps| caps.bot_memory)
        {
            response.bot_memory_proof = None;
        }
        response.supports_bot_prompt &= response.ok
            && !capabilities_rejected
            && self
                .daemon_capabilities(environment_id, generation)
                .is_ok_and(|caps| caps.bot_prompt);
        Ok((
            generation,
            response,
            capabilities_wire,
            capabilities_rejected,
        ))
    }

    /// Send `check_directory` and normalize the response capabilities:
    /// - `ok` + valid projection for this exact instance/generation: kept;
    /// - capabilities present but invalid/malformed/cross-bound (regardless of
    ///   `response.ok`): the whole frame fails closed and the returned flag is
    ///   `true`;
    /// - capabilities omitted (legacy Daemon): compat fields are kept as-is.
    pub async fn check_directory(
        &self,
        environment_id: &str,
        instance_id: &str,
        directory: &str,
        expected_generation: u64,
        expected_system_account: &str,
    ) -> Result<(u64, TargetResponse, bool), TargetError> {
        let (generation, response, _wire, rejected) = self
            .check_directory_wire(
                environment_id,
                instance_id,
                directory,
                expected_generation,
                expected_system_account,
            )
            .await?;
        Ok((generation, response, rejected))
    }

    /// Replace the compat fields for one instance in the exact generation
    /// (legacy Daemon frames without `capabilities`). The stored projection
    /// and tool are preserved; reads intersect both.
    pub fn set_capabilities(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        interactions: Vec<String>,
        supports_interrupt: impl Into<Option<bool>>,
    ) {
        let _gate = self.lock_gate();
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = connections.get_mut(environment_id)
            && entry.accepts_capability_refresh(generation)
        {
            let record = entry
                .capabilities
                .entry(instance_id.to_owned())
                .or_default();
            if record.blocked {
                return;
            }
            record.interactions = interactions;
            record.supports_interrupt = supports_interrupt.into();
        }
    }

    /// Record the tool declared for an instance by a validated `list_instances`
    /// catalog so `absent` legacy Daemons can confirm the tool and projections
    /// can be cross-checked. If an instance is re-registered with a different
    /// tool, all directory snapshots for that instance are invalidated.
    pub fn set_instance_tool(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        tool: &str,
    ) {
        if !clowder_protocol::is_known_tool(tool) {
            return;
        }
        let _gate = self.lock_gate();
        let mut invalidate_dirs = false;
        {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = connections.get_mut(environment_id)
                && entry.generation == generation
            {
                let record = entry
                    .capabilities
                    .entry(instance_id.to_owned())
                    .or_default();
                if record
                    .catalog_tool
                    .as_deref()
                    .is_some_and(|existing| existing != tool)
                {
                    invalidate_dirs = true;
                }
                record.tool = Some(tool.to_owned());
                record.catalog_tool = Some(tool.to_owned());
            }
        }
        if invalidate_dirs {
            self.directory_catalog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .invalidate_instance(environment_id, generation, instance_id);
        }
    }

    /// Reconcile the `(environment_id, generation, instance_id)` tool cache
    /// from a full validated `list_instances` response. Removed or re-registered
    /// instances invalidate their cached tool and directory catalog snapshots.
    pub fn reconcile_instance_tool_catalog(
        &self,
        environment_id: &str,
        generation: u64,
        instances: &[(String, String)],
    ) {
        let _gate = self.lock_gate();
        let mut invalidated_instances: Vec<String> = Vec::new();
        {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = connections.get_mut(environment_id)
                && entry.generation == generation
            {
                let incoming: HashMap<&str, &str> = instances
                    .iter()
                    .filter(|(_, tool)| clowder_protocol::is_known_tool(tool))
                    .map(|(id, tool)| (id.as_str(), tool.as_str()))
                    .collect();
                for (inst_id, record) in entry.capabilities.iter_mut() {
                    match incoming.get(inst_id.as_str()) {
                        Some(&new_tool) => {
                            if record
                                .catalog_tool
                                .as_deref()
                                .is_some_and(|old| old != new_tool)
                            {
                                invalidated_instances.push(inst_id.clone());
                            }
                            record.tool = Some(new_tool.to_owned());
                            record.catalog_tool = Some(new_tool.to_owned());
                        }
                        None => {
                            if record.catalog_tool.take().is_some() {
                                invalidated_instances.push(inst_id.clone());
                            }
                        }
                    }
                }
                if !invalidated_instances.is_empty() {
                    entry.windows_probe = None;
                }
                for (inst_id, tool) in incoming {
                    let record = entry.capabilities.entry(inst_id.to_owned()).or_default();
                    record.tool = Some(tool.to_owned());
                    record.catalog_tool = Some(tool.to_owned());
                }
            }
        }
        if !invalidated_instances.is_empty() {
            let mut catalog = self
                .directory_catalog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for inst_id in invalidated_instances {
                catalog.invalidate_instance(environment_id, generation, &inst_id);
            }
        }
    }

    /// Evict the `list_instances` tool cache for one instance and invalidate
    /// any directory catalog pointers bound to it.
    pub fn evict_instance_tool_cache(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) {
        let _gate = self.lock_gate();
        {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = connections.get_mut(environment_id)
                && entry.generation == generation
                && let Some(record) = entry.capabilities.get_mut(instance_id)
            {
                record.catalog_tool = None;
            }
        }
        self.directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .invalidate_instance(environment_id, generation, instance_id);
    }

    /// Lookup the verified `list_instances` tool cache for `(env, generation, instance)`
    /// while caller already holds `generation_gate`.
    pub(crate) fn catalog_tool_for_instance_locked(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> Option<String> {
        if self.presence.current_generation(environment_id) != Some(generation) {
            return None;
        }
        let connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = connections
            .get(environment_id)
            .filter(|entry| entry.generation == generation)?;
        let record = entry.capabilities.get(instance_id)?;
        if record.blocked {
            return None;
        }
        record.catalog_tool.clone()
    }

    /// Lookup the verified `list_instances` tool cache for `(env, generation, instance)`.
    pub(crate) fn catalog_tool_for_instance(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> Option<String> {
        self.with_generation_gate(|| {
            self.catalog_tool_for_instance_locked(environment_id, generation, instance_id)
        })
    }

    /// Check whether a projection's tool conflicts with the registered/catalog
    /// tool recorded for `(env, generation, instance)` (even if the instance
    /// record is currently `blocked`).
    pub(crate) fn instance_tool_mismatches_projection(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        projection_tool: &str,
    ) -> bool {
        self.with_generation_gate(|| {
            if self.presence.current_generation(environment_id) != Some(generation) {
                return false;
            }
            let connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(record) = connections
                .get(environment_id)
                .filter(|entry| entry.generation == generation)
                .and_then(|entry| entry.capabilities.get(instance_id))
            else {
                return false;
            };
            record
                .catalog_tool
                .as_deref()
                .is_some_and(|tool| tool != projection_tool)
                || record
                    .tool
                    .as_deref()
                    .is_some_and(|tool| tool != projection_tool)
        })
    }

    /// Try to acquire one of the 64 global delegation probe concurrency permits.
    pub(crate) fn try_acquire_delegation_probe_permit(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.delegation_probe_semaphore)
            .try_acquire_owned()
            .ok()
    }

    /// Publish a validated directory catalog snapshot under `generation_gate`,
    /// advancing the monotonic revision. Fails closed (and writes an invalid
    /// pointer) if the connection generation changed or the snapshot/total budget
    /// is exceeded.
    #[cfg(test)]
    pub(crate) fn publish_directory_catalog_valid(
        &self,
        key: DirectoryCatalogKey,
        snapshot: DirectoryCatalogSnapshot,
    ) -> Result<u64, CatalogPublishError> {
        let _gate = self.lock_gate();
        if !self.is_generation_current_locked(&key.environment_id, key.connection_generation) {
            self.directory_catalog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .publish_invalid(key);
            return Err(CatalogPublishError::GenerationMismatch);
        }
        self.directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .publish_valid(key, snapshot)
    }

    /// Atomically publish a validated directory catalog snapshot AND update the
    /// same-generation instance capability record (`supports_delegation = true`)
    /// inside a single `generation_gate` critical section. Fails closed (writing
    /// an invalid pointer and never widening instance capabilities) if the
    /// generation changed, the projection/catalog tool mismatches, a
    /// `catalog_cache` tool was evicted/blocked concurrently, or the snapshot /
    /// total budget is exceeded.
    pub(crate) fn publish_directory_catalog_valid_with_capabilities(
        &self,
        key: DirectoryCatalogKey,
        snapshot: DirectoryCatalogSnapshot,
        interactions: Vec<String>,
        supports_interrupt: bool,
        projection: Option<TargetCapabilityProjection>,
    ) -> Result<u64, CatalogPublishError> {
        let projection_present = projection.is_some();
        let validated =
            validated_projection(projection, &key.instance_id, key.connection_generation);
        let _gate = self.lock_gate();
        if !self.is_generation_current_locked(&key.environment_id, key.connection_generation) {
            self.directory_catalog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .publish_invalid(key);
            return Err(CatalogPublishError::GenerationMismatch);
        }
        let capability_err = {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = connections
                .get_mut(&key.environment_id)
                .filter(|entry| entry.generation == key.connection_generation)
            else {
                drop(connections);
                self.directory_catalog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .publish_invalid(key);
                return Err(CatalogPublishError::GenerationMismatch);
            };
            if entry.daemon_capabilities.windows_direct_chat {
                true
            } else if projection_present && validated.is_none() {
                let record = entry
                    .capabilities
                    .entry(key.instance_id.clone())
                    .or_default();
                record.interactions.clear();
                record.supports_interrupt = Some(false);
                record.supports_delegation = Some(false);
                record.projection = None;
                record.blocked = true;
                true
            } else if let Some(proj) = validated.as_ref() {
                let tool_mismatch = entry.capabilities.get(&key.instance_id).is_some_and(|rec| {
                    rec.tool.as_deref().is_some_and(|tool| tool != proj.tool)
                        || rec
                            .catalog_tool
                            .as_deref()
                            .is_some_and(|tool| tool != proj.tool)
                });
                if tool_mismatch {
                    tracing::warn!(
                        environment_id = %key.environment_id,
                        instance_id = %key.instance_id,
                        "capability projection tool mismatches catalog instance tool"
                    );
                    let record = entry
                        .capabilities
                        .entry(key.instance_id.clone())
                        .or_default();
                    record.interactions.clear();
                    record.supports_interrupt = Some(false);
                    record.supports_delegation = Some(false);
                    record.projection = None;
                    record.blocked = true;
                    true
                } else {
                    false
                }
            } else if snapshot.tool_source == ResolvedTargetToolSource::CatalogCache {
                !entry.capabilities.get(&key.instance_id).is_some_and(|rec| {
                    !rec.blocked && rec.catalog_tool.as_deref() == Some(snapshot.tool.as_str())
                })
            } else {
                false
            }
        };
        if capability_err {
            self.directory_catalog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .publish_invalid(key);
            return Err(CatalogPublishError::CapabilityUnsupported);
        }

        let revision = self
            .directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .publish_valid(key.clone(), snapshot)?;

        {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = connections
                .get_mut(&key.environment_id)
                .filter(|entry| entry.generation == key.connection_generation)
            {
                let record = entry
                    .capabilities
                    .entry(key.instance_id.clone())
                    .or_default();
                record.interactions = interactions;
                record.supports_interrupt = Some(supports_interrupt);
                record.supports_delegation = Some(true);
                record.blocked = false;
                if let Some(tool) = validated.as_ref().map(|proj| proj.tool.clone())
                    && record.tool.is_none()
                {
                    record.tool = Some(tool);
                }
                record.projection = validated;
            }
        }
        Ok(revision)
    }

    /// Publish an invalid directory catalog pointer under `generation_gate`,
    /// advancing revision and clearing any cached value.
    pub(crate) fn publish_directory_catalog_invalid(&self, key: &DirectoryCatalogKey) -> u64 {
        let _gate = self.lock_gate();
        self.directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .publish_invalid(key.clone())
    }

    /// Atomically block the instance's capabilities AND publish an invalid
    /// directory catalog pointer inside a single `generation_gate` critical
    /// section (used for `PresentInvalid` and cross-tool projection rejection).
    pub(crate) fn publish_directory_catalog_invalid_and_block_instance(
        &self,
        key: &DirectoryCatalogKey,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> u64 {
        let _gate = self.lock_gate();
        {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = connections.get_mut(environment_id)
                && entry.generation == generation
            {
                let record = entry
                    .capabilities
                    .entry(instance_id.to_owned())
                    .or_default();
                record.interactions.clear();
                record.supports_interrupt = Some(false);
                record.supports_delegation = Some(false);
                record.projection = None;
                record.blocked = true;
            }
        }
        self.directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .publish_invalid(key.clone())
    }

    /// Atomically clear the instance's capabilities (preserving its registered
    /// `list_instances` tool cache) AND publish an invalid directory catalog
    /// pointer inside a single `generation_gate` critical section (used for
    /// failed probes such as `ModelUnavailable`, bad catalog, or transport
    /// mismatch).
    pub(crate) fn publish_directory_catalog_invalid_and_clear_instance(
        &self,
        key: &DirectoryCatalogKey,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> u64 {
        let _gate = self.lock_gate();
        {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = connections.get_mut(environment_id)
                && entry.generation == generation
            {
                entry.invalidate_pending_probes(instance_id);
                if let Some(record) = entry.capabilities.get_mut(instance_id) {
                    record.interactions.clear();
                    if record.blocked {
                        record.supports_interrupt = Some(false);
                        record.supports_delegation = Some(false);
                    } else {
                        record.supports_interrupt = None;
                        record.supports_delegation = None;
                    }
                    record.projection = None;
                }
                entry
                    .session_capabilities
                    .retain(|(session_instance, _), _| session_instance != instance_id);
            }
        }
        self.directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .publish_invalid(key.clone())
    }

    /// Atomically update instance capabilities with `supports_delegation = false`
    /// AND publish an invalid directory catalog pointer inside a single
    /// `generation_gate` critical section.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_directory_catalog_invalid_and_set_delegation_false(
        &self,
        key: &DirectoryCatalogKey,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        interactions: Vec<String>,
        supports_interrupt: bool,
        projection: Option<TargetCapabilityProjection>,
    ) -> u64 {
        let projection_present = projection.is_some();
        let validated = validated_projection(projection, instance_id, generation);
        let _gate = self.lock_gate();
        {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = connections.get_mut(environment_id)
                && entry.accepts_capability_refresh(generation)
            {
                let record = entry
                    .capabilities
                    .entry(instance_id.to_owned())
                    .or_default();
                let tool_mismatch = validated.as_ref().is_some_and(|proj| {
                    record.tool.as_deref().is_some_and(|tool| tool != proj.tool)
                        || record
                            .catalog_tool
                            .as_deref()
                            .is_some_and(|tool| tool != proj.tool)
                });
                if (projection_present && validated.is_none())
                    || tool_mismatch
                    || (!projection_present && record.blocked)
                {
                    record.interactions.clear();
                    record.supports_interrupt = Some(false);
                    record.supports_delegation = Some(false);
                    record.projection = None;
                    record.blocked = true;
                } else {
                    record.interactions = interactions;
                    record.supports_interrupt = Some(supports_interrupt);
                    record.supports_delegation = Some(false);
                    record.blocked = false;
                    if let Some(tool) = validated.as_ref().map(|proj| proj.tool.clone())
                        && record.tool.is_none()
                    {
                        record.tool = Some(tool);
                    }
                    record.projection = validated;
                }
            }
        }
        self.directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .publish_invalid(key.clone())
    }

    /// Atomically verify inside `generation_gate` that the current directory
    /// catalog pointer matches the probe outcome's key, revision, canonical
    /// directory, digest, selected member, tool, `supports_delegation`, all 8
    /// capability entries, and live generation/instance state (v0.5 §5.2).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verify_directory_catalog_locked(
        &self,
        key: &DirectoryCatalogKey,
        expected_revision: u64,
        expected_canonical: &str,
        expected_digest: &[u8; 32],
        selected_member: &CatalogModelMember,
        expected_tool: &str,
        expected_tool_source: ResolvedTargetToolSource,
        expected_capabilities: &ResolvedTargetCapabilities,
    ) -> Result<(), DirectoryCatalogVerifyError> {
        if !self.is_generation_current_locked(&key.environment_id, key.connection_generation) {
            return Err(DirectoryCatalogVerifyError::GenerationMismatch);
        }
        let (instance_blocked, instance_supports_delegation, catalog_tool) = {
            let connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = connections
                .get(&key.environment_id)
                .filter(|entry| entry.generation == key.connection_generation)
            else {
                return Err(DirectoryCatalogVerifyError::GenerationMismatch);
            };
            if entry.daemon_capabilities.windows_direct_chat {
                return Err(DirectoryCatalogVerifyError::CapabilityUnsupported);
            }
            let Some(record) = entry.capabilities.get(&key.instance_id) else {
                return Err(DirectoryCatalogVerifyError::CapabilityUnsupported);
            };
            (
                record.blocked,
                record.supports_delegation == Some(true),
                record.catalog_tool.clone(),
            )
        };
        if instance_blocked || !instance_supports_delegation {
            return Err(DirectoryCatalogVerifyError::CapabilityUnsupported);
        }
        match expected_tool_source {
            ResolvedTargetToolSource::CatalogCache => {
                if catalog_tool.as_deref() != Some(expected_tool) {
                    return Err(DirectoryCatalogVerifyError::CapabilityUnsupported);
                }
            }
            ResolvedTargetToolSource::Projection => {
                if catalog_tool
                    .as_deref()
                    .is_some_and(|cached| cached != expected_tool)
                {
                    return Err(DirectoryCatalogVerifyError::CapabilityUnsupported);
                }
            }
        }
        let catalog = self
            .directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(pointer) = catalog.pointers.get(key) else {
            return Err(DirectoryCatalogVerifyError::GenerationMismatch);
        };
        if pointer.revision != expected_revision
            || pointer.canonical_directory.as_deref() != Some(expected_canonical)
        {
            return Err(DirectoryCatalogVerifyError::GenerationMismatch);
        }
        let Some(snapshot) = pointer.value.as_ref() else {
            return Err(DirectoryCatalogVerifyError::GenerationMismatch);
        };
        if snapshot.revision != expected_revision
            || snapshot.canonical_directory != expected_canonical
            || snapshot.digest != *expected_digest
        {
            return Err(DirectoryCatalogVerifyError::GenerationMismatch);
        }
        if !snapshot.supports_delegation
            || snapshot.tool != expected_tool
            || snapshot.tool_source != expected_tool_source
            || snapshot.capabilities != *expected_capabilities
        {
            return Err(DirectoryCatalogVerifyError::CapabilityUnsupported);
        }
        if snapshot.members.binary_search(selected_member).is_err() {
            return Err(DirectoryCatalogVerifyError::ModelUnavailable);
        }
        Ok(())
    }

    /// Fail-closed delegation capability projection driven ONLY by live
    /// same-generation `check_directory` snapshots (never by `list_instances`).
    /// Returns `true` only when the generation is current, the instance is
    /// unblocked with `supports_delegation == Some(true)`, and at least one
    /// valid directory snapshot exists for `(environment_id, generation, instance_id)`
    /// with `supports_delegation == true`.
    pub(crate) fn instance_supports_delegation_from_directory_snapshots(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> bool {
        let _gate = self.lock_gate();
        if !self.is_generation_current_locked(environment_id, generation) {
            return false;
        }
        let instance_ok = {
            let connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            connections
                .get(environment_id)
                .filter(|entry| entry.generation == generation)
                .and_then(|entry| entry.capabilities.get(instance_id))
                .is_some_and(|record| !record.blocked && record.supports_delegation == Some(true))
        };
        if !instance_ok {
            return false;
        }
        let catalog = self
            .directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        catalog.pointers.iter().any(|(key, pointer)| {
            key.environment_id == environment_id
                && key.connection_generation == generation
                && key.instance_id == instance_id
                && pointer
                    .value
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.supports_delegation)
        })
    }

    /// Non-blocking probe used by lock-order tests to prove `generation_gate`
    /// is continuously held while SQLite `IMMEDIATE` executes.
    #[cfg(test)]
    pub(crate) fn is_generation_gate_locked(&self) -> bool {
        match self.generation_gate.try_lock() {
            Ok(_guard) => false,
            Err(std::sync::TryLockError::Poisoned(_)) => false,
            Err(std::sync::TryLockError::WouldBlock) => true,
        }
    }

    #[cfg(test)]
    pub(crate) fn directory_catalog_total_bytes(&self) -> usize {
        let _gate = self.lock_gate();
        self.directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .total_bytes
    }

    #[cfg(test)]
    pub(crate) fn directory_catalog_pointer_state(
        &self,
        key: &DirectoryCatalogKey,
    ) -> Option<(u64, Option<String>, bool)> {
        let _gate = self.lock_gate();
        let catalog = self
            .directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        catalog.pointers.get(key).map(|ptr| {
            (
                ptr.revision,
                ptr.canonical_directory.clone(),
                ptr.value.is_some(),
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn set_directory_catalog_total_budget_for_test(&self, max_bytes: usize) {
        let _gate = self.lock_gate();
        self.directory_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .max_total_bytes = max_bytes;
    }

    /// Full instance-level update from a `target_response` in the exact
    /// generation: compat fields plus the validated projection. An invalid,
    /// cross-bound or catalog-mismatched projection fails closed. Session-level
    /// records are kept: they can only narrow the new instance answer, never
    /// widen it.
    pub fn set_instance_capabilities(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        interactions: Vec<String>,
        supports_interrupt: bool,
        projection: Option<TargetCapabilityProjection>,
    ) {
        let projection_present = projection.is_some();
        let projection = validated_projection(projection, instance_id, generation);
        let _gate = self.lock_gate();
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = connections.get_mut(environment_id)
            && entry.accepts_capability_refresh(generation)
        {
            entry.invalidate_pending_probes(instance_id);
            let record = entry
                .capabilities
                .entry(instance_id.to_owned())
                .or_default();
            if projection_present && projection.is_none() {
                // Capabilities were present but failed binding/structural
                // validation: fail the whole record closed instead of trusting
                // the compat fields.
                record.interactions.clear();
                record.supports_interrupt = Some(false);
                record.supports_delegation = Some(false);
                record.projection = None;
                record.blocked = true;
                return;
            }
            // Cross-check the projection tool against the catalog record. A
            // mismatch is fail-closed: the projection is dropped, compat is
            // cleared and the catalog tool is never overwritten.
            let tool_mismatch = projection.as_ref().is_some_and(|projection| {
                record
                    .tool
                    .as_deref()
                    .is_some_and(|tool| tool != projection.tool)
            });
            if tool_mismatch {
                tracing::warn!(
                    environment_id,
                    instance_id,
                    "capability projection tool mismatches catalog instance tool"
                );
                record.interactions.clear();
                record.supports_interrupt = Some(false);
                record.supports_delegation = Some(false);
                record.projection = None;
                record.blocked = true;
                return;
            }
            record.interactions = interactions;
            record.supports_interrupt = Some(supports_interrupt);
            record.blocked = false;
            if let Some(tool) = projection
                .as_ref()
                .map(|projection| projection.tool.clone())
                && record.tool.is_none()
            {
                record.tool = Some(tool);
            }
            record.projection = projection;
        }
    }

    /// Record an explicit fail-closed instance answer (malformed or
    /// cross-bound capabilities-carrying frame): everything projects blocked.
    pub fn set_instance_capabilities_blocked(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) {
        let _gate = self.lock_gate();
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = connections.get_mut(environment_id)
            && entry.generation == generation
        {
            entry.invalidate_pending_probes(instance_id);
            let record = entry
                .capabilities
                .entry(instance_id.to_owned())
                .or_default();
            record.interactions.clear();
            record.supports_interrupt = Some(false);
            record.supports_delegation = Some(false);
            record.projection = None;
            record.blocked = true;
        }
    }

    /// Clear the instance record and every session record of that instance
    /// for the exact generation (probe failure/timeout/model-catalog failure).
    pub fn clear_instance_capabilities(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) {
        let _gate = self.lock_gate();
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = connections.get_mut(environment_id)
            && entry.generation == generation
        {
            entry.invalidate_pending_probes(instance_id);
            // Reset the capability answer but keep the catalog-registered tool
            // so a later cross-tool projection check still fails closed.
            if let Some(record) = entry.capabilities.get_mut(instance_id) {
                record.interactions.clear();
                record.supports_interrupt = None;
                record.supports_delegation = None;
                record.projection = None;
                record.blocked = false;
            }
            entry
                .session_capabilities
                .retain(|(session_instance, _), _| session_instance != instance_id);
        }
    }

    /// Ordinary probe-failure cleanup: reset the capability answer and session
    /// records but never unblock an existing fail-closed `blocked` marker.
    /// Only a fresh valid instance answer may unblock it.
    pub fn clear_instance_capabilities_keeping_blocked(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) {
        let _gate = self.lock_gate();
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = connections.get_mut(environment_id)
            && entry.generation == generation
        {
            if let Some(record) = entry.capabilities.get_mut(instance_id) {
                record.interactions.clear();
                if record.blocked {
                    record.supports_interrupt = Some(false);
                    record.supports_delegation = Some(false);
                } else {
                    record.supports_interrupt = None;
                    record.supports_delegation = None;
                }
                record.projection = None;
            }
            entry
                .session_capabilities
                .retain(|(session_instance, _), _| session_instance != instance_id);
        }
    }

    /// Session-level capability update from a `chat_ack` / `chat_sync_done`.
    /// `Scoped` stores the session-effective compat view and validated
    /// narrowing projection; an invalid projection or invalid interaction list
    /// fails closed to `Blocked`. The instance record is never touched.
    pub fn set_session_capabilities(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        session_id: &str,
        update: SessionCapabilityUpdate,
    ) {
        let _gate = self.lock_gate();
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = connections.get_mut(environment_id)
            && entry.generation == generation
        {
            let key = (instance_id.to_owned(), session_id.to_owned());
            if entry.daemon_capabilities.windows_direct_chat
                && matches!(update, SessionCapabilityUpdate::Scoped { .. })
            {
                entry.session_capabilities.remove(&key);
                return;
            }
            match update {
                SessionCapabilityUpdate::Clear => {
                    entry.session_capabilities.remove(&key);
                }
                SessionCapabilityUpdate::Blocked => {
                    entry.session_capabilities.insert(
                        key,
                        SessionCapabilities {
                            pending_probe: None,
                            interactions: None,
                            supports_interrupt: Some(false),
                            projection: None,
                            blocked: true,
                        },
                    );
                }
                SessionCapabilityUpdate::Scoped {
                    interactions,
                    supports_interrupt,
                    projection,
                } => {
                    if !valid_interaction_capabilities(&interactions) {
                        entry.session_capabilities.insert(
                            key,
                            SessionCapabilities {
                                blocked: true,
                                ..SessionCapabilities::default()
                            },
                        );
                        return;
                    }
                    let validated = match projection {
                        Some(projection) => {
                            match validated_projection(Some(projection), instance_id, generation) {
                                Some(projection) => Some(projection),
                                None => {
                                    // Capabilities were present but failed
                                    // validation: fail closed for this session.
                                    entry.session_capabilities.insert(
                                        key,
                                        SessionCapabilities {
                                            blocked: true,
                                            ..SessionCapabilities::default()
                                        },
                                    );
                                    return;
                                }
                            }
                        }
                        None => None,
                    };
                    // Cross-check the session projection tool against the
                    // catalog-registered instance tool; a mismatch fails the
                    // session closed.
                    let catalog_tool = entry
                        .capabilities
                        .get(instance_id)
                        .and_then(|record| record.tool.clone());
                    if validated.as_ref().is_some_and(|projection| {
                        catalog_tool
                            .as_deref()
                            .is_some_and(|tool| tool != projection.tool)
                    }) {
                        entry.session_capabilities.insert(
                            key,
                            SessionCapabilities {
                                blocked: true,
                                ..SessionCapabilities::default()
                            },
                        );
                        return;
                    }
                    entry.session_capabilities.insert(
                        key,
                        SessionCapabilities {
                            pending_probe: None,
                            interactions: Some(interactions),
                            supports_interrupt: Some(supports_interrupt),
                            projection: validated,
                            blocked: false,
                        },
                    );
                }
            }
        }
    }

    // Reserve before sending. A later sync, failed target check, new session
    // projection or disconnect invalidates the slot even during a slow probe.
    pub(crate) fn update_pending_probe(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        session_id: &str,
        update: PendingProbeUpdate<'_>,
    ) -> bool {
        let _gate = self.lock_gate();
        let mut connections = self.connections.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = connections
            .get_mut(environment_id)
            .filter(|e| e.accepts_capability_refresh(generation))
        else {
            return false;
        };
        let key = (instance_id.to_owned(), session_id.to_owned());
        let session = entry.session_capabilities.entry(key).or_default();
        match update {
            PendingProbeUpdate::Reserve(group, turn) => {
                let record = entry
                    .capabilities
                    .entry(instance_id.to_owned())
                    .or_default();
                if (!record.recovery_superseded || group.selection.is_some())
                    && !record.blocked
                    && record
                        .interaction_source(Some(session))
                        .projection
                        .is_none()
                    && record.interactions.is_empty()
                    && session.allows_pending(turn)
                {
                    session.pending_probe = Some(Box::new(PendingProbeSlot {
                        group: group.clone(),
                        request_id: turn.request_id.clone(),
                        capabilities: InstanceCapabilities::default(),
                    }));
                } else {
                    return false;
                }
            }
            PendingProbeUpdate::Invalidate => session.pending_probe = None,
            PendingProbeUpdate::Confirm(group, response) => {
                let Some(slot) = session
                    .pending_probe
                    .as_deref_mut()
                    .filter(|slot| Arc::ptr_eq(&slot.group, group))
                else {
                    return false;
                };
                let record = &mut slot.capabilities;
                let Some(projection) = response.capabilities.as_ref() else {
                    return false;
                };
                if session
                    .projection
                    .as_ref()
                    .is_some_and(|scope| scope.tool != projection.tool)
                {
                    return false;
                }
                // Only a checked target may supply interaction evidence. Never
                // publish stop or delegation capabilities from this path.
                let mut scoped =
                    TargetCapabilityProjection::blocked(&projection.tool, instance_id, generation);
                scoped.interactions = projection.interactions.clone();
                scoped.supports_permission_reject_message =
                    projection.supports_permission_reject_message;
                record.interactions = response.interactions.clone();
                record.tool = Some(projection.tool.clone());
                record.projection = Some(scoped);
            }
        }
        true
    }

    /// Drop every session-level record of one instance.
    pub fn clear_session_capabilities(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) {
        let _gate = self.lock_gate();
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = connections.get_mut(environment_id)
            && entry.generation == generation
        {
            entry.invalidate_pending_probes(instance_id);
            entry
                .session_capabilities
                .retain(|(session_instance, _), _| session_instance != instance_id);
        }
    }

    pub fn set_interaction_capabilities(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        capabilities: Vec<String>,
    ) {
        let _gate = self.lock_gate();
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = connections.get_mut(environment_id)
            && entry.accepts_capability_refresh(generation)
        {
            let record = entry
                .capabilities
                .entry(instance_id.to_owned())
                .or_default();
            if record.blocked {
                return;
            }
            record.interactions = capabilities;
        }
    }

    pub fn set_interrupt_capability(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        supports_interrupt: bool,
    ) {
        let _gate = self.lock_gate();
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = connections.get_mut(environment_id)
            && entry.accepts_capability_refresh(generation)
        {
            let record = entry
                .capabilities
                .entry(instance_id.to_owned())
                .or_default();
            if record.blocked {
                return;
            }
            record.supports_interrupt = Some(supports_interrupt);
        }
    }

    fn session_effective_for(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        session_id: Option<&str>,
    ) -> (Vec<String>, Option<bool>) {
        let _gate = self.lock_gate();
        let connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = connections
            .get(environment_id)
            .filter(|entry| entry.generation == generation)
        else {
            return (Vec::new(), None);
        };
        let record = entry
            .capabilities
            .get(instance_id)
            .cloned()
            .unwrap_or_default();
        let session = session_id.and_then(|session_id| {
            entry
                .session_capabilities
                .get(&(instance_id.to_owned(), session_id.to_owned()))
        });
        record.session_effective(session, entry.daemon_capabilities)
    }

    /// Effective compat interaction kinds at the instance level (no session
    /// narrowing): the stored compat list narrowed by the stored projection.
    pub fn interaction_capabilities(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> Vec<String> {
        self.session_effective_for(environment_id, generation, instance_id, None)
            .0
    }

    /// Return the interrupt declaration for this exact connection generation.
    /// `None` means unknown (unconfirmed, blocked projection or blocked record).
    pub fn interrupt_capability(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> Option<bool> {
        self.session_effective_for(environment_id, generation, instance_id, None)
            .1
    }

    /// Fail closed for both an explicit unsupported declaration and a new
    /// generation whose interrupt capability has not been confirmed.
    pub fn supports_interrupt(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> bool {
        self.interrupt_capability(environment_id, generation, instance_id) == Some(true)
    }

    /// Record the delegation capability bit for one instance in the exact
    /// generation. A `blocked` instance record always stays fail-closed.
    pub fn set_delegation_capability(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        supports_delegation: bool,
    ) {
        let _gate = self.lock_gate();
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = connections.get_mut(environment_id)
            && entry.accepts_capability_refresh(generation)
        {
            let record = entry
                .capabilities
                .entry(instance_id.to_owned())
                .or_default();
            if record.blocked {
                return;
            }
            record.supports_delegation = Some(supports_delegation);
        }
    }

    /// Return the delegation capability declaration for this exact connection
    /// generation. `None` means unprobed/offline; `Some(false)` means explicit
    /// unsupported or `blocked`.
    pub fn delegation_capability(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> Option<bool> {
        let _gate = self.lock_gate();
        let connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = connections
            .get(environment_id)
            .filter(|entry| entry.generation == generation)?;
        if entry.daemon_capabilities.windows_direct_chat {
            return Some(false);
        }
        let record = entry.capabilities.get(instance_id)?;
        if record.blocked {
            return Some(false);
        }
        record.supports_delegation
    }

    /// Fail-closed delegation gate: returns `true` only when the exact
    /// generation record is unblocked and explicitly declared `Some(true)`.
    pub fn supports_delegation(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> bool {
        self.delegation_capability(environment_id, generation, instance_id) == Some(true)
    }

    /// Variant of [`Self::supports_delegation`] for callers already holding
    /// `generation_gate` via [`Self::with_generation_gate`].
    #[cfg(test)]
    pub(crate) fn supports_delegation_locked(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> bool {
        let connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = connections
            .get(environment_id)
            .filter(|entry| entry.generation == generation)
        else {
            return false;
        };
        let Some(record) = entry.capabilities.get(instance_id) else {
            return false;
        };
        !record.blocked && record.supports_delegation == Some(true)
    }

    pub(crate) fn is_delegation_submit_active_locked(
        &self,
        environment_id: &str,
        generation: u64,
        child_request_id: &str,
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
            .delegation_submit_pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(child_request_id)
            .is_some_and(DelegationSubmitPendingRequest::is_active)
    }

    pub fn complete_delegation_submit(
        &self,
        pending: &DelegationSubmitPendingMap,
        ack: DelegationSubmitAck,
    ) -> bool {
        self.route_delegation_submit_ack(pending, ack).is_some()
    }

    /// The reader must wait for settlement before consuming another frame.
    /// Dropping the submit future also drops the signal, unblocking the reader.
    pub(crate) fn route_delegation_submit_ack(
        &self,
        pending: &DelegationSubmitPendingMap,
        ack: DelegationSubmitAck,
    ) -> Option<oneshot::Receiver<()>> {
        if !validate_delegation_submit_ack(&ack) {
            return None;
        }
        let _gate = self.lock_gate();
        let mut guard = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.get(&ack.child_request_id)?;
        if entry.expected_delegation_id != ack.delegation_id
            || entry.expected_child_session_id != ack.child_session_id
            || entry.expected_environment_id != ack.environment_id
            || entry.expected_generation != ack.connection_generation
            || !entry.is_active()
        {
            return None;
        }
        let entry = guard.remove(&ack.child_request_id)?;
        let (settled, receipt) = oneshot::channel();
        entry.sender.send((ack, settled)).ok()?;
        Some(receipt)
    }

    pub async fn send_delegation_submit(
        &self,
        submit: DelegationSubmit,
    ) -> Result<DelegationSubmitAck, TargetError> {
        self.send_delegation_submit_and_settle(submit, |_| ())
            .await
            .map(|(ack, ())| ack)
    }

    /// Settlement runs synchronously under the generation gate. It must not
    /// re-enter the broker or depend on any subsequent Daemon traffic.
    pub(crate) async fn send_delegation_submit_and_settle<T>(
        &self,
        submit: DelegationSubmit,
        settle: impl FnOnce(&DelegationSubmitAck) -> T,
    ) -> Result<(DelegationSubmitAck, T), TargetError> {
        if validate_delegation_submit(&submit).is_err() {
            return Err(TargetError::InvalidResponse);
        }
        let environment_id = submit.environment_id.clone();
        let expected_generation = submit.connection_generation;
        let child_request_id = submit.child_request_id.clone();
        let (sender, mut receiver) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (pending, registration_id, deadline) = {
            let _gate = self.lock_gate();
            if self.presence.current_generation(&environment_id) != Some(expected_generation) {
                return Err(TargetError::GenerationMismatch);
            }
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(&environment_id) else {
                return Err(TargetError::Unavailable);
            };
            if entry.generation != expected_generation {
                return Err(TargetError::GenerationMismatch);
            }
            if entry.daemon_capabilities.windows_direct_chat {
                return Err(TargetError::Mismatch);
            }
            if submit.manual_interactions && !entry.daemon_capabilities.delegation_interactions {
                return Err(TargetError::Mismatch);
            }
            let mut waiters = entry
                .delegation_submit_pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if waiters.contains_key(&child_request_id) {
                return Err(TargetError::Unavailable);
            }
            let registration_id = next_registration_id();
            let deadline = tokio::time::Instant::now() + self.timeout;
            waiters.insert(
                child_request_id.clone(),
                DelegationSubmitPendingRequest {
                    deadline,
                    registration_id: registration_id.clone(),
                    sender,
                    expected_delegation_id: submit.delegation_id.clone(),
                    expected_child_session_id: submit.child_session_id.clone(),
                    expected_environment_id: environment_id.clone(),
                    expected_generation,
                    cancel: cancel_tx,
                },
            );
            drop(waiters);
            let serialized =
                serde_json::to_string(&submit).map_err(|_| TargetError::InvalidResponse)?;
            if entry
                .delegation_submit_outbound
                .send(DelegationSubmitOutbound {
                    delegation_id: submit.delegation_id.clone(),
                    child_request_id: child_request_id.clone(),
                    generation: expected_generation,
                    payload: serialized,
                    cancelled: cancel_rx,
                })
                .is_err()
            {
                let mut waiters = entry
                    .delegation_submit_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = waiters.remove(&child_request_id) {
                    let _ = entry.cancel.send(true);
                }
                return Err(TargetError::Unavailable);
            }
            (
                Arc::clone(&entry.delegation_submit_pending),
                registration_id,
                deadline,
            )
        };
        struct DelegationSubmitGuard {
            gate: Arc<Mutex<()>>,
            pending: DelegationSubmitPendingMap,
            child_request_id: String,
            registration_id: String,
        }
        impl Drop for DelegationSubmitGuard {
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
                        .get(&self.child_request_id)
                        .is_some_and(|entry| entry.registration_id == self.registration_id)
                    {
                        waiters.remove(&self.child_request_id)
                    } else {
                        None
                    }
                };
                if let Some(entry) = removed {
                    let _ = entry.cancel.send(true);
                }
            }
        }
        let _guard = DelegationSubmitGuard {
            gate: Arc::clone(&self.generation_gate),
            pending,
            child_request_id,
            registration_id,
        };
        let (ack, settled) = match tokio::time::timeout_at(deadline, &mut receiver).await {
            Ok(result) => result.map_err(|_| TargetError::Unavailable)?,
            // A timely ACK can win the gate between polling the receiver and
            // the timer. Only the router checks arrival time, never the waiter.
            Err(_) => self
                .with_generation_gate(|| receiver.try_recv())
                .map_err(|_| TargetError::Timeout)?,
        };
        let result = self
            .with_generation_current(&environment_id, expected_generation, || {
                let result = settle(&ack);
                // Install the session-specific narrowing before unblocking the
                // reader. Its very next frame may already be the first prompt.
                if submit.manual_interactions
                    && ack.ok
                    && ack.supports_delegation
                    && valid_interaction_capabilities(&ack.interactions)
                    && let Some(entry) = self
                        .connections
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_mut(&environment_id)
                {
                    let key = (submit.instance_id, submit.child_session_id);
                    entry
                        .delegation_requests
                        .insert(key.clone(), submit.child_request_id);
                    entry.session_capabilities.insert(
                        key,
                        SessionCapabilities {
                            interactions: Some(ack.interactions.clone()),
                            supports_interrupt: Some(ack.supports_interrupt),
                            ..SessionCapabilities::default()
                        },
                    );
                }
                result
            })
            .ok_or(TargetError::GenerationMismatch)?;
        let _ = settled.send(());
        Ok((ack, result))
    }

    pub(crate) fn finish_delegated_turn(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        session_id: &str,
        request_id: &str,
    ) {
        let _gate = self.lock_gate();
        let mut connections = self.connections.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = connections
            .get_mut(environment_id)
            .filter(|e| e.generation == generation)
        {
            let key = (instance_id.to_owned(), session_id.to_owned());
            if entry
                .delegation_requests
                .get(&key)
                .is_some_and(|bound| bound == request_id)
            {
                entry.delegation_requests.remove(&key);
            }
        }
    }

    pub(crate) fn is_delegation_cancel_active_locked(
        &self,
        environment_id: &str,
        generation: u64,
        wait_key: &str,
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
            .delegation_cancel_pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(wait_key)
            .is_some_and(|pending| !pending.sender.is_closed())
    }

    pub fn complete_delegation_cancel(
        &self,
        pending: &DelegationCancelPendingMap,
        ack: DelegationCancelAck,
    ) -> bool {
        if !validate_delegation_cancel_ack(&ack) {
            return false;
        }
        let wait_key = delegation_cancel_wait_key(&ack.cancel_id, &ack.delegation_id);
        let _gate = self.lock_gate();
        let mut guard = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = guard.get(&wait_key).is_some_and(|entry| {
            entry.expected_cancel_id == ack.cancel_id
                && entry.expected_delegation_id == ack.delegation_id
                && entry.expected_environment_id == ack.environment_id
                && entry.expected_generation == ack.connection_generation
        });
        if !matches {
            return false;
        }
        guard
            .remove(&wait_key)
            .is_some_and(|entry| entry.sender.send(ack).is_ok())
    }

    pub async fn send_delegation_cancel(
        &self,
        cancel: DelegationCancel,
    ) -> Result<DelegationCancelAck, TargetError> {
        if validate_delegation_cancel(&cancel).is_err() {
            return Err(TargetError::InvalidResponse);
        }
        let environment_id = cancel.environment_id.clone();
        let expected_generation = cancel.connection_generation;
        let wait_key = delegation_cancel_wait_key(&cancel.cancel_id, &cancel.delegation_id);
        let (sender, mut receiver) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (pending, registration_id) = {
            let _gate = self.lock_gate();
            if self.presence.current_generation(&environment_id) != Some(expected_generation) {
                return Err(TargetError::GenerationMismatch);
            }
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(&environment_id) else {
                return Err(TargetError::Unavailable);
            };
            if entry.generation != expected_generation {
                return Err(TargetError::GenerationMismatch);
            }
            if entry.daemon_capabilities.windows_direct_chat {
                return Err(TargetError::Mismatch);
            }
            let mut waiters = entry
                .delegation_cancel_pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if waiters.contains_key(&wait_key) {
                return Err(TargetError::Unavailable);
            }
            let registration_id = next_registration_id();
            waiters.insert(
                wait_key.clone(),
                DelegationCancelPendingRequest {
                    registration_id: registration_id.clone(),
                    sender,
                    expected_cancel_id: cancel.cancel_id.clone(),
                    expected_delegation_id: cancel.delegation_id.clone(),
                    expected_environment_id: environment_id.clone(),
                    expected_generation,
                    cancel: cancel_tx,
                },
            );
            drop(waiters);
            let serialized =
                serde_json::to_string(&cancel).map_err(|_| TargetError::InvalidResponse)?;
            if entry
                .delegation_cancel_outbound
                .send(DelegationCancelOutbound {
                    cancel_id: cancel.cancel_id.clone(),
                    delegation_id: cancel.delegation_id.clone(),
                    generation: expected_generation,
                    payload: serialized,
                    cancelled: cancel_rx,
                })
                .is_err()
            {
                let mut waiters = entry
                    .delegation_cancel_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = waiters.remove(&wait_key) {
                    let _ = entry.cancel.send(true);
                }
                return Err(TargetError::Unavailable);
            }
            (
                Arc::clone(&entry.delegation_cancel_pending),
                registration_id,
            )
        };
        struct DelegationCancelGuard {
            gate: Arc<Mutex<()>>,
            pending: DelegationCancelPendingMap,
            wait_key: String,
            registration_id: String,
        }
        impl Drop for DelegationCancelGuard {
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
                        .get(&self.wait_key)
                        .is_some_and(|entry| entry.registration_id == self.registration_id)
                    {
                        waiters.remove(&self.wait_key)
                    } else {
                        None
                    }
                };
                if let Some(entry) = removed {
                    let _ = entry.cancel.send(true);
                }
            }
        }
        let _guard = DelegationCancelGuard {
            gate: Arc::clone(&self.generation_gate),
            pending,
            wait_key,
            registration_id,
        };
        match tokio::time::timeout(self.timeout, &mut receiver).await {
            Ok(Ok(ack)) => {
                if self.is_generation_current(&environment_id, expected_generation) {
                    Ok(ack)
                } else {
                    Err(TargetError::GenerationMismatch)
                }
            }
            Ok(Err(_)) => Err(TargetError::Unavailable),
            Err(_) => Err(TargetError::Timeout),
        }
    }

    pub fn supports_interaction(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        kind: clowder_protocol::InteractionKind,
    ) -> bool {
        self.interaction_capabilities(environment_id, generation, instance_id)
            .iter()
            .any(|capability| capability == kind.as_str())
    }

    /// Session-effective interrupt gate: instance compat/projection narrowed
    /// by the session record, identical to `session_capabilities_view`.
    pub fn supports_interrupt_for_session(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        session_id: Option<&str>,
    ) -> bool {
        self.session_effective_for(environment_id, generation, instance_id, session_id)
            .1
            == Some(true)
    }

    /// Session-effective interaction gate.
    pub fn supports_interaction_for_session(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        session_id: Option<&str>,
        kind: clowder_protocol::InteractionKind,
    ) -> bool {
        self.session_effective_for(environment_id, generation, instance_id, session_id)
            .0
            .iter()
            .any(|capability| capability == kind.as_str())
    }

    /// Whether a confirmed instance-level capability record exists for the
    /// exact generation. A tool hint recorded by the catalog listing alone is
    /// not a capability answer.
    pub fn has_instance_capabilities(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> bool {
        let _gate = self.lock_gate();
        let connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        connections
            .get(environment_id)
            .filter(|entry| entry.generation == generation)
            .and_then(|entry| entry.capabilities.get(instance_id))
            .is_some_and(|record| record.is_confirmed())
    }

    /// Effective projection for `(instance_id, session_id)` in the exact
    /// generation: the instance-level projection narrowed by the session
    /// record, or all `blocked` when nothing is recorded.
    pub fn capability_projection(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        session_id: Option<&str>,
    ) -> TargetCapabilityProjection {
        let _gate = self.lock_gate();
        let connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = connections
            .get(environment_id)
            .filter(|entry| entry.generation == generation)
        else {
            return TargetCapabilityProjection::blocked("unknown", instance_id, generation);
        };
        let record = entry
            .capabilities
            .get(instance_id)
            .cloned()
            .unwrap_or_default();
        let session = session_id.and_then(|session_id| {
            entry
                .session_capabilities
                .get(&(instance_id.to_owned(), session_id.to_owned()))
        });
        record.effective_projection(instance_id, generation, session)
    }

    /// HTTP view for `GET /api/sessions/{id}`: compat fields plus the nested
    /// projection (`None` when no confirmed instance-level record exists).
    /// Compat fields and gates share the same `session_effective` semantics.
    pub fn session_capabilities_view(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
        session_id: Option<&str>,
    ) -> SessionTargetCapabilitiesView {
        let _gate = self.lock_gate();
        let connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut unconfirmed = Vec::new();
        let mut delegation_request = None;
        let (projection, interactions, interrupt_capability) = match connections
            .get(environment_id)
            .filter(|entry| entry.generation == generation)
        {
            Some(entry) => {
                let record = entry
                    .capabilities
                    .get(instance_id)
                    .cloned()
                    .unwrap_or_default();
                let session = session_id.and_then(|session_id| {
                    entry
                        .session_capabilities
                        .get(&(instance_id.to_owned(), session_id.to_owned()))
                });
                delegation_request = session_id.and_then(|id| {
                    entry
                        .delegation_requests
                        .get(&(instance_id.to_owned(), id.to_owned()))
                        .cloned()
                });
                let source = record.interaction_source(session);
                if !entry.daemon_capabilities.windows_direct_chat
                    && !source.blocked
                    && source.projection.is_none()
                    && source.interactions.is_empty()
                    && !session.is_some_and(|scope| scope.blocked)
                {
                    unconfirmed = vec!["permission".into(), "question".into()];
                    if let Some(scope) = session {
                        scope.narrow_interactions(&mut unconfirmed);
                    }
                }
                let (interactions, interrupt_capability) =
                    record.session_effective(session, entry.daemon_capabilities);
                (
                    record.effective_projection(instance_id, generation, session),
                    interactions,
                    interrupt_capability,
                )
            }
            None => (
                TargetCapabilityProjection::blocked("unknown", instance_id, generation),
                Vec::new(),
                None,
            ),
        };
        SessionTargetCapabilitiesView {
            delegation_request,
            unconfirmed,
            interactions,
            supports_interrupt: interrupt_capability == Some(true),
            interrupt_capability: interrupt_capability_label(interrupt_capability),
            capabilities: projection,
        }
    }

    /// HTTP view for `POST .../target/check`: always carries a projection
    /// (`blocked` when nothing is recorded for the generation).
    pub fn target_capabilities_view(
        &self,
        environment_id: &str,
        generation: u64,
        instance_id: &str,
    ) -> SessionTargetCapabilitiesView {
        self.session_capabilities_view(environment_id, generation, instance_id, None)
    }

    async fn request_wire(
        &self,
        environment_id: &str,
        action: &str,
        target: Option<(&str, &str)>,
        expected_generation: Option<u64>,
        expected_system_account: String,
        pending_probe: Option<PendingProbeCheck<'_>>,
    ) -> Result<(u64, TargetResponseWire), TargetError> {
        let request_id = format!("tgt_{}", &auth::generate_token()[..20]);
        let request = TargetRequest {
            message_type: TARGET_REQUEST_TYPE.to_owned(),
            request_id: request_id.clone(),
            environment_id: environment_id.to_owned(),
            action: action.to_owned(),
            instance_id: target.map(|(instance, _)| instance.to_owned()),
            directory: target.map(|(_, directory)| directory.to_owned()),
            expected_system_account: Some(expected_system_account),
        };
        let serialized =
            serde_json::to_string(&request).map_err(|_| TargetError::InvalidResponse)?;
        let (sender, mut receiver) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (pending, generation, registration_id, cancel_outbound, conn_permit, global_permit) = {
            // Registration of the waiter and enqueue happen under the shared
            // generation gate and connection-table lock. Presence and Broker
            // cannot disagree here, and replacement/unregister cannot interleave.
            // Offline/generation checks always run before concurrency permits.
            let _gate = self.lock_gate();
            let presence_generation = self.presence.current_generation(environment_id);
            if let Some(expected) = expected_generation
                && presence_generation != Some(expected)
            {
                return Err(TargetError::GenerationMismatch);
            }
            // Refresh the inbox under the same generation gate as enqueue.
            // Release the database before locking the connection table.
            let active = if let Some(ref check) = pending_probe {
                Some((
                    check.group,
                    (check.active_requests)().ok_or(TargetError::Unavailable)?,
                ))
            } else {
                None
            };
            let mut guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get_mut(environment_id) else {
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
            if let Some((group, requests)) = active
                && !entry.session_capabilities.iter().any(|((_, id), session)| {
                    session.pending_probe.as_ref().is_some_and(|slot| {
                        Arc::ptr_eq(&slot.group, group)
                            && requests.get(id).is_some_and(|turn| {
                                turn.request_id == slot.request_id && session.allows_pending(turn)
                            })
                    })
                })
            {
                return Err(TargetError::Unavailable);
            }
            if entry.daemon_capabilities.windows_direct_chat
                && let Some((instance, directory)) = target
                && (pending_probe.is_some()
                    || !entry.windows_open_code(instance)
                    || !clowder_protocol::is_windows_direct_chat_directory(directory))
            {
                return Err(TargetError::Mismatch);
            }
            let connection_generation = entry.generation;
            let global_permit = match Arc::clone(&self.global_in_flight).try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    tracing::warn!(
                        environment_id,
                        action,
                        connection_generation,
                        reason = "global_concurrency_limit",
                        "target request rejected by capacity limit"
                    );
                    return Err(TargetError::ConcurrencyLimit);
                }
            };
            let lane_semaphore = if action == TARGET_ACTION_LIST_INSTANCES {
                Arc::clone(&entry.list_in_flight)
            } else {
                Arc::clone(&entry.check_in_flight)
            };
            let conn_permit = match lane_semaphore.try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    tracing::warn!(
                        environment_id,
                        action,
                        connection_generation,
                        reason = "connection_concurrency_limit",
                        "target request rejected by capacity limit"
                    );
                    return Err(TargetError::ConcurrencyLimit);
                }
            };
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
                        dispatched: false,
                    },
                );
            }
            let queued = TargetOutbound {
                request_id: request_id.clone(),
                generation: entry.generation,
                payload: serialized,
                cancelled: cancel_rx,
            };
            match entry.outbound.try_send(queued) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    let mut waiters = entry
                        .pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(entry) = waiters.remove(&request_id) {
                        let _ = entry.cancel.send(true);
                    }
                    tracing::warn!(
                        environment_id,
                        action,
                        connection_generation,
                        reason = "outbound_queue_full",
                        "target request rejected by capacity limit"
                    );
                    return Err(TargetError::ConcurrencyLimit);
                }
                Err(TrySendError::Closed(_)) => {
                    let mut waiters = entry
                        .pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(entry) = waiters.remove(&request_id) {
                        let _ = entry.cancel.send(true);
                    }
                    return Err(TargetError::Unavailable);
                }
            }
            if entry.daemon_capabilities.windows_direct_chat && target.is_some() {
                entry.windows_probe = Some(WindowsProbe::Pending(request_id.clone()));
            }
            (
                Arc::clone(&entry.pending),
                entry.generation,
                registration_id,
                entry.target_cancel_outbound.clone(),
                conn_permit,
                global_permit,
            )
        };
        let _pending_guard = PendingRequestGuard {
            gate: Arc::clone(&self.generation_gate),
            pending: Arc::clone(&pending),
            request_id: request_id.clone(),
            registration_id,
            environment_id: environment_id.to_owned(),
            action: action.to_owned(),
            generation,
            cancel_outbound,
            _conn_permit: conn_permit,
            _global_permit: global_permit,
        };
        tracing::info!(
            request_id = %request_id,
            environment_id,
            action,
            "target request dispatched"
        );
        // Borrow the receiver so cancellation cleanup and receiver lifetime stay
        // ordered around the same guard/gate critical section.
        let wire = match tokio::time::timeout(self.timeout, &mut receiver).await {
            Ok(Ok(wire)) => wire,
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
        let response = &wire.response;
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
        Ok((generation, wire))
    }

    pub(crate) fn is_generation_current_locked(
        &self,
        environment_id: &str,
        generation: u64,
    ) -> bool {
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
        let capabilities_valid = valid_interaction_capabilities(&ack.interactions);
        match (ack.ok, ack.error.as_deref()) {
            (true, None) => capabilities_valid,
            (false, Some(error)) => {
                capabilities_valid
                    && ack.interactions.is_empty()
                    && matches!(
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
                            | "capability_unsupported"
                            | "request_conflict"
                            | "request_in_progress"
                            | "request_unverified"
                            | "session_mismatch"
                            | "session_binding_changed"
                            | "session_not_owned"
                            | "session_mapping_missing"
                            | "invalid_request"
                            | "query_failed"
                    )
            }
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
            if !entry.permits_chat_directory(&submit.instance_id, &submit.directory) {
                return Err(TargetError::Mismatch);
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
        let mut ack = match tokio::time::timeout(self.timeout, &mut receiver).await {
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
        // Distinguish a legacy ack (no `capabilities` field) from a current
        // one that carries the tri-state projection. A capabilities-carrying
        // ack whose projection fails validation fails closed as a whole frame
        // (compat cleared, session blocked) instead of falling back to compat.
        let raw_capabilities = ack.capabilities.take();
        let mut session_update: Option<SessionCapabilityUpdate> = None;
        if ack.ok && raw_capabilities.is_some() {
            let update = match raw_capabilities {
                Some(projection)
                    if validate_target_capability_projection(
                        &projection,
                        &submit.instance_id,
                        generation,
                    ) =>
                {
                    ack.capabilities = Some(projection.clone());
                    SessionCapabilityUpdate::Scoped {
                        interactions: ack.interactions.clone(),
                        supports_interrupt: ack.supports_interrupt,
                        projection: Some(projection),
                    }
                }
                _ => {
                    tracing::warn!(
                        request_id = %request_id,
                        environment_id,
                        "chat ack capability projection rejected: fail-closed frame"
                    );
                    ack.interactions.clear();
                    ack.supports_interrupt = false;
                    ack.capabilities = None;
                    SessionCapabilityUpdate::Blocked
                }
            };
            session_update = Some(update);
        }
        let caps = self
            .daemon_capabilities(environment_id, generation)
            .map_err(|_| TargetError::Unavailable)?;
        if caps.windows_direct_chat {
            ack.interactions.clear();
            ack.supports_interrupt = false;
            ack.capabilities = None;
            return Ok((generation, ack));
        }
        if ack.ok {
            if let Some(update) = session_update {
                // Current Daemon: the compat view and projection are
                // session-effective and scoped to the bound session only; the
                // instance record and other sessions are untouched.
                self.set_session_capabilities(
                    environment_id,
                    generation,
                    &submit.instance_id,
                    &submit.session_id,
                    update,
                );
            } else {
                // Legacy Daemon without `capabilities`: keep the historical
                // instance-level compat semantics (an empty interaction list
                // does not erase a previously confirmed instance interaction
                // set; `supports_interrupt` always refreshes, ADR-0018). The
                // session-scoped fail-closed rules only apply to
                // capabilities-carrying frames above.
                if !ack.interactions.is_empty() {
                    self.set_interaction_capabilities(
                        environment_id,
                        generation,
                        &submit.instance_id,
                        ack.interactions.clone(),
                    );
                }
                self.set_interrupt_capability(
                    environment_id,
                    generation,
                    &submit.instance_id,
                    ack.supports_interrupt,
                );
                self.set_session_capabilities(
                    environment_id,
                    generation,
                    &submit.instance_id,
                    &submit.session_id,
                    SessionCapabilityUpdate::Clear,
                );
            }
        }
        Ok((generation, ack))
    }

    pub(crate) fn is_interaction_active_locked(
        &self,
        environment_id: &str,
        generation: u64,
        interaction_id: &str,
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
        entry.generation == generation
            && entry
                .interaction_pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(interaction_id)
                .is_some_and(|pending| !pending.sender.is_closed())
    }

    pub fn complete_interaction(
        &self,
        pending: &InteractionPendingMap,
        ack: ChatInteractionAck,
    ) -> bool {
        if !validate_interaction_ack(&ack) {
            return false;
        }
        let wait_key = interaction_wait_key(&ack.request_id, &ack.session_id, &ack.interaction_id);
        let _gate = self.lock_gate();
        let mut guard = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = guard.get(&wait_key).is_some_and(|pending| {
            let expected = &pending.expected;
            ack.request_id == expected.request_id
                && ack.session_id == expected.session_id
                && ack.environment_id == expected.environment_id
                && ack.expected_system_account == expected.expected_system_account
                && ack.kind == expected.kind
                && ack.decision == expected.decision
        });
        if !matches {
            return false;
        }
        guard
            .remove(&wait_key)
            .is_some_and(|entry| entry.sender.send(ack).is_ok())
    }

    pub async fn reply_interaction(
        &self,
        expected_generation: u64,
        expected_system_account: &str,
        mut reply: ChatInteractionReply,
    ) -> Result<ChatInteractionAck, TargetError> {
        reply.message_type = CHAT_INTERACTION_REPLY_TYPE.to_owned();
        reply.expected_system_account = expected_system_account.to_owned();
        if !validate_interaction_reply(&reply) {
            return Err(TargetError::InvalidResponse);
        }
        let interaction_id = reply.interaction_id.clone();
        let wait_key = interaction_wait_key(&reply.request_id, &reply.session_id, &interaction_id);
        let environment_id = reply.environment_id.clone();
        let (sender, mut receiver) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (pending, registration_id) = {
            let _gate = self.lock_gate();
            if self.presence.current_generation(&environment_id) != Some(expected_generation) {
                return Err(TargetError::GenerationMismatch);
            }
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(&environment_id) else {
                return Err(TargetError::Unavailable);
            };
            if entry.generation != expected_generation {
                return Err(TargetError::GenerationMismatch);
            }
            if entry.daemon_capabilities.windows_direct_chat {
                return Err(TargetError::Mismatch);
            }
            let mut waiters = entry
                .interaction_pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if waiters.contains_key(&wait_key) {
                return Err(TargetError::Unavailable);
            }
            let registration_id = next_registration_id();
            waiters.insert(
                wait_key.clone(),
                InteractionPendingRequest {
                    registration_id: registration_id.clone(),
                    sender,
                    expected: reply.clone(),
                    cancel: cancel_tx,
                },
            );
            drop(waiters);
            let serialized =
                serde_json::to_string(&reply).map_err(|_| TargetError::InvalidResponse)?;
            if entry
                .interaction_outbound
                .send(InteractionOutbound {
                    request_id: reply.request_id.clone(),
                    session_id: reply.session_id.clone(),
                    interaction_id: interaction_id.clone(),
                    generation: expected_generation,
                    payload: serialized,
                    cancelled: cancel_rx,
                })
                .is_err()
            {
                let mut waiters = entry
                    .interaction_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = waiters.remove(&wait_key) {
                    let _ = entry.cancel.send(true);
                }
                return Err(TargetError::Unavailable);
            }
            (Arc::clone(&entry.interaction_pending), registration_id)
        };
        struct InteractionPendingGuard {
            gate: Arc<Mutex<()>>,
            pending: InteractionPendingMap,
            wait_key: String,
            registration_id: String,
        }
        impl Drop for InteractionPendingGuard {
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
                        .get(&self.wait_key)
                        .is_some_and(|entry| entry.registration_id == self.registration_id)
                    {
                        waiters.remove(&self.wait_key)
                    } else {
                        None
                    }
                };
                if let Some(entry) = removed {
                    let _ = entry.cancel.send(true);
                }
            }
        }
        let _guard = InteractionPendingGuard {
            gate: Arc::clone(&self.generation_gate),
            pending,
            wait_key,
            registration_id,
        };
        match tokio::time::timeout(self.interaction_timeout, &mut receiver).await {
            Ok(Ok(ack)) => {
                if self.is_generation_current(&environment_id, expected_generation) {
                    Ok(ack)
                } else {
                    Err(TargetError::Unavailable)
                }
            }
            Ok(Err(_)) => Err(TargetError::Unavailable),
            Err(_) => Err(TargetError::Timeout),
        }
    }

    pub(crate) fn is_stop_active_locked(&self, environment_id: &str, generation: u64) -> bool {
        // Stop delivery is bound only to the current connection generation.
        // The HTTP waiter may be cancelled after the stop marker is persisted;
        // the queued frame is still owned by the connection write loop.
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
        entry.generation == generation
    }

    pub fn complete_stop(&self, pending: &StopPendingMap, ack: ChatStopAck) -> bool {
        if !validate_chat_stop_ack(&ack) {
            return false;
        }
        let wait_key = stop_wait_key(&ack.request_id, &ack.session_id);
        let _gate = self.lock_gate();
        let mut guard = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = guard.get(&wait_key).is_some_and(|pending| {
            let expected = &pending.expected;
            ack.request_id == expected.request_id
                && ack.session_id == expected.session_id
                && ack.environment_id == expected.environment_id
                && ack.connection_generation == expected.connection_generation
                && ack.expected_system_account == expected.expected_system_account
        });
        if !matches {
            return false;
        }
        guard
            .remove(&wait_key)
            .is_some_and(|entry| entry.sender.send(ack).is_ok())
    }

    pub async fn stop_chat(
        &self,
        expected_generation: u64,
        expected_system_account: &str,
        mut stop: ChatStop,
    ) -> Result<ChatStopAck, TargetError> {
        stop.message_type = CHAT_STOP_TYPE.to_owned();
        stop.expected_system_account = expected_system_account.to_owned();
        if !validate_chat_stop(&stop) {
            return Err(TargetError::InvalidResponse);
        }
        let environment_id = stop.environment_id.clone();
        let wait_key = stop_wait_key(&stop.request_id, &stop.session_id);
        let serialized = serde_json::to_string(&stop).map_err(|_| TargetError::InvalidResponse)?;
        let (sender, mut receiver) = oneshot::channel();
        let (pending, registration_id) = {
            let _gate = self.lock_gate();
            if self.presence.current_generation(&environment_id) != Some(expected_generation) {
                return Err(TargetError::GenerationMismatch);
            }
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(&environment_id) else {
                return Err(TargetError::Unavailable);
            };
            if entry.generation != expected_generation {
                return Err(TargetError::GenerationMismatch);
            }
            if entry.daemon_capabilities.windows_direct_chat {
                return Err(TargetError::Mismatch);
            }
            let registration_id = next_registration_id();
            {
                let mut waiters = entry
                    .stop_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if waiters.contains_key(&wait_key) {
                    return Err(TargetError::Unavailable);
                }
                waiters.insert(
                    wait_key.clone(),
                    StopPendingRequest {
                        registration_id: registration_id.clone(),
                        sender,
                        expected: stop.clone(),
                    },
                );
            }
            if entry
                .stop_outbound
                .send(StopOutbound {
                    request_id: stop.request_id.clone(),
                    session_id: stop.session_id.clone(),
                    generation: expected_generation,
                    payload: serialized,
                })
                .is_err()
            {
                let mut waiters = entry
                    .stop_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                waiters.remove(&wait_key);
                return Err(TargetError::Unavailable);
            }
            (Arc::clone(&entry.stop_pending), registration_id)
        };
        struct StopPendingGuard {
            gate: Arc<Mutex<()>>,
            pending: StopPendingMap,
            wait_key: String,
            registration_id: String,
        }
        impl Drop for StopPendingGuard {
            fn drop(&mut self) {
                let _gate = self
                    .gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut waiters = self
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if waiters
                    .get(&self.wait_key)
                    .is_some_and(|entry| entry.registration_id == self.registration_id)
                {
                    waiters.remove(&self.wait_key);
                }
            }
        }
        let _guard = StopPendingGuard {
            gate: Arc::clone(&self.generation_gate),
            pending,
            wait_key,
            registration_id,
        };
        tracing::info!(
            request_id = %stop.request_id,
            session_id = %stop.session_id,
            environment_id = %environment_id,
            "chat stop dispatched"
        );
        let ack = match tokio::time::timeout(self.interaction_timeout, &mut receiver).await {
            Ok(Ok(ack)) => ack,
            Ok(Err(_)) => return Err(TargetError::Unavailable),
            Err(_) => return Err(TargetError::Timeout),
        };
        if !self.is_generation_current(&environment_id, expected_generation) {
            return Err(TargetError::Unavailable);
        }
        Ok(ack)
    }

    pub fn complete_file(&self, pending: &FilePendingMap, response: FileResponse) -> bool {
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

    pub(crate) fn is_file_active_locked(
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
        entry.generation == generation
            && entry
                .file_pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(request_id)
                .is_some_and(|pending| !pending.sender.is_closed())
    }

    pub async fn request_file(
        &self,
        mut request: FileRequest,
    ) -> Result<(u64, FileResponse), TargetError> {
        request.message_type = FILE_REQUEST_TYPE.to_owned();
        if !validate_file_request(&request) {
            return Err(TargetError::InvalidResponse);
        }
        struct SessionFileSlotGuard {
            in_flight: Arc<Mutex<HashMap<String, usize>>>,
            session_id: String,
        }
        impl Drop for SessionFileSlotGuard {
            fn drop(&mut self) {
                let mut guard = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(count) = guard.get_mut(&self.session_id) {
                    if *count <= 1 {
                        guard.remove(&self.session_id);
                    } else {
                        *count -= 1;
                    }
                }
            }
        }
        {
            let mut guard = self
                .file_in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let current = guard.get(&request.session_id).copied().unwrap_or(0);
            if current >= FILE_MAX_CONCURRENT_PER_SESSION {
                return Err(TargetError::ConcurrencyLimit);
            }
            guard.insert(request.session_id.clone(), current + 1);
        }
        let _slot_guard = SessionFileSlotGuard {
            in_flight: Arc::clone(&self.file_in_flight),
            session_id: request.session_id.clone(),
        };

        let serialized =
            serde_json::to_string(&request).map_err(|_| TargetError::InvalidResponse)?;
        if serialized.len() > FILE_RESPONSE_MAX_BYTES {
            return Err(TargetError::InvalidResponse);
        }

        let environment_id = request.environment_id.clone();
        let expected_generation = request.expected_generation;
        let request_id = request.request_id.clone();
        let (sender, mut receiver) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (pending, generation, registration_id) = {
            let _gate = self.lock_gate();
            if self.presence.current_generation(&environment_id) != Some(expected_generation) {
                return Err(TargetError::GenerationMismatch);
            }
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(&environment_id) else {
                return Err(TargetError::Unavailable);
            };
            if entry.generation != expected_generation {
                return Err(TargetError::GenerationMismatch);
            }
            if entry.daemon_capabilities.windows_direct_chat {
                return Err(TargetError::Mismatch);
            }
            let registration_id = next_registration_id();
            {
                let mut waiters = entry
                    .file_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if waiters.contains_key(&request_id) {
                    return Err(TargetError::Unavailable);
                }
                waiters.insert(
                    request_id.clone(),
                    FilePendingRequest {
                        registration_id: registration_id.clone(),
                        sender,
                        cancel: cancel_tx,
                    },
                );
            }
            if entry
                .file_outbound
                .send(FileOutbound {
                    request_id: request_id.clone(),
                    generation: entry.generation,
                    payload: serialized,
                    cancelled: cancel_rx,
                })
                .is_err()
            {
                let mut waiters = entry
                    .file_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = waiters.remove(&request_id) {
                    let _ = entry.cancel.send(true);
                }
                return Err(TargetError::Unavailable);
            }
            (
                Arc::clone(&entry.file_pending),
                entry.generation,
                registration_id,
            )
        };
        struct FilePendingGuard {
            gate: Arc<Mutex<()>>,
            pending: FilePendingMap,
            request_id: String,
            registration_id: String,
        }
        impl Drop for FilePendingGuard {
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
        let _guard = FilePendingGuard {
            gate: Arc::clone(&self.generation_gate),
            pending,
            request_id: request_id.clone(),
            registration_id,
        };
        tracing::info!(
            request_id = %request_id,
            session_id = %request.session_id,
            environment_id = %environment_id,
            instance_id = %request.instance_id,
            action = %request.action,
            "file request dispatched"
        );
        let response = match tokio::time::timeout(self.file_timeout, &mut receiver).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => return Err(TargetError::Unavailable),
            Err(_) => return Err(TargetError::Timeout),
        };
        if response.message_type != FILE_RESPONSE_TYPE
            || response.request_id != request_id
            || response.session_id != request.session_id
            || response.environment_id != environment_id
            || response.instance_id != request.instance_id
            || response.connection_generation != generation
            || response.root != request.root
            || response.action != request.action
            || response.path != request.path
            || !validate_file_response(&response)
        {
            tracing::warn!(
                request_id = %request_id,
                session_id = %request.session_id,
                environment_id = %environment_id,
                "file response binding or validation mismatch"
            );
            return Err(TargetError::Mismatch);
        }
        if !self.is_generation_current(&environment_id, generation) {
            return Err(TargetError::Unavailable);
        }
        Ok((generation, response))
    }

    pub fn complete_git(&self, pending: &GitPendingMap, response: GitResponse) -> bool {
        self.complete_read(pending, RepositoryReply::Git(response))
    }

    pub(crate) fn complete_delivery(
        &self,
        pending: &GitPendingMap,
        reply: Box<clowder_protocol::DeliveryReply>,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Delivery(reply))
    }

    pub(crate) async fn delivery(&self, request: clowder_protocol::DeliveryRequest) -> Option<()> {
        let probe = &request.probe;
        let target = &probe.permit;
        if !request.valid_generation() {
            return None;
        }
        let frame = clowder_protocol::DeliveryFrame::ReviewDelivery(Box::new(request.clone()));
        let RepositoryReply::Delivery(reply) = self
            .exchange_repository(
                probe.request_id.clone(),
                target.environment_id.clone(),
                target.session_id.clone(),
                probe.generation,
                serde_json::to_string(&frame).ok()?,
                RepositoryAction::Delivery,
            )
            .await
            .ok()?
        else {
            return None;
        };
        (reply.verified
            && reply.request == request
            && self.is_generation_current(&target.environment_id, probe.generation))
        .then_some(())
    }

    pub(crate) fn complete_review(
        &self,
        pending: &GitPendingMap,
        response: Box<clowder_protocol::ReviewReply>,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Review(response))
    }

    pub(crate) async fn review(
        &self,
        request: clowder_protocol::ReviewRequest,
    ) -> Option<clowder_protocol::ReviewResult> {
        self.exchange_review(request, None).await
    }

    pub(crate) async fn recover_review(
        &self,
        request: &clowder_protocol::ReviewRequest,
        generation: u64,
        can_recover: bool,
    ) -> Option<clowder_protocol::ReviewResult> {
        self.exchange_review(request.clone(), Some((generation, can_recover)))
            .await
    }

    async fn exchange_review(
        &self,
        mut request: clowder_protocol::ReviewRequest,
        lookup: Option<(u64, bool)>,
    ) -> Option<clowder_protocol::ReviewResult> {
        use clowder_protocol::{ReviewFrame, ReviewResult};
        let probe = &request.probe;
        let generation = lookup.map_or(probe.generation, |(generation, _)| generation);
        let frame = if let Some((_, can_recover)) = lookup {
            let caps = self
                .daemon_capabilities(&probe.target.environment_id, generation)
                .ok()?;
            if can_recover && caps.review_receipt {
                // Correlate each lookup separately from the original execution
                // and all other readers, even within the same generation.
                let original = request.clone();
                request.request_id = crate::auth::generate_token();
                ReviewFrame::RecoverReview {
                    request: Box::new(original),
                    generation,
                    lookup_id: request.request_id.clone(),
                }
            } else if caps.review_lookup {
                ReviewFrame::LookupReview {
                    request: Box::new(request.clone()),
                    generation,
                }
            } else {
                return None;
            }
        } else {
            ReviewFrame::ReviewRequest(Box::new(request.clone()))
        };
        let payload = serde_json::to_string(&frame).ok()?;
        let RepositoryReply::Review(reply) = self
            .exchange_repository(
                request.request_id.clone(),
                probe.target.environment_id.clone(),
                probe.target.instance_id.clone(),
                generation,
                payload,
                RepositoryAction::Review,
            )
            .await
            .ok()?
        else {
            return None;
        };
        if reply.request != request
            || !self.is_generation_current(&probe.target.environment_id, generation)
        {
            return None;
        }
        match (&frame, &reply.result) {
            (ReviewFrame::LookupReview { .. }, Some(ReviewResult::Ended))
            | (
                ReviewFrame::RecoverReview { .. },
                Some(ReviewResult::Completed(_) | ReviewResult::Interrupted | ReviewResult::Ended),
            )
            | (
                ReviewFrame::ReviewRequest(_),
                Some(ReviewResult::Completed(_) | ReviewResult::ReadOnly),
            ) => reply.result,
            _ => None,
        }
    }

    pub(crate) fn complete_candidate(
        &self,
        pending: &GitPendingMap,
        reply: clowder_protocol::CandidateComparison,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Candidate(Box::new(reply)))
    }

    pub(crate) fn complete_patch(
        &self,
        pending: &GitPendingMap,
        response: Box<clowder_protocol::PatchReply>,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Patch(response))
    }

    pub(crate) fn complete_development(
        &self,
        pending: &GitPendingMap,
        response: Box<clowder_protocol::DevelopmentInspection>,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Development(response))
    }

    pub(crate) fn complete_sample(
        &self,
        pending: &GitPendingMap,
        reply: Box<clowder_protocol::ResourceReply>,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Sample(reply))
    }

    pub(crate) fn complete_inspection(
        &self,
        pending: &GitPendingMap,
        response: WorktreeInspection,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Inspection(response))
    }

    pub(crate) fn complete_commit(
        &self,
        pending: &GitPendingMap,
        reply: clowder_protocol::CommitReply,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Commit(Box::new(reply)))
    }

    pub(crate) fn complete_push(
        &self,
        pending: &GitPendingMap,
        reply: clowder_protocol::PushReply,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Push(Box::new(reply)))
    }

    pub(crate) fn complete_project_check(
        &self,
        pending: &GitPendingMap,
        receipt: Box<clowder_protocol::ProjectReceipt>,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Check(receipt))
    }

    fn complete_read(&self, pending: &GitPendingMap, response: RepositoryReply) -> bool {
        let id = match &response {
            RepositoryReply::Delivery(r) => &r.request.probe.request_id,
            RepositoryReply::Review(r) => &r.request.request_id,
            RepositoryReply::Release(r) => &r.request.creation.probe.request_id,
            RepositoryReply::Creation(r) => &r.request.probe.request_id,
            RepositoryReply::Push(r) => &r.request.probe.request_id,
            RepositoryReply::Commit(r) => &r.request.target.probe.request_id,
            RepositoryReply::Check(r) => &r.check.probe.request_id,
            RepositoryReply::Git(git) => &git.request_id,
            RepositoryReply::Patch(reply) => &reply.request.target.probe.request_id,
            RepositoryReply::Development(reply) => &reply.request.probe.request_id,
            RepositoryReply::Sample(reply) => &reply.probe.request_id,
            RepositoryReply::Inspection(reply) => &reply.probe.request_id,
            RepositoryReply::Candidate(reply) => &reply.request.probe.request_id,
        };
        let _gate = self.lock_gate();
        let waiter = {
            let mut guard = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(id)
        };
        match waiter {
            Some(entry) => entry.sender.send(response).is_ok(),
            None => false,
        }
    }

    pub(crate) fn is_git_active_locked(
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
        entry.generation == generation
            && entry
                .git_pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(request_id)
                .is_some_and(|pending| !pending.sender.is_closed())
    }

    pub async fn request_git(
        &self,
        mut request: GitRequest,
    ) -> Result<(u64, GitResponse), TargetError> {
        request.message_type = GIT_REQUEST_TYPE.to_owned();
        if !validate_git_request(&request) {
            return Err(TargetError::InvalidResponse);
        }
        let serialized =
            serde_json::to_string(&request).map_err(|_| TargetError::InvalidResponse)?;
        let environment_id = request.environment_id.clone();
        let request_id = request.request_id.clone();
        let generation = request.expected_generation;
        let RepositoryReply::Git(response) = self
            .exchange_repository(
                request_id.clone(),
                environment_id.clone(),
                request.session_id.clone(),
                generation,
                serialized,
                RepositoryAction::Git,
            )
            .await?
        else {
            return Err(TargetError::Mismatch);
        };
        if response.message_type != GIT_RESPONSE_TYPE
            || response.request_id != request_id
            || response.session_id != request.session_id
            || response.environment_id != environment_id
            || response.instance_id != request.instance_id
            || response.connection_generation != generation
            || response.root != request.root
            || response.action != request.action
            || response.path != request.path
            || response.scope != request.scope
            || !validate_git_response(&response)
        {
            tracing::warn!(
                request_id = %request_id,
                session_id = %request.session_id,
                environment_id = %environment_id,
                "git response binding or validation mismatch"
            );
            return Err(TargetError::Mismatch);
        }
        if !self.is_generation_current(&environment_id, generation) {
            return Err(TargetError::Unavailable);
        }
        Ok((generation, response))
    }

    pub(crate) async fn candidate_diff(
        &self,
        request: clowder_protocol::CandidateRequest,
    ) -> Result<clowder_protocol::CandidateDiff, TargetError> {
        if !request.base.valid() {
            return Err(TargetError::InvalidResponse);
        }
        let probe = &request.probe;
        let serialized = serde_json::to_string(
            &clowder_protocol::CandidateFrame::CompareCandidate(request.clone()),
        )
        .map_err(|_| TargetError::InvalidResponse)?;
        let RepositoryReply::Candidate(reply) = self
            .exchange_repository(
                probe.request_id.clone(),
                probe.permit.environment_id.clone(),
                probe.permit.session_id.clone(),
                probe.generation,
                serialized,
                RepositoryAction::Candidate,
            )
            .await?
        else {
            return Err(TargetError::Mismatch);
        };
        if reply.request != request
            || !self.is_generation_current(&probe.permit.environment_id, probe.generation)
        {
            return Err(TargetError::Mismatch);
        }
        reply
            .diff
            .filter(|diff| diff.valid_for(&request.base))
            .ok_or(TargetError::InvalidResponse)
    }

    pub(crate) async fn run_patch(
        &self,
        request: clowder_protocol::PatchRequest,
    ) -> Option<clowder_protocol::PatchProgress> {
        let probe = &request.target.probe;
        let payload =
            serde_json::to_string(&WorktreeFrame::RunPatch(Box::new(request.clone()))).ok()?;
        let RepositoryReply::Patch(reply) = self
            .exchange_repository(
                probe.request_id.clone(),
                probe.permit.environment_id.clone(),
                probe.permit.session_id.clone(),
                probe.generation,
                payload,
                RepositoryAction::Patch,
            )
            .await
            .ok()?
        else {
            return None;
        };
        if reply.request != request
            || !self.is_generation_current(&probe.permit.environment_id, probe.generation)
        {
            return None;
        }
        reply.progress
    }

    pub(crate) async fn inspect_development(
        &self,
        request: clowder_protocol::DevelopmentProbe,
    ) -> Result<WorktreeVersion, TargetError> {
        let probe = &request.probe;
        let payload = serde_json::to_string(&WorktreeFrame::InspectDevelopment(Box::new(
            request.clone(),
        )))
        .map_err(|_| TargetError::InvalidResponse)?;
        let RepositoryReply::Development(reply) = self
            .exchange_repository(
                probe.request_id.clone(),
                probe.permit.environment_id.clone(),
                probe.permit.session_id.clone(),
                probe.generation,
                payload,
                RepositoryAction::Development,
            )
            .await?
        else {
            return Err(TargetError::Mismatch);
        };
        if reply.request != request
            || !self.is_generation_current(&probe.permit.environment_id, probe.generation)
        {
            return Err(TargetError::Mismatch);
        }
        reply
            .version
            .filter(WorktreeVersion::valid)
            .ok_or(TargetError::InvalidResponse)
    }

    pub(crate) fn complete_creation(
        &self,
        pending: &GitPendingMap,
        response: Box<clowder_protocol::WorktreeReply>,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Creation(response))
    }

    pub(crate) async fn task_worktree(
        &self,
        request: clowder_protocol::WorktreeRequest,
    ) -> Option<clowder_protocol::WorktreeReply> {
        let probe = &request.probe;
        let payload =
            serde_json::to_string(&WorktreeFrame::TaskWorktree(Box::new(request.clone()))).ok()?;
        let RepositoryReply::Creation(reply) = self
            .exchange_repository(
                probe.request_id.clone(),
                probe.permit.environment_id.clone(),
                probe.permit.session_id.clone(),
                probe.generation,
                payload,
                RepositoryAction::Creation,
            )
            .await
            .ok()?
        else {
            return None;
        };
        (reply.request == request
            && self.is_generation_current(&probe.permit.environment_id, probe.generation))
        .then_some(*reply)
    }

    pub(crate) fn complete_release(
        &self,
        pending: &GitPendingMap,
        response: Box<clowder_protocol::ReleaseReply>,
    ) -> bool {
        self.complete_read(pending, RepositoryReply::Release(response))
    }

    pub(crate) async fn release_worktree(
        &self,
        request: clowder_protocol::ReleaseRequest,
    ) -> Option<clowder_protocol::ReleaseReply> {
        let probe = &request.creation.probe;
        let payload =
            serde_json::to_string(&WorktreeFrame::ReleaseWorktree(Box::new(request.clone())))
                .ok()?;
        let RepositoryReply::Release(reply) = self
            .exchange_repository(
                probe.request_id.clone(),
                probe.permit.environment_id.clone(),
                probe.permit.session_id.clone(),
                probe.generation,
                payload,
                RepositoryAction::Release,
            )
            .await
            .ok()?
        else {
            return None;
        };
        (reply.request == request
            && self.is_generation_current(&probe.permit.environment_id, probe.generation))
        .then_some(*reply)
    }

    pub(crate) async fn sample_resources(
        &self,
        probe: WorktreeProbe,
    ) -> Option<clowder_protocol::ResourceSample> {
        let payload = serde_json::to_string(&WorktreeFrame::SampleResources(probe.clone())).ok()?;
        let RepositoryReply::Sample(reply) = self
            .exchange_repository(
                probe.request_id.clone(),
                probe.permit.environment_id.clone(),
                probe.permit.session_id.clone(),
                probe.generation,
                payload,
                RepositoryAction::Sample,
            )
            .await
            .ok()?
        else {
            return None;
        };
        let sample = reply.sample?;
        let now = std::time::UNIX_EPOCH
            .elapsed()
            .ok()?
            .as_millis()
            .try_into()
            .ok()?;
        (reply.probe == probe
            && sample.valid_at(now)
            && self.is_generation_current(&probe.permit.environment_id, probe.generation))
        .then_some(sample)
    }

    pub(crate) async fn inspect_worktree(
        &self,
        probe: WorktreeProbe,
    ) -> Result<WorktreeVersion, TargetError> {
        let serialized = serde_json::to_string(&WorktreeFrame::InspectWorktree(probe.clone()))
            .map_err(|_| TargetError::InvalidResponse)?;
        let environment_id = &probe.permit.environment_id;
        let RepositoryReply::Inspection(reply) = self
            .exchange_repository(
                probe.request_id.clone(),
                environment_id.clone(),
                probe.permit.session_id.clone(),
                probe.generation,
                serialized,
                RepositoryAction::Inspect,
            )
            .await?
        else {
            return Err(TargetError::Mismatch);
        };
        if reply.probe != probe || !self.is_generation_current(environment_id, probe.generation) {
            return Err(TargetError::Mismatch);
        }
        let version = reply.version.ok_or(TargetError::InvalidResponse)?;
        if !version.valid() {
            return Err(TargetError::InvalidResponse);
        }
        Ok(version)
    }

    pub(crate) async fn candidate_push(
        &self,
        request: clowder_protocol::PushRequest,
    ) -> Result<clowder_protocol::PushReply, TargetError> {
        let probe = &request.probe;
        let payload =
            serde_json::to_string(&clowder_protocol::PushFrame::CandidatePush(request.clone()))
                .map_err(|_| TargetError::InvalidResponse)?;
        let RepositoryReply::Push(reply) = self
            .exchange_repository(
                probe.request_id.clone(),
                probe.permit.environment_id.clone(),
                probe.permit.session_id.clone(),
                probe.generation,
                payload,
                RepositoryAction::Push,
            )
            .await?
        else {
            return Err(TargetError::Mismatch);
        };
        if reply.request != request
            || !self.is_generation_current(&probe.permit.environment_id, probe.generation)
            || reply.observed.as_ref().is_some_and(|r| !r.valid())
            || reply
                .report
                .as_ref()
                .is_some_and(|r| !r.valid_for(&request.intent.version.head))
        {
            return Err(TargetError::Mismatch);
        }
        Ok(*reply)
    }

    pub(crate) async fn candidate_commit(
        &self,
        request: clowder_protocol::CommitRequest,
    ) -> Result<clowder_protocol::CommitReply, TargetError> {
        let probe = &request.target.probe;
        let payload = serde_json::to_string(&clowder_protocol::CommitFrame::CandidateCommit(
            request.clone(),
        ))
        .map_err(|_| TargetError::InvalidResponse)?;
        let reply = self
            .exchange_repository(
                probe.request_id.clone(),
                probe.permit.environment_id.clone(),
                probe.permit.session_id.clone(),
                probe.generation,
                payload,
                RepositoryAction::Commit,
            )
            .await?;
        let RepositoryReply::Commit(reply) = reply else {
            return Err(TargetError::Mismatch);
        };
        if reply.request != request
            || !match (&request.intent, &reply.preview, &reply.report) {
                (None, Some(plan), None) => plan.valid_for(&request.target),
                (Some(intent), None, Some(report)) => {
                    report.valid_for(&request.target, &intent.plan)
                }
                _ => false,
            }
        {
            return Err(TargetError::Mismatch);
        }
        Ok(*reply)
    }

    pub(crate) async fn project_check(
        &self,
        check: clowder_protocol::ProjectCheck,
        lookup: Option<u64>,
    ) -> Result<clowder_protocol::CheckReport, TargetError> {
        let probe = &check.probe;
        let frame = if let Some(generation) = lookup {
            if !self
                .daemon_capabilities(&probe.permit.environment_id, generation)?
                .project_lookup
            {
                return Err(TargetError::Mismatch);
            }
            WorktreeFrame::LookupProjectCheck {
                generation,
                check: Box::new(check.clone()),
            }
        } else {
            WorktreeFrame::RunProjectCheck(Box::new(check.clone()))
        };
        let payload = serde_json::to_string(&frame).map_err(|_| TargetError::InvalidResponse)?;
        let response = self
            .exchange_repository(
                probe.request_id.clone(),
                probe.permit.environment_id.clone(),
                probe.permit.session_id.clone(),
                lookup.unwrap_or(probe.generation),
                payload,
                RepositoryAction::Check,
            )
            .await?;
        let RepositoryReply::Check(receipt) = response else {
            return Err(TargetError::Mismatch);
        };
        if receipt.check != check || !receipt.report.valid() {
            return Err(TargetError::Mismatch);
        }
        Ok(receipt.report)
    }

    async fn exchange_repository(
        &self,
        request_id: String,
        environment_id: String,
        session_id: String,
        expected_generation: u64,
        serialized: String,
        action: RepositoryAction,
    ) -> Result<RepositoryReply, TargetError> {
        struct SessionGitSlotGuard {
            in_flight: Arc<Mutex<HashMap<String, usize>>>,
            session_id: String,
        }
        impl Drop for SessionGitSlotGuard {
            fn drop(&mut self) {
                let mut guard = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(count) = guard.get_mut(&self.session_id) {
                    if *count <= 1 {
                        guard.remove(&self.session_id);
                    } else {
                        *count -= 1;
                    }
                }
            }
        }
        {
            let mut guard = self
                .git_in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let current = guard.get(&session_id).copied().unwrap_or(0);
            if current >= GIT_MAX_CONCURRENT_PER_SESSION {
                return Err(TargetError::ConcurrencyLimit);
            }
            guard.insert(session_id.clone(), current + 1);
        }
        let _slot_guard = SessionGitSlotGuard {
            in_flight: Arc::clone(&self.git_in_flight),
            session_id: session_id.clone(),
        };

        if serialized.len() > GIT_RESPONSE_MAX_BYTES {
            return Err(TargetError::InvalidResponse);
        }

        let (sender, mut receiver) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (pending, registration_id) = {
            let _gate = self.lock_gate();
            if self.presence.current_generation(&environment_id) != Some(expected_generation) {
                return Err(TargetError::GenerationMismatch);
            }
            let guard = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(&environment_id) else {
                return Err(TargetError::Unavailable);
            };
            if entry.generation != expected_generation {
                return Err(TargetError::GenerationMismatch);
            }
            if entry.daemon_capabilities.windows_direct_chat
                || action == RepositoryAction::Delivery
                    && !entry.daemon_capabilities.review_delivery
                || action == RepositoryAction::Review && !entry.daemon_capabilities.review
                || matches!(
                    action,
                    RepositoryAction::Creation | RepositoryAction::Release
                ) != entry.daemon_capabilities.creation
                || action == RepositoryAction::Release && !entry.daemon_capabilities.release
                || action == RepositoryAction::Patch && !entry.daemon_capabilities.patch
                || matches!(
                    action,
                    RepositoryAction::Development | RepositoryAction::Patch
                ) != entry.daemon_capabilities.development
                || !matches!(
                    action,
                    RepositoryAction::Git
                        | RepositoryAction::Development
                        | RepositoryAction::Patch
                        | RepositoryAction::Review
                        | RepositoryAction::Creation
                        | RepositoryAction::Release
                ) && !entry.daemon_capabilities.worktree_inspection
                || action == RepositoryAction::Sample && !entry.daemon_capabilities.resource_sample
                || action == RepositoryAction::Push && !entry.daemon_capabilities.candidate_push
                || action == RepositoryAction::Commit && !entry.daemon_capabilities.candidate_commit
                || action == RepositoryAction::Check && !entry.daemon_capabilities.project_check
                || action == RepositoryAction::Candidate
                    && !entry.daemon_capabilities.candidate_diff
            {
                return Err(TargetError::Mismatch);
            }
            let registration_id = next_registration_id();
            {
                let mut waiters = entry
                    .git_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if waiters.contains_key(&request_id) {
                    return Err(TargetError::Unavailable);
                }
                waiters.insert(
                    request_id.clone(),
                    GitPendingRequest {
                        registration_id: registration_id.clone(),
                        sender,
                        cancel: cancel_tx,
                    },
                );
            }
            if entry
                .git_outbound
                .send(GitOutbound {
                    request_id: request_id.clone(),
                    generation: entry.generation,
                    payload: serialized,
                    cancelled: cancel_rx,
                })
                .is_err()
            {
                let mut waiters = entry
                    .git_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = waiters.remove(&request_id) {
                    let _ = entry.cancel.send(true);
                }
                return Err(TargetError::Unavailable);
            }
            (Arc::clone(&entry.git_pending), registration_id)
        };
        struct GitPendingGuard {
            gate: Arc<Mutex<()>>,
            pending: GitPendingMap,
            request_id: String,
            registration_id: String,
        }
        impl Drop for GitPendingGuard {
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
        let _guard = GitPendingGuard {
            gate: Arc::clone(&self.generation_gate),
            pending,
            request_id: request_id.clone(),
            registration_id,
        };
        tracing::info!(request_id=%request_id,session_id=%session_id,environment_id=%environment_id,"git request dispatched");
        let timeout = if matches!(
            action,
            RepositoryAction::Check | RepositoryAction::Commit | RepositoryAction::Push
        ) {
            Duration::from_secs(6 * 3600)
        } else if action == RepositoryAction::Sample {
            Duration::from_secs(2)
        } else if matches!(
            action,
            RepositoryAction::Patch | RepositoryAction::Review | RepositoryAction::Delivery
        ) {
            Duration::from_secs(100)
        } else {
            self.git_timeout
        };
        let response = match tokio::time::timeout(timeout, &mut receiver).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => return Err(TargetError::Unavailable),
            Err(_) => return Err(TargetError::Timeout),
        };
        Ok(response)
    }
}

#[cfg(test)]
mod chat_waiter_tests {
    use super::*;
    use crate::presence::Presence;
    use std::sync::Arc;

    #[test]
    fn negotiated_first_turn_excludes_ordinary_chat_until_matching_terminal() {
        let broker = TargetBroker::new(Arc::new(Presence::new()));
        let connection = broker.connect("env").unwrap();
        let generation = connection.generation;
        let session = crate::db::ChatSessionRecord {
            id: "child".into(),
            account_id: 1,
            environment_id: "env".into(),
            instance_id: "oc".into(),
            directory: "/work".into(),
            canonical_directory: "/work".into(),
            provider_id: "local".into(),
            model_id: "test".into(),
            variant: String::new(),
            created_at: 1,
            updated_at: 1,
            device_name: String::new(),
            system_account: "test".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        broker
            .connections
            .lock()
            .unwrap()
            .get_mut("env")
            .unwrap()
            .delegation_requests
            .insert(
                (session.instance_id.clone(), session.id.clone()),
                "first".into(),
            );
        broker.set_session_capabilities(
            "env",
            generation,
            "oc",
            "child",
            SessionCapabilityUpdate::Clear,
        );
        let submit = || broker.with_chat_directory(&session, generation, || ());
        assert_eq!(submit(), Err(TargetError::ConcurrencyLimit));
        broker.finish_delegated_turn("env", generation, "oc", "child", "stale");
        assert_eq!(submit(), Err(TargetError::ConcurrencyLimit));
        broker.finish_delegated_turn("env", generation, "oc", "child", "first");
        assert_eq!(submit(), Ok(()));
    }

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
            delegation_generation: None,
            bot_memory: None,
            bot_prompt: None,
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

            references: Vec::new(),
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
                interactions: vec!["permission".into(), "question".into()],
                supports_interrupt: true,
                capabilities: None,
            }
        ));
        let first_result = first.await.unwrap().expect("first waiter completes");
        assert!(first_result.1.ok);
        assert_eq!(first_result.0, generation);
        assert_eq!(
            broker.interaction_capabilities("env_waiter", generation, "opencode-work"),
            vec!["permission", "question"]
        );
        assert!(broker.supports_interrupt("env_waiter", generation, "opencode-work"));
        assert_eq!(
            broker.interrupt_capability("env_waiter", generation, "opencode-work"),
            Some(true)
        );
    }

    #[tokio::test]
    async fn successful_chat_ack_false_downgrades_stale_interrupt_capability() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let connection = broker.connect("env_waiter_downgrade").expect("connection");
        let generation = connection.generation;
        let TargetConnection {
            mut chat_outbound,
            chat_pending,
            ..
        } = connection;
        let submit = ChatSubmit {
            delegation_generation: None,
            bot_memory: None,
            bot_prompt: None,
            message_type: CHAT_SUBMIT_TYPE.into(),
            request_id: "req_downgrade_waiter_01".into(),
            session_id: "clw_ses_waiter".into(),
            environment_id: "env_waiter_downgrade".into(),
            instance_id: "opencode-work".into(),
            directory: "/tmp/work".into(),
            expected_system_account: None,
            allow_create_session: true,
            provider_id: "litellm".into(),
            model_id: "glm--glm-5.4".into(),
            variant: "default".into(),
            text: "hello".into(),

            references: Vec::new(),
        };
        let first_broker = Arc::clone(&broker);
        let first_submit = submit.clone();
        let first = tokio::spawn(async move {
            first_broker
                .submit_chat("env_waiter_downgrade", generation, "alice", first_submit)
                .await
        });
        let _queued = chat_outbound.recv().await.expect("queued chat submit");
        assert!(broker.complete_chat(
            &chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: submit.request_id.clone(),
                environment_id: "env_waiter_downgrade".into(),
                session_id: "clw_ses_waiter".into(),
                ok: true,
                error: None,
                interactions: Vec::new(),
                supports_interrupt: true,
                capabilities: None,
            }
        ));
        first.await.unwrap().expect("first waiter completes");
        assert!(broker.supports_interrupt("env_waiter_downgrade", generation, "opencode-work"));
        assert_eq!(
            broker.interrupt_capability("env_waiter_downgrade", generation, "opencode-work"),
            Some(true)
        );

        let second_submit = ChatSubmit {
            request_id: "req_downgrade_waiter_02".into(),
            ..submit
        };
        let second_broker = Arc::clone(&broker);
        let second = tokio::spawn(async move {
            second_broker
                .submit_chat("env_waiter_downgrade", generation, "alice", second_submit)
                .await
        });
        let _queued = chat_outbound.recv().await.expect("queued chat submit");
        // A later successful ACK with `false` (wire-level omitted fields
        // deserialize to `false`) must clear the stale cached `true` instead of
        // weakening fail-closed semantics.
        assert!(broker.complete_chat(
            &chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: "req_downgrade_waiter_02".into(),
                environment_id: "env_waiter_downgrade".into(),
                session_id: "clw_ses_waiter".into(),
                ok: true,
                error: None,
                interactions: Vec::new(),
                supports_interrupt: false,
                capabilities: None,
            }
        ));
        let second_result = second.await.unwrap().expect("second waiter completes");
        assert!(second_result.1.ok);
        assert!(!broker.supports_interrupt("env_waiter_downgrade", generation, "opencode-work"));
        assert_eq!(
            broker.interrupt_capability("env_waiter_downgrade", generation, "opencode-work"),
            Some(false)
        );
    }
}

#[cfg(test)]
mod interrupt_capability_tests {
    use super::*;
    use crate::presence::Presence;
    use std::sync::Arc;

    #[test]
    fn new_generation_and_interaction_only_update_leave_interrupt_capability_unknown() {
        let presence = Arc::new(Presence::new());
        let broker = TargetBroker::new(presence);
        let first = broker.connect("env_capability_unknown").unwrap();
        broker.set_capabilities(
            "env_capability_unknown",
            first.generation,
            "opencode-work",
            vec!["permission".into()],
            true,
        );
        assert_eq!(
            broker.interrupt_capability(
                "env_capability_unknown",
                first.generation,
                "opencode-work"
            ),
            Some(true)
        );

        let second = broker.connect("env_capability_unknown").unwrap();
        assert!(second.generation > first.generation);
        assert_eq!(
            broker.interrupt_capability(
                "env_capability_unknown",
                second.generation,
                "opencode-work"
            ),
            None
        );
        assert!(!broker.supports_interrupt(
            "env_capability_unknown",
            second.generation,
            "opencode-work"
        ));

        broker.set_interaction_capabilities(
            "env_capability_unknown",
            second.generation,
            "opencode-work",
            vec!["question".into()],
        );
        assert_eq!(
            broker.interrupt_capability(
                "env_capability_unknown",
                second.generation,
                "opencode-work"
            ),
            None
        );
        assert_eq!(
            broker.interaction_capabilities(
                "env_capability_unknown",
                second.generation,
                "opencode-work"
            ),
            vec!["question"]
        );
    }

    #[test]
    fn explicit_false_is_known_and_interaction_update_preserves_known_interrupt_state() {
        let presence = Arc::new(Presence::new());
        let broker = TargetBroker::new(presence);
        let connection = broker.connect("env_capability_known").unwrap();
        let generation = connection.generation;
        broker.set_capabilities(
            "env_capability_known",
            generation,
            "opencode-work",
            Vec::new(),
            false,
        );
        assert_eq!(
            broker.interrupt_capability("env_capability_known", generation, "opencode-work"),
            Some(false)
        );
        assert!(!broker.supports_interrupt("env_capability_known", generation, "opencode-work"));

        broker.set_interrupt_capability("env_capability_known", generation, "opencode-work", true);
        broker.set_interaction_capabilities(
            "env_capability_known",
            generation,
            "opencode-work",
            vec!["permission".into()],
        );
        assert_eq!(
            broker.interrupt_capability("env_capability_known", generation, "opencode-work"),
            Some(true)
        );
        assert!(broker.supports_interrupt("env_capability_known", generation, "opencode-work"));
    }
}

#[cfg(test)]
mod interaction_timeout_tests {
    use super::*;

    #[tokio::test]
    async fn interaction_ack_timeout_returns_uncertain_transport_result() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::with_interaction_timeout(
            Duration::from_millis(30),
            presence,
        ));
        let mut connection = broker.connect("env_interaction_timeout").unwrap();
        let generation = connection.generation;
        let reply = ChatInteractionReply {
            message_type: CHAT_INTERACTION_REPLY_TYPE.into(),
            interaction_id: "permission:per_timeout".into(),
            request_id: "req_interaction_timeout".into(),
            session_id: "clw_ses_interaction_timeout".into(),
            environment_id: "env_interaction_timeout".into(),
            expected_system_account: "alice".into(),
            kind: clowder_protocol::InteractionKind::Permission,
            decision: clowder_protocol::InteractionDecision::Once,
            answer: None,
            message: None,
        };
        let dispatch = {
            let broker = Arc::clone(&broker);
            tokio::spawn(async move { broker.reply_interaction(generation, "alice", reply).await })
        };
        let queued = connection.interaction_outbound.recv().await.unwrap();
        assert!(queued.payload.contains(CHAT_INTERACTION_REPLY_TYPE));
        assert_eq!(dispatch.await.unwrap().unwrap_err(), TargetError::Timeout);
    }
}

#[cfg(test)]
mod generation_gate_tests {
    use super::*;
    use crate::presence::Presence;
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::Duration;

    fn delegation_submit_pair(
        env: &str,
        generation: u64,
    ) -> (DelegationSubmit, DelegationSubmitAck) {
        let submit = DelegationSubmit {
            manual_interactions: false,
            message_type: clowder_protocol::DELEGATION_SUBMIT_TYPE.into(),
            delegation_id: "dlg_0123456789abcdef01234567".into(),
            child_request_id: "creq_0123456789abcdef0123456".into(),
            child_session_id: "ses_child0123456789abcdef012".into(),
            parent_session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: env.into(),
            instance_id: "opencode-work".into(),
            directory: "/workspace".into(),
            expected_system_account: "devuser".into(),
            connection_generation: generation,
            allow_create_session: true,
            provider_id: "provider".into(),
            model_id: "model".into(),
            variant: String::new(),
            task_text: "Check tests".into(),
            references: Vec::new(),
        };
        let ack = DelegationSubmitAck {
            message_type: clowder_protocol::DELEGATION_SUBMIT_ACK_TYPE.into(),
            delegation_id: submit.delegation_id.clone(),
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            environment_id: env.into(),
            connection_generation: generation,
            ok: true,
            error: None,
            interactions: Vec::new(),
            supports_interrupt: true,
            supports_delegation: true,
        };
        (submit, ack)
    }

    async fn route_before_waiter_resumes(elapsed: Duration, expect_accepted: bool) {
        let broker = TargetBroker::with_timeout(Duration::from_secs(1), Arc::new(Presence::new()));
        let env = "env_target0123456789";
        let connection = broker.connect(env).unwrap();
        let (submit, ack) = delegation_submit_pair(env, connection.generation);
        let settled = std::cell::Cell::new(false);
        let mut dispatch =
            Box::pin(broker.send_delegation_submit_and_settle(submit, |_| settled.set(true)));
        assert!(futures_util::poll!(&mut dispatch).is_pending());

        // Route first, then resume the waiting task strictly after its deadline.
        tokio::time::advance(elapsed).await;
        let receipt =
            broker.route_delegation_submit_ack(&connection.delegation_submit_pending, ack);
        tokio::time::advance(Duration::from_secs(1)).await;
        let result = dispatch.await;
        if expect_accepted {
            assert!(result.is_ok());
            assert_eq!(receipt.unwrap().await, Ok(()));
        } else {
            assert_eq!(result.unwrap_err(), TargetError::Timeout);
            assert!(receipt.is_none());
        }
        assert_eq!(settled.get(), expect_accepted);
    }

    #[tokio::test(start_paused = true)]
    async fn delegation_submit_ack_before_deadline_survives_late_waiter() {
        route_before_waiter_resumes(Duration::from_millis(999), true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn delegation_submit_ack_at_deadline_times_out() {
        route_before_waiter_resumes(Duration::from_secs(1), false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn delegation_submit_ack_after_deadline_times_out() {
        route_before_waiter_resumes(Duration::from_secs(2), false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_timed_out_or_replaced_submit_cannot_settle_or_stall_the_reader() {
        let broker = TargetBroker::with_timeout(Duration::from_secs(1), Arc::new(Presence::new()));
        let env = "env_target0123456789";
        let connection = broker.connect(env).unwrap();
        let pending = &connection.delegation_submit_pending;
        let (submit, ack) = delegation_submit_pair(env, connection.generation);
        let dispatch = || {
            Box::pin(
                broker.send_delegation_submit_and_settle(submit.clone(), |_| {
                    panic!("invalidated submit must not settle")
                }),
            )
        };
        let mut expired = dispatch();
        assert!(futures_util::poll!(&mut expired).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(expired.await.unwrap_err(), TargetError::Timeout);
        assert!(
            broker
                .route_delegation_submit_ack(pending, ack.clone())
                .is_none()
        );

        // Deliver the ACK without letting the waiting task resume.
        let mut cancelled = dispatch();
        assert!(futures_util::poll!(&mut cancelled).is_pending());
        let mut receipt = broker
            .route_delegation_submit_ack(pending, ack.clone())
            .unwrap();
        drop(cancelled);
        assert_eq!(
            receipt.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );

        let mut replaced = dispatch();
        assert!(futures_util::poll!(&mut replaced).is_pending());
        let mut receipt = broker.route_delegation_submit_ack(pending, ack).unwrap();
        let _replacement = broker.connect(env).unwrap();
        assert_eq!(replaced.await.unwrap_err(), TargetError::GenerationMismatch);
        assert_eq!(
            receipt.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
    }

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

#[cfg(test)]
mod capability_validation_tests {
    use super::valid_interaction_capabilities;

    #[test]
    fn interaction_capabilities_require_known_unique_values() {
        assert!(valid_interaction_capabilities(&[
            "permission".into(),
            "question".into(),
        ]));
        assert!(!valid_interaction_capabilities(&[
            "permission".into(),
            "permission".into(),
        ]));
        assert!(!valid_interaction_capabilities(&["interrupt".into()]));
    }
}

#[cfg(test)]
mod file_broker_tests {
    use super::*;
    use clowder_protocol::{FILE_ACTION_READ, FileContentKind};

    fn sample_file_request(request_id: &str, session_id: &str, generation: u64) -> FileRequest {
        FileRequest {
            message_type: FILE_REQUEST_TYPE.into(),
            request_id: request_id.into(),
            session_id: session_id.into(),
            environment_id: "env_file".into(),
            instance_id: "opencode-work".into(),
            expected_system_account: "alice".into(),
            expected_generation: generation,
            root: "/tmp/workspace".into(),
            action: FILE_ACTION_READ.into(),
            path: "README.md".into(),
            max_depth: None,
        }
    }

    fn ok_file_response(req: &FileRequest, generation: u64) -> FileResponse {
        FileResponse {
            message_type: FILE_RESPONSE_TYPE.into(),
            request_id: req.request_id.clone(),
            session_id: req.session_id.clone(),
            environment_id: req.environment_id.clone(),
            instance_id: req.instance_id.clone(),
            connection_generation: generation,
            root: req.root.clone(),
            action: req.action.clone(),
            path: req.path.clone(),
            ok: true,
            complete: true,
            truncated: false,
            truncation_reason: None,
            content_kind: Some(FileContentKind::Text),
            nodes: Vec::new(),
            content: Some("hello\n".into()),
            size_bytes: Some(6),
            digest: Some("5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03".into()),
            error: None,
        }
    }

    #[tokio::test]
    async fn file_broker_enforces_timeout_and_discards_late_response() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::with_file_timeout(
            Duration::from_millis(60),
            Arc::clone(&presence),
        ));
        let conn = broker.connect("env_file").expect("connect");
        let generation = conn.generation;
        let TargetConnection {
            mut file_outbound,
            file_pending,
            ..
        } = conn;

        let req = sample_file_request("fil_timeout_0000000001", "ses_file", generation);
        let result = broker.request_file(req.clone()).await;
        assert_eq!(result, Err(TargetError::Timeout));

        // Drain outbound item; waiter was already cleaned up on timeout.
        let queued = file_outbound.recv().await.expect("queued");
        assert_eq!(queued.request_id, req.request_id);
        assert!(*queued.cancelled.borrow());
        // Late response arriving after timeout must be discarded.
        assert!(!broker.complete_file(&file_pending, ok_file_response(&req, generation)));
    }

    #[tokio::test]
    async fn file_broker_cancellation_is_scoped_to_request_id() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let conn = broker.connect("env_file").expect("connect");
        let generation = conn.generation;
        let TargetConnection {
            mut file_outbound,
            file_pending,
            ..
        } = conn;

        let req_a = sample_file_request("fil_cancel_a_000000001", "ses_file", generation);
        let req_b = sample_file_request("fil_cancel_b_000000002", "ses_file", generation);
        let b1 = Arc::clone(&broker);
        let task_a = tokio::spawn({
            let req = req_a.clone();
            async move { b1.request_file(req).await }
        });
        let b2 = Arc::clone(&broker);
        let task_b = tokio::spawn({
            let req = req_b.clone();
            async move { b2.request_file(req).await }
        });

        let item1 = file_outbound.recv().await.expect("first");
        let item2 = file_outbound.recv().await.expect("second");
        let (a_item, b_item) = if item1.request_id == req_a.request_id {
            (item1, item2)
        } else {
            (item2, item1)
        };

        // Cancel only request A.
        task_a.abort();
        let _ = task_a.await;
        assert!(*a_item.cancelled.borrow());
        assert!(!*b_item.cancelled.borrow());
        assert!(!broker.complete_file(&file_pending, ok_file_response(&req_a, generation)));

        // Request B completes normally on the same connection.
        assert!(broker.complete_file(&file_pending, ok_file_response(&req_b, generation)));
        let (resp_gen, resp) = task_b.await.unwrap().expect("req_b succeeds");
        assert_eq!(resp_gen, generation);
        assert_eq!(resp.request_id, req_b.request_id);
    }

    #[tokio::test]
    async fn file_broker_enforces_per_session_concurrency_limit_of_four() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let conn = broker.connect("env_file").expect("connect");
        let generation = conn.generation;
        let TargetConnection {
            mut file_outbound,
            file_pending,
            ..
        } = conn;

        let mut tasks = Vec::new();
        let mut reqs = Vec::new();
        for idx in 0..FILE_MAX_CONCURRENT_PER_SESSION {
            let req =
                sample_file_request(&format!("fil_conc_slot_{idx:08}"), "ses_shared", generation);
            reqs.push(req.clone());
            let b = Arc::clone(&broker);
            tasks.push(tokio::spawn(async move { b.request_file(req).await }));
        }
        // Wait for all 4 slots to be registered on outbound.
        for _ in 0..FILE_MAX_CONCURRENT_PER_SESSION {
            file_outbound.recv().await.expect("queued");
        }

        // 5th concurrent request on same session is rejected immediately.
        let fifth = sample_file_request("fil_conc_slot_00000005", "ses_shared", generation);
        assert_eq!(
            broker.request_file(fifth).await,
            Err(TargetError::ConcurrencyLimit)
        );

        // Different session still succeeds concurrently.
        let other = sample_file_request("fil_conc_other_0000001", "ses_other", generation);
        let b = Arc::clone(&broker);
        let other_task = tokio::spawn({
            let req = other.clone();
            async move { b.request_file(req).await }
        });
        let queued_other = file_outbound.recv().await.expect("other queued");
        assert_eq!(queued_other.request_id, other.request_id);
        assert!(broker.complete_file(&file_pending, ok_file_response(&other, generation)));
        other_task.await.unwrap().expect("other session succeeds");

        // Release all 4 slots and verify a new request succeeds.
        for req in &reqs {
            assert!(broker.complete_file(&file_pending, ok_file_response(req, generation)));
        }
        for task in tasks {
            task.await.unwrap().expect("slot request succeeds");
        }
        let after = sample_file_request("fil_conc_after_0000001", "ses_shared", generation);
        let b = Arc::clone(&broker);
        let after_task = tokio::spawn({
            let req = after.clone();
            async move { b.request_file(req).await }
        });
        let _ = file_outbound.recv().await.expect("after queued");
        assert!(broker.complete_file(&file_pending, ok_file_response(&after, generation)));
        after_task.await.unwrap().expect("after release succeeds");
    }

    #[tokio::test]
    async fn file_broker_rejects_mismatched_generation_and_tampered_response() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let conn = broker.connect("env_file").expect("connect");
        let generation = conn.generation;
        let TargetConnection {
            mut file_outbound,
            file_pending,
            ..
        } = conn;

        let wrong_gen = sample_file_request("fil_wrong_gen_00000001", "ses_file", generation + 1);
        assert_eq!(
            broker.request_file(wrong_gen).await,
            Err(TargetError::GenerationMismatch)
        );

        let req = sample_file_request("fil_tampered_000000001", "ses_file", generation);
        let b = Arc::clone(&broker);
        let task = tokio::spawn({
            let req = req.clone();
            async move { b.request_file(req).await }
        });
        let _ = file_outbound.recv().await.expect("queued");
        let mut tampered = ok_file_response(&req, generation);
        tampered.root = "/etc".into();
        assert!(broker.complete_file(&file_pending, tampered));
        assert_eq!(task.await.unwrap(), Err(TargetError::Mismatch));
    }

    fn sample_git_request(request_id: &str, session_id: &str, generation: u64) -> GitRequest {
        GitRequest {
            message_type: GIT_REQUEST_TYPE.into(),
            request_id: request_id.into(),
            session_id: session_id.into(),
            environment_id: "env_git".into(),
            instance_id: "opencode-work".into(),
            expected_system_account: "alice".into(),
            expected_generation: generation,
            root: "/tmp/workspace".into(),
            action: clowder_protocol::GIT_ACTION_DIFF.into(),
            path: "src/main.rs".into(),
            scope: Some(clowder_protocol::GitDiffScope::Unstaged),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn windows_direct_chat_does_not_grant_file_or_git_access_to_prior_linux_sessions() {
        let broker = TargetBroker::new(Arc::new(Presence::new()));
        let mut connection = broker
            .connect_with_capabilities(
                "env_file",
                DaemonCapabilities {
                    windows_direct_chat: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let generation = connection.generation;
        let file = sample_file_request("req_windows_file_0001", "ses_1", generation);
        let mut git = sample_git_request("req_windows_git_0002", "ses_1", generation);
        git.environment_id = file.environment_id.clone();
        assert_eq!(broker.request_file(file).await, Err(TargetError::Mismatch));
        assert_eq!(broker.request_git(git).await, Err(TargetError::Mismatch));
        assert!(connection.file_outbound.try_recv().is_err());
        assert!(connection.git_outbound.try_recv().is_err());
    }

    fn ok_git_response(req: &GitRequest, generation: u64) -> GitResponse {
        GitResponse {
            message_type: GIT_RESPONSE_TYPE.into(),
            request_id: req.request_id.clone(),
            session_id: req.session_id.clone(),
            environment_id: req.environment_id.clone(),
            instance_id: req.instance_id.clone(),
            connection_generation: generation,
            root: req.root.clone(),
            action: req.action.clone(),
            path: req.path.clone(),
            scope: req.scope,
            ok: true,
            complete: true,
            truncated: false,
            truncation_reason: None,
            content_kind: Some(clowder_protocol::GitContentKind::Diff),
            repo: Some(clowder_protocol::GitRepoInfo {
                is_worktree: false,
                branch: Some("main".into()),
                head_oid: Some("1".repeat(40)),
                unborn: false,
                clean: false,
            }),
            baseline: Some("index_to_worktree".into()),
            status_entries: Vec::new(),
            content: Some("diff --git a/src/main.rs b/src/main.rs\n".into()),
            size_bytes: Some(39),
            digest: Some("c".repeat(64)),
            binary: false,
            submodule: false,
            renamed: false,
            error: None,
        }
    }

    fn worktree_probe(generation: u64) -> WorktreeProbe {
        WorktreeProbe {
            request_id: "development_request_001".into(),
            generation,
            permit: clowder_protocol::WorktreePermit {
                isolated_linux: true,
                username: "alice".into(),
                repo: "demo/client".into(),
                repo_id: 1,
                session_id: format!("dev_{}", "a".repeat(32)),
                environment_id: "env_git".into(),
                instance_id: "codex-work".into(),
                system_account: "trial".into(),
                uid: 1000,
                project: "/trial".into(),
                directory: "/trial/work".into(),
                common_dir: "/trial/work/.git".into(),
                directories: [(1, 1), (1, 2), (1, 3), (1, 3)],
                config_sha256: "a".repeat(64),
                branch: "feat/demo".into(),
            },
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_review_lookup_cannot_run_a_turn_or_accept_the_original_reply() {
        use clowder_protocol::{
            ReviewProbe, ReviewReply, ReviewRequest, ReviewResult, ReviewTarget,
        };
        let broker = Arc::new(TargetBroker::new(Arc::new(Presence::new())));
        let connect = |review_receipt| {
            broker
                .connect_with_capabilities(
                    "env_git",
                    DaemonCapabilities {
                        review: true,
                        review_lookup: true,
                        review_receipt,
                        ..Default::default()
                    },
                )
                .unwrap()
        };
        let mut old = connect(false);
        let probe = ReviewProbe {
            target: ReviewTarget {
                environment_id: "env_git".into(),
                system_account: "user".into(),
                instance_id: "codex".into(),
            },
            generation: old.generation,
            repo: "demo/client".into(),
            repo_id: 7,
            branch: "feat/demo".into(),
            version: WorktreeVersion {
                head: "a".repeat(40),
                tree: "b".repeat(40),
                manifest: "c".repeat(64),
            },
        };
        let original = ReviewRequest {
            request_id: "original_request_001".into(),
            job: Some(
                probe
                    .delegate(
                        "parent_000000001",
                        "dlg_000000000001",
                        "creq_000000000001",
                        "ses_000000000001",
                        "AC01".into(),
                    )
                    .unwrap(),
            ),
            probe,
        };
        let lookup = |generation, can_recover| {
            let request = original.clone();
            let b = broker.clone();
            tokio::spawn(async move {
                b.exchange_review(request, Some((generation, can_recover)))
                    .await
            })
        };
        let reply = |request| {
            Box::new(ReviewReply {
                request,
                result: Some(ReviewResult::Completed("late".into())),
            })
        };
        let legacy = lookup(old.generation, true);
        let frame = old.git_outbound.recv().await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&frame.payload).unwrap();
        assert_eq!(value["type"], "lookup_review");
        assert!(broker.complete_review(&old.git_pending, reply(original.clone())));
        assert!(legacy.await.unwrap().is_none());
        let mut new = connect(true);
        let other = lookup(new.generation, false);
        let frame = new.git_outbound.recv().await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&frame.payload).unwrap();
        assert_eq!(value["type"], "lookup_review");
        assert!(broker.complete_review(&new.git_pending, reply(original.clone())));
        assert!(other.await.unwrap().is_none());
        let pending = lookup(new.generation, true);
        let frame = new.git_outbound.recv().await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&frame.payload).unwrap();
        assert_eq!(value["type"], "recover_review");
        assert_eq!(value["generation"], new.generation);
        assert_eq!(value["request"], serde_json::json!(original));
        assert!(!broker.complete_review(&new.git_pending, reply(original.clone())));
        let mut echoed = original.clone();
        echoed.request_id = value["lookup_id"].as_str().unwrap().into();
        assert_ne!(echoed.request_id, original.request_id);
        assert!(broker.complete_review(&new.git_pending, reply(echoed)));
        assert!(matches!(
            pending.await.unwrap(),
            Some(ReviewResult::Completed(_))
        ));
        assert!(new.git_outbound.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn review_delivery_requires_registration_and_only_lookup_can_cross_generations() {
        use clowder_protocol::{
            DeliveryAction, DeliveryReply, DeliveryRequest, ReviewDelivery, ThreadOrigin,
        };
        let broker = Arc::new(TargetBroker::new(Arc::new(Presence::new())));
        let connect = |review_delivery| {
            broker
                .connect_with_capabilities(
                    "env_git",
                    DaemonCapabilities {
                        worktree_inspection: true,
                        review_delivery,
                        ..Default::default()
                    },
                )
                .unwrap()
        };
        let mut old = connect(false);
        let mut probe = worktree_probe(old.generation);
        probe.permit.session_id = "implementation_001".into();
        let mut request = DeliveryRequest {
            action: DeliveryAction::Send,
            delivery: ReviewDelivery {
                origin: ThreadOrigin {
                    bytes: 100,
                    sha256: "a".repeat(64),
                },
                task_id: "task".into(),
                attempt_id: "attempt".into(),
                revision: 7,
                authority: 3,
                generation: old.generation,
                review: "review_operation_001".into(),
                round: 1,
                version: WorktreeVersion {
                    head: "a".repeat(40),
                    tree: "b".repeat(40),
                    manifest: "c".repeat(64),
                },
                submit: ReviewDelivery::continuation(
                    &probe.permit,
                    "delivery_operation_001",
                    "finding",
                ),
            },
            probe,
        };
        assert!(broker.delivery(request.clone()).await.is_none());
        assert!(old.git_outbound.try_recv().is_err());
        let mut active = connect(true);
        request.delivery.generation = active.generation;
        request.probe.generation = active.generation;
        let dispatch = |request| {
            let broker = broker.clone();
            tokio::spawn(async move { broker.delivery(request).await })
        };
        let sent = dispatch(request.clone());
        active.git_outbound.recv().await.unwrap();
        let mut next = connect(true);
        let reply = |request| {
            Box::new(DeliveryReply {
                request,
                verified: true,
            })
        };
        assert!(!broker.complete_delivery(&active.git_pending, reply(request.clone())));
        assert!(sent.await.unwrap().is_none());
        request.probe.generation = next.generation;
        assert!(broker.delivery(request.clone()).await.is_none());
        assert!(next.git_outbound.try_recv().is_err());
        request.action = DeliveryAction::Lookup;
        let lookup = dispatch(request.clone());
        next.git_outbound.recv().await.unwrap();
        assert!(broker.complete_delivery(&next.git_pending, reply(request)));
        assert!(lookup.await.unwrap().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn development_requires_a_dedicated_connection_and_fences_late_replies() {
        let broker = Arc::new(TargetBroker::new(Arc::new(Presence::new())));
        let mut old = broker
            .connect_with_capabilities(
                "env_git",
                DaemonCapabilities {
                    worktree_inspection: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut request = clowder_protocol::DevelopmentProbe {
            probe: worktree_probe(old.generation),
            scope: clowder_protocol::DevelopmentScope {
                codex_version: "0.179.0".into(),
                files: vec!["main.rs".into()],
            },
            authority: 1,
        };
        assert!(broker.inspect_development(request.clone()).await.is_err());
        assert!(
            broker
                .sample_resources(request.probe.clone())
                .await
                .is_none()
        );
        assert!(old.git_outbound.try_recv().is_err());

        let mut device = broker
            .connect_with_capabilities(
                "env_git",
                DaemonCapabilities {
                    worktree_inspection: true,
                    resource_sample: true,
                    ..Default::default()
                },
            )
            .unwrap();
        for case in ["current", "other_tree", "invalid", "stale", "disconnected"] {
            let mut probe = request.probe.clone();
            probe.generation = device.generation;
            let work = tokio::spawn({
                let broker = broker.clone();
                let probe = probe.clone();
                async move { broker.sample_resources(probe).await }
            });
            let frame = device.git_outbound.recv().await.unwrap();
            assert!(
                matches!(serde_json::from_str(&frame.payload), Ok(WorktreeFrame::SampleResources(p)) if p == probe)
            );
            if case == "other_tree" {
                probe.permit.directories[1].1 += 1;
            }
            let mut sample = clowder_protocol::ResourceSample {
                sampled_ms: std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64,
                cpu_idle_percent: 20,
                memory_kib: 1024,
                disk_kib: 4096,
            };
            match case {
                "invalid" => sample.cpu_idle_percent = 101,
                "stale" => sample.sampled_ms -= 31_000,
                "disconnected" => broker.release_connection("env_git", device.generation),
                _ => {}
            }
            let reply = clowder_protocol::ResourceReply {
                probe,
                sample: Some(sample),
            };
            assert_eq!(
                broker.complete_sample(&device.git_pending, Box::new(reply)),
                case != "disconnected"
            );
            assert_eq!(work.await.unwrap().is_some(), case == "current");
        }
        let mut active = broker
            .connect_with_capabilities(
                "env_git",
                DaemonCapabilities {
                    development: true,
                    ..Default::default()
                },
            )
            .unwrap();
        request.probe.generation = active.generation;
        let mut patch = clowder_protocol::PatchRequest {
            target: request.clone(),
            base: WorktreeVersion {
                head: "a".repeat(40),
                tree: "b".repeat(40),
                manifest: "c".repeat(64),
            },
            task_id: "task".into(),
            attempt_id: "attempt".into(),
            revision: 2,
            answer: None,
        };
        assert!(broker.run_patch(patch.clone()).await.is_none());
        assert!(active.git_outbound.try_recv().is_err());
        let work = tokio::spawn({
            let broker = broker.clone();
            let request = request.clone();
            async move { broker.inspect_development(request).await }
        });
        active.git_outbound.recv().await.unwrap();
        let mut next = broker
            .connect_with_capabilities(
                "env_git",
                DaemonCapabilities {
                    development: true,
                    patch: true,
                    ..Default::default()
                },
            )
            .unwrap();
        patch.target.probe.generation = next.generation;
        let dispatch = tokio::spawn({
            let broker = broker.clone();
            let patch = patch.clone();
            async move { broker.run_patch(patch).await }
        });
        next.git_outbound.recv().await.unwrap();
        let _replaced = broker.connect("env_git").unwrap();
        let late = clowder_protocol::PatchReply {
            request: patch,
            progress: Some(clowder_protocol::PatchProgress {
                receipt: None,
                pending: None,
                test_exit: None,
            }),
        };
        assert!(!broker.complete_patch(&next.git_pending, Box::new(late)));
        assert!(dispatch.await.unwrap().is_none());
        let reply = clowder_protocol::DevelopmentInspection {
            request,
            version: Some(WorktreeVersion {
                head: "a".repeat(40),
                tree: "b".repeat(40),
                manifest: "c".repeat(64),
            }),
        };
        assert!(!broker.complete_development(&active.git_pending, Box::new(reply)));
        assert!(work.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn git_broker_timeout_discards_late_response_and_enforces_concurrency_and_binding() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::with_git_timeout(
            Duration::from_millis(30),
            Arc::clone(&presence),
        ));
        let conn = broker.connect("env_git").expect("connect");
        let generation = conn.generation;
        let TargetConnection {
            mut git_outbound,
            git_pending,
            ..
        } = conn;

        // Timeout discards late response without affecting connection.
        let req = sample_git_request("git_timeout_late_00001", "ses_git", generation);
        assert_eq!(
            broker.request_git(req.clone()).await,
            Err(TargetError::Timeout)
        );
        let queued = git_outbound.recv().await.expect("queued");
        assert!(queued.cancelled.borrow().to_owned());
        assert!(!broker.complete_git(&git_pending, ok_git_response(&req, generation)));

        // Generation mismatch and tampered binding/scope are rejected.
        let broker2 = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let conn2 = broker2.connect("env_git").expect("connect2");
        let gen2 = conn2.generation;
        let TargetConnection {
            mut git_outbound,
            git_pending,
            ..
        } = conn2;
        let wrong_gen = sample_git_request("git_wrong_gen_00000001", "ses_git", gen2 + 1);
        assert_eq!(
            broker2.request_git(wrong_gen).await,
            Err(TargetError::GenerationMismatch)
        );

        let req2 = sample_git_request("git_tampered_000000001", "ses_git", gen2);
        let b = Arc::clone(&broker2);
        let task = tokio::spawn({
            let req = req2.clone();
            async move { b.request_git(req).await }
        });
        let _ = git_outbound.recv().await.expect("queued");
        let mut tampered = ok_git_response(&req2, gen2);
        tampered.scope = Some(clowder_protocol::GitDiffScope::Staged);
        tampered.baseline = Some("head_to_index".into());
        assert!(broker2.complete_git(&git_pending, tampered));
        assert_eq!(task.await.unwrap(), Err(TargetError::Mismatch));
    }
}

#[cfg(test)]
mod blocked_record_tests {
    use super::*;
    use crate::presence::Presence;
    use clowder_protocol::{CapabilityEntry, CapabilitySource};
    use std::sync::Arc;

    /// A structurally valid projection for `oc-demo`: permission + interrupt
    /// supported, steer/config options unsupported.
    fn projection(tool: &str, generation: u64) -> TargetCapabilityProjection {
        let mut projection = TargetCapabilityProjection::blocked(tool, "oc-demo", generation);
        projection.supports_interrupt = CapabilityEntry::confirmed(true, CapabilitySource::Probe);
        projection.interactions.permission =
            CapabilityEntry::confirmed(true, CapabilitySource::Probe);
        projection.supports_steer =
            CapabilityEntry::confirmed(false, CapabilitySource::AdapterProjection);
        projection.supports_config_options =
            CapabilityEntry::confirmed(false, CapabilitySource::AdapterProjection);
        projection
    }

    #[test]
    fn blocked_record_ignores_compat_only_setters_until_valid_instance_answer() {
        let presence = Arc::new(Presence::new());
        let broker = TargetBroker::new(Arc::clone(&presence));
        let connection = broker.connect("env_blocked").expect("connect");
        let generation = connection.generation;
        broker.set_instance_tool("env_blocked", generation, "oc-demo", "opencode");

        // An invalid (stale-generation) projection fails the instance record
        // closed.
        broker.set_instance_capabilities(
            "env_blocked",
            generation,
            "oc-demo",
            vec!["permission".into()],
            true,
            Some(projection("opencode", generation + 1)),
        );
        assert!(!broker.supports_interrupt("env_blocked", generation, "oc-demo"));
        assert_eq!(
            broker.interrupt_capability("env_blocked", generation, "oc-demo"),
            None
        );

        // Compat-only setters must neither clear `blocked` nor write compat.
        broker.set_capabilities(
            "env_blocked",
            generation,
            "oc-demo",
            vec!["permission".into()],
            true,
        );
        broker.set_interaction_capabilities(
            "env_blocked",
            generation,
            "oc-demo",
            vec!["permission".into()],
        );
        broker.set_interrupt_capability("env_blocked", generation, "oc-demo", true);
        assert!(!broker.supports_interrupt("env_blocked", generation, "oc-demo"));
        assert_eq!(
            broker.interrupt_capability("env_blocked", generation, "oc-demo"),
            None
        );
        assert!(
            broker
                .interaction_capabilities("env_blocked", generation, "oc-demo")
                .is_empty()
        );
        let view = broker.session_capabilities_view("env_blocked", generation, "oc-demo", None);
        assert_eq!(view.capabilities.tool, "opencode");
        assert_eq!(
            view.capabilities.supports_interrupt.state,
            CapabilityState::Blocked
        );
        assert_eq!(view.interrupt_capability, "unknown");

        // A new valid instance answer clears `blocked`.
        broker.set_instance_capabilities(
            "env_blocked",
            generation,
            "oc-demo",
            vec!["permission".into()],
            true,
            Some(projection("opencode", generation)),
        );
        assert!(broker.supports_interrupt("env_blocked", generation, "oc-demo"));
        assert_eq!(
            broker.interrupt_capability("env_blocked", generation, "oc-demo"),
            Some(true)
        );
        assert_eq!(
            broker.interaction_capabilities("env_blocked", generation, "oc-demo"),
            vec!["permission".to_owned()]
        );
    }

    #[test]
    fn session_projection_with_catalog_tool_mismatch_fails_closed() {
        let presence = Arc::new(Presence::new());
        let broker = TargetBroker::new(Arc::clone(&presence));
        let connection = broker.connect("env_session_tool").expect("connect");
        let generation = connection.generation;
        broker.set_instance_tool("env_session_tool", generation, "oc-demo", "opencode");
        broker.set_instance_capabilities(
            "env_session_tool",
            generation,
            "oc-demo",
            vec!["permission".into()],
            true,
            Some(projection("opencode", generation)),
        );

        broker.set_session_capabilities(
            "env_session_tool",
            generation,
            "oc-demo",
            "session_bad",
            SessionCapabilityUpdate::Scoped {
                interactions: vec!["permission".into()],
                supports_interrupt: true,
                projection: Some(projection("codex", generation)),
            },
        );
        let bad = broker.session_capabilities_view(
            "env_session_tool",
            generation,
            "oc-demo",
            Some("session_bad"),
        );
        assert_eq!(bad.capabilities.tool, "opencode");
        assert!(bad.interactions.is_empty());
        assert!(!bad.supports_interrupt);
        assert_eq!(bad.interrupt_capability, "unknown");
        assert_eq!(
            bad.capabilities.supports_interrupt.state,
            CapabilityState::Blocked
        );
        // The instance record is untouched by the session fail-closed.
        assert_eq!(
            broker.interrupt_capability("env_session_tool", generation, "oc-demo"),
            Some(true)
        );

        broker.set_session_capabilities(
            "env_session_tool",
            generation,
            "oc-demo",
            "session_good",
            SessionCapabilityUpdate::Scoped {
                interactions: vec!["permission".into()],
                supports_interrupt: true,
                projection: Some(projection("opencode", generation)),
            },
        );
        let good = broker.session_capabilities_view(
            "env_session_tool",
            generation,
            "oc-demo",
            Some("session_good"),
        );
        assert_eq!(good.interactions, vec!["permission".to_owned()]);
        assert!(good.supports_interrupt);
        assert_eq!(good.interrupt_capability, "supported");
    }
}

#[cfg(test)]
mod chat_reference_capability_tests {
    use super::*;
    use crate::presence::Presence;
    use std::sync::Arc;

    #[test]
    fn chat_reference_capability_is_tri_state_for_unsupported_offline_and_generation_mismatch() {
        let presence = Arc::new(Presence::new());
        let broker = TargetBroker::new(Arc::clone(&presence));
        assert_eq!(
            broker.supports_chat_references("env_caps", 1),
            Err(TargetError::Unavailable)
        );

        let first = broker.connect("env_caps").expect("first connection");
        assert_eq!(
            broker.supports_chat_references("env_caps", first.generation),
            Ok(false)
        );
        broker.release_connection("env_caps", first.generation);
        assert_eq!(
            broker.supports_chat_references("env_caps", first.generation),
            Err(TargetError::Unavailable)
        );

        let second = broker
            .connect_with_capabilities(
                "env_caps",
                DaemonCapabilities {
                    chat_references: true,
                    ..Default::default()
                },
            )
            .expect("second connection");
        assert_eq!(
            broker.supports_chat_references("env_caps", second.generation),
            Ok(true)
        );
        assert_eq!(
            broker.supports_chat_references("env_caps", first.generation),
            Err(TargetError::GenerationMismatch)
        );

        let third = broker.connect("env_caps").expect("third connection");
        assert_eq!(
            broker.supports_chat_references("env_caps", third.generation),
            Ok(false)
        );
        assert_eq!(
            broker.supports_chat_references("env_caps", second.generation),
            Err(TargetError::GenerationMismatch)
        );
    }

    #[test]
    fn directory_catalog_pointer_handles_c1_c2_failures_overlimit_drop_guard_and_tool_cache() {
        use clowder_protocol::{
            CatalogCapabilitiesPresence, CatalogDigestInput, CatalogModelMember,
            ResolvedTargetCapabilities, ResolvedTargetToolSource, compute_catalog_digest_bytes,
            encode_hex_lower,
        };

        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let conn = broker.connect("env_cat").expect("connect");
        let generation = conn.generation;
        broker.set_instance_tool("env_cat", generation, "oc-1", "opencode");
        broker.set_delegation_capability("env_cat", generation, "oc-1", true);
        assert!(broker.with_generation_gate(|| {
            broker.supports_delegation_locked("env_cat", generation, "oc-1")
        }));

        let key = DirectoryCatalogKey {
            environment_id: "env_cat".into(),
            connection_generation: generation,
            instance_id: "oc-1".into(),
            requested_directory: "/work/link".into(),
        };
        let member = CatalogModelMember {
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet".into(),
            variant: String::new(),
        };
        let caps = ResolvedTargetCapabilities::all_blocked_catalog_cache();
        let make_snap = |canonical: &str, members: Vec<CatalogModelMember>| {
            let digest = compute_catalog_digest_bytes(CatalogDigestInput {
                environment_id: "env_cat",
                connection_generation: generation,
                instance_id: "oc-1",
                requested_directory: "/work/link",
                canonical_directory: canonical,
                tool: "opencode",
                supports_delegation: true,
                capabilities_presence: CatalogCapabilitiesPresence::Absent,
                capabilities: &caps,
                members: &members,
            })
            .unwrap();
            let est =
                DirectoryCatalogSnapshot::estimate_bytes(&key, canonical, "opencode", &members);
            DirectoryCatalogSnapshot {
                canonical_directory: canonical.to_owned(),
                revision: 0,
                digest,
                digest_hex: encode_hex_lower(&digest),
                tool: "opencode".into(),
                tool_source: ResolvedTargetToolSource::CatalogCache,
                supports_delegation: true,
                capabilities_presence: CatalogCapabilitiesPresence::Absent,
                capabilities: caps,
                members,
                estimated_bytes: est,
            }
        };

        // Publish C1 -> rev1.
        let snap_c1 = make_snap("/real/c1", vec![member.clone()]);
        let rev1 = broker
            .publish_directory_catalog_valid(key.clone(), snap_c1.clone())
            .expect("publish c1");
        assert!(broker.directory_catalog_total_bytes() > 0);
        assert_eq!(
            broker.directory_catalog_pointer_state(&key),
            Some((rev1, Some("/real/c1".into()), true))
        );

        // Concurrent probe finishes with C2 on same requested_directory -> rev2 > rev1.
        let snap_c2 = make_snap("/real/c2", vec![member.clone()]);
        let rev2 = broker
            .publish_directory_catalog_valid(key.clone(), snap_c2.clone())
            .expect("publish c2");
        assert!(rev2 > rev1);
        assert_eq!(
            broker.directory_catalog_pointer_state(&key),
            Some((rev2, Some("/real/c2".into()), true))
        );

        // Gate holding old C1 outcome MUST be rejected (revision/canonical mismatch).
        let old_c1_check = broker.with_generation_gate(|| {
            broker.verify_directory_catalog_locked(
                &key,
                rev1,
                "/real/c1",
                &snap_c1.digest,
                &member,
                "opencode",
                ResolvedTargetToolSource::CatalogCache,
                &caps,
            )
        });
        assert_eq!(
            old_c1_check,
            Err(DirectoryCatalogVerifyError::GenerationMismatch)
        );

        // Gate holding C2 outcome succeeds.
        let c2_check = broker.with_generation_gate(|| {
            broker.verify_directory_catalog_locked(
                &key,
                rev2,
                "/real/c2",
                &snap_c2.digest,
                &member,
                "opencode",
                ResolvedTargetToolSource::CatalogCache,
                &caps,
            )
        });
        assert_eq!(c2_check, Ok(()));

        // Synchronous drop guard (cancelled probe) immediately advances revision
        // and writes invalid pointer; old C2 gate is rejected.
        {
            let _guard = DirectoryProbeInvalidationGuard::new(Arc::clone(&broker), key.clone());
        }
        let (rev3, canonical3, valid3) = broker
            .directory_catalog_pointer_state(&key)
            .expect("pointer exists");
        assert!(rev3 > rev2);
        assert_eq!(canonical3, None);
        assert!(!valid3);
        assert_eq!(broker.directory_catalog_total_bytes(), 0);
        let stale_after_cancel = broker.with_generation_gate(|| {
            broker.verify_directory_catalog_locked(
                &key,
                rev2,
                "/real/c2",
                &snap_c2.digest,
                &member,
                "opencode",
                ResolvedTargetToolSource::CatalogCache,
                &caps,
            )
        });
        assert_eq!(
            stale_after_cancel,
            Err(DirectoryCatalogVerifyError::GenerationMismatch)
        );

        // Re-publish valid snapshot, then exceed total budget -> writes invalid pointer and clears old snapshot.
        let rev4 = broker
            .publish_directory_catalog_valid(key.clone(), snap_c2.clone())
            .expect("publish c2 again");
        assert!(rev4 > rev3);
        broker.set_directory_catalog_total_budget_for_test(100);
        assert_eq!(
            broker.publish_directory_catalog_valid(key.clone(), snap_c2.clone()),
            Err(CatalogPublishError::LimitExceeded)
        );
        let (rev5, _, valid5) = broker.directory_catalog_pointer_state(&key).unwrap();
        assert!(rev5 > rev4);
        assert!(!valid5);
        assert_eq!(broker.directory_catalog_total_bytes(), 0);

        // Restore budget, publish, then evict list_instances tool cache -> gate fails closed.
        broker.set_directory_catalog_total_budget_for_test(MAX_CATALOG_TOTAL_BYTES);
        let rev6 = broker
            .publish_directory_catalog_valid(key.clone(), snap_c2.clone())
            .expect("publish after budget restore");
        broker.evict_instance_tool_cache("env_cat", generation, "oc-1");
        let after_evict = broker.with_generation_gate(|| {
            broker.verify_directory_catalog_locked(
                &key,
                rev6,
                "/real/c2",
                &snap_c2.digest,
                &member,
                "opencode",
                ResolvedTargetToolSource::CatalogCache,
                &caps,
            )
        });
        assert_eq!(
            after_evict,
            Err(DirectoryCatalogVerifyError::CapabilityUnsupported)
        );

        // Global concurrent delegation probe limit is exactly 64.
        let mut permits = Vec::new();
        for _ in 0..MAX_CONCURRENT_DELEGATION_PROBES {
            permits.push(
                broker
                    .try_acquire_delegation_probe_permit()
                    .expect("permit within 64"),
            );
        }
        assert!(broker.try_acquire_delegation_probe_permit().is_none());
        drop(permits);
        assert!(broker.try_acquire_delegation_probe_permit().is_some());
    }

    #[test]
    fn directory_catalog_real_constants_64kib_snapshot_8mib_total_and_invalid_pointer_cap() {
        use clowder_protocol::{
            CatalogCapabilitiesPresence, CatalogDigestInput, CatalogModelMember,
            ResolvedTargetCapabilities, ResolvedTargetToolSource, compute_catalog_digest_bytes,
            encode_hex_lower,
        };

        let presence = Arc::new(Presence::new());
        // Use REAL default constants: MAX_CATALOG_SNAPSHOT_BYTES (64 KiB) and MAX_CATALOG_TOTAL_BYTES (8 MiB).
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let conn = broker.connect("env_budget").expect("connect");
        let generation = conn.generation;
        broker.set_instance_tool("env_budget", generation, "oc-1", "opencode");
        broker.set_delegation_capability("env_budget", generation, "oc-1", true);

        let caps = ResolvedTargetCapabilities::all_blocked_catalog_cache();
        let make_member_snap = |req_dir: &str, members: Vec<CatalogModelMember>| {
            let key = DirectoryCatalogKey {
                environment_id: "env_budget".into(),
                connection_generation: generation,
                instance_id: "oc-1".into(),
                requested_directory: req_dir.to_owned(),
            };
            let canonical = format!("/real{req_dir}");
            let digest = compute_catalog_digest_bytes(CatalogDigestInput {
                environment_id: "env_budget",
                connection_generation: generation,
                instance_id: "oc-1",
                requested_directory: req_dir,
                canonical_directory: &canonical,
                tool: "opencode",
                supports_delegation: true,
                capabilities_presence: CatalogCapabilitiesPresence::Absent,
                capabilities: &caps,
                members: &members,
            })
            .unwrap();
            let est =
                DirectoryCatalogSnapshot::estimate_bytes(&key, &canonical, "opencode", &members);
            (
                key,
                DirectoryCatalogSnapshot {
                    canonical_directory: canonical,
                    revision: 0,
                    digest,
                    digest_hex: encode_hex_lower(&digest),
                    tool: "opencode".into(),
                    tool_source: ResolvedTargetToolSource::CatalogCache,
                    supports_delegation: true,
                    capabilities_presence: CatalogCapabilitiesPresence::Absent,
                    capabilities: caps,
                    members,
                    estimated_bytes: est,
                },
            )
        };

        // 1. Single snapshot > real MAX_CATALOG_SNAPSHOT_BYTES (64 KiB) fails closed with LimitExceeded.
        let mut oversized_members: Vec<CatalogModelMember> = (0..220)
            .map(|i| CatalogModelMember {
                provider_id: format!("prov_{:0>120}", i),
                model_id: format!("model_{:0>120}", i),
                variant: format!("var_{:0>60}", i),
            })
            .collect();
        oversized_members.sort_unstable();
        let (over_key, over_snap) = make_member_snap("/over64k", oversized_members);
        assert!(over_snap.estimated_bytes > MAX_CATALOG_SNAPSHOT_BYTES);
        assert_eq!(
            broker.publish_directory_catalog_valid(over_key.clone(), over_snap),
            Err(CatalogPublishError::LimitExceeded)
        );
        assert_eq!(broker.directory_catalog_total_bytes(), 0);
        let (_, over_canon, over_valid) = broker
            .directory_catalog_pointer_state(&over_key)
            .expect("invalid pointer recorded");
        assert_eq!(over_canon, None);
        assert!(!over_valid);

        // 2. Real MAX_CATALOG_TOTAL_BYTES (8 MiB) without altering budget:
        //    each valid snapshot is ~63 KiB (<= 64 KiB). Publishing distinct requested_directories
        //    fills right up to 8 MiB and the very next snapshot hits LimitExceeded!
        let mut big_valid_members: Vec<CatalogModelMember> = (0..200)
            .map(|i| CatalogModelMember {
                provider_id: format!("prov_{:0>120}", i),
                model_id: format!("model_{:0>120}", i),
                variant: format!("var_{:0>40}", i),
            })
            .collect();
        big_valid_members.sort_unstable();
        let (_, probe_snap) = make_member_snap("/d/0000", big_valid_members.clone());
        assert!(
            probe_snap.estimated_bytes > 60 * 1024
                && probe_snap.estimated_bytes <= MAX_CATALOG_SNAPSHOT_BYTES,
            "snapshot size {} must be in (60KiB, 64KiB]",
            probe_snap.estimated_bytes
        );

        let mut published_count = 0usize;
        let mut hit_8mib_limit = false;
        for idx in 0..200 {
            let dir = format!("/d/{idx:04}");
            let (key, snap) = make_member_snap(&dir, big_valid_members.clone());
            match broker.publish_directory_catalog_valid(key.clone(), snap) {
                Ok(_) => published_count += 1,
                Err(CatalogPublishError::LimitExceeded) => {
                    hit_8mib_limit = true;
                    assert!(
                        broker.directory_catalog_total_bytes() + probe_snap.estimated_bytes
                            > MAX_CATALOG_TOTAL_BYTES
                    );
                    assert!(broker.directory_catalog_total_bytes() <= MAX_CATALOG_TOTAL_BYTES);
                    let (_, canon, valid) = broker.directory_catalog_pointer_state(&key).unwrap();
                    assert_eq!(canon, None);
                    assert!(!valid);
                    break;
                }
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
        assert!(
            hit_8mib_limit,
            "real 8 MiB catalog total budget must reject overflow"
        );
        assert!(
            published_count >= 120,
            "expected >=120 ~63KiB snapshots in 8MiB, got {published_count}"
        );
        assert!(
            broker.instance_supports_delegation_from_directory_snapshots(
                "env_budget",
                generation,
                "oc-1"
            )
        );

        // 3. Invalid-only pointer map stays bounded (<= MAX_INVALID_DIRECTORY_POINTERS).
        for idx in 0..(MAX_INVALID_DIRECTORY_POINTERS + 64) {
            let key = DirectoryCatalogKey {
                environment_id: "env_budget".into(),
                connection_generation: generation,
                instance_id: "oc-1".into(),
                requested_directory: format!("/invalid_probe/{idx}"),
            };
            broker.publish_directory_catalog_invalid(&key);
        }
        let invalid_count = {
            let _gate = broker.lock_gate();
            broker
                .directory_catalog
                .lock()
                .unwrap()
                .pointers
                .values()
                .filter(|p| p.value.is_none())
                .count()
        };
        assert!(invalid_count <= MAX_INVALID_DIRECTORY_POINTERS);
    }

    #[tokio::test]
    async fn check_directory_wire_rejects_present_invalid_even_when_ok_false_and_preserves_absent_or_valid()
     {
        use clowder_protocol::{
            CapabilityEntry, CapabilitySource, InteractionCapabilityEntries, parse_target_response,
        };

        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(presence));
        let mut conn = broker.connect("env_h01_wire").unwrap();
        let generation = conn.generation;
        let pending = Arc::clone(&conn.pending);

        let valid_proj = TargetCapabilityProjection {
            tool: "opencode".into(),
            instance_id: "oc-1".into(),
            connection_generation: generation,
            interactions: InteractionCapabilityEntries {
                permission: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
                question: CapabilityEntry::confirmed(false, CapabilitySource::Probe),
            },
            supports_interrupt: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
            supports_history_replay: CapabilityEntry::BLOCKED,
            supports_permission_reject_message: CapabilityEntry::BLOCKED,
            supports_steer: CapabilityEntry::BLOCKED,
            supports_tool_injection: CapabilityEntry::BLOCKED,
            supports_config_options: CapabilityEntry::BLOCKED,
            config_options: Vec::new(),
        };
        let mut wrong_gen_proj = valid_proj.clone();
        wrong_gen_proj.connection_generation = generation + 99;
        let mut wrong_inst_proj = valid_proj.clone();
        wrong_inst_proj.instance_id = "other-inst".into();

        let invalid_cases: Vec<(&str, serde_json::Value, CapabilityParseErrorKind)> = vec![
            (
                "null",
                serde_json::Value::Null,
                CapabilityParseErrorKind::NullValue,
            ),
            (
                "wrong_type_str",
                serde_json::json!("not-an-object"),
                CapabilityParseErrorKind::WrongType,
            ),
            (
                "wrong_type_num",
                serde_json::json!(42),
                CapabilityParseErrorKind::WrongType,
            ),
            (
                "malformed_shape",
                serde_json::json!({"tool": "opencode", "bad": true}),
                CapabilityParseErrorKind::MalformedShape,
            ),
            (
                "wrong_generation_projection",
                serde_json::to_value(&wrong_gen_proj).unwrap(),
                CapabilityParseErrorKind::ValidationFailed,
            ),
            (
                "wrong_instance_projection",
                serde_json::to_value(&wrong_inst_proj).unwrap(),
                CapabilityParseErrorKind::ValidationFailed,
            ),
        ];

        for (label, bad_caps, expected_kind) in invalid_cases {
            let broker_c = Arc::clone(&broker);
            let check_fut = tokio::spawn(async move {
                broker_c
                    .check_directory_wire("env_h01_wire", "oc-1", "/work", generation, "alice")
                    .await
            });
            let req = conn.outbound.recv().await.expect("check request");
            let parsed: serde_json::Value = serde_json::from_str(&req.payload).unwrap();
            let raw = serde_json::json!({
                "type": TARGET_RESPONSE_TYPE,
                "request_id": parsed["request_id"],
                "environment_id": "env_h01_wire",
                "action": TARGET_ACTION_CHECK_DIRECTORY,
                "ok": false,
                "instance_id": "oc-1",
                "directory": "/work",
                "interactions": ["permission"],
                "supports_interrupt": true,
                "supports_delegation": true,
                "capabilities": bad_caps,
                "error": "invalid_directory",
            })
            .to_string();
            let wire = parse_target_response(&raw).expect("parse wire");
            assert!(broker.complete_wire(&pending, wire));

            let (res_gen, response, cap_wire, rejected) = check_fut
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("{label}: unexpected err {e:?}"));
            assert_eq!(res_gen, generation, "{label}");
            assert!(!response.ok, "{label}");
            assert!(rejected, "{label}: capabilities_rejected must be true");
            assert!(response.interactions.is_empty(), "{label}");
            assert!(!response.supports_interrupt, "{label}");
            assert!(!response.supports_delegation, "{label}");
            assert!(response.capabilities.is_none(), "{label}");
            match cap_wire {
                TargetCapabilitiesWire::PresentInvalid(inv) => {
                    assert!(inv.raw_present, "{label}");
                    assert_eq!(inv.parse_error_kind, expected_kind, "{label}");
                }
                other => panic!("{label}: expected PresentInvalid, got {other:?}"),
            }
        }

        // Negative checks: ok=false with Absent or valid PresentValid must NOT set capabilities_rejected
        // and must keep response.capabilities = None.
        for (label, maybe_caps) in [
            ("ok_false_absent", None),
            (
                "ok_false_valid_projection",
                Some(serde_json::to_value(&valid_proj).unwrap()),
            ),
        ] {
            let broker_c = Arc::clone(&broker);
            let check_fut = tokio::spawn(async move {
                broker_c
                    .check_directory_wire("env_h01_wire", "oc-1", "/work", generation, "alice")
                    .await
            });
            let req = conn.outbound.recv().await.expect("check request");
            let parsed: serde_json::Value = serde_json::from_str(&req.payload).unwrap();
            let mut obj = serde_json::json!({
                "type": TARGET_RESPONSE_TYPE,
                "request_id": parsed["request_id"],
                "environment_id": "env_h01_wire",
                "action": TARGET_ACTION_CHECK_DIRECTORY,
                "ok": false,
                "instance_id": "oc-1",
                "directory": "/work",
                "error": "invalid_directory",
            });
            if let Some(caps) = maybe_caps.clone() {
                obj["capabilities"] = caps;
            }
            let wire = parse_target_response(&obj.to_string()).expect("parse wire");
            assert!(broker.complete_wire(&pending, wire));

            let (_, response, cap_wire, rejected) = check_fut.await.unwrap().unwrap();
            assert!(!response.ok, "{label}");
            assert!(!rejected, "{label}: must NOT reject absent/valid");
            assert!(response.capabilities.is_none(), "{label}");
            if maybe_caps.is_some() {
                assert!(
                    matches!(cap_wire, TargetCapabilitiesWire::PresentValid(_)),
                    "{label}"
                );
            } else {
                assert!(
                    matches!(cap_wire, TargetCapabilitiesWire::Absent),
                    "{label}"
                );
            }
        }
    }
}

#[cfg(test)]
mod target_capacity_tests {
    use super::*;
    use crate::presence::Presence;
    use tokio::time::timeout;

    fn test_limits() -> TargetBrokerLimits {
        TargetBrokerLimits {
            global_in_flight: 3,
            check_in_flight_per_conn: 2,
            list_in_flight_per_conn: 1,
            outbound_capacity: 8,
            cancel_capacity: 4,
        }
    }

    fn list_response(request_id: &str, environment_id: &str) -> TargetResponse {
        TargetResponse {
            bot_memory_proof: None,
            supports_bot_prompt: false,
            message_type: TARGET_RESPONSE_TYPE.to_owned(),
            request_id: request_id.to_owned(),
            environment_id: environment_id.to_owned(),
            action: TARGET_ACTION_LIST_INSTANCES.to_owned(),
            ok: true,
            instances: Vec::new(),
            instance_id: None,
            directory: None,
            canonical_directory: None,
            models: Vec::new(),
            interactions: Vec::new(),
            supports_interrupt: false,
            supports_delegation: false,
            capabilities: None,
            error: None,
        }
    }

    fn request_id_from_item(item: &TargetOutbound) -> (String, serde_json::Value) {
        let parsed: serde_json::Value = serde_json::from_str(&item.payload).unwrap();
        (item.request_id.clone(), parsed)
    }

    #[tokio::test]
    async fn target_broker_enforces_per_conn_lane_and_global_limits_without_starving_list() {
        let presence = Arc::new(Presence::new());
        let limits = test_limits();
        let broker = Arc::new(
            TargetBroker::with_timeout(Duration::from_secs(3), Arc::clone(&presence))
                .with_target_limits(limits),
        );
        let conn = broker.connect("env_limits").expect("connect");
        let generation = conn.generation;
        let TargetConnection {
            mut outbound,
            pending,
            ..
        } = conn;

        let mut checks = Vec::new();
        for _ in 0..2 {
            let b = Arc::clone(&broker);
            checks.push(tokio::spawn(async move {
                b.check_directory_wire("env_limits", "oc-1", "/work", generation, "alice")
                    .await
            }));
        }
        let item_a = timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("check item")
            .expect("channel open");
        let item_b = timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("check item")
            .expect("channel open");
        assert_ne!(
            request_id_from_item(&item_a).0,
            request_id_from_item(&item_b).0
        );

        assert_eq!(
            broker
                .check_directory_wire("env_limits", "oc-1", "/work", generation, "alice")
                .await,
            Err(TargetError::ConcurrencyLimit)
        );

        // list_instances uses its independent fast lane while check is full.
        let b = Arc::clone(&broker);
        let list_task =
            tokio::spawn(async move { b.request_instances("env_limits", "alice").await });
        let list_item = timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("list item")
            .expect("channel open");
        let (list_request_id, _) = request_id_from_item(&list_item);
        assert_eq!(
            broker.request_instances("env_limits", "alice").await,
            Err(TargetError::ConcurrencyLimit),
            "list lane has its own per-connection cap"
        );
        assert!(broker.complete(&pending, list_response(&list_request_id, "env_limits")));
        let (_, list_response) = timeout(Duration::from_secs(1), list_task)
            .await
            .expect("list task")
            .unwrap()
            .expect("list ok");
        assert!(list_response.ok);

        // Offline / stale generation still fail with their exact errors while full.
        assert_eq!(
            broker.request_instances("env_missing", "alice").await,
            Err(TargetError::Unavailable)
        );
        assert_eq!(
            broker
                .check_directory_wire("env_limits", "oc-1", "/work", generation + 1, "alice",)
                .await,
            Err(TargetError::GenerationMismatch)
        );

        // Global limit: env_limits holds 2 global permits; env_global2 takes 1.
        let conn2 = broker.connect("env_global2").expect("connect 2");
        let generation2 = conn2.generation;
        let TargetConnection {
            outbound: mut outbound2,
            pending: _pending2,
            ..
        } = conn2;
        let b2 = Arc::clone(&broker);
        let check2 = tokio::spawn(async move {
            b2.check_directory_wire("env_global2", "oc-1", "/work", generation2, "alice")
                .await
        });
        let _item2 = timeout(Duration::from_secs(1), outbound2.recv())
            .await
            .expect("global2 item")
            .expect("channel open");

        let conn3 = broker.connect("env_global3").expect("connect 3");
        let generation3 = conn3.generation;
        let TargetConnection {
            outbound: mut outbound3,
            ..
        } = conn3;
        assert_eq!(
            broker.request_instances("env_global3", "alice").await,
            Err(TargetError::ConcurrencyLimit),
            "global cap rejects even on an empty connection lane"
        );
        assert_eq!(
            broker.request_instances("env_missing", "alice").await,
            Err(TargetError::Unavailable)
        );
        assert_eq!(
            broker
                .check_directory_wire("env_global3", "oc-1", "/work", generation3 + 1, "alice")
                .await,
            Err(TargetError::GenerationMismatch)
        );
        assert!(outbound3.try_recv().is_err());

        for task in checks {
            task.abort();
            let _ = task.await;
        }
        check2.abort();
        let _ = check2.await;
        assert_eq!(
            broker.global_in_flight.available_permits(),
            limits.global_in_flight
        );
    }

    #[tokio::test]
    async fn target_broker_bounded_outbound_queue_rejects_when_full_and_recovers() {
        let presence = Arc::new(Presence::new());
        let limits = TargetBrokerLimits {
            global_in_flight: 8,
            check_in_flight_per_conn: 4,
            list_in_flight_per_conn: 4,
            outbound_capacity: 2,
            cancel_capacity: 4,
        };
        let broker = Arc::new(
            TargetBroker::with_timeout(Duration::from_secs(3), Arc::clone(&presence))
                .with_target_limits(limits),
        );
        let conn = broker.connect("env_bounded").expect("connect");
        let generation = conn.generation;
        let TargetConnection {
            mut outbound,
            pending,
            mut target_cancel_outbound,
            ..
        } = conn;

        let mut waiters = Vec::new();
        for _ in 0..2 {
            let b = Arc::clone(&broker);
            waiters.push(tokio::spawn(async move {
                b.check_directory_wire("env_bounded", "oc-1", "/work", generation, "alice")
                    .await
            }));
        }
        // Wait until both dispatches are registered and queued without draining
        // the bounded outbound channel.
        {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            loop {
                let queued = {
                    let connections = broker
                        .connections
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let entry = connections.get("env_bounded").expect("entry");
                    entry
                        .pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .len()
                };
                if queued == 2 {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "dispatches did not enqueue"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        // Detached dispatches leave two cancelled tombstones in the bounded queue.
        for waiter in waiters {
            waiter.abort();
            let _ = waiter.await;
        }
        assert!(target_cancel_outbound.try_recv().is_err());
        {
            let connections = broker
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = connections.get("env_bounded").expect("entry");
            assert_eq!(
                entry
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len(),
                0
            );
            assert_eq!(
                entry.check_in_flight.available_permits(),
                limits.check_in_flight_per_conn
            );
            assert_eq!(
                entry.list_in_flight.available_permits(),
                limits.list_in_flight_per_conn
            );
        }
        assert_eq!(
            broker.global_in_flight.available_permits(),
            limits.global_in_flight
        );

        // The queue is full of tombstones: admit fast-fails and rolls back.
        assert_eq!(
            broker
                .check_directory_wire("env_bounded", "oc-1", "/work", generation, "alice")
                .await,
            Err(TargetError::ConcurrencyLimit)
        );
        {
            let connections = broker
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = connections.get("env_bounded").expect("entry");
            assert_eq!(
                entry
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len(),
                0
            );
            assert_eq!(
                entry.check_in_flight.available_permits(),
                limits.check_in_flight_per_conn
            );
        }
        assert_eq!(
            broker.global_in_flight.available_permits(),
            limits.global_in_flight
        );

        // Drain tombstones and confirm a new request is admitted normally.
        for _ in 0..2 {
            let tombstone = timeout(Duration::from_secs(1), outbound.recv())
                .await
                .expect("tombstone")
                .expect("channel open");
            assert!(*tombstone.cancelled.borrow());
        }
        let b = Arc::clone(&broker);
        let recovered =
            tokio::spawn(async move { b.request_instances("env_bounded", "alice").await });
        let queued = timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("recovered item")
            .expect("channel open");
        let (request_id, _) = request_id_from_item(&queued);
        assert!(broker.complete(&pending, list_response(&request_id, "env_bounded")));
        let (_, response) = timeout(Duration::from_secs(1), recovered)
            .await
            .expect("recovered task")
            .unwrap()
            .expect("recovered ok");
        assert!(response.ok);
        assert_eq!(
            broker.global_in_flight.available_permits(),
            limits.global_in_flight
        );
    }

    #[tokio::test]
    async fn burst_cancel_timeout_disconnect_leaves_zero_leaked_permits_and_entries() {
        let presence = Arc::new(Presence::new());
        let limits = TargetBrokerLimits {
            global_in_flight: 4,
            check_in_flight_per_conn: 2,
            list_in_flight_per_conn: 2,
            outbound_capacity: 4,
            cancel_capacity: 4,
        };
        let broker = Arc::new(
            TargetBroker::with_timeout(Duration::from_millis(120), Arc::clone(&presence))
                .with_target_limits(limits),
        );
        let conn = broker.connect("env_burst").expect("connect");
        let generation = conn.generation;
        let TargetConnection {
            mut outbound,
            pending,
            mut target_cancel_outbound,
            ..
        } = conn;

        // 1. Success.
        let b = Arc::clone(&broker);
        let waiter = tokio::spawn(async move { b.request_instances("env_burst", "alice").await });
        let item = timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("success item")
            .expect("channel open");
        let (id, _) = request_id_from_item(&item);
        assert!(broker.complete(&pending, list_response(&id, "env_burst")));
        timeout(Duration::from_secs(1), waiter)
            .await
            .expect("success waiter")
            .unwrap()
            .expect("success ok");

        // 2. Concurrency limit (two check slots occupied), then cancel both.
        let mut checks = Vec::new();
        for _ in 0..2 {
            let b = Arc::clone(&broker);
            checks.push(tokio::spawn(async move {
                b.check_directory_wire("env_burst", "oc-1", "/work", generation, "alice")
                    .await
            }));
        }
        for _ in 0..2 {
            let item = timeout(Duration::from_secs(1), outbound.recv())
                .await
                .expect("check item")
                .expect("channel open");
            let _ = request_id_from_item(&item);
        }
        assert_eq!(
            broker
                .check_directory_wire("env_burst", "oc-1", "/work", generation, "alice")
                .await,
            Err(TargetError::ConcurrencyLimit)
        );
        for task in checks {
            task.abort();
            let _ = task.await;
        }

        // 3. Timeout cleans pending and returns permits.
        let b = Arc::clone(&broker);
        let timeout_waiter = tokio::spawn(async move {
            b.check_directory_wire("env_burst", "oc-1", "/work", generation, "alice")
                .await
        });
        let _timed_item = timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("timeout item")
            .expect("channel open");
        assert_eq!(
            timeout(Duration::from_secs(2), timeout_waiter)
                .await
                .expect("timeout waiter")
                .unwrap(),
            Err(TargetError::Timeout)
        );

        // 4. Replacement cancels old waiters without emitting target_cancel.
        let mut old_checks = Vec::new();
        for _ in 0..2 {
            let b = Arc::clone(&broker);
            old_checks.push(tokio::spawn(async move {
                b.check_directory_wire("env_burst", "oc-1", "/work", generation, "alice")
                    .await
            }));
        }
        for _ in 0..2 {
            let _ = timeout(Duration::from_secs(1), outbound.recv())
                .await
                .expect("old item")
                .expect("channel open");
        }
        let new_conn = broker.connect("env_burst").expect("replacement");
        let new_generation = new_conn.generation;
        assert!(new_generation > generation);
        for task in old_checks {
            assert_eq!(
                timeout(Duration::from_secs(1), task)
                    .await
                    .expect("old waiter")
                    .unwrap(),
                Err(TargetError::Unavailable)
            );
        }
        assert!(target_cancel_outbound.try_recv().is_err());
        drop(outbound);

        // 5. Dispatched cancellation emits exactly one bound target_cancel.
        let TargetConnection {
            outbound: mut new_outbound,
            pending: new_pending,
            target_cancel_outbound: mut new_cancel_outbound,
            ..
        } = new_conn;
        let b = Arc::clone(&broker);
        let cancel_waiter = tokio::spawn(async move {
            b.check_directory_wire("env_burst", "oc-1", "/work", new_generation, "alice")
                .await
        });
        let dispatched = timeout(Duration::from_secs(1), new_outbound.recv())
            .await
            .expect("dispatched item")
            .expect("channel open");
        let (cancel_request_id, _) = request_id_from_item(&dispatched);
        assert!(broker.with_generation_gate(|| {
            broker.mark_target_dispatched_locked("env_burst", new_generation, &cancel_request_id)
        }));
        cancel_waiter.abort();
        let _ = cancel_waiter.await;
        let cancel_item = timeout(Duration::from_secs(1), new_cancel_outbound.recv())
            .await
            .expect("target cancel item")
            .expect("cancel channel open");
        let cancel: TargetCancel = serde_json::from_str(&cancel_item.payload).unwrap();
        assert_eq!(cancel.message_type, TARGET_CANCEL_TYPE);
        assert_eq!(cancel.request_id, cancel_request_id);
        assert_eq!(cancel.environment_id, "env_burst");
        assert_eq!(cancel.connection_generation, Some(new_generation));
        assert_eq!(cancel_item.generation, new_generation);

        // All permits and pending entries are back to their starting state.
        assert_eq!(
            broker.global_in_flight.available_permits(),
            limits.global_in_flight
        );
        let connections = broker
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = connections.get("env_burst").expect("new entry");
        assert_eq!(
            entry
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            0
        );
        assert_eq!(
            entry.check_in_flight.available_permits(),
            limits.check_in_flight_per_conn
        );
        assert_eq!(
            entry.list_in_flight.available_permits(),
            limits.list_in_flight_per_conn
        );
        drop(connections);
        assert!(
            new_pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty()
        );
    }
}
