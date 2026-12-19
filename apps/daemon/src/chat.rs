//! Daemon-side direct chat execution and its local SQLite recovery state.
//!
//! Each submitted Clowder request is bound to the environment, instance,
//! validated canonical directory and model selection. The Clowder session id
//! to native OpenCode session id mapping stays only in this daemon's local
//! SQLite database and is never sent to Server or the browser. Requests are
//! persisted before acknowledgement so a retransmit with the same stable
//! request id is answered from the stored result and never executes twice.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use clowder_protocol::{
    CHAT_ACK_TYPE, CHAT_EVENT_TYPE, CHAT_INTERACTION_ACK_TYPE, CHAT_STOP_ACK_TYPE,
    CHAT_SUBMIT_TYPE, ChatAck, ChatEventData, ChatEventFrame, ChatInteractionAck,
    ChatInteractionReply, ChatStop, ChatStopAck, ChatSubmit, DAEMON_WS_MAX_MESSAGE_BYTES,
    InteractionAnswerValue, InteractionDecision, InteractionKind, InteractionOutcome,
    MAX_CHAT_EVENT_TEXT_BYTES, PermissionResource, QuestionField, QuestionOption, StopOutcome,
    validate_chat_stop, validate_interaction_event, validate_interaction_reply,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::opencode::{
    AdapterError, AdapterEvent, FormInfo, FormState, InstanceConfig, ModelSelection,
    OpenCodeAdapter, PermissionDecision, PermissionRequest, TurnStatus,
    resolve_resource_in_directory,
};
use crate::targets::{InstanceDef, current_system_account};

const MAX_ID_CHARS: usize = 200;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_DIRECTORY_CHARS: usize = 4096;
const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(180);
const DEFAULT_PENDING_WAIT: Duration = Duration::from_secs(15);
const DEFAULT_EVENT_BUFFER_MAX_EVENTS: usize = 2048;
const DEFAULT_EVENT_BUFFER_MAX_BYTES: usize = 8 * 1024 * 1024;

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

fn sanitize_action(raw: &str) -> String {
    match raw {
        "read" | "write" | "edit" | "patch" | "delete" | "command" | "webfetch" => raw.to_owned(),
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
    request_id: String,
    clowder_session_id: String,
    environment_id: String,
    instance_id: String,
    _native_session_id: Option<String>,
    directory: String,
    provider_id: String,
    model_id: String,
    variant: String,
    text: String,
    status: String,
    error: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl RequestRow {
    fn matches_submit(&self, submit: &ChatSubmit) -> bool {
        self.clowder_session_id == submit.session_id
            && self.environment_id == submit.environment_id
            && self.instance_id == submit.instance_id
            && self.directory == submit.directory
            && self.provider_id == submit.provider_id
            && self.model_id == submit.model_id
            && self.variant == submit.variant
            && self.text == submit.text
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
        updated_at INTEGER NOT NULL
    )";
const CHAT_REQUESTS_TABLE_SQL: &str = "CREATE TABLE chat_requests (
        request_id TEXT PRIMARY KEY,
        clowder_session_id TEXT NOT NULL,
        environment_id TEXT NOT NULL,
        instance_id TEXT NOT NULL,
        native_session_id TEXT,
        directory TEXT NOT NULL,
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        variant TEXT NOT NULL,
        text TEXT NOT NULL,
        status TEXT NOT NULL CHECK (status IN ('pending', 'accepted', 'failed')),
        error TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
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
const SCHEMA_SQL: &str = "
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
        directory TEXT NOT NULL,
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        variant TEXT NOT NULL,
        text TEXT NOT NULL,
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

fn validate_schema(conn: &Connection) -> Result<(), ChatStoreError> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|_| ChatStoreError::InvalidSchema)?;
    if version != 2 {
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
            ("directory", "TEXT", true, 0),
            ("provider_id", "TEXT", true, 0),
            ("model_id", "TEXT", true, 0),
            ("variant", "TEXT", true, 0),
            ("text", "TEXT", true, 0),
            ("status", "TEXT", true, 0),
            ("error", "TEXT", false, 0),
            ("created_at", "INTEGER", true, 0),
            ("updated_at", "INTEGER", true, 0),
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

fn read_request_row(row: &rusqlite::Row<'_>) -> Result<RequestRow, rusqlite::Error> {
    Ok(RequestRow {
        request_id: row.get(0)?,
        clowder_session_id: row.get(1)?,
        environment_id: row.get(2)?,
        instance_id: row.get(3)?,
        _native_session_id: row.get(4)?,
        directory: row.get(5)?,
        provider_id: row.get(6)?,
        model_id: row.get(7)?,
        variant: row.get(8)?,
        text: row.get(9)?,
        status: row.get(10)?,
        error: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

const REQUEST_SELECT: &str = "SELECT request_id, clowder_session_id, environment_id, instance_id,
            native_session_id, directory, provider_id, model_id, variant,
            text, status, error, created_at, updated_at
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
                tx.execute_batch(SCHEMA_SQL)
                    .map_err(|_| ChatStoreError::InitFailed)?;
                tx.execute_batch("PRAGMA user_version = 2;")
                    .map_err(|_| ChatStoreError::InitFailed)?;
                validate_schema(&tx)?;
                tx.commit().map_err(|_| ChatStoreError::InitFailed)?;
            }
            Ok(Self {
                conn: Mutex::new(conn),
                event_buffer_max_events: DEFAULT_EVENT_BUFFER_MAX_EVENTS,
                event_buffer_max_bytes: DEFAULT_EVENT_BUFFER_MAX_BYTES,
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
                    directory, provider_id, model_id, variant, created_at, updated_at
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
                 native_session_id, directory, provider_id, model_id, variant,
                 text, status, error, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9, 'pending', NULL, ?10, ?11)",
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
                request.created_at,
                request.updated_at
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

    fn record_failed_new(&self, request: &RequestRow, error: &str) -> Result<(), ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.execute(
            "INSERT OR IGNORE INTO chat_requests
                (request_id, clowder_session_id, environment_id, instance_id,
                 native_session_id, directory, provider_id, model_id, variant,
                 text, status, error, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9, 'failed', ?10, ?11, ?12)",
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
                error,
                request.created_at,
                request.updated_at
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
                     directory, provider_id, model_id, variant, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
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
                    session.updated_at
                ],
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        }
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)
    }

    fn append_event(
        &self,
        session_id: &str,
        request_id: &str,
        event_json: &str,
    ) -> Result<bool, ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        let now = Self::now();
        tx.execute(
            "INSERT INTO chat_session_buffers (session_id, truncated, needs_review, updated_at)
             VALUES (?1, 0, 0, ?2) ON CONFLICT(session_id) DO NOTHING",
            params![session_id, now],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        if event_json.len() > self.event_buffer_max_bytes {
            mark_session_buffer_truncated(&tx, session_id, now)?;
            tx.commit().map_err(|_| ChatStoreError::QueryFailed)?;
            return Ok(false);
        }

        let (mut count, mut bytes): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(event_json AS BLOB))), 0)
                 FROM chat_outbound_events",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
        while count >= self.event_buffer_max_events as i64
            || bytes + event_json.len() as i64 > self.event_buffer_max_bytes as i64
        {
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
                mark_session_buffer_truncated(&tx, session_id, now)?;
                tx.commit().map_err(|_| ChatStoreError::QueryFailed)?;
                return Ok(false);
            };
            tx.execute(
                "DELETE FROM chat_outbound_events WHERE daemon_seq = ?1",
                [sequence],
            )
            .map_err(|_| ChatStoreError::QueryFailed)?;
            mark_session_buffer_truncated(&tx, &evicted_session, now)?;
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
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)?;
        Ok(true)
    }

    fn mark_event_truncated(&self, session_id: &str) -> Result<(), ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        mark_session_buffer_truncated(&tx, session_id, Self::now())?;
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)
    }

    fn acknowledge_events(
        &self,
        session_id: &str,
        through_sequence: i64,
    ) -> Result<(), ChatStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.execute(
            "UPDATE chat_outbound_events SET acked = 1
             WHERE session_id = ?1 AND daemon_seq <= ?2",
            params![session_id, through_sequence],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.execute(
            "DELETE FROM chat_outbound_events
             WHERE session_id = ?1 AND daemon_seq <= ?2 AND acked = 1",
            params![session_id, through_sequence],
        )
        .map_err(|_| ChatStoreError::QueryFailed)?;
        tx.commit().map_err(|_| ChatStoreError::QueryFailed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ActiveRequestKey {
    session_id: String,
    request_id: String,
}

/// `None` = adapter launch/configuration still in progress, `Some(None)` =
/// resolution failed, `Some(Some(adapter))` = ready to receive interrupt calls.
type AdapterResolution = Option<Option<std::sync::Arc<OpenCodeAdapter>>>;

struct AdapterStartup {
    result: Result<std::sync::Arc<OpenCodeAdapter>, AdapterError>,
    ready: tokio::sync::watch::Sender<AdapterResolution>,
}

#[derive(Clone)]
struct ActiveRequest {
    environment_id: String,
    native_session_id: String,
    adapter: tokio::sync::watch::Receiver<AdapterResolution>,
    /// Remembers that an in-flight interrupt was already forwarded so repeated
    /// stop frames stay idempotent until this turn reaches its terminal state.
    stop_forwarded: std::sync::Arc<tokio::sync::Mutex<bool>>,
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
    adapter: std::sync::Arc<OpenCodeAdapter>,
    data: PendingInteractionData,
    claimed: bool,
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
}

struct OutboundChannel {
    generation: u64,
    replies: Option<OutboundSender>,
    managed: bool,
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
    store: ChatStore,
    outbound: Mutex<OutboundChannel>,
    adapters: tokio::sync::Mutex<HashMap<String, std::sync::Arc<OpenCodeAdapter>>>,
    adapter_launch_locks:
        tokio::sync::Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    session_locks: tokio::sync::Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    native_turn_locks: tokio::sync::Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    active_requests: tokio::sync::Mutex<HashMap<ActiveRequestKey, ActiveRequest>>,
    turn_tasks: Mutex<HashMap<ActiveRequestKey, tokio::task::AbortHandle>>,
    request_tasks: Mutex<HashMap<u64, tokio::task::AbortHandle>>,
    next_request_task: AtomicU64,
    shutting_down: AtomicBool,
    pending_interactions: tokio::sync::Mutex<HashMap<PendingInteractionKey, PendingInteraction>>,
    interaction_locks: tokio::sync::Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    turn_timeout: Duration,
    pending_wait: Duration,
}

impl ChatService {
    pub fn new(
        environment_id: impl Into<String>,
        paired_system_account: impl Into<String>,
        definitions: Vec<InstanceDef>,
        state_dir: &Path,
    ) -> Result<Self, ChatStoreError> {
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
            definitions,
            store: ChatStore::open(state_dir)?,
            outbound: Mutex::new(OutboundChannel {
                generation: 0,
                replies: None,
                managed: false,
            }),
            adapters: tokio::sync::Mutex::new(HashMap::new()),
            adapter_launch_locks: tokio::sync::Mutex::new(HashMap::new()),
            session_locks: tokio::sync::Mutex::new(HashMap::new()),
            native_turn_locks: tokio::sync::Mutex::new(HashMap::new()),
            active_requests: tokio::sync::Mutex::new(HashMap::new()),
            turn_tasks: Mutex::new(HashMap::new()),
            request_tasks: Mutex::new(HashMap::new()),
            next_request_task: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
            pending_interactions: tokio::sync::Mutex::new(HashMap::new()),
            interaction_locks: tokio::sync::Mutex::new(HashMap::new()),
            turn_timeout: DEFAULT_TURN_TIMEOUT,
            pending_wait: DEFAULT_PENDING_WAIT,
        })
    }

    /// Publish the current WSS outbound queue. The returned generation is a
    /// capability for teardown, not a protocol field.
    pub fn attach_outbound(&self, replies: mpsc::UnboundedSender<Message>) -> u64 {
        self.attach_sender(OutboundSender::Unbounded(replies))
    }

    /// Production WSS path: a full bounded queue leaves the event unacknowledged
    /// in SQLite instead of growing memory without limit.
    pub fn attach_bounded_outbound(&self, replies: mpsc::Sender<Message>) -> u64 {
        self.attach_sender(OutboundSender::Bounded(replies))
    }

    fn attach_sender(&self, replies: OutboundSender) -> u64 {
        let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
        outbound.generation = outbound.generation.checked_add(1).unwrap_or(1);
        outbound.replies = if self.shutting_down.load(Ordering::SeqCst) {
            None
        } else {
            Some(replies)
        };
        outbound.managed = true;
        outbound.generation
    }

    /// Disconnect only if the callback still belongs to the active generation.
    /// A late close from an old socket must not detach its replacement.
    pub fn detach_outbound(&self, generation: u64) {
        let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
        if outbound.generation == generation {
            outbound.replies = None;
        }
    }

    fn ensure_outbound(&self, replies: &mpsc::UnboundedSender<Message>) {
        let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
        if !outbound.managed && outbound.replies.is_none() {
            outbound.generation = outbound.generation.checked_add(1).unwrap_or(1);
            outbound.replies = Some(OutboundSender::Unbounded(replies.clone()));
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

    /// Bounded local event spill limits; tests can use smaller windows without
    /// changing the production defaults or the wire protocol.
    pub fn with_event_buffer_limits(mut self, max_events: usize, max_bytes: usize) -> Self {
        assert!(max_events > 0 && max_bytes > 0);
        self.store.event_buffer_max_events = max_events;
        self.store.event_buffer_max_bytes = max_bytes;
        self
    }

    /// #39 will call this only after an explicit Server acknowledgement. Local
    /// queueing and socket writes never acknowledge or replay events by themselves.
    pub fn acknowledge_buffered_events(
        &self,
        session_id: &str,
        through_sequence: i64,
    ) -> Result<(), ChatStoreError> {
        self.store.acknowledge_events(session_id, through_sequence)
    }

    pub fn spawn_submit(
        self: &std::sync::Arc<Self>,
        submit: ChatSubmit,
        replies: mpsc::UnboundedSender<Message>,
    ) {
        let service = std::sync::Arc::clone(self);
        self.spawn_request_task(async move { service.handle_submit(submit, replies).await });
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
    /// reconnect. Abort service-owned work before dropping every adapter so no
    /// child process can outlive revocation or a fatal connection failure.
    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        {
            let mut outbound = self.outbound.lock().unwrap_or_else(|p| p.into_inner());
            outbound.replies = None;
            outbound.managed = true;
        }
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
        self.active_requests.lock().await.clear();
        self.pending_interactions.lock().await.clear();
        self.adapters.lock().await.clear();
    }

    fn ack_frame(&self, submit: &ChatSubmit, ok: bool, error: Option<&str>) -> ChatAck {
        ChatAck {
            message_type: CHAT_ACK_TYPE.to_owned(),
            request_id: submit.request_id.clone(),
            environment_id: self.environment_id.clone(),
            session_id: submit.session_id.clone(),
            ok,
            error: error.map(str::to_owned),
            interactions: if ok {
                vec!["permission".to_owned(), "question".to_owned()]
            } else {
                Vec::new()
            },
            supports_interrupt: ok,
        }
    }

    fn send_ack(&self, replies: &mpsc::UnboundedSender<Message>, ack: ChatAck) {
        if let Ok(serialized) = serde_json::to_string(&ack) {
            let _ = replies.send(Message::Text(serialized.into()));
        }
    }

    fn persist_and_deliver(&self, frame: &ChatEventFrame) -> PersistDelivery {
        let Ok(serialized) = serde_json::to_string(frame) else {
            return PersistDelivery::WireRejected;
        };
        if serialized.len() > DAEMON_WS_MAX_MESSAGE_BYTES {
            return PersistDelivery::WireRejected;
        }
        let Ok(event_json) = serde_json::to_string(&frame.event) else {
            return PersistDelivery::WireRejected;
        };
        if !matches!(
            self.store
                .append_event(&frame.session_id, &frame.request_id, &event_json),
            Ok(true)
        ) {
            return PersistDelivery::StoreStopped;
        }
        // A closed connection is only a transport transition: the durable
        // unacknowledged row remains available for #39 replay.
        let replies = self
            .outbound
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replies
            .clone();
        if let Some(replies) = replies {
            let _ = replies.try_send(Message::Text(serialized.into()));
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

    fn request_row(submit: &ChatSubmit, native: Option<String>, now: i64) -> RequestRow {
        RequestRow {
            request_id: submit.request_id.clone(),
            clowder_session_id: submit.session_id.clone(),
            environment_id: submit.environment_id.clone(),
            instance_id: submit.instance_id.clone(),
            _native_session_id: native,
            directory: submit.directory.clone(),
            provider_id: submit.provider_id.clone(),
            model_id: submit.model_id.clone(),
            variant: submit.variant.clone(),
            text: submit.text.clone(),
            status: "pending".to_owned(),
            error: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn validate_identity(&self, submit: &ChatSubmit) -> Result<(), &'static str> {
        if submit.message_type != CHAT_SUBMIT_TYPE {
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
        Ok(())
    }

    fn validate_binding_fields(&self, submit: &ChatSubmit) -> Result<(), &'static str> {
        if !clowder_protocol::is_valid_instance_id(&submit.instance_id)
            || !valid_directory(&submit.directory)
            || !valid_model_label(&submit.provider_id, 256)
            || !valid_model_label(&submit.model_id, 256)
            || !valid_model_label(&submit.variant, 128)
            || submit.text.trim().is_empty()
            || submit.text.len() > MAX_TEXT_BYTES
            || submit.text.contains('\0')
        {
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
        let model = ModelSelection::new(
            submit.provider_id.clone(),
            submit.model_id.clone(),
            submit.variant.clone(),
        );
        let cfg = self.instance_config(&def, &submit.instance_id, &model);
        let canonical =
            match OpenCodeAdapter::new(cfg).validate_directory(Path::new(&submit.directory)) {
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

    fn instance_config(
        &self,
        def: &InstanceDef,
        instance_id: &str,
        model: &ModelSelection,
    ) -> InstanceConfig {
        let root = def.root.join(format!(
            "chat-{instance_id}-{}",
            stable_tag(&model.display())
        ));
        InstanceConfig::new(
            instance_id,
            def.binary.clone(),
            root,
            def.allowed_directories.clone(),
            model.clone(),
        )
    }

    fn adapter_key(instance_id: &str, model: &ModelSelection) -> String {
        format!("{instance_id}\0{}", model.display())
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
        instance_id: &str,
        model: &ModelSelection,
    ) -> Result<std::sync::Arc<OpenCodeAdapter>, AdapterError> {
        let key = Self::adapter_key(instance_id, model);
        {
            let adapters = self.adapters.lock().await;
            if let Some(existing) = adapters.get(&key) {
                return Ok(std::sync::Arc::clone(existing));
            }
        }
        // Launch per adapter key so different instances/models may start
        // concurrently while the same key is serialized and reused.
        let launch_lock = self.adapter_launch_lock(&key).await;
        let _launch_guard = launch_lock.lock().await;
        {
            let adapters = self.adapters.lock().await;
            if let Some(existing) = adapters.get(&key) {
                return Ok(std::sync::Arc::clone(existing));
            }
        }
        let cfg = self.instance_config(def, instance_id, model);
        let launched = OpenCodeAdapter::new(cfg).launch().await?;
        let adapter = std::sync::Arc::new(launched);
        let mut adapters = self.adapters.lock().await;
        if let Some(existing) = adapters.get(&key) {
            return Ok(std::sync::Arc::clone(existing));
        }
        adapters.insert(key, std::sync::Arc::clone(&adapter));
        Ok(adapter)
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
        self.active_requests.lock().await.remove(key);
        self.clear_request_interactions(key).await;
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
        let active = self.active_requests.lock().await.get(&active_key).cloned();
        let Some(active) = active else {
            let outcome =
                if self.active_requests.lock().await.keys().any(|key| {
                    key.request_id == reply.request_id && key.session_id != reply.session_id
                }) {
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
                            && upstream.id == local.id =>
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
                        match pending
                            .adapter
                            .reply_permission(
                                &pending.native_session_id,
                                &key.item_id,
                                decision,
                                reply.message.as_deref(),
                            )
                            .await
                        {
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
                            && matches!(detail.state, FormState::Pending) =>
                    {
                        match pending
                            .adapter
                            .reply_form(
                                &pending.native_session_id,
                                &key.item_id,
                                Self::native_answer(answer),
                            )
                            .await
                        {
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
                            && matches!(detail.state, FormState::Pending) =>
                    {
                        match pending
                            .adapter
                            .cancel_form(
                                &pending.native_session_id,
                                &key.item_id,
                                reply.message.as_deref(),
                            )
                            .await
                        {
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
        let active = self.active_requests.lock().await.get(&active_key).cloned();
        let Some(active) = active else {
            let outcome =
                if self.active_requests.lock().await.keys().any(|key| {
                    key.request_id == stop.request_id && key.session_id != stop.session_id
                }) {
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
        // The active request is registered before adapter resolution so a
        // stop frame racing a cold adapter launch never sees not_active; wait
        // for the launch result before deciding whether the interrupt can be
        // forwarded.
        let mut adapter_rx = active.adapter.clone();
        let adapter = loop {
            if let Some(resolved) = adapter_rx.borrow().clone() {
                break resolved;
            }
            if adapter_rx.changed().await.is_err() {
                break None;
            }
        };
        let Some(adapter) = adapter else {
            self.send_stop_ack(&replies, &stop, StopOutcome::Failed);
            return;
        };
        // Serialize repeated stop frames for the same active turn. The first
        // caller performs the upstream interrupt; later callers observe the
        // forwarded flag and converge to the same idempotent acknowledgement.
        let mut forwarded = active.stop_forwarded.lock().await;
        if *forwarded {
            self.send_stop_ack(&replies, &stop, StopOutcome::Accepted);
            return;
        }
        let outcome = match adapter.interrupt(&active.native_session_id).await {
            Ok(true) => {
                *forwarded = true;
                // A confirmed interrupt cancels pending permissions/forms
                // upstream; drop local pending entries so late replies cannot
                // still target them before terminal(interrupted) arrives.
                self.clear_request_interactions(&active_key).await;
                StopOutcome::Accepted
            }
            Ok(false) => StopOutcome::NotActive,
            Err(error) => Self::map_stop_error(&error),
        };
        drop(forwarded);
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
            AdapterError::InvalidModelSelection { .. } | AdapterError::ModelUnavailable { .. } => {
                "tool_unavailable"
            }
            _ => "query_failed",
        }
    }

    fn respond_row(
        &self,
        replies: &mpsc::UnboundedSender<Message>,
        submit: &ChatSubmit,
        existing: RequestRow,
    ) {
        if !existing.matches_submit(submit) {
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
    ) {
        if !existing.matches_submit(submit) {
            self.send_ack(
                replies,
                self.ack_frame(submit, false, Some("request_conflict")),
            );
            return;
        }
        if existing.status != "pending" {
            self.respond_row(replies, submit, existing);
            return;
        }
        let deadline = tokio::time::Instant::now() + self.pending_wait;
        loop {
            if tokio::time::Instant::now() >= deadline {
                self.respond_row(replies, submit, existing);
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            match self.store.find_request(&submit.request_id) {
                Ok(Some(row)) if row.status != "pending" => {
                    self.respond_row(replies, submit, row);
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
        if let Err(code) = self.validate_binding_fields(&submit) {
            let row = Self::request_row(&submit, None, ChatStore::now());
            let _ = self.store.record_failed_new(&row, code);
            self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
            return;
        }
        // Existing requests are answered from persisted state before any
        // current directory/instance availability checks (B03).
        match self.store.find_request(&submit.request_id) {
            Ok(Some(existing)) => {
                self.respond_existing(&replies, &submit, existing).await;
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
        let request = Self::request_row(&submit, None, ChatStore::now());
        match self.store.begin_request(&request) {
            Ok(BeginOutcome::Existing(existing)) => {
                self.respond_existing(&replies, &submit, *existing).await;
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
        let (native_session_id, session_row, new_session) = if let Some(session) = stored_session {
            let binding_matches = session.environment_id == submit.environment_id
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
            (session.native_session_id.clone(), session, false)
        } else {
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
            let adapter = match self.adapter_for(&def, &submit.instance_id, &model).await {
                Ok(adapter) => adapter,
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
                    let _ = self.store.finish_failed(&submit.request_id, code);
                    drop(session_guard);
                    self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
                    return;
                }
            }
            let info = match adapter.create_session(&canonical).await {
                Ok(info) => info,
                Err(error) => {
                    let code = Self::map_error(&error);
                    let _ = self.store.finish_failed(&submit.request_id, code);
                    drop(session_guard);
                    self.send_ack(&replies, self.ack_frame(&submit, false, Some(code)));
                    return;
                }
            };
            if !valid_opaque(&info.id, MAX_ID_CHARS) {
                let _ = self.store.finish_failed(&submit.request_id, "query_failed");
                drop(session_guard);
                self.send_ack(
                    &replies,
                    self.ack_frame(&submit, false, Some("query_failed")),
                );
                return;
            }
            let now = ChatStore::now();
            let session = SessionRow {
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
            (info.id, session, true)
        };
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
        let completed = self.spawn_turn(submit, def, canonical, model, native_session_id);
        // Preserve the caller's completion semantics without owning the actual
        // execution future. Aborting this wait during WSS teardown cannot drop
        // ActiveTurn, its SSE stream, or the adapter's child process.
        let _ = completed.await;
    }

    fn spawn_turn(
        self: &std::sync::Arc<Self>,
        submit: ChatSubmit,
        def: InstanceDef,
        canonical: PathBuf,
        model: ModelSelection,
        native_session_id: String,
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
            return completed_rx;
        }
        let task = tokio::spawn(async move {
            service
                .run_turn(&submit, &def, &canonical, &model, &native_session_id)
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

    async fn run_turn(
        self: &std::sync::Arc<Self>,
        submit: &ChatSubmit,
        def: &InstanceDef,
        canonical: &Path,
        model: &ModelSelection,
        native_session_id: &str,
    ) {
        // Cross-adapter per-native-session mutual exclusion lives at the
        // service layer so adapter cache eviction can never bypass it.
        let turn_lock = self
            .native_turn_lock(&submit.instance_id, native_session_id)
            .await;
        let _turn_guard = turn_lock.lock().await;
        let active_key = ActiveRequestKey {
            session_id: submit.session_id.clone(),
            request_id: submit.request_id.clone(),
        };
        // Register the active turn before resolving/launching the adapter so
        // chat_stop can never race ahead and observe not_active during a cold
        // adapter launch; handle_stop waits on this watch channel until the
        // adapter result is published.
        let (adapter_tx, adapter_rx) = tokio::sync::watch::channel(None);
        self.active_requests.lock().await.insert(
            active_key.clone(),
            ActiveRequest {
                environment_id: submit.environment_id.clone(),
                native_session_id: native_session_id.to_owned(),
                adapter: adapter_rx,
                stop_forwarded: std::sync::Arc::new(tokio::sync::Mutex::new(false)),
            },
        );
        let startup = AdapterStartup {
            result: self.adapter_for(def, &submit.instance_id, model).await,
            ready: adapter_tx,
        };
        self.run_turn_inner(submit, canonical, model, native_session_id, startup)
            .await;
        self.clear_active_request(&active_key).await;
    }

    async fn run_turn_inner(
        self: &std::sync::Arc<Self>,
        submit: &ChatSubmit,
        canonical: &Path,
        model: &ModelSelection,
        native_session_id: &str,
        startup: AdapterStartup,
    ) {
        let AdapterStartup {
            result: adapter_result,
            ready: adapter_tx,
        } = startup;
        let adapter = match adapter_result {
            Ok(adapter) => adapter,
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
        if let Err(error) = adapter
            .adopt_session(native_session_id, canonical, model)
            .await
        {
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
        let mut turn = match adapter.open_turn(native_session_id, &submit.text).await {
            Ok(turn) => turn,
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
        // Publish readiness only after session ownership is verified and the
        // upstream prompt turn is open, so a queued stop can never reach an
        // idle upstream session and receive a misleading interrupted:false.
        let _ = adapter_tx.send(Some(Some(std::sync::Arc::clone(&adapter))));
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
                    return;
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
                return;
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
    }
}

/// FNV-1a is a fixed, cross-version stable tag for deriving an isolated
/// instance root from the model selection; Rust's DefaultHasher is not stable.
fn stable_tag(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod wire_fallback_tests {
    use super::*;

    #[test]
    fn wire_oversized_non_text_event_emits_safe_incomplete_terminal() {
        let work = tempfile::tempdir().unwrap();
        let account = current_system_account().unwrap();
        let service = ChatService::new("env_pair", account, Vec::new(), work.path()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        service.attach_outbound(tx);
        let submit = ChatSubmit {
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
        let db = Connection::open(work.path().join("chat.sqlite")).unwrap();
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
