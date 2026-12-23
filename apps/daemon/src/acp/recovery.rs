//! Hermes recovery: replay analysis, the persisted cancelled-turn replay
//! ledger, the cancel state machine and the fork-orphan quarantine (#102).
//!
//! Real Hermes 1.0.0 facts absorbed here (`hermes-102` probe): a cancelled
//! tool turn is still persisted and replayed by `session/load` as
//! `user_message_chunk + tool_call + tool_call_update(failed)` without an
//! assistant body; default in-place compaction keeps `compressionDepth=0` but
//! drops archived turns and flags a `compactionSummary`; `session/load` and
//! `session/resume` never return `sessionId`; repeated loads replay the same
//! messages; an invalid-cwd `session/fork` errors but leaves an orphan
//! session. Every unverifiable shape maps onto the existing public
//! `NeedsVerification` reasons through `AdapterError`; private diagnostics
//! stay in fixed, non-sensitive codes.

use std::collections::HashSet;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::opencode::{AdapterError, SafeError, SafeErrorCategory, ToolCall, ToolState};

/// File name of the persisted replay ledger inside the per-session isolated
/// root (next to `home/`, never inside `HERMES_HOME`).
pub const REPLAY_LEDGER_FILE: &str = "acp-replay-ledger.json";
pub const REPLAY_LEDGER_VERSION: u32 = 1;
const REPLAY_LEDGER_MAX_RECORDS: usize = 1024;
const REPLAY_LEDGER_MAX_BYTES: u64 = 1024 * 1024;
/// Bounded settle window after `stopReason=cancelled` before the adapter
/// signals leftover tool processes itself.
pub const HERMES_CANCEL_SETTLE_GRACE: Duration = Duration::from_secs(2);
pub const HERMES_CANCEL_TERM_GRACE: Duration = Duration::from_secs(1);

/// Private recovery diagnostics. Each one is projected onto an existing
/// public reason/outcome by the adapter; the code itself never leaves the
/// daemon except as fixed text inside `AdapterError` messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDiagnostic {
    HistoryZeroReplay,
    HistoryCompactionSummary,
    HistoryCompactionDepth,
    HistoryCompactionContinuation,
    HistoryDuplicateItem,
    HistoryMissingStableKey,
    HistoryReplayTruncated,
    HistoryReplayGap,
    HistoryInconsistentLoad,
    HistoryIncomplete,
    CancelledTurnMissing,
    CancelledTurnDuplicate,
    CancelledTurnAssistantBody,
    CancelledTurnToolCompleted,
    CancelledTurnToolMismatch,
    CancelledTurnAlreadyProjected,
    ProcessResidual,
    SessionMappingMissing,
}

impl RecoveryDiagnostic {
    pub fn code(self) -> &'static str {
        match self {
            Self::HistoryZeroReplay => "history_zero_replay",
            Self::HistoryCompactionSummary => "compaction_summary_without_expected_history",
            Self::HistoryCompactionDepth => "compaction_depth_without_expected_history",
            Self::HistoryCompactionContinuation => {
                "compaction_continuation_without_expected_history"
            }
            Self::HistoryDuplicateItem => "history_duplicate_item",
            Self::HistoryMissingStableKey => "history_missing_stable_key",
            Self::HistoryReplayTruncated => "history_replay_truncated",
            Self::HistoryReplayGap => "history_replay_gap",
            Self::HistoryInconsistentLoad => "history_inconsistent_load",
            Self::HistoryIncomplete => "history_incomplete",
            Self::CancelledTurnMissing => "cancelled_turn_partial_replay_missing",
            Self::CancelledTurnDuplicate => "cancelled_turn_partial_replay_duplicate",
            Self::CancelledTurnAssistantBody => "cancelled_turn_assistant_body",
            Self::CancelledTurnToolCompleted => "cancelled_turn_tool_completed",
            Self::CancelledTurnToolMismatch => "cancelled_turn_partial_replay_mismatch",
            Self::CancelledTurnAlreadyProjected => "cancelled_turn_already_projected",
            Self::ProcessResidual => "process_residual",
            Self::SessionMappingMissing => "fork_orphan_after_invalid_cwd",
        }
    }

    /// Existing public `AdapterError` this diagnostic fails closed into on the
    /// `adopt_session`/load path: `SessionNotOwned` projects as
    /// `session_mapping_missing`, everything else as a protocol failure
    /// (`snapshot_unavailable` via `ChatService`).
    pub fn into_load_error(self) -> AdapterError {
        match self {
            Self::SessionMappingMissing => AdapterError::SessionNotOwned(format!(
                "hermes recovery requires verification: {}",
                self.code()
            )),
            other => AdapterError::Protocol(format!(
                "hermes recovery requires verification: {}",
                other.code()
            )),
        }
    }

    /// Existing public `AdapterError` on the `recover_turn` path, where
    /// `ChatService` projects `Unsupported` as `history_incomplete` and
    /// `SessionNotOwned` as `session_mapping_missing`.
    pub fn into_recovery_error(self) -> AdapterError {
        match self {
            Self::SessionMappingMissing => self.into_load_error(),
            other => AdapterError::Unsupported(format!(
                "hermes recovery requires verification: {}",
                other.code()
            )),
        }
    }
}

/// One replayed turn: consecutive user chunks followed by everything up to the
/// next user chunk. Only hashes and counts are kept; raw text is dropped after
/// analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSegment {
    /// sha256 of the concatenated user text, or `None` when a chunk lacked a
    /// stable text key.
    pub user_sha256: Option<String>,
    pub user_chars: usize,
    /// `agent_message_chunk` items: assistant body text. A cancelled turn must
    /// have none of these.
    pub agent_message_chunks: usize,
    /// `agent_thought_chunk` items: reasoning text. Real Hermes 1.0.0 emits
    /// these before a tool call and replays them in `session/load`, so they
    /// are legitimate inside a cancelled turn; they only feed the fingerprint.
    pub agent_thought_chunks: usize,
    pub tool_calls: Vec<(String, Option<String>)>,
    pub tool_updates: Vec<(String, Option<String>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaySummary {
    /// Stable fingerprint over every replayed item key, used to detect
    /// inconsistent repeated loads.
    pub fingerprint: String,
    pub segments: Vec<TurnSegment>,
    pub message_chunks: usize,
    pub tool_calls: usize,
}

fn text_of(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => Some(text.clone()),
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("text") {
                object
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            }
        }
        Value::Array(items) => {
            let mut text = String::new();
            for item in items {
                text.push_str(&text_of(Some(item)).unwrap_or_default());
            }
            Some(text)
        }
        _ => None,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hash_text(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

fn hash_native_id(native: &str) -> String {
    hex(&Sha256::digest(native.as_bytes())[..8])
}

/// Analyze the bounded `session/update` frames retained during a
/// `session/load`/`session/resume`. Fails closed on compaction summaries,
/// duplicate tool ids, missing stable keys or truncated retention; the
/// provenance depth/kind is checked separately by the caller.
pub fn analyze_replay(
    frames: &[Value],
    truncated: bool,
) -> Result<ReplaySummary, RecoveryDiagnostic> {
    if truncated {
        return Err(RecoveryDiagnostic::HistoryReplayTruncated);
    }
    let mut builder = ReplayBuilder::default();
    for frame in frames {
        let Some(update) = frame.get("update") else {
            continue;
        };
        if update
            .get("_meta")
            .or_else(|| update.get("field_meta"))
            .and_then(|meta| meta.get("hermes"))
            .and_then(|hermes| hermes.get("compactionSummary"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Err(RecoveryDiagnostic::HistoryCompactionSummary);
        }
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            continue;
        };
        match kind {
            "user_message_chunk" => builder.user_chunk(update),
            "agent_message_chunk" => builder.agent_chunk(update, AgentChunkKind::Message),
            "agent_thought_chunk" => builder.agent_chunk(update, AgentChunkKind::Thought),
            "tool_call" => builder.tool_call(update)?,
            "tool_call_update" => builder.tool_update(update)?,
            _ => {}
        }
    }
    builder.finish()
}

/// Single-pass builder for [`analyze_replay`]. Consecutive user chunks form one
/// user message; the first non-user replay item (or the end of the replay)
/// closes it and writes the text hash into its segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentChunkKind {
    Message,
    Thought,
}

#[derive(Default)]
struct ReplayBuilder {
    fingerprint: Sha256,
    segments: Vec<TurnSegment>,
    seen_tool_ids: HashSet<String>,
    message_chunks: usize,
    tool_calls: usize,
    open_hasher: Sha256,
    open_chars: usize,
    open_stable: bool,
    message_open: bool,
}

impl ReplayBuilder {
    fn user_chunk(&mut self, update: &Value) {
        if !self.message_open {
            self.segments.push(TurnSegment {
                user_sha256: None,
                user_chars: 0,
                agent_message_chunks: 0,
                agent_thought_chunks: 0,
                tool_calls: Vec::new(),
                tool_updates: Vec::new(),
            });
            self.open_hasher = Sha256::new();
            self.open_chars = 0;
            self.open_stable = true;
            self.message_open = true;
        }
        match text_of(update.get("content")) {
            Some(text) => {
                self.open_hasher.update(text.as_bytes());
                self.open_chars += text.chars().count();
            }
            None => self.open_stable = false,
        }
        self.message_chunks += 1;
    }

    fn close_message(&mut self) {
        if !self.message_open {
            return;
        }
        let hasher = std::mem::take(&mut self.open_hasher);
        let digest = hex(&hasher.finalize());
        if let Some(segment) = self.segments.last_mut() {
            segment.user_chars = self.open_chars;
            segment.user_sha256 = self.open_stable.then(|| digest.clone());
        }
        self.fingerprint.update(b"m:");
        self.fingerprint.update(if self.open_stable {
            digest.as_bytes()
        } else {
            b"-"
        });
        self.fingerprint.update(b";");
        self.message_open = false;
    }

    fn agent_chunk(&mut self, update: &Value, kind: AgentChunkKind) {
        self.close_message();
        if let Some(segment) = self.segments.last_mut() {
            match kind {
                AgentChunkKind::Message => segment.agent_message_chunks += 1,
                AgentChunkKind::Thought => segment.agent_thought_chunks += 1,
            }
        }
        self.message_chunks += 1;
        // Both kinds feed the fingerprint (tagged, so a change from thought to
        // body text is an inconsistent repeated load).
        self.fingerprint.update(match kind {
            AgentChunkKind::Message => b"a:",
            AgentChunkKind::Thought => b"h:",
        });
        self.fingerprint
            .update(text_of(update.get("content")).map_or("-".to_owned(), |text| hash_text(&text)));
        self.fingerprint.update(b";");
    }

    fn tool_call(&mut self, update: &Value) -> Result<(), RecoveryDiagnostic> {
        self.close_message();
        let id = Self::tool_id(update)?;
        if !self.seen_tool_ids.insert(id.clone()) {
            return Err(RecoveryDiagnostic::HistoryDuplicateItem);
        }
        let Some(segment) = self.segments.last_mut() else {
            // Tool items before any user message have no turn to belong to.
            return Err(RecoveryDiagnostic::HistoryMissingStableKey);
        };
        self.tool_calls += 1;
        self.fingerprint.update(b"t:");
        self.fingerprint.update(id.as_bytes());
        self.fingerprint.update(b";");
        segment.tool_calls.push((
            id,
            update
                .get("kind")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ));
        Ok(())
    }

    fn tool_update(&mut self, update: &Value) -> Result<(), RecoveryDiagnostic> {
        self.close_message();
        let id = Self::tool_id(update)?;
        let status = update
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let Some(segment) = self.segments.last_mut() else {
            return Err(RecoveryDiagnostic::HistoryMissingStableKey);
        };
        self.fingerprint.update(b"u:");
        self.fingerprint.update(id.as_bytes());
        self.fingerprint.update(b":");
        self.fingerprint
            .update(status.as_deref().unwrap_or("-").as_bytes());
        self.fingerprint.update(b";");
        segment.tool_updates.push((id, status));
        Ok(())
    }

    fn tool_id(update: &Value) -> Result<String, RecoveryDiagnostic> {
        let Some(native_id) = update.get("toolCallId").and_then(Value::as_str) else {
            return Err(RecoveryDiagnostic::HistoryMissingStableKey);
        };
        if native_id.is_empty() || native_id.len() > 512 {
            return Err(RecoveryDiagnostic::HistoryMissingStableKey);
        }
        Ok(hash_native_id(native_id))
    }

    fn finish(mut self) -> Result<ReplaySummary, RecoveryDiagnostic> {
        self.close_message();
        Ok(ReplaySummary {
            fingerprint: hex(&self.fingerprint.finalize()),
            segments: self.segments,
            message_chunks: self.message_chunks,
            tool_calls: self.tool_calls,
        })
    }
}

/// Projection of a persisted cancelled turn found in a replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelledTurnProjection {
    /// The ledger already projected this cancelled turn once; skip without
    /// re-projecting, re-prompting or touching tools.
    AlreadyProjected,
    /// Project exactly once: one `ToolFailed` per recorded tool and the
    /// cancelled terminal.
    Project {
        tools: Vec<(String, Option<String>)>,
    },
}

/// Match a replay against the persisted cancelled-turn record. Any deviation
/// from the verified shape (missing/duplicate turn, assistant body, completed
/// tool, tool mismatch) is `NeedsVerification(history_incomplete)`.
pub fn match_cancelled_turn(
    summary: &ReplaySummary,
    record: &CancelledTurnRecord,
) -> Result<CancelledTurnProjection, RecoveryDiagnostic> {
    let Some(user_sha256) = record.user_sha256.as_deref() else {
        return Err(RecoveryDiagnostic::CancelledTurnMissing);
    };
    let matches: Vec<&TurnSegment> = summary
        .segments
        .iter()
        .filter(|segment| segment.user_sha256.as_deref() == Some(user_sha256))
        .collect();
    match matches.len() {
        0 => return Err(RecoveryDiagnostic::CancelledTurnMissing),
        1 => {}
        _ => return Err(RecoveryDiagnostic::CancelledTurnDuplicate),
    }
    let segment = matches[0];
    // Only assistant body text proves the turn produced a final answer;
    // reasoning chunks before the tool call are part of the cancelled shape.
    if segment.agent_message_chunks > 0 {
        return Err(RecoveryDiagnostic::CancelledTurnAssistantBody);
    }
    if record.tools.is_empty() {
        // A cancelled turn without tool calls has nothing to project; the
        // ledger still proves it was cancelled and already terminated live.
        return Ok(if record.projected {
            CancelledTurnProjection::AlreadyProjected
        } else {
            CancelledTurnProjection::Project { tools: Vec::new() }
        });
    }
    let recorded: HashSet<&str> = record
        .tools
        .iter()
        .map(|tool| tool.id_sha256.as_str())
        .collect();
    if segment.tool_calls.len() != record.tools.len() {
        return Err(RecoveryDiagnostic::CancelledTurnToolMismatch);
    }
    for (id, _) in &segment.tool_calls {
        if !recorded.contains(id.as_str()) {
            return Err(RecoveryDiagnostic::CancelledTurnToolMismatch);
        }
    }
    for (id, status) in &segment.tool_updates {
        if !recorded.contains(id.as_str()) {
            return Err(RecoveryDiagnostic::CancelledTurnToolMismatch);
        }
        if status.as_deref() == Some("completed") {
            return Err(RecoveryDiagnostic::CancelledTurnToolCompleted);
        }
    }
    for tool in &record.tools {
        let failed = segment
            .tool_updates
            .iter()
            .filter(|(id, status)| id == &tool.id_sha256 && status.as_deref() == Some("failed"))
            .count();
        if failed != 1 {
            return Err(RecoveryDiagnostic::CancelledTurnToolMismatch);
        }
    }
    if record.projected {
        return Ok(CancelledTurnProjection::AlreadyProjected);
    }
    Ok(CancelledTurnProjection::Project {
        tools: segment.tool_calls.clone(),
    })
}

// ---- persisted replay ledger ---------------------------------------------------------------

/// Persisted record of a cancelled turn. Only hashes of native ids and of the
/// user text are stored; the text itself and every native id stay out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelledToolRecord {
    pub id_sha256: String,
    pub kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelledTurnRecord {
    /// Opaque `NativeTurnHandle` of the cancelled turn (daemon-local).
    pub turn: String,
    pub session_sha256: String,
    pub user_sha256: Option<String>,
    pub user_chars: usize,
    pub assistant_message_id: String,
    pub tools: Vec<CancelledToolRecord>,
    /// True once the `ToolFailed` + cancelled terminal projection was emitted
    /// (live or during recovery); later loads skip the turn.
    pub projected: bool,
    /// True when bounded cleanup left attributed processes behind.
    pub residual: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadRecord {
    session_sha256: String,
    fingerprint: String,
    count: u32,
    /// True once a load with a non-empty replay was verified. A brand-new
    /// session with zero turns legitimately replays nothing; recording that
    /// must not make later loads of the same empty session expect history.
    #[serde(default)]
    has_history: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerFile {
    version: u32,
    cancelled: Vec<CancelledTurnRecord>,
    loads: Vec<LoadRecord>,
}

/// Counters exposed for tests and diagnostics; no sensitive data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LedgerSummary {
    pub cancelled: usize,
    pub projected: usize,
    pub loads: usize,
}

/// Outcome of recording a load fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadConsistency {
    First,
    Same,
    Changed,
}

/// Result of [`ReplayLedger::claim_projection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionClaim {
    /// This caller owns the single projection of the cancelled turn.
    Claimed,
    /// Another caller already projected (or claimed) it; nothing may be emitted.
    AlreadyProjected,
    /// Bounded cleanup left processes behind; the turn is not recoverable.
    Residual,
}

/// Per-session persisted replay ledger. Written atomically (tmp + rename) with
/// mode 0600 inside the isolated session root so the cancelled-turn projection
/// survives daemon restarts and is projected at most once.
pub struct ReplayLedger {
    path: PathBuf,
    file: LedgerFile,
}

impl std::fmt::Debug for ReplayLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplayLedger")
            .field("path", &self.path.file_name())
            .field("summary", &self.summary())
            .finish()
    }
}

impl ReplayLedger {
    /// Load the ledger for a session root, creating an empty one on demand.
    /// Malformed, oversized or foreign-version files fail closed instead of
    /// being overwritten.
    pub fn open(session_root: &Path) -> Result<Self, AdapterError> {
        let path = session_root.join(REPLAY_LEDGER_FILE);
        let file = match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.is_file()
                    || meta.file_type().is_symlink()
                    || meta.len() > REPLAY_LEDGER_MAX_BYTES
                {
                    return Err(AdapterError::Protocol(
                        "hermes replay ledger is not a regular bounded file".into(),
                    ));
                }
                let bytes = std::fs::read(&path).map_err(|error| {
                    AdapterError::Protocol(format!(
                        "hermes replay ledger is unreadable: {}",
                        error.kind()
                    ))
                })?;
                let file: LedgerFile = serde_json::from_slice(&bytes).map_err(|_| {
                    AdapterError::Protocol("hermes replay ledger is malformed".into())
                })?;
                if file.version != REPLAY_LEDGER_VERSION {
                    return Err(AdapterError::Protocol(
                        "hermes replay ledger version is unsupported".into(),
                    ));
                }
                file
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => LedgerFile {
                version: REPLAY_LEDGER_VERSION,
                cancelled: Vec::new(),
                loads: Vec::new(),
            },
            Err(error) => {
                return Err(AdapterError::Protocol(format!(
                    "hermes replay ledger is unavailable: {}",
                    error.kind()
                )));
            }
        };
        Ok(Self { path, file })
    }

    /// Whether the ledger proves the session has history: a cancelled turn
    /// was recorded, or a load with a non-empty replay was verified. A fresh
    /// adapter uses it to expect a non-empty replay; a load record for an
    /// empty (zero-turn) session does not count.
    pub fn has_session(&self, session_sha256: &str) -> bool {
        self.file
            .loads
            .iter()
            .any(|record| record.session_sha256 == session_sha256 && record.has_history)
            || self
                .file
                .cancelled
                .iter()
                .any(|record| record.session_sha256 == session_sha256)
    }

    pub fn summary(&self) -> LedgerSummary {
        LedgerSummary {
            cancelled: self.file.cancelled.len(),
            projected: self
                .file
                .cancelled
                .iter()
                .filter(|record| record.projected)
                .count(),
            loads: self
                .file
                .loads
                .iter()
                .map(|record| record.count)
                .sum::<u32>() as usize,
        }
    }

    /// Persist a cancelled turn before its terminal projection is emitted
    /// (state first, then public events).
    pub fn record_cancelled(&mut self, record: CancelledTurnRecord) -> Result<(), AdapterError> {
        if self.file.cancelled.len() >= REPLAY_LEDGER_MAX_RECORDS {
            return Err(AdapterError::Protocol(
                "hermes replay ledger is full".into(),
            ));
        }
        // Mutate a candidate copy and swap it in only after the atomic
        // persist succeeded: a failed write (read-only/IO error) leaves the
        // in-memory ledger exactly as it was on disk.
        let mut candidate = self.file.clone();
        candidate.cancelled.retain(|existing| {
            !(existing.turn == record.turn && existing.session_sha256 == record.session_sha256)
        });
        candidate.cancelled.push(record);
        self.persist_file(&candidate)?;
        self.file = candidate;
        Ok(())
    }

    pub fn cancelled<'a>(
        &'a self,
        session_sha256: &str,
        turn: &str,
    ) -> Option<&'a CancelledTurnRecord> {
        self.file
            .cancelled
            .iter()
            .find(|record| record.session_sha256 == session_sha256 && record.turn == turn)
    }

    /// Atomically claim the single right to project a cancelled turn
    /// (`mark_projected` as a compare-and-set): the first caller flips
    /// `projected` and persists it before any event is emitted; concurrent or
    /// later callers see `AlreadyProjected`, a turn with a recorded residual
    /// is refused outright, and a failed persist reverts the in-memory flag so
    /// nothing is projected without its persisted counterpart.
    pub fn claim_projection(
        &mut self,
        session_sha256: &str,
        turn: &str,
    ) -> Result<Option<ProjectionClaim>, AdapterError> {
        if !self
            .file
            .cancelled
            .iter()
            .any(|record| record.session_sha256 == session_sha256 && record.turn == turn)
        {
            return Ok(None);
        }
        let mut candidate = self.file.clone();
        let record = candidate
            .cancelled
            .iter_mut()
            .find(|record| record.session_sha256 == session_sha256 && record.turn == turn)
            .expect("existence checked above");
        if record.residual {
            return Ok(Some(ProjectionClaim::Residual));
        }
        if record.projected {
            return Ok(Some(ProjectionClaim::AlreadyProjected));
        }
        record.projected = true;
        self.persist_file(&candidate)?;
        self.file = candidate;
        Ok(Some(ProjectionClaim::Claimed))
    }

    pub fn mark_residual(&mut self, session_sha256: &str, turn: &str) -> Result<(), AdapterError> {
        let mut candidate = self.file.clone();
        let mut changed = false;
        for record in &mut candidate.cancelled {
            if record.session_sha256 == session_sha256 && record.turn == turn && !record.residual {
                record.residual = true;
                changed = true;
            }
        }
        if changed {
            self.persist_file(&candidate)?;
            self.file = candidate;
        }
        Ok(())
    }

    /// Read-only comparison of a replay fingerprint against the last
    /// *verified* one. Never touches the persisted state, so a load that is
    /// rejected afterwards cannot overwrite the baseline it will be compared
    /// with on the next attempt (no fail-open on retry).
    pub fn check_load(&self, session_sha256: &str, fingerprint: &str) -> LoadConsistency {
        match self.load_baseline(session_sha256) {
            None => LoadConsistency::First,
            Some(baseline) if baseline == fingerprint => LoadConsistency::Same,
            Some(_) => LoadConsistency::Changed,
        }
    }

    /// The verified baseline fingerprint `check_load` compared against, to be
    /// handed back to [`Self::commit_load`] as the compare-and-set expectation.
    pub fn load_baseline(&self, session_sha256: &str) -> Option<String> {
        self.file
            .loads
            .iter()
            .find(|record| record.session_sha256 == session_sha256)
            .map(|record| record.fingerprint.clone())
    }

    /// Commit a verified load fingerprint as a compare-and-set against the
    /// baseline the caller observed with [`Self::check_load`]. The ledger is
    /// left untouched (`Err`, fail-closed) when the baseline moved in the
    /// meantime (a concurrent load committed) or when the fingerprint changed
    /// without the caller being allowed to accept a change (`allow_change` is
    /// false: no turn happened since the last load). On success the returned
    /// consistency is the one `check_load` reported for the same inputs.
    pub fn commit_load(
        &mut self,
        session_sha256: &str,
        fingerprint: &str,
        has_history: bool,
        expected_baseline: Option<&str>,
        allow_change: bool,
    ) -> Result<LoadConsistency, AdapterError> {
        let changed_during_load =
            || AdapterError::Protocol("hermes replay ledger changed during load".into());
        let unexpected_change =
            || AdapterError::Protocol("hermes replay load changed without a turn".into());
        // Compare-and-set on a candidate copy: any refusal or failed persist
        // leaves `self.file` (and therefore `load_baseline`/`summary`/
        // `has_session`) identical to the last persisted state.
        let mut candidate = self.file.clone();
        let consistency = match (
            candidate
                .loads
                .iter_mut()
                .find(|record| record.session_sha256 == session_sha256),
            expected_baseline,
        ) {
            (None, None) => {
                candidate.loads.push(LoadRecord {
                    session_sha256: session_sha256.to_owned(),
                    fingerprint: fingerprint.to_owned(),
                    count: 1,
                    has_history,
                });
                LoadConsistency::First
            }
            (None, Some(_)) | (Some(_), None) => return Err(changed_during_load()),
            (Some(record), Some(baseline)) => {
                if record.fingerprint != baseline {
                    return Err(changed_during_load());
                }
                let consistency = if record.fingerprint == fingerprint {
                    LoadConsistency::Same
                } else {
                    if !allow_change {
                        return Err(unexpected_change());
                    }
                    LoadConsistency::Changed
                };
                record.fingerprint = fingerprint.to_owned();
                record.count = record.count.saturating_add(1);
                record.has_history |= has_history;
                consistency
            }
        };
        self.persist_file(&candidate)?;
        self.file = candidate;
        Ok(consistency)
    }

    fn persist_file(&self, file: &LedgerFile) -> Result<(), AdapterError> {
        let bytes = serde_json::to_vec(file).map_err(|_| {
            AdapterError::Protocol("hermes replay ledger cannot be serialized".into())
        })?;
        if bytes.len() as u64 > REPLAY_LEDGER_MAX_BYTES {
            return Err(AdapterError::Protocol(
                "hermes replay ledger is full".into(),
            ));
        }
        let tmp = self.path.with_extension("json.tmp");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)
            .map_err(|error| {
                AdapterError::Protocol(format!(
                    "hermes replay ledger cannot be written: {}",
                    error.kind()
                ))
            })?;
        file.write_all(&bytes).map_err(|error| {
            AdapterError::Protocol(format!(
                "hermes replay ledger cannot be written: {}",
                error.kind()
            ))
        })?;
        file.sync_all().ok();
        drop(file);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| {
                AdapterError::Protocol(format!(
                    "hermes replay ledger cannot be secured: {}",
                    error.kind()
                ))
            },
        )?;
        std::fs::rename(&tmp, &self.path).map_err(|error| {
            let _ = std::fs::remove_file(&tmp);
            AdapterError::Protocol(format!(
                "hermes replay ledger cannot be replaced: {}",
                error.kind()
            ))
        })
    }
}

pub fn session_id_sha256(native_session_id: &str) -> String {
    hash_text(native_session_id)
}

pub fn tool_id_sha256(native_tool_call_id: &str) -> String {
    hash_native_id(native_tool_call_id)
}

pub fn text_sha256(text: &str) -> String {
    hash_text(text)
}

// ---- cancel state machine ------------------------------------------------------------------

/// `Running→Cancelling→Terminal` for one live turn. `interrupt` only wins the
/// `Running→Cancelling` transition once; the terminal is observed from the
/// original `session/prompt` response, never from the cancel notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelPhase {
    Running,
    Cancelling,
    Terminal,
}

impl CancelPhase {
    pub fn code(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Terminal => "terminal",
        }
    }
}

/// Shared cancel state of one live turn. `interrupt` and the turn loop run on
/// different tasks; the atomic phase gives a single winner for
/// `Running→Cancelling` so `session/cancel` is sent at most once per turn.
#[derive(Debug)]
pub struct CancelTracker {
    phase: std::sync::atomic::AtomicU8,
}

impl Default for CancelTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelTracker {
    pub fn new() -> Self {
        Self {
            phase: std::sync::atomic::AtomicU8::new(0),
        }
    }

    /// Returns true for the single caller that moved the turn to `Cancelling`.
    pub fn request_cancel(&self) -> bool {
        self.phase
            .compare_exchange(
                0,
                1,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
    }

    pub fn mark_terminal(&self) {
        self.phase.store(2, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn phase(&self) -> CancelPhase {
        match self.phase.load(std::sync::atomic::Ordering::SeqCst) {
            0 => CancelPhase::Running,
            1 => CancelPhase::Cancelling,
            _ => CancelPhase::Terminal,
        }
    }
}

/// Build the public `ToolCall` for a tool that terminated with `failed` in a
/// cancelled turn (live or replayed exactly once).
pub fn failed_tool_call(
    tool_call_id: String,
    assistant_message_id: &str,
    name: Option<String>,
) -> ToolCall {
    ToolCall {
        id: tool_call_id,
        assistant_message_id: assistant_message_id.to_owned(),
        name,
        state: ToolState::Failed,
        input: None,
        input_text: None,
        executed: None,
        content: None,
        error: Some(SafeError::new(SafeErrorCategory::Aborted, None)),
    }
}

// ---- fork orphan quarantine ----------------------------------------------------------------

/// Local quarantine of session ids whose ownership cannot be proven (fork
/// orphans). Quarantined ids are refused for load/resume/prompt/fork; no
/// remote delete/close RPC is ever attempted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuarantineTable {
    entries: Vec<String>,
}

impl QuarantineTable {
    pub fn quarantine(&mut self, session_id: &str) {
        if !self.entries.iter().any(|entry| entry == session_id) {
            self.entries.push(session_id.to_owned());
        }
    }

    pub fn is_quarantined(&self, session_id: &str) -> bool {
        self.entries.iter().any(|entry| entry == session_id)
    }

    /// Count only; ids are native and never leave the adapter.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Session ids present in `after` but not in `before`.
pub fn new_session_ids(before: &[String], after: &[String]) -> Vec<String> {
    let known: HashSet<&str> = before.iter().map(String::as_str).collect();
    let mut fresh: Vec<String> = Vec::new();
    for id in after {
        if !known.contains(id.as_str()) && !fresh.iter().any(|entry| entry == id) {
            fresh.push(id.clone());
        }
    }
    fresh
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(text: &str) -> Value {
        json!({"sessionId": "s", "update": {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": text}}})
    }
    fn agent(text: &str) -> Value {
        json!({"sessionId": "s", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}})
    }
    fn thought(text: &str) -> Value {
        json!({"sessionId": "s", "update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}}})
    }
    fn tool(id: &str, kind: &str) -> Value {
        json!({"sessionId": "s", "update": {"sessionUpdate": "tool_call", "toolCallId": id, "kind": kind, "title": "t"}})
    }
    fn tool_update(id: &str, status: &str) -> Value {
        json!({"sessionId": "s", "update": {"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status}})
    }

    #[test]
    fn compaction_summary_without_depth_and_truncation_fail_closed() {
        let summary = json!({"sessionId": "s", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "[CONTEXT COMPACTION]"}, "_meta": {"hermes": {"compactionSummary": true}}}});
        assert_eq!(
            analyze_replay(&[user("a"), summary], false).unwrap_err(),
            RecoveryDiagnostic::HistoryCompactionSummary
        );
        assert_eq!(
            analyze_replay(&[user("a")], true).unwrap_err(),
            RecoveryDiagnostic::HistoryReplayTruncated
        );
        assert_eq!(
            analyze_replay(&[tool("", "execute")], false).unwrap_err(),
            RecoveryDiagnostic::HistoryMissingStableKey
        );
        assert_eq!(
            analyze_replay(
                &[user("a"), tool("x", "execute"), tool("x", "execute")],
                false
            )
            .unwrap_err(),
            RecoveryDiagnostic::HistoryDuplicateItem
        );
        // Tool items before any user message cannot be matched to a turn.
        assert_eq!(
            analyze_replay(&[tool("x", "execute")], false).unwrap_err(),
            RecoveryDiagnostic::HistoryMissingStableKey
        );
    }

    #[test]
    fn cancelled_turn_partial_replay_matches_or_needs_verification() {
        let record = CancelledTurnRecord {
            turn: "hermes-turn-3".into(),
            session_sha256: session_id_sha256("s"),
            user_sha256: Some(text_sha256("run sleep")),
            user_chars: 9,
            assistant_message_id: "hermes-msg-3".into(),
            tools: vec![CancelledToolRecord {
                id_sha256: tool_id_sha256("native-tool-1"),
                kind: Some("execute".into()),
            }],
            projected: false,
            residual: false,
        };
        // Real shape: user chunks, tool_call, tool_call_update(failed), then
        // the next (non-cancelled) turn starts with its own user message.
        let replay = vec![
            user("run "),
            user("sleep"),
            tool("native-tool-1", "execute"),
            tool_update("native-tool-1", "failed"),
            user("next turn"),
            agent("thanks"),
        ];
        let summary = analyze_replay(&replay, false).unwrap();
        assert_eq!(summary.segments.len(), 2);
        assert_eq!(
            match_cancelled_turn(&summary, &record),
            Ok(CancelledTurnProjection::Project {
                tools: vec![(tool_id_sha256("native-tool-1"), Some("execute".into()))]
            })
        );
        // Real Hermes 1.0.0 reasoning shape: `agent_thought_chunk` items
        // precede the tool call and are replayed. Thoughts are not an
        // assistant body: the cancelled turn still matches, and the counts
        // are kept apart.
        let with_thoughts = vec![
            user("run sleep"),
            thought("I should run "),
            thought("the sleep tool"),
            tool("native-tool-1", "execute"),
            tool_update("native-tool-1", "failed"),
        ];
        let summary = analyze_replay(&with_thoughts, false).unwrap();
        assert_eq!(summary.segments.len(), 1);
        assert_eq!(summary.segments[0].agent_thought_chunks, 2);
        assert_eq!(summary.segments[0].agent_message_chunks, 0);
        assert_eq!(
            match_cancelled_turn(&summary, &record),
            Ok(CancelledTurnProjection::Project {
                tools: vec![(tool_id_sha256("native-tool-1"), Some("execute".into()))]
            })
        );
        // Thoughts still feed the fingerprint: a thought that turns into body
        // text between two loads is an inconsistent repeated load.
        let with_body_after_thoughts = vec![
            user("run sleep"),
            agent("I should run "),
            thought("the sleep tool"),
            tool("native-tool-1", "execute"),
            tool_update("native-tool-1", "failed"),
        ];
        let body_summary = analyze_replay(&with_body_after_thoughts, false).unwrap();
        assert_ne!(body_summary.fingerprint, summary.fingerprint);
        // Assistant body inside the cancelled turn → verification.
        let with_body = vec![
            user("run sleep"),
            agent("partial"),
            tool("native-tool-1", "execute"),
            tool_update("native-tool-1", "failed"),
        ];
        let summary = analyze_replay(&with_body, false).unwrap();
        assert_eq!(
            match_cancelled_turn(&summary, &record).unwrap_err(),
            RecoveryDiagnostic::CancelledTurnAssistantBody
        );
        // Completed tool → verification; mismatched tool set → verification.
        let completed = vec![
            user("run sleep"),
            tool("native-tool-1", "execute"),
            tool_update("native-tool-1", "completed"),
        ];
        assert_eq!(
            match_cancelled_turn(&analyze_replay(&completed, false).unwrap(), &record).unwrap_err(),
            RecoveryDiagnostic::CancelledTurnToolCompleted
        );
        let other_tool = vec![
            user("run sleep"),
            tool("native-tool-2", "execute"),
            tool_update("native-tool-2", "failed"),
        ];
        assert_eq!(
            match_cancelled_turn(&analyze_replay(&other_tool, false).unwrap(), &record)
                .unwrap_err(),
            RecoveryDiagnostic::CancelledTurnToolMismatch
        );
        // Missing persisted counterpart → verification.
        assert_eq!(
            match_cancelled_turn(&analyze_replay(&[user("other")], false).unwrap(), &record)
                .unwrap_err(),
            RecoveryDiagnostic::CancelledTurnMissing
        );
        // Already projected → skip, never a second projection.
        let projected = CancelledTurnRecord {
            projected: true,
            ..record.clone()
        };
        let summary = analyze_replay(&replay, false).unwrap();
        assert_eq!(
            match_cancelled_turn(&summary, &projected),
            Ok(CancelledTurnProjection::AlreadyProjected)
        );
        // Duplicate user message for the same cancelled turn → verification.
        // Two consecutive user chunks are one message; interleave an agent
        // chunk to force a second segment with the same text.
        let duplicated = vec![
            user("run sleep"),
            agent("x"),
            user("run sleep"),
            tool("native-tool-1", "execute"),
            tool_update("native-tool-1", "failed"),
        ];
        let summary = analyze_replay(&duplicated, false).unwrap();
        assert_eq!(summary.segments.len(), 2);
        assert_eq!(
            match_cancelled_turn(&summary, &record).unwrap_err(),
            RecoveryDiagnostic::CancelledTurnDuplicate
        );
    }

    #[test]
    fn ledger_persists_projected_flag_across_reopen_and_bounds_version() {
        let work = tempfile::tempdir().unwrap();
        let mut ledger = ReplayLedger::open(work.path()).unwrap();
        assert_eq!(ledger.summary().cancelled, 0);
        let record = CancelledTurnRecord {
            turn: "hermes-turn-1".into(),
            session_sha256: session_id_sha256("s"),
            user_sha256: Some(text_sha256("hello")),
            user_chars: 5,
            assistant_message_id: "hermes-msg-1".into(),
            tools: Vec::new(),
            projected: false,
            residual: false,
        };
        ledger.record_cancelled(record.clone()).unwrap();
        assert_eq!(
            ledger
                .commit_load(&session_id_sha256("s"), "fp", true, None, true)
                .unwrap(),
            LoadConsistency::First
        );
        assert_eq!(
            ledger
                .commit_load(&session_id_sha256("s"), "fp", true, Some("fp"), true)
                .unwrap(),
            LoadConsistency::Same
        );
        assert_eq!(
            ledger
                .commit_load(&session_id_sha256("s"), "fp2", true, Some("fp"), true)
                .unwrap(),
            LoadConsistency::Changed
        );
        drop(ledger);
        use std::os::unix::fs::MetadataExt as _;
        let path = work.path().join(REPLAY_LEDGER_FILE);
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("\"hello\""),
            "user text must never be persisted"
        );
        let mut reopened = ReplayLedger::open(work.path()).unwrap();
        assert!(
            !reopened
                .cancelled(&session_id_sha256("s"), "hermes-turn-1")
                .unwrap()
                .projected
        );
        assert_eq!(
            reopened
                .claim_projection(&session_id_sha256("s"), "hermes-turn-1")
                .unwrap(),
            Some(ProjectionClaim::Claimed)
        );
        assert!(
            reopened
                .cancelled(&session_id_sha256("s"), "hermes-turn-1")
                .unwrap()
                .projected
        );
        assert_eq!(reopened.summary().projected, 1);
        drop(reopened);
        std::fs::write(&path, "{\"version\": 99}").unwrap();
        assert!(matches!(
            ReplayLedger::open(work.path()),
            Err(AdapterError::Protocol(_))
        ));
        std::fs::write(&path, "not json").unwrap();
        assert!(matches!(
            ReplayLedger::open(work.path()),
            Err(AdapterError::Protocol(_))
        ));
    }

    #[test]
    fn ledger_write_failure_rolls_back_memory_for_every_write_path() {
        use std::os::unix::fs::PermissionsExt as _;
        let work = tempfile::tempdir().unwrap();
        let mut ledger = ReplayLedger::open(work.path()).unwrap();
        let session = session_id_sha256("s");
        let first = CancelledTurnRecord {
            turn: "hermes-turn-1".into(),
            session_sha256: session.clone(),
            user_sha256: Some(text_sha256("run")),
            user_chars: 3,
            assistant_message_id: "hermes-msg-1".into(),
            tools: Vec::new(),
            projected: false,
            residual: false,
        };
        ledger.record_cancelled(first.clone()).unwrap();
        assert_eq!(
            ledger
                .commit_load(&session, "fp1", true, None, true)
                .unwrap(),
            LoadConsistency::First
        );
        let path = work.path().join(REPLAY_LEDGER_FILE);
        let disk_before = std::fs::read(&path).unwrap();
        let original_mode = std::fs::metadata(work.path()).unwrap().permissions().mode();
        std::fs::set_permissions(work.path(), std::fs::Permissions::from_mode(0o500)).unwrap();

        // Every write path fails on the read-only session root and leaves the
        // in-memory ledger (baseline/summary/cancelled) identical to disk.
        assert!(
            ledger
                .commit_load(&session, "fp2", true, Some("fp1"), true)
                .is_err()
        );
        let second = CancelledTurnRecord {
            turn: "hermes-turn-2".into(),
            ..first.clone()
        };
        assert!(ledger.record_cancelled(second).is_err());
        assert!(ledger.mark_residual(&session, "hermes-turn-1").is_err());
        assert!(ledger.claim_projection(&session, "hermes-turn-1").is_err());

        std::fs::set_permissions(work.path(), std::fs::Permissions::from_mode(original_mode))
            .unwrap();
        assert_eq!(ledger.load_baseline(&session).as_deref(), Some("fp1"));
        assert_eq!(
            ledger.summary(),
            LedgerSummary {
                cancelled: 1,
                projected: 0,
                loads: 1,
            }
        );
        assert!(ledger.cancelled(&session, "hermes-turn-2").is_none());
        let kept = ledger.cancelled(&session, "hermes-turn-1").unwrap();
        assert_eq!(kept, &first);
        assert!(!kept.projected && !kept.residual);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            disk_before,
            "a failed write never changes the ledger file"
        );
        // Once writable again, the same paths work from the clean baseline.
        assert_eq!(
            ledger
                .commit_load(&session, "fp2", true, Some("fp1"), true)
                .unwrap(),
            LoadConsistency::Changed
        );
        assert_eq!(ledger.load_baseline(&session).as_deref(), Some("fp2"));
        assert_eq!(ledger.summary().loads, 2);
    }

    #[test]
    fn check_load_is_read_only_and_zero_turn_loads_do_not_mark_history() {
        let work = tempfile::tempdir().unwrap();
        let mut ledger = ReplayLedger::open(work.path()).unwrap();
        let session = session_id_sha256("s");
        // A zero-turn new session: the first empty adopt commits a record
        // that does not count as history, so the session stays adoptable.
        assert!(!ledger.has_session(&session));
        assert_eq!(
            ledger
                .commit_load(&session, "empty", false, None, true)
                .unwrap(),
            LoadConsistency::First
        );
        assert!(!ledger.has_session(&session));
        assert_eq!(ledger.check_load(&session, "empty"), LoadConsistency::Same);
        assert_eq!(
            ledger
                .commit_load(&session, "empty", false, Some("empty"), true)
                .unwrap(),
            LoadConsistency::Same
        );
        assert!(!ledger.has_session(&session));
        // The CAS refuses a changed fingerprint without `allow_change` and
        // leaves the ledger untouched.
        assert!(
            ledger
                .commit_load(&session, "turn-1", true, Some("empty"), false)
                .is_err()
        );
        assert_eq!(ledger.load_baseline(&session).as_deref(), Some("empty"));
        assert!(!ledger.has_session(&session));
        // A verified non-empty load marks history.
        assert_eq!(
            ledger
                .commit_load(&session, "turn-1", true, Some("empty"), true)
                .unwrap(),
            LoadConsistency::Changed
        );
        assert!(ledger.has_session(&session));
        // `check_load` never writes: a deviant replay keeps reporting Changed
        // on every retry and the baseline stays the verified one, across a
        // reopen as well.
        assert_eq!(
            ledger.check_load(&session, "deviant"),
            LoadConsistency::Changed
        );
        assert_eq!(
            ledger.check_load(&session, "deviant"),
            LoadConsistency::Changed
        );
        assert_eq!(ledger.check_load(&session, "turn-1"), LoadConsistency::Same);
        drop(ledger);
        let mut reopened = ReplayLedger::open(work.path()).unwrap();
        assert_eq!(
            reopened.check_load(&session, "deviant"),
            LoadConsistency::Changed
        );
        assert_eq!(
            reopened.check_load(&session, "turn-1"),
            LoadConsistency::Same
        );
        assert!(reopened.has_session(&session));
        // An empty load after history exists is still recorded as a load
        // (counted) but never clears the history mark.
        assert_eq!(
            reopened
                .commit_load(&session, "empty-again", false, Some("turn-1"), true)
                .unwrap(),
            LoadConsistency::Changed
        );
        assert!(reopened.has_session(&session));
        // Four commits only: the read-only checks and the refused CAS above
        // never count.
        assert_eq!(reopened.summary().loads, 4);
        // CAS: a stale expectation (another load committed in between) never
        // writes, whatever `allow_change` says, and a baseline that no
        // longer exists fails the same way.
        let before = reopened.load_baseline(&session).unwrap();
        assert!(
            reopened
                .commit_load(&session, "stale", false, Some("turn-1"), true)
                .is_err()
        );
        assert!(
            reopened
                .commit_load(&session, "stale", false, Some("empty"), true)
                .is_err()
        );
        assert!(
            reopened
                .commit_load(&session, "stale", false, None, true)
                .is_err()
        );
        assert_eq!(reopened.load_baseline(&session).unwrap(), before);
        let fresh = session_id_sha256("fresh");
        assert!(
            reopened
                .commit_load(&fresh, "x", false, Some("something"), true)
                .is_err()
        );
        assert_eq!(reopened.load_baseline(&fresh), None);
        // Unknown session → First, nothing persisted.
        assert_eq!(
            reopened.check_load(&session_id_sha256("other"), "x"),
            LoadConsistency::First
        );
        assert!(!reopened.has_session(&session_id_sha256("other")));
    }

    #[test]
    fn quarantine_and_new_session_diff_never_guess_ownership() {
        let mut quarantine = QuarantineTable::default();
        quarantine.quarantine("orphan");
        quarantine.quarantine("orphan");
        assert_eq!(quarantine.len(), 1);
        assert!(quarantine.is_quarantined("orphan"));
        assert!(!quarantine.is_quarantined("child"));
        assert_eq!(
            new_session_ids(
                &["a".to_owned()],
                &["a".to_owned(), "b".to_owned(), "b".to_owned()]
            ),
            vec!["b".to_owned()]
        );
        assert_eq!(
            RecoveryDiagnostic::SessionMappingMissing
                .into_load_error()
                .to_string(),
            "session hermes recovery requires verification: fork_orphan_after_invalid_cwd was not created by this adapter"
        );
        assert!(matches!(
            RecoveryDiagnostic::HistoryIncomplete.into_recovery_error(),
            AdapterError::Unsupported(_)
        ));
        assert!(matches!(
            RecoveryDiagnostic::HistoryCompactionSummary.into_load_error(),
            AdapterError::Protocol(_)
        ));
        assert!(matches!(
            RecoveryDiagnostic::CancelledTurnToolMismatch.into_recovery_error(),
            AdapterError::Unsupported(_)
        ));
    }
}
