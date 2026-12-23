//! Codex adopt/resume/paged history recovery (#101).
//!
//! This private module implements the fail-closed recovery state machine
//! `AdoptStarting -> HistoryPaging -> Verified | NeedsVerification | Failed`.
//! It only accepts real, ordered, contiguous, non-overlapping pages whose
//! resume binding matches the persisted canonical directory, model and
//! generation. Native thread/turn/item IDs, upstream error text and cursors
//! never leave this module or appear in public events, errors or logs.

use std::collections::HashSet;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::client::CodexClient;
use super::types::MAX_CODEX_TURNS_PER_PAGE;
use crate::adapter::{MAX_MODEL_LABEL_CHARS, NativeTurnHandle};
use crate::opencode::{
    AdapterError, SafeError, SafeErrorCategory, TextEnded, ToolCall, ToolState, TurnResult,
    TurnStatus,
};

/// Bounded page size for `thread/turns/list` recovery paging.
pub const RECOVERY_MAX_PAGE_SIZE: u32 = 100;
pub const RECOVERY_DEFAULT_PAGE_SIZE: u32 = 100;
/// Hard bound on pages/turns accepted for one thread recovery.
pub const RECOVERY_MAX_PAGES: usize = 128;
pub const RECOVERY_MAX_TURNS: usize = 4096;
const MAX_EXPECTATION_FILE_BYTES: u64 = 1 << 20;
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Private recovery diagnostics. Only their public projection (an existing
/// verification reason from the protocol whitelist or an existing
/// `AdapterError`) may leave this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDiagnostic {
    HistoryGap,
    HistoryOverlap,
    HistoryAmbiguous,
    InvalidCursor,
    SessionBindingChanged,
    SessionMappingMissing,
    ProtocolFailure,
}

impl RecoveryDiagnostic {
    /// Map to the existing six-value verification reason whitelist.
    pub fn public_reason(self) -> Option<&'static str> {
        let reason = match self {
            Self::HistoryGap
            | Self::HistoryOverlap
            | Self::HistoryAmbiguous
            | Self::InvalidCursor => "history_incomplete",
            Self::SessionBindingChanged => "session_binding_changed",
            Self::SessionMappingMissing => "session_mapping_missing",
            Self::ProtocolFailure => return None,
        };
        debug_assert!(clowder_protocol::is_valid_verification_reason(reason));
        Some(reason)
    }

    /// Existing adapter error projection understood by `ChatService`.
    pub fn adapter_error(self) -> AdapterError {
        match self {
            Self::HistoryGap
            | Self::HistoryOverlap
            | Self::HistoryAmbiguous
            | Self::InvalidCursor => {
                AdapterError::Unsupported("codex paged history requires verification".into())
            }
            Self::SessionBindingChanged => {
                AdapterError::SessionBindingChanged("codex session binding changed".into())
            }
            Self::SessionMappingMissing => {
                AdapterError::SessionNotOwned("codex session mapping is missing".into())
            }
            Self::ProtocolFailure => {
                AdapterError::Protocol("codex recovery protocol failure".into())
            }
        }
    }
}

impl fmt::Display for RecoveryDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::HistoryGap => "codex history has a gap",
            Self::HistoryOverlap => "codex history has overlapping turns",
            Self::HistoryAmbiguous => "codex history is ambiguous",
            Self::InvalidCursor => "codex history cursor is invalid",
            Self::SessionBindingChanged => "codex session binding changed",
            Self::SessionMappingMissing => "codex session mapping is missing",
            Self::ProtocolFailure => "codex recovery protocol failure",
        };
        f.write_str(text)
    }
}

/// Fail-closed recovery state machine states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryState {
    AdoptStarting,
    HistoryPaging,
    Verified,
    NeedsVerification,
    Failed,
}

/// Persisted Clowder-side binding that a resumed thread must match.
#[derive(Clone, PartialEq, Eq)]
pub struct RecoveryBinding {
    pub canonical_directory: PathBuf,
    pub model: String,
    pub generation: u64,
}

impl fmt::Debug for RecoveryBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecoveryBinding")
            .field("canonical_directory", &"<directory>")
            .field("model", &self.model)
            .field("generation", &self.generation)
            .finish()
    }
}

/// Clowder-side expected history used to detect silent Codex project gaps.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryExpectation {
    pub turn_ids: Vec<String>,
    #[serde(default)]
    pub items_revision: Option<String>,
}

impl fmt::Debug for RecoveryExpectation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecoveryExpectation")
            .field("turn_count", &self.turn_ids.len())
            .field(
                "items_revision",
                &self.items_revision.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl RecoveryExpectation {
    pub fn new(turn_ids: Vec<String>) -> Self {
        Self {
            turn_ids,
            items_revision: None,
        }
    }

    pub fn with_items_revision(mut self, revision: impl Into<String>) -> Self {
        self.items_revision = Some(revision.into());
        self
    }
}

/// Recovery request for one persisted native thread.
#[derive(Clone)]
pub struct RecoveryRequest {
    pub native_session_id: String,
    pub binding: RecoveryBinding,
    pub current_generation: u64,
    pub expectation: RecoveryExpectation,
    pub page_size: u32,
}

impl fmt::Debug for RecoveryRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecoveryRequest")
            .field("native_session_id", &"<redacted>")
            .field("binding", &self.binding)
            .field("current_generation", &self.current_generation)
            .field("expectation", &self.expectation)
            .field("page_size", &self.page_size)
            .finish()
    }
}

#[derive(Clone)]
struct RecoveredItem {
    id: Option<String>,
    item_type: String,
    text: Option<String>,
    status: Option<String>,
}

#[derive(Clone)]
struct RecoveredTurn {
    id: String,
    status: String,
    items_view: Option<String>,
    items: Option<Vec<RecoveredItem>>,
}

impl fmt::Debug for RecoveredTurn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecoveredTurn")
            .field("id", &"<redacted>")
            .field("status", &self.status)
            .field("items_view", &self.items_view)
            .field("item_count", &self.items.as_ref().map_or(0, Vec::len))
            .finish()
    }
}

/// Verified paged history for one resumed thread.
#[derive(Clone)]
pub struct VerifiedHistory {
    thread_id: String,
    turns: Vec<RecoveredTurn>,
    items_revision: Option<String>,
    page_count: usize,
}

impl fmt::Debug for VerifiedHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedHistory")
            .field("thread_id", &"<redacted>")
            .field("turn_count", &self.turns.len())
            .field(
                "items_revision",
                &self.items_revision.as_ref().map(|_| "<redacted>"),
            )
            .field("page_count", &self.page_count)
            .finish()
    }
}

impl VerifiedHistory {
    pub fn turn_count(&self) -> usize {
        self.turns.len()
    }

    pub fn page_count(&self) -> usize {
        self.page_count
    }

    pub fn turn_ids(&self) -> impl Iterator<Item = &str> {
        self.turns.iter().map(|turn| turn.id.as_str())
    }

    pub fn turn_status(&self, turn_id: &str) -> Option<&str> {
        self.turns
            .iter()
            .find(|turn| turn.id == turn_id)
            .map(|turn| turn.status.as_str())
    }

    pub fn expectation(&self) -> RecoveryExpectation {
        RecoveryExpectation {
            turn_ids: self.turns.iter().map(|turn| turn.id.clone()).collect(),
            items_revision: self.items_revision.clone(),
        }
    }
}

/// Observable recovery result. Failure outcomes never carry verified history.
#[derive(Clone)]
pub struct RecoveryOutcome {
    pub state: RecoveryState,
    pub diagnostic: Option<RecoveryDiagnostic>,
    pub reason: Option<&'static str>,
    pub pages_read: usize,
    pub history: Option<Box<VerifiedHistory>>,
    pub transitions: Vec<RecoveryState>,
}

impl fmt::Debug for RecoveryOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecoveryOutcome")
            .field("state", &self.state)
            .field("diagnostic", &self.diagnostic)
            .field("reason", &self.reason)
            .field("pages_read", &self.pages_read)
            .field("has_history", &self.history.is_some())
            .field("transitions", &self.transitions)
            .finish()
    }
}

impl RecoveryOutcome {
    fn from_diagnostic(diagnostic: RecoveryDiagnostic, pages_read: usize) -> Self {
        let reason = diagnostic.public_reason();
        let state = if reason.is_some() {
            RecoveryState::NeedsVerification
        } else {
            RecoveryState::Failed
        };
        Self {
            state,
            diagnostic: Some(diagnostic),
            reason,
            pages_read,
            history: None,
            transitions: Vec::new(),
        }
    }

    pub fn public_reason(&self) -> Option<&'static str> {
        self.reason
    }

    pub fn adapter_error(&self) -> Option<AdapterError> {
        match self.state {
            RecoveryState::Verified => None,
            _ => self.diagnostic.map(RecoveryDiagnostic::adapter_error),
        }
    }
}

/// Persistence seam for the Clowder-side expected history. It writes only to
/// a caller-supplied controlled root and never touches the SQLite schema.
pub trait RecoveryExpectationStore {
    fn load(
        &self,
        native_session_id: &str,
    ) -> Result<Option<RecoveryExpectation>, RecoveryDiagnostic>;
    fn save(
        &self,
        native_session_id: &str,
        expectation: &RecoveryExpectation,
    ) -> Result<(), RecoveryDiagnostic>;
}

/// File-backed store under a controlled directory (0600 files, hashed names).
pub struct FileRecoveryExpectationStore {
    root: PathBuf,
}

impl fmt::Debug for FileRecoveryExpectationStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileRecoveryExpectationStore").finish()
    }
}

impl FileRecoveryExpectationStore {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, RecoveryDiagnostic> {
        let root = root.into();
        match std::fs::symlink_metadata(&root) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(RecoveryDiagnostic::ProtocolFailure);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o777 != 0o700 {
                        return Err(RecoveryDiagnostic::ProtocolFailure);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                create_private_dir(&root)?;
            }
            Err(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
        }
        let canonical =
            std::fs::canonicalize(&root).map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
        if !canonical.is_dir() || canonical != root {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        Ok(Self { root: canonical })
    }

    fn entry_path(&self, native_session_id: &str) -> Result<PathBuf, RecoveryDiagnostic> {
        if !super::valid_opaque_id(native_session_id) {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        let digest = Sha256::digest(native_session_id.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = self.root.join(format!("recovery-{hex}.json"));
        if !path.starts_with(&self.root) {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        Ok(path)
    }
}

impl RecoveryExpectationStore for FileRecoveryExpectationStore {
    fn load(
        &self,
        native_session_id: &str,
    ) -> Result<Option<RecoveryExpectation>, RecoveryDiagnostic> {
        let path = self.entry_path(native_session_id)?;
        #[cfg(unix)]
        let bytes = {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut file = match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
            };
            let meta = file
                .metadata()
                .map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
            if !meta.file_type().is_file()
                || meta.len() > MAX_EXPECTATION_FILE_BYTES
                || meta.permissions().mode() & 0o777 != 0o600
            {
                return Err(RecoveryDiagnostic::ProtocolFailure);
            }
            let mut bytes = Vec::new();
            (&mut file)
                .take(MAX_EXPECTATION_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
            if bytes.len() as u64 > MAX_EXPECTATION_FILE_BYTES {
                return Err(RecoveryDiagnostic::ProtocolFailure);
            }
            bytes
        };
        #[cfg(not(unix))]
        let bytes = {
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
            };
            if meta.file_type().is_symlink()
                || !meta.is_file()
                || meta.len() > MAX_EXPECTATION_FILE_BYTES
            {
                return Err(RecoveryDiagnostic::ProtocolFailure);
            }
            std::fs::read(&path).map_err(|_| RecoveryDiagnostic::ProtocolFailure)?
        };
        let expectation: RecoveryExpectation =
            serde_json::from_slice(&bytes).map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
        validate_expectation(&expectation)?;
        Ok(Some(expectation))
    }

    fn save(
        &self,
        native_session_id: &str,
        expectation: &RecoveryExpectation,
    ) -> Result<(), RecoveryDiagnostic> {
        validate_expectation(expectation)?;
        let path = self.entry_path(native_session_id)?;
        let bytes =
            serde_json::to_vec(expectation).map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
        if bytes.len() as u64 > MAX_EXPECTATION_FILE_BYTES {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::SeqCst);
        let temp = self.root.join(format!(
            ".recovery-{}-{}-{seq}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp)
            .map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
        if file.write_all(&bytes).is_err() || file.sync_all().is_err() {
            let _ = std::fs::remove_file(&temp);
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        drop(file);
        if std::fs::rename(&temp, &path).is_err() {
            let _ = std::fs::remove_file(&temp);
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        Ok(())
    }
}

fn create_private_dir(path: &Path) -> Result<(), RecoveryDiagnostic> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder
            .create(path)
            .map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
        let meta =
            std::fs::symlink_metadata(path).map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
        if meta.file_type().is_symlink()
            || !meta.is_dir()
            || meta.permissions().mode() & 0o777 != 0o700
        {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path).map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
    }
    Ok(())
}

/// Stateful recovery machine. Its transitions are recorded for tests and
/// diagnostics; failure outcomes never include verified history.
pub struct RecoveryMachine {
    request: RecoveryRequest,
    state: RecoveryState,
    transitions: Vec<RecoveryState>,
}

impl RecoveryMachine {
    pub fn new(request: RecoveryRequest) -> Self {
        Self {
            request,
            state: RecoveryState::AdoptStarting,
            transitions: vec![RecoveryState::AdoptStarting],
        }
    }

    pub fn state(&self) -> RecoveryState {
        self.state
    }

    pub fn transitions(&self) -> &[RecoveryState] {
        &self.transitions
    }

    fn transition(&mut self, state: RecoveryState) {
        self.state = state;
        if self.transitions.last() != Some(&state) {
            self.transitions.push(state);
        }
    }

    fn finish_diagnostic(
        &mut self,
        diagnostic: RecoveryDiagnostic,
        pages_read: usize,
    ) -> RecoveryOutcome {
        let mut outcome = RecoveryOutcome::from_diagnostic(diagnostic, pages_read);
        self.transition(outcome.state);
        outcome.transitions = self.transitions.clone();
        outcome
    }

    fn finish_verified(&mut self, history: VerifiedHistory, pages_read: usize) -> RecoveryOutcome {
        self.transition(RecoveryState::Verified);
        RecoveryOutcome {
            state: RecoveryState::Verified,
            diagnostic: None,
            reason: None,
            pages_read,
            history: Some(Box::new(history)),
            transitions: self.transitions.clone(),
        }
    }

    /// Adopt/resume binding-only verification used by `adopt_session`: send
    /// `thread/resume {threadId, excludeTurns:true}` and verify thread id,
    /// cwd/model binding and generation without paging history.
    pub async fn verify_resume_only(&mut self, client: &CodexClient) -> RecoveryOutcome {
        if let Err(diagnostic) = self.resume_binding(client).await {
            return self.finish_diagnostic(diagnostic, 0);
        }
        self.transition(RecoveryState::Verified);
        RecoveryOutcome {
            state: RecoveryState::Verified,
            diagnostic: None,
            reason: None,
            pages_read: 0,
            history: None,
            transitions: self.transitions.clone(),
        }
    }

    async fn resume_binding(&mut self, client: &CodexClient) -> Result<(), RecoveryDiagnostic> {
        validate_request(&self.request)?;
        if self.request.binding.generation != self.request.current_generation {
            return Err(RecoveryDiagnostic::SessionBindingChanged);
        }
        let resume_params = json!({
            "threadId": self.request.native_session_id,
            "excludeTurns": true,
        });
        let frame = client
            .request("thread/resume", Some(resume_params))
            .await
            .map_err(|_| RecoveryDiagnostic::ProtocolFailure)?;
        if frame.get("error").is_some() {
            return Err(classify_recovery_error_frame(&frame));
        }
        let result = frame
            .get("result")
            .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
        validate_resume_binding(
            &self.request.native_session_id,
            &self.request.binding,
            result,
        )
    }

    /// Run resume + paged history verification. Never retries or re-sends a
    /// prompt and never mutates persisted expectation state.
    pub async fn run(&mut self, client: &CodexClient) -> RecoveryOutcome {
        if let Err(diagnostic) = self.resume_binding(client).await {
            return self.finish_diagnostic(diagnostic, 0);
        }
        self.transition(RecoveryState::HistoryPaging);
        let mut accumulator = HistoryAccumulator::default();
        let mut seen_cursors = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut pages_read = 0usize;
        loop {
            if pages_read >= RECOVERY_MAX_PAGES {
                return self.finish_diagnostic(RecoveryDiagnostic::ProtocolFailure, pages_read);
            }
            let mut params = json!({
                "threadId": self.request.native_session_id,
                "limit": self.request.page_size,
                "sortDirection": "asc",
                "itemsView": "summary",
            });
            if let Some(cursor_value) = &cursor {
                params["cursor"] = json!(cursor_value);
            }
            let frame = match client.request("thread/turns/list", Some(params)).await {
                Ok(frame) => frame,
                Err(_) => {
                    return self.finish_diagnostic(RecoveryDiagnostic::ProtocolFailure, pages_read);
                }
            };
            if frame.get("error").is_some() {
                let diagnostic = classify_recovery_error_frame(&frame);
                return self.finish_diagnostic(diagnostic, pages_read);
            }
            let Some(result) = frame.get("result") else {
                return self.finish_diagnostic(RecoveryDiagnostic::ProtocolFailure, pages_read);
            };
            let page = match parse_turn_page(result, &self.request.native_session_id) {
                Ok(page) => page,
                Err(diagnostic) => return self.finish_diagnostic(diagnostic, pages_read),
            };
            let next_cursor = page.next_cursor.clone();
            if let Err(diagnostic) = accumulator.push(page) {
                return self.finish_diagnostic(diagnostic, pages_read);
            }
            pages_read += 1;
            match next_cursor {
                None => break,
                Some(next) => {
                    if !seen_cursors.insert(next.clone()) {
                        return self
                            .finish_diagnostic(RecoveryDiagnostic::InvalidCursor, pages_read);
                    }
                    cursor = Some(next);
                }
            }
        }
        match accumulator.finish(
            self.request.native_session_id.clone(),
            &self.request.expectation,
        ) {
            Ok(history) => self.finish_verified(history, pages_read),
            Err(diagnostic) => self.finish_diagnostic(diagnostic, pages_read),
        }
    }
}

/// Convenience one-shot recovery under the same state machine.
pub async fn adopt_and_verify(client: &CodexClient, request: RecoveryRequest) -> RecoveryOutcome {
    let mut machine = RecoveryMachine::new(request);
    machine.run(client).await
}

/// Validate a raw `thread/resume` result against the requested thread ID and
/// persisted binding. Never includes native IDs or upstream text in errors.
pub fn validate_resume_binding(
    requested_thread_id: &str,
    binding: &RecoveryBinding,
    result: &Value,
) -> Result<(), RecoveryDiagnostic> {
    if !super::valid_opaque_id(requested_thread_id) || validate_binding(binding).is_err() {
        return Err(RecoveryDiagnostic::SessionBindingChanged);
    }
    let object = result
        .as_object()
        .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
    let thread = object
        .get("thread")
        .and_then(Value::as_object)
        .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
    let thread_id = thread
        .get("id")
        .and_then(Value::as_str)
        .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
    if !super::valid_opaque_id(thread_id) {
        return Err(RecoveryDiagnostic::ProtocolFailure);
    }
    if thread_id != requested_thread_id {
        return Err(RecoveryDiagnostic::SessionBindingChanged);
    }
    let expected_cwd = binding
        .canonical_directory
        .to_str()
        .ok_or(RecoveryDiagnostic::SessionBindingChanged)?;
    let result_cwd = object
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or(RecoveryDiagnostic::SessionBindingChanged)?;
    if result_cwd != expected_cwd {
        return Err(RecoveryDiagnostic::SessionBindingChanged);
    }
    let result_model = object
        .get("model")
        .and_then(Value::as_str)
        .ok_or(RecoveryDiagnostic::SessionBindingChanged)?;
    if result_model != binding.model {
        return Err(RecoveryDiagnostic::SessionBindingChanged);
    }
    if let Some(value) = thread.get("cwd")
        && !value.is_null()
        && value.as_str() != Some(expected_cwd)
    {
        return Err(RecoveryDiagnostic::SessionBindingChanged);
    }
    if let Some(value) = thread.get("model")
        && !value.is_null()
        && value.as_str() != Some(binding.model.as_str())
    {
        return Err(RecoveryDiagnostic::SessionBindingChanged);
    }
    if let Some(value) = thread.get("historyMode") {
        match value.as_str() {
            Some("paginated") => {}
            Some(_) => return Err(RecoveryDiagnostic::HistoryAmbiguous),
            None => return Err(RecoveryDiagnostic::ProtocolFailure),
        }
    }
    Ok(())
}

/// Classify a JSON-RPC error frame returned by resume or paged history reads.
/// The raw error message (which may echo cursors or native IDs) is inspected
/// in-memory only and never stored, formatted or propagated.
pub fn classify_recovery_error_frame(frame: &Value) -> RecoveryDiagnostic {
    let error = frame.get("error").unwrap_or(frame);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if message.contains("already has an active writer") {
        return RecoveryDiagnostic::SessionBindingChanged;
    }
    if message.contains("invalid cursor") || message.contains("position outside thread lineage") {
        return RecoveryDiagnostic::InvalidCursor;
    }
    if message.contains("no rollout found")
        || message.contains("missing source rollout")
        || message.contains("thread not loaded")
        || message.contains("invalid session id")
        || message.contains("invalid thread id")
        || message.contains("failed to resolve rollout path")
        || message.contains("is not materialized yet")
        || message.contains("unavailable before first user message")
    {
        return RecoveryDiagnostic::SessionMappingMissing;
    }
    RecoveryDiagnostic::ProtocolFailure
}

/// Classify an error frame from `turn/start`. Calling `turn/start` before a
/// successful resume is a state-machine/protocol failure, not a valid replay.
pub fn classify_turn_start_error_frame(frame: &Value) -> RecoveryDiagnostic {
    let error = frame.get("error").unwrap_or(frame);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if message.contains("invalid cursor") || message.contains("position outside thread lineage") {
        return RecoveryDiagnostic::InvalidCursor;
    }
    if message.contains("no rollout found")
        || message.contains("missing source rollout")
        || message.contains("thread not loaded")
        || message.contains("invalid session id")
        || message.contains("invalid thread id")
        || message.contains("is not materialized yet")
        || message.contains("unavailable before first user message")
    {
        return RecoveryDiagnostic::SessionMappingMissing;
    }
    RecoveryDiagnostic::ProtocolFailure
}

#[derive(Default)]
struct HistoryAccumulator {
    turns: Vec<RecoveredTurn>,
    seen_ids: HashSet<String>,
    revision: Option<String>,
    pages: usize,
}

impl HistoryAccumulator {
    fn push(&mut self, page: ParsedPage) -> Result<(), RecoveryDiagnostic> {
        match &self.revision {
            None => self.revision = Some(page.items_revision),
            Some(previous) if previous != &page.items_revision => {
                return Err(RecoveryDiagnostic::HistoryAmbiguous);
            }
            _ => {}
        }
        for turn in page.turns {
            if !self.seen_ids.insert(turn.id.clone()) {
                return Err(RecoveryDiagnostic::HistoryOverlap);
            }
            if self.turns.len() >= RECOVERY_MAX_TURNS {
                return Err(RecoveryDiagnostic::ProtocolFailure);
            }
            self.turns.push(turn);
        }
        self.pages += 1;
        Ok(())
    }

    fn finish(
        self,
        thread_id: String,
        expectation: &RecoveryExpectation,
    ) -> Result<VerifiedHistory, RecoveryDiagnostic> {
        let items_revision = self.revision;
        if let Some(expected_revision) = &expectation.items_revision
            && items_revision.as_deref() != Some(expected_revision.as_str())
        {
            return Err(RecoveryDiagnostic::HistoryGap);
        }
        let expected_set: HashSet<&str> = expectation.turn_ids.iter().map(String::as_str).collect();
        let observed_set: HashSet<&str> = self.turns.iter().map(|turn| turn.id.as_str()).collect();
        if expectation
            .turn_ids
            .iter()
            .any(|id| !observed_set.contains(id.as_str()))
        {
            return Err(RecoveryDiagnostic::HistoryGap);
        }
        if observed_set.iter().any(|id| !expected_set.contains(*id)) {
            return Err(RecoveryDiagnostic::HistoryAmbiguous);
        }
        if self.turns.len() != expectation.turn_ids.len()
            || self
                .turns
                .iter()
                .map(|turn| turn.id.as_str())
                .ne(expectation.turn_ids.iter().map(String::as_str))
        {
            return Err(RecoveryDiagnostic::HistoryAmbiguous);
        }
        Ok(VerifiedHistory {
            thread_id,
            turns: self.turns,
            items_revision,
            page_count: self.pages,
        })
    }
}

struct ParsedPage {
    turns: Vec<RecoveredTurn>,
    next_cursor: Option<String>,
    items_revision: String,
}

/// Verify an already-captured sequence of raw `thread/turns/list` result
/// values. The wire loop owns cursor termination; this pure validator checks
/// page integrity, duplicates, revision consistency and expectation match.
pub fn verify_history_pages(
    expected_thread_id: &str,
    expectation: &RecoveryExpectation,
    pages: &[Value],
) -> Result<VerifiedHistory, RecoveryDiagnostic> {
    if !super::valid_opaque_id(expected_thread_id) {
        return Err(RecoveryDiagnostic::ProtocolFailure);
    }
    validate_expectation(expectation)?;
    if pages.is_empty() {
        return Err(RecoveryDiagnostic::HistoryAmbiguous);
    }
    let mut accumulator = HistoryAccumulator::default();
    for value in pages {
        let page = parse_turn_page(value, expected_thread_id)?;
        accumulator.push(page)?;
    }
    accumulator.finish(expected_thread_id.to_owned(), expectation)
}

fn parse_turn_page(
    result: &Value,
    expected_thread_id: &str,
) -> Result<ParsedPage, RecoveryDiagnostic> {
    let object = result
        .as_object()
        .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
    if let Some(thread_value) = object.get("threadId") {
        let thread_id = thread_value
            .as_str()
            .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
        if !super::valid_opaque_id(thread_id) {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        if thread_id != expected_thread_id {
            return Err(RecoveryDiagnostic::HistoryAmbiguous);
        }
    }
    let data = object
        .get("data")
        .and_then(Value::as_array)
        .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
    if data.is_empty() {
        return Err(RecoveryDiagnostic::HistoryAmbiguous);
    }
    if data.len() > MAX_CODEX_TURNS_PER_PAGE {
        return Err(RecoveryDiagnostic::ProtocolFailure);
    }
    let next_cursor = parse_optional_cursor(object.get("nextCursor"))?;
    let _backwards_cursor = parse_optional_cursor(object.get("backwardsCursor"))?;
    let items_revision = match object.get("itemsRevision") {
        Some(Value::String(revision)) if super::valid_opaque_id(revision) => revision.clone(),
        _ => return Err(RecoveryDiagnostic::HistoryAmbiguous),
    };
    let mut turns = Vec::with_capacity(data.len());
    for entry in data {
        let turn = entry
            .as_object()
            .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
        let id = turn
            .get("id")
            .and_then(Value::as_str)
            .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
        if !super::valid_opaque_id(id) {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        let status = match turn.get("status") {
            None | Some(Value::Null) => "unknown".to_owned(),
            Some(Value::String(status)) if super::valid_label(status, 128) => status.clone(),
            Some(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
        };
        let items_view = match turn.get("itemsView") {
            None | Some(Value::Null) => None,
            Some(Value::String(view)) if super::valid_label(view, 64) => Some(view.clone()),
            Some(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
        };
        let items = match turn.get("items") {
            None | Some(Value::Null) => None,
            Some(Value::Array(entries)) => {
                if entries.len() > 512 {
                    return Err(RecoveryDiagnostic::ProtocolFailure);
                }
                let mut parsed = Vec::with_capacity(entries.len());
                for entry in entries {
                    let item = entry
                        .as_object()
                        .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
                    let item_id = match item.get("id") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(item_id)) if super::valid_opaque_id(item_id) => {
                            Some(item_id.clone())
                        }
                        Some(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
                    };
                    let item_type = item
                        .get("type")
                        .and_then(Value::as_str)
                        .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
                    if !super::valid_label(item_type, 64) {
                        return Err(RecoveryDiagnostic::ProtocolFailure);
                    }
                    let text = if item_type == "agentMessage" {
                        match item.get("text") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(text)) => Some(text.clone()),
                            Some(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
                        }
                    } else {
                        None
                    };
                    let status = match item.get("status") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(status)) if super::valid_label(status, 64) => {
                            Some(status.clone())
                        }
                        Some(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
                    };
                    parsed.push(RecoveredItem {
                        id: item_id,
                        item_type: item_type.to_owned(),
                        text,
                        status,
                    });
                }
                Some(parsed)
            }
            Some(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
        };
        turns.push(RecoveredTurn {
            id: id.to_owned(),
            status,
            items_view,
            items,
        });
    }
    Ok(ParsedPage {
        turns,
        next_cursor,
        items_revision,
    })
}

fn parse_optional_cursor(value: Option<&Value>) -> Result<Option<String>, RecoveryDiagnostic> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(cursor)) => {
            if super::valid_opaque_id(cursor) {
                Ok(Some(cursor.clone()))
            } else {
                Err(RecoveryDiagnostic::InvalidCursor)
            }
        }
        Some(_) => Err(RecoveryDiagnostic::ProtocolFailure),
    }
}

fn validate_binding(binding: &RecoveryBinding) -> Result<(), RecoveryDiagnostic> {
    if !normalized_absolute(&binding.canonical_directory)
        || binding.canonical_directory.to_str().is_none()
        || binding.generation == 0
        || !super::valid_label(&binding.model, MAX_MODEL_LABEL_CHARS)
    {
        return Err(RecoveryDiagnostic::ProtocolFailure);
    }
    Ok(())
}

fn validate_expectation(expectation: &RecoveryExpectation) -> Result<(), RecoveryDiagnostic> {
    let mut seen = HashSet::new();
    for id in &expectation.turn_ids {
        if !super::valid_opaque_id(id) {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        if !seen.insert(id.as_str()) {
            return Err(RecoveryDiagnostic::HistoryOverlap);
        }
    }
    if let Some(revision) = &expectation.items_revision
        && !super::valid_opaque_id(revision)
    {
        return Err(RecoveryDiagnostic::ProtocolFailure);
    }
    Ok(())
}

fn validate_request(request: &RecoveryRequest) -> Result<(), RecoveryDiagnostic> {
    if !super::valid_opaque_id(&request.native_session_id) {
        return Err(RecoveryDiagnostic::ProtocolFailure);
    }
    validate_binding(&request.binding)?;
    if request.current_generation == 0
        || request.page_size == 0
        || request.page_size > RECOVERY_MAX_PAGE_SIZE
    {
        return Err(RecoveryDiagnostic::ProtocolFailure);
    }
    validate_expectation(&request.expectation)
}

fn normalized_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

/// Recover one turn from verified paged history. Only a completed turn with
/// matching full items can become `Succeeded`; interrupted, unknown, summary
/// or item-less metadata enters `NeedsVerification(history_incomplete)`.
/// No prompt is re-sent.
pub fn recover_turn_from_history(
    history: &VerifiedHistory,
    native_session_id: &str,
    turn_handle: &NativeTurnHandle,
) -> Result<TurnResult, RecoveryOutcome> {
    if history.thread_id != native_session_id {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::SessionBindingChanged,
            0,
        ));
    }
    let turn_id = turn_handle.as_str();
    if !super::valid_opaque_id(turn_id) {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::ProtocolFailure,
            0,
        ));
    }
    let Some(turn) = history.turns.iter().find(|turn| turn.id == turn_id) else {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::HistoryGap,
            0,
        ));
    };
    if turn.items_view.as_deref() != Some("full") {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::HistoryAmbiguous,
            0,
        ));
    }
    let Some(items) = turn.items.as_ref() else {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::HistoryAmbiguous,
            0,
        ));
    };
    if turn.status != "completed" {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::HistoryAmbiguous,
            0,
        ));
    }
    if items.iter().any(|item| {
        item.item_type == "commandExecution" && item.status.as_deref() == Some("inProgress")
    }) {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::HistoryAmbiguous,
            0,
        ));
    }
    let mut final_texts = Vec::new();
    let mut tools = Vec::new();
    let mut tool_seq = 0u64;
    for item in items {
        match item.item_type.as_str() {
            "agentMessage" => {
                let Some(text) = item.text.as_ref().filter(|text| !text.is_empty()) else {
                    continue;
                };
                let ordinal = final_texts.len() as u64;
                final_texts.push(TextEnded {
                    session_id: native_session_id.to_owned(),
                    assistant_message_id: format!("codex-recovered-msg-{}", ordinal + 1),
                    ordinal,
                    text: text.clone(),
                });
            }
            "commandExecution" => {
                tool_seq += 1;
                let state = match item.status.as_deref() {
                    Some("completed") => ToolState::Succeeded,
                    Some("inProgress") => ToolState::Called,
                    Some("declined") | Some("failed") | Some(_) | None => ToolState::Failed,
                };
                let error = if state == ToolState::Failed {
                    let category = if item.status.as_deref() == Some("declined") {
                        SafeErrorCategory::PermissionRejected
                    } else {
                        SafeErrorCategory::Tool
                    };
                    Some(SafeError::new(category, None))
                } else {
                    None
                };
                tools.push(ToolCall {
                    id: format!("codex-recovered-tool-{tool_seq}"),
                    assistant_message_id: format!("codex-recovered-assistant-{tool_seq}"),
                    name: Some("command".to_owned()),
                    state,
                    input: Some(json!({"kind": "command"})),
                    input_text: None,
                    executed: Some(matches!(state, ToolState::Succeeded | ToolState::Failed)),
                    content: (state == ToolState::Succeeded)
                        .then(|| json!({"status": "completed"})),
                    error,
                });
            }
            _ => {}
        }
    }
    if final_texts.is_empty() {
        // A status label without complete item evidence cannot prove success.
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::HistoryAmbiguous,
            0,
        ));
    }
    Ok(TurnResult {
        session_id: native_session_id.to_owned(),
        inbox_id: turn_id.to_owned(),
        status: TurnStatus::Succeeded,
        final_texts,
        deltas: Vec::new(),
        tools,
        permissions: Vec::new(),
        forms: Vec::new(),
        unknown_events: Vec::new(),
    })
}

fn parse_items_page(
    result: &Value,
    expected_thread_id: &str,
    expected_turn_id: &str,
) -> Result<(Vec<RecoveredItem>, Option<String>), RecoveryDiagnostic> {
    let object = result
        .as_object()
        .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
    if let Some(thread_value) = object.get("threadId") {
        let thread_id = thread_value
            .as_str()
            .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
        if !super::valid_opaque_id(thread_id) {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        if thread_id != expected_thread_id {
            return Err(RecoveryDiagnostic::HistoryAmbiguous);
        }
    }
    let data = object
        .get("data")
        .and_then(Value::as_array)
        .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
    if data.is_empty() {
        return Err(RecoveryDiagnostic::HistoryAmbiguous);
    }
    if data.len() > MAX_CODEX_TURNS_PER_PAGE {
        return Err(RecoveryDiagnostic::ProtocolFailure);
    }
    let next_cursor = parse_optional_cursor(object.get("nextCursor"))?;
    let _backwards_cursor = parse_optional_cursor(object.get("backwardsCursor"))?;
    let mut items = Vec::with_capacity(data.len());
    for entry in data {
        let entry = entry
            .as_object()
            .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
        let turn_id = entry
            .get("turnId")
            .and_then(Value::as_str)
            .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
        if !super::valid_opaque_id(turn_id) {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        if turn_id != expected_turn_id {
            return Err(RecoveryDiagnostic::HistoryAmbiguous);
        }
        let item = entry
            .get("item")
            .and_then(Value::as_object)
            .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
        if !super::valid_opaque_id(item_id) {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        let item_type = item
            .get("type")
            .and_then(Value::as_str)
            .ok_or(RecoveryDiagnostic::ProtocolFailure)?;
        if !super::valid_label(item_type, 64) {
            return Err(RecoveryDiagnostic::ProtocolFailure);
        }
        let text = if item_type == "agentMessage" {
            match item.get("text") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
            }
        } else {
            None
        };
        let status = match item.get("status") {
            None | Some(Value::Null) => None,
            Some(Value::String(status)) if super::valid_label(status, 64) => Some(status.clone()),
            Some(_) => return Err(RecoveryDiagnostic::ProtocolFailure),
        };
        items.push(RecoveredItem {
            id: Some(item_id.to_owned()),
            item_type: item_type.to_owned(),
            text,
            status,
        });
    }
    Ok((items, next_cursor))
}

/// Fetch full item details through bounded `thread/items/list` paging for one
/// completed turn, then mark the verified history turn as full. Non-full
/// summary views are never accepted as proof of completion on their own.
pub async fn hydrate_full_turn_items(
    client: &CodexClient,
    history: &mut VerifiedHistory,
    native_session_id: &str,
    turn_id: &str,
) -> Result<(), RecoveryOutcome> {
    if history.thread_id != native_session_id {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::SessionBindingChanged,
            0,
        ));
    }
    let Some(index) = history.turns.iter().position(|turn| turn.id == turn_id) else {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::HistoryGap,
            0,
        ));
    };
    let turn = &history.turns[index];
    if turn.status != "completed" {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::HistoryAmbiguous,
            0,
        ));
    }
    if turn.items_view.as_deref() == Some("full") && turn.items.is_some() {
        return Ok(());
    }
    let mut pages_read = 0usize;
    let mut items = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut seen_cursors = HashSet::new();
    let mut cursor: Option<String> = None;
    loop {
        if pages_read >= RECOVERY_MAX_PAGES {
            return Err(RecoveryOutcome::from_diagnostic(
                RecoveryDiagnostic::ProtocolFailure,
                pages_read,
            ));
        }
        let mut params = json!({
            "threadId": native_session_id,
            "turnId": turn_id,
            "limit": RECOVERY_DEFAULT_PAGE_SIZE,
            "sortDirection": "asc",
        });
        if let Some(cursor_value) = &cursor {
            params["cursor"] = json!(cursor_value);
        }
        let frame = match client.request("thread/items/list", Some(params)).await {
            Ok(frame) => frame,
            Err(_) => {
                return Err(RecoveryOutcome::from_diagnostic(
                    RecoveryDiagnostic::ProtocolFailure,
                    pages_read,
                ));
            }
        };
        if frame.get("error").is_some() {
            let diagnostic = classify_recovery_error_frame(&frame);
            return Err(RecoveryOutcome::from_diagnostic(diagnostic, pages_read));
        }
        let Some(result) = frame.get("result") else {
            return Err(RecoveryOutcome::from_diagnostic(
                RecoveryDiagnostic::ProtocolFailure,
                pages_read,
            ));
        };
        let (page_items, next_cursor) = match parse_items_page(result, native_session_id, turn_id) {
            Ok(parsed) => parsed,
            Err(diagnostic) => {
                return Err(RecoveryOutcome::from_diagnostic(diagnostic, pages_read));
            }
        };
        for item in page_items {
            if let Some(item_id) = &item.id
                && !seen_ids.insert(item_id.clone())
            {
                return Err(RecoveryOutcome::from_diagnostic(
                    RecoveryDiagnostic::HistoryOverlap,
                    pages_read,
                ));
            }
            if items.len() >= RECOVERY_MAX_TURNS {
                return Err(RecoveryOutcome::from_diagnostic(
                    RecoveryDiagnostic::ProtocolFailure,
                    pages_read,
                ));
            }
            items.push(item);
        }
        pages_read += 1;
        match next_cursor {
            None => break,
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    return Err(RecoveryOutcome::from_diagnostic(
                        RecoveryDiagnostic::InvalidCursor,
                        pages_read,
                    ));
                }
                cursor = Some(next);
            }
        }
    }
    if items.is_empty() {
        return Err(RecoveryOutcome::from_diagnostic(
            RecoveryDiagnostic::HistoryAmbiguous,
            pages_read,
        ));
    }
    history.turns[index].items = Some(items);
    history.turns[index].items_view = Some("full".to_owned());
    Ok(())
}

/// Persist an expectation derived from verified history through the store seam.
pub fn persist_expectation(
    store: &impl RecoveryExpectationStore,
    native_session_id: &str,
    history: &VerifiedHistory,
) -> Result<(), RecoveryDiagnostic> {
    store.save(native_session_id, &history.expectation())
}
