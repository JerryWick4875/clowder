//! Daemon-side direct chat execution and its local SQLite recovery state.
//!
//! Each submitted Clowder request is bound to the environment, instance,
//! validated canonical directory and model selection. The Clowder session id
//! to native OpenCode session id mapping stays only in this daemon's local
//! SQLite database and is never sent to Server or the browser. Requests are
//! persisted before acknowledgement so a retransmit with the same stable
//! request id is answered from the stored result and never executes twice.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use clowder_protocol::{
    CHAT_ACK_TYPE, CHAT_EVENT_TYPE, CHAT_INTERACTION_ACK_TYPE, CHAT_STOP_ACK_TYPE,
    CHAT_SUBMIT_TYPE, CHAT_SYNC_BATCH_TYPE, CHAT_SYNC_DONE_TYPE, ChatAck, ChatEventAck,
    ChatEventData, ChatEventFrame, ChatInteractionAck, ChatInteractionReply, ChatStop, ChatStopAck,
    ChatSubmit, ChatSyncBatch, ChatSyncDone, ChatSyncEvent, ChatSyncRequest, ChatSyncSessionCursor,
    ChatSyncSessionState, ChatSyncSessionStatus, DAEMON_WS_MAX_MESSAGE_BYTES,
    InteractionAnswerValue, InteractionDecision, InteractionKind, InteractionOutcome,
    MAX_CHAT_EVENT_TEXT_BYTES, MAX_CHAT_SYNC_BATCH_EVENTS, PermissionResource, QuestionField,
    QuestionOption, StopOutcome, TargetCapabilityProjection, canonical_chat_references,
    validate_chat_event_ack, validate_chat_stop, validate_chat_sync_request,
    validate_interaction_event, validate_interaction_reply,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
#[cfg(unix)]
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use clowder_protocol::{BotMemory, CapabilitySource};

use crate::adapter::{
    AdapterCapabilities, AdapterLaunchOptions, AdapterLaunchRequest, AdapterPurpose,
    AdapterRegistry, AgentAdapter, CapabilitiesCache, ConfigOptionOverride, DelegatedInteraction,
    DelegationSessionRequest, McpInjection, NativeTurnHandle, ProcessLifecyclePolicy,
    SessionAdoptRequest, SessionCreateRequest, TurnRequest, project_capabilities,
};
#[cfg(unix)]
use crate::git::{ReferenceVerificationEngine, ReferenceVerifyError};
use crate::opencode::{
    AdapterError, AdapterEvent, FormInfo, FormState, ModelSelection, PermissionDecision,
    PermissionRequest, ToolState, TurnStatus, resolve_resource_in_directory,
};
use crate::targets::{InstanceCapabilitiesCache, InstanceDef, current_system_account};

const MAX_ID_CHARS: usize = 200;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_DIRECTORY_CHARS: usize = 4096;
const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(180);
const DEFAULT_PENDING_WAIT: Duration = Duration::from_secs(15);
const DEFAULT_EVENT_BUFFER_MAX_EVENTS: usize = 2048;
const DEFAULT_EVENT_BUFFER_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Read-only persisted session workspace binding shared with `FileService`.
/// Intentionally omits `native_session_id` so file operations never see native
/// Agent identifiers or touch any adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFileBinding {
    pub clowder_session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub directory: String,
}

/// Independent, safe local-state failure categories for connection logs/stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatStoreError {
    UnsafePath,
    Permission,
    WalUnsupported,
    UnsupportedSchema,
    InvalidSchema,
    InitFailed,
    QueryFailed,
}

impl ChatStoreError {
    pub fn category(self) -> &'static str {
        match self {
            Self::UnsafePath => "chat_state_unsafe_path",
            Self::Permission => "chat_state_permission_failed",
            Self::WalUnsupported => "chat_state_wal_unsupported",
            Self::UnsupportedSchema => "chat_state_unsupported_version",
            Self::InvalidSchema => "chat_state_invalid_schema",
            Self::InitFailed => "chat_state_init_failed",
            Self::QueryFailed => "chat_state_query_failed",
        }
    }
}

impl std::fmt::Display for ChatStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.category())
    }
}

impl std::error::Error for ChatStoreError {}

fn valid_opaque(value: &str, max_chars: usize) -> bool {
    !value.is_empty() && value.chars().count() <= max_chars && !value.chars().any(char::is_control)
}

fn valid_request_id(value: &str) -> bool {
    (16..=128).contains(&value.len())
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

fn valid_directory(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= MAX_DIRECTORY_CHARS
        && !value.chars().any(char::is_control)
}

fn valid_model_label(value: &str, max_chars: usize) -> bool {
    !value.is_empty()
        && value.trim() == value
        && value.chars().count() <= max_chars
        && !value.chars().any(char::is_control)
}

// Only the adapter input is structured. Persisted text and duplicate checks
// keep the original message, including when it already looks like JSON.
fn turn_text(submit: &ChatSubmit) -> String {
    #[derive(serde::Serialize)]
    struct BotInput<'a> {
        bot_prompt: &'a str,
        user_message: &'a str,
    }

    match submit.bot_prompt.as_deref() {
        None | Some("") => submit.text.clone(),
        Some(bot_prompt) => serde_json::to_string(&BotInput {
            bot_prompt,
            user_message: &submit.text,
        })
        .expect("a pair of strings always serializes to JSON"),
    }
}

fn model_effort(variant: &str) -> Option<String> {
    match variant {
        "" | "default" => None,
        value => Some(value.to_owned()),
    }
}

#[cfg(unix)]
async fn wait_for_cancel(rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    let _ = rx.changed().await;
}

#[cfg(unix)]
fn codex_child_directory(root: &Path, instance_id: &str, child_session_id: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(b"clowder-codex-chat-session-v1\0");
    hasher.update(instance_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(child_session_id.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    root.join("sessions")
        .join(format!("session-{}", &hex[..32]))
}

#[cfg(unix)]
fn remove_codex_child_directory(path: &Path) -> std::io::Result<()> {
    let result = (|| {
        let parent = path.parent().expect("Codex child directory has a parent");
        if std::fs::canonicalize(parent)? != parent || !std::fs::symlink_metadata(path)?.is_dir() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        std::fs::remove_dir_all(path)
    })();
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn sanitize_action(raw: &str) -> String {
    match raw {
        "read" | "write" | "edit" | "patch" | "delete" | "command" | "webfetch" => raw.to_owned(),
        // OpenCode reports bash permission requests as "shell"; normalize to the
        // existing shared "command" category instead of forwarding upstream values.
        "shell" => "command".to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn sanitize_terminal_category(raw: &str) -> &'static str {
    match raw {
        "auth" => "auth",
        "rate_limited" => "rate_limited",
        "quota_exhausted" => "quota_exhausted",
        "provider" => "provider",
        "invalid_request" => "invalid_request",
        "aborted" => "aborted",
        "permission_rejected" => "permission_rejected",
        "tool" => "tool",
        "http" => "http",
        _ => "unknown",
    }
}

fn sanitize_reason(raw: &str) -> String {
    match raw {
        "user" | "shutdown" | "superseded" | "inactivity" => raw.to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn permission_chat_event(
    canonical: &Path,
    request: &PermissionRequest,
    source_tool: Option<String>,
) -> ChatEventData {
    let path_action = matches!(
        request.action.as_str(),
        "read" | "write" | "edit" | "patch" | "delete"
    );
    let resources = request
        .resources
        .iter()
        .map(|raw| {
            let resolved = path_action
                .then(|| resolve_resource_in_directory(canonical, raw))
                .flatten();
            PermissionResource {
                raw: raw.clone(),
                resolved: resolved
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                outside_workspace: path_action.then_some(resolved.is_none()),
            }
        })
        .collect();
    ChatEventData::Permission {
        permission_id: request.id.clone(),
        action: sanitize_action(&request.action),
        resources,
        message: request.message.clone(),
        source_tool,
        working_directory: canonical.to_string_lossy().into_owned(),
        options: vec!["once".to_owned(), "reject".to_owned()],
    }
}

fn question_chat_event(form: &FormInfo) -> ChatEventData {
    let unsupported = form
        .fields
        .iter()
        .any(|field| !matches!(field.kind.as_str(), "string" | "multiselect"));
    ChatEventData::Question {
        form_id: form.id.clone(),
        title: Some(form.title.clone()),
        description: None,
        // This adapter has a real form DELETE operation for every projected form.
        cancellable: true,
        unsupported,
        fields: form
            .fields
            .iter()
            .map(|field| QuestionField {
                key: field.key.clone(),
                kind: field.kind.clone(),
                title: field.title.clone(),
                description: field.description.clone(),
                required: field.required,
                custom: field.custom,
                options: field
                    .options
                    .iter()
                    .map(|option| QuestionOption {
                        value: option.value.clone(),
                        label: option.label.clone(),
                        description: option.description.clone(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[derive(Debug, Clone)]
struct SessionRow {
    bot_memory: Option<BotMemory>,
    clowder_session_id: String,
    environment_id: String,
    instance_id: String,
    native_session_id: String,
    directory: String,
    provider_id: String,
    model_id: String,
    variant: String,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, Clone)]
struct RequestRow {
    bot_memory: Option<BotMemory>,
    request_id: String,
    clowder_session_id: String,
    environment_id: String,
    instance_id: String,
    _native_session_id: Option<String>,
    inbox_id: Option<String>,
    directory: String,
    provider_id: String,
    model_id: String,
    variant: String,
    text: String,
    references_json: String,
    status: String,
    error: Option<String>,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, Clone)]
struct BufferedEventRow {
    event_id: String,
    session_id: String,
    request_id: String,
    daemon_seq: i64,
    event_json: String,
}

impl RequestRow {
    fn matches_submit(&self, submit: &ChatSubmit, references_json: &str) -> bool {
        self.clowder_session_id == submit.session_id
            && self.environment_id == submit.environment_id
            && self.instance_id == submit.instance_id
            && self.directory == submit.directory
            && self.provider_id == submit.provider_id
            && self.model_id == submit.model_id
            && self.variant == submit.variant
            && self.text == submit.text
            && self.references_json == references_json
            && self.bot_memory == submit.bot_memory
    }
}

enum BeginOutcome {
    Created,
    Existing(Box<RequestRow>),
}

struct ChatStore {
    conn: Mutex<Connection>,
    event_buffer_max_events: usize,
    event_buffer_max_bytes: usize,
    round_start_high_water_failure: AtomicBool,
}

const CHAT_SESSIONS_TABLE_SQL: &str = "CREATE TABLE chat_sessions (
        clowder_session_id TEXT PRIMARY KEY,
        environment_id TEXT NOT NULL,
        instance_id TEXT NOT NULL,
        native_session_id TEXT NOT NULL,
        directory TEXT NOT NULL,
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        variant TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        bot_memory TEXT CHECK (length(bot_memory) <= 256)
    )";
const CHAT_REQUESTS_TABLE_SQL: &str = "CREATE TABLE chat_requests (
        request_id TEXT PRIMARY KEY,
        clowder_session_id TEXT NOT NULL,
        environment_id TEXT NOT NULL,
        instance_id TEXT NOT NULL,
        native_session_id TEXT,
        inbox_id TEXT,
        directory TEXT NOT NULL,
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        variant TEXT NOT NULL,
        text TEXT NOT NULL,
        references_json TEXT NOT NULL CHECK (length(references_json) <= 32768),
        status TEXT NOT NULL CHECK (status IN ('pending', 'accepted', 'failed')),
        error TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        bot_memory TEXT CHECK (length(bot_memory) <= 256)
    )";
const CHAT_EVENT_SEQUENCE_TABLE_SQL: &str = "CREATE TABLE chat_event_sequence (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        next_daemon_seq INTEGER NOT NULL CHECK (next_daemon_seq > 0)
    )";
const CHAT_OUTBOUND_EVENTS_TABLE_SQL: &str = "CREATE TABLE chat_outbound_events (
        event_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        request_id TEXT NOT NULL,
        daemon_seq INTEGER NOT NULL UNIQUE CHECK (daemon_seq > 0),
        event_json TEXT NOT NULL,
        acked INTEGER NOT NULL DEFAULT 0 CHECK (acked IN (0, 1)),
        created_at INTEGER NOT NULL
    )";
const CHAT_SESSION_BUFFERS_TABLE_SQL: &str = "CREATE TABLE chat_session_buffers (
        session_id TEXT PRIMARY KEY,
        truncated INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0, 1)),
        needs_review INTEGER NOT NULL DEFAULT 0 CHECK (needs_review IN (0, 1)),
        updated_at INTEGER NOT NULL
    )";
const BOT_MEMORY_SCHEMA: &str = "
    ALTER TABLE chat_sessions ADD COLUMN bot_memory TEXT CHECK (length(bot_memory) <= 256);
    ALTER TABLE chat_requests ADD COLUMN bot_memory TEXT CHECK (length(bot_memory) <= 256);
    PRAGMA user_version = 5;
";

const V4_SCHEMA_SQL: &str = "
    CREATE TABLE chat_sessions (
        clowder_session_id TEXT PRIMARY KEY,
        environment_id TEXT NOT NULL,
        instance_id TEXT NOT NULL,
        native_session_id TEXT NOT NULL,
        directory TEXT NOT NULL,
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        variant TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE TABLE chat_requests (
        request_id TEXT PRIMARY KEY,
        clowder_session_id TEXT NOT NULL,
        environment_id TEXT NOT NULL,
        instance_id TEXT NOT NULL,
        native_session_id TEXT,
        inbox_id TEXT,
        directory TEXT NOT NULL,
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        variant TEXT NOT NULL,
        text TEXT NOT NULL,
        references_json TEXT NOT NULL CHECK (length(references_json) <= 32768),
        status TEXT NOT NULL CHECK (status IN ('pending', 'accepted', 'failed')),
        error TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX idx_chat_requests_session ON chat_requests(clowder_session_id);
    CREATE TABLE chat_event_sequence (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        next_daemon_seq INTEGER NOT NULL CHECK (next_daemon_seq > 0)
    );
    INSERT INTO chat_event_sequence (id, next_daemon_seq) VALUES (1, 1);
    CREATE TABLE chat_outbound_events (
        event_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        request_id TEXT NOT NULL,
        daemon_seq INTEGER NOT NULL UNIQUE CHECK (daemon_seq > 0),
        event_json TEXT NOT NULL,
        acked INTEGER NOT NULL DEFAULT 0 CHECK (acked IN (0, 1)),
        created_at INTEGER NOT NULL
    );
    CREATE INDEX idx_chat_outbound_events_session
        ON chat_outbound_events(session_id, daemon_seq);
    CREATE TABLE chat_session_buffers (
        session_id TEXT PRIMARY KEY,
        truncated INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0, 1)),
        needs_review INTEGER NOT NULL DEFAULT 0 CHECK (needs_review IN (0, 1)),
        updated_at INTEGER NOT NULL
    );
";

fn encode_sqlite_path(path: &Path) -> String {
    let mut uri = String::from("file:");
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let raw = path.to_string_lossy();
    for &byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'/'
            | b':'
            | b'\\' => uri.push(byte as char),
            _ => {
                uri.push('%');
                uri.push(HEX[(byte >> 4) as usize] as char);
                uri.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    uri
}

fn reject_wal_sidecars(path: &Path) -> Result<(), ChatStoreError> {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        match std::fs::symlink_metadata(&sidecar) {
            Ok(_) => return Err(ChatStoreError::WalUnsupported),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(ChatStoreError::UnsafePath),
        }
    }
    Ok(())
}

fn reject_wal(path: &Path) -> Result<(), ChatStoreError> {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        match std::fs::symlink_metadata(&sidecar) {
            Ok(_) => return Err(ChatStoreError::WalUnsupported),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(ChatStoreError::UnsafePath),
        }
    }
    match std::fs::File::open(path) {
        Ok(mut file) => {
            use std::io::Read;
            let mut header = [0u8; 20];
            match file.read_exact(&mut header) {
                Ok(()) => {
                    if header[18] == 2 || header[19] == 2 {
                        return Err(ChatStoreError::WalUnsupported);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {}
                Err(_) => return Err(ChatStoreError::UnsafePath),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(ChatStoreError::UnsafePath),
    }
    Ok(())
}

fn check_table(
    conn: &Connection,
    table: &str,
    expected: &[(&str, &str, bool, i64)],
) -> Result<(), ChatStoreError> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info(\"{table}\")"))
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    let actual = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)? != 0,
                row.get::<_, i64>(5)?,
            ))
        })
        .map_err(|_| ChatStoreError::InvalidSchema)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    if actual.len() != expected.len() {
        return Err(ChatStoreError::InvalidSchema);
    }
    for (got, want) in actual.iter().zip(expected) {
        if got.0 != want.0
            || !got.1.eq_ignore_ascii_case(want.1)
            || got.2 != want.2
            || got.3 != want.3
        {
            return Err(ChatStoreError::InvalidSchema);
        }
    }
    Ok(())
}

fn normalize_sql(sql: &str) -> String {
    let mut out = String::new();
    let mut chars = sql.chars().peekable();
    let mut in_string = false;
    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    out.push(chars.next().unwrap_or('\''));
                } else {
                    in_string = false;
                }
            }
        } else if ch == '\'' {
            out.push(ch);
            in_string = true;
        } else if !ch.is_whitespace() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out.trim_end_matches(';').to_string()
}

fn actual_table_sql(conn: &Connection, table: &str) -> Result<String, ChatStoreError> {
    conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1",
        params![table],
        |row| row.get::<_, String>(0),
    )
    .map_err(|_| ChatStoreError::InvalidSchema)
}

fn index_key_columns(conn: &Connection, index_name: &str) -> Result<Vec<String>, ChatStoreError> {
    let quoted = index_name.replace('"', "\"\"");
    let mut stmt = conn
        .prepare(&format!("PRAGMA index_xinfo(\"{quoted}\")"))
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    let mut entries = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(5)?,
            ))
        })
        .map_err(|_| ChatStoreError::InvalidSchema)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    entries.sort_by_key(|entry| entry.0);
    let mut columns = Vec::new();
    for (_, cid, name, is_key) in entries {
        if is_key == 0 {
            continue;
        }
        let Some(name) = name else {
            return Err(ChatStoreError::InvalidSchema);
        };
        if cid < 0 {
            return Err(ChatStoreError::InvalidSchema);
        }
        columns.push(name);
    }
    Ok(columns)
}

fn validate_table_indexes(
    conn: &Connection,
    table: &str,
    pk_column: &str,
    extra: Option<(&str, &str)>,
) -> Result<(), ChatStoreError> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA index_list(\"{table}\")"))
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    let indexes = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)? != 0,
            ))
        })
        .map_err(|_| ChatStoreError::InvalidSchema)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    let mut pk_count = 0;
    let mut extra_count = 0;
    for (name, unique, origin, partial) in indexes {
        if origin == "pk" {
            pk_count += 1;
            if !unique || partial {
                return Err(ChatStoreError::InvalidSchema);
            }
            let columns = index_key_columns(conn, &name)?;
            if columns != vec![pk_column.to_owned()] {
                return Err(ChatStoreError::InvalidSchema);
            }
        } else if let Some((expected_name, expected_column)) = extra
            && name == expected_name
        {
            extra_count += 1;
            if unique || origin != "c" || partial {
                return Err(ChatStoreError::InvalidSchema);
            }
            let columns = index_key_columns(conn, &name)?;
            if columns != vec![expected_column.to_owned()] {
                return Err(ChatStoreError::InvalidSchema);
            }
        } else {
            return Err(ChatStoreError::InvalidSchema);
        }
    }
    if pk_count != 1 || (extra.is_some() && extra_count != 1) {
        return Err(ChatStoreError::InvalidSchema);
    }
    Ok(())
}

fn validate_outbound_indexes(conn: &Connection) -> Result<(), ChatStoreError> {
    let mut stmt = conn
        .prepare("PRAGMA index_list(\"chat_outbound_events\")")
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    let indexes = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)? != 0,
            ))
        })
        .map_err(|_| ChatStoreError::InvalidSchema)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    let mut primary = false;
    let mut sequence = false;
    let mut session = false;
    for (name, unique, origin, partial) in indexes {
        if partial {
            return Err(ChatStoreError::InvalidSchema);
        }
        let columns = index_key_columns(conn, &name)?;
        match (origin.as_str(), name.as_str()) {
            ("pk", _) => {
                if primary || !unique || columns != vec!["event_id".to_owned()] {
                    return Err(ChatStoreError::InvalidSchema);
                }
                primary = true;
            }
            ("u", _) => {
                if sequence || !unique || columns != vec!["daemon_seq".to_owned()] {
                    return Err(ChatStoreError::InvalidSchema);
                }
                sequence = true;
            }
            ("c", "idx_chat_outbound_events_session") => {
                if session
                    || unique
                    || columns != vec!["session_id".to_owned(), "daemon_seq".to_owned()]
                {
                    return Err(ChatStoreError::InvalidSchema);
                }
                session = true;
            }
            _ => return Err(ChatStoreError::InvalidSchema),
        }
    }
    if !primary || !sequence || !session {
        return Err(ChatStoreError::InvalidSchema);
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn migrate_snapshot(_: &Path, _: &Path) -> std::process::ExitCode {
    eprintln!("升级仅支持 Linux 上只读挂载的独立冷备。");
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
pub fn migrate_snapshot(snapshot: &Path, output: &Path) -> std::process::ExitCode {
    let result = clowder_offline::snapshot_file(snapshot, "chat.sqlite").and_then(|source| {
        clowder_offline::publish_snapshot(source, output, "chat.sqlite", upgrade_copy)
    });
    match result {
        Ok(()) => {
            println!("已生成独立的 v5 副本，请先只读核对再恢复。");
            std::process::ExitCode::SUCCESS
        }
        Err(reason) => {
            eprintln!("升级失败：{reason}。保留原冷备，隔离本次输出，另选新目录重试。");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
fn upgrade_copy(path: &Path) -> Result<(), &'static str> {
    use clowder_offline::{STRUCTURE, VERSION};

    fn catalog(conn: &Connection) -> rusqlite::Result<Vec<String>> {
        conn.prepare(
            "SELECT sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type, name",
        )?
        .query_map([], |row| row.get(0))?
        .collect()
    }

    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|_| STRUCTURE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| STRUCTURE)?;
    let version: i64 = tx
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|_| STRUCTURE)?;
    if version != 4 {
        return Err(VERSION);
    }
    let reference = Connection::open_in_memory().map_err(|_| STRUCTURE)?;
    reference
        .execute_batch(V4_SCHEMA_SQL)
        .map_err(|_| STRUCTURE)?;
    if catalog(&tx).map_err(|_| STRUCTURE)? != catalog(&reference).map_err(|_| STRUCTURE)?
        || tx
            .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .map_err(|_| STRUCTURE)?
            != "ok"
    {
        return Err(STRUCTURE);
    }
    tx.execute_batch(BOT_MEMORY_SCHEMA).map_err(|_| STRUCTURE)?;
    validate_schema(&tx).map_err(|_| STRUCTURE)?;
    tx.commit().map_err(|_| STRUCTURE)
}

#[cfg(unix)]
pub fn check_snapshot(path: &Path) -> std::process::ExitCode {
    clowder_offline::check(path, "chat.sqlite", |conn| {
        validate_schema(conn).map_err(|e| match e {
            ChatStoreError::UnsupportedSchema => clowder_offline::VERSION,
            _ => clowder_offline::STRUCTURE,
        })
    })
}

fn validate_schema(conn: &Connection) -> Result<(), ChatStoreError> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    if version != 5 {
        return Err(ChatStoreError::UnsupportedSchema);
    }
    let mut stmt = conn
        .prepare(
            "SELECT type, name FROM sqlite_schema
             WHERE name NOT GLOB 'sqlite_*' ORDER BY name",
        )
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    let objects = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| ChatStoreError::InvalidSchema)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    let expected = [
        ("table", "chat_event_sequence"),
        ("table", "chat_outbound_events"),
        ("table", "chat_requests"),
        ("table", "chat_session_buffers"),
        ("table", "chat_sessions"),
        ("index", "idx_chat_outbound_events_session"),
        ("index", "idx_chat_requests_session"),
    ];
    if objects.len() != expected.len()
        || objects
            .iter()
            .zip(expected)
            .any(|((got_type, got_name), (want_type, want_name))| {
                got_type != want_type || got_name != want_name
            })
    {
        return Err(ChatStoreError::InvalidSchema);
    }
    check_table(
        conn,
        "chat_event_sequence",
        &[
            ("id", "INTEGER", false, 1),
            ("next_daemon_seq", "INTEGER", true, 0),
        ],
    )?;
    check_table(
        conn,
        "chat_outbound_events",
        &[
            ("event_id", "TEXT", false, 1),
            ("session_id", "TEXT", true, 0),
            ("request_id", "TEXT", true, 0),
            ("daemon_seq", "INTEGER", true, 0),
            ("event_json", "TEXT", true, 0),
            ("acked", "INTEGER", true, 0),
            ("created_at", "INTEGER", true, 0),
        ],
    )?;
    check_table(
        conn,
        "chat_session_buffers",
        &[
            ("session_id", "TEXT", false, 1),
            ("truncated", "INTEGER", true, 0),
            ("needs_review", "INTEGER", true, 0),
            ("updated_at", "INTEGER", true, 0),
        ],
    )?;
    check_table(
        conn,
        "chat_sessions",
        &[
            ("clowder_session_id", "TEXT", false, 1),
            ("environment_id", "TEXT", true, 0),
            ("instance_id", "TEXT", true, 0),
            ("native_session_id", "TEXT", true, 0),
            ("directory", "TEXT", true, 0),
            ("provider_id", "TEXT", true, 0),
            ("model_id", "TEXT", true, 0),
            ("variant", "TEXT", true, 0),
            ("created_at", "INTEGER", true, 0),
            ("updated_at", "INTEGER", true, 0),
            ("bot_memory", "TEXT", false, 0),
        ],
    )?;
    check_table(
        conn,
        "chat_requests",
        &[
            ("request_id", "TEXT", false, 1),
            ("clowder_session_id", "TEXT", true, 0),
            ("environment_id", "TEXT", true, 0),
            ("instance_id", "TEXT", true, 0),
            ("native_session_id", "TEXT", false, 0),
            ("inbox_id", "TEXT", false, 0),
            ("directory", "TEXT", true, 0),
            ("provider_id", "TEXT", true, 0),
            ("model_id", "TEXT", true, 0),
            ("variant", "TEXT", true, 0),
            ("text", "TEXT", true, 0),
            ("references_json", "TEXT", true, 0),
            ("status", "TEXT", true, 0),
            ("error", "TEXT", false, 0),
            ("created_at", "INTEGER", true, 0),
            ("updated_at", "INTEGER", true, 0),
            ("bot_memory", "TEXT", false, 0),
        ],
    )?;
    let sessions_sql = actual_table_sql(conn, "chat_sessions")?;
    let requests_sql = actual_table_sql(conn, "chat_requests")?;
    let outbound_sql = actual_table_sql(conn, "chat_outbound_events")?;
    let buffers_sql = actual_table_sql(conn, "chat_session_buffers")?;
    let sequence_sql = actual_table_sql(conn, "chat_event_sequence")?;
    if normalize_sql(&sessions_sql) != normalize_sql(CHAT_SESSIONS_TABLE_SQL)
        || normalize_sql(&requests_sql) != normalize_sql(CHAT_REQUESTS_TABLE_SQL)
        || normalize_sql(&outbound_sql) != normalize_sql(CHAT_OUTBOUND_EVENTS_TABLE_SQL)
        || normalize_sql(&sequence_sql) != normalize_sql(CHAT_EVENT_SEQUENCE_TABLE_SQL)
        || normalize_sql(&buffers_sql) != normalize_sql(CHAT_SESSION_BUFFERS_TABLE_SQL)
    {
        return Err(ChatStoreError::InvalidSchema);
    }
    validate_table_indexes(conn, "chat_sessions", "clowder_session_id", None)?;
    validate_table_indexes(conn, "chat_session_buffers", "session_id", None)?;
    validate_outbound_indexes(conn)?;
    let next_sequence: i64 = conn
        .query_row(
            "SELECT next_daemon_seq FROM chat_event_sequence WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    let max_sequence: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(daemon_seq), 0) FROM chat_outbound_events",
            [],
            |row| row.get(0),
        )
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    if next_sequence <= 0 || next_sequence <= max_sequence {
        return Err(ChatStoreError::InvalidSchema);
    }
    validate_table_indexes(
        conn,
        "chat_requests",
        "request_id",
        Some(("idx_chat_requests_session", "clowder_session_id")),
    )?;
    Ok(())
}

fn memory_json(binding: Option<&BotMemory>) -> Result<Option<String>, ChatStoreError> {
    binding
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| ChatStoreError::QueryFailed)
}

fn read_memory(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<BotMemory>> {
    let Some(raw) = row.get::<_, Option<String>>(index)? else {
        return Ok(None);
    };
    serde_json::from_str::<BotMemory>(&raw)
        .ok()
        .filter(BotMemory::is_valid)
        .map(Some)
        .ok_or(rusqlite::Error::InvalidQuery)
}

fn read_request_row(row: &rusqlite::Row<'_>) -> Result<RequestRow, rusqlite::Error> {
    Ok(RequestRow {
        bot_memory: read_memory(row, 16)?,
        request_id: row.get(0)?,
        clowder_session_id: row.get(1)?,
        environment_id: row.get(2)?,
        instance_id: row.get(3)?,
        _native_session_id: row.get(4)?,
        inbox_id: row.get(5)?,
        directory: row.get(6)?,
        provider_id: row.get(7)?,
        model_id: row.get(8)?,
        variant: row.get(9)?,
        text: row.get(10)?,
        references_json: row.get(11)?,
        status: row.get(12)?,
        error: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

const REQUEST_SELECT: &str = "SELECT request_id, clowder_session_id, environment_id, instance_id,
            native_session_id, inbox_id, directory, provider_id, model_id, variant,
            text, references_json, status, error, created_at, updated_at, bot_memory
     FROM chat_requests";

fn mark_session_buffer_truncated(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    now: i64,
) -> Result<(), ChatStoreError> {
    tx.execute(
        "INSERT INTO chat_session_buffers (session_id, truncated, needs_review, updated_at)
         VALUES (?1, 1, 1, ?2)
         ON CONFLICT(session_id) DO UPDATE SET
             truncated = 1, needs_review = 1, updated_at = excluded.updated_at",
        params![session_id, now],
    )
    .map(|_| ())
    .map_err(|_| ChatStoreError::QueryFailed)
}

fn read_session_row(row: &rusqlite::Row<'_>) -> Result<SessionRow, rusqlite::Error> {
    Ok(SessionRow {
        bot_memory: read_memory(row, 10)?,
        clowder_session_id: row.get(0)?,
        environment_id: row.get(1)?,
        instance_id: row.get(2)?,
        native_session_id: row.get(3)?,
        directory: row.get(4)?,
        provider_id: row.get(5)?,
        model_id: row.get(6)?,
        variant: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

impl ChatStore {
    fn open(state_dir: &Path) -> Result<Self, ChatStoreError> {
        let path = state_dir.join("chat.sqlite");
        reject_wal_sidecars(&path)?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(ChatStoreError::UnsafePath);
                }
                Self::open_existing(&path)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::create_new(&path),
            Err(_) => Err(ChatStoreError::UnsafePath),
        }
    }

    fn open_existing(path: &Path) -> Result<Self, ChatStoreError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata =
                std::fs::symlink_metadata(path).map_err(|_| ChatStoreError::UnsafePath)?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(ChatStoreError::UnsafePath);
            }
            if metadata.permissions().mode() & 0o7777 != 0o600 {
                return Err(ChatStoreError::Permission);
            }
        }
        reject_wal(path)?;
        let uri = format!("{}?mode=ro&immutable=1", encode_sqlite_path(path));
        let readonly = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|_| ChatStoreError::InvalidSchema)?;
        validate_schema(&readonly)?;
        drop(readonly);
        reject_wal(path)?;
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|_| ChatStoreError::QueryFailed)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(|_| ChatStoreError::QueryFailed)?;
        // A pending row left by a previous process has unknown upstream effect;
        // fail it closed instead of creating a duplicate native session.
        conn.execute(
            "UPDATE chat_requests SET status = 'failed', error = 'query_failed', updated_at = ?1
             WHERE status = 'pending'",
            params![Self::now()],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        Ok(Self {
            conn: Mutex::new(conn),
            event_buffer_max_events: DEFAULT_EVENT_BUFFER_MAX_EVENTS,
            event_buffer_max_bytes: DEFAULT_EVENT_BUFFER_MAX_BYTES,
            round_start_high_water_failure: AtomicBool::new(false),
        })
    }

    fn create_new(path: &Path) -> Result<Self, ChatStoreError> {
        reject_wal_sidecars(path)?;
        #[cfg(unix)]
        let options = {
            use std::os::unix::fs::OpenOptionsExt;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true).mode(0o600);
            options
        };
        #[cfg(not(unix))]
        let options = {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            options
        };
        let file = match options.open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                return match std::fs::symlink_metadata(path) {
                    Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                        Self::open_existing(path)
                    }
                    _ => Err(ChatStoreError::UnsafePath),
                };
            }
            Err(_) => return Err(ChatStoreError::InitFailed),
        };
        drop(file);
        if let Err(error) = reject_wal_sidecars(path) {
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).is_err() {
                let _ = std::fs::remove_file(path);
                return Err(ChatStoreError::Permission);
            }
        }
        let result = (|| -> Result<Self, ChatStoreError> {
            let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(|_| ChatStoreError::InitFailed)?;
            conn.busy_timeout(Duration::from_secs(5))
                .map_err(|_| ChatStoreError::InitFailed)?;
            {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| ChatStoreError::InitFailed)?;
                tx.execute_batch(V4_SCHEMA_SQL)
                    .map_err(|_| ChatStoreError::InitFailed)?;
                tx.execute_batch(BOT_MEMORY_SCHEMA)
                    .map_err(|_| ChatStoreError::InitFailed)?;
                validate_schema(&tx)?;
                tx.commit().map_err(|_| ChatStoreError::InitFailed)?;
            }
            Ok(Self {
                conn: Mutex::new(conn),
                event_buffer_max_events: DEFAULT_EVENT_BUFFER_MAX_EVENTS,
                event_buffer_max_bytes: DEFAULT_EVENT_BUFFER_MAX_BYTES,
                round_start_high_water_failure: AtomicBool::new(false),
            })
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0)
    }

    fn find_request(&self, request_id: &str) -> Result<Option<RequestRow>, ChatStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        conn.query_row(
            &format!("{REQUEST_SELECT} WHERE request_id = ?1"),
            params![request_id],
            read_request_row,
        )
        .optional()
        .map_err(|_| ChatStoreError::QueryFailed)
    }

    fn find_session(&self, session_id: &str) -> Result<Option<SessionRow>, ChatStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        conn.query_row(
            "SELECT clowder_session_id, environment_id, instance_id, native_session_id,
                    directory, provider_id, model_id, variant, created_at, updated_at, bot_memory
             FROM chat_sessions WHERE clowder_session_id = ?1",
            params![session_id],
            read_session_row,
        )
        .optional()
        .map_err(|_| ChatStoreError::QueryFailed)
    }

    fn begin_request(&self, request: &RequestRow) -> Result<BeginOutcome, ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        let existing = tx
            .query_row(
                &format!("{REQUEST_SELECT} WHERE request_id = ?1"),
                params![request.request_id],
                read_request_row,
            )
            .optional()
            .map_err(|_| ChatStoreError::QueryFailed)?;
        if let Some(existing) = existing {
            tx.commit().map_err(|_| ChatStoreError::QueryFailed)?;
            return Ok(BeginOutcome::Existing(Box::new(existing)));
        }
        tx.execute(
            "INSERT INTO chat_requests
                (request_id, clowder_session_id, environment_id, instance_id,
                 native_session_id, inbox_id, directory, provider_id, model_id, variant,
                 text, references_json, status, error, created_at, updated_at, bot_memory)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6, ?7, ?8, ?9, ?10, 'pending', NULL, ?11, ?12, ?13)",
            params![
                request.request_id,
                request.clowder_session_id,
                request.environment_id,
                request.instance_id,
                request.directory,
                request.provider_id,
                request.model_id,
                request.variant,
                request.text,
                request.references_json,
                request.created_at,
                request.updated_at,
                memory_json(request.bot_memory.as_ref())?
            ],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)?;
        Ok(BeginOutcome::Created)
    }

    fn finish_failed(&self, request_id: &str, error: &str) -> Result<(), ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.execute(
            "UPDATE chat_requests SET status = 'failed', error = ?1, updated_at = ?2
             WHERE request_id = ?3 AND status = 'pending'",
            params![error, Self::now(), request_id],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)
    }

    /// Deterministically close an already-accepted child request when its
    /// success ACK or first Status frame could not be delivered. Rolls back a
    /// session mapping newly created by the same accepted write so no stale
    /// native mapping survives a PerSession cleanup.
    #[cfg(unix)]
    fn finish_failed_after_accept(
        &self,
        request_id: &str,
        error: &str,
        session: Option<&SessionRow>,
    ) -> Result<bool, ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        let changed = tx
            .execute(
                "UPDATE chat_requests SET status = 'failed', error = ?1, updated_at = ?2
                 WHERE request_id = ?3 AND status = 'accepted'",
                params![error, Self::now(), request_id],
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        if changed == 1
            && let Some(session) = session
        {
            tx.execute(
                "DELETE FROM chat_sessions
                 WHERE clowder_session_id = ?1 AND native_session_id = ?2",
                params![session.clowder_session_id, session.native_session_id],
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        }
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)?;
        Ok(changed == 1)
    }

    fn record_failed_new(&self, request: &RequestRow, error: &str) -> Result<(), ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.execute(
            "INSERT OR IGNORE INTO chat_requests
                (request_id, clowder_session_id, environment_id, instance_id,
                 native_session_id, inbox_id, directory, provider_id, model_id, variant,
                 text, references_json, status, error, created_at, updated_at, bot_memory)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6, ?7, ?8, ?9, ?10, 'failed', ?11, ?12, ?13, ?14)",
            params![
                request.request_id,
                request.clowder_session_id,
                request.environment_id,
                request.instance_id,
                request.directory,
                request.provider_id,
                request.model_id,
                request.variant,
                request.text,
                request.references_json,
                error,
                request.created_at,
                request.updated_at,
                memory_json(request.bot_memory.as_ref())?
            ],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)
    }

    fn finish_accepted(
        &self,
        request_id: &str,
        native_session_id: &str,
        session: Option<&SessionRow>,
    ) -> Result<(), ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        let changed = tx
            .execute(
                "UPDATE chat_requests
                 SET status = 'accepted', error = NULL, native_session_id = ?1, updated_at = ?2
                 WHERE request_id = ?3 AND status = 'pending'",
                params![native_session_id, Self::now(), request_id],
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        if changed != 1 {
            return Err(ChatStoreError::QueryFailed);
        }
        if let Some(session) = session {
            tx.execute(
                "INSERT INTO chat_sessions
                    (clowder_session_id, environment_id, instance_id, native_session_id,
                     directory, provider_id, model_id, variant, created_at, updated_at, bot_memory)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    session.clowder_session_id,
                    session.environment_id,
                    session.instance_id,
                    session.native_session_id,
                    session.directory,
                    session.provider_id,
                    session.model_id,
                    session.variant,
                    session.created_at,
                    session.updated_at,
                    memory_json(session.bot_memory.as_ref())?
                ],
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        }
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)
    }

    fn record_request_inbox(&self, request_id: &str, inbox_id: &str) -> Result<(), ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.execute(
            "UPDATE chat_requests SET inbox_id = ?1, updated_at = ?2
             WHERE request_id = ?3",
            params![inbox_id, Self::now(), request_id],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)
    }

    fn append_event_tx(
        tx: &rusqlite::Transaction<'_>,
        max_events: usize,
        max_bytes: usize,
        session_id: &str,
        request_id: &str,
        event_json: &str,
        now: i64,
    ) -> Result<Option<(i64, String, bool)>, ChatStoreError> {
        tx.execute(
            "INSERT INTO chat_session_buffers (session_id, truncated, needs_review, updated_at)
             VALUES (?1, 0, 0, ?2) ON CONFLICT(session_id) DO NOTHING",
            params![session_id, now],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        if event_json.len() > max_bytes {
            mark_session_buffer_truncated(tx, session_id, now)?;
            return Ok(None);
        }

        let (mut count, mut bytes): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(event_json AS BLOB))), 0)
                 FROM chat_outbound_events",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        let mut evicted_self = false;
        while count >= max_events as i64 || bytes + event_json.len() as i64 > max_bytes as i64 {
            let oldest = tx
                .query_row(
                    "SELECT daemon_seq, session_id, LENGTH(CAST(event_json AS BLOB))
                     FROM chat_outbound_events ORDER BY daemon_seq LIMIT 1",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(|_| ChatStoreError::QueryFailed)?;
            let Some((sequence, evicted_session, evicted_bytes)) = oldest else {
                mark_session_buffer_truncated(tx, session_id, now)?;
                return Ok(None);
            };
            tx.execute(
                "DELETE FROM chat_outbound_events WHERE daemon_seq = ?1",
                [sequence],
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
            mark_session_buffer_truncated(tx, &evicted_session, now)?;
            if evicted_session == session_id {
                evicted_self = true;
            }
            count -= 1;
            bytes -= evicted_bytes;
        }
        let sequence: i64 = tx
            .query_row(
                "SELECT next_daemon_seq FROM chat_event_sequence WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.execute(
            "UPDATE chat_event_sequence SET next_daemon_seq = ?1 WHERE id = 1",
            [sequence.checked_add(1).ok_or(ChatStoreError::QueryFailed)?],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        let event_id = format!("{request_id}:{sequence}");
        tx.execute(
            "INSERT INTO chat_outbound_events
                (event_id, session_id, request_id, daemon_seq, event_json, acked, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
            params![event_id, session_id, request_id, sequence, event_json, now],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        Ok(Some((sequence, event_id, evicted_self)))
    }

    fn append_event_and_deliver(
        &self,
        session_id: &str,
        request_id: &str,
        event_json: &str,
        on_committed: impl FnOnce(i64, &str),
    ) -> Result<bool, ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        let now = Self::now();
        let appended = Self::append_event_tx(
            &tx,
            self.event_buffer_max_events,
            self.event_buffer_max_bytes,
            session_id,
            request_id,
            event_json,
            now,
        )?;
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)?;
        let Some((sequence, event_id, _)) = appended else {
            return Ok(false);
        };
        // Hold `store.conn` while attempting live delivery so sync's final
        // drain observes the exact same lock order (`store.conn -> outbound`)
        // and live events can never overtake sync replay.
        on_committed(sequence, &event_id);
        Ok(true)
    }

    fn session_buffer_flags(&self, session_id: &str) -> Result<(bool, bool), ChatStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let flags = conn
            .query_row(
                "SELECT truncated, needs_review FROM chat_session_buffers WHERE session_id = ?1",
                params![session_id],
                |row| Ok((row.get::<_, i64>(0)? != 0, row.get::<_, i64>(1)? != 0)),
            )
            .optional()
            .map_err(|_| ChatStoreError::QueryFailed)?;
        Ok(flags.unwrap_or((false, false)))
    }

    fn round_start_high_water(&self) -> Result<i64, ChatStoreError> {
        if self
            .round_start_high_water_failure
            .swap(false, Ordering::SeqCst)
        {
            return Err(ChatStoreError::QueryFailed);
        }
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        conn.query_row(
            "SELECT COALESCE(MAX(daemon_seq), 0) FROM chat_outbound_events",
            [],
            |row| row.get(0),
        )
        .map_err(|_| ChatStoreError::QueryFailed)
    }

    fn unacked_events_for_session(
        &self,
        session_id: &str,
        max_daemon_seq: i64,
    ) -> Result<Vec<BufferedEventRow>, ChatStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = conn
            .prepare(
                "SELECT event_id, session_id, request_id, daemon_seq, event_json
                 FROM chat_outbound_events
                 WHERE session_id = ?1 AND acked = 0 AND daemon_seq <= ?2
                 ORDER BY daemon_seq ASC",
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        let rows = stmt
            .query_map(params![session_id, max_daemon_seq], |row| {
                Ok(BufferedEventRow {
                    event_id: row.get(0)?,
                    session_id: row.get(1)?,
                    request_id: row.get(2)?,
                    daemon_seq: row.get(3)?,
                    event_json: row.get(4)?,
                })
            })
            .map_err(|_| ChatStoreError::QueryFailed)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|_| ChatStoreError::QueryFailed)
    }

    /// Replace any partial/truncated unacked rows for `request_id` with
    /// conservative snapshot-confirmed whitelisted events using fresh
    /// monotonic sequence numbers, clearing truncation flags only if the
    /// snapshot itself fits cleanly without eviction.
    fn replace_request_buffered_events(
        &self,
        session_id: &str,
        request_id: &str,
        event_jsons: &[String],
    ) -> Result<Option<Vec<BufferedEventRow>>, ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        let now = Self::now();
        tx.execute(
            "DELETE FROM chat_outbound_events
             WHERE session_id = ?1 AND request_id = ?2 AND acked = 0",
            params![session_id, request_id],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        let mut rows = Vec::with_capacity(event_jsons.len());
        let mut evicted_self = false;
        for event_json in event_jsons {
            let Some((daemon_seq, event_id, evicted)) = Self::append_event_tx(
                &tx,
                self.event_buffer_max_events,
                self.event_buffer_max_bytes,
                session_id,
                request_id,
                event_json,
                now,
            )?
            else {
                return Ok(None);
            };
            evicted_self |= evicted;
            rows.push(BufferedEventRow {
                event_id,
                session_id: session_id.to_owned(),
                request_id: request_id.to_owned(),
                daemon_seq,
                event_json: event_json.clone(),
            });
        }
        if !evicted_self {
            tx.execute(
                "INSERT INTO chat_session_buffers (session_id, truncated, needs_review, updated_at)
                 VALUES (?1, 0, 0, ?2)
                 ON CONFLICT(session_id) DO UPDATE SET
                     truncated = 0, needs_review = 0, updated_at = excluded.updated_at",
                params![session_id, now],
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        }
        if evicted_self {
            return Ok(None);
        }
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)?;
        Ok(Some(rows))
    }

    fn finish_sync_if_drained(
        &self,
        round_start_high_water: i64,
        excluded_event_ids: &HashSet<String>,
        on_drained: impl FnOnce(),
    ) -> Result<Vec<BufferedEventRow>, ChatStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = conn
            .prepare(
                "SELECT event_id, session_id, request_id, daemon_seq, event_json
                 FROM chat_outbound_events
                 WHERE daemon_seq > ?1 AND acked = 0
                 ORDER BY daemon_seq ASC",
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        let mut rows = stmt
            .query_map(params![round_start_high_water], |row| {
                Ok(BufferedEventRow {
                    event_id: row.get(0)?,
                    session_id: row.get(1)?,
                    request_id: row.get(2)?,
                    daemon_seq: row.get(3)?,
                    event_json: row.get(4)?,
                })
            })
            .map_err(|_| ChatStoreError::QueryFailed)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ChatStoreError::QueryFailed)?;
        drop(stmt);
        rows.retain(|row| !excluded_event_ids.contains(&row.event_id));
        if rows.is_empty() {
            on_drained();
        }
        Ok(rows)
    }

    fn mark_event_truncated(&self, session_id: &str) -> Result<(), ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        mark_session_buffer_truncated(&tx, session_id, Self::now())?;
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)
    }

    fn acknowledge_event(
        &self,
        session_id: &str,
        event_id: Option<&str>,
        daemon_seq: i64,
    ) -> Result<(), ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        // ACKs are exact confirmations. A numeric ACK without an event_id is
        // retained for protocol-v1 compatibility but still targets one row.
        let changed = if let Some(event_id) = event_id {
            tx.execute(
                "UPDATE chat_outbound_events SET acked = 1
                 WHERE session_id = ?1 AND event_id = ?2 AND daemon_seq = ?3 AND acked = 0",
                params![session_id, event_id, daemon_seq],
            )
        } else {
            tx.execute(
                "UPDATE chat_outbound_events SET acked = 1
                 WHERE session_id = ?1 AND daemon_seq = ?2 AND acked = 0",
                params![session_id, daemon_seq],
            )
        }
        .map_err(|_| ChatStoreError::QueryFailed)?;
        if changed == 0 {
            tx.commit().map_err(|_| ChatStoreError::QueryFailed)?;
            return Ok(());
        }
        tx.execute(
            "DELETE FROM chat_outbound_events
             WHERE session_id = ?1 AND daemon_seq = ?2 AND acked = 1",
            params![session_id, daemon_seq],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)
    }
}

/// Optional per-turn execution parameters projected through `ChatService` into
/// `AgentAdapter::create_session` / `adopt_session` / `open_turn` without
/// altering the existing `ChatSubmit` protocol frame or local `chat.sqlite` schema.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatTurnOptions {
    pub effort: Option<String>,
    pub config_options: Vec<ConfigOptionOverride>,
    pub mcp_injection: Option<McpInjection>,
}

/// Child-only submit input for the delegation execution seam. It deliberately
/// does not carry a reply channel and never enters ordinary `chat_ack` /
/// `chat_event` paths.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(unix)]
pub struct ChildChatSubmit {
    pub child_request_id: String,
    pub child_session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub directory: String,
    pub expected_system_account: String,
    pub allow_create_session: bool,
    pub provider_id: String,
    pub model_id: String,
    pub variant: String,
    pub task_text: String,
}

/// Ownership recorded during admission under the ChatService session lock.
#[derive(Default)]
#[cfg(unix)]
pub(crate) struct DelegationChildPreparation {
    pub pending: bool,
    session_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    owned_adapter: Option<DelegationChildAdapter>,
}

#[cfg(unix)]
struct DelegationChildAdapter {
    adapter: std::sync::Arc<dyn AgentAdapter>,
    cache_key: Option<String>,
    new_codex_directory: Option<PathBuf>,
}

/// Persisted child session row returned by `begin_delegation_child` only when
/// a brand-new native mapping was created. `finish_delegation_child_accepted`
/// inserts this row atomically with the accepted request update.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(unix)]
pub struct DelegationChildSession {
    pub clowder_session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub native_session_id: String,
    pub directory: String,
    pub provider_id: String,
    pub model_id: String,
    pub variant: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Result of the pre-ACK child write phase. `native_session_id` stays only in
/// the local store/adapter seam and never crosses public delegation frames.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(unix)]
pub struct DelegationChildWrite {
    pub native_session_id: String,
    pub session_row: Option<DelegationChildSession>,
}

/// Validated local target projection returned by the child preflight check.
#[derive(Debug, Clone)]
#[cfg(unix)]
pub struct DelegationChildTarget {
    pub def: InstanceDef,
    pub canonical_directory: PathBuf,
    pub model: ModelSelection,
}

/// Input for one delegation child turn. The cancellation receiver lets a WSS
/// disconnect stop the turn and release adapter resources without emitting a
/// terminal event on the dead connection.
#[derive(Debug, Clone)]
#[cfg(unix)]
pub struct DelegationChildTurn {
    pub child_request_id: String,
    pub child_session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub directory: String,
    pub provider_id: String,
    pub model_id: String,
    pub variant: String,
    pub task_text: String,
    pub native_session_id: String,
    pub cancel: tokio::sync::watch::Receiver<bool>,
}

/// Redacted failure classes of the child-only ChatService seam. Callers map
/// these onto the frozen delegation error whitelist; raw adapter details never
/// cross this boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(unix)]
pub(crate) enum DelegationSyncMapping {
    Proven {
        child_confirmed: bool,
        supports_delegation: bool,
    },
    Missing,
    BindingChanged,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(unix)]
pub enum ChatError {
    InvalidRequest,
    EnvironmentMismatch,
    ExecutionAccountMismatch,
    TargetUnavailable,
    CapabilityUnsupported,
    RequestKeyConflict,
    SessionMappingMissing,
    QueryFailed,
    LimitExceeded,
    Cancelled,
}

/// Boxed callback result used by the child turn event sink so the delegation
/// service can bound and enqueue events asynchronously without touching the
/// ordinary chat outbound channel.
#[cfg(unix)]
pub type DelegationEventCallback =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ChatError>> + Send>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ActiveRequestKey {
    session_id: String,
    request_id: String,
}

#[derive(Clone)]
struct ActiveTurnHandle {
    adapter: std::sync::Arc<dyn AgentAdapter>,
    turn_handle: NativeTurnHandle,
}

/// `None` = adapter launch/turn opening still in progress,
/// `Some(None)` = resolution/open failed,
/// `Some(Some(handle))` = ready to receive interrupt calls with the opaque handle.
type AdapterResolution = Option<Option<ActiveTurnHandle>>;

struct AdapterStartup {
    result: Result<(std::sync::Arc<dyn AgentAdapter>, bool), AdapterError>,
    ready: tokio::sync::watch::Sender<AdapterResolution>,
}

#[cfg(unix)]
const DELEGATION_INTERRUPT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptAttemptOutcome {
    /// Claimer exited before invoking `adapter.interrupt` (e.g. pre-call cancel
    /// or capability check). No upstream call occurred and the gate reverted.
    #[cfg(any(unix, test))]
    RevertedBeforeCall,
    /// `adapter.interrupt` completed with `Ok(true)`.
    Forwarded,
    /// `adapter.interrupt` completed explicitly with `Ok(false)`.
    NotActive,
    /// `adapter.interrupt` completed with `Err(err)`, mapped to its `StopOutcome`.
    Failed(StopOutcome),
    /// `adapter.interrupt` was invoked, but timed out in the bounded grace
    /// window or its caller was dropped/aborted before observing a response.
    OutcomeUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleInterruptState {
    /// No `adapter.interrupt` call has been initiated yet for this turn.
    NotStarted,
    /// An `adapter.interrupt` call completed with `Ok(true)`.
    Forwarded,
    /// A prior `adapter.interrupt` call completed explicitly with `Ok(false)`.
    CompletedNotActive,
    /// A prior `adapter.interrupt` call completed with `Err(err)`.
    /// Ordinary non-delegation chat permits a new explicit `chat_stop` retry
    /// after completion; delegation turns conservatively treat `Err` as
    /// non-retryable because upstream side effects may already have occurred.
    CompletedFailed(StopOutcome),
    /// An `adapter.interrupt` call was initiated (so upstream side effects may
    /// have occurred) and did not return within its bounded grace window or
    /// its caller was dropped before observing a response. Outcome is unknown:
    /// never fabricate `Accepted`/`Cancelling`, and never call
    /// `adapter.interrupt` again.
    OutcomeUnknown,
}

enum TurnInterruptGateState {
    Idle(IdleInterruptState),
    InFlight {
        outcome_tx: tokio::sync::watch::Sender<Option<InterruptAttemptOutcome>>,
    },
}

struct TurnInterruptGateInner {
    state: TurnInterruptGateState,
    attempt_epoch: u64,
    epoch_outcome_tx: tokio::sync::watch::Sender<Option<InterruptAttemptOutcome>>,
    is_delegation: bool,
    external_closed: bool,
}

struct TurnInterruptGate {
    inner: std::sync::Mutex<TurnInterruptGateInner>,
}

struct ExternalStopTicket {
    /// Attempt epoch captured when `handle_stop` entered, before awaiting
    /// adapter readiness. Only requests captured at the current epoch after a
    /// prior failure completed may initiate a new ordinary-chat retry.
    epoch: u64,
    /// Watch subscribed to the completed outcome of `epoch`. Populated only
    /// when a real `adapter.interrupt` attempt finishes (never on
    /// `revert_before_call`).
    epoch_outcome_rx: tokio::sync::watch::Receiver<Option<InterruptAttemptOutcome>>,
}

#[derive(Clone, Copy)]
enum InterruptClaimKind<'a> {
    ExternalStop(&'a ExternalStopTicket),
    #[cfg(any(unix, test))]
    DelegationCancel,
    #[cfg(unix)]
    DelegationCleanup,
}

struct InFlightInterruptGuard<'a> {
    gate: &'a TurnInterruptGate,
    #[cfg(any(unix, test))]
    previous: IdleInterruptState,
    outcome_tx: tokio::sync::watch::Sender<Option<InterruptAttemptOutcome>>,
    finished: bool,
}

enum InterruptClaim<'a> {
    Acquired(InFlightInterruptGuard<'a>),
    InFlight(tokio::sync::watch::Receiver<Option<InterruptAttemptOutcome>>),
    /// The external stop ticket's captured attempt epoch already completed
    /// before this request reached `try_claim` (e.g. while waiting on adapter
    /// readiness). Consume that exact attempt's outcome without retrying.
    Completed(InterruptAttemptOutcome),
    Already(IdleInterruptState),
}

impl TurnInterruptGate {
    fn new(is_delegation: bool) -> Self {
        let (epoch_outcome_tx, _) = tokio::sync::watch::channel(None);
        Self {
            inner: std::sync::Mutex::new(TurnInterruptGateInner {
                state: TurnInterruptGateState::Idle(IdleInterruptState::NotStarted),
                attempt_epoch: 0,
                epoch_outcome_tx,
                is_delegation,
                external_closed: false,
            }),
        }
    }

    /// Bind an incoming `handle_stop` request to the current attempt epoch
    /// before awaiting adapter readiness. Concurrent readiness waiters share
    /// the outcome of that epoch instead of being mistaken for a new explicit
    /// retry if the first attempt completes immediately.
    fn capture_external_stop_ticket(&self) -> ExternalStopTicket {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        ExternalStopTicket {
            epoch: inner.attempt_epoch,
            epoch_outcome_rx: inner.epoch_outcome_tx.subscribe(),
        }
    }

    /// Seal the gate against any new external stop/cancel initiation once
    /// cleanup or active-request teardown begins. Already-in-flight attempts
    /// still deliver their real outcome to waiters without re-calling
    /// `adapter.interrupt`.
    fn close_external(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.external_closed = true;
    }

    fn try_claim(&self, kind: InterruptClaimKind<'_>) -> InterruptClaim<'_> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let ticket = match kind {
            InterruptClaimKind::ExternalStop(ticket) => Some(ticket),
            #[cfg(any(unix, test))]
            _ => None,
        };
        if let Some(ticket) = ticket
            && ticket.epoch < inner.attempt_epoch
        {
            let outcome = ticket
                .epoch_outcome_rx
                .borrow()
                .unwrap_or(InterruptAttemptOutcome::OutcomeUnknown);
            return InterruptClaim::Completed(outcome);
        }
        let previous = match &inner.state {
            TurnInterruptGateState::InFlight { outcome_tx } => {
                return InterruptClaim::InFlight(outcome_tx.subscribe());
            }
            TurnInterruptGateState::Idle(idle) => *idle,
        };
        let can_acquire = match previous {
            IdleInterruptState::NotStarted => match kind {
                #[cfg(unix)]
                InterruptClaimKind::DelegationCleanup => true,
                _ => !inner.external_closed,
            },
            IdleInterruptState::CompletedNotActive | IdleInterruptState::CompletedFailed(_) => {
                matches!(kind, InterruptClaimKind::ExternalStop(_))
                    && !inner.is_delegation
                    && !inner.external_closed
            }
            IdleInterruptState::Forwarded | IdleInterruptState::OutcomeUnknown => false,
        };
        if !can_acquire {
            return InterruptClaim::Already(previous);
        }
        let (outcome_tx, _) = tokio::sync::watch::channel(None);
        inner.state = TurnInterruptGateState::InFlight {
            outcome_tx: outcome_tx.clone(),
        };
        InterruptClaim::Acquired(InFlightInterruptGuard {
            gate: self,
            #[cfg(any(unix, test))]
            previous,
            outcome_tx,
            finished: false,
        })
    }

    fn complete_attempt(
        &self,
        outcome_tx: &tokio::sync::watch::Sender<Option<InterruptAttemptOutcome>>,
        next_idle: IdleInterruptState,
        outcome: InterruptAttemptOutcome,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.state = TurnInterruptGateState::Idle(next_idle);
        let _ = outcome_tx.send_replace(Some(outcome));
        let _ = inner.epoch_outcome_tx.send_replace(Some(outcome));
        inner.attempt_epoch += 1;
        let (next_epoch_tx, _) = tokio::sync::watch::channel(None);
        inner.epoch_outcome_tx = next_epoch_tx;
    }

    #[cfg(any(unix, test))]
    fn revert_attempt(
        &self,
        outcome_tx: &tokio::sync::watch::Sender<Option<InterruptAttemptOutcome>>,
        previous: IdleInterruptState,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.state = TurnInterruptGateState::Idle(previous);
        let _ = outcome_tx.send_replace(Some(InterruptAttemptOutcome::RevertedBeforeCall));
    }
}

impl InFlightInterruptGuard<'_> {
    fn finish_forwarded(mut self) {
        self.finished = true;
        self.gate.complete_attempt(
            &self.outcome_tx,
            IdleInterruptState::Forwarded,
            InterruptAttemptOutcome::Forwarded,
        );
    }

    fn finish_not_active(mut self) {
        self.finished = true;
        self.gate.complete_attempt(
            &self.outcome_tx,
            IdleInterruptState::CompletedNotActive,
            InterruptAttemptOutcome::NotActive,
        );
    }

    fn finish_failed(mut self, stop_outcome: StopOutcome) {
        self.finished = true;
        self.gate.complete_attempt(
            &self.outcome_tx,
            IdleInterruptState::CompletedFailed(stop_outcome),
            InterruptAttemptOutcome::Failed(stop_outcome),
        );
    }

    #[cfg(unix)]
    fn finish_unknown(mut self) {
        self.finished = true;
        self.gate.complete_attempt(
            &self.outcome_tx,
            IdleInterruptState::OutcomeUnknown,
            InterruptAttemptOutcome::OutcomeUnknown,
        );
    }

    /// Restore the pre-claim state only when exiting before invoking
    /// `adapter.interrupt` (no upstream side effect could have occurred).
    #[cfg(any(unix, test))]
    fn revert_before_call(mut self) {
        self.finished = true;
        self.gate.revert_attempt(&self.outcome_tx, self.previous);
    }
}

impl Drop for InFlightInterruptGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.gate.complete_attempt(
                &self.outcome_tx,
                IdleInterruptState::OutcomeUnknown,
                InterruptAttemptOutcome::OutcomeUnknown,
            );
        }
    }
}

#[derive(Clone)]
struct ActiveRequest {
    environment_id: String,
    instance_id: String,
    native_session_id: String,
    adapter: tokio::sync::watch::Receiver<AdapterResolution>,
    adapter_tx: tokio::sync::watch::Sender<AdapterResolution>,
    /// Tracks the single-flight interrupt lifecycle for this turn so repeated
    /// stop/cancel frames stay idempotent and disconnect cleanup never fires a
    /// duplicate `adapter.interrupt` after one has already started.
    interrupt_gate: std::sync::Arc<TurnInterruptGate>,
    #[cfg(unix)]
    cancel_requested: std::sync::Arc<AtomicBool>,
}

pub(crate) struct ActiveRequestCleanupGuard {
    active_requests: std::sync::Arc<std::sync::Mutex<HashMap<ActiveRequestKey, ActiveRequest>>>,
    key: ActiveRequestKey,
    ready_tx: tokio::sync::watch::Sender<AdapterResolution>,
    armed: bool,
}

impl ActiveRequestCleanupGuard {
    fn new(
        active_requests: std::sync::Arc<std::sync::Mutex<HashMap<ActiveRequestKey, ActiveRequest>>>,
        key: ActiveRequestKey,
        ready_tx: tokio::sync::watch::Sender<AdapterResolution>,
    ) -> Self {
        Self {
            active_requests,
            key,
            ready_tx,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveRequestCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            self.ready_tx.send_if_modified(|value| {
                if value.is_none() {
                    *value = Some(None);
                    true
                } else {
                    false
                }
            });
            if let Some(removed) = self
                .active_requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.key)
            {
                removed.interrupt_gate.close_external();
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PendingInteractionKey {
    session_id: String,
    request_id: String,
    kind: InteractionKind,
    item_id: String,
}

#[derive(Clone)]
enum PendingInteractionData {
    Permission(PermissionRequest),
    Form(FormInfo),
}

#[derive(Clone)]
struct PendingInteraction {
    interaction_id: String,
    native_session_id: String,
    adapter: std::sync::Arc<dyn AgentAdapter>,
    data: PendingInteractionData,
    claimed: bool,
    delegation_cancel: Option<tokio::sync::watch::Receiver<bool>>,
}

#[derive(Clone)]
enum OutboundSender {
    Unbounded(mpsc::UnboundedSender<Message>),
    Bounded(mpsc::Sender<Message>),
}

impl OutboundSender {
    fn try_send(&self, message: Message) -> bool {
        match self {
            Self::Unbounded(sender) => sender.send(message).is_ok(),
            Self::Bounded(sender) => sender.try_send(message).is_ok(),
        }
    }

    async fn send(&self, message: Message) -> bool {
        match self {
            Self::Unbounded(sender) => sender.send(message).is_ok(),
            Self::Bounded(sender) => sender.send(message).await.is_ok(),
        }
    }
}

struct OutboundChannel {
    generation: u64,
    server_generation: Option<u64>,
    replies: Option<OutboundSender>,
    managed: bool,
    syncing: bool,
    live_gap: bool,
    max_enqueued_seq: i64,
    sync_round_id: Option<String>,
    sync_chunk_count: u32,
    sync_next_chunk: u32,
    sync_statuses: Vec<ChatSyncSessionStatus>,
    sync_max_sent_seq: i64,
    sync_start_high_water_seq: Option<i64>,
    sync_sent_event_ids: HashSet<String>,
}

enum PersistDelivery {
    Accepted,
    WireRejected,
    StoreStopped,
}

pub struct ChatService {
    environment_id: String,
    paired_system_account: String,
    actual_account: Option<String>,
    account_error: Option<&'static str>,
    definitions: Vec<InstanceDef>,
    adapter_registry: std::sync::Arc<AdapterRegistry>,
    instance_capabilities: InstanceCapabilitiesCache,
    store: ChatStore,
    #[cfg(windows)]
    _directory: crate::targets::ChatDirectory,
    // Verified child mappings remain available across adapter relaunches.
    pub(crate) delegation_receipts: crate::delegation::Receipts,
    delegation_sessions: Mutex<HashMap<String, String>>,
    outbound: Mutex<OutboundChannel>,
    sync_lock: tokio::sync::Mutex<()>,
    adapters: tokio::sync::Mutex<HashMap<String, std::sync::Arc<dyn AgentAdapter>>>,
    adapter_launch_locks:
        tokio::sync::Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    session_locks: tokio::sync::Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    native_turn_locks: tokio::sync::Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    active_requests: std::sync::Arc<std::sync::Mutex<HashMap<ActiveRequestKey, ActiveRequest>>>,
    delegation_rollbacks: Mutex<Vec<tokio::task::AbortHandle>>,
    turn_tasks: Mutex<HashMap<ActiveRequestKey, tokio::task::AbortHandle>>,
    request_tasks: Mutex<HashMap<u64, tokio::task::AbortHandle>>,
    next_request_task: AtomicU64,
    shutting_down: AtomicBool,
    pending_interactions: tokio::sync::Mutex<HashMap<PendingInteractionKey, PendingInteraction>>,
    interaction_locks: tokio::sync::Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    turn_timeout: Duration,
    pending_wait: Duration,
    #[cfg(unix)]
    reference_engine: ReferenceVerificationEngine,
    reference_verify_budget: Duration,
}

impl ChatService {
    pub fn new(
        environment_id: impl Into<String>,
        paired_system_account: impl Into<String>,
        definitions: Vec<InstanceDef>,
        state_dir: &Path,
    ) -> Result<Self, ChatStoreError> {
        #[cfg(windows)]
        let directory = crate::targets::WindowsState::open(
            state_dir.to_str().ok_or(ChatStoreError::UnsafePath)?,
        )
        .ok()
        .and_then(|state| state.chat_directory())
        .ok_or(ChatStoreError::Permission)?;
        #[cfg(windows)]
        let state_dir = directory.path.as_path();
        let paired = paired_system_account.into();
        let (actual_account, account_error) = match current_system_account() {
            Ok(actual) if actual == paired => (Some(actual), None),
            Ok(_) => (None, Some("execution_account_mismatch")),
            Err(_) => (None, Some("execution_account_unavailable")),
        };
        Ok(Self {
            environment_id: environment_id.into(),
            paired_system_account: paired,
            actual_account,
            account_error,
            #[cfg(unix)]
            reference_engine: ReferenceVerificationEngine::new(definitions.clone()),
            definitions,
            adapter_registry: std::sync::Arc::new(AdapterRegistry::with_builtin_tools()),
            instance_capabilities: CapabilitiesCache::new(),
            delegation_receipts: Default::default(),
            delegation_sessions: Mutex::new(HashMap::new()),
            store: ChatStore::open(state_dir)?,
            #[cfg(windows)]
            _directory: directory,
            outbound: Mutex::new(OutboundChannel {
                generation: 0,
                server_generation: None,
                replies: None,
                managed: false,
                syncing: false,
                live_gap: false,
                max_enqueued_seq: 0,
                sync_round_id: None,
                sync_chunk_count: 0,
                sync_next_chunk: 0,
                sync_statuses: Vec::new(),
                sync_max_sent_seq: 0,
                sync_start_high_water_seq: None,
                sync_sent_event_ids: HashSet::new(),
            }),
            sync_lock: tokio::sync::Mutex::new(()),
            adapters: tokio::sync::Mutex::new(HashMap::new()),
            adapter_launch_locks: tokio::sync::Mutex::new(HashMap::new()),
            session_locks: tokio::sync::Mutex::new(HashMap::new()),
            native_turn_locks: tokio::sync::Mutex::new(HashMap::new()),
            active_requests: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            delegation_rollbacks: Mutex::new(Vec::new()),
            turn_tasks: Mutex::new(HashMap::new()),
            request_tasks: Mutex::new(HashMap::new()),
            next_request_task: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
            pending_interactions: tokio::sync::Mutex::new(HashMap::new()),
            interaction_locks: tokio::sync::Mutex::new(HashMap::new()),
            turn_timeout: DEFAULT_TURN_TIMEOUT,
            pending_wait: DEFAULT_PENDING_WAIT,
            reference_verify_budget: Duration::from_secs(20),
        })
    }

    /// Inject a custom `AdapterRegistry` so tests or future tool modules can
    /// replace or register `AdapterFactory` implementations without modifying
    /// `ChatService`.
    pub fn with_adapter_registry(mut self, registry: std::sync::Arc<AdapterRegistry>) -> Self {
        self.adapter_registry = registry;
        self
    }

    /// Shared `AdapterRegistry` used by `ChatService` and connection-scoped
    /// `TargetRegistry` instances.
    pub fn adapter_registry(&self) -> std::sync::Arc<AdapterRegistry> {
        std::sync::Arc::clone(&self.adapter_registry)
    }

    /// Shared generation-scoped cache of per-instance and per-session
    /// capabilities populated by normal target probing (`TargetRegistry::check_directory`).
    pub fn capabilities_cache(&self) -> InstanceCapabilitiesCache {
        self.instance_capabilities.clone()
    }

    /// The ticket trial never registers an ordinary executable instance.
    #[cfg(target_os = "linux")]
    pub(crate) fn implementation_thread(
        &self,
        submit: &ChatSubmit,
        generation: u64,
    ) -> Option<String> {
        self.validate_identity(submit).ok()?;
        self.validate_binding_fields(submit).ok()?;
        let row = self.store.find_session(&submit.session_id).ok()??;
        (self.current_server_generation() == Some(generation)
            && !submit.allow_create_session
            && row.bot_memory.is_none()
            && row.environment_id == submit.environment_id
            && row.instance_id == submit.instance_id
            && row.directory == submit.directory
            && row.provider_id == submit.provider_id
            && row.model_id == submit.model_id
            && row.variant == submit.variant)
            .then_some(row.native_session_id)
    }

    /// Neither the proposed root nor the dedicated instance may reuse ordinary chat state.
    #[cfg(target_os = "linux")]
    pub(crate) fn development_available(&self, session: &str, instance: &str) -> bool {
        let conn = self.store.conn.lock().unwrap_or_else(|p| p.into_inner());
        conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM chat_sessions WHERE clowder_session_id=?
             OR (environment_id=? AND instance_id=?))",
            params![session, self.environment_id, instance],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
    }

    /// Read-only projection of a persisted session's workspace binding for
    /// `FileService`. Intentionally excludes `native_session_id` and never
    /// touches or starts any Agent adapter.
    pub fn session_file_binding(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionFileBinding>, ChatStoreError> {
        Ok(self
            .store
            .find_session(session_id)?
            .map(|row| SessionFileBinding {
                clowder_session_id: row.clowder_session_id,
                environment_id: row.environment_id,
                instance_id: row.instance_id,
                directory: row.directory,
            }))
    }

    /// Record probed capabilities for an instance in the active connection
    /// generation (sanitized to protocol whitelist).
    pub fn set_instance_capabilities(
        &self,
        instance_id: impl Into<String>,
        interactions: Vec<String>,
        supports_interrupt: bool,
    ) {
        // This compatibility API only carries the historical interaction and
        // interrupt bits. Permission reject messages are a separate capability
        // and remain disabled unless the typed API confirms them explicitly.
        self.instance_capabilities.set_instance_current(
            instance_id,
            AdapterCapabilities {
                interactions,
                supports_interrupt,
                ..AdapterCapabilities::default()
            },
        );
    }

    /// Record the full typed capability matrix for an instance in the active
    /// connection generation.
    pub fn set_instance_adapter_capabilities(
        &self,
        instance_id: impl Into<String>,
        capabilities: AdapterCapabilities,
    ) {
        self.instance_capabilities
            .set_instance_current(instance_id, capabilities);
    }

    /// Record session-scoped capabilities in the active connection generation.
    pub fn set_session_adapter_capabilities(
        &self,
        instance_id: impl Into<String>,
        session_id: impl Into<String>,
        capabilities: AdapterCapabilities,
    ) {
        let generation = self.instance_capabilities.current_generation();
        self.instance_capabilities
            .set_session(generation, instance_id, session_id, capabilities);
    }

    /// Resolve effective capabilities for `(instance_id, session_id)` in the
    /// active connection generation; returns fail-closed defaults when
    /// unprobed, cleared, or invalid.
    pub fn effective_capabilities(
        &self,
        instance_id: &str,
        session_id: Option<&str>,
    ) -> AdapterCapabilities {
        match session_id {
            Some(session_id) => self
                .instance_capabilities
                .effective_for_session_current(instance_id, session_id),
            None => self
                .instance_capabilities
                .get_instance_current(instance_id)
                .unwrap_or_else(AdapterCapabilities::fail_closed),
        }
    }

    /// Clear cached capabilities for an instance (and its sessions) so
    /// acknowledgements and reconnect sync fail closed until the next
    /// successful target probe.
    pub fn clear_instance_capabilities(&self, instance_id: &str) {
        self.instance_capabilities
            .clear_instance_current(instance_id);
    }
}

#[cfg(unix)]
impl ChatService {
    pub(crate) fn delegation_environment_id(&self) -> &str {
        &self.environment_id
    }

    pub(crate) fn delegation_paired_system_account(&self) -> &str {
        &self.paired_system_account
    }

    pub(crate) fn delegation_account_status(&self) -> Result<&str, ChatError> {
        if self.account_error.is_some() {
            return Err(ChatError::ExecutionAccountMismatch);
        }
        let Some(actual) = self.actual_account.as_deref() else {
            return Err(ChatError::ExecutionAccountMismatch);
        };
        if self.paired_system_account != actual {
            return Err(ChatError::ExecutionAccountMismatch);
        }
        Ok(actual)
    }

    pub(crate) fn delegation_has_request(&self, request_id: &str) -> Result<bool, ChatError> {
        self.store
            .find_request(request_id)
            .map(|row| row.is_some())
            .map_err(|_| ChatError::QueryFailed)
    }

    /// Read-only, proof-bounded delegation mapping fact for conservative sync
    /// `done(needs_verification)` reports. Never trusts the Server cursor's
    /// `child_confirmed` flag and never creates/updates any local state.
    pub(crate) fn delegation_sync_mapping(
        &self,
        child_request_id: &str,
        child_session_id: &str,
    ) -> DelegationSyncMapping {
        if self.delegation_account_status().is_err() {
            return DelegationSyncMapping::Unavailable;
        }
        let request = match self.store.find_request(child_request_id) {
            Ok(Some(request)) => request,
            Ok(None) => return DelegationSyncMapping::Missing,
            Err(_) => return DelegationSyncMapping::Unavailable,
        };
        if request.clowder_session_id != child_session_id
            || request.environment_id != self.environment_id
        {
            return DelegationSyncMapping::BindingChanged;
        }
        let session = match self.store.find_session(child_session_id) {
            Ok(Some(session)) => session,
            Ok(None) => return DelegationSyncMapping::Missing,
            Err(_) => return DelegationSyncMapping::Unavailable,
        };
        if session.clowder_session_id != child_session_id
            || session.environment_id != request.environment_id
            || session.instance_id != request.instance_id
            || session.directory != request.directory
            || session.provider_id != request.provider_id
            || session.model_id != request.model_id
            || session.variant != request.variant
        {
            return DelegationSyncMapping::BindingChanged;
        }
        let child_confirmed = request.status == "accepted";
        let supports_delegation = child_confirmed
            && self
                .instance_capabilities
                .effective_for_session_current(&request.instance_id, child_session_id)
                .supports_delegation;
        DelegationSyncMapping::Proven {
            child_confirmed,
            supports_delegation,
        }
    }

    /// No-side-effect validation of a child submit before any pending request
    /// row, session creation/adoption or adapter launch happens.
    pub async fn delegation_preflight(
        &self,
        submit: &ChildChatSubmit,
    ) -> Result<DelegationChildTarget, ChatError> {
        if submit.environment_id != self.environment_id {
            return Err(ChatError::EnvironmentMismatch);
        }
        let actual = self.delegation_account_status()?;
        if submit.expected_system_account != self.paired_system_account {
            return Err(ChatError::ExecutionAccountMismatch);
        }
        if !valid_request_id(&submit.child_request_id)
            || !valid_opaque(&submit.child_session_id, MAX_ID_CHARS)
            || !valid_directory(&submit.directory)
            || !valid_model_label(&submit.provider_id, 256)
            || !valid_model_label(&submit.model_id, 256)
            || (!submit.variant.is_empty() && !valid_model_label(&submit.variant, 128))
            || submit.task_text.trim().is_empty()
            || submit.task_text.len() > clowder_protocol::MAX_DELEGATION_TASK_TEXT_BYTES
            || submit.task_text.contains('\0')
        {
            return Err(ChatError::InvalidRequest);
        }
        let Some(def) = self
            .definitions
            .iter()
            .find(|item| item.id == submit.instance_id)
            .cloned()
        else {
            return Err(ChatError::TargetUnavailable);
        };
        if def
            .system_account
            .as_deref()
            .is_some_and(|account| account != actual)
        {
            return Err(ChatError::ExecutionAccountMismatch);
        }
        // Only OpenCode verifies a delegation's empty catalog variant against
        // its live model before translating it to the native default.
        if submit.variant.is_empty() && def.tool != crate::opencode::TOOL_OPENCODE {
            return Err(ChatError::InvalidRequest);
        }
        let Some(factory) = self.adapter_registry.get(&def.tool) else {
            return Err(ChatError::TargetUnavailable);
        };
        if !factory.is_available(&def) {
            return Err(ChatError::TargetUnavailable);
        }
        let model = ModelSelection::new(
            submit.provider_id.clone(),
            submit.model_id.clone(),
            submit.variant.clone(),
        );
        let canonical = match factory.validate_directory(&def, Path::new(&submit.directory)) {
            Ok(path) => path,
            Err(AdapterError::InvalidDirectory(_)) => return Err(ChatError::InvalidRequest),
            Err(_) => return Err(ChatError::QueryFailed),
        };
        if canonical.to_str() != Some(submit.directory.as_str()) {
            return Err(ChatError::InvalidRequest);
        }
        let stored_session = self
            .store
            .find_session(&submit.child_session_id)
            .map_err(|_| ChatError::QueryFailed)?;
        match stored_session {
            Some(session) => {
                let binding_matches = session.bot_memory.is_none()
                    && session.environment_id == submit.environment_id
                    && session.instance_id == submit.instance_id
                    && session.directory == submit.directory
                    && session.provider_id == submit.provider_id
                    && session.model_id == submit.model_id
                    && session.variant == submit.variant;
                if !binding_matches {
                    return Err(ChatError::SessionMappingMissing);
                }
            }
            None if !submit.allow_create_session => {
                return Err(ChatError::SessionMappingMissing);
            }
            None => {}
        }
        let effective = self
            .instance_capabilities
            .effective_for_session_current(&submit.instance_id, &submit.child_session_id);
        if !effective.supports_delegation {
            return Err(ChatError::CapabilityUnsupported);
        }
        Ok(DelegationChildTarget {
            def,
            canonical_directory: canonical,
            model,
        })
    }

    fn map_delegation_adapter_error(error: &AdapterError) -> ChatError {
        match error {
            AdapterError::InvalidDirectory(_) => ChatError::InvalidRequest,
            AdapterError::SessionNotOwned(_) => ChatError::RequestKeyConflict,
            AdapterError::Unsupported(_)
            | AdapterError::InvalidModelSelection { .. }
            | AdapterError::ModelUnavailable { .. } => ChatError::CapabilityUnsupported,
            AdapterError::NotInstalled => ChatError::TargetUnavailable,
            _ => ChatError::QueryFailed,
        }
    }

    fn revalidate_delegation_directory(
        &self,
        def: &InstanceDef,
        directory: &str,
        expected: &Path,
    ) -> Result<(), ChatError> {
        let Some(factory) = self.adapter_registry.get(&def.tool) else {
            return Err(ChatError::TargetUnavailable);
        };
        match factory.validate_directory(def, Path::new(directory)) {
            Ok(canonical) if canonical == expected && canonical.to_str() == Some(directory) => {
                Ok(())
            }
            Ok(_) | Err(AdapterError::InvalidDirectory(_)) => Err(ChatError::InvalidRequest),
            Err(_) => Err(ChatError::QueryFailed),
        }
    }

    /// Insert the pending request and prepare its native session under the
    /// session lock. Admission keeps that lock through ACK and initial Status
    /// so another submit cannot adopt a mapping while it is being rolled back.
    pub(crate) async fn begin_delegation_child(
        &self,
        submit: ChildChatSubmit,
        canonical_references_json: &str,
        preparation: &mut DelegationChildPreparation,
    ) -> Result<DelegationChildWrite, ChatError> {
        if canonical_references_json.len() > clowder_protocol::MAX_DELEGATION_REFERENCES_JSON_BYTES
            || canonical_references_json.contains('\0')
            || clowder_protocol::parse_chat_references_json(canonical_references_json).is_err()
        {
            return Err(ChatError::InvalidRequest);
        }
        if self.delegation_has_request(&submit.child_request_id)? {
            return Err(ChatError::RequestKeyConflict);
        }
        let target = self.delegation_preflight(&submit).await?;
        let now = ChatStore::now();
        let request = RequestRow {
            bot_memory: None,
            request_id: submit.child_request_id.clone(),
            clowder_session_id: submit.child_session_id.clone(),
            environment_id: submit.environment_id.clone(),
            instance_id: submit.instance_id.clone(),
            _native_session_id: None,
            inbox_id: None,
            directory: submit.directory.clone(),
            provider_id: submit.provider_id.clone(),
            model_id: submit.model_id.clone(),
            variant: submit.variant.clone(),
            text: submit.task_text.clone(),
            references_json: canonical_references_json.to_owned(),
            status: "pending".to_owned(),
            error: None,
            created_at: now,
            updated_at: now,
        };
        match self.store.begin_request(&request) {
            Ok(BeginOutcome::Created) => {}
            Ok(BeginOutcome::Existing(_)) => return Err(ChatError::RequestKeyConflict),
            Err(_) => return Err(ChatError::QueryFailed),
        }
        preparation.pending = true;
        let session_lock = self.session_lock(&submit.child_session_id).await;
        preparation.session_guard = Some(session_lock.lock_owned().await);
        let stored_session = self
            .store
            .find_session(&submit.child_session_id)
            .map_err(|_| ChatError::QueryFailed)?;
        if let Some(session) = &stored_session {
            let binding_matches = session.bot_memory.is_none()
                && session.environment_id == submit.environment_id
                && session.instance_id == submit.instance_id
                && session.directory == submit.directory
                && session.provider_id == submit.provider_id
                && session.model_id == submit.model_id
                && session.variant == submit.variant;
            if !binding_matches {
                return Err(ChatError::SessionMappingMissing);
            }
        } else if !submit.allow_create_session {
            return Err(ChatError::SessionMappingMissing);
        }

        // The Codex factory may create the instance root during its first launch.
        let codex_directory_was_absent = stored_session.is_none()
            && target.def.tool == clowder_protocol::TOOL_CODEX
            && std::fs::symlink_metadata(codex_child_directory(
                &target.def.root,
                &target.def.id,
                &submit.child_session_id,
            ))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
        let (adapter, ephemeral, new_cache_key) = self
            .acquire_adapter(
                &target.def,
                &target.model,
                Some(&submit.child_session_id),
                &AdapterLaunchOptions::default(),
            )
            .await
            .map_err(|error| Self::map_delegation_adapter_error(&error))?;
        if ephemeral {
            preparation.owned_adapter = Some(DelegationChildAdapter {
                adapter: adapter.clone(),
                cache_key: None,
                new_codex_directory: None,
            });
        } else if let Some(cache_key) = new_cache_key
            && self
                .adapter_registry
                .get(&target.def.tool)
                .is_some_and(|factory| {
                    factory.process_policy() == ProcessLifecyclePolicy::PerSession
                })
        {
            // Only claim an adapter launched by this request. An existing
            // mapping keeps its directory even if this request starts a process.
            preparation.owned_adapter = Some(DelegationChildAdapter {
                adapter: adapter.clone(),
                cache_key: Some(cache_key),
                new_codex_directory: if codex_directory_was_absent {
                    std::fs::canonicalize(&target.def.root).ok().map(|root| {
                        codex_child_directory(&root, &target.def.id, &submit.child_session_id)
                    })
                } else {
                    None
                },
            });
        }
        self.revalidate_delegation_directory(
            &target.def,
            &submit.directory,
            &target.canonical_directory,
        )?;
        let generation = self.instance_capabilities.current_generation();
        let (native_session_id, session_row, capabilities) = if let Some(session) = stored_session {
            let capabilities = adapter
                .adopt_delegation_session(DelegationSessionRequest(SessionAdoptRequest {
                    native_session_id: session.native_session_id.clone(),
                    directory: target.canonical_directory.clone(),
                    model: target.model.clone(),
                    config_options: Vec::new(),
                    mcp_injection: None,
                }))
                .await
                .map_err(|error| Self::map_delegation_adapter_error(&error))?;
            (session.native_session_id, None, capabilities)
        } else {
            let outcome = adapter
                .create_delegation_session(DelegationSessionRequest(SessionCreateRequest {
                    directory: target.canonical_directory.clone(),
                    model: target.model.clone(),
                    config_options: Vec::new(),
                    mcp_injection: None,
                }))
                .await
                .map_err(|error| Self::map_delegation_adapter_error(&error))?;
            let info = outcome.info;
            if !valid_opaque(&info.id, MAX_ID_CHARS) {
                return Err(ChatError::QueryFailed);
            }
            let created_at = ChatStore::now();
            let session_row = DelegationChildSession {
                clowder_session_id: submit.child_session_id.clone(),
                environment_id: submit.environment_id.clone(),
                instance_id: submit.instance_id.clone(),
                native_session_id: info.id.clone(),
                directory: submit.directory.clone(),
                provider_id: submit.provider_id.clone(),
                model_id: submit.model_id.clone(),
                variant: submit.variant.clone(),
                created_at,
                updated_at: created_at,
            };
            (info.id, Some(session_row), outcome.capabilities)
        };
        if let Some(caps) = capabilities {
            self.instance_capabilities.set_session(
                generation,
                &submit.instance_id,
                &submit.child_session_id,
                caps,
            );
        }
        if !self
            .instance_capabilities
            .effective_for_session_current(&submit.instance_id, &submit.child_session_id)
            .supports_delegation
        {
            return Err(ChatError::CapabilityUnsupported);
        }
        Ok(DelegationChildWrite {
            native_session_id,
            session_row,
        })
    }

    /// Atomically commit the accepted request row and, when a new mapping was
    /// created, its `chat_sessions` row. Called after the submit capability
    /// intersection re-check and before the single success ACK is emitted.
    pub fn finish_delegation_child_accepted(
        &self,
        request_id: &str,
        native_session_id: &str,
        session_row: Option<&DelegationChildSession>,
    ) -> Result<(), ChatError> {
        let internal = session_row.map(Self::delegation_session_row);
        self.store
            .finish_accepted(request_id, native_session_id, internal.as_ref())
            .map_err(|_| ChatError::QueryFailed)
    }

    fn delegation_session_row(session: &DelegationChildSession) -> SessionRow {
        SessionRow {
            bot_memory: None,
            clowder_session_id: session.clowder_session_id.clone(),
            environment_id: session.environment_id.clone(),
            instance_id: session.instance_id.clone(),
            native_session_id: session.native_session_id.clone(),
            directory: session.directory.clone(),
            provider_id: session.provider_id.clone(),
            model_id: session.model_id.clone(),
            variant: session.variant.clone(),
            created_at: session.created_at,
            updated_at: session.updated_at,
        }
    }

    /// Fail the accepted request and roll back a mapping created by that write.
    pub(crate) fn finish_delegation_child_failed_after_accept(
        &self,
        request_id: &str,
        session_row: Option<&DelegationChildSession>,
    ) -> Result<(), ChatError> {
        let row = self
            .store
            .find_request(request_id)
            .map_err(|_| ChatError::QueryFailed)?;
        if row.is_some_and(|row| row.status == "accepted") {
            let internal = session_row.map(Self::delegation_session_row);
            let changed = self
                .store
                .finish_failed_after_accept(request_id, "query_failed", internal.as_ref())
                .map_err(|_| ChatError::QueryFailed)?;
            if !changed {
                return Err(ChatError::QueryFailed);
            }
        }
        Ok(())
    }

    pub(crate) fn finish_delegation_child_failed(
        &self,
        request_id: &str,
        error: &str,
    ) -> Result<(), ChatError> {
        self.store
            .finish_failed(request_id, error)
            .map_err(|_| ChatError::QueryFailed)
    }

    /// Keep the rollback alive when disconnect aborts its waiting submit.
    /// Terminal ChatService shutdown also waits for work that detached an adapter.
    pub(crate) fn spawn_delegation_rollback(
        &self,
        rollback: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let mut tasks = self
            .delegation_rollbacks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        tasks.retain(|task| !task.is_finished());
        let task = tokio::spawn(rollback);
        tasks.push(task.abort_handle());
        task
    }

    pub(crate) async fn rollback_delegation_child_resources(
        &self,
        preparation: DelegationChildPreparation,
    ) -> std::io::Result<()> {
        let Some(owned) = preparation.owned_adapter else {
            return Ok(());
        };
        // Serialize eviction and shutdown with relaunches on the same key.
        let _launch_guard = if let Some(key) = owned.cache_key {
            let guard = self.adapter_launch_lock(&key).await.lock_owned().await;
            {
                let mut adapters = self.adapters.lock().await;
                if !adapters.get(&key).is_some_and(|cached| {
                    // Another turn may already have acquired the new adapter.
                    // The cache and this rollback must hold the only references.
                    std::sync::Arc::ptr_eq(cached, &owned.adapter)
                        && std::sync::Arc::strong_count(cached) == 2
                }) {
                    return Ok(());
                }
                adapters.remove(&key);
            }
            Some(guard)
        } else {
            None
        };
        owned.adapter.shutdown().await;
        if let Some(path) = owned.new_codex_directory {
            remove_codex_child_directory(&path)?;
        }
        Ok(())
    }

    async fn teardown_delegation_child_adapter(
        &self,
        def: &InstanceDef,
        model: &ModelSelection,
        child_session_id: &str,
        cleanup_codex_dir: bool,
    ) {
        let Some(factory) = self.adapter_registry.get(&def.tool) else {
            return;
        };
        match factory.process_policy() {
            ProcessLifecyclePolicy::PerSession => {
                let key = factory.adapter_cache_key(
                    def,
                    AdapterPurpose::Chat,
                    Some(model),
                    Some(child_session_id),
                );
                let removed = self.adapters.lock().await.remove(&key);
                if let Some(adapter) = removed {
                    adapter.shutdown().await;
                }
                if cleanup_codex_dir
                    && def.tool == clowder_protocol::TOOL_CODEX
                    && let Ok(root) = std::fs::canonicalize(&def.root)
                {
                    let path = codex_child_directory(&root, &def.id, child_session_id);
                    let _ = remove_codex_child_directory(&path);
                }
            }
            ProcessLifecyclePolicy::PerTurn | ProcessLifecyclePolicy::LongLivedShared => {
                // LongLivedShared adapters are shared with ordinary chat and
                // other children and must never be shut down from a child path.
            }
        }
    }

    async fn finish_delegation_turn_resources(
        &self,
        def: &InstanceDef,
        model: &ModelSelection,
        child_session_id: &str,
        adapter: &std::sync::Arc<dyn AgentAdapter>,
        ephemeral: bool,
        cleanup_failure: bool,
    ) {
        if ephemeral {
            adapter.shutdown().await;
            return;
        }
        self.teardown_delegation_child_adapter(def, model, child_session_id, cleanup_failure)
            .await;
    }

    async fn abort_delegation_long_lived_turn(
        &self,
        adapter: &std::sync::Arc<dyn AgentAdapter>,
        native_session_id: &str,
        turn_handle: &NativeTurnHandle,
        interrupt_gate: &std::sync::Arc<TurnInterruptGate>,
    ) {
        interrupt_gate.close_external();
        let deadline = tokio::time::Instant::now() + DELEGATION_INTERRUPT_CLEANUP_TIMEOUT;
        loop {
            match interrupt_gate.try_claim(InterruptClaimKind::DelegationCleanup) {
                InterruptClaim::Acquired(claim_guard) => {
                    let outcome = tokio::time::timeout_at(
                        deadline,
                        adapter.interrupt(native_session_id, turn_handle),
                    )
                    .await;
                    match outcome {
                        Ok(Ok(true)) => claim_guard.finish_forwarded(),
                        Ok(Ok(false)) => claim_guard.finish_not_active(),
                        Ok(Err(error)) => claim_guard.finish_failed(Self::map_stop_error(&error)),
                        Err(_) => claim_guard.finish_unknown(),
                    }
                    return;
                }
                InterruptClaim::InFlight(mut rx) => {
                    // An interrupt call is already in flight and may have
                    // produced upstream side effects. Wait boundedly for it to
                    // settle; only retry if the claimer reverted before calling
                    // `adapter.interrupt`.
                    let Ok(Ok(outcome)) =
                        tokio::time::timeout_at(deadline, rx.wait_for(|outcome| outcome.is_some()))
                            .await
                            .map(|res| res.map(|guard| *guard))
                    else {
                        return;
                    };
                    if outcome == Some(InterruptAttemptOutcome::RevertedBeforeCall) {
                        continue;
                    }
                    return;
                }
                InterruptClaim::Completed(_) | InterruptClaim::Already(_) => return,
            }
        }
    }

    async fn delegated_prompt(
        &self,
        child: &DelegationChildTurn,
        adapter: &std::sync::Arc<dyn AgentAdapter>,
        event: AdapterEvent,
        seen: &mut HashSet<String>,
    ) -> Option<ChatEventData> {
        let (kind, item_id, data, interaction) = match event {
            AdapterEvent::PermissionAsked(request)
                if request.session_id == child.native_session_id =>
            {
                let spec = permission_chat_event(Path::new(&child.directory), &request, None);
                (
                    InteractionKind::Permission,
                    request.id.clone(),
                    PendingInteractionData::Permission(request),
                    spec,
                )
            }
            AdapterEvent::FormCreated(form) if form.session_id == child.native_session_id => {
                let spec = question_chat_event(&form);
                (
                    InteractionKind::Question,
                    form.id.clone(),
                    PendingInteractionData::Form(form),
                    spec,
                )
            }
            _ => return None,
        };
        let caps = self.effective_capabilities(&child.instance_id, Some(&child.child_session_id));
        let interaction_id = format!("{}:{item_id}", kind.as_str());
        // Never re-arm a consumed native ID, even after a late prompt or an
        // upstream resolution removed it from the pending table.
        if !caps.supports_delegation
            || !caps.interactions.iter().any(|value| value == kind.as_str())
            || !validate_interaction_event(&interaction)
            || *child.cancel.borrow()
            || !valid_opaque(&interaction_id, clowder_protocol::MAX_INTERACTION_ID_CHARS)
            || seen.len() >= clowder_protocol::MAX_CHAT_SYNC_ACTIVE_INTERACTIONS
            || !seen.insert(interaction_id.clone())
        {
            return None;
        }
        self.register_pending_interaction(
            PendingInteractionKey {
                session_id: child.child_session_id.clone(),
                request_id: child.child_request_id.clone(),
                kind,
                item_id,
            },
            PendingInteraction {
                interaction_id,
                native_session_id: child.native_session_id.clone(),
                adapter: adapter.clone(),
                data,
                claimed: false,
                delegation_cancel: Some(child.cancel.clone()),
            },
        )
        .await;
        Some(interaction)
    }

    /// Run one child turn through the existing adapter seam, mapping adapter
    /// events into the caller sink without emitting any chat_ack/chat_event.
    /// Without a negotiated interaction sink, prompts still abort the turn.
    pub async fn run_delegation_child_turn<F>(
        &self,
        child: DelegationChildTurn,
        event_sink: F,
    ) -> Result<crate::opencode::TurnResult, ChatError>
    where
        F: FnMut(AdapterEvent) -> DelegationEventCallback,
    {
        let active_guard = self.register_delegation_child_active(
            child.environment_id.clone(),
            child.instance_id.clone(),
            child.native_session_id.clone(),
            child.child_session_id.clone(),
            child.child_request_id.clone(),
        );
        self.run_delegation_child_turn_with_guard(
            child,
            active_guard,
            event_sink,
            None::<fn(ChatEventData) -> DelegationEventCallback>,
        )
        .await
    }

    pub(crate) async fn run_delegation_child_turn_with_guard<F>(
        &self,
        child: DelegationChildTurn,
        mut active_guard: ActiveRequestCleanupGuard,
        mut event_sink: F,
        mut interaction_sink: Option<impl FnMut(ChatEventData) -> DelegationEventCallback>,
    ) -> Result<crate::opencode::TurnResult, ChatError>
    where
        F: FnMut(AdapterEvent) -> DelegationEventCallback,
    {
        let mut cancel_rx = child.cancel.clone();
        if *cancel_rx.borrow() {
            return Err(ChatError::Cancelled);
        }
        let Some(def) = self
            .definitions
            .iter()
            .find(|item| item.id == child.instance_id)
            .cloned()
        else {
            return Err(ChatError::TargetUnavailable);
        };
        let Some(factory) = self.adapter_registry.get(&def.tool) else {
            return Err(ChatError::TargetUnavailable);
        };
        let policy = factory.process_policy();
        let model = ModelSelection::new(
            child.provider_id.clone(),
            child.model_id.clone(),
            child.variant.clone(),
        );
        let launch_options = AdapterLaunchOptions::default();
        let turn_lock = self
            .native_turn_lock(&child.instance_id, &child.native_session_id)
            .await;
        let _turn_guard = tokio::select! {
            biased;
            () = wait_for_cancel(&mut cancel_rx) => {
                return Err(ChatError::Cancelled);
            }
            guard = turn_lock.lock() => guard,
        };
        let active_key = active_guard.key.clone();
        let ready_tx = active_guard.ready_tx.clone();
        let Some((cancel_requested, interrupt_gate)) = self
            .active_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&active_key)
            .map(|active| {
                (
                    active.cancel_requested.clone(),
                    active.interrupt_gate.clone(),
                )
            })
        else {
            // The pre-registered placeholder disappeared unexpectedly; drop
            // active_guard so original readiness waiters receive Some(None).
            return Err(if *cancel_rx.borrow() {
                ChatError::Cancelled
            } else {
                ChatError::QueryFailed
            });
        };
        if cancel_requested.load(Ordering::SeqCst) || *cancel_rx.borrow() {
            let _ = ready_tx.send(Some(None));
            self.clear_active_request(&active_key).await;
            active_guard.disarm();
            return Err(ChatError::Cancelled);
        }
        let (adapter, ephemeral) = match self
            .adapter_for(&def, &model, Some(&child.child_session_id), &launch_options)
            .await
        {
            Ok(pair) => pair,
            Err(_) => {
                ready_tx.send_if_modified(|value| {
                    if value.is_none() {
                        *value = Some(None);
                        true
                    } else {
                        false
                    }
                });
                self.clear_active_request(&active_key).await;
                active_guard.disarm();
                return Err(ChatError::QueryFailed);
            }
        };
        if cancel_requested.load(Ordering::SeqCst) || *child.cancel.borrow() {
            self.finish_delegation_turn_resources(
                &def,
                &model,
                &child.child_session_id,
                &adapter,
                ephemeral,
                true,
            )
            .await;
            let _ = ready_tx.send(Some(None));
            self.clear_active_request(&active_key).await;
            active_guard.disarm();
            return Err(ChatError::Cancelled);
        }
        let effort = model_effort(&child.variant);
        let mut turn = match adapter
            .open_turn(
                &child.native_session_id,
                TurnRequest {
                    bot_prompt: None,
                    text: child.task_text.clone(),
                    model: model.clone(),
                    effort,
                    config_options: Vec::new(),
                },
            )
            .await
        {
            Ok(turn) => turn,
            Err(_) => {
                self.finish_delegation_turn_resources(
                    &def,
                    &model,
                    &child.child_session_id,
                    &adapter,
                    ephemeral,
                    true,
                )
                .await;
                ready_tx.send_if_modified(|value| {
                    if value.is_none() {
                        *value = Some(None);
                        true
                    } else {
                        false
                    }
                });
                self.clear_active_request(&active_key).await;
                active_guard.disarm();
                return Err(ChatError::QueryFailed);
            }
        };
        self.delegation_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                child.child_session_id.clone(),
                child.native_session_id.clone(),
            );
        let turn_handle = turn.turn_handle().clone();
        let _ = ready_tx.send(Some(Some(ActiveTurnHandle {
            adapter: adapter.clone(),
            turn_handle: turn_handle.clone(),
        })));
        let _ = self
            .store
            .record_request_inbox(&child.child_request_id, turn_handle.as_str());
        let mut seen_prompts = HashSet::new();
        let mut failure: Option<ChatError> = None;
        loop {
            if *cancel_rx.borrow() {
                failure = Some(ChatError::Cancelled);
                break;
            }
            let next_future = tokio::time::timeout(self.turn_timeout, turn.next_event());
            tokio::select! {
                biased;
                _ = wait_for_cancel(&mut cancel_rx) => {
                    failure = Some(ChatError::Cancelled);
                    break;
                }
                result = next_future => match result {
                    Ok(Ok(Some(event))) => {
                        match event {
                            AdapterEvent::PermissionAsked(_) | AdapterEvent::FormCreated(_) => {
                                let Some(send) = interaction_sink.as_mut() else {
                                    failure = Some(ChatError::QueryFailed);
                                    break;
                                };
                                let Some(interaction) = self.delegated_prompt(
                                    &child, &adapter, event, &mut seen_prompts,
                                ).await else {
                                    failure = Some(ChatError::QueryFailed);
                                    break;
                                };
                                if let Err(error) = send(interaction).await {
                                    failure = Some(error);
                                    break;
                                }
                            }
                            AdapterEvent::FormReplied { form_id, .. }
                            | AdapterEvent::FormCancelled { form_id, .. } => {
                                self.remove_pending_interaction(&PendingInteractionKey {
                                    session_id: active_key.session_id.clone(),
                                    request_id: active_key.request_id.clone(),
                                    kind: InteractionKind::Question,
                                    item_id: form_id,
                                }).await;
                            }
                            AdapterEvent::PermissionReplied { request_id, .. } => {
                                self.remove_pending_interaction(&PendingInteractionKey {
                                    session_id: active_key.session_id.clone(),
                                    request_id: active_key.request_id.clone(),
                                    kind: InteractionKind::Permission,
                                    item_id: request_id,
                                }).await;
                            }
                            AdapterEvent::ExecutionSucceeded { .. }
                            | AdapterEvent::ExecutionFailed { .. }
                            | AdapterEvent::ExecutionInterrupted { .. } => break,
                            AdapterEvent::TextDelta { .. }
                            | AdapterEvent::TextEnded { .. }
                            | AdapterEvent::ToolInputStarted { .. }
                            | AdapterEvent::ToolCalled { .. }
                            | AdapterEvent::ToolSuccess { .. }
                            | AdapterEvent::ToolFailed { .. } => {
                                if let Err(error) = event_sink(event).await {
                                    failure = Some(error);
                                    break;
                                }
                            }
                            _ => {}
                        }
                        if turn.terminal().is_some() {
                            break;
                        }
                    }
                    Ok(Ok(None)) => {
                        if turn.terminal().is_some() {
                            break;
                        }
                        failure = Some(ChatError::QueryFailed);
                        break;
                    }
                    Ok(Err(_)) => {
                        failure = Some(ChatError::QueryFailed);
                        break;
                    }
                    Err(_) => {
                        failure = Some(ChatError::QueryFailed);
                        break;
                    }
                }
            }
        }
        interrupt_gate.close_external();
        if let Some(error) = failure {
            let stop_failure = matches!(
                error,
                ChatError::QueryFailed | ChatError::LimitExceeded | ChatError::Cancelled
            );
            if stop_failure {
                if policy == ProcessLifecyclePolicy::LongLivedShared {
                    self.abort_delegation_long_lived_turn(
                        &adapter,
                        &child.native_session_id,
                        &turn_handle,
                        &interrupt_gate,
                    )
                    .await;
                } else if policy == ProcessLifecyclePolicy::PerSession {
                    self.teardown_delegation_child_adapter(
                        &def,
                        &model,
                        &child.child_session_id,
                        true,
                    )
                    .await;
                }
                let _ = turn.finish(None);
                self.finish_delegation_turn_resources(
                    &def,
                    &model,
                    &child.child_session_id,
                    &adapter,
                    ephemeral,
                    true,
                )
                .await;
                ready_tx.send_if_modified(|value| {
                    if value.is_none() {
                        *value = Some(None);
                        true
                    } else {
                        false
                    }
                });
                self.clear_active_request(&active_key).await;
                active_guard.disarm();
                return Err(error);
            }
            let _ = turn.finish(None);
            self.finish_delegation_turn_resources(
                &def,
                &model,
                &child.child_session_id,
                &adapter,
                ephemeral,
                true,
            )
            .await;
            ready_tx.send_if_modified(|value| {
                if value.is_none() {
                    *value = Some(None);
                    true
                } else {
                    false
                }
            });
            self.clear_active_request(&active_key).await;
            active_guard.disarm();
            return Err(error);
        }
        let turn_result = turn.finish(None);
        let success = turn_result.status.is_success();
        self.finish_delegation_turn_resources(
            &def,
            &model,
            &child.child_session_id,
            &adapter,
            ephemeral,
            !success,
        )
        .await;
        ready_tx.send_if_modified(|value| {
            if value.is_none() {
                *value = Some(None);
                true
            } else {
                false
            }
        });
        self.clear_active_request(&active_key).await;
        active_guard.disarm();
        Ok(turn_result)
    }

    pub(crate) async fn interrupt_delegation_child(
        &self,
        session_id: &str,
        request_id: &str,
        cancel: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<bool, ChatError> {
        if *cancel.borrow() {
            return Err(ChatError::Cancelled);
        }
        let key = ActiveRequestKey {
            session_id: session_id.to_owned(),
            request_id: request_id.to_owned(),
        };
        let Some(active) = self
            .active_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .cloned()
        else {
            return Ok(false);
        };
        active.cancel_requested.store(true, Ordering::SeqCst);
        let mut adapter_rx = active.adapter.clone();
        let resolved = tokio::select! {
            biased;
            _ = wait_for_cancel(cancel) => return Err(ChatError::Cancelled),
            result = async {
                loop {
                    if let Some(value) = adapter_rx.borrow().clone() {
                        break value;
                    }
                    if adapter_rx.changed().await.is_err() {
                        break None;
                    }
                }
            } => result,
        };
        let Some(ActiveTurnHandle {
            adapter,
            turn_handle,
        }) = resolved
        else {
            return Ok(active.cancel_requested.load(Ordering::SeqCst));
        };
        let claim_guard = loop {
            match active
                .interrupt_gate
                .try_claim(InterruptClaimKind::DelegationCancel)
            {
                InterruptClaim::Acquired(guard) => break guard,
                InterruptClaim::InFlight(mut rx) => {
                    let outcome = tokio::select! {
                        biased;
                        _ = wait_for_cancel(cancel) => return Err(ChatError::Cancelled),
                        res = rx.wait_for(|outcome| outcome.is_some()) => {
                            match res {
                                Ok(guard) => guard.unwrap_or(InterruptAttemptOutcome::OutcomeUnknown),
                                Err(_) => InterruptAttemptOutcome::OutcomeUnknown,
                            }
                        }
                    };
                    if *cancel.borrow() {
                        return Err(ChatError::Cancelled);
                    }
                    match outcome {
                        InterruptAttemptOutcome::RevertedBeforeCall => continue,
                        InterruptAttemptOutcome::Forwarded => return Ok(true),
                        InterruptAttemptOutcome::NotActive => return Ok(false),
                        InterruptAttemptOutcome::Failed(_)
                        | InterruptAttemptOutcome::OutcomeUnknown => {
                            return Err(ChatError::QueryFailed);
                        }
                    }
                }
                InterruptClaim::Completed(outcome) => {
                    if *cancel.borrow() {
                        return Err(ChatError::Cancelled);
                    }
                    match outcome {
                        InterruptAttemptOutcome::RevertedBeforeCall => continue,
                        InterruptAttemptOutcome::Forwarded => return Ok(true),
                        InterruptAttemptOutcome::NotActive => return Ok(false),
                        InterruptAttemptOutcome::Failed(_)
                        | InterruptAttemptOutcome::OutcomeUnknown => {
                            return Err(ChatError::QueryFailed);
                        }
                    }
                }
                InterruptClaim::Already(idle) => {
                    if *cancel.borrow() {
                        return Err(ChatError::Cancelled);
                    }
                    match idle {
                        IdleInterruptState::Forwarded => return Ok(true),
                        IdleInterruptState::NotStarted | IdleInterruptState::CompletedNotActive => {
                            return Ok(false);
                        }
                        IdleInterruptState::CompletedFailed(_)
                        | IdleInterruptState::OutcomeUnknown => {
                            return Err(ChatError::QueryFailed);
                        }
                    }
                }
            }
        };
        if *cancel.borrow() {
            claim_guard.revert_before_call();
            return Err(ChatError::Cancelled);
        }
        if !self
            .instance_capabilities
            .effective_for_session_current(&active.instance_id, session_id)
            .supports_interrupt
        {
            claim_guard.revert_before_call();
            return Err(ChatError::CapabilityUnsupported);
        }
        let interrupted = {
            let interrupt_fut = adapter.interrupt(&active.native_session_id, &turn_handle);
            tokio::pin!(interrupt_fut);
            tokio::select! {
                biased;
                res = &mut interrupt_fut => Some(res),
                _ = wait_for_cancel(cancel) => {
                    // Once `adapter.interrupt` has started, upstream may already
                    // have received the request. Keep polling for a bounded grace
                    // window instead of dropping immediately so disconnect cleanup
                    // never fires a duplicate interrupt.
                    tokio::time::timeout(
                        DELEGATION_INTERRUPT_CLEANUP_TIMEOUT,
                        &mut interrupt_fut,
                    )
                    .await
                    .ok()
                }
            }
        };
        match interrupted {
            Some(Ok(true)) => {
                claim_guard.finish_forwarded();
                self.clear_request_interactions(&key).await;
                if *cancel.borrow() {
                    Err(ChatError::Cancelled)
                } else {
                    Ok(true)
                }
            }
            Some(Ok(false)) => {
                claim_guard.finish_not_active();
                if *cancel.borrow() {
                    Err(ChatError::Cancelled)
                } else {
                    Ok(false)
                }
            }
            Some(Err(error)) => {
                claim_guard.finish_failed(Self::map_stop_error(&error));
                if *cancel.borrow() {
                    Err(ChatError::Cancelled)
                } else {
                    Err(ChatError::QueryFailed)
                }
            }
            None => {
                claim_guard.finish_unknown();
                Err(ChatError::Cancelled)
            }
        }
    }
}

impl ChatService {
    /// Publish the current WSS outbound queue. The returned generation is a
    /// local capability for teardown, distinct from the Server's
    /// `connection_generation`.
    pub fn attach_outbound(&self, replies: mpsc::UnboundedSender<Message>) -> u64 {
        self.attach_sender(OutboundSender::Unbounded(replies), false, None)
    }

    /// Publish an unbounded outbound queue bound to a Server-assigned
    /// `connection_generation` (for tests and direct harness callers).
    pub fn attach_outbound_with_server_generation(
        &self,
        replies: mpsc::UnboundedSender<Message>,
        server_generation: Option<u64>,
    ) -> u64 {
        self.attach_sender(OutboundSender::Unbounded(replies), false, server_generation)
    }

    /// Production WSS path: a full bounded queue leaves the event unacknowledged
    /// in SQLite instead of growing memory without limit.
    pub fn attach_bounded_outbound(&self, replies: mpsc::Sender<Message>) -> u64 {
        self.attach_sender(OutboundSender::Bounded(replies), false, None)
    }

    /// Production WSS path with Server-assigned `connection_generation` from
    /// `daemon_ready`.
    pub fn attach_bounded_outbound_with_server_generation(
        &self,
        replies: mpsc::Sender<Message>,
        server_generation: Option<u64>,
    ) -> u64 {
        self.attach_sender(OutboundSender::Bounded(replies), false, server_generation)
    }

    /// Production WSS reconnect path when `daemon_ready.sync_required == true`:
    /// pause live emission until `chat_sync_request` replays buffered events in
    /// strict `daemon_seq` order on the same FIFO channel.
    pub fn attach_bounded_outbound_for_sync(&self, replies: mpsc::Sender<Message>) -> u64 {
        self.attach_sender(OutboundSender::Bounded(replies), true, None)
    }

    /// Production WSS reconnect path with Server-assigned
    /// `connection_generation` from `daemon_ready`.
    pub fn attach_bounded_outbound_for_sync_with_server_generation(
        &self,
        replies: mpsc::Sender<Message>,
        server_generation: Option<u64>,
    ) -> u64 {
        self.attach_sender(OutboundSender::Bounded(replies), true, server_generation)
    }

    fn attach_sender(
        &self,
        replies: OutboundSender,
        syncing: bool,
        server_generation: Option<u64>,
    ) -> u64 {
        let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
        outbound.generation = outbound.generation.checked_add(1).unwrap_or(1);
        outbound.server_generation = server_generation.filter(|value| *value > 0);
        outbound.replies = if self.shutting_down.load(Ordering::SeqCst) {
            None
        } else {
            Some(replies)
        };
        outbound.managed = true;
        outbound.syncing = syncing;
        outbound.live_gap = false;
        outbound.max_enqueued_seq = 0;
        outbound.sync_round_id = None;
        outbound.sync_chunk_count = 0;
        outbound.sync_next_chunk = 0;
        outbound.sync_statuses.clear();
        outbound.sync_max_sent_seq = 0;
        outbound.sync_start_high_water_seq = None;
        outbound.sync_sent_event_ids.clear();
        // Switching to a new connection generation unconditionally clears
        // capabilities cached by any previous generation so reconnects fail closed.
        self.instance_capabilities
            .activate_generation(outbound.generation);
        self.instance_capabilities
            .set_server_generation(outbound.server_generation);
        outbound.generation
    }

    /// Disconnect only if the callback still belongs to the active generation.
    /// A late close from an old socket must not detach its replacement or clear
    /// the replacement's cached capabilities.
    pub fn detach_outbound(&self, generation: u64) {
        let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
        if outbound.generation == generation {
            outbound.replies = None;
            outbound.server_generation = None;
            outbound.syncing = false;
            outbound.live_gap = false;
            outbound.sync_round_id = None;
            outbound.sync_statuses.clear();
            self.instance_capabilities.clear_generation(generation);
        }
    }

    fn ensure_outbound(&self, replies: &mpsc::UnboundedSender<Message>) {
        let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
        if !outbound.managed && outbound.replies.is_none() {
            outbound.generation = outbound.generation.checked_add(1).unwrap_or(1);
            outbound.server_generation = None;
            outbound.replies = Some(OutboundSender::Unbounded(replies.clone()));
            outbound.syncing = false;
            outbound.live_gap = false;
            outbound.max_enqueued_seq = 0;
            outbound.sync_round_id = None;
            outbound.sync_statuses.clear();
            outbound.sync_max_sent_seq = 0;
            outbound.sync_start_high_water_seq = None;
            outbound.sync_sent_event_ids.clear();
        }
    }

    /// Test/operator-controlled turn timeout. Silent streams and waits that
    /// depend on a pending permission end as `incomplete(timeout)`.
    pub fn with_turn_timeout(mut self, timeout: Duration) -> Self {
        self.turn_timeout = timeout;
        self
    }

    pub fn with_pending_wait(mut self, wait: Duration) -> Self {
        self.pending_wait = wait;
        self
    }

    /// Test-only injection of the fixed read-only Git binary used by the
    /// reference verification engine; production keeps the restricted default.
    #[cfg(unix)]
    pub fn with_git_binary(mut self, binary: PathBuf) -> Self {
        self.reference_engine = self.reference_engine.with_git_binary(binary);
        self
    }

    pub fn with_reference_verify_budget(mut self, budget: Duration) -> Self {
        self.reference_verify_budget = budget;
        self
    }

    fn current_server_generation(&self) -> Option<u64> {
        let outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
        outbound.server_generation
    }

    /// Bounded local event spill limits; tests can use smaller windows without
    /// changing the production defaults or the wire protocol.
    pub fn with_event_buffer_limits(mut self, max_events: usize, max_bytes: usize) -> Self {
        assert!(max_events > 0 && max_bytes > 0);
        self.store.event_buffer_max_events = max_events;
        self.store.event_buffer_max_bytes = max_bytes;
        self
    }

    /// Inject one local high-water read failure for the reconnect failure-path
    /// regression. This never changes persisted state and is consumed once.
    #[doc(hidden)]
    pub fn inject_round_start_high_water_failure(&self) {
        self.store
            .round_start_high_water_failure
            .store(true, Ordering::SeqCst);
    }

    /// #39 will call this only after an explicit Server acknowledgement. Local
    /// queueing and socket writes never acknowledge or replay events by themselves.
    pub fn acknowledge_buffered_events(
        &self,
        session_id: &str,
        daemon_seq: i64,
    ) -> Result<(), ChatStoreError> {
        self.store.acknowledge_event(session_id, None, daemon_seq)
    }

    pub fn spawn_submit(
        self: &std::sync::Arc<Self>,
        submit: ChatSubmit,
        replies: mpsc::UnboundedSender<Message>,
    ) {
        // Check the current probe synchronously at WSS admission. Once
        // admitted the operation belongs to the service across reconnects.
        #[cfg(windows)]
        if self.instance_capabilities.server_generation().is_none()
            || self
                .instance_capabilities
                .get_instance_current(&submit.instance_id)
                .is_none()
        {
            self.send_ack(
                &replies,
                self.ack_frame(&submit, false, Some("tool_unavailable")),
            );
            return;
        }
        let service = std::sync::Arc::clone(self);
        self.spawn_request_task(async move { service.handle_submit(submit, replies).await });
    }

    /// Spawn a submit carrying optional Daemon-internal turn options
    /// (`effort`, `config_options`, `mcp_injection`).
    pub fn spawn_submit_with_options(
        self: &std::sync::Arc<Self>,
        submit: ChatSubmit,
        options: ChatTurnOptions,
        replies: mpsc::UnboundedSender<Message>,
    ) {
        let service = std::sync::Arc::clone(self);
        self.spawn_request_task(async move {
            service
                .handle_submit_with_options(submit, options, replies)
                .await
        });
    }

    pub fn spawn_interaction(
        self: &std::sync::Arc<Self>,
        reply: ChatInteractionReply,
        replies: mpsc::UnboundedSender<Message>,
    ) {
        let service = std::sync::Arc::clone(self);
        self.spawn_request_task(async move { service.handle_interaction(reply, replies).await });
    }

    pub fn spawn_stop(
        self: &std::sync::Arc<Self>,
        stop: ChatStop,
        replies: mpsc::UnboundedSender<Message>,
    ) {
        let service = std::sync::Arc::clone(self);
        self.spawn_request_task(async move { service.handle_stop(stop, replies).await });
    }

    /// Spawn a reconnect sync handler on the same bounded FIFO channel used for
    /// live `chat_event` frames so replay batches and `chat_sync_done` always
    /// precede subsequent live events on the wire.
    pub fn spawn_sync(
        self: &std::sync::Arc<Self>,
        request: ChatSyncRequest,
        chat_outbound: mpsc::Sender<Message>,
        chat_generation: u64,
    ) {
        let service = std::sync::Arc::clone(self);
        self.spawn_request_task(async move {
            service
                .handle_sync_request_inner(
                    request,
                    OutboundSender::Bounded(chat_outbound),
                    Some(chat_generation),
                )
                .await;
        });
    }

    /// Process a Server `chat_event_ack` frame and prune the exact local row
    /// matching its session, optional event id, and `through_daemon_seq`. Only ACKs matching the active Server
    /// `connection_generation` are accepted; missing or mismatched generations
    /// are ignored fail-closed so late frames from old connections cannot prune
    /// the local buffer.
    pub fn handle_event_ack(&self, ack: ChatEventAck) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        if !validate_chat_event_ack(&ack) || ack.environment_id != self.environment_id {
            return;
        }
        let generation_matches = {
            let outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
            outbound.replies.is_some()
                && outbound.server_generation == Some(ack.connection_generation)
        };
        if !generation_matches {
            return;
        }
        let Ok(through_seq) = i64::try_from(ack.through_daemon_seq) else {
            return;
        };
        let _ = self
            .store
            .acknowledge_event(&ack.session_id, ack.event_id.as_deref(), through_seq);
    }

    /// Direct entry point for tests exercising reconnect sync over an unbounded
    /// channel.
    pub async fn handle_sync_request(
        self: &std::sync::Arc<Self>,
        request: ChatSyncRequest,
        replies: mpsc::UnboundedSender<Message>,
    ) {
        let generation = {
            let outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
            outbound.managed.then_some(outbound.generation)
        };
        self.handle_sync_request_inner(request, OutboundSender::Unbounded(replies), generation)
            .await;
    }

    fn is_outbound_generation_current(&self, expected: Option<u64>) -> bool {
        let Some(expected) = expected else {
            return true;
        };
        let outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
        outbound.generation == expected && outbound.replies.is_some()
    }

    async fn flush_sync_batch(
        &self,
        sender: &OutboundSender,
        expected_generation: Option<u64>,
        connection_generation: u64,
        verified_request_id: Option<&str>,
        events: &mut Vec<ChatSyncEvent>,
    ) -> bool {
        if events.is_empty() {
            return true;
        }
        if self.shutting_down.load(Ordering::SeqCst)
            || !self.is_outbound_generation_current(expected_generation)
        {
            events.clear();
            return false;
        }
        let sent_event_ids = events
            .iter()
            .map(|event| event.event_id.clone())
            .collect::<Vec<_>>();
        let batch = ChatSyncBatch {
            message_type: CHAT_SYNC_BATCH_TYPE.to_owned(),
            environment_id: self.environment_id.clone(),
            connection_generation,
            expected_system_account: self.paired_system_account.clone(),
            verified_request_id: verified_request_id.map(str::to_owned),
            events: std::mem::take(events),
        };
        let Ok(serialized) = serde_json::to_string(&batch) else {
            return false;
        };
        if serialized.len() > DAEMON_WS_MAX_MESSAGE_BYTES {
            return false;
        }
        let sent = sender.send(Message::Text(serialized.into())).await;
        if sent {
            let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
            outbound.sync_sent_event_ids.extend(sent_event_ids);
        }
        sent
    }

    async fn send_buffered_as_batches(
        &self,
        sender: &OutboundSender,
        expected_generation: Option<u64>,
        connection_generation: u64,
        rows: &[BufferedEventRow],
        max_sent_seq: &mut i64,
        verified_request_id: Option<&str>,
    ) -> bool {
        let mut batch_events: Vec<ChatSyncEvent> = Vec::new();
        for row in rows {
            let Ok(event) = serde_json::from_str::<ChatEventData>(&row.event_json) else {
                continue;
            };
            let Ok(daemon_seq) = u64::try_from(row.daemon_seq) else {
                continue;
            };
            let candidate = ChatSyncEvent {
                request_id: row.request_id.clone(),
                session_id: row.session_id.clone(),
                event_id: row.event_id.clone(),
                daemon_seq,
                event,
            };
            if batch_events.len() >= MAX_CHAT_SYNC_BATCH_EVENTS
                && !self
                    .flush_sync_batch(
                        sender,
                        expected_generation,
                        connection_generation,
                        verified_request_id,
                        &mut batch_events,
                    )
                    .await
            {
                return false;
            }
            batch_events.push(candidate);
            let probe = ChatSyncBatch {
                message_type: CHAT_SYNC_BATCH_TYPE.to_owned(),
                environment_id: self.environment_id.clone(),
                connection_generation,
                expected_system_account: self.paired_system_account.clone(),
                verified_request_id: verified_request_id.map(str::to_owned),
                events: batch_events.clone(),
            };
            let fits = serde_json::to_string(&probe)
                .is_ok_and(|text| text.len() <= DAEMON_WS_MAX_MESSAGE_BYTES);
            if !fits {
                let overflow = batch_events.pop().expect("pushed candidate");
                if !self
                    .flush_sync_batch(
                        sender,
                        expected_generation,
                        connection_generation,
                        verified_request_id,
                        &mut batch_events,
                    )
                    .await
                {
                    return false;
                }
                batch_events.push(overflow);
            }
            if row.daemon_seq > *max_sent_seq {
                *max_sent_seq = row.daemon_seq;
            }
        }
        self.flush_sync_batch(
            sender,
            expected_generation,
            connection_generation,
            verified_request_id,
            &mut batch_events,
        )
        .await
    }

    /// Effective `(interactions, supports_interrupt)` plus the tri-state
    /// projection for a session in the active generation. The projection is
    /// only emitted when the instance-level record is confirmed and the Server
    /// generation is known; otherwise `None` so the Server projects `blocked`.
    fn session_instance_capabilities(
        &self,
        session: &SessionRow,
    ) -> (Vec<String>, bool, Option<TargetCapabilityProjection>) {
        if self.account_error.is_some() {
            return (Vec::new(), false, None);
        }
        let Some(actual) = self.actual_account.as_deref() else {
            return (Vec::new(), false, None);
        };
        let valid = self.definitions.iter().any(|def| {
            def.id == session.instance_id
                && def
                    .system_account
                    .as_deref()
                    .is_none_or(|account| account == actual)
        });
        if !valid {
            return (Vec::new(), false, None);
        }
        let confirmed_instance = self
            .instance_capabilities
            .get_instance_current(&session.instance_id)
            .is_some();
        let effective = self
            .instance_capabilities
            .effective_for_session_current(&session.instance_id, &session.clowder_session_id);
        let projection = match (
            confirmed_instance,
            self.instance_capabilities.server_generation(),
        ) {
            (true, Some(generation)) => {
                let tool = self
                    .definitions
                    .iter()
                    .find(|def| def.id == session.instance_id)
                    .map(|def| def.tool.as_str())
                    .unwrap_or(crate::opencode::TOOL_OPENCODE);
                Some(project_capabilities(
                    tool,
                    &session.instance_id,
                    generation,
                    &effective,
                    CapabilitySource::AdapterProjection,
                ))
            }
            _ => None,
        };
        (
            effective.interactions,
            effective.supports_interrupt,
            projection,
        )
    }

    async fn verify_turn_via_snapshot(
        &self,
        session: &SessionRow,
        request_id: &str,
        turn_handle: &NativeTurnHandle,
    ) -> Result<Vec<BufferedEventRow>, &'static str> {
        let Some(actual) = self.actual_account.as_deref() else {
            return Err("snapshot_unavailable");
        };
        let Some(def) = self
            .definitions
            .iter()
            .find(|item| item.id == session.instance_id)
            .cloned()
        else {
            return Err("snapshot_unavailable");
        };
        if def
            .system_account
            .as_deref()
            .is_some_and(|account| account != actual)
        {
            return Err("snapshot_unavailable");
        }
        let Some(factory) = self.adapter_registry.get(&def.tool) else {
            return Err("snapshot_unavailable");
        };
        let model = ModelSelection::new(
            session.provider_id.clone(),
            session.model_id.clone(),
            session.variant.clone(),
        );
        let canonical = factory
            .validate_directory(&def, Path::new(&session.directory))
            .map_err(|_| "session_binding_changed")?;
        if canonical.to_str() != Some(session.directory.as_str()) {
            return Err("session_binding_changed");
        }
        let launch_options = AdapterLaunchOptions {
            bot_memory: session.bot_memory.clone(),
            ..Default::default()
        };
        let (adapter, ephemeral) = self
            .adapter_for(
                &def,
                &model,
                Some(&session.clowder_session_id),
                &launch_options,
            )
            .await
            .map_err(|_| "snapshot_unavailable")?;
        let outcome = async {
            let probe_generation = self.instance_capabilities.current_generation();
            if self
                .instance_capabilities
                .get_instance(probe_generation, &session.instance_id)
                .is_none()
            {
                match adapter.probe_directory(&canonical).await {
                    Ok(probe) => match probe.capabilities {
                        Some(caps) => self.instance_capabilities.set_instance(
                            probe_generation,
                            &session.instance_id,
                            caps,
                        ),
                        None => {
                            self.instance_capabilities
                                .clear_instance(probe_generation, &session.instance_id);
                            return Err("history_incomplete");
                        }
                    },
                    Err(_) => {
                        self.instance_capabilities
                            .clear_instance(probe_generation, &session.instance_id);
                        return Err("history_incomplete");
                    }
                }
            }
            let adopt_generation = self.instance_capabilities.current_generation();
            let adopt_caps = self
                .adopt_bound_session(
                    adapter.as_ref(),
                    &session.clowder_session_id,
                    SessionAdoptRequest {
                        native_session_id: session.native_session_id.clone(),
                        directory: canonical.clone(),
                        model: model.clone(),
                        config_options: Vec::new(),
                        mcp_injection: None,
                    },
                )
                .await
                .map_err(|error| match error {
                    AdapterError::SessionBindingChanged(_) => "session_binding_changed",
                    AdapterError::SessionNotOwned(_) => "session_mapping_missing",
                    _ => "snapshot_unavailable",
                })?;
            let adopt_confirmed = adopt_caps.is_some();
            if let Some(caps) = adopt_caps {
                self.instance_capabilities.set_session(
                    adopt_generation,
                    &session.instance_id,
                    &session.clowder_session_id,
                    caps,
                );
            }
            // History replay is a capability-gated recovery operation. An
            // adapter that cannot re-adopt and confirm session capabilities
            // must never fall through to recover_turn, even if an instance
            // probe from an earlier phase advertised replay support.
            if !adopt_confirmed
                || !self
                    .instance_capabilities
                    .effective_for_session_current(
                        &session.instance_id,
                        &session.clowder_session_id,
                    )
                    .supports_history_replay
            {
                return Err("history_incomplete");
            }
            let recovered = adapter
                .recover_turn(&session.native_session_id, turn_handle)
                .await
                .map_err(|error| match error {
                    AdapterError::Unsupported(_) => "history_incomplete",
                    AdapterError::SessionBindingChanged(_) => "session_binding_changed",
                    AdapterError::SessionNotOwned(_) => "session_mapping_missing",
                    _ => "snapshot_unavailable",
                })?;
            // Fail closed into NeedsVerification if the recovered session or
            // opaque turn handle does not match the persisted local binding.
            if recovered.session_id != session.native_session_id
                || recovered.inbox_id != turn_handle.as_str()
            {
                return Err("session_binding_changed");
            }
            let terminal = match &recovered.status {
                TurnStatus::Succeeded => ChatEventData::Terminal {
                    status: "succeeded".to_owned(),
                    error: None,
                },
                TurnStatus::Failed { error } => ChatEventData::Terminal {
                    status: "failed".to_owned(),
                    error: Some(sanitize_terminal_category(error.category.as_str()).to_owned()),
                },
                TurnStatus::Interrupted { reason } => ChatEventData::Terminal {
                    status: "interrupted".to_owned(),
                    error: Some(sanitize_reason(reason)),
                },
                TurnStatus::Incomplete { .. } => return Err("history_incomplete"),
            };
            let mut events: Vec<ChatEventData> = Vec::new();
            for tool in recovered.tools {
                let state = match tool.state {
                    ToolState::Pending => "pending",
                    ToolState::Called => "called",
                    ToolState::Succeeded => "succeeded",
                    ToolState::Failed => "failed",
                };
                events.push(ChatEventData::Tool {
                    message_id: tool.assistant_message_id,
                    tool_call_id: tool.id,
                    name: tool.name,
                    state: state.to_owned(),
                });
            }
            for final_text in recovered.final_texts {
                if final_text.text.len() > MAX_CHAT_EVENT_TEXT_BYTES {
                    return Err("history_incomplete");
                }
                events.push(ChatEventData::Text {
                    message_id: final_text.assistant_message_id,
                    text: final_text.text,
                });
            }
            events.push(terminal);
            let mut jsons = Vec::with_capacity(events.len());
            for event in events {
                let probe = ChatEventFrame {
                    message_type: CHAT_EVENT_TYPE.to_owned(),
                    request_id: request_id.to_owned(),
                    environment_id: self.environment_id.clone(),
                    session_id: session.clowder_session_id.clone(),
                    event_id: Some(format!("{request_id}:{}", i64::MAX)),
                    daemon_seq: Some(i64::MAX as u64),
                    event: event.clone(),
                };
                let fits = serde_json::to_string(&probe)
                    .is_ok_and(|text| text.len() <= DAEMON_WS_MAX_MESSAGE_BYTES);
                if !fits {
                    return Err("history_incomplete");
                }
                let json = serde_json::to_string(&event).map_err(|_| "history_incomplete")?;
                jsons.push(json);
            }
            match self.store.replace_request_buffered_events(
                &session.clowder_session_id,
                request_id,
                &jsons,
            ) {
                Ok(Some(rows)) => Ok(rows),
                Ok(None) | Err(_) => Err("buffer_truncated"),
            }
        }
        .await;
        if ephemeral {
            adapter.shutdown().await;
        }
        outcome
    }

    async fn sync_one_session(
        &self,
        cursor: &ChatSyncSessionCursor,
        sender: &OutboundSender,
        expected_generation: Option<u64>,
        connection_generation: u64,
        round_start_high_water: i64,
        max_sent_seq: &mut i64,
    ) -> Option<ChatSyncSessionStatus> {
        let last_seq = i64::try_from(cursor.last_daemon_seq).unwrap_or(0);
        // `last_daemon_seq` is a Server replay cursor only. It never confirms
        // or deletes local rows because the Server may have missed lower events.
        if last_seq > *max_sent_seq {
            *max_sent_seq = last_seq;
        }
        let (truncated, needs_review) = self
            .store
            .session_buffer_flags(&cursor.session_id)
            .unwrap_or((true, true));
        let buffered = self
            .store
            .unacked_events_for_session(&cursor.session_id, round_start_high_water)
            .unwrap_or_default();
        let local_session = self.store.find_session(&cursor.session_id).ok().flatten();
        let verification_request_id = cursor
            .unverified_request_id
            .as_deref()
            .or(cursor.active_request_id.as_deref());
        let is_active_in_memory = match verification_request_id {
            Some(req_id) => self
                .active_requests
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(&ActiveRequestKey {
                    session_id: cursor.session_id.clone(),
                    request_id: req_id.to_owned(),
                }),
            None => false,
        };
        let active_interactions = {
            let pending = self.pending_interactions.lock().await;
            let mut ids: Vec<String> = pending
                .iter()
                .filter(|(key, entry)| key.session_id == cursor.session_id && !entry.claimed)
                .map(|(_, entry)| entry.interaction_id.clone())
                .collect();
            ids.sort();
            ids.dedup();
            ids
        };

        let Some(local_session) = local_session else {
            if !self
                .send_buffered_as_batches(
                    sender,
                    expected_generation,
                    connection_generation,
                    &buffered,
                    max_sent_seq,
                    None,
                )
                .await
            {
                return None;
            }
            if cursor.has_accepted_request || cursor.active_request_id.is_some() {
                return Some(ChatSyncSessionStatus {
                    session_id: cursor.session_id.clone(),
                    state: ChatSyncSessionState::NeedsVerification,
                    reason: Some("session_mapping_missing".to_owned()),
                    unverified_request_id: cursor.active_request_id.clone(),
                    active_interactions: Vec::new(),
                    interactions: Vec::new(),
                    supports_interrupt: false,
                    capabilities: None,
                });
            }
            return Some(ChatSyncSessionStatus {
                session_id: cursor.session_id.clone(),
                state: ChatSyncSessionState::Synced,
                reason: None,
                unverified_request_id: None,
                active_interactions: Vec::new(),
                interactions: Vec::new(),
                supports_interrupt: false,
                capabilities: None,
            });
        };

        let (interactions, supports_interrupt, capabilities) =
            self.session_instance_capabilities(&local_session);
        let buffer_has_terminal_for_active =
            cursor.active_request_id.as_deref().is_some_and(|id| {
                buffered.iter().any(|row| {
                    row.request_id == id
                        && matches!(
                            serde_json::from_str::<ChatEventData>(&row.event_json),
                            Ok(ChatEventData::Terminal { .. })
                        )
                })
            });

        // Clean incremental replay: buffer not truncated and any open request
        // is either still live in memory or already terminated in the buffer.
        if !truncated
            && !needs_review
            && (cursor.unverified_request_id.is_none() && cursor.active_request_id.is_none()
                || is_active_in_memory
                || (cursor.unverified_request_id.is_none() && buffer_has_terminal_for_active))
        {
            if !self
                .send_buffered_as_batches(
                    sender,
                    expected_generation,
                    connection_generation,
                    &buffered,
                    max_sent_seq,
                    None,
                )
                .await
            {
                return None;
            }
            return Some(ChatSyncSessionStatus {
                session_id: cursor.session_id.clone(),
                state: ChatSyncSessionState::Synced,
                reason: None,
                unverified_request_id: None,
                active_interactions,
                interactions,
                supports_interrupt,
                capabilities,
            });
        }

        // Truncated while turn is still actively executing in this Daemon:
        // keep live turn running, replay remaining unacked rows, and flag the
        // session for verification without prematurely terminating the turn.
        if is_active_in_memory {
            if !self
                .send_buffered_as_batches(
                    sender,
                    expected_generation,
                    connection_generation,
                    &buffered,
                    max_sent_seq,
                    None,
                )
                .await
            {
                return None;
            }
            return Some(ChatSyncSessionStatus {
                session_id: cursor.session_id.clone(),
                state: ChatSyncSessionState::NeedsVerification,
                reason: Some("buffer_truncated".to_owned()),
                unverified_request_id: None,
                active_interactions,
                interactions,
                supports_interrupt,
                capabilities: None,
            });
        }

        // Truncated or Daemon restarted with an unconfirmed active request:
        // attempt conservative OpenCode history snapshot verification first.
        if let Some(req_id) = verification_request_id {
            // Replay any unacked events belonging to earlier completed requests
            // first so nothing unrelated is dropped.
            let other_events: Vec<BufferedEventRow> = buffered
                .iter()
                .filter(|row| row.request_id != req_id)
                .cloned()
                .collect();
            if !self
                .send_buffered_as_batches(
                    sender,
                    expected_generation,
                    connection_generation,
                    &other_events,
                    max_sent_seq,
                    None,
                )
                .await
            {
                return None;
            }
            let turn_handle = self
                .store
                .find_request(req_id)
                .ok()
                .flatten()
                .filter(|row| {
                    row.bot_memory == local_session.bot_memory
                        && row.clowder_session_id == local_session.clowder_session_id
                })
                .and_then(|row| row.inbox_id)
                .map(NativeTurnHandle::new);
            if let Some(turn_handle) = turn_handle {
                match self
                    .verify_turn_via_snapshot(&local_session, req_id, &turn_handle)
                    .await
                {
                    Ok(snapshot_rows) => {
                        if !self
                            .send_buffered_as_batches(
                                sender,
                                expected_generation,
                                connection_generation,
                                &snapshot_rows,
                                max_sent_seq,
                                Some(req_id),
                            )
                            .await
                        {
                            return None;
                        }
                        return Some(ChatSyncSessionStatus {
                            session_id: cursor.session_id.clone(),
                            state: ChatSyncSessionState::Synced,
                            reason: None,
                            // On Synced this field is a proof token for the
                            // specific recovery request verified by snapshot.
                            unverified_request_id: Some(req_id.to_owned()),
                            active_interactions: Vec::new(),
                            interactions,
                            supports_interrupt,
                            capabilities,
                        });
                    }
                    Err(reason) => {
                        // Do not replay partial/truncated events that might
                        // carry an unconfirmed terminal; conservatively mark
                        // needs_verification.
                        if !truncated && !needs_review {
                            let non_terminal_pre_crash: Vec<BufferedEventRow> = buffered
                                .iter()
                                .filter(|row| {
                                    row.request_id == req_id
                                        && !matches!(
                                            serde_json::from_str::<ChatEventData>(&row.event_json),
                                            Ok(ChatEventData::Terminal { .. })
                                        )
                                })
                                .cloned()
                                .collect();
                            if !self
                                .send_buffered_as_batches(
                                    sender,
                                    expected_generation,
                                    connection_generation,
                                    &non_terminal_pre_crash,
                                    max_sent_seq,
                                    None,
                                )
                                .await
                            {
                                return None;
                            }
                        }
                        return Some(ChatSyncSessionStatus {
                            session_id: cursor.session_id.clone(),
                            state: ChatSyncSessionState::NeedsVerification,
                            reason: Some(reason.to_owned()),
                            unverified_request_id: Some(req_id.to_owned()),
                            active_interactions: Vec::new(),
                            interactions,
                            supports_interrupt,
                            capabilities: None,
                        });
                    }
                }
            }
            let reason = if truncated || needs_review {
                "buffer_truncated"
            } else {
                "daemon_restarted"
            };
            return Some(ChatSyncSessionStatus {
                session_id: cursor.session_id.clone(),
                state: ChatSyncSessionState::NeedsVerification,
                reason: Some(reason.to_owned()),
                unverified_request_id: Some(req_id.to_owned()),
                active_interactions: Vec::new(),
                interactions,
                supports_interrupt,
                capabilities: None,
            });
        }

        // No open request on Server, but local buffer had a sticky truncation flag.
        if !self
            .send_buffered_as_batches(
                sender,
                expected_generation,
                connection_generation,
                &buffered,
                max_sent_seq,
                None,
            )
            .await
        {
            return None;
        }
        Some(ChatSyncSessionStatus {
            session_id: cursor.session_id.clone(),
            state: ChatSyncSessionState::NeedsVerification,
            reason: Some("buffer_truncated".to_owned()),
            unverified_request_id: None,
            active_interactions,
            interactions,
            supports_interrupt,
            capabilities: None,
        })
    }

    async fn handle_sync_request_inner(
        &self,
        request: ChatSyncRequest,
        sender: OutboundSender,
        expected_generation: Option<u64>,
    ) {
        let _sync_guard = self.sync_lock.lock().await;
        if self.shutting_down.load(Ordering::SeqCst)
            || !self.is_outbound_generation_current(expected_generation)
        {
            return;
        }
        let Some(actual) = self.actual_account.as_deref() else {
            return;
        };
        if self.account_error.is_some()
            || !validate_chat_sync_request(&request)
            || request.environment_id != self.environment_id
            || request.expected_system_account != self.paired_system_account
            || self.paired_system_account != actual
        {
            return;
        }
        let (round_id, chunk_index, chunk_count, final_chunk) = (
            request.sync_round_id.clone(),
            request.chunk_index,
            request.chunk_count,
            request.final_chunk,
        );
        let capture_high_water = {
            let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
            if expected_generation.is_some_and(|generation| outbound.generation != generation) {
                return;
            }
            if let Some(current_server_gen) = outbound.server_generation {
                if current_server_gen != request.connection_generation {
                    return;
                }
            } else {
                outbound.server_generation = Some(request.connection_generation);
            }
            outbound.syncing = true;
            match (round_id.as_deref(), chunk_index, chunk_count, final_chunk) {
                (Some(round_id), Some(index), Some(count), Some(_)) => {
                    if index == 0 {
                        outbound.sync_round_id = Some(round_id.to_owned());
                        outbound.sync_chunk_count = count;
                        outbound.sync_next_chunk = 0;
                        outbound.sync_statuses.clear();
                        outbound.sync_max_sent_seq = 0;
                        outbound.sync_start_high_water_seq = None;
                        outbound.sync_sent_event_ids.clear();
                    }
                    if outbound.sync_round_id.as_deref() != Some(round_id)
                        || outbound.sync_chunk_count != count
                        || outbound.sync_next_chunk != index
                    {
                        return;
                    }
                    index == 0
                }
                (None, None, None, None) => {
                    outbound.sync_start_high_water_seq = None;
                    outbound.sync_sent_event_ids.clear();
                    true
                }
                _ => return,
            }
        };

        // `syncing` is armed before this synchronous store snapshot. No await
        // occurs between the barrier and the high-water capture.
        if capture_high_water {
            let Ok(high_water) = self.store.round_start_high_water() else {
                // Keep the generation fail-closed. The barrier remains armed
                // and a later chunk cannot continue without a fresh capture.
                return;
            };
            let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
            outbound.sync_start_high_water_seq = Some(high_water);
        }

        let mut max_sent_seq = self
            .outbound
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sync_max_sent_seq;
        let round_start_high_water = self
            .outbound
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sync_start_high_water_seq;
        let Some(round_start_high_water) = round_start_high_water else {
            // A failed chunk-0 capture must not be treated as high-water 0.
            // Only a new chunk-0 or non-chunked request may retry capture.
            return;
        };
        let mut statuses = Vec::with_capacity(request.sessions.len());
        for cursor in &request.sessions {
            let Some(status) = self
                .sync_one_session(
                    cursor,
                    &sender,
                    expected_generation,
                    request.connection_generation,
                    round_start_high_water,
                    &mut max_sent_seq,
                )
                .await
            else {
                return;
            };
            statuses.push(status);
        }

        let is_final = final_chunk.unwrap_or(true);
        let statuses = if round_id.is_some() {
            let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
            outbound.sync_max_sent_seq = max_sent_seq;
            outbound.sync_next_chunk = outbound.sync_next_chunk.saturating_add(1);
            statuses
        } else {
            statuses
        };
        let done = ChatSyncDone {
            message_type: CHAT_SYNC_DONE_TYPE.to_owned(),
            environment_id: self.environment_id.clone(),
            connection_generation: request.connection_generation,
            expected_system_account: self.paired_system_account.clone(),
            sessions: statuses,
        };
        let Ok(done_serialized) = serde_json::to_string(&done) else {
            return;
        };
        if !self.is_outbound_generation_current(expected_generation)
            || !sender.send(Message::Text(done_serialized.into())).await
        {
            return;
        }
        if !is_final {
            // This is an explicit per-chunk completion. The FIFO barrier stays
            // armed and the next chunk must arrive before live events drain.
            return;
        }

        // Atomically drain any live events persisted during sync in ascending
        // `daemon_seq` order before releasing the `syncing` barrier, keeping
        // the strict `store.conn -> outbound` lock order with `persist_and_deliver`.
        let mut drained_event_ids = HashSet::new();
        loop {
            let excluded_event_ids = self
                .outbound
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .sync_sent_event_ids
                .clone();
            let mut excluded_event_ids = excluded_event_ids;
            excluded_event_ids.extend(drained_event_ids.iter().cloned());
            let remaining = self.store.finish_sync_if_drained(
                round_start_high_water,
                &excluded_event_ids,
                || {
                    let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
                    if expected_generation
                        .is_none_or(|generation| outbound.generation == generation)
                    {
                        outbound.syncing = false;
                        outbound.live_gap = false;
                        outbound.sync_round_id = None;
                        outbound.sync_chunk_count = 0;
                        outbound.sync_next_chunk = 0;
                        outbound.sync_max_sent_seq = 0;
                        outbound.sync_start_high_water_seq = None;
                        outbound.sync_sent_event_ids.clear();
                        if max_sent_seq > outbound.max_enqueued_seq {
                            outbound.max_enqueued_seq = max_sent_seq;
                        }
                    }
                },
            );
            match remaining {
                Ok(rows) if rows.is_empty() => break,
                Ok(rows) => {
                    for row in rows {
                        drained_event_ids.insert(row.event_id.clone());
                        if !self.is_outbound_generation_current(expected_generation) {
                            return;
                        }
                        if row.daemon_seq > max_sent_seq {
                            max_sent_seq = row.daemon_seq;
                        }
                        let Ok(event) = serde_json::from_str::<ChatEventData>(&row.event_json)
                        else {
                            continue;
                        };
                        let Ok(daemon_seq) = u64::try_from(row.daemon_seq) else {
                            continue;
                        };
                        let frame = ChatEventFrame {
                            message_type: CHAT_EVENT_TYPE.to_owned(),
                            request_id: row.request_id,
                            environment_id: self.environment_id.clone(),
                            session_id: row.session_id,
                            event_id: Some(row.event_id),
                            daemon_seq: Some(daemon_seq),
                            event,
                        };
                        if let Ok(serialized) = serde_json::to_string(&frame)
                            && serialized.len() <= DAEMON_WS_MAX_MESSAGE_BYTES
                            && !sender.send(Message::Text(serialized.into())).await
                        {
                            return;
                        }
                    }
                }
                Err(_) => break,
            }
        }
    }

    fn spawn_request_task(
        self: &std::sync::Arc<Self>,
        operation: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let id = self.next_request_task.fetch_add(1, Ordering::Relaxed);
        let mut tasks = self.request_tasks.lock().unwrap_or_else(|p| p.into_inner());
        tasks.retain(|_, task| !task.is_finished());
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let service = std::sync::Arc::clone(self);
        let task = tokio::spawn(async move {
            operation.await;
            service
                .request_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id);
        });
        tasks.insert(id, task.abort_handle());
    }

    /// Terminal process/environment shutdown, never used for a transient WSS
    /// reconnect. Abort service-owned work and perform bounded shutdown on
    /// every cached adapter so no child process can outlive revocation or a
    /// fatal connection failure.
    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        {
            let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
            outbound.replies = None;
            outbound.server_generation = None;
            outbound.managed = true;
        }
        self.instance_capabilities.clear_all();
        let tasks: Vec<tokio::task::AbortHandle> = {
            let turns = self.turn_tasks.lock().unwrap_or_else(|p| p.into_inner());
            let requests = self.request_tasks.lock().unwrap_or_else(|p| p.into_inner());
            turns.values().chain(requests.values()).cloned().collect()
        };
        for task in &tasks {
            task.abort();
        }
        while tasks.iter().any(|task| !task.is_finished()) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.turn_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.request_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.active_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.pending_interactions.lock().await.clear();
        let rollbacks = {
            let mut tasks = self
                .delegation_rollbacks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *tasks)
        };
        while rollbacks.iter().any(|task| !task.is_finished()) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let adapters: Vec<std::sync::Arc<dyn AgentAdapter>> = self
            .adapters
            .lock()
            .await
            .drain()
            .map(|(_, adapter)| adapter)
            .collect();
        for adapter in adapters {
            adapter.shutdown().await;
        }
    }

    /// Build a `ChatAck`. The tri-state projection describes only the bound
    /// instance/session of this submission, only on success, and only while the
    /// Server generation is known; `!ok` frames omit it.
    fn ack_frame(&self, submit: &ChatSubmit, ok: bool, error: Option<&str>) -> ChatAck {
        let (interactions, supports_interrupt, capabilities) = if ok {
            let confirmed_instance = self
                .instance_capabilities
                .get_instance_current(&submit.instance_id)
                .is_some();
            let effective = self
                .instance_capabilities
                .effective_for_session_current(&submit.instance_id, &submit.session_id);
            let projection = match (
                confirmed_instance,
                self.instance_capabilities.server_generation(),
            ) {
                (true, Some(generation)) => {
                    let tool = self
                        .definitions
                        .iter()
                        .find(|def| def.id == submit.instance_id)
                        .map(|def| def.tool.as_str())
                        .unwrap_or(crate::opencode::TOOL_OPENCODE);
                    Some(project_capabilities(
                        tool,
                        &submit.instance_id,
                        generation,
                        &effective,
                        CapabilitySource::AdapterProjection,
                    ))
                }
                _ => None,
            };
            (
                effective.interactions,
                effective.supports_interrupt,
                projection,
            )
        } else {
            (Vec::new(), false, None)
        };
        ChatAck {
            message_type: CHAT_ACK_TYPE.to_owned(),
            request_id: submit.request_id.clone(),
            environment_id: self.environment_id.clone(),
            session_id: submit.session_id.clone(),
            ok,
            error: error.map(str::to_owned),
            interactions,
            supports_interrupt,
            capabilities,
        }
    }

    fn send_ack(&self, replies: &mpsc::UnboundedSender<Message>, ack: ChatAck) {
        if let Ok(serialized) = serde_json::to_string(&ack) {
            let _ = replies.send(Message::Text(serialized.into()));
        }
    }

    fn persist_and_deliver(&self, frame: &ChatEventFrame) -> PersistDelivery {
        // Check worst-case encoded size (with maximum decimal digits for
        // daemon_seq/event_id) before persisting so an oversized event never
        // lands in SQLite.
        let worst_case = ChatEventFrame {
            message_type: frame.message_type.clone(),
            request_id: frame.request_id.clone(),
            environment_id: frame.environment_id.clone(),
            session_id: frame.session_id.clone(),
            event_id: Some(format!("{}:{}", frame.request_id, i64::MAX)),
            daemon_seq: Some(i64::MAX as u64),
            event: frame.event.clone(),
        };
        let Ok(worst_serialized) = serde_json::to_string(&worst_case) else {
            return PersistDelivery::WireRejected;
        };
        if worst_serialized.len() > DAEMON_WS_MAX_MESSAGE_BYTES {
            return PersistDelivery::WireRejected;
        }
        let Ok(event_json) = serde_json::to_string(&frame.event) else {
            return PersistDelivery::WireRejected;
        };
        let delivered = self.store.append_event_and_deliver(
            &frame.session_id,
            &frame.request_id,
            &event_json,
            |sequence, event_id| {
                let wire_frame = ChatEventFrame {
                    message_type: frame.message_type.clone(),
                    request_id: frame.request_id.clone(),
                    environment_id: frame.environment_id.clone(),
                    session_id: frame.session_id.clone(),
                    event_id: Some(event_id.to_owned()),
                    daemon_seq: u64::try_from(sequence).ok(),
                    event: frame.event.clone(),
                };
                let Ok(serialized) = serde_json::to_string(&wire_frame) else {
                    return;
                };
                if serialized.len() > DAEMON_WS_MAX_MESSAGE_BYTES {
                    return;
                }
                let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
                if outbound.syncing || outbound.live_gap || sequence <= outbound.max_enqueued_seq {
                    return;
                }
                if let Some(replies) = outbound.replies.as_ref() {
                    if replies.try_send(Message::Text(serialized.into())) {
                        outbound.max_enqueued_seq = sequence;
                    } else {
                        // A failed live try_send creates a gap on this socket;
                        // hold subsequent live frames in SQLite so Server never
                        // ACKs past a missing sequence number.
                        outbound.live_gap = true;
                    }
                }
            },
        );
        if !matches!(delivered, Ok(true)) {
            return PersistDelivery::StoreStopped;
        }
        PersistDelivery::Accepted
    }

    fn send_event(&self, submit: &ChatSubmit, event: ChatEventData) -> bool {
        if !matches!(
            event,
            ChatEventData::Status { .. }
                | ChatEventData::Delta { .. }
                | ChatEventData::Text { .. }
                | ChatEventData::Tool { .. }
                | ChatEventData::Permission { .. }
                | ChatEventData::Question { .. }
                | ChatEventData::Terminal { .. }
        ) {
            return false;
        }
        let mut frame = ChatEventFrame {
            message_type: CHAT_EVENT_TYPE.to_owned(),
            request_id: submit.request_id.clone(),
            environment_id: self.environment_id.clone(),
            session_id: submit.session_id.clone(),
            event_id: None,
            daemon_seq: None,
            event,
        };
        let oversized = match &frame.event {
            ChatEventData::Delta { delta: text, .. } | ChatEventData::Text { text, .. } => {
                text.len() > MAX_CHAT_EVENT_TEXT_BYTES
            }
            ChatEventData::Permission { .. } | ChatEventData::Question { .. } => {
                !validate_interaction_event(&frame.event)
            }
            _ => false,
        };
        if !oversized {
            match self.persist_and_deliver(&frame) {
                PersistDelivery::Accepted => return true,
                PersistDelivery::StoreStopped => return false,
                PersistDelivery::WireRejected => {}
            }
        }

        // Never enqueue an oversized frame or send a later success for a
        // response whose content the Server cannot persist. The omitted raw
        // content makes the durable buffer intentionally incomplete.
        let _ = self.store.mark_event_truncated(&submit.session_id);
        frame.event = ChatEventData::Terminal {
            status: "incomplete".to_owned(),
            error: Some("stream_error".to_owned()),
        };
        let _ = self.persist_and_deliver(&frame);
        false
    }

    fn request_row(
        submit: &ChatSubmit,
        native: Option<String>,
        now: i64,
        references_json: &str,
    ) -> RequestRow {
        RequestRow {
            bot_memory: submit.bot_memory.clone(),
            request_id: submit.request_id.clone(),
            clowder_session_id: submit.session_id.clone(),
            environment_id: submit.environment_id.clone(),
            instance_id: submit.instance_id.clone(),
            _native_session_id: native,
            inbox_id: None,
            directory: submit.directory.clone(),
            provider_id: submit.provider_id.clone(),
            model_id: submit.model_id.clone(),
            variant: submit.variant.clone(),
            text: submit.text.clone(),
            references_json: references_json.to_owned(),
            status: "pending".to_owned(),
            error: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[cfg(unix)]
    async fn verify_references_for_submit(
        &self,
        submit: &ChatSubmit,
        session: &SessionRow,
        references: &[clowder_protocol::ChatReference],
    ) -> Result<(), ReferenceVerifyError> {
        if references.is_empty() {
            return Ok(());
        }
        let actual = self.actual_account.as_deref();
        let Some(server_generation) = self.current_server_generation() else {
            return Err(ReferenceVerifyError::RequestConflict);
        };
        if server_generation == 0
            || self.account_error.is_some()
            || actual.is_none()
            || self.paired_system_account != actual.unwrap_or_default()
            || submit.session_id != session.clowder_session_id
            || submit.environment_id != session.environment_id
            || submit.instance_id != session.instance_id
            || submit.directory != session.directory
        {
            return Err(ReferenceVerifyError::RequestConflict);
        }
        for reference in references {
            if clowder_protocol::validate_chat_reference(reference).is_err() {
                return Err(ReferenceVerifyError::InvalidRequest);
            }
            // validate_chat_reference above already enforces the protocol's
            // opaque account format; do not duplicate that rule here.
            let binding = &reference.binding;
            if binding.session_id != submit.session_id
                || binding.environment_id != submit.environment_id
                || binding.instance_id != submit.instance_id
                || binding.system_account != self.paired_system_account
                || binding.system_account != actual.unwrap_or_default()
                || binding.connection_generation != server_generation
                || binding.root != submit.directory
                || submit.directory != session.directory
            {
                return Err(ReferenceVerifyError::RequestConflict);
            }
        }
        let deadline = tokio::time::Instant::now() + self.reference_verify_budget;
        let result: Result<(), ReferenceVerifyError> = async {
            for reference in references {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(ReferenceVerifyError::QueryFailed);
                }
                match reference.kind {
                    clowder_protocol::ReferenceKind::File => {
                        self.reference_engine
                            .verify_file_reference(
                                &submit.instance_id,
                                &submit.session_id,
                                Path::new(&submit.directory),
                                &reference.path,
                                &reference.digest,
                                remaining,
                            )
                            .await?
                    }
                    clowder_protocol::ReferenceKind::Diff => {
                        let Some(scope) = reference.diff_scope else {
                            return Err(ReferenceVerifyError::InvalidRequest);
                        };
                        let Some(baseline) = reference.baseline.as_deref() else {
                            return Err(ReferenceVerifyError::InvalidRequest);
                        };
                        if baseline != scope.baseline_str() {
                            return Err(ReferenceVerifyError::InvalidRequest);
                        }
                        self.reference_engine
                            .verify_diff_reference(
                                &submit.instance_id,
                                &submit.session_id,
                                Path::new(&submit.directory),
                                scope,
                                &reference.path,
                                baseline,
                                &reference.digest,
                                remaining,
                            )
                            .await?
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            eprintln!(
                "chat reference verification rejected ({})",
                error.ack_code()
            );
        }
        result
    }

    fn validate_identity(&self, submit: &ChatSubmit) -> Result<(), &'static str> {
        #[cfg(windows)]
        if !submit.references.is_empty()
            || submit.bot_prompt.is_some()
            || submit.bot_memory.is_some()
            || submit.delegation_generation.is_some()
            || submit.variant.is_empty()
        {
            return Err("capability_unsupported");
        }
        if submit.message_type != CHAT_SUBMIT_TYPE
            || submit
                .bot_memory
                .as_ref()
                .is_some_and(|memory| !memory.is_valid() || submit.delegation_generation.is_some())
        {
            return Err("invalid_request");
        }
        if submit.environment_id != self.environment_id {
            return Err("environment_mismatch");
        }
        if let Some(error) = self.account_error {
            return Err(error);
        }
        let Some(expected) = submit.expected_system_account.as_deref() else {
            return Err("execution_account_mismatch");
        };
        let Some(actual) = self.actual_account.as_deref() else {
            return Err("execution_account_unavailable");
        };
        if expected != self.paired_system_account || self.paired_system_account != actual {
            return Err("execution_account_mismatch");
        }
        if !valid_request_id(&submit.request_id) || !valid_opaque(&submit.session_id, MAX_ID_CHARS)
        {
            return Err("invalid_request");
        }
        if let Some(generation) = submit.delegation_generation {
            if submit.allow_create_session {
                return Err("invalid_request");
            }
            if self.current_server_generation() != Some(generation) {
                return Err("request_conflict");
            }
        }
        Ok(())
    }

    fn adopt_bound_session<'a>(
        &self,
        adapter: &'a dyn AgentAdapter,
        session_id: &str,
        request: SessionAdoptRequest,
    ) -> crate::adapter::AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
        // The mapping is seeded by child execution or by a generation-bound
        // supplement. A caller-controlled request ID never identifies a child.
        let delegated = request.model.variant.is_empty()
            || self
                .delegation_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(session_id)
                .is_some_and(|id| id == &request.native_session_id);
        if delegated {
            adapter.adopt_delegation_session(DelegationSessionRequest(request))
        } else {
            adapter.adopt_session(request)
        }
    }

    fn validate_binding_fields(&self, submit: &ChatSubmit) -> Result<(), &'static str> {
        if !clowder_protocol::is_valid_instance_id(&submit.instance_id)
            || !valid_directory(&submit.directory)
            || !valid_model_label(&submit.provider_id, 256)
            || !valid_model_label(&submit.model_id, 256)
            || submit.text.trim().is_empty()
            || submit.text.len() > MAX_TEXT_BYTES
            || submit.text.contains('\0')
            || submit
                .bot_prompt
                .as_deref()
                .is_some_and(|prompt| !clowder_protocol::valid_bot_prompt(prompt))
        {
            return Err("invalid_request");
        }
        // Materialized supplements carry the original child binding. Only
        // delegation can create an empty-variant session. The full binding
        // is checked again under the session lock before adoption.
        if submit.variant.is_empty() && !submit.allow_create_session {
            let session = self
                .store
                .find_session(&submit.session_id)
                .map_err(|_| "query_failed")?;
            if !session.is_some_and(|row| row.variant.is_empty()) {
                return Err("invalid_request");
            }
        } else if !valid_model_label(&submit.variant, 128) {
            return Err("invalid_request");
        }
        Ok(())
    }

    fn validate_local_target(
        &self,
        submit: &ChatSubmit,
    ) -> Result<(InstanceDef, PathBuf, ModelSelection), &'static str> {
        let Some(actual) = self.actual_account.as_deref() else {
            return Err("execution_account_unavailable");
        };
        let Some(def) = self
            .definitions
            .iter()
            .find(|item| item.id == submit.instance_id)
            .cloned()
        else {
            return Err("instance_not_found");
        };
        if def
            .system_account
            .as_deref()
            .is_some_and(|account| account != actual)
        {
            return Err("account_mismatch");
        }
        let Some(factory) = self.adapter_registry.get(&def.tool) else {
            return Err("tool_unavailable");
        };
        if submit.bot_memory.is_some() && !factory.supports_bot_memory(&def) {
            return Err("capability_unsupported");
        }
        if submit.bot_prompt.as_deref().is_some_and(|s| !s.is_empty())
            && !factory.supports_bot_prompt(&def)
        {
            return Err("capability_unsupported");
        }
        let model = ModelSelection::new(
            submit.provider_id.clone(),
            submit.model_id.clone(),
            submit.variant.clone(),
        );
        let canonical = match factory.validate_directory(&def, Path::new(&submit.directory)) {
            Ok(path) => path,
            Err(AdapterError::InvalidDirectory(_)) => return Err("invalid_directory"),
            Err(_) => return Err("query_failed"),
        };
        let Some(canonical_text) = canonical.to_str() else {
            return Err("invalid_directory");
        };
        if canonical_text != submit.directory {
            return Err("invalid_directory");
        }
        Ok((def, canonical, model))
    }

    async fn adapter_launch_lock(&self, key: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.adapter_launch_locks.lock().await;
        let entry = locks
            .entry(key.to_owned())
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())));
        std::sync::Arc::clone(entry)
    }

    async fn adapter_for(
        &self,
        def: &InstanceDef,
        model: &ModelSelection,
        session_id: Option<&str>,
        launch_options: &AdapterLaunchOptions,
    ) -> Result<(std::sync::Arc<dyn AgentAdapter>, bool), AdapterError> {
        let (adapter, ephemeral, _) = self
            .acquire_adapter(def, model, session_id, launch_options)
            .await?;
        if adapter.bot_memory() != launch_options.bot_memory.as_ref() {
            return Err(AdapterError::SessionBindingChanged(
                "Bot memory binding changed".into(),
            ));
        }
        Ok((adapter, ephemeral))
    }

    /// The key is returned only if this acquisition inserted the cache entry.
    async fn acquire_adapter(
        &self,
        def: &InstanceDef,
        model: &ModelSelection,
        session_id: Option<&str>,
        launch_options: &AdapterLaunchOptions,
    ) -> Result<(std::sync::Arc<dyn AgentAdapter>, bool, Option<String>), AdapterError> {
        let factory = self
            .adapter_registry
            .get(&def.tool)
            .ok_or_else(|| AdapterError::Unsupported(format!("unknown tool {}", def.tool)))?;
        if launch_options.bot_memory.is_some() && !factory.supports_bot_memory(def) {
            return Err(AdapterError::Unsupported("Bot memory unavailable".into()));
        }
        if factory.process_policy() == ProcessLifecyclePolicy::PerTurn {
            let launched = factory
                .launch(AdapterLaunchRequest {
                    def,
                    purpose: AdapterPurpose::Chat,
                    model: Some(model),
                    session_id,
                    launch_options,
                })
                .await?;
            return Ok((launched, true, None));
        }
        let key = factory.adapter_cache_key(def, AdapterPurpose::Chat, Some(model), session_id);
        {
            let adapters = self.adapters.lock().await;
            if let Some(existing) = adapters.get(&key)
                && !existing.process_exited()
            {
                return Ok((std::sync::Arc::clone(existing), false, None));
            }
        }
        // Launch per factory-determined cache key so distinct keys may start
        // concurrently while the same key is serialized and reused.
        let launch_lock = self.adapter_launch_lock(&key).await;
        let _launch_guard = launch_lock.lock().await;
        let dead = {
            let mut adapters = self.adapters.lock().await;
            if let Some(existing) = adapters.get(&key) {
                if !existing.process_exited() {
                    return Ok((std::sync::Arc::clone(existing), false, None));
                }
                adapters.remove(&key)
            } else {
                None
            }
        };
        if let Some(dead) = dead {
            dead.shutdown().await;
        }
        let adapter = factory
            .launch(AdapterLaunchRequest {
                def,
                purpose: AdapterPurpose::Chat,
                model: Some(model),
                session_id,
                launch_options,
            })
            .await?;
        let mut adapters = self.adapters.lock().await;
        if let Some(existing) = adapters.get(&key)
            && !existing.process_exited()
        {
            let existing = std::sync::Arc::clone(existing);
            drop(adapters);
            adapter.shutdown().await;
            return Ok((existing, false, None));
        }
        adapters.insert(key.clone(), std::sync::Arc::clone(&adapter));
        Ok((adapter, false, Some(key)))
    }

    async fn session_lock(&self, session_id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.session_locks.lock().await;
        let entry = locks
            .entry(session_id.to_owned())
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())));
        std::sync::Arc::clone(entry)
    }

    async fn native_turn_lock(
        &self,
        instance_id: &str,
        native_session_id: &str,
    ) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let key = format!("{instance_id}\0{native_session_id}");
        let mut locks = self.native_turn_locks.lock().await;
        let entry = locks
            .entry(key)
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())));
        std::sync::Arc::clone(entry)
    }

    async fn interaction_lock(
        &self,
        native_session_id: &str,
    ) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.interaction_locks.lock().await;
        locks
            .entry(native_session_id.to_owned())
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn register_pending_interaction(
        &self,
        key: PendingInteractionKey,
        interaction: PendingInteraction,
    ) {
        self.pending_interactions
            .lock()
            .await
            .entry(key)
            .or_insert(interaction);
    }

    async fn remove_pending_interaction(&self, key: &PendingInteractionKey) {
        self.pending_interactions.lock().await.remove(key);
    }

    async fn clear_request_interactions(&self, key: &ActiveRequestKey) {
        self.pending_interactions
            .lock()
            .await
            .retain(|pending_key, _| {
                pending_key.session_id != key.session_id || pending_key.request_id != key.request_id
            });
    }

    async fn clear_active_request(&self, key: &ActiveRequestKey) {
        let removed = self
            .active_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(key);
        if let Some(active) = removed {
            active.interrupt_gate.close_external();
            active.adapter_tx.send_if_modified(|value| {
                if value.is_none() {
                    *value = Some(None);
                    true
                } else {
                    false
                }
            });
        }
        self.clear_request_interactions(key).await;
    }

    fn insert_active_request_placeholder(
        &self,
        environment_id: String,
        instance_id: String,
        native_session_id: String,
        key: ActiveRequestKey,
        is_delegation: bool,
    ) -> tokio::sync::watch::Sender<AdapterResolution> {
        let (adapter_tx, adapter_rx) = tokio::sync::watch::channel(None);
        self.active_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                key,
                ActiveRequest {
                    environment_id,
                    instance_id,
                    native_session_id,
                    adapter: adapter_rx,
                    adapter_tx: adapter_tx.clone(),
                    interrupt_gate: std::sync::Arc::new(TurnInterruptGate::new(is_delegation)),
                    #[cfg(unix)]
                    cancel_requested: std::sync::Arc::new(AtomicBool::new(false)),
                },
            );
        adapter_tx
    }

    fn register_active_request_placeholder_with_kind(
        &self,
        environment_id: String,
        instance_id: String,
        native_session_id: String,
        session_id: String,
        request_id: String,
        is_delegation: bool,
    ) -> ActiveRequestCleanupGuard {
        let key = ActiveRequestKey {
            session_id,
            request_id,
        };
        let ready_tx = self.insert_active_request_placeholder(
            environment_id,
            instance_id,
            native_session_id,
            key.clone(),
            is_delegation,
        );
        ActiveRequestCleanupGuard::new(std::sync::Arc::clone(&self.active_requests), key, ready_tx)
    }

    fn register_active_request_placeholder(
        &self,
        environment_id: String,
        instance_id: String,
        native_session_id: String,
        session_id: String,
        request_id: String,
    ) -> ActiveRequestCleanupGuard {
        self.register_active_request_placeholder_with_kind(
            environment_id,
            instance_id,
            native_session_id,
            session_id,
            request_id,
            false,
        )
    }

    /// Reserve a child request before its submit ACK is visible and return an
    /// RAII cleanup guard covering ACK, initial Status, lock wait and turn
    /// execution. The turn runner adopts this exact guard and readiness channel.
    #[cfg(unix)]
    pub(crate) fn register_delegation_child_active(
        &self,
        environment_id: String,
        instance_id: String,
        native_session_id: String,
        session_id: String,
        request_id: String,
    ) -> ActiveRequestCleanupGuard {
        self.register_active_request_placeholder_with_kind(
            environment_id,
            instance_id,
            native_session_id,
            session_id,
            request_id,
            true,
        )
    }

    fn interaction_ack(
        &self,
        reply: &ChatInteractionReply,
        outcome: InteractionOutcome,
    ) -> ChatInteractionAck {
        ChatInteractionAck {
            message_type: CHAT_INTERACTION_ACK_TYPE.to_owned(),
            interaction_id: reply.interaction_id.clone(),
            request_id: reply.request_id.clone(),
            session_id: reply.session_id.clone(),
            environment_id: self.environment_id.clone(),
            expected_system_account: self.paired_system_account.clone(),
            kind: reply.kind,
            decision: reply.decision,
            ok: outcome == InteractionOutcome::Applied,
            outcome,
        }
    }

    fn send_interaction_ack(
        &self,
        replies: &mpsc::UnboundedSender<Message>,
        reply: &ChatInteractionReply,
        outcome: InteractionOutcome,
    ) {
        let ack = self.interaction_ack(reply, outcome);
        if let Ok(serialized) = serde_json::to_string(&ack) {
            let _ = replies.send(Message::Text(serialized.into()));
        }
    }

    fn map_interaction_error(error: &AdapterError) -> InteractionOutcome {
        match error {
            AdapterError::InteractionNotPending => InteractionOutcome::NotPending,
            AdapterError::Unsupported(_) => InteractionOutcome::Unsupported,
            AdapterError::LoginUnavailable(_) | AdapterError::SessionNotOwned(_) => {
                InteractionOutcome::Unauthorized
            }
            AdapterError::SessionBindingChanged(_) | AdapterError::Protocol(_) => {
                InteractionOutcome::Conflict
            }
            _ => InteractionOutcome::Failed,
        }
    }

    fn native_answer(
        answer: &std::collections::BTreeMap<String, InteractionAnswerValue>,
    ) -> serde_json::Map<String, serde_json::Value> {
        answer
            .iter()
            .map(|(key, value)| {
                let value = match value {
                    InteractionAnswerValue::Text(text) => serde_json::Value::String(text.clone()),
                    InteractionAnswerValue::Options(options) => serde_json::Value::Array(
                        options
                            .iter()
                            .map(|option| serde_json::Value::String(option.clone()))
                            .collect(),
                    ),
                };
                (key.clone(), value)
            })
            .collect()
    }

    fn validate_native_form_answer(
        form: &FormInfo,
        answer: &std::collections::BTreeMap<String, InteractionAnswerValue>,
    ) -> Result<(), InteractionOutcome> {
        if form
            .fields
            .iter()
            .any(|field| !matches!(field.kind.as_str(), "string" | "multiselect"))
        {
            return Err(InteractionOutcome::Unsupported);
        }
        for (key, value) in answer {
            let field = form
                .fields
                .iter()
                .find(|field| &field.key == key)
                .ok_or(InteractionOutcome::Conflict)?;
            match (field.kind.as_str(), value) {
                ("string", InteractionAnswerValue::Text(text)) => {
                    if !field.custom && !field.options.iter().any(|option| option.value == *text) {
                        return Err(InteractionOutcome::Conflict);
                    }
                }
                ("multiselect", InteractionAnswerValue::Options(options)) => {
                    if options.iter().any(|selected| {
                        !field.options.iter().any(|option| option.value == *selected)
                    }) {
                        return Err(InteractionOutcome::Conflict);
                    }
                }
                _ => return Err(InteractionOutcome::Unsupported),
            }
        }
        for field in &form.fields {
            let present = match answer.get(&field.key) {
                Some(InteractionAnswerValue::Text(text)) => !text.is_empty(),
                Some(InteractionAnswerValue::Options(options)) => !options.is_empty(),
                None => false,
            };
            if field.required && !present {
                return Err(InteractionOutcome::Conflict);
            }
        }
        Ok(())
    }

    async fn can_apply_interaction(
        &self,
        key: &PendingInteractionKey,
        active: &ActiveRequest,
        pending: &PendingInteraction,
    ) -> bool {
        let Some(cancel) = &pending.delegation_cancel else {
            return true;
        };
        let entries = self.pending_interactions.lock().await;
        #[cfg(unix)]
        if active.cancel_requested.load(Ordering::SeqCst) {
            return false;
        }
        let caps = self
            .instance_capabilities
            .effective_for_session_current(&active.instance_id, &key.session_id);
        let gate = active
            .interrupt_gate
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        !gate.external_closed
            && matches!(
                gate.state,
                TurnInterruptGateState::Idle(IdleInterruptState::NotStarted)
            )
            && !*cancel.borrow()
            && !self.shutting_down.load(Ordering::SeqCst)
            && entries.get(key).is_some_and(|entry| entry.claimed)
            && caps.supports_delegation
            && caps
                .interactions
                .iter()
                .any(|kind| kind == key.kind.as_str())
    }

    pub async fn handle_interaction(
        self: &std::sync::Arc<Self>,
        reply: ChatInteractionReply,
        replies: mpsc::UnboundedSender<Message>,
    ) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        if !validate_interaction_reply(&reply) {
            self.send_interaction_ack(&replies, &reply, InteractionOutcome::Conflict);
            return;
        }
        let Some(actual) = self.actual_account.as_deref() else {
            self.send_interaction_ack(&replies, &reply, InteractionOutcome::Unauthorized);
            return;
        };
        if self.account_error.is_some()
            || reply.environment_id != self.environment_id
            || reply.expected_system_account != self.paired_system_account
            || self.paired_system_account != actual
        {
            self.send_interaction_ack(&replies, &reply, InteractionOutcome::Unauthorized);
            return;
        }
        let active_key = ActiveRequestKey {
            session_id: reply.session_id.clone(),
            request_id: reply.request_id.clone(),
        };
        let active = self
            .active_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&active_key)
            .cloned();
        let Some(active) = active else {
            let outcome = if self
                .active_requests
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .keys()
                .any(|key| key.request_id == reply.request_id && key.session_id != reply.session_id)
            {
                InteractionOutcome::Unauthorized
            } else {
                InteractionOutcome::NotPending
            };
            self.send_interaction_ack(&replies, &reply, outcome);
            return;
        };
        if active.environment_id != reply.environment_id {
            self.send_interaction_ack(&replies, &reply, InteractionOutcome::Unauthorized);
            return;
        }
        let prefix = format!("{}:", reply.kind.as_str());
        let Some(item_id) = reply
            .interaction_id
            .strip_prefix(&prefix)
            .map(str::to_owned)
        else {
            self.send_interaction_ack(&replies, &reply, InteractionOutcome::Conflict);
            return;
        };
        let key = PendingInteractionKey {
            session_id: reply.session_id.clone(),
            request_id: reply.request_id.clone(),
            kind: reply.kind,
            item_id,
        };
        let interaction_lock = self.interaction_lock(&active.native_session_id).await;
        let _interaction_guard = interaction_lock.lock().await;
        if reply.kind == InteractionKind::Permission
            && reply.decision == InteractionDecision::Reject
            && reply.message.is_some()
            && !self
                .instance_capabilities
                .effective_for_session_current(&active.instance_id, &reply.session_id)
                .supports_permission_reject_message
        {
            // This is a local capability refusal. Do it before claiming the
            // interaction or asking the upstream adapter for its state, so a
            // caller can retry without creating a permanent claim conflict.
            self.send_interaction_ack(&replies, &reply, InteractionOutcome::Unsupported);
            return;
        }
        let pending = {
            let mut pending = self.pending_interactions.lock().await;
            let Some(entry) = pending.get_mut(&key) else {
                self.send_interaction_ack(&replies, &reply, InteractionOutcome::NotPending);
                return;
            };
            if entry.interaction_id != reply.interaction_id
                || entry.native_session_id != active.native_session_id
            {
                self.send_interaction_ack(&replies, &reply, InteractionOutcome::Unauthorized);
                return;
            }
            if entry.delegation_cancel.is_some() && reply.decision == InteractionDecision::Once {
                self.send_interaction_ack(&replies, &reply, InteractionOutcome::Unsupported);
                return;
            }
            if entry.claimed {
                self.send_interaction_ack(&replies, &reply, InteractionOutcome::Conflict);
                return;
            }
            entry.claimed = true;
            entry.clone()
        };

        let outcome = match (&reply.kind, &reply.decision, &pending.data) {
            (InteractionKind::Permission, decision, PendingInteractionData::Permission(local)) => {
                match pending
                    .adapter
                    .get_permission(&pending.native_session_id, &key.item_id)
                    .await
                {
                    Ok(upstream)
                        if upstream.id == key.item_id
                            && upstream.session_id == pending.native_session_id
                            && upstream.id == local.id
                            && (pending.delegation_cancel.is_none() || upstream == *local) =>
                    {
                        let decision = match decision {
                            InteractionDecision::Once => PermissionDecision::Once,
                            InteractionDecision::Reject => PermissionDecision::Reject,
                            _ => {
                                self.send_interaction_ack(
                                    &replies,
                                    &reply,
                                    InteractionOutcome::Unsupported,
                                );
                                return;
                            }
                        };
                        let operation = if pending.delegation_cancel.is_some() {
                            pending.adapter.apply_delegated_interaction(
                                DelegatedInteraction::Reject(local, reply.message.as_deref()),
                                Box::pin(self.can_apply_interaction(&key, &active, &pending)),
                            )
                        } else {
                            pending.adapter.reply_permission(
                                &pending.native_session_id,
                                &key.item_id,
                                decision,
                                reply.message.as_deref(),
                            )
                        };
                        match operation.await {
                            Ok(()) => InteractionOutcome::Applied,
                            Err(error) => Self::map_interaction_error(&error),
                        }
                    }
                    Ok(_) => InteractionOutcome::Conflict,
                    Err(error) => Self::map_interaction_error(&error),
                }
            }
            (
                InteractionKind::Question,
                InteractionDecision::Reply,
                PendingInteractionData::Form(local),
            ) => {
                let Some(answer) = reply.answer.as_ref() else {
                    self.send_interaction_ack(&replies, &reply, InteractionOutcome::Conflict);
                    return;
                };
                if let Err(outcome) = Self::validate_native_form_answer(local, answer) {
                    self.send_interaction_ack(&replies, &reply, outcome);
                    return;
                }
                match pending
                    .adapter
                    .get_form(&pending.native_session_id, &key.item_id)
                    .await
                {
                    Ok(detail)
                        if detail.info.id == key.item_id
                            && detail.info.session_id == pending.native_session_id
                            && detail.info.id == local.id
                            && matches!(detail.state, FormState::Pending)
                            && (pending.delegation_cancel.is_none() || detail.info == *local) =>
                    {
                        let answer = Self::native_answer(answer);
                        let operation = if pending.delegation_cancel.is_some() {
                            pending.adapter.apply_delegated_interaction(
                                DelegatedInteraction::Answer(local, answer),
                                Box::pin(self.can_apply_interaction(&key, &active, &pending)),
                            )
                        } else {
                            pending.adapter.reply_form(
                                &pending.native_session_id,
                                &key.item_id,
                                answer,
                            )
                        };
                        match operation.await {
                            Ok(()) => InteractionOutcome::Applied,
                            Err(error) => Self::map_interaction_error(&error),
                        }
                    }
                    Ok(_) => InteractionOutcome::NotPending,
                    Err(error) => Self::map_interaction_error(&error),
                }
            }
            (
                InteractionKind::Question,
                InteractionDecision::Cancel,
                PendingInteractionData::Form(local),
            ) => {
                match pending
                    .adapter
                    .get_form(&pending.native_session_id, &key.item_id)
                    .await
                {
                    Ok(detail)
                        if detail.info.id == key.item_id
                            && detail.info.session_id == pending.native_session_id
                            && detail.info.id == local.id
                            && matches!(detail.state, FormState::Pending)
                            && (pending.delegation_cancel.is_none() || detail.info == *local) =>
                    {
                        let operation = if pending.delegation_cancel.is_some() {
                            pending.adapter.apply_delegated_interaction(
                                DelegatedInteraction::Cancel(local, reply.message.as_deref()),
                                Box::pin(self.can_apply_interaction(&key, &active, &pending)),
                            )
                        } else {
                            pending.adapter.cancel_form(
                                &pending.native_session_id,
                                &key.item_id,
                                reply.message.as_deref(),
                            )
                        };
                        match operation.await {
                            Ok(()) => InteractionOutcome::Applied,
                            Err(error) => Self::map_interaction_error(&error),
                        }
                    }
                    Ok(_) => InteractionOutcome::NotPending,
                    Err(error) => Self::map_interaction_error(&error),
                }
            }
            _ => InteractionOutcome::Unsupported,
        };
        if outcome == InteractionOutcome::Applied || outcome == InteractionOutcome::NotPending {
            self.remove_pending_interaction(&key).await;
        }
        self.send_interaction_ack(&replies, &reply, outcome);
    }

    fn stop_ack(&self, stop: &ChatStop, outcome: StopOutcome) -> ChatStopAck {
        ChatStopAck {
            message_type: CHAT_STOP_ACK_TYPE.to_owned(),
            request_id: stop.request_id.clone(),
            session_id: stop.session_id.clone(),
            environment_id: stop.environment_id.clone(),
            connection_generation: stop.connection_generation,
            expected_system_account: stop.expected_system_account.clone(),
            ok: outcome == StopOutcome::Accepted,
            outcome,
        }
    }

    fn send_stop_ack(
        &self,
        replies: &mpsc::UnboundedSender<Message>,
        stop: &ChatStop,
        outcome: StopOutcome,
    ) {
        let ack = self.stop_ack(stop, outcome);
        if let Ok(serialized) = serde_json::to_string(&ack) {
            let _ = replies.send(Message::Text(serialized.into()));
        }
    }

    fn map_stop_error(error: &AdapterError) -> StopOutcome {
        match error {
            AdapterError::SessionNotOwned(_)
            | AdapterError::SessionBindingChanged(_)
            | AdapterError::Protocol(_) => StopOutcome::Conflict,
            AdapterError::RateLimited => StopOutcome::Failed,
            _ => StopOutcome::Failed,
        }
    }

    fn stop_outcome_from_attempt(outcome: InterruptAttemptOutcome) -> Option<StopOutcome> {
        match outcome {
            #[cfg(any(unix, test))]
            InterruptAttemptOutcome::RevertedBeforeCall => None,
            InterruptAttemptOutcome::Forwarded => Some(StopOutcome::Accepted),
            InterruptAttemptOutcome::NotActive => Some(StopOutcome::NotActive),
            InterruptAttemptOutcome::Failed(stop_outcome) => Some(stop_outcome),
            InterruptAttemptOutcome::OutcomeUnknown => Some(StopOutcome::Failed),
        }
    }

    pub async fn handle_stop(
        self: &std::sync::Arc<Self>,
        stop: ChatStop,
        replies: mpsc::UnboundedSender<Message>,
    ) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        if !validate_chat_stop(&stop) {
            self.send_stop_ack(&replies, &stop, StopOutcome::Conflict);
            return;
        }
        let Some(actual) = self.actual_account.as_deref() else {
            self.send_stop_ack(&replies, &stop, StopOutcome::Unauthorized);
            return;
        };
        if self.account_error.is_some()
            || stop.environment_id != self.environment_id
            || stop.expected_system_account != self.paired_system_account
            || self.paired_system_account != actual
        {
            self.send_stop_ack(&replies, &stop, StopOutcome::Unauthorized);
            return;
        }
        let active_key = ActiveRequestKey {
            session_id: stop.session_id.clone(),
            request_id: stop.request_id.clone(),
        };
        let active = self
            .active_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&active_key)
            .cloned();
        let Some(active) = active else {
            let outcome = if self
                .active_requests
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .keys()
                .any(|key| key.request_id == stop.request_id && key.session_id != stop.session_id)
            {
                StopOutcome::Unauthorized
            } else {
                StopOutcome::NotActive
            };
            self.send_stop_ack(&replies, &stop, outcome);
            return;
        };
        if active.environment_id != stop.environment_id {
            self.send_stop_ack(&replies, &stop, StopOutcome::Unauthorized);
            return;
        }
        // Bind this stop request to the current interrupt attempt epoch BEFORE
        // waiting on adapter readiness so concurrent readiness waiters share
        // that attempt's exact outcome instead of re-claiming after an
        // immediate failure or NotActive response.
        let stop_ticket = active.interrupt_gate.capture_external_stop_ticket();
        // The active request is registered before adapter resolution so a
        // stop frame racing a cold adapter launch never sees not_active; wait
        // for the launch + open_turn result before deciding whether the
        // interrupt can be forwarded with its opaque native turn handle.
        let mut adapter_rx = active.adapter.clone();
        let resolved_turn = loop {
            if let Some(resolved) = adapter_rx.borrow().clone() {
                break resolved;
            }
            if adapter_rx.changed().await.is_err() {
                break None;
            }
        };
        let Some(ActiveTurnHandle {
            adapter,
            turn_handle,
        }) = resolved_turn
        else {
            self.send_stop_ack(&replies, &stop, StopOutcome::Failed);
            return;
        };
        // Stop is fail-closed against the current generation and session
        // capability cache. The adapter must not see interrupt until the
        // effective capability is explicitly confirmed as supported.
        if !self
            .instance_capabilities
            .effective_for_session_current(&active.instance_id, &stop.session_id)
            .supports_interrupt
        {
            self.send_stop_ack(&replies, &stop, StopOutcome::Failed);
            return;
        }
        // Serialize repeated stop frames for the same active turn. The first
        // caller performs the upstream interrupt; concurrent waiters bind to
        // that attempt's exact outcome without auto-retrying on failure, and
        // never fabricate Accepted if an in-flight call ended unknown.
        let claim_guard = loop {
            match active
                .interrupt_gate
                .try_claim(InterruptClaimKind::ExternalStop(&stop_ticket))
            {
                InterruptClaim::Acquired(guard) => break guard,
                InterruptClaim::InFlight(mut rx) => {
                    let outcome = match rx.wait_for(|outcome| outcome.is_some()).await {
                        Ok(guard) => guard.unwrap_or(InterruptAttemptOutcome::OutcomeUnknown),
                        Err(_) => InterruptAttemptOutcome::OutcomeUnknown,
                    };
                    if let Some(stop_outcome) = Self::stop_outcome_from_attempt(outcome) {
                        self.send_stop_ack(&replies, &stop, stop_outcome);
                        return;
                    }
                    continue;
                }
                InterruptClaim::Completed(outcome) => {
                    let stop_outcome =
                        Self::stop_outcome_from_attempt(outcome).unwrap_or(StopOutcome::Failed);
                    self.send_stop_ack(&replies, &stop, stop_outcome);
                    return;
                }
                InterruptClaim::Already(idle) => {
                    let outcome = match idle {
                        IdleInterruptState::Forwarded => StopOutcome::Accepted,
                        IdleInterruptState::NotStarted | IdleInterruptState::CompletedNotActive => {
                            StopOutcome::NotActive
                        }
                        IdleInterruptState::CompletedFailed(stop_outcome) => stop_outcome,
                        IdleInterruptState::OutcomeUnknown => StopOutcome::Failed,
                    };
                    self.send_stop_ack(&replies, &stop, outcome);
                    return;
                }
            }
        };
        let interrupt = tokio::time::timeout(
            self.turn_timeout,
            adapter.interrupt(&active.native_session_id, &turn_handle),
        )
        .await;
        let outcome = match interrupt
            .unwrap_or_else(|_| Err(AdapterError::Unknown("interrupt timed out".into())))
        {
            Ok(true) => {
                claim_guard.finish_forwarded();
                // A confirmed interrupt cancels pending permissions/forms
                // upstream; drop local pending entries so late replies cannot
                // still target them before terminal(interrupted) arrives.
                self.clear_request_interactions(&active_key).await;
                StopOutcome::Accepted
            }
            Ok(false) => {
                claim_guard.finish_not_active();
                StopOutcome::NotActive
            }
            Err(error) => {
                let outcome = Self::map_stop_error(&error);
                claim_guard.finish_failed(outcome);
                outcome
            }
        };
        self.send_stop_ack(&replies, &stop, outcome);
    }

    fn map_error(error: &AdapterError) -> &'static str {
        match error {
            AdapterError::NotInstalled => "tool_unavailable",
            AdapterError::InvalidDirectory(_) => "invalid_directory",
            AdapterError::LoginUnavailable(_) => "login_unavailable",
            AdapterError::RateLimited => "rate_limited",
            AdapterError::SessionNotOwned(_) => "session_not_owned",
            AdapterError::SessionBindingChanged(_) => "session_binding_changed",
            AdapterError::InvalidModelSelection { .. }
            | AdapterError::ModelUnavailable { .. }
            | AdapterError::Unsupported(_) => "tool_unavailable",
            // Private MCP diagnostics fold onto the existing public whitelist
            // (`tool_unavailable`, `login_unavailable`, `query_failed`).
            AdapterError::McpInjection(error) => error.public_target_error(),
            _ => "query_failed",
        }
    }

    fn respond_row(
        &self,
        replies: &mpsc::UnboundedSender<Message>,
        submit: &ChatSubmit,
        existing: RequestRow,
        references_json: &str,
    ) {
        if !existing.matches_submit(submit, references_json) {
            self.send_ack(
                replies,
                self.ack_frame(submit, false, Some("request_conflict")),
            );
        } else if existing.status == "accepted" {
            self.send_ack(replies, self.ack_frame(submit, true, None));
        } else if existing.status == "failed" {
            self.send_ack(
                replies,
                self.ack_frame(
                    submit,
                    false,
                    Some(existing.error.as_deref().unwrap_or("query_failed")),
                ),
            );
        } else {
            self.send_ack(
                replies,
                self.ack_frame(submit, false, Some("request_in_progress")),
            );
        }
    }

    async fn respond_existing(
        &self,
        replies: &mpsc::UnboundedSender<Message>,
        submit: &ChatSubmit,
        existing: RequestRow,
        references_json: &str,
    ) {
        if !existing.matches_submit(submit, references_json) {
            self.send_ack(
                replies,
                self.ack_frame(submit, false, Some("request_conflict")),
            );
            return;
        }
        if existing.status != "pending" {
            self.respond_row(replies, submit, existing, references_json);
            return;
        }
        let deadline = tokio::time::Instant::now() + self.pending_wait;
        loop {
            if tokio::time::Instant::now() >= deadline {
                self.respond_row(replies, submit, existing, references_json);
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            match self.store.find_request(&submit.request_id) {
                Ok(Some(row)) if row.status != "pending" => {
                    self.respond_row(replies, submit, row, references_json);
                    return;
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    self.send_ack(
                        replies,
                        self.ack_frame(submit, false, Some("request_unverified")),
                    );
                    return;
                }
                Err(_) => {
                    self.send_ack(
                        replies,
                        self.ack_frame(submit, false, Some("request_unverified")),
                    );
                    return;
                }
            }
        }
    }

    pub async fn handle_submit(
        self: std::sync::Arc<Self>,
        submit: ChatSubmit,
        replies: mpsc::UnboundedSender<Message>,
    ) {
        self.handle_submit_with_options(submit, ChatTurnOptions::default(), replies)
            .await;
    }

    pub async fn handle_submit_with_options(
        self: std::sync::Arc<Self>,
        submit: ChatSubmit,
        options: ChatTurnOptions,
        replies: mpsc::UnboundedSender<Message>,
    ) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        // Direct embedders that do not manage WSS generations still get the
        // historical channel behavior; connection.rs attaches explicitly.
        self.ensure_outbound(&replies);
        if let Err(code) = self.validate_identity(&submit) {
            self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
            return;
        }
        let (canonical_references, references_json) =
            match canonical_chat_references(&submit.references) {
                Ok(parsed) => parsed,
                Err(code) => {
                    // Structurally invalid references cannot be normalized. Never
                    // persist a synthetic "[]" failed row that would later match an
                    // empty-references retransmit; existing request IDs are handled
                    // as a conflict, while a new ID stays unrecorded like
                    // validate_identity failures.
                    let reply =
                        if matches!(self.store.find_request(&submit.request_id), Ok(Some(_))) {
                            "request_conflict"
                        } else {
                            code
                        };
                    self.send_ack(&replies, self.ack_frame(&submit, false, Some(reply)));
                    return;
                }
            };
        if let Err(code) = self.validate_binding_fields(&submit) {
            let row = Self::request_row(&submit, None, ChatStore::now(), &references_json);
            let _ = self.store.record_failed_new(&row, code);
            self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
            return;
        }
        // Existing requests are answered from persisted state before any
        // current directory/instance availability checks (B03).
        match self.store.find_request(&submit.request_id) {
            Ok(Some(existing)) => {
                self.respond_existing(&replies, &submit, existing, &references_json)
                    .await;
                return;
            }
            Ok(None) => {}
            Err(_) => {
                self.send_ack(
                    &replies,
                    self.ack_frame(&submit, false, Some("request_unverified")),
                );
                return;
            }
        }
        let request = Self::request_row(&submit, None, ChatStore::now(), &references_json);
        match self.store.begin_request(&request) {
            Ok(BeginOutcome::Existing(existing)) => {
                self.respond_existing(&replies, &submit, *existing, &references_json)
                    .await;
                return;
            }
            Ok(BeginOutcome::Created) => {}
            Err(_) => {
                self.send_ack(
                    &replies,
                    self.ack_frame(&submit, false, Some("request_unverified")),
                );
                return;
            }
        }

        let (def, canonical, model) = match self.validate_local_target(&submit) {
            Ok(valid) => valid,
            Err(code) => {
                let _ = self.store.finish_failed(&submit.request_id, code);
                self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
                return;
            }
        };

        let launch_options = AdapterLaunchOptions {
            bot_memory: submit.bot_memory.clone(),
            mcp_injection: options.mcp_injection.clone(),
            config_options: options.config_options.clone(),
        };

        // Serialize the first native mapping creation for one Clowder session.
        let session_lock = self.session_lock(&submit.session_id).await;
        let session_guard = session_lock.lock().await;
        let stored_session = match self.store.find_session(&submit.session_id) {
            Ok(session) => session,
            Err(_) => {
                let _ = self.store.finish_failed(&submit.request_id, "query_failed");
                drop(session_guard);
                self.send_ack(
                    &replies,
                    self.ack_frame(&submit, false, Some("query_failed")),
                );
                return;
            }
        };
        let (native_session_id, session_row, new_session, ephemeral_adapter) =
            if let Some(session) = stored_session {
                let binding_matches = session.bot_memory == submit.bot_memory
                    && session.environment_id == submit.environment_id
                    && session.instance_id == submit.instance_id
                    && session.directory == submit.directory
                    && session.provider_id == submit.provider_id
                    && session.model_id == submit.model_id
                    && session.variant == submit.variant;
                if !binding_matches {
                    let _ = self
                        .store
                        .finish_failed(&submit.request_id, "session_mismatch");
                    drop(session_guard);
                    self.send_ack(
                        &replies,
                        self.ack_frame(&submit, false, Some("session_mismatch")),
                    );
                    return;
                }
                #[cfg(unix)]
                if let Err(error) = self
                    .verify_references_for_submit(&submit, &session, &canonical_references)
                    .await
                {
                    let code = error.ack_code();
                    let _ = self.store.finish_failed(&submit.request_id, code);
                    drop(session_guard);
                    self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
                    return;
                }
                // Verify upstream native session existence and directory/model
                // binding before accepting continuation so drifted or vanished
                // native sessions fail closed with a machine-readable reason.
                let (adapter, ephemeral) = match self
                    .adapter_for(&def, &model, Some(&submit.session_id), &launch_options)
                    .await
                {
                    Ok(pair) => pair,
                    Err(error) => {
                        let code = Self::map_error(&error);
                        let _ = self.store.finish_failed(&submit.request_id, code);
                        drop(session_guard);
                        self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
                        return;
                    }
                };
                match self.validate_local_target(&submit) {
                    Ok((_, revalidated, _)) if revalidated == canonical => {}
                    Ok((_, _, _)) | Err("invalid_directory") => {
                        if ephemeral {
                            adapter.shutdown().await;
                        }
                        let _ = self
                            .store
                            .finish_failed(&submit.request_id, "invalid_directory");
                        drop(session_guard);
                        self.send_ack(
                            &replies,
                            self.ack_frame(&submit, false, Some("invalid_directory")),
                        );
                        return;
                    }
                    Err(code) => {
                        if ephemeral {
                            adapter.shutdown().await;
                        }
                        let _ = self.store.finish_failed(&submit.request_id, code);
                        drop(session_guard);
                        self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
                        return;
                    }
                }
                // Restore the exact persisted pair only after all local checks.
                // Both acceptance and turn execution then use delegation adoption.
                if submit.delegation_generation.is_some() {
                    self.delegation_sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(submit.session_id.clone(), session.native_session_id.clone());
                }
                let adopt_generation = self.instance_capabilities.current_generation();
                match self
                    .adopt_bound_session(
                        adapter.as_ref(),
                        &submit.session_id,
                        SessionAdoptRequest {
                            native_session_id: session.native_session_id.clone(),
                            directory: canonical.clone(),
                            model: model.clone(),
                            config_options: options.config_options.clone(),
                            mcp_injection: options.mcp_injection.clone(),
                        },
                    )
                    .await
                {
                    Ok(Some(caps)) => {
                        self.instance_capabilities.set_session(
                            adopt_generation,
                            &submit.instance_id,
                            &submit.session_id,
                            caps,
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        if ephemeral {
                            adapter.shutdown().await;
                        }
                        let code = match error {
                            AdapterError::SessionNotOwned(_) => "session_mapping_missing",
                            other => Self::map_error(&other),
                        };
                        let _ = self.store.finish_failed(&submit.request_id, code);
                        drop(session_guard);
                        self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
                        return;
                    }
                }
                (
                    session.native_session_id.clone(),
                    session,
                    false,
                    ephemeral.then_some(adapter),
                )
            } else {
                if !canonical_references.is_empty() {
                    let _ = self
                        .store
                        .finish_failed(&submit.request_id, "request_conflict");
                    drop(session_guard);
                    self.send_ack(
                        &replies,
                        self.ack_frame(&submit, false, Some("request_conflict")),
                    );
                    return;
                }
                if !submit.allow_create_session {
                    let _ = self
                        .store
                        .finish_failed(&submit.request_id, "session_mapping_missing");
                    drop(session_guard);
                    self.send_ack(
                        &replies,
                        self.ack_frame(&submit, false, Some("session_mapping_missing")),
                    );
                    return;
                }
                let (adapter, ephemeral) = match self
                    .adapter_for(&def, &model, Some(&submit.session_id), &launch_options)
                    .await
                {
                    Ok(pair) => pair,
                    Err(error) => {
                        let code = Self::map_error(&error);
                        let _ = self.store.finish_failed(&submit.request_id, code);
                        drop(session_guard);
                        self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
                        return;
                    }
                };
                match self.validate_local_target(&submit) {
                    Ok((_, revalidated, _)) if revalidated == canonical => {}
                    Ok((_, _, _)) | Err("invalid_directory") => {
                        if ephemeral {
                            adapter.shutdown().await;
                        }
                        let _ = self
                            .store
                            .finish_failed(&submit.request_id, "invalid_directory");
                        drop(session_guard);
                        self.send_ack(
                            &replies,
                            self.ack_frame(&submit, false, Some("invalid_directory")),
                        );
                        return;
                    }
                    Err(code) => {
                        if ephemeral {
                            adapter.shutdown().await;
                        }
                        let _ = self.store.finish_failed(&submit.request_id, code);
                        drop(session_guard);
                        self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
                        return;
                    }
                }
                let create_generation = self.instance_capabilities.current_generation();
                let outcome = match adapter
                    .create_session(SessionCreateRequest {
                        directory: canonical.clone(),
                        model: model.clone(),
                        config_options: options.config_options.clone(),
                        mcp_injection: options.mcp_injection.clone(),
                    })
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        if ephemeral {
                            adapter.shutdown().await;
                        }
                        let code = Self::map_error(&error);
                        let _ = self.store.finish_failed(&submit.request_id, code);
                        drop(session_guard);
                        self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
                        return;
                    }
                };
                let info = outcome.info;
                if !valid_opaque(&info.id, MAX_ID_CHARS) {
                    if ephemeral {
                        adapter.shutdown().await;
                    }
                    let _ = self.store.finish_failed(&submit.request_id, "query_failed");
                    drop(session_guard);
                    self.send_ack(
                        &replies,
                        self.ack_frame(&submit, false, Some("query_failed")),
                    );
                    return;
                }
                if let Some(caps) = outcome.capabilities {
                    self.instance_capabilities.set_session(
                        create_generation,
                        &submit.instance_id,
                        &submit.session_id,
                        caps,
                    );
                }
                let now = ChatStore::now();
                let session = SessionRow {
                    bot_memory: submit.bot_memory.clone(),
                    clowder_session_id: submit.session_id.clone(),
                    environment_id: submit.environment_id.clone(),
                    instance_id: submit.instance_id.clone(),
                    native_session_id: info.id.clone(),
                    directory: submit.directory.clone(),
                    provider_id: submit.provider_id.clone(),
                    model_id: submit.model_id.clone(),
                    variant: submit.variant.clone(),
                    created_at: now,
                    updated_at: now,
                };
                (info.id, session, true, ephemeral.then_some(adapter))
            };
        // Reserve the cancellable request before persisting `accepted` or
        // publishing the accepted ACK so neither this submit nor a concurrent
        // duplicate replay seeing the persisted accepted row can emit
        // ChatAck(ok=true) before active_requests contains the placeholder;
        // run_turn adopts this exact entry after acquiring the lock.
        let placeholder_guard = self.register_active_request_placeholder(
            submit.environment_id.clone(),
            submit.instance_id.clone(),
            native_session_id.clone(),
            submit.session_id.clone(),
            submit.request_id.clone(),
        );
        if self
            .store
            .finish_accepted(
                &submit.request_id,
                &native_session_id,
                if new_session {
                    Some(&session_row)
                } else {
                    None
                },
            )
            .is_err()
        {
            drop(placeholder_guard);
            if let Some(adapter) = ephemeral_adapter {
                adapter.shutdown().await;
            }
            let _ = self.store.finish_failed(&submit.request_id, "query_failed");
            drop(session_guard);
            self.send_ack(
                &replies,
                self.ack_frame(&submit, false, Some("query_failed")),
            );
            return;
        }
        drop(session_guard);
        self.send_ack(&replies, self.ack_frame(&submit, true, None));
        let completed = self.spawn_turn(
            submit,
            options,
            def,
            canonical,
            model,
            native_session_id,
            ephemeral_adapter,
            placeholder_guard,
        );
        // Preserve the caller's completion semantics without owning the actual
        // execution future. Aborting this wait during WSS teardown cannot drop
        // ActiveTurn, its SSE stream, or the adapter's child process.
        let _ = completed.await;
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_turn(
        self: &std::sync::Arc<Self>,
        submit: ChatSubmit,
        options: ChatTurnOptions,
        def: InstanceDef,
        canonical: PathBuf,
        model: ModelSelection,
        native_session_id: String,
        ephemeral_adapter: Option<std::sync::Arc<dyn AgentAdapter>>,
        placeholder_guard: ActiveRequestCleanupGuard,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let key = ActiveRequestKey {
            session_id: submit.session_id.clone(),
            request_id: submit.request_id.clone(),
        };
        let service = std::sync::Arc::clone(self);
        let cleanup_key = key.clone();
        let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
        let mut tasks = self.turn_tasks.lock().unwrap_or_else(|p| p.into_inner());
        tasks.retain(|_, task| !task.is_finished());
        if self.shutting_down.load(Ordering::SeqCst) {
            drop(placeholder_guard);
            if let Some(adapter) = ephemeral_adapter {
                tokio::spawn(async move {
                    adapter.shutdown().await;
                });
            }
            return completed_rx;
        }
        let task = tokio::spawn(async move {
            service
                .run_turn(
                    &submit,
                    &options,
                    &def,
                    &canonical,
                    &model,
                    &native_session_id,
                    ephemeral_adapter,
                    placeholder_guard,
                )
                .await;
            service
                .turn_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&cleanup_key);
            let _ = completed_tx.send(());
        });
        tasks.insert(key, task.abort_handle());
        completed_rx
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_turn(
        self: &std::sync::Arc<Self>,
        submit: &ChatSubmit,
        options: &ChatTurnOptions,
        def: &InstanceDef,
        canonical: &Path,
        model: &ModelSelection,
        native_session_id: &str,
        ephemeral_adapter: Option<std::sync::Arc<dyn AgentAdapter>>,
        mut active_guard: ActiveRequestCleanupGuard,
    ) {
        // Cross-adapter per-native-session mutual exclusion lives at the
        // service layer so adapter cache eviction can never bypass it.
        let turn_lock = self
            .native_turn_lock(&submit.instance_id, native_session_id)
            .await;
        let _turn_guard = turn_lock.lock().await;
        let active_key = active_guard.key.clone();
        // Reuse the pre-ACK placeholder's key and readiness sender directly.
        // If the entry disappeared unexpectedly, fail explicitly and notify
        // original waiters rather than swapping in a fresh watch channel.
        let entry_present = self
            .active_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&active_key);
        if !entry_present {
            if let Some(adapter) = ephemeral_adapter {
                adapter.shutdown().await;
            }
            active_guard.ready_tx.send_if_modified(|value| {
                if value.is_none() {
                    *value = Some(None);
                    true
                } else {
                    false
                }
            });
            self.clear_active_request(&active_key).await;
            active_guard.disarm();
            self.send_event(
                submit,
                ChatEventData::Terminal {
                    status: "failed".to_owned(),
                    error: Some("query_failed".to_owned()),
                },
            );
            return;
        }
        let adapter_tx = active_guard.ready_tx.clone();
        let launch_options = AdapterLaunchOptions {
            bot_memory: submit.bot_memory.clone(),
            mcp_injection: options.mcp_injection.clone(),
            config_options: options.config_options.clone(),
        };
        let result = match ephemeral_adapter {
            Some(adapter) => Ok((adapter, true)),
            None => {
                self.adapter_for(def, model, Some(&submit.session_id), &launch_options)
                    .await
            }
        };
        let startup = AdapterStartup {
            result,
            ready: adapter_tx,
        };
        self.run_turn_inner(
            submit,
            options,
            canonical,
            model,
            native_session_id,
            startup,
        )
        .await;
        active_guard.ready_tx.send_if_modified(|value| {
            if value.is_none() {
                *value = Some(None);
                true
            } else {
                false
            }
        });
        self.clear_active_request(&active_key).await;
        active_guard.disarm();
    }

    async fn run_turn_inner(
        self: &std::sync::Arc<Self>,
        submit: &ChatSubmit,
        options: &ChatTurnOptions,
        canonical: &Path,
        model: &ModelSelection,
        native_session_id: &str,
        startup: AdapterStartup,
    ) {
        let AdapterStartup {
            result: adapter_result,
            ready: adapter_tx,
        } = startup;
        let (adapter, ephemeral) = match adapter_result {
            Ok(pair) => pair,
            Err(error) => {
                let _ = adapter_tx.send(Some(None));
                self.send_event(
                    submit,
                    ChatEventData::Terminal {
                        status: "failed".to_owned(),
                        error: Some(Self::map_error(&error).to_owned()),
                    },
                );
                return;
            }
        };
        // Re-verify the persisted native session binding before every turn,
        // including after a Daemon restart when the adapter has no in-memory
        // ownership entry yet.
        let adopt_generation = self.instance_capabilities.current_generation();
        let deadline = tokio::time::Instant::now() + self.turn_timeout;
        let adoption = tokio::time::timeout_at(
            deadline,
            self.adopt_bound_session(
                adapter.as_ref(),
                &submit.session_id,
                SessionAdoptRequest {
                    native_session_id: native_session_id.to_owned(),
                    directory: canonical.to_path_buf(),
                    model: model.clone(),
                    config_options: options.config_options.clone(),
                    mcp_injection: options.mcp_injection.clone(),
                },
            ),
        )
        .await;
        let Ok(adoption) = adoption else {
            let _ = adapter_tx.send(Some(None));
            self.send_event(
                submit,
                ChatEventData::Terminal {
                    status: "incomplete".to_owned(),
                    error: Some("timeout".to_owned()),
                },
            );
            if ephemeral {
                adapter.shutdown().await;
            }
            return;
        };
        match adoption {
            Ok(Some(caps)) => {
                self.instance_capabilities.set_session(
                    adopt_generation,
                    &submit.instance_id,
                    &submit.session_id,
                    caps,
                );
            }
            Ok(None) => {}
            Err(error) => {
                let _ = adapter_tx.send(Some(None));
                self.send_event(
                    submit,
                    ChatEventData::Terminal {
                        status: "failed".to_owned(),
                        error: Some(Self::map_error(&error).to_owned()),
                    },
                );
                if ephemeral {
                    adapter.shutdown().await;
                }
                return;
            }
        }
        let effort = options
            .effort
            .clone()
            .or_else(|| model_effort(&submit.variant));
        let turn_request = TurnRequest {
            bot_prompt: submit.bot_prompt.clone().filter(|s| !s.is_empty()),
            text: turn_text(submit),
            model: model.clone(),
            effort,
            config_options: options.config_options.clone(),
        };
        // The turn deadline covers adapter turn opening (queue/write/response)
        // as well as event streaming, so a stopped reader cannot hold the
        // readiness handle and stop path open indefinitely.
        let opened =
            tokio::time::timeout_at(deadline, adapter.open_turn(native_session_id, turn_request))
                .await;
        let mut turn = match opened {
            Ok(Ok(turn)) => turn,
            Ok(Err(error)) => {
                let _ = adapter_tx.send(Some(None));
                self.send_event(
                    submit,
                    ChatEventData::Terminal {
                        status: "failed".to_owned(),
                        error: Some(Self::map_error(&error).to_owned()),
                    },
                );
                if ephemeral {
                    adapter.shutdown().await;
                }
                return;
            }
            Err(_) => {
                let _ = adapter_tx.send(Some(None));
                self.send_event(
                    submit,
                    ChatEventData::Terminal {
                        status: "incomplete".to_owned(),
                        error: Some("timeout".to_owned()),
                    },
                );
                if ephemeral {
                    adapter.shutdown().await;
                }
                return;
            }
        };
        // Persist the opaque native turn handle locally in the existing
        // `inbox_id` column so later interrupts or
        // conservative history recovery can correlate this round without ever
        // exposing the handle on public wire frames.
        let turn_handle = turn.turn_handle().clone();
        let _ = self
            .store
            .record_request_inbox(&submit.request_id, turn_handle.as_str());
        // Publish readiness only after session ownership is verified and the
        // upstream turn is open, passing both the adapter and its opaque
        // native turn handle to `handle_stop`.
        let _ = adapter_tx.send(Some(Some(ActiveTurnHandle {
            adapter: std::sync::Arc::clone(&adapter),
            turn_handle,
        })));
        let mut running_sent = false;
        let mut tool_names: HashMap<String, Option<String>> = HashMap::new();
        let mut terminal_sent = false;
        loop {
            let next = match tokio::time::timeout(self.turn_timeout, turn.next_event()).await {
                Ok(Ok(Some(event))) => event,
                Ok(Ok(None)) => {
                    self.send_event(
                        submit,
                        ChatEventData::Terminal {
                            status: "incomplete".to_owned(),
                            error: Some("stream_closed".to_owned()),
                        },
                    );
                    break;
                }
                Ok(Err(_)) => {
                    self.send_event(
                        submit,
                        ChatEventData::Terminal {
                            status: "incomplete".to_owned(),
                            error: Some("stream_error".to_owned()),
                        },
                    );
                    break;
                }
                Err(_) => {
                    self.send_event(
                        submit,
                        ChatEventData::Terminal {
                            status: "incomplete".to_owned(),
                            error: Some("timeout".to_owned()),
                        },
                    );
                    break;
                }
            };
            if !running_sent {
                running_sent = true;
                if !self.send_event(
                    submit,
                    ChatEventData::Status {
                        status: "running".to_owned(),
                    },
                ) {
                    break;
                }
            }
            let outgoing = match next {
                AdapterEvent::TextDelta {
                    assistant_message_id,
                    delta,
                    ..
                } => Some(ChatEventData::Delta {
                    message_id: assistant_message_id,
                    delta,
                }),
                AdapterEvent::TextEnded {
                    assistant_message_id,
                    text,
                    ..
                } => Some(ChatEventData::Text {
                    message_id: assistant_message_id,
                    text,
                }),
                AdapterEvent::ToolInputStarted {
                    assistant_message_id,
                    tool_call_id,
                    name,
                    ..
                } => {
                    tool_names.insert(tool_call_id.clone(), Some(name.clone()));
                    Some(ChatEventData::Tool {
                        message_id: assistant_message_id,
                        tool_call_id,
                        name: Some(name),
                        state: "pending".to_owned(),
                    })
                }
                AdapterEvent::ToolCalled {
                    assistant_message_id,
                    tool_call_id,
                    ..
                } => {
                    let name = tool_names.get(&tool_call_id).cloned().flatten();
                    Some(ChatEventData::Tool {
                        message_id: assistant_message_id,
                        tool_call_id,
                        name,
                        state: "called".to_owned(),
                    })
                }
                AdapterEvent::ToolSuccess {
                    assistant_message_id,
                    tool_call_id,
                    ..
                } => {
                    let name = tool_names.get(&tool_call_id).cloned().flatten();
                    Some(ChatEventData::Tool {
                        message_id: assistant_message_id,
                        tool_call_id,
                        name,
                        state: "succeeded".to_owned(),
                    })
                }
                AdapterEvent::ToolFailed {
                    assistant_message_id,
                    tool_call_id,
                    ..
                } => {
                    let name = tool_names.get(&tool_call_id).cloned().flatten();
                    Some(ChatEventData::Tool {
                        message_id: assistant_message_id,
                        tool_call_id,
                        name,
                        state: "failed".to_owned(),
                    })
                }
                AdapterEvent::PermissionAsked(request) => {
                    let source_tool = request
                        .source
                        .as_ref()
                        .and_then(|source| tool_names.get(&source.tool_call_id).cloned().flatten());
                    let event = permission_chat_event(canonical, &request, source_tool);
                    if validate_interaction_event(&event) {
                        self.register_pending_interaction(
                            PendingInteractionKey {
                                session_id: submit.session_id.clone(),
                                request_id: submit.request_id.clone(),
                                kind: InteractionKind::Permission,
                                item_id: request.id.clone(),
                            },
                            PendingInteraction {
                                interaction_id: format!("permission:{}", request.id),
                                native_session_id: native_session_id.to_owned(),
                                adapter: std::sync::Arc::clone(&adapter),
                                data: PendingInteractionData::Permission(request),
                                claimed: false,
                                delegation_cancel: None,
                            },
                        )
                        .await;
                    }
                    Some(event)
                }
                AdapterEvent::FormCreated(form) => {
                    let event = question_chat_event(&form);
                    if validate_interaction_event(&event) {
                        self.register_pending_interaction(
                            PendingInteractionKey {
                                session_id: submit.session_id.clone(),
                                request_id: submit.request_id.clone(),
                                kind: InteractionKind::Question,
                                item_id: form.id.clone(),
                            },
                            PendingInteraction {
                                interaction_id: format!("question:{}", form.id),
                                native_session_id: native_session_id.to_owned(),
                                adapter: std::sync::Arc::clone(&adapter),
                                data: PendingInteractionData::Form(form),
                                claimed: false,
                                delegation_cancel: None,
                            },
                        )
                        .await;
                    }
                    Some(event)
                }
                AdapterEvent::PermissionReplied { request_id, .. } => {
                    self.remove_pending_interaction(&PendingInteractionKey {
                        session_id: submit.session_id.clone(),
                        request_id: submit.request_id.clone(),
                        kind: InteractionKind::Permission,
                        item_id: request_id,
                    })
                    .await;
                    None
                }
                AdapterEvent::FormReplied { form_id, .. }
                | AdapterEvent::FormCancelled { form_id, .. } => {
                    self.remove_pending_interaction(&PendingInteractionKey {
                        session_id: submit.session_id.clone(),
                        request_id: submit.request_id.clone(),
                        kind: InteractionKind::Question,
                        item_id: form_id,
                    })
                    .await;
                    None
                }
                AdapterEvent::ExecutionSucceeded { .. } => {
                    terminal_sent = true;
                    let _ = self.send_event(
                        submit,
                        ChatEventData::Terminal {
                            status: "succeeded".to_owned(),
                            error: None,
                        },
                    );
                    None
                }
                AdapterEvent::ExecutionFailed { error, .. } => {
                    terminal_sent = true;
                    let safe = sanitize_terminal_category(error.category.as_str());
                    let _ = self.send_event(
                        submit,
                        ChatEventData::Terminal {
                            status: "failed".to_owned(),
                            error: Some(safe.to_owned()),
                        },
                    );
                    None
                }
                AdapterEvent::ExecutionInterrupted { reason, .. } => {
                    terminal_sent = true;
                    let _ = self.send_event(
                        submit,
                        ChatEventData::Terminal {
                            status: "interrupted".to_owned(),
                            error: Some(sanitize_reason(&reason)),
                        },
                    );
                    None
                }
                _ => None,
            };
            if let Some(outgoing) = outgoing
                && !self.send_event(submit, outgoing)
            {
                break;
            }
            if terminal_sent || turn.terminal().is_some() {
                if !terminal_sent {
                    let status = match turn.terminal() {
                        Some(TurnStatus::Succeeded) => ("succeeded".to_owned(), None),
                        Some(TurnStatus::Failed { error }) => (
                            "failed".to_owned(),
                            Some(sanitize_terminal_category(error.category.as_str()).to_owned()),
                        ),
                        Some(TurnStatus::Interrupted { reason }) => {
                            ("interrupted".to_owned(), Some(sanitize_reason(reason)))
                        }
                        Some(TurnStatus::Incomplete { .. }) => {
                            ("incomplete".to_owned(), Some("stream_error".to_owned()))
                        }
                        None => ("incomplete".to_owned(), Some("stream_closed".to_owned())),
                    };
                    let _ = self.send_event(
                        submit,
                        ChatEventData::Terminal {
                            status: status.0,
                            error: status.1,
                        },
                    );
                }
                break;
            }
        }
        let _ = turn.finish(None);
        if ephemeral {
            adapter.shutdown().await;
        }
    }
}

#[cfg(test)]
mod wire_fallback_tests {
    use super::*;
    use clowder_protocol::{CHAT_EVENT_ACK_TYPE, CHAT_SYNC_REQUEST_TYPE};

    fn database_path(root: &Path) -> PathBuf {
        #[cfg(windows)]
        let root = root.join("chat");
        root.join("chat.sqlite")
    }

    #[test]
    fn exact_ack_on_monotonic_1_2_3_9_buffer_never_prunes_unconfirmed_rows() {
        let work = tempfile::tempdir().unwrap();
        let account = current_system_account().unwrap();
        let service = ChatService::new("env_pair", account, Vec::new(), work.path()).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        service.attach_outbound_with_server_generation(tx, Some(5));
        let db = Connection::open(database_path(work.path())).unwrap();
        for sequence in [1, 2, 3, 9] {
            let event_id = format!("req_ack:{sequence}");
            db.execute(
                "INSERT INTO chat_outbound_events
                 (event_id, session_id, request_id, daemon_seq, event_json, acked, created_at)
                 VALUES (?1, 'session_ack', 'req_ack', ?2, '{}', 0, 1)",
                params![event_id, sequence],
            )
            .unwrap();
        }
        let count = || -> i64 {
            db.query_row(
                "SELECT COUNT(*) FROM chat_outbound_events WHERE session_id = 'session_ack'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        service.handle_event_ack(ChatEventAck {
            message_type: CHAT_EVENT_ACK_TYPE.into(),
            environment_id: "env_pair".into(),
            connection_generation: 5,
            session_id: "session_ack".into(),
            event_id: None,
            through_daemon_seq: 9,
        });
        assert_eq!(count(), 3, "exact ACK(9) must retain 1,2,3");
        service.handle_event_ack(ChatEventAck {
            message_type: CHAT_EVENT_ACK_TYPE.into(),
            environment_id: "env_pair".into(),
            connection_generation: 5,
            session_id: "session_ack".into(),
            event_id: None,
            through_daemon_seq: 3,
        });
        assert_eq!(count(), 2, "exact ACK(3) must retain 1,2");
        service.handle_event_ack(ChatEventAck {
            message_type: CHAT_EVENT_ACK_TYPE.into(),
            environment_id: "env_pair".into(),
            connection_generation: 5,
            session_id: "session_ack".into(),
            event_id: None,
            through_daemon_seq: 1,
        });
        service.handle_event_ack(ChatEventAck {
            message_type: CHAT_EVENT_ACK_TYPE.into(),
            environment_id: "env_pair".into(),
            connection_generation: 5,
            session_id: "session_ack".into(),
            event_id: None,
            through_daemon_seq: 2,
        });
        assert_eq!(count(), 0);
    }

    #[tokio::test]
    async fn reconnect_replays_low_unacked_sequences_below_server_max_cursor() {
        let work = tempfile::tempdir().unwrap();
        let account = current_system_account().unwrap();
        let service = ChatService::new("env_pair", account, Vec::new(), work.path()).unwrap();
        let db = Connection::open(database_path(work.path())).unwrap();
        for sequence in [1, 2, 3, 9] {
            db.execute(
                "INSERT INTO chat_outbound_events
                 (event_id, session_id, request_id, daemon_seq, event_json, acked, created_at)
                 VALUES (?1, 'session_gap', 'req_gap', ?2, ?3, 0, 1)",
                params![
                    format!("req_gap:{sequence}"),
                    sequence,
                    r#"{"kind":"status","status":"running"}"#
                ],
            )
            .unwrap();
        }
        service
            .store
            .acknowledge_event("session_gap", Some("req_gap:9"), 9)
            .unwrap();
        service
            .store
            .acknowledge_event("session_gap", Some("req_gap:3"), 3)
            .unwrap();
        let replay = service
            .store
            .unacked_events_for_session("session_gap", 9)
            .unwrap();
        assert_eq!(
            replay.iter().map(|row| row.daemon_seq).collect::<Vec<_>>(),
            vec![1, 2]
        );

        let (tx, mut rx) = mpsc::unbounded_channel();
        let generation = service.attach_outbound_with_server_generation(tx.clone(), Some(5));
        service
            .handle_sync_request_inner(
                ChatSyncRequest {
                    message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                    environment_id: "env_pair".into(),
                    connection_generation: 5,
                    expected_system_account: service.paired_system_account.clone(),
                    sync_round_id: None,
                    chunk_index: None,
                    chunk_count: None,
                    final_chunk: None,
                    sessions: vec![ChatSyncSessionCursor {
                        session_id: "session_gap".into(),
                        last_daemon_seq: 9,
                        active_request_id: None,
                        unverified_request_id: None,
                        has_accepted_request: false,
                    }],
                },
                OutboundSender::Unbounded(tx),
                Some(generation),
            )
            .await;
        let Message::Text(batch) = rx.try_recv().expect("replay batch") else {
            panic!("expected replay batch")
        };
        let batch: serde_json::Value = serde_json::from_str(batch.as_str()).unwrap();
        assert_eq!(batch["type"], "chat_sync_batch");
        assert_eq!(
            batch["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["daemon_seq"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[tokio::test]
    async fn sync_round_keeps_live_barrier_until_final_chunk() {
        let work = tempfile::tempdir().unwrap();
        let account = current_system_account().unwrap();
        let service =
            ChatService::new("env_pair", account.clone(), Vec::new(), work.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let generation = service.attach_outbound_with_server_generation(tx.clone(), Some(7));
        let request = |index: u32, final_chunk: bool| ChatSyncRequest {
            message_type: CHAT_SYNC_REQUEST_TYPE.into(),
            environment_id: "env_pair".into(),
            connection_generation: 7,
            expected_system_account: account.clone(),
            sync_round_id: Some("round-513".into()),
            chunk_index: Some(index),
            chunk_count: Some(2),
            final_chunk: Some(final_chunk),
            sessions: Vec::new(),
        };
        service
            .handle_sync_request_inner(
                request(0, false),
                OutboundSender::Unbounded(tx.clone()),
                Some(generation),
            )
            .await;
        let first = rx.try_recv().expect("per-chunk done is explicit");
        let Message::Text(first) = first else {
            panic!("expected text");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(first.as_str()).unwrap()["type"],
            "chat_sync_done"
        );
        // A live event created between chunks is durable, but the round
        // barrier keeps it off the wire until the final chunk.
        assert!(matches!(
            service.persist_and_deliver(&ChatEventFrame {
                message_type: CHAT_EVENT_TYPE.into(),
                request_id: "req_barrier_000001".into(),
                environment_id: "env_pair".into(),
                session_id: "barrier_session".into(),
                event_id: None,
                daemon_seq: None,
                event: ChatEventData::Status {
                    status: "running".into()
                },
            }),
            PersistDelivery::Accepted
        ));
        let durable: i64 = service
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_outbound_events WHERE session_id = 'barrier_session'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            durable, 1,
            "production delivery path must persist the event"
        );
        assert!(
            rx.try_recv().is_err(),
            "non-final chunk must keep live event buffered"
        );
        service
            .handle_sync_request_inner(
                request(1, true),
                OutboundSender::Unbounded(tx.clone()),
                Some(generation),
            )
            .await;
        let second = rx.try_recv().expect("final done");
        let Message::Text(second) = second else {
            panic!("expected text");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(second.as_str()).unwrap()["type"],
            "chat_sync_done"
        );
        let drained = rx
            .try_recv()
            .expect("final chunk must drain buffered event");
        let Message::Text(drained) = drained else {
            panic!("expected drained event after final chunk");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(drained.as_str()).unwrap()["type"],
            "chat_event"
        );
    }

    #[test]
    fn high_water_freezes_replay_and_drains_new_rows_once() {
        let work = tempfile::tempdir().unwrap();
        let account = current_system_account().unwrap();
        let service = ChatService::new("env_pair", account, Vec::new(), work.path()).unwrap();
        let db = Connection::open(database_path(work.path())).unwrap();
        for sequence in [100_i64, 101_i64] {
            db.execute(
                "INSERT INTO chat_outbound_events
                 (event_id, session_id, request_id, daemon_seq, event_json, acked, created_at)
                 VALUES (?1, 'session_interleave', 'req_interleave', ?2, ?3, 0, 1)",
                params![
                    format!("req_interleave:{sequence}"),
                    sequence,
                    r#"{"kind":"status","status":"running"}"#
                ],
            )
            .unwrap();
        }
        let replay = service
            .store
            .unacked_events_for_session("session_interleave", 100)
            .unwrap();
        assert_eq!(
            replay.iter().map(|row| row.daemon_seq).collect::<Vec<_>>(),
            vec![100]
        );

        let excluded = HashSet::new();
        let drained = service
            .store
            .finish_sync_if_drained(100, &excluded, || {})
            .unwrap();
        assert_eq!(
            drained.iter().map(|row| row.daemon_seq).collect::<Vec<_>>(),
            vec![101]
        );

        let excluded = [String::from("req_interleave:101")].into_iter().collect();
        let drained_again = service
            .store
            .finish_sync_if_drained(100, &excluded, || {})
            .unwrap();
        assert!(drained_again.is_empty());
    }

    #[test]
    fn wire_oversized_non_text_event_emits_safe_incomplete_terminal() {
        let work = tempfile::tempdir().unwrap();
        let account = current_system_account().unwrap();
        let service = ChatService::new("env_pair", account, Vec::new(), work.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        service.attach_outbound(tx);
        let submit = ChatSubmit {
            bot_memory: None,
            delegation_generation: None,
            bot_prompt: None,
            message_type: CHAT_SUBMIT_TYPE.into(),
            request_id: "req_wire_unit_000001".into(),
            session_id: "clw_wire_unit".into(),
            environment_id: "env_pair".into(),
            instance_id: "opencode-work".into(),
            directory: "/isolated".into(),
            expected_system_account: None,
            allow_create_session: false,
            provider_id: "litellm".into(),
            model_id: "model".into(),
            variant: "default".into(),
            text: "controlled".into(),

            references: Vec::new(),
        };
        let accepted = service.send_event(
            &submit,
            ChatEventData::Tool {
                message_id: "msg_wire".into(),
                tool_call_id: "call_wire".into(),
                name: Some("n".repeat(DAEMON_WS_MAX_MESSAGE_BYTES + 1)),
                state: "pending".into(),
            },
        );
        assert!(!accepted, "oversized content must stop the active turn");
        let message = rx.try_recv().expect("safe incomplete fallback frame");
        let Message::Text(text) = message else {
            panic!("expected text frame");
        };
        let frame: ChatEventFrame = serde_json::from_str(text.as_str()).unwrap();
        assert!(matches!(
            frame.event,
            ChatEventData::Terminal { status, error }
                if status == "incomplete" && error.as_deref() == Some("stream_error")
        ));
        let db = Connection::open(database_path(work.path())).unwrap();
        let stored: String = db
            .query_row(
                "SELECT event_json FROM chat_outbound_events ORDER BY daemon_seq DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored.contains("incomplete") && stored.contains("stream_error"));
        assert!(!stored.contains("nnnn"));
        let flags: (i64, i64) = db
            .query_row(
                "SELECT truncated, needs_review FROM chat_session_buffers WHERE session_id = 'clw_wire_unit'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(flags, (1, 1));
    }

    #[test]
    fn managed_detach_does_not_reinstall_unmanaged_channel() {
        let work = tempfile::tempdir().unwrap();
        let account = current_system_account().unwrap();
        let service = ChatService::new("env_pair", account, Vec::new(), work.path()).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let generation = service.attach_outbound(tx.clone());
        service.detach_outbound(generation);
        service.ensure_outbound(&tx);
        assert!(
            service
                .outbound
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .replies
                .is_none(),
            "managed teardown must leave the service offline until a new generation attaches"
        );
    }
}

#[cfg(test)]
mod interrupt_gate_tests {
    use super::*;

    #[test]
    fn turn_interrupt_gate_ticket_binds_epoch_and_allows_revert_reclaim() {
        // 1. Ordinary turn: two tickets captured at epoch 0 share epoch 0's
        //    outcome even if a fresh epoch-1 retry starts or finishes before
        //    the second epoch-0 ticket reaches try_claim.
        let ordinary = TurnInterruptGate::new(false);
        let ticket_a = ordinary.capture_external_stop_ticket();
        let ticket_b = ordinary.capture_external_stop_ticket();

        // Pre-call revert does NOT advance epoch and allows epoch-0 reclaim.
        let reverted_guard = match ordinary.try_claim(InterruptClaimKind::DelegationCancel) {
            InterruptClaim::Acquired(guard) => guard,
            _ => panic!("expected initial claim"),
        };
        reverted_guard.revert_before_call();

        let guard_a = match ordinary.try_claim(InterruptClaimKind::ExternalStop(&ticket_a)) {
            InterruptClaim::Acquired(guard) => guard,
            _ => panic!("epoch-0 ticket must still acquire after pre-call revert"),
        };
        guard_a.finish_failed(StopOutcome::Conflict);

        // Fresh ticket captured AFTER epoch 0 completed may claim epoch 1.
        let ticket_c = ordinary.capture_external_stop_ticket();
        let guard_c = match ordinary.try_claim(InterruptClaimKind::ExternalStop(&ticket_c)) {
            InterruptClaim::Acquired(guard) => guard,
            _ => panic!("fresh post-completion ordinary ticket must acquire epoch 1"),
        };
        guard_c.finish_forwarded();

        // Late epoch-0 ticket B still receives epoch 0's exact outcome
        // (Conflict), not epoch 1's Forwarded and never initiates a new call.
        assert!(matches!(
            ordinary.try_claim(InterruptClaimKind::ExternalStop(&ticket_b)),
            InterruptClaim::Completed(InterruptAttemptOutcome::Failed(StopOutcome::Conflict))
        ));

        // 2. Delegation turn: even a fresh post-completion ticket cannot retry
        //    after CompletedFailed or CompletedNotActive.
        let delegation = TurnInterruptGate::new(true);
        let dlg_ticket_0 = delegation.capture_external_stop_ticket();
        let dlg_guard = match delegation.try_claim(InterruptClaimKind::ExternalStop(&dlg_ticket_0))
        {
            InterruptClaim::Acquired(guard) => guard,
            _ => panic!("expected initial delegation claim"),
        };
        dlg_guard.finish_not_active();

        let dlg_ticket_1 = delegation.capture_external_stop_ticket();
        assert!(matches!(
            delegation.try_claim(InterruptClaimKind::ExternalStop(&dlg_ticket_1)),
            InterruptClaim::Already(IdleInterruptState::CompletedNotActive)
        ));
    }
}
