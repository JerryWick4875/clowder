use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

pub mod development;
mod migration;
mod organization;
pub use migration::migrate_snapshot;
pub use organization::{OrganizationChange, OrganizationWrite, SessionOrganization};

#[derive(Debug)]
pub(crate) enum ControlWriteError {
    Store(StoreError),
    Delegation(crate::delegation_db::DelegationDbError),
}

impl From<StoreError> for ControlWriteError {
    fn from(value: StoreError) -> Self {
        Self::Store(value)
    }
}

impl From<rusqlite::Error> for ControlWriteError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Store(StoreError::Sqlite(value))
    }
}

impl From<crate::delegation_db::DelegationDbError> for ControlWriteError {
    fn from(value: crate::delegation_db::DelegationDbError) -> Self {
        Self::Delegation(value)
    }
}

/// Current Clowder database schema version stored in SQLite `user_version`.
///
/// Version 12 adds internal development requests without granting any authority.
/// Normal opens never migrate.
pub const SCHEMA_VERSION: i64 = 12;

const BOT_MEMORY_SQL: &str = "CREATE TABLE bot_memory (
    bot_id TEXT PRIMARY KEY REFERENCES bots(id) ON DELETE CASCADE,
    native INTEGER NOT NULL CHECK (native IN (0, 1)),
    scope TEXT NOT NULL CHECK (length(scope) = 64 AND scope NOT GLOB '*[^a-f0-9]*'),
    proof TEXT NOT NULL CHECK (length(proof) = 64 AND proof NOT GLOB '*[^a-f0-9]*')
) STRICT";

const BOT_REMINDERS_SQL: &str = "CREATE TABLE bot_reminders (
    bot_id TEXT PRIMARY KEY REFERENCES bots(id) ON DELETE CASCADE,
    minute_utc INTEGER NOT NULL CHECK (minute_utc BETWEEN 0 AND 1439),
    enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    revision INTEGER NOT NULL CHECK (revision > 0),
    effective_at INTEGER NOT NULL CHECK (effective_at >= 0)
) STRICT";

const SESSION_ORGANIZATION_SQL: &str = "CREATE TABLE session_organization (
    session_id TEXT PRIMARY KEY REFERENCES chat_sessions(id) ON DELETE CASCADE,
    title TEXT,
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    revision INTEGER NOT NULL CHECK (revision > 0)
) STRICT";

const V1_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS accounts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        username TEXT NOT NULL UNIQUE,
        password_hash TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        capabilities TEXT NOT NULL DEFAULT '[\"read_targets\",\"write_sessions\",\"control_interactions\",\"control_stop\",\"manage_tokens\",\"files\",\"bot\",\"delegation\"]'
    );
    CREATE TABLE IF NOT EXISTS login_sessions (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        token_hash BLOB NOT NULL UNIQUE,
        account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        csrf_token TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_login_sessions_account
        ON login_sessions(account_id);
    CREATE TABLE IF NOT EXISTS environments (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );
";

const V2_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS environment_identities (
        environment_id TEXT PRIMARY KEY
            REFERENCES environments(id) ON DELETE CASCADE,
        device_name TEXT NOT NULL,
        system_account TEXT NOT NULL,
        status TEXT NOT NULL CHECK (status IN ('active', 'revoked')),
        credential_hash BLOB,
        credential_issued_at INTEGER,
        created_at INTEGER NOT NULL,
        revoked_at INTEGER
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_environment_identities_credential
        ON environment_identities(credential_hash);
    CREATE TABLE IF NOT EXISTS pairing_invitations (
        id TEXT PRIMARY KEY,
        token_hash BLOB NOT NULL,
        created_by_account_id INTEGER NOT NULL
            REFERENCES accounts(id) ON DELETE CASCADE,
        created_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL,
        status TEXT NOT NULL CHECK (
            status IN ('pending', 'claimed', 'approved', 'consumed', 'rejected')
        ),
        device_name TEXT,
        system_account TEXT,
        claim_token_hash BLOB,
        claim_token_issued_at INTEGER,
        claimed_at INTEGER,
        approved_at INTEGER,
        rejected_at INTEGER,
        consumed_at INTEGER,
        environment_id TEXT REFERENCES environments(id) ON DELETE SET NULL
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_pairing_invitations_token
        ON pairing_invitations(token_hash);
    CREATE UNIQUE INDEX IF NOT EXISTS idx_pairing_invitations_claim_token
        ON pairing_invitations(claim_token_hash);
    CREATE INDEX IF NOT EXISTS idx_pairing_invitations_created
        ON pairing_invitations(created_at);
";

const V3_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS chat_sessions (
        id TEXT PRIMARY KEY,
        account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        environment_id TEXT NOT NULL,
        instance_id TEXT NOT NULL,
        directory TEXT NOT NULL,
        canonical_directory TEXT NOT NULL,
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        variant TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        bot_id TEXT REFERENCES bots(id) ON DELETE SET NULL,
        bot_snapshot TEXT,
        CHECK (bot_id IS NULL OR bot_snapshot IS NOT NULL)
    );
    CREATE INDEX IF NOT EXISTS idx_chat_sessions_account
        ON chat_sessions(account_id, created_at);
    CREATE INDEX IF NOT EXISTS idx_chat_sessions_bot
        ON chat_sessions(account_id, bot_id, updated_at);
    CREATE TABLE IF NOT EXISTS chat_requests (
        request_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
        account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        environment_id TEXT NOT NULL,
        instance_id TEXT NOT NULL,
        directory TEXT NOT NULL,
        canonical_directory TEXT NOT NULL,
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        variant TEXT NOT NULL,
        text TEXT NOT NULL,
        references_json TEXT NOT NULL CHECK (length(references_json) <= 32768),
        state TEXT NOT NULL CHECK (state IN ('submitting', 'accepted', 'failed', 'uncertain')),
        error TEXT,
        attempt_id TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_chat_requests_session
        ON chat_requests(session_id, created_at);
    CREATE TABLE IF NOT EXISTS chat_events (
        session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
        request_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        daemon_seq INTEGER CHECK (daemon_seq IS NULL OR daemon_seq > 0),
        event_id TEXT,
        kind TEXT NOT NULL,
        payload TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        PRIMARY KEY (session_id, seq)
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_chat_events_session_daemon_seq
        ON chat_events(session_id, daemon_seq) WHERE daemon_seq IS NOT NULL;
    CREATE UNIQUE INDEX IF NOT EXISTS idx_chat_events_session_event_id
        ON chat_events(session_id, event_id) WHERE event_id IS NOT NULL;
";

const V4_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS chat_interactions (
        session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
        interaction_id TEXT NOT NULL,
        request_id TEXT NOT NULL REFERENCES chat_requests(request_id) ON DELETE CASCADE,
        environment_id TEXT NOT NULL,
        connection_generation INTEGER NOT NULL,
        kind TEXT NOT NULL CHECK (kind IN ('permission', 'question')),
        item_id TEXT NOT NULL,
        state TEXT NOT NULL CHECK (state IN ('pending', 'claimed', 'applied', 'expired', 'not_pending', 'failed', 'uncertain')),
        spec_json TEXT NOT NULL,
        decision TEXT CHECK (decision IS NULL OR decision IN ('once', 'reject', 'reply', 'cancel')),
        answer_summary TEXT,
        outcome TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (session_id, interaction_id)
    );
    CREATE INDEX IF NOT EXISTS idx_chat_interactions_session_state
        ON chat_interactions(session_id, state);
";

const V5_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS chat_session_recovery (
        session_id TEXT PRIMARY KEY REFERENCES chat_sessions(id) ON DELETE CASCADE,
        needs_verification INTEGER NOT NULL DEFAULT 0 CHECK (needs_verification IN (0, 1)),
        verification_reason TEXT,
        continuation_unavailable_reason TEXT,
        updated_at INTEGER NOT NULL
    );
";

const V6_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS bots (
        id TEXT PRIMARY KEY,
        account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        environment_id TEXT NOT NULL,
        instance_id TEXT NOT NULL,
        directory TEXT NOT NULL,
        canonical_directory TEXT NOT NULL,
        connection_generation INTEGER NOT NULL CHECK (connection_generation > 0),
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        variant TEXT NOT NULL,
        prompt TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL DEFAULT 'enabled' CHECK (status IN ('enabled', 'disabled', 'deleted')),
        version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
        deleted_at INTEGER,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_bots_account_name ON bots(account_id, name);
    CREATE INDEX IF NOT EXISTS idx_bots_account ON bots(account_id, created_at);
    CREATE TABLE IF NOT EXISTS external_tokens (
        id TEXT PRIMARY KEY,
        token_hash BLOB NOT NULL UNIQUE,
        account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        creation_scope TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL,
        revoked_at INTEGER
    );
    CREATE INDEX IF NOT EXISTS idx_external_tokens_account
        ON external_tokens(account_id, created_at);
    CREATE TABLE IF NOT EXISTS device_codes (
        code_hash BLOB PRIMARY KEY,
        user_code TEXT NOT NULL UNIQUE,
        client_name TEXT NOT NULL,
        requested_scope TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL,
        status TEXT NOT NULL CHECK (status IN ('pending','approved','denied','cancelled','expired','consumed')),
        account_id INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
        token_id TEXT,
        token_hash BLOB,
        confirmed_at INTEGER
    );
    CREATE INDEX IF NOT EXISTS idx_device_codes_expires ON device_codes(expires_at);
    CREATE TABLE IF NOT EXISTS chat_idempotency (
        account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        client_key TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        request_id TEXT NOT NULL REFERENCES chat_requests(request_id) ON DELETE CASCADE,
        created_at INTEGER NOT NULL,
        PRIMARY KEY (account_id, client_key)
    );
    CREATE INDEX IF NOT EXISTS idx_chat_idempotency_account
        ON chat_idempotency(account_id, created_at);
    CREATE UNIQUE INDEX IF NOT EXISTS idx_chat_idempotency_request
        ON chat_idempotency(request_id);
";

const CHAT_SESSIONS_TABLE_DEF: &str = "CREATE TABLE chat_sessions (
    id TEXT PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    environment_id TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    directory TEXT NOT NULL,
    canonical_directory TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    variant TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    bot_id TEXT REFERENCES bots(id) ON DELETE SET NULL,
    bot_snapshot TEXT,
    CHECK (bot_id IS NULL OR bot_snapshot IS NOT NULL)
)";
const CHAT_REQUESTS_TABLE_DEF: &str = "CREATE TABLE chat_requests (
    request_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    environment_id TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    directory TEXT NOT NULL,
    canonical_directory TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    variant TEXT NOT NULL,
    text TEXT NOT NULL,
    references_json TEXT NOT NULL CHECK (length(references_json) <= 32768),
    state TEXT NOT NULL CHECK (state IN ('submitting', 'accepted', 'failed', 'uncertain')),
    error TEXT,
    attempt_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
)";
const CHAT_EVENTS_TABLE_DEF: &str = "CREATE TABLE chat_events (
    session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
    request_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    daemon_seq INTEGER CHECK (daemon_seq IS NULL OR daemon_seq > 0),
    event_id TEXT,
    kind TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (session_id, seq)
)";
const CHAT_EVENTS_DAEMON_SEQ_INDEX_DEF: &str =
    "CREATE UNIQUE INDEX idx_chat_events_session_daemon_seq
    ON chat_events(session_id, daemon_seq) WHERE daemon_seq IS NOT NULL";
const CHAT_EVENTS_EVENT_ID_INDEX_DEF: &str = "CREATE UNIQUE INDEX idx_chat_events_session_event_id
    ON chat_events(session_id, event_id) WHERE event_id IS NOT NULL";
const CHAT_INTERACTIONS_TABLE_DEF: &str = "CREATE TABLE chat_interactions (
    session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
    interaction_id TEXT NOT NULL,
    request_id TEXT NOT NULL REFERENCES chat_requests(request_id) ON DELETE CASCADE,
    environment_id TEXT NOT NULL,
    connection_generation INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('permission', 'question')),
    item_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'claimed', 'applied', 'expired', 'not_pending', 'failed', 'uncertain')),
    spec_json TEXT NOT NULL,
    decision TEXT CHECK (decision IS NULL OR decision IN ('once', 'reject', 'reply', 'cancel')),
    answer_summary TEXT,
    outcome TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (session_id, interaction_id)
)";
const CHAT_SESSION_RECOVERY_TABLE_DEF: &str = "CREATE TABLE chat_session_recovery (
    session_id TEXT PRIMARY KEY REFERENCES chat_sessions(id) ON DELETE CASCADE,
    needs_verification INTEGER NOT NULL DEFAULT 0 CHECK (needs_verification IN (0, 1)),
    verification_reason TEXT,
    continuation_unavailable_reason TEXT,
    updated_at INTEGER NOT NULL
)";
const CHAT_IDEMPOTENCY_TABLE_DEF: &str = "CREATE TABLE chat_idempotency (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    client_key TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    request_id TEXT NOT NULL REFERENCES chat_requests(request_id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (account_id, client_key)
)";
const BOTS_TABLE_DEF: &str = "CREATE TABLE bots (
    id TEXT PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    environment_id TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    directory TEXT NOT NULL,
    canonical_directory TEXT NOT NULL,
    connection_generation INTEGER NOT NULL CHECK (connection_generation > 0),
    provider_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    variant TEXT NOT NULL,
    prompt TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'enabled' CHECK (status IN ('enabled', 'disabled', 'deleted')),
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    deleted_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
)";

#[derive(Debug)]
pub enum StartChatRequestResult {
    Created(ChatRequestRecord),
    IdempotencyHit(ChatRequestRecord),
    RequestIdHit(ChatRequestRecord),
}

#[derive(Debug)]
pub enum StoreError {
    AlreadyInitialized,
    Uninitialized,
    ExistingEmptyFile,
    UnsupportedSchema(i64),
    WalMode,
    ForeignObjects,
    InvalidSchema,
    UnsafePath(String),
    InvitationNotFound,
    InvitationUnavailable,
    InvitationExpired,
    InvitationConsumed,
    EnvironmentNotFound,
    RequestConflict,
    TokenLimitReached,
    TokenScopeExceeded,
    TokenInvalidScope,
    TokenNotFound,
    TokenAlreadyRevoked,
    IdempotencyConflict,
    DeviceCodeLimitReached,
    BotNameTaken,
    BotNotFound,
    BotVersionConflict,
    BotSessionInvalid,
    BotSessionConflict,
    BotDisabled,
    BotDeleted,
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyInitialized => f.write_str("database already has an account"),
            Self::Uninitialized => f.write_str("database is not initialized"),
            Self::ExistingEmptyFile => f.write_str("existing empty file is not a new database"),
            Self::UnsupportedSchema(found) => {
                write!(
                    f,
                    "unsupported database schema version {found} (expected {SCHEMA_VERSION})"
                )
            }
            Self::WalMode => f.write_str("SQLite WAL mode is not currently supported"),
            Self::ForeignObjects => f.write_str("database contains non-Clowder objects"),
            Self::InvalidSchema => f.write_str("database schema does not match Clowder"),
            Self::UnsafePath(reason) => write!(f, "unsafe database path: {reason}"),
            Self::InvitationNotFound => f.write_str("pairing invitation not found"),
            Self::InvitationUnavailable => f.write_str("pairing invitation cannot be used"),
            Self::InvitationExpired => f.write_str("pairing invitation has expired"),
            Self::InvitationConsumed => f.write_str("pairing invitation was already consumed"),
            Self::EnvironmentNotFound => f.write_str("environment not found"),
            Self::RequestConflict => {
                f.write_str("chat request id is already owned by another account")
            }
            Self::TokenLimitReached => f.write_str("active external token limit reached"),
            Self::TokenScopeExceeded => f.write_str("external token scope exceeds authority"),
            Self::TokenInvalidScope => f.write_str("external token scope is invalid"),
            Self::TokenNotFound => f.write_str("external token not found"),
            Self::TokenAlreadyRevoked => f.write_str("external token is already revoked"),
            Self::IdempotencyConflict => {
                f.write_str("client idempotency key fingerprint conflicts")
            }
            Self::DeviceCodeLimitReached => f.write_str("pending device code limit reached"),
            Self::BotNameTaken => f.write_str("bot name already exists for this owner"),
            Self::BotNotFound => f.write_str("bot not found"),
            Self::BotVersionConflict => f.write_str("bot version does not match"),
            Self::BotSessionInvalid => f.write_str("bot session association is invalid"),
            Self::BotSessionConflict => {
                f.write_str("bot session snapshot conflicts with current version")
            }
            Self::BotDisabled => f.write_str("bot is disabled"),
            Self::BotDeleted => f.write_str("bot is deleted"),
            Self::Sqlite(err) => write!(f, "SQLite error: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

/// Operator-facing message for a non-empty database without a Clowder schema.
pub fn foreign_objects_message(path: &Path) -> String {
    format!(
        "拒绝初始化数据库 {}：文件中已有非 Clowder 的数据对象（user_version 为 0），无法确认是空数据库。现有数据库文件、表和权限保持不变；请确认 --database 指向新路径或备份后移走旧文件。",
        path.display()
    )
}

/// Operator-facing message for an existing empty file passed to `init`.
pub fn existing_empty_message(path: &Path) -> String {
    format!(
        "拒绝初始化数据库 {}：路径已存在但为空文件，不能把已有陌生文件当作新库。现有文件及其权限保持不变；请确认 --database 指向新路径，或备份后移走旧文件。",
        path.display()
    )
}

/// Operator-facing message for SQLite databases in WAL mode, which Clowder does not support.
pub fn wal_unsupported_message(path: &Path) -> String {
    format!(
        "拒绝打开数据库 {}：检测到 SQLite WAL 模式（主文件 header 的读写版本为 WAL，或存在相邻 -wal/-shm 文件）。当前 Clowder Server 只支持默认回滚日志模式的 SQLite 数据库，不支持 WAL 模式；现有数据库文件、`-wal`/`-shm` 文件与权限保持不变，请使用尚不存在的新路径重新运行 clowder-server init 创建新数据库。",
        path.display()
    )
}

/// Operator-facing message for a database path that is not a regular file.
pub fn unsafe_path_message(path: &Path, reason: &str) -> String {
    format!(
        "拒绝打开数据库 {}：{reason}。数据库必须是常规文件，不能是符号链接、目录或其他特殊文件；现有文件、链接与权限保持不变。",
        path.display()
    )
}

/// Operator-facing message for a current-version header whose schema is not Clowder's.
pub fn invalid_schema_message(path: &Path) -> String {
    format!(
        "拒绝打开数据库 {}：schema 版本为 {SCHEMA_VERSION}，但表结构与 Clowder 不匹配，无法识别为当前版本的 Clowder 数据库。现有数据库文件、表和权限保持不变；请确认 --database 指向 Clowder 数据库。",
        path.display()
    )
}

/// Operator-facing message for databases whose schema version is not supported.
pub fn unsupported_schema_message(path: &Path, found: i64) -> String {
    if matches!(found, 8..=11) {
        format!(
            "拒绝打开数据库 {}：schema 版本为 {found}，当前支持版本 {SCHEMA_VERSION}。现有数据库文件保持不变。请使用匹配版本，或先停写并核对独立冷备，再用 clowder-server migrate-db --help 查看副本升级步骤。",
            path.display()
        )
    } else if found > SCHEMA_VERSION {
        format!(
            "拒绝打开数据库 {}：其 schema 版本为 {found}，高于当前支持的版本 {SCHEMA_VERSION}，可能由更新版本的 Clowder 创建。请使用匹配版本的 Clowder，或备份后重新运行 clowder-server init 创建新数据库；现有数据库文件保持不变。",
            path.display()
        )
    } else {
        format!(
            "拒绝打开数据库 {}：无法识别的 schema 版本 {found}（当前支持版本 {SCHEMA_VERSION}）。请确认 --database 指向 Clowder 数据库，或备份后重新运行 clowder-server init 创建新数据库；现有数据库文件保持不变。",
            path.display()
        )
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

impl From<std::io::Error> for StoreError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Debug, Clone)]
pub struct Account {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
}

#[derive(Debug, Clone)]
pub struct LoginSession {
    pub id: i64,
    pub account_id: i64,
    pub username: String,
    pub csrf_token: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone)]
pub struct ExternalTokenRecord {
    pub id: String,
    pub account_id: i64,
    pub name: String,
    pub creation_scope: std::collections::BTreeSet<crate::token::Capability>,
    pub created_at: i64,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ExternalTokenAuth {
    pub token: ExternalTokenRecord,
    pub username: String,
    pub effective_scope: std::collections::BTreeSet<crate::token::Capability>,
}

pub struct NewExternalToken<'a> {
    pub id: &'a str,
    pub token_hash: &'a [u8; 32],
    pub account_id: i64,
    pub name: &'a str,
    pub selection: &'a crate::token::ScopeSelection,
    pub caller_token_id: Option<&'a str>,
    pub now: i64,
}

#[derive(Debug, Clone)]
pub enum DevicePoll {
    Pending,
    Authorized {
        token_id: String,
        token_hash: [u8; 32],
    },
    Rejected(String),
}

#[derive(Debug, Clone)]
pub struct DeviceCodeDetails {
    pub code_hash: [u8; 32],
    pub client_name: String,
    pub requested_scope: std::collections::BTreeSet<crate::token::Capability>,
    pub expires_at: i64,
    pub status: String,
}

pub struct DeviceConfirmation<'a> {
    pub code_hash: &'a [u8; 32],
    pub account_id: i64,
    pub approve: bool,
    pub token_id: Option<&'a str>,
    pub token_hash: Option<&'a [u8; 32]>,
    pub token_name: &'a str,
    pub scope: &'a std::collections::BTreeSet<crate::token::Capability>,
    pub now: i64,
}

#[derive(Clone, Debug)]
pub struct BearerControlAuth<'a> {
    pub token_id: &'a str,
    pub capabilities: Vec<crate::token::Capability>,
}

#[derive(Debug, Clone)]
pub struct EnvironmentRecord {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct DirectoryRecord {
    pub id: String,
    pub name: String,
    pub device_name: String,
    pub system_account: String,
    /// `Some("active")`, `Some("revoked")`, or `None` for a legacy unpaired row.
    pub identity_status: Option<String>,
}

#[derive(Debug, Clone)]
pub struct InvitationRecord {
    pub id: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub status: String,
    pub device_name: Option<String>,
    pub system_account: Option<String>,
    pub environment_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingStatus {
    Pending,
    Claimed,
    Approved,
    Consumed,
    Rejected,
    Expired,
}

impl PairingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::Approved => "approved",
            Self::Consumed => "consumed",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
        }
    }

    /// Compute the externally visible status, lazily expiring open invitations.
    pub fn effective(stored: &str, expires_at: i64, now: i64) -> Self {
        if matches!(stored, "pending" | "claimed" | "approved") && expires_at <= now {
            return Self::Expired;
        }
        match stored {
            "pending" => Self::Pending,
            "claimed" => Self::Claimed,
            "approved" => Self::Approved,
            "consumed" => Self::Consumed,
            "rejected" => Self::Rejected,
            _ => Self::Expired,
        }
    }
}

#[derive(Debug, Clone)]
pub struct InvitationView {
    pub id: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub status: PairingStatus,
    pub device_name: Option<String>,
    pub system_account: Option<String>,
    pub environment_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DaemonIdentity {
    pub environment_id: String,
    pub status: String,
    pub device_name: String,
    pub system_account: String,
}

#[derive(Debug, Clone)]
pub struct CompletedInvitation {
    pub environment_id: String,
    pub device_name: String,
    pub system_account: String,
}

impl std::fmt::Debug for ChatSessionRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatSessionRecord")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

pub(crate) struct SessionDirectoryEntry {
    pub session: ChatSessionRecord,
    pub organization: Option<SessionOrganization>,
}

#[derive(Clone)]
pub struct ChatSessionRecord {
    pub id: String,
    pub account_id: i64,
    pub environment_id: String,
    pub instance_id: String,
    pub directory: String,
    pub canonical_directory: String,
    pub provider_id: String,
    pub model_id: String,
    pub variant: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub device_name: String,
    pub system_account: String,
    pub first_message: Option<String>,
    pub needs_verification: bool,
    pub verification_reason: Option<String>,
    pub continuation_unavailable_reason: Option<String>,
    pub bot_id: Option<String>,
    pub bot_snapshot: Option<String>,
}

impl std::fmt::Debug for BotRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BotRecord")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BotReminder {
    pub minute_utc: u16,
    pub enabled: bool,
    pub revision: i64,
    pub effective_at: i64,
}

impl BotReminder {
    pub fn due_at(&self, now: i64) -> Option<i64> {
        // The UTC slot immediately before next_at is the only possible due reminder.
        let at = self.next_at(now)?.checked_sub(86_400)?;
        (at > self.effective_at).then_some(at)
    }

    pub fn next_at(&self, now: i64) -> Option<i64> {
        if !self.enabled {
            return None;
        }
        let after = now.max(self.effective_at);
        let today = after - after.rem_euclid(86_400);
        let at = today.checked_add(i64::from(self.minute_utc) * 60)?;
        if at > after {
            Some(at)
        } else {
            at.checked_add(86_400)
        }
    }
}

#[derive(Clone)]
pub struct BotRecord {
    pub memory: Option<clowder_protocol::BotMemory>,
    pub reminder: Option<BotReminder>,
    pub id: String,
    pub account_id: i64,
    pub name: String,
    pub environment_id: String,
    pub instance_id: String,
    pub directory: String,
    pub canonical_directory: String,
    pub connection_generation: u64,
    pub provider_id: String,
    pub model_id: String,
    pub variant: String,
    pub prompt: String,
    pub status: String,
    pub version: i64,
    pub deleted_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

pub struct NewBot<'a> {
    pub id: &'a str,
    pub account_id: i64,
    pub name: &'a str,
    pub environment_id: &'a str,
    pub instance_id: &'a str,
    pub directory: &'a str,
    pub canonical_directory: &'a str,
    pub connection_generation: u64,
    pub provider_id: &'a str,
    pub model_id: &'a str,
    pub variant: &'a str,
    pub prompt: &'a str,
    pub authorization: Option<BearerControlAuth<'a>>,
    pub now: i64,
}

pub struct UpdateBot<'a> {
    pub id: &'a str,
    pub account_id: i64,
    pub expected_version: i64,
    pub name: &'a str,
    pub environment_id: &'a str,
    pub instance_id: &'a str,
    pub directory: &'a str,
    pub canonical_directory: &'a str,
    pub connection_generation: u64,
    pub provider_id: &'a str,
    pub model_id: &'a str,
    pub variant: &'a str,
    pub prompt: &'a str,
    pub authorization: Option<BearerControlAuth<'a>>,
    pub now: i64,
}

pub struct BotLifecycle<'a> {
    pub id: &'a str,
    pub account_id: i64,
    pub expected_version: i64,
    pub authorization: Option<BearerControlAuth<'a>>,
    pub now: i64,
}

#[derive(Debug, Clone)]
pub struct ChatRequestRecord {
    pub request_id: String,
    pub session_id: String,
    pub account_id: i64,
    pub environment_id: String,
    pub instance_id: String,
    pub directory: String,
    pub canonical_directory: String,
    pub provider_id: String,
    pub model_id: String,
    pub variant: String,
    pub text: String,
    pub references_json: String,
    pub state: String,
    pub error: Option<String>,
    pub attempt_id: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct ChatEventRecord {
    pub session_id: String,
    pub request_id: String,
    pub seq: i64,
    pub kind: String,
    pub payload: String,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct ChatInteractionRecord {
    pub session_id: String,
    pub interaction_id: String,
    pub request_id: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub kind: String,
    pub item_id: String,
    pub state: String,
    pub spec_json: String,
    pub decision: Option<String>,
    pub answer_summary: Option<String>,
    pub outcome: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewChatInteraction {
    pub session_id: String,
    pub interaction_id: String,
    pub request_id: String,
    pub environment_id: String,
    pub connection_generation: u64,
    pub kind: String,
    pub item_id: String,
    pub spec_json: String,
}

pub struct NewChatEvent {
    pub session_id: String,
    pub request_id: String,
    pub daemon_seq: Option<i64>,
    pub event_id: Option<String>,
    pub kind: String,
    pub payload: String,
    pub interaction: Option<NewChatInteraction>,
    pub expire_interactions: bool,
    pub now: i64,
}

pub enum AppendChatEventResult {
    Inserted {
        records: Vec<ChatEventRecord>,
        max_daemon_seq: i64,
    },
    Duplicate {
        max_daemon_seq: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupRecoveryReport {
    pub converged_requests: usize,
    pub converged_interactions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSessionCursorRecord {
    pub session_id: String,
    pub last_daemon_seq: u64,
    pub active_request_id: Option<String>,
    pub unverified_request_id: Option<String>,
    pub has_accepted_request: bool,
}

pub struct AppliedSyncStatus {
    pub(crate) rebound_pending: bool,
    pub account_id: i64,
    pub instance_id: String,
    pub events: Vec<ChatEventRecord>,
}

pub enum ClaimInteractionResult {
    Claimed(ChatInteractionRecord, ChatEventRecord),
    Conflict(ChatInteractionRecord),
    NotFound,
}

pub enum BeginChatStopResult {
    Created(ChatEventRecord),
    AlreadyPending,
    NoActiveTurn,
}

/// Default and upper bounds for persisted event pages returned by the detail
/// and incremental events endpoints.
pub const CHAT_EVENTS_DEFAULT_LIMIT: usize = 200;
pub const CHAT_EVENTS_MAX_LIMIT: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatEventCursor {
    Latest,
    After(i64),
    Before(i64),
}

#[derive(Debug, Clone)]
pub struct ChatEventPage {
    pub events: Vec<ChatEventRecord>,
    pub latest_seq: i64,
    pub last_seq: i64,
    pub has_more: bool,
    pub next_cursor: Option<i64>,
}

pub struct ChatSessionDetail {
    pub is_delegation_child: bool,
    pub initial_delegation: Option<serde_json::Value>,
    pub session: ChatSessionRecord,
    pub requests: Vec<ChatRequestRecord>,
    pub events: Vec<ChatEventRecord>,
    pub interactions: Vec<ChatInteractionRecord>,
    pub latest_seq: i64,
    pub last_seq: i64,
    pub event_has_more: bool,
    pub next_cursor: Option<i64>,
    pub pending_interaction_count: usize,
    pub active_request_id: Option<String>,
    pub stop_pending: bool,
    pub needs_verification: bool,
    pub verification_reason: Option<String>,
    pub continuation_available: bool,
    pub continuation_unavailable_reason: Option<String>,
}

pub struct Store {
    pub(crate) conn: Mutex<Connection>,
    #[cfg(test)]
    control_authorization_hook: Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync + 'static>>>,
}

impl Store {
    #[cfg(test)]
    pub(crate) fn set_control_authorization_hook(
        &self,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        *self
            .control_authorization_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = hook;
    }

    #[cfg(test)]
    pub(crate) fn run_control_authorization_hook(&self) {
        let hook = self
            .control_authorization_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn start_chat_request_with_controller(
        &self,
        session: &ChatSessionRecord,
        request: &ChatRequestRecord,
        create_session: bool,
        authorization: Option<BearerControlAuth<'_>>,
        idempotency: Option<(&str, &str)>,
        expectation: Option<crate::delegation_db::ControllerExpectation<'_>>,
    ) -> Result<StartChatRequestResult, ControlWriteError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::start_chat_request_tx(
            &tx,
            session,
            request,
            create_session,
            authorization,
            idempotency,
            Some(expectation),
        )?;
        tx.commit()?;
        Ok(result)
    }

    // Binding a key, recovering and retrying each acquire their own writer.
    // Recheck the Bot Bearer's lifetime at that boundary as well.
    fn existing_chat_control_time(authorization: Option<&BearerControlAuth<'_>>, now: i64) -> i64 {
        if authorization
            .is_some_and(|auth| auth.capabilities.contains(&crate::token::Capability::Bot))
        {
            crate::auth::now_unix_secs()
        } else {
            now
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bind_chat_idempotency_with_controller(
        &self,
        session_id: &str,
        account_id: i64,
        client_key: &str,
        fingerprint: &str,
        request_id: &str,
        now: i64,
        authorization: Option<BearerControlAuth<'_>>,
        expectation: Option<crate::delegation_db::ControllerExpectation<'_>>,
    ) -> Result<(), ControlWriteError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Self::existing_chat_control_time(authorization.as_ref(), now);
        crate::delegation_db::ensure_session_controller_tx(
            &tx,
            session_id,
            account_id,
            expectation,
            now,
        )?;
        if let Some(existing) = Self::read_chat_request(&tx, request_id, Some(account_id))?
            && existing.session_id != session_id
        {
            crate::delegation_db::ensure_session_controller_tx(
                &tx,
                &existing.session_id,
                account_id,
                expectation,
                now,
            )?;
        }
        Self::bind_chat_idempotency_tx(
            &tx,
            account_id,
            client_key,
            fingerprint,
            request_id,
            now,
            authorization,
        )?;
        tx.commit()?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn recover_stale_chat_request_with_controller(
        &self,
        session_id: &str,
        request_id: &str,
        account_id: i64,
        attempt_id: &str,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
        expectation: Option<crate::delegation_db::ControllerExpectation<'_>>,
    ) -> Result<bool, ControlWriteError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Self::existing_chat_control_time(authorization.as_ref(), now);
        crate::delegation_db::ensure_session_controller_tx(
            &tx,
            session_id,
            account_id,
            expectation,
            now,
        )?;
        let result = Self::recover_stale_chat_request_tx(
            &tx,
            request_id,
            account_id,
            attempt_id,
            authorization,
            now,
        )?;
        tx.commit()?;
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn claim_chat_retry_with_controller(
        &self,
        session: &ChatSessionRecord,
        expected: &ChatRequestRecord,
        account_id: i64,
        attempt_id: Option<&str>,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
        expectation: Option<crate::delegation_db::ControllerExpectation<'_>>,
    ) -> Result<Option<(bool, ChatRequestRecord)>, ControlWriteError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Self::existing_chat_control_time(authorization.as_ref(), now);
        crate::delegation_db::ensure_session_controller_tx(
            &tx,
            &session.id,
            account_id,
            expectation,
            now,
        )?;
        let result = Self::claim_chat_retry_tx(
            &tx,
            &expected.request_id,
            account_id,
            Some(expected),
            attempt_id,
            authorization,
            now,
        )?;
        if let Some((true, request)) = &result
            && session.bot_id.is_some()
        {
            // The row claimed after the probe supplies the actual dispatch target.
            // Roll back the claim if it differs from the session we checked.
            if request.session_id != session.id
                || request.environment_id != session.environment_id
                || request.instance_id != session.instance_id
                || request.directory != session.directory
                || request.canonical_directory != session.canonical_directory
                || request.provider_id != session.provider_id
                || request.model_id != session.model_id
                || request.variant != session.variant
            {
                return Err(StoreError::BotSessionInvalid.into());
            }
            Self::validate_bot_session_tx(&tx, session, false)?;
        }
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn begin_chat_stop_with_controller(
        &self,
        session_id: &str,
        request_id: &str,
        account_id: i64,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
        expectation: Option<crate::delegation_db::ControllerExpectation<'_>>,
    ) -> Result<BeginChatStopResult, ControlWriteError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::delegation_db::ensure_session_controller_tx(
            &tx,
            session_id,
            account_id,
            expectation,
            now,
        )?;
        let result =
            Self::begin_chat_stop_tx(&tx, session_id, request_id, account_id, authorization, now)?;
        tx.commit()?;
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn claim_chat_interaction_with_controller(
        &self,
        expected: &ChatInteractionRecord,
        account_id: i64,
        decision: &str,
        answer_summary: Option<&str>,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
        expectation: Option<crate::delegation_db::ControllerExpectation<'_>>,
    ) -> Result<ClaimInteractionResult, ControlWriteError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(delegation) = crate::delegation_db::ensure_session_controller_tx(
            &tx,
            &expected.session_id,
            account_id,
            expectation,
            now,
        )? && delegation.child_request_id == expected.request_id
            && tx.query_row(
                "SELECT attempt_id=?2 FROM chat_requests WHERE request_id=?1",
                params![expected.request_id, delegation.id],
                |r| r.get::<_, bool>(0),
            )?
            && (authorization.is_some()
                || decision == "once"
                || expected.connection_generation != delegation.target_connection_generation
                || !delegation.may_answer_first_turn(&tx)?)
        {
            return Err(crate::delegation_db::DelegationDbError::InvalidStateTransition.into());
        }
        let result = Self::claim_chat_interaction_tx(
            &tx,
            expected,
            account_id,
            decision,
            answer_summary,
            authorization,
            now,
        )?;
        tx.commit()?;
        Ok(result)
    }
    fn connect(path: &Path, create: bool) -> Result<Connection, StoreError> {
        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
        if create {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(conn)
    }

    /// SQLite URI for a side-effect-free inspection of an existing file.
    ///
    /// Plain read-only WAL access can modify `-shm` (and may create it), while
    /// read-write access checkpoints and removes WAL sidecars on close even
    /// when validation later rejects the database. `immutable=1` inspects only
    /// the main file without locks, WAL recovery, or sidecar writes. Current
    /// Clowder databases use SQLite's default rollback journal, so WAL is not a
    /// supported migration path here.
    fn connect_immutable(path: &Path) -> Result<Connection, StoreError> {
        let mut uri = String::from("file:");
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let raw = path.to_string_lossy();
        #[cfg(unix)]
        let raw = if raw.starts_with("//") {
            std::borrow::Cow::Owned(format!("/{}", raw.trim_start_matches('/')))
        } else {
            raw
        };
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
        uri.push_str("?mode=ro&immutable=1");
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
        let conn = Connection::open_with_flags(uri, flags)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(conn)
    }

    /// Conservatively detect WAL mode before any URI inspection or writable open.
    ///
    /// SQLite header bytes 18 and 19 are the write/read format versions (`2`
    /// means WAL). Existing `-wal`/`-shm` entries also signal WAL state. This
    /// check never opens SQLite or modifies the database or its sidecars.
    fn reject_wal_mode(path: &Path) -> Result<(), StoreError> {
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = path.as_os_str().to_os_string();
            sidecar.push(suffix);
            match std::fs::symlink_metadata(&sidecar) {
                Ok(_) => return Err(StoreError::WalMode),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        use std::io::Read;
        let mut header = [0u8; 20];
        match file.read_exact(&mut header) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(err.into()),
        }
        if header[18] == 2 || header[19] == 2 {
            return Err(StoreError::WalMode);
        }
        Ok(())
    }

    fn schema_version(conn: &Connection) -> Result<i64, StoreError> {
        Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
    }

    fn has_user_objects(conn: &Connection) -> Result<bool, StoreError> {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'",
            [],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    fn check_objects(conn: &Connection, allowed: &[&str]) -> Result<(), StoreError> {
        let mut stmt = conn.prepare(
            "SELECT name FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY name",
        )?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if names.iter().any(|name| !allowed.contains(&name.as_str())) {
            return Err(StoreError::InvalidSchema);
        }
        Ok(())
    }

    fn validate_core_schema(conn: &Connection) -> Result<(), StoreError> {
        let accounts = [
            ("id", "INTEGER", false, false, 1),
            ("username", "TEXT", true, false, 0),
            ("password_hash", "TEXT", true, false, 0),
            ("created_at", "INTEGER", true, false, 0),
            ("capabilities", "TEXT", true, true, 0),
        ];
        let login_sessions = [
            ("id", "INTEGER", false, false, 1),
            ("token_hash", "BLOB", true, false, 0),
            ("account_id", "INTEGER", true, false, 0),
            ("csrf_token", "TEXT", true, false, 0),
            ("created_at", "INTEGER", true, false, 0),
            ("expires_at", "INTEGER", true, false, 0),
        ];
        let environments = [
            ("id", "TEXT", false, false, 1),
            ("name", "TEXT", true, false, 0),
            ("created_at", "INTEGER", true, false, 0),
        ];
        Self::check_table(conn, "accounts", &accounts)?;
        Self::check_table(conn, "login_sessions", &login_sessions)?;
        Self::check_table(conn, "environments", &environments)?;
        Self::check_foreign_keys(
            conn,
            "login_sessions",
            &[("accounts", "account_id", "id", "CASCADE")],
        )?;

        if !Self::has_index(conn, "accounts", &["username"], Some(true))?
            || !Self::has_index(conn, "login_sessions", &["token_hash"], Some(true))?
            || !Self::has_index(conn, "login_sessions", &["account_id"], Some(false))?
            || !Self::has_named_index(
                conn,
                "login_sessions",
                "idx_login_sessions_account",
                &["account_id"],
            )?
        {
            return Err(StoreError::InvalidSchema);
        }
        Ok(())
    }

    fn validate_external_token_schema(conn: &Connection) -> Result<(), StoreError> {
        let columns = [
            ("id", "TEXT", false, false, 1),
            ("token_hash", "BLOB", true, false, 0),
            ("account_id", "INTEGER", true, false, 0),
            ("name", "TEXT", true, false, 0),
            ("creation_scope", "TEXT", true, false, 0),
            ("created_at", "INTEGER", true, false, 0),
            ("expires_at", "INTEGER", true, false, 0),
            ("revoked_at", "INTEGER", false, false, 0),
        ];
        Self::check_table(conn, "external_tokens", &columns)?;
        Self::check_foreign_keys(
            conn,
            "external_tokens",
            &[("accounts", "account_id", "id", "CASCADE")],
        )?;
        if !Self::has_index(conn, "external_tokens", &["token_hash"], Some(true))?
            || !Self::has_named_index(
                conn,
                "external_tokens",
                "idx_external_tokens_account",
                &["account_id", "created_at"],
            )?
        {
            return Err(StoreError::InvalidSchema);
        }
        Ok(())
    }

    fn validate_current_schema(conn: &Connection) -> Result<(), StoreError> {
        let mut allowed = vec![
            "bot_memory",
            "bot_reminders",
            "session_organization",
            "accounts",
            "login_sessions",
            "environments",
            "idx_login_sessions_account",
            "environment_identities",
            "idx_environment_identities_credential",
            "pairing_invitations",
            "idx_pairing_invitations_token",
            "idx_pairing_invitations_claim_token",
            "idx_pairing_invitations_created",
            "chat_sessions",
            "idx_chat_sessions_account",
            "idx_chat_sessions_bot",
            "chat_requests",
            "idx_chat_requests_session",
            "chat_events",
            "idx_chat_events_session_daemon_seq",
            "idx_chat_events_session_event_id",
            "chat_interactions",
            "idx_chat_interactions_session_state",
            "chat_session_recovery",
            "chat_idempotency",
            "idx_chat_idempotency_account",
            "idx_chat_idempotency_request",
            "bots",
            "idx_bots_account_name",
            "idx_bots_account",
            "external_tokens",
            "idx_external_tokens_account",
            "device_codes",
            "idx_device_codes_expires",
        ];
        allowed.extend_from_slice(crate::delegation_db::DELEGATION_SCHEMA_OBJECTS);
        allowed.extend(development::SCHEMA.iter().map(|&(name, _)| name));
        Self::check_objects(conn, &allowed)?;
        development::validate(conn)?;
        Self::validate_core_schema(conn)?;
        Self::validate_external_token_schema(conn)?;
        let bots = [
            ("id", "TEXT", false, false, 1),
            ("account_id", "INTEGER", true, false, 0),
            ("name", "TEXT", true, false, 0),
            ("environment_id", "TEXT", true, false, 0),
            ("instance_id", "TEXT", true, false, 0),
            ("directory", "TEXT", true, false, 0),
            ("canonical_directory", "TEXT", true, false, 0),
            ("connection_generation", "INTEGER", true, false, 0),
            ("provider_id", "TEXT", true, false, 0),
            ("model_id", "TEXT", true, false, 0),
            ("variant", "TEXT", true, false, 0),
            ("prompt", "TEXT", true, true, 0),
            ("status", "TEXT", true, true, 0),
            ("version", "INTEGER", true, true, 0),
            ("deleted_at", "INTEGER", false, false, 0),
            ("created_at", "INTEGER", true, false, 0),
            ("updated_at", "INTEGER", true, false, 0),
        ];
        Self::check_table(conn, "bots", &bots)?;
        Self::check_foreign_keys(conn, "bots", &[("accounts", "account_id", "id", "CASCADE")])?;
        Self::validate_chat_indexes(
            conn,
            "bots",
            &["id"],
            &[
                (
                    "idx_bots_account_name",
                    &["account_id", "name"],
                    true,
                    false,
                ),
                (
                    "idx_bots_account",
                    &["account_id", "created_at"],
                    false,
                    false,
                ),
            ],
        )?;
        let actual: String = conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'bots'",
            [],
            |row| row.get(0),
        )?;
        if Self::normalize_chat_sql(&actual) != Self::normalize_chat_sql(BOTS_TABLE_DEF) {
            return Err(StoreError::InvalidSchema);
        }
        let device_codes = [
            ("code_hash", "BLOB", false, false, 1),
            ("user_code", "TEXT", true, false, 0),
            ("client_name", "TEXT", true, false, 0),
            ("requested_scope", "TEXT", true, false, 0),
            ("created_at", "INTEGER", true, false, 0),
            ("expires_at", "INTEGER", true, false, 0),
            ("status", "TEXT", true, false, 0),
            ("account_id", "INTEGER", false, false, 0),
            ("token_id", "TEXT", false, false, 0),
            ("token_hash", "BLOB", false, false, 0),
            ("confirmed_at", "INTEGER", false, false, 0),
        ];
        Self::check_table(conn, "device_codes", &device_codes)?;
        Self::check_foreign_keys(
            conn,
            "device_codes",
            &[("accounts", "account_id", "id", "SET NULL")],
        )?;
        if !Self::has_index(conn, "device_codes", &["user_code"], Some(true))?
            || !Self::has_named_index(
                conn,
                "device_codes",
                "idx_device_codes_expires",
                &["expires_at"],
            )?
        {
            return Err(StoreError::InvalidSchema);
        }
        let device_sql: String = conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='device_codes'",
            [],
            |row| row.get(0),
        )?;
        if !device_sql.contains(
            "CHECK (status IN ('pending','approved','denied','cancelled','expired','consumed'))",
        ) {
            return Err(StoreError::InvalidSchema);
        }

        let identities = [
            ("environment_id", "TEXT", false, false, 1),
            ("device_name", "TEXT", true, false, 0),
            ("system_account", "TEXT", true, false, 0),
            ("status", "TEXT", true, false, 0),
            ("credential_hash", "BLOB", false, false, 0),
            ("credential_issued_at", "INTEGER", false, false, 0),
            ("created_at", "INTEGER", true, false, 0),
            ("revoked_at", "INTEGER", false, false, 0),
        ];
        let invitations = [
            ("id", "TEXT", false, false, 1),
            ("token_hash", "BLOB", true, false, 0),
            ("created_by_account_id", "INTEGER", true, false, 0),
            ("created_at", "INTEGER", true, false, 0),
            ("expires_at", "INTEGER", true, false, 0),
            ("status", "TEXT", true, false, 0),
            ("device_name", "TEXT", false, false, 0),
            ("system_account", "TEXT", false, false, 0),
            ("claim_token_hash", "BLOB", false, false, 0),
            ("claim_token_issued_at", "INTEGER", false, false, 0),
            ("claimed_at", "INTEGER", false, false, 0),
            ("approved_at", "INTEGER", false, false, 0),
            ("rejected_at", "INTEGER", false, false, 0),
            ("consumed_at", "INTEGER", false, false, 0),
            ("environment_id", "TEXT", false, false, 0),
        ];
        Self::check_table(conn, "environment_identities", &identities)?;
        Self::check_table(conn, "pairing_invitations", &invitations)?;
        Self::check_foreign_keys(
            conn,
            "environment_identities",
            &[("environments", "environment_id", "id", "CASCADE")],
        )?;
        Self::check_foreign_keys(
            conn,
            "pairing_invitations",
            &[
                ("accounts", "created_by_account_id", "id", "CASCADE"),
                ("environments", "environment_id", "id", "SET NULL"),
            ],
        )?;

        if !Self::has_named_index(
            conn,
            "environment_identities",
            "idx_environment_identities_credential",
            &["credential_hash"],
        )? || !Self::index_is_unique(
            conn,
            "environment_identities",
            "idx_environment_identities_credential",
        )? || !Self::has_named_index(
            conn,
            "pairing_invitations",
            "idx_pairing_invitations_token",
            &["token_hash"],
        )? || !Self::index_is_unique(
            conn,
            "pairing_invitations",
            "idx_pairing_invitations_token",
        )? || !Self::has_named_index(
            conn,
            "pairing_invitations",
            "idx_pairing_invitations_claim_token",
            &["claim_token_hash"],
        )? || !Self::index_is_unique(
            conn,
            "pairing_invitations",
            "idx_pairing_invitations_claim_token",
        )? || !Self::has_named_index(
            conn,
            "pairing_invitations",
            "idx_pairing_invitations_created",
            &["created_at"],
        )? {
            return Err(StoreError::InvalidSchema);
        }
        let chat_sessions = [
            ("id", "TEXT", false, false, 1),
            ("account_id", "INTEGER", true, false, 0),
            ("environment_id", "TEXT", true, false, 0),
            ("instance_id", "TEXT", true, false, 0),
            ("directory", "TEXT", true, false, 0),
            ("canonical_directory", "TEXT", true, false, 0),
            ("provider_id", "TEXT", true, false, 0),
            ("model_id", "TEXT", true, false, 0),
            ("variant", "TEXT", true, false, 0),
            ("created_at", "INTEGER", true, false, 0),
            ("updated_at", "INTEGER", true, false, 0),
            ("bot_id", "TEXT", false, false, 0),
            ("bot_snapshot", "TEXT", false, false, 0),
        ];
        let chat_requests = [
            ("request_id", "TEXT", false, false, 1),
            ("session_id", "TEXT", true, false, 0),
            ("account_id", "INTEGER", true, false, 0),
            ("environment_id", "TEXT", true, false, 0),
            ("instance_id", "TEXT", true, false, 0),
            ("directory", "TEXT", true, false, 0),
            ("canonical_directory", "TEXT", true, false, 0),
            ("provider_id", "TEXT", true, false, 0),
            ("model_id", "TEXT", true, false, 0),
            ("variant", "TEXT", true, false, 0),
            ("text", "TEXT", true, false, 0),
            ("references_json", "TEXT", true, false, 0),
            ("state", "TEXT", true, false, 0),
            ("error", "TEXT", false, false, 0),
            ("attempt_id", "TEXT", true, false, 0),
            ("created_at", "INTEGER", true, false, 0),
            ("updated_at", "INTEGER", true, false, 0),
        ];
        let chat_events = [
            ("session_id", "TEXT", true, false, 1),
            ("request_id", "TEXT", true, false, 0),
            ("seq", "INTEGER", true, false, 2),
            ("daemon_seq", "INTEGER", false, false, 0),
            ("event_id", "TEXT", false, false, 0),
            ("kind", "TEXT", true, false, 0),
            ("payload", "TEXT", true, false, 0),
            ("created_at", "INTEGER", true, false, 0),
        ];
        let chat_interactions = [
            ("session_id", "TEXT", true, false, 1),
            ("interaction_id", "TEXT", true, false, 2),
            ("request_id", "TEXT", true, false, 0),
            ("environment_id", "TEXT", true, false, 0),
            ("connection_generation", "INTEGER", true, false, 0),
            ("kind", "TEXT", true, false, 0),
            ("item_id", "TEXT", true, false, 0),
            ("state", "TEXT", true, false, 0),
            ("spec_json", "TEXT", true, false, 0),
            ("decision", "TEXT", false, false, 0),
            ("answer_summary", "TEXT", false, false, 0),
            ("outcome", "TEXT", false, false, 0),
            ("created_at", "INTEGER", true, false, 0),
            ("updated_at", "INTEGER", true, false, 0),
        ];
        let chat_session_recovery = [
            ("session_id", "TEXT", false, false, 1),
            ("needs_verification", "INTEGER", true, true, 0),
            ("verification_reason", "TEXT", false, false, 0),
            ("continuation_unavailable_reason", "TEXT", false, false, 0),
            ("updated_at", "INTEGER", true, false, 0),
        ];
        let chat_idempotency = [
            ("account_id", "INTEGER", true, false, 1),
            ("client_key", "TEXT", true, false, 2),
            ("fingerprint", "TEXT", true, false, 0),
            ("request_id", "TEXT", true, false, 0),
            ("created_at", "INTEGER", true, false, 0),
        ];
        Self::check_table(conn, "chat_sessions", &chat_sessions)?;
        Self::check_table(conn, "chat_requests", &chat_requests)?;
        Self::check_table(conn, "chat_events", &chat_events)?;
        Self::check_table(conn, "chat_interactions", &chat_interactions)?;
        Self::check_table(conn, "chat_session_recovery", &chat_session_recovery)?;
        Self::check_table(conn, "chat_idempotency", &chat_idempotency)?;
        Self::check_foreign_keys(
            conn,
            "chat_sessions",
            &[
                ("accounts", "account_id", "id", "CASCADE"),
                ("bots", "bot_id", "id", "SET NULL"),
            ],
        )?;
        Self::check_foreign_keys(
            conn,
            "chat_requests",
            &[
                ("chat_sessions", "session_id", "id", "CASCADE"),
                ("accounts", "account_id", "id", "CASCADE"),
            ],
        )?;
        Self::check_foreign_keys(
            conn,
            "chat_events",
            &[("chat_sessions", "session_id", "id", "CASCADE")],
        )?;
        Self::check_foreign_keys(
            conn,
            "chat_interactions",
            &[
                ("chat_sessions", "session_id", "id", "CASCADE"),
                ("chat_requests", "request_id", "request_id", "CASCADE"),
            ],
        )?;
        Self::check_foreign_keys(
            conn,
            "chat_session_recovery",
            &[("chat_sessions", "session_id", "id", "CASCADE")],
        )?;
        Self::check_foreign_keys(
            conn,
            "chat_idempotency",
            &[
                ("accounts", "account_id", "id", "CASCADE"),
                ("chat_requests", "request_id", "request_id", "CASCADE"),
            ],
        )?;
        Self::validate_chat_indexes(conn, "bot_memory", &["bot_id"], &[])?;
        Self::validate_chat_indexes(conn, "bot_reminders", &["bot_id"], &[])?;
        Self::validate_chat_indexes(conn, "session_organization", &["session_id"], &[])?;
        Self::validate_chat_definitions(conn)?;
        crate::delegation_db::validate_delegation_schema(conn)?;
        Ok(())
    }

    pub(crate) fn normalize_chat_sql(sql: &str) -> String {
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

    fn validate_chat_definitions(conn: &Connection) -> Result<(), StoreError> {
        for (table, expected) in [
            ("bot_memory", BOT_MEMORY_SQL),
            ("bot_reminders", BOT_REMINDERS_SQL),
            ("session_organization", SESSION_ORGANIZATION_SQL),
            ("chat_sessions", CHAT_SESSIONS_TABLE_DEF),
            ("chat_requests", CHAT_REQUESTS_TABLE_DEF),
            ("chat_events", CHAT_EVENTS_TABLE_DEF),
            ("chat_interactions", CHAT_INTERACTIONS_TABLE_DEF),
            ("chat_session_recovery", CHAT_SESSION_RECOVERY_TABLE_DEF),
            ("chat_idempotency", CHAT_IDEMPOTENCY_TABLE_DEF),
        ] {
            let actual: String = conn.query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1",
                params![table],
                |row| row.get(0),
            )?;
            if Self::normalize_chat_sql(&actual) != Self::normalize_chat_sql(expected) {
                return Err(StoreError::InvalidSchema);
            }
        }
        for (index, expected) in [
            (
                "idx_chat_events_session_daemon_seq",
                CHAT_EVENTS_DAEMON_SEQ_INDEX_DEF,
            ),
            (
                "idx_chat_events_session_event_id",
                CHAT_EVENTS_EVENT_ID_INDEX_DEF,
            ),
        ] {
            let actual: String = conn.query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'index' AND name = ?1",
                params![index],
                |row| row.get(0),
            )?;
            if Self::normalize_chat_sql(&actual) != Self::normalize_chat_sql(expected) {
                return Err(StoreError::InvalidSchema);
            }
        }
        Self::validate_chat_indexes(
            conn,
            "chat_sessions",
            &["id"],
            &[
                (
                    "idx_chat_sessions_account",
                    &["account_id", "created_at"],
                    false,
                    false,
                ),
                (
                    "idx_chat_sessions_bot",
                    &["account_id", "bot_id", "updated_at"],
                    false,
                    false,
                ),
            ],
        )?;
        Self::validate_chat_indexes(
            conn,
            "chat_requests",
            &["request_id"],
            &[(
                "idx_chat_requests_session",
                &["session_id", "created_at"],
                false,
                false,
            )],
        )?;
        Self::validate_chat_indexes(
            conn,
            "chat_events",
            &["session_id", "seq"],
            &[
                (
                    "idx_chat_events_session_daemon_seq",
                    &["session_id", "daemon_seq"],
                    true,
                    true,
                ),
                (
                    "idx_chat_events_session_event_id",
                    &["session_id", "event_id"],
                    true,
                    true,
                ),
            ],
        )?;
        Self::validate_chat_indexes(
            conn,
            "chat_interactions",
            &["session_id", "interaction_id"],
            &[(
                "idx_chat_interactions_session_state",
                &["session_id", "state"],
                false,
                false,
            )],
        )?;
        Self::validate_chat_indexes(conn, "chat_session_recovery", &["session_id"], &[])?;
        Self::validate_chat_indexes(
            conn,
            "chat_idempotency",
            &["account_id", "client_key"],
            &[
                (
                    "idx_chat_idempotency_account",
                    &["account_id", "created_at"],
                    false,
                    false,
                ),
                ("idx_chat_idempotency_request", &["request_id"], true, false),
            ],
        )?;
        Ok(())
    }

    pub(crate) fn chat_index_key_columns(
        conn: &Connection,
        index_name: &str,
    ) -> Result<Vec<String>, StoreError> {
        let quoted = index_name.replace('"', "\"\"");
        let mut stmt = conn.prepare(&format!("PRAGMA index_xinfo(\"{quoted}\")"))?;
        let mut entries = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(5)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|entry| entry.0);
        let mut columns = Vec::new();
        for (_, cid, name, is_key) in entries {
            if is_key == 0 {
                continue;
            }
            if cid < 0 {
                return Err(StoreError::InvalidSchema);
            }
            let Some(name) = name else {
                return Err(StoreError::InvalidSchema);
            };
            columns.push(name);
        }
        Ok(columns)
    }

    fn validate_chat_indexes(
        conn: &Connection,
        table: &str,
        pk_columns: &[&str],
        extras: &[(&str, &[&str], bool, bool)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn.prepare(&format!("PRAGMA index_list(\"{table}\")"))?;
        let indexes = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? != 0,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)? != 0,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut pk_count = 0;
        let mut seen_extras = std::collections::HashSet::new();
        for (name, unique, origin, partial) in indexes {
            if origin == "pk" {
                pk_count += 1;
                if !unique || partial {
                    return Err(StoreError::InvalidSchema);
                }
                let columns = Self::chat_index_key_columns(conn, &name)?;
                if columns
                    != pk_columns
                        .iter()
                        .map(|c| (*c).to_owned())
                        .collect::<Vec<_>>()
                {
                    return Err(StoreError::InvalidSchema);
                }
            } else if let Some((_, expected_columns, expected_unique, expected_partial)) =
                extras.iter().find(|(expected, _, _, _)| *expected == name)
            {
                if !seen_extras.insert(name.clone()) {
                    return Err(StoreError::InvalidSchema);
                }
                if unique != *expected_unique || origin != "c" || partial != *expected_partial {
                    return Err(StoreError::InvalidSchema);
                }
                let columns = Self::chat_index_key_columns(conn, &name)?;
                if columns
                    != expected_columns
                        .iter()
                        .map(|c| (*c).to_owned())
                        .collect::<Vec<_>>()
                {
                    return Err(StoreError::InvalidSchema);
                }
            } else {
                return Err(StoreError::InvalidSchema);
            }
        }
        if pk_count != 1 || seen_extras.len() != extras.len() {
            return Err(StoreError::InvalidSchema);
        }
        Ok(())
    }

    pub(crate) fn check_table(
        conn: &Connection,
        table: &str,
        expected: &[(&str, &str, bool, bool, i64)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
        let actual = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)? != 0,
                    row.get::<_, Option<String>>(4)?.is_some(),
                    row.get::<_, i64>(5)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if actual.len() != expected.len() {
            return Err(StoreError::InvalidSchema);
        }
        for (got, want) in actual.iter().zip(expected) {
            if got.0 != want.0
                || !got.1.eq_ignore_ascii_case(want.1)
                || got.2 != want.2
                || got.3 != want.3
                || got.4 != want.4
            {
                return Err(StoreError::InvalidSchema);
            }
        }
        Ok(())
    }

    pub(crate) fn check_foreign_keys(
        conn: &Connection,
        table: &str,
        expected: &[(&str, &str, &str, &str)],
    ) -> Result<(), StoreError> {
        let mut stmt = conn.prepare(&format!("PRAGMA foreign_key_list(\"{table}\")"))?;
        let mut actual = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        actual.sort();
        let mut expected = expected.to_vec();
        expected.sort();
        if actual.len() != expected.len()
            || actual.iter().zip(expected.iter()).any(|(got, want)| {
                got.0 != want.0
                    || got.1 != want.1
                    || got.2 != want.2
                    || !got.3.eq_ignore_ascii_case(want.3)
            })
        {
            return Err(StoreError::InvalidSchema);
        }
        Ok(())
    }

    fn has_index(
        conn: &Connection,
        table: &str,
        columns: &[&str],
        unique: Option<bool>,
    ) -> Result<bool, StoreError> {
        let mut stmt = conn.prepare(&format!("PRAGMA index_list(\"{table}\")"))?;
        let indexes = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, i64>(2)? != 0))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (name, is_unique) in indexes {
            if let Some(want_unique) = unique
                && is_unique != want_unique
            {
                continue;
            }
            let quoted = name.replace('"', "\"\"");
            let mut info = conn.prepare(&format!("PRAGMA index_info(\"{quoted}\")"))?;
            let cols = info
                .query_map([], |row| row.get::<_, String>(2))?
                .collect::<Result<Vec<_>, _>>()?;
            if cols.len() == columns.len()
                && cols.iter().zip(columns).all(|(got, want)| got == want)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn has_named_index(
        conn: &Connection,
        table: &str,
        name: &str,
        columns: &[&str],
    ) -> Result<bool, StoreError> {
        let mut stmt = conn.prepare(&format!("PRAGMA index_list(\"{table}\")"))?;
        let indexes = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, i64>(2)? != 0))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if !indexes.iter().any(|(index_name, _)| index_name == name) {
            return Ok(false);
        }
        let quoted = name.replace('"', "\"\"");
        let mut info = conn.prepare(&format!("PRAGMA index_info(\"{quoted}\")"))?;
        let cols = info
            .query_map([], |row| row.get::<_, String>(2))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(cols.len() == columns.len() && cols.iter().zip(columns).all(|(got, want)| got == want))
    }

    fn index_is_unique(conn: &Connection, table: &str, name: &str) -> Result<bool, StoreError> {
        let mut stmt = conn.prepare(&format!("PRAGMA index_list(\"{table}\")"))?;
        let indexes = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, i64>(2)? != 0))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(indexes
            .iter()
            .any(|(index_name, is_unique)| index_name == name && *is_unique))
    }

    fn check_regular_file(path: &Path, must_exist: bool) -> Result<bool, StoreError> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(StoreError::UnsafePath("路径是符号链接".to_owned()));
                }
                if !metadata.is_file() {
                    return Err(StoreError::UnsafePath("路径不是常规文件".to_owned()));
                }
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if must_exist {
                    Err(StoreError::Uninitialized)
                } else {
                    Ok(false)
                }
            }
            Err(err) => Err(err.into()),
        }
    }

    fn create_v8_tables(conn: &Connection) -> Result<(), StoreError> {
        for sql in [
            V1_SCHEMA_SQL,
            V2_SCHEMA_SQL,
            V3_SCHEMA_SQL,
            V4_SCHEMA_SQL,
            V5_SCHEMA_SQL,
            V6_SCHEMA_SQL,
            crate::delegation_db::V8_SCHEMA_SQL,
        ] {
            conn.execute_batch(sql)?;
        }
        Ok(())
    }

    fn install_development(tx: &rusqlite::Transaction<'_>) -> Result<(), StoreError> {
        for &(_, sql) in development::SCHEMA {
            tx.execute_batch(sql)?;
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Self::validate_current_schema(tx)
    }

    /// Open an existing database for `init` or atomically create a fresh
    /// current-schema database without treating an existing stranger, empty
    /// file, old version or symlink as new. Existing files and permissions are
    /// never modified when validation fails.
    pub fn open_for_init(path: &Path) -> Result<(Self, bool), StoreError> {
        if Self::check_regular_file(path, false)? {
            return Self::open_existing_for_init(path);
        }
        Self::reject_wal_mode(path)?;

        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        let parent = parent.unwrap_or_else(|| Path::new("."));
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let tmp = parent.join(format!(".clowder-init-{}-{unique}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&tmp)?;
        drop(file);
        let result = (|| -> Result<(Self, bool), StoreError> {
            let mut conn = Self::connect(&tmp, false)?;
            {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                Self::create_v8_tables(&tx)?;
                tx.execute_batch(SESSION_ORGANIZATION_SQL)?;
                tx.execute_batch(BOT_REMINDERS_SQL)?;
                tx.execute_batch(BOT_MEMORY_SQL)?;
                Self::install_development(&tx)?;
                tx.commit()?;
            }
            match std::fs::hard_link(&tmp, path) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&tmp);
                    Self::open_existing_for_init(path).map(|(store, _)| (store, true))
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let _ = std::fs::remove_file(&tmp);
                    Self::open_existing_for_init(path)
                }
                Err(err) => {
                    let _ = std::fs::remove_file(&tmp);
                    Err(err.into())
                }
            }
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn check_init_connection(conn: &Connection) -> Result<(), StoreError> {
        let current = Self::schema_version(conn)?;
        match current {
            0 => {
                if Self::has_user_objects(conn)? {
                    Err(StoreError::ForeignObjects)
                } else {
                    Err(StoreError::ExistingEmptyFile)
                }
            }
            SCHEMA_VERSION => {
                Self::validate_current_schema(conn)?;
                let count: i64 =
                    conn.query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))?;
                if count > 0 {
                    Err(StoreError::AlreadyInitialized)
                } else {
                    Ok(())
                }
            }
            other => Err(StoreError::UnsupportedSchema(other)),
        }
    }

    fn inspect_for_init(path: &Path) -> Result<(), StoreError> {
        let conn = Self::connect_immutable(path)?;
        Self::check_init_connection(&conn)
    }

    fn open_existing_for_init(path: &Path) -> Result<(Self, bool), StoreError> {
        // Identify schema and accounts without writing, then re-check the path
        // and contents immediately before allowing a writable open.
        Self::reject_wal_mode(path)?;
        Self::inspect_for_init(path)?;
        Self::check_regular_file(path, true)?;
        Self::reject_wal_mode(path)?;
        Self::inspect_for_init(path)?;
        Self::check_regular_file(path, true)?;
        Self::reject_wal_mode(path)?;
        let conn = Self::connect(path, false)?;
        Self::check_init_connection(&conn)?;
        Ok((
            Self {
                conn: Mutex::new(conn),
                #[cfg(test)]
                control_authorization_hook: Mutex::new(None),
            },
            false,
        ))
    }

    fn check_serve_connection(conn: &Connection) -> Result<(), StoreError> {
        let version = Self::schema_version(conn)?;
        match version {
            0 => {
                if Self::has_user_objects(conn)? {
                    return Err(StoreError::ForeignObjects);
                }
                return Err(StoreError::Uninitialized);
            }
            SCHEMA_VERSION => Self::validate_current_schema(conn)?,
            other => return Err(StoreError::UnsupportedSchema(other)),
        }
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))?;
        if count == 0 {
            return Err(StoreError::Uninitialized);
        }
        Ok(())
    }

    pub fn check_snapshot(path: &Path) -> std::process::ExitCode {
        clowder_offline::check(path, "clowder.db", |conn| {
            Self::check_serve_connection(conn).map_err(|e| match e {
                StoreError::UnsupportedSchema(_) => clowder_offline::VERSION,
                StoreError::Uninitialized => "尚未初始化，请核对内置账号备份",
                _ => clowder_offline::STRUCTURE,
            })
        })
    }

    fn inspect_for_serve(path: &Path) -> Result<(), StoreError> {
        let conn = Self::connect_immutable(path)?;
        Self::check_serve_connection(&conn)
    }

    /// Open an existing initialized current-schema database for serving.
    /// Older versions, unknown versions, malformed schemas, foreign files and
    /// unsafe paths are rejected without modifying content or permissions.
    pub fn open_initialized(path: &Path) -> Result<Self, StoreError> {
        if !Self::check_regular_file(path, true)? {
            return Err(StoreError::Uninitialized);
        }
        Self::reject_wal_mode(path)?;
        Self::inspect_for_serve(path)?;
        Self::check_regular_file(path, true)?;
        Self::reject_wal_mode(path)?;
        Self::inspect_for_serve(path)?;
        Self::check_regular_file(path, true)?;
        Self::reject_wal_mode(path)?;
        let conn = Self::connect(path, false)?;
        Self::check_serve_connection(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            #[cfg(test)]
            control_authorization_hook: Mutex::new(None),
        })
    }

    pub fn has_any_account(&self) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))?;
        Ok(count > 0)
    }

    /// Insert the first local account, refusing to overwrite an existing one.
    pub fn create_initial_account(
        &self,
        username: &str,
        password_hash: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))?;
        if count > 0 {
            return Err(StoreError::AlreadyInitialized);
        }
        tx.execute(
            "INSERT INTO accounts (username, password_hash, created_at) VALUES (?1, ?2, ?3)",
            params![username, password_hash, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn find_account(&self, username: &str) -> Result<Option<Account>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let account = conn
            .query_row(
                "SELECT id, username, password_hash FROM accounts WHERE username = ?1",
                params![username],
                |row| {
                    Ok(Account {
                        id: row.get(0)?,
                        username: row.get(1)?,
                        password_hash: row.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(account)
    }

    pub fn create_login_session(
        &self,
        account_id: i64,
        token_hash: &[u8; 32],
        csrf_token: &str,
        created_at: i64,
        expires_at: i64,
    ) -> Result<i64, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute(
            "INSERT INTO login_sessions (token_hash, account_id, csrf_token, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                token_hash.as_slice(),
                account_id,
                csrf_token,
                created_at,
                expires_at
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Look up an unexpired login session by token hash.
    pub fn find_login_session(
        &self,
        token_hash: &[u8; 32],
        now: i64,
    ) -> Result<Option<LoginSession>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let session = conn
            .query_row(
                "SELECT s.id, s.account_id, a.username, s.csrf_token, s.expires_at
                 FROM login_sessions s
                 JOIN accounts a ON a.id = s.account_id
                 WHERE s.token_hash = ?1 AND s.expires_at > ?2",
                params![token_hash.as_slice(), now],
                |row| {
                    Ok(LoginSession {
                        id: row.get(0)?,
                        account_id: row.get(1)?,
                        username: row.get(2)?,
                        csrf_token: row.get(3)?,
                        expires_at: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(session)
    }

    pub fn is_login_session_valid(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM login_sessions WHERE id = ?1 AND expires_at > ?2",
            params![id, now],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn revoke_login_session(&self, id: i64) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute("DELETE FROM login_sessions WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn purge_expired_login_sessions(&self, now: i64) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute(
            "DELETE FROM login_sessions WHERE expires_at <= ?1",
            params![now],
        )?;
        Ok(())
    }

    pub(crate) fn parse_capabilities(
        value: &str,
    ) -> Result<std::collections::BTreeSet<crate::token::Capability>, StoreError> {
        let names = serde_json::from_str::<Vec<String>>(value)
            .map_err(|_| StoreError::TokenInvalidScope)?;
        names
            .iter()
            .map(|name| {
                crate::token::Capability::implemented(name).ok_or(StoreError::TokenInvalidScope)
            })
            .collect()
    }

    fn capabilities_json(
        capabilities: &std::collections::BTreeSet<crate::token::Capability>,
    ) -> Result<String, StoreError> {
        let names = capabilities
            .iter()
            .map(|capability| capability.as_str())
            .collect::<Vec<_>>();
        serde_json::to_string(&names).map_err(|_| StoreError::TokenInvalidScope)
    }

    pub(crate) fn authorize_bearer_control_tx(
        tx: &Connection,
        account_id: i64,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
    ) -> Result<(), StoreError> {
        let Some(authorization) = authorization else {
            return Ok(());
        };
        if authorization.capabilities.is_empty() {
            return Err(StoreError::TokenScopeExceeded);
        }
        let (creation_scope, owner_capabilities) = tx
            .query_row(
                "SELECT t.creation_scope, a.capabilities
                 FROM external_tokens t JOIN accounts a ON a.id = t.account_id
                 WHERE t.id = ?1 AND t.account_id = ?2
                   AND t.revoked_at IS NULL AND t.expires_at > ?3",
                params![authorization.token_id, account_id, now],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .ok_or(StoreError::TokenNotFound)?;
        let effective_scope = Self::parse_capabilities(&creation_scope)?
            .intersection(&Self::parse_capabilities(&owner_capabilities)?)
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        if authorization
            .capabilities
            .iter()
            .any(|required| !effective_scope.contains(required))
        {
            return Err(StoreError::TokenScopeExceeded);
        }
        Ok(())
    }

    /// Recheck live Bearer capabilities implied by a persisted request that is
    /// being replayed (idempotency hit or request_id hit). This runs before any
    /// fingerprint comparison so an unauthorized caller cannot probe
    /// `idempotency_conflict` or replay a reference/Bot request without the
    /// required scopes.
    fn authorize_existing_chat_scope_tx(
        tx: &Connection,
        account_id: i64,
        token_id: Option<&str>,
        existing: &ChatRequestRecord,
        now: i64,
    ) -> Result<(), StoreError> {
        let Some(token_id) = token_id else {
            return Ok(());
        };
        let bot_id: Option<String> = tx
            .query_row(
                "SELECT s.bot_id
                 FROM chat_requests r
                 JOIN chat_sessions s
                   ON s.id = r.session_id AND s.account_id = r.account_id
                 WHERE r.request_id = ?1 AND r.account_id = ?2",
                params![existing.request_id, existing.account_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        let mut capabilities = Vec::new();
        if existing.references_json != "[]" {
            capabilities.push(crate::token::Capability::Files);
        }
        if bot_id.is_some() {
            capabilities.push(crate::token::Capability::Bot);
        }
        if capabilities.is_empty() {
            return Ok(());
        }
        Self::authorize_bearer_control_tx(
            tx,
            account_id,
            Some(BearerControlAuth {
                token_id,
                capabilities,
            }),
            now,
        )
    }

    fn parse_external_token(
        row: (String, i64, String, String, i64, i64, Option<i64>),
    ) -> Result<ExternalTokenRecord, StoreError> {
        Ok(ExternalTokenRecord {
            id: row.0,
            account_id: row.1,
            name: row.2,
            creation_scope: Self::parse_capabilities(&row.3)?,
            created_at: row.4,
            expires_at: row.5,
            revoked_at: row.6,
        })
    }

    pub fn create_external_token(
        &self,
        new: NewExternalToken<'_>,
    ) -> Result<ExternalTokenRecord, StoreError> {
        let NewExternalToken {
            id,
            token_hash,
            account_id,
            name,
            selection,
            caller_token_id,
            now,
        } = new;
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner_json = tx.query_row(
            "SELECT capabilities FROM accounts WHERE id = ?1",
            params![account_id],
            |row| row.get::<_, String>(0),
        )?;
        let owner_capabilities = Self::parse_capabilities(&owner_json)?;
        let allowed = if let Some(caller_token_id) = caller_token_id {
            let caller = tx
                .query_row(
                    "SELECT creation_scope FROM external_tokens
                     WHERE id = ?1 AND account_id = ?2 AND revoked_at IS NULL AND expires_at > ?3",
                    params![caller_token_id, account_id, now],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .ok_or(StoreError::TokenNotFound)?;
            let caller_scope = Self::parse_capabilities(&caller)?
                .intersection(&owner_capabilities)
                .copied()
                .collect::<std::collections::BTreeSet<_>>();
            if !caller_scope.contains(&crate::token::Capability::ManageTokens) {
                return Err(StoreError::TokenScopeExceeded);
            }
            caller_scope
        } else {
            owner_capabilities
        };
        let creation_scope = match selection {
            crate::token::ScopeSelection::Full => allowed.clone(),
            crate::token::ScopeSelection::Explicit(requested) => {
                if requested.is_empty() || !requested.is_subset(&allowed) {
                    return Err(StoreError::TokenScopeExceeded);
                }
                requested.clone()
            }
        };
        if creation_scope.is_empty() {
            return Err(StoreError::TokenScopeExceeded);
        }
        let active: i64 = tx.query_row(
            "SELECT COUNT(*) FROM external_tokens
             WHERE account_id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
            params![account_id, now],
            |row| row.get(0),
        )?;
        if active >= crate::token::MAX_ACTIVE_TOKENS_PER_OWNER {
            return Err(StoreError::TokenLimitReached);
        }
        let creation_json = Self::capabilities_json(&creation_scope)?;
        let expires_at = now.saturating_add(crate::token::TOKEN_TTL_SECS);
        tx.execute(
            "INSERT INTO external_tokens
                (id, token_hash, account_id, name, creation_scope, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                token_hash.as_slice(),
                account_id,
                name,
                creation_json,
                now,
                expires_at
            ],
        )?;
        let record = Self::parse_external_token((
            id.to_owned(),
            account_id,
            name.to_owned(),
            Self::capabilities_json(&creation_scope)?,
            now,
            expires_at,
            None,
        ))?;
        tx.commit()?;
        Ok(record)
    }

    pub fn list_external_tokens(
        &self,
        account_id: i64,
    ) -> Result<Vec<ExternalTokenRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, account_id, name, creation_scope, created_at, expires_at, revoked_at
             FROM external_tokens WHERE account_id = ?1 ORDER BY created_at DESC, id",
        )?;
        let rows = stmt
            .query_map(params![account_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(Self::parse_external_token).collect()
    }

    pub fn revoke_external_token(
        &self,
        id: &str,
        account_id: i64,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE external_tokens SET revoked_at = ?1
             WHERE id = ?2 AND account_id = ?3 AND revoked_at IS NULL",
            params![now, id, account_id],
        )?;
        if changed == 0 {
            let state = tx
                .query_row(
                    "SELECT revoked_at FROM external_tokens WHERE id = ?1 AND account_id = ?2",
                    params![id, account_id],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?;
            return match state {
                Some(Some(_)) => Err(StoreError::TokenAlreadyRevoked),
                _ => Err(StoreError::TokenNotFound),
            };
        }
        tx.commit()?;
        Ok(())
    }

    pub fn find_external_token(
        &self,
        token_hash: &[u8; 32],
        now: i64,
    ) -> Result<Option<ExternalTokenAuth>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let row = conn
            .query_row(
                "SELECT t.id, t.account_id, t.name, t.creation_scope, t.created_at,
                        t.expires_at, t.revoked_at, a.username, a.capabilities
                 FROM external_tokens t JOIN accounts a ON a.id = t.account_id
                 WHERE t.token_hash = ?1 AND t.revoked_at IS NULL AND t.expires_at > ?2",
                params![token_hash.as_slice(), now],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, String>(8)?,
                    ))
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let token = Self::parse_external_token((row.0, row.1, row.2, row.3, row.4, row.5, row.6))?;
        let owner_capabilities = Self::parse_capabilities(&row.8)?;
        let effective_scope = token
            .creation_scope
            .intersection(&owner_capabilities)
            .copied()
            .collect();
        Ok(Some(ExternalTokenAuth {
            token,
            username: row.7,
            effective_scope,
        }))
    }

    pub fn create_device_code(
        &self,
        code_hash: &[u8; 32],
        user_code: &str,
        client_name: &str,
        requested_scope: &std::collections::BTreeSet<crate::token::Capability>,
        now: i64,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE device_codes SET status='expired' WHERE status IN ('pending','approved') AND expires_at <= ?1",
            params![now],
        )?;
        tx.execute(
            "UPDATE external_tokens SET revoked_at=?1 WHERE id IN (SELECT token_id FROM device_codes WHERE status='expired' AND expires_at<=?1) AND revoked_at IS NULL",
            params![now],
        )?;
        let pending: i64 = tx.query_row(
            "SELECT COUNT(*) FROM device_codes WHERE status='pending' AND expires_at > ?1",
            params![now],
            |row| row.get(0),
        )?;
        if pending >= 1000 {
            return Err(StoreError::DeviceCodeLimitReached);
        }
        let scope = Self::capabilities_json(requested_scope)?;
        tx.execute(
            "INSERT INTO device_codes
             (code_hash,user_code,client_name,requested_scope,created_at,expires_at,status)
             VALUES (?1,?2,?3,?4,?5,?6,'pending')",
            params![
                code_hash.as_slice(),
                user_code,
                client_name,
                scope,
                now,
                expires_at
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn poll_device_code(
        &self,
        code_hash: &[u8; 32],
        now: i64,
    ) -> Result<DevicePoll, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = tx
            .query_row(
                "SELECT status,expires_at,token_id,token_hash FROM device_codes WHERE code_hash=?1",
                params![code_hash.as_slice()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<Vec<u8>>>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((mut status, expires_at, token_id, token_hash)) = row else {
            return Err(StoreError::InvitationNotFound);
        };
        if matches!(status.as_str(), "pending" | "approved") && expires_at <= now {
            tx.execute(
                "UPDATE device_codes SET status='expired' WHERE code_hash=?1 AND status IN ('pending','approved')",
                params![code_hash.as_slice()],
            )?;
            if let Some(hash) = token_hash.as_deref() {
                tx.execute(
                    "UPDATE external_tokens SET revoked_at=?1 WHERE token_hash=?2 AND revoked_at IS NULL",
                    params![now, hash],
                )?;
            }
            status = "expired".to_owned();
        }
        let result = match status.as_str() {
            "pending" => DevicePoll::Pending,
            "approved" => {
                let id = token_id.ok_or(StoreError::TokenNotFound)?;
                let bytes = token_hash.ok_or(StoreError::TokenNotFound)?;
                if bytes.len() != 32 {
                    return Err(StoreError::TokenNotFound);
                }
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&bytes);
                tx.execute("UPDATE device_codes SET status='consumed' WHERE code_hash=?1 AND status='approved' AND expires_at>?2", params![code_hash.as_slice(), now])?;
                DevicePoll::Authorized {
                    token_id: id,
                    token_hash: hash,
                }
            }
            other => DevicePoll::Rejected(other.to_owned()),
        };
        tx.commit()?;
        Ok(result)
    }

    pub fn find_device_code_by_user_code(
        &self,
        user_code: &str,
    ) -> Result<Option<DeviceCodeDetails>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let row = conn.query_row(
            "SELECT code_hash,client_name,requested_scope,expires_at,status FROM device_codes WHERE user_code=?1",
            params![user_code],
            |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, i64>(3)?, row.get::<_, String>(4)?)),
        ).optional()?;
        let Some((bytes, client_name, requested, expires_at, status)) = row else {
            return Ok(None);
        };
        if bytes.len() != 32 {
            return Err(StoreError::InvalidSchema);
        }
        let mut code_hash = [0u8; 32];
        code_hash.copy_from_slice(&bytes);
        Ok(Some(DeviceCodeDetails {
            code_hash,
            client_name,
            requested_scope: Self::parse_capabilities(&requested)?,
            expires_at,
            status,
        }))
    }

    pub fn expire_device_codes(&self, now: i64) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE device_codes SET status='expired' WHERE status='pending' AND expires_at<=?1",
            params![now],
        )?;
        // Approved rows carry a secret only in the current process. Treat an approved
        // row found during startup as expired so a restart cannot consume a token
        // whose one-time secret no longer exists in memory.
        tx.execute(
            "UPDATE device_codes SET status='expired' WHERE status='approved'",
            [],
        )?;
        tx.execute("UPDATE external_tokens SET revoked_at=?1 WHERE id IN (SELECT token_id FROM device_codes WHERE status='expired' AND expires_at<=?1) AND revoked_at IS NULL", params![now])?;
        tx.execute("UPDATE external_tokens SET revoked_at=?1 WHERE id IN (SELECT token_id FROM device_codes WHERE status='expired' AND expires_at>?1) AND revoked_at IS NULL", params![now])?;
        tx.commit()?;
        Ok(())
    }

    pub fn confirm_device_code(
        &self,
        request: DeviceConfirmation<'_>,
    ) -> Result<String, StoreError> {
        let DeviceConfirmation {
            code_hash,
            account_id,
            approve,
            token_id,
            token_hash,
            token_name,
            scope,
            now,
        } = request;
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = tx
            .query_row(
                "SELECT status,expires_at,requested_scope FROM device_codes WHERE code_hash=?1",
                params![code_hash.as_slice()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((status, expires_at, requested_json)) = row else {
            return Err(StoreError::InvitationNotFound);
        };
        if status != "pending" {
            if status == "expired" {
                return Err(StoreError::InvitationExpired);
            }
            return Err(StoreError::InvitationUnavailable);
        }
        if expires_at <= now {
            tx.execute(
                "UPDATE device_codes SET status='expired' WHERE code_hash=?1 AND status='pending'",
                params![code_hash.as_slice()],
            )?;
            tx.commit()?;
            return Err(StoreError::InvitationExpired);
        }
        if !approve {
            tx.execute("UPDATE device_codes SET status='denied',account_id=?1,confirmed_at=?2 WHERE code_hash=?3 AND status='pending'", params![account_id, now, code_hash.as_slice()])?;
            tx.commit()?;
            return Ok("denied".to_owned());
        }
        let requested = Self::parse_capabilities(&requested_json)?;
        let owner_json: String = tx.query_row(
            "SELECT capabilities FROM accounts WHERE id=?1",
            params![account_id],
            |row| row.get(0),
        )?;
        let owner = Self::parse_capabilities(&owner_json)?;
        if !scope.is_subset(&requested) || !scope.is_subset(&owner) || scope.is_empty() {
            return Err(StoreError::TokenScopeExceeded);
        }
        let id = token_id.ok_or(StoreError::TokenNotFound)?;
        let hash = token_hash.ok_or(StoreError::TokenNotFound)?;
        let active: i64 = tx.query_row("SELECT COUNT(*) FROM external_tokens WHERE account_id=?1 AND revoked_at IS NULL AND expires_at>?2", params![account_id, now], |row| row.get(0))?;
        if active >= crate::token::MAX_ACTIVE_TOKENS_PER_OWNER {
            return Err(StoreError::TokenLimitReached);
        }
        let expires_token = now.saturating_add(crate::token::TOKEN_TTL_SECS);
        tx.execute("INSERT INTO external_tokens (id,token_hash,account_id,name,creation_scope,created_at,expires_at) VALUES (?1,?2,?3,?4,?5,?6,?7)", params![id, hash.as_slice(), account_id, token_name, Self::capabilities_json(scope)?, now, expires_token])?;
        let changed = tx.execute("UPDATE device_codes SET status='approved',account_id=?,token_id=?,token_hash=?,confirmed_at=? WHERE code_hash=? AND status='pending' AND expires_at>?", params![account_id,id,hash.as_slice(),now,code_hash.as_slice(),now])?;
        if changed != 1 {
            return Err(StoreError::InvitationUnavailable);
        }
        tx.commit()?;
        Ok("approved".to_owned())
    }

    pub fn cancel_device_code(&self, code_hash: &[u8; 32], now: i64) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = tx
            .query_row(
                "SELECT status,expires_at FROM device_codes WHERE code_hash=?1",
                params![code_hash.as_slice()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((status, expires_at)) = row else {
            return Err(StoreError::InvitationNotFound);
        };
        if status == "pending" && expires_at <= now {
            tx.execute(
                "UPDATE device_codes SET status='expired' WHERE code_hash=?1 AND status='pending'",
                params![code_hash.as_slice()],
            )?;
            tx.commit()?;
            return Err(StoreError::InvitationExpired);
        }
        if status != "pending" {
            return Err(StoreError::InvitationUnavailable);
        }
        tx.execute(
            "UPDATE device_codes SET status='cancelled' WHERE code_hash=?1 AND status='pending'",
            params![code_hash.as_slice()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_environments(&self) -> Result<Vec<EnvironmentRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare("SELECT id, name FROM environments ORDER BY created_at, id")?;
        let rows = stmt.query_map([], |row| {
            Ok(EnvironmentRecord {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        })?;
        let mut environments = Vec::new();
        for row in rows {
            environments.push(row?);
        }
        Ok(environments)
    }

    pub fn list_directory(&self) -> Result<Vec<DirectoryRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT e.id, e.name, COALESCE(i.device_name, e.name),
                    COALESCE(i.system_account, ''), i.status
             FROM environments e
             LEFT JOIN environment_identities i ON i.environment_id = e.id
             ORDER BY e.created_at, e.id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(DirectoryRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                device_name: row.get(2)?,
                system_account: row.get(3)?,
                identity_status: row.get(4)?,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    pub fn find_directory(&self, id: &str) -> Result<Option<DirectoryRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let record = conn
            .query_row(
                "SELECT e.id, e.name, COALESCE(i.device_name, e.name),
                        COALESCE(i.system_account, ''), i.status
                 FROM environments e
                 LEFT JOIN environment_identities i ON i.environment_id = e.id
                 WHERE e.id = ?1",
                params![id],
                |row| {
                    Ok(DirectoryRecord {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        device_name: row.get(2)?,
                        system_account: row.get(3)?,
                        identity_status: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(record)
    }

    pub fn list_directory_for_account(
        &self,
        account_id: i64,
    ) -> Result<Vec<DirectoryRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT e.id, e.name, COALESCE(i.device_name, e.name),
                    COALESCE(i.system_account, ''), i.status
             FROM environments e
             LEFT JOIN environment_identities i ON i.environment_id = e.id
             WHERE EXISTS (
                 SELECT 1 FROM pairing_invitations p
                 WHERE p.environment_id = e.id
                   AND p.created_by_account_id = ?1
                   AND p.status = 'consumed'
             )
             ORDER BY e.created_at, e.id",
        )?;
        let rows = stmt.query_map(params![account_id], |row| {
            Ok(DirectoryRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                device_name: row.get(2)?,
                system_account: row.get(3)?,
                identity_status: row.get(4)?,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    fn read_bot(row: &rusqlite::Row<'_>) -> rusqlite::Result<BotRecord> {
        let generation: i64 = row.get(7)?;
        let connection_generation = u64::try_from(generation).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })?;
        Ok(BotRecord {
            memory: match row.get::<_, Option<bool>>(21)? {
                Some(native) => Some(clowder_protocol::BotMemory {
                    mode: if native {
                        clowder_protocol::BotMemoryMode::Native
                    } else {
                        clowder_protocol::BotMemoryMode::Off
                    },
                    scope: row.get(22)?,
                    proof: row.get(23)?,
                }),
                None => None,
            },
            reminder: match row.get(17)? {
                None => None,
                Some(minute_utc) => Some(BotReminder {
                    minute_utc,
                    enabled: row.get(18)?,
                    revision: row.get(19)?,
                    effective_at: row.get(20)?,
                }),
            },
            id: row.get(0)?,
            account_id: row.get(1)?,
            name: row.get(2)?,
            environment_id: row.get(3)?,
            instance_id: row.get(4)?,
            directory: row.get(5)?,
            canonical_directory: row.get(6)?,
            connection_generation,
            provider_id: row.get(8)?,
            model_id: row.get(9)?,
            variant: row.get(10)?,
            prompt: row.get(11)?,
            status: row.get(12)?,
            version: row.get(13)?,
            deleted_at: row.get(14)?,
            created_at: row.get(15)?,
            updated_at: row.get(16)?,
        })
    }

    fn bot_environment_active_owned_tx(
        tx: &rusqlite::Connection,
        environment_id: &str,
        account_id: i64,
    ) -> Result<bool, StoreError> {
        let owned: i64 = tx.query_row(
            "SELECT COUNT(*) FROM environments e
             JOIN environment_identities i ON i.environment_id = e.id
             WHERE e.id = ?1 AND i.status = 'active'
               AND EXISTS (SELECT 1 FROM pairing_invitations p
                           WHERE p.environment_id = e.id
                             AND p.created_by_account_id = ?2
                             AND p.status = 'consumed')",
            params![environment_id, account_id],
            |row| row.get(0),
        )?;
        Ok(owned > 0)
    }

    // Read the Bot version and schedule from the same SQLite snapshot.
    const BOT_SELECT: &str = "SELECT id, account_id, name, environment_id, instance_id, directory,
                canonical_directory, connection_generation, provider_id, model_id,
                variant, prompt, status, version, deleted_at, created_at, updated_at,
                r.minute_utc, r.enabled, r.revision, r.effective_at, m.native, m.scope, m.proof
         FROM bots LEFT JOIN bot_reminders r ON r.bot_id = bots.id
         LEFT JOIN bot_memory m ON m.bot_id = bots.id";

    fn read_bot_for_account(
        conn: &Connection,
        id: &str,
        account_id: i64,
    ) -> Result<Option<BotRecord>, StoreError> {
        Ok(conn
            .query_row(
                &format!("{} WHERE id = ?1 AND account_id = ?2", Self::BOT_SELECT),
                params![id, account_id],
                Self::read_bot,
            )
            .optional()?)
    }

    pub(crate) fn set_bot_memory(
        &self,
        account_id: i64,
        id: &str,
        expected_version: i64,
        memory: &clowder_protocol::BotMemory,
        now: i64,
    ) -> Result<BotRecord, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current =
            Self::read_bot_for_account(&tx, id, account_id)?.ok_or(StoreError::BotNotFound)?;
        if current.deleted_at.is_some() || current.status == "deleted" {
            return Err(StoreError::BotDeleted);
        }
        if current.version != expected_version {
            return Err(StoreError::BotVersionConflict);
        }
        if !Self::bot_environment_active_owned_tx(&tx, &current.environment_id, account_id)? {
            return Err(StoreError::EnvironmentNotFound);
        }
        if current.memory.as_ref() != Some(memory) {
            tx.execute("INSERT INTO bot_memory (bot_id,native,scope,proof) VALUES (?1,?2,?3,?4)
                ON CONFLICT(bot_id) DO UPDATE SET native=excluded.native, scope=excluded.scope, proof=excluded.proof",
                params![id, memory.mode==clowder_protocol::BotMemoryMode::Native,memory.scope,memory.proof])?;
            tx.execute(
                "UPDATE bots SET version=version+1, updated_at=?1 WHERE id=?2 AND account_id=?3",
                params![now, id, account_id],
            )?;
        }
        let updated =
            Self::read_bot_for_account(&tx, id, account_id)?.ok_or(StoreError::BotNotFound)?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn set_bot_reminder(
        &self,
        account_id: i64,
        id: &str,
        expected_version: i64,
        minute_utc: u16,
        enabled: bool,
        clock: impl FnOnce() -> i64,
    ) -> Result<BotRecord, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current =
            Self::read_bot_for_account(&tx, id, account_id)?.ok_or(StoreError::BotNotFound)?;
        if current.deleted_at.is_some() || current.status == "deleted" {
            return Err(StoreError::BotDeleted);
        }
        if current.version != expected_version {
            return Err(StoreError::BotVersionConflict);
        }
        if current
            .reminder
            .is_some_and(|plan| plan.minute_utc == minute_utc && plan.enabled == enabled)
        {
            tx.commit()?;
            return Ok(current);
        }
        let now = clock();
        let revision: i64 = tx
            .query_row(
                "UPDATE bots SET version = version + 1, updated_at = ?1
             WHERE id = ?2 AND account_id = ?3 AND version = ?4
               AND status != 'deleted' AND deleted_at IS NULL RETURNING version",
                params![now, id, account_id, expected_version],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::BotVersionConflict)?;
        tx.execute(
            "INSERT INTO bot_reminders (bot_id, minute_utc, enabled, revision, effective_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(bot_id) DO UPDATE SET minute_utc = excluded.minute_utc,
                 enabled = excluded.enabled, revision = excluded.revision,
                 effective_at = excluded.effective_at",
            params![id, minute_utc, enabled, revision, now],
        )?;
        let updated =
            Self::read_bot_for_account(&tx, id, account_id)?.ok_or(StoreError::BotNotFound)?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn create_bot(&self, bot: NewBot<'_>) -> Result<BotRecord, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::authorize_bearer_control_tx(&tx, bot.account_id, bot.authorization, bot.now)?;
        if !Self::bot_environment_active_owned_tx(&tx, bot.environment_id, bot.account_id)? {
            return Err(StoreError::EnvironmentNotFound);
        }
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM bots WHERE account_id=?1 AND name=?2",
            params![bot.account_id, bot.name],
            |row| row.get(0),
        )?;
        if exists > 0 {
            return Err(StoreError::BotNameTaken);
        }
        let generation =
            i64::try_from(bot.connection_generation).map_err(|_| StoreError::InvalidSchema)?;
        let inserted = tx.execute(
            "INSERT INTO bots
                (id, account_id, name, environment_id, instance_id, directory,
                 canonical_directory, connection_generation, provider_id, model_id,
                 variant, prompt, status, version, deleted_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                     'enabled', 1, NULL, ?13, ?13)",
            params![
                bot.id,
                bot.account_id,
                bot.name,
                bot.environment_id,
                bot.instance_id,
                bot.directory,
                bot.canonical_directory,
                generation,
                bot.provider_id,
                bot.model_id,
                bot.variant,
                bot.prompt,
                bot.now
            ],
        );
        if let Err(error) = inserted {
            let exists: i64 = tx.query_row(
                "SELECT COUNT(*) FROM bots WHERE account_id = ?1 AND name = ?2",
                params![bot.account_id, bot.name],
                |row| row.get(0),
            )?;
            if exists > 0 {
                return Err(StoreError::BotNameTaken);
            }
            return Err(StoreError::Sqlite(error));
        }
        let bot = Self::read_bot_for_account(&tx, bot.id, bot.account_id)?
            .ok_or(StoreError::BotNotFound)?;
        tx.commit()?;
        Ok(bot)
    }

    /// Replace one non-deleted Bot's configuration with optimistic concurrency.
    ///
    /// Enabled and disabled Bots are both editable and keep their current
    /// lifecycle status; version always advances. The caller probes the target
    /// online before calling; this transaction rechecks bearer authority,
    /// owner, version, lifecycle state, environment ownership and name
    /// uniqueness so a probe-time race never overwrites a newer configuration.
    pub fn update_bot(&self, update: UpdateBot<'_>) -> Result<BotRecord, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::authorize_bearer_control_tx(
            &tx,
            update.account_id,
            update.authorization,
            update.now,
        )?;
        let current = Self::read_bot_for_account(&tx, update.id, update.account_id)?
            .ok_or(StoreError::BotNotFound)?;
        if current.deleted_at.is_some() || current.status == "deleted" {
            return Err(StoreError::BotDeleted);
        }
        if current.version != update.expected_version {
            return Err(StoreError::BotVersionConflict);
        }
        if !matches!(current.status.as_str(), "enabled" | "disabled") {
            return Err(StoreError::BotDisabled);
        }
        if !Self::bot_environment_active_owned_tx(&tx, update.environment_id, update.account_id)? {
            return Err(StoreError::EnvironmentNotFound);
        }
        let name_owner: Option<String> = tx
            .query_row(
                "SELECT id FROM bots WHERE account_id = ?1 AND name = ?2",
                params![update.account_id, update.name],
                |row| row.get(0),
            )
            .optional()?;
        if name_owner.is_some_and(|owner| owner != update.id) {
            return Err(StoreError::BotNameTaken);
        }
        let generation =
            i64::try_from(update.connection_generation).map_err(|_| StoreError::InvalidSchema)?;
        let changed = tx.execute(
            "UPDATE bots
             SET name = ?1, environment_id = ?2, instance_id = ?3,
                 directory = ?4, canonical_directory = ?5,
                 connection_generation = ?6, provider_id = ?7, model_id = ?8,
                 variant = ?9, prompt = ?10, version = version + 1, updated_at = ?11
             WHERE id = ?12 AND account_id = ?13 AND version = ?14
               AND status IN ('enabled', 'disabled') AND deleted_at IS NULL",
            params![
                update.name,
                update.environment_id,
                update.instance_id,
                update.directory,
                update.canonical_directory,
                generation,
                update.provider_id,
                update.model_id,
                update.variant,
                update.prompt,
                update.now,
                update.id,
                update.account_id,
                update.expected_version
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::BotVersionConflict);
        }
        let updated = Self::read_bot_for_account(&tx, update.id, update.account_id)?
            .ok_or(StoreError::BotNotFound)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Transition an owner's Bot between `enabled` and `disabled`.
    ///
    /// Repeating the same target state with the current version is a no-op so
    /// retries stay idempotent; a state change advances the version. Deleted
    /// Bots are never revived.
    pub fn set_bot_status(
        &self,
        lifecycle: BotLifecycle<'_>,
        enable: bool,
    ) -> Result<BotRecord, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::authorize_bearer_control_tx(
            &tx,
            lifecycle.account_id,
            lifecycle.authorization,
            lifecycle.now,
        )?;
        let current = Self::read_bot_for_account(&tx, lifecycle.id, lifecycle.account_id)?
            .ok_or(StoreError::BotNotFound)?;
        if current.deleted_at.is_some() || current.status == "deleted" {
            return Err(StoreError::BotDeleted);
        }
        if current.version != lifecycle.expected_version {
            return Err(StoreError::BotVersionConflict);
        }
        let target = if enable { "enabled" } else { "disabled" };
        if current.status == target {
            tx.commit()?;
            return Ok(current);
        }
        let changed = tx.execute(
            "UPDATE bots
             SET status = ?1, version = version + 1, updated_at = ?2
             WHERE id = ?3 AND account_id = ?4 AND version = ?5
               AND status != 'deleted' AND deleted_at IS NULL",
            params![
                target,
                lifecycle.now,
                lifecycle.id,
                lifecycle.account_id,
                lifecycle.expected_version
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::BotVersionConflict);
        }
        let updated = Self::read_bot_for_account(&tx, lifecycle.id, lifecycle.account_id)?
            .ok_or(StoreError::BotNotFound)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Soft-delete an owner's Bot and permanently reserve its ID and name.
    /// Historical sessions remain linked; no row is physically deleted.
    pub fn soft_delete_bot(&self, lifecycle: BotLifecycle<'_>) -> Result<BotRecord, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::authorize_bearer_control_tx(
            &tx,
            lifecycle.account_id,
            lifecycle.authorization,
            lifecycle.now,
        )?;
        let current = Self::read_bot_for_account(&tx, lifecycle.id, lifecycle.account_id)?
            .ok_or(StoreError::BotNotFound)?;
        if current.deleted_at.is_some() || current.status == "deleted" {
            return Err(StoreError::BotDeleted);
        }
        if current.version != lifecycle.expected_version {
            return Err(StoreError::BotVersionConflict);
        }
        let changed = tx.execute(
            "UPDATE bots
             SET status = 'deleted', deleted_at = ?1, version = version + 1, updated_at = ?1
             WHERE id = ?2 AND account_id = ?3 AND version = ?4
               AND status != 'deleted' AND deleted_at IS NULL",
            params![
                lifecycle.now,
                lifecycle.id,
                lifecycle.account_id,
                lifecycle.expected_version
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::BotVersionConflict);
        }
        let updated = Self::read_bot_for_account(&tx, lifecycle.id, lifecycle.account_id)?
            .ok_or(StoreError::BotNotFound)?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn find_bot_for_account(
        &self,
        id: &str,
        account_id: i64,
    ) -> Result<Option<BotRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        Self::read_bot_for_account(&conn, id, account_id)
    }

    pub fn find_bot_for_account_by_name(
        &self,
        account_id: i64,
        name: &str,
    ) -> Result<Option<String>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.query_row(
            "SELECT id FROM bots WHERE account_id = ?1 AND name = ?2",
            params![account_id, name],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_bots_for_account(&self, account_id: i64) -> Result<Vec<BotRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare(&format!(
            "{} WHERE account_id = ?1 ORDER BY created_at, id",
            Self::BOT_SELECT,
        ))?;
        Ok(stmt
            .query_map(params![account_id], Self::read_bot)?
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// Look up an environment only when the given login account created the
    /// consumed pairing invitation that provisioned it.
    pub fn find_directory_for_account(
        &self,
        id: &str,
        account_id: i64,
    ) -> Result<Option<DirectoryRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let record = conn
            .query_row(
                "SELECT e.id, e.name, COALESCE(i.device_name, e.name),
                        COALESCE(i.system_account, ''), i.status
                 FROM environments e
                 LEFT JOIN environment_identities i ON i.environment_id = e.id
                 WHERE e.id = ?1
                   AND EXISTS (
                       SELECT 1 FROM pairing_invitations p
                       WHERE p.environment_id = e.id
                         AND p.created_by_account_id = ?2
                         AND p.status = 'consumed'
                   )",
                params![id, account_id],
                |row| {
                    Ok(DirectoryRecord {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        device_name: row.get(2)?,
                        system_account: row.get(3)?,
                        identity_status: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(record)
    }

    pub fn create_pairing_invitation(
        &self,
        id: &str,
        token_hash: &[u8; 32],
        account_id: i64,
        created_at: i64,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute(
            "INSERT INTO pairing_invitations
                (id, token_hash, created_by_account_id, created_at, expires_at, status)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending')",
            params![
                id,
                token_hash.as_slice(),
                account_id,
                created_at,
                expires_at
            ],
        )?;
        Ok(())
    }

    pub fn list_pairing_invitations(&self, now: i64) -> Result<Vec<InvitationView>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, created_at, expires_at, status, device_name, system_account, environment_id
             FROM pairing_invitations
             ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let created_at: i64 = row.get(1)?;
            let expires_at: i64 = row.get(2)?;
            let stored_status: String = row.get(3)?;
            Ok(InvitationView {
                id,
                created_at,
                expires_at,
                status: PairingStatus::effective(&stored_status, expires_at, now),
                device_name: row.get(4)?,
                system_account: row.get(5)?,
                environment_id: row.get(6)?,
            })
        })?;
        let mut invitations = Vec::new();
        for row in rows {
            invitations.push(row?);
        }
        Ok(invitations)
    }

    pub fn list_pairing_invitations_for_account(
        &self,
        account_id: i64,
        now: i64,
    ) -> Result<Vec<InvitationView>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, created_at, expires_at, status, device_name, system_account, environment_id
             FROM pairing_invitations
             WHERE created_by_account_id = ?1
             ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map(params![account_id], |row| {
            let id: String = row.get(0)?;
            let created_at: i64 = row.get(1)?;
            let expires_at: i64 = row.get(2)?;
            let stored_status: String = row.get(3)?;
            Ok(InvitationView {
                id,
                created_at,
                expires_at,
                status: PairingStatus::effective(&stored_status, expires_at, now),
                device_name: row.get(4)?,
                system_account: row.get(5)?,
                environment_id: row.get(6)?,
            })
        })?;
        let mut invitations = Vec::new();
        for row in rows {
            invitations.push(row?);
        }
        Ok(invitations)
    }

    /// Atomically reserve a pending, unexpired invitation for one candidate and
    /// bind the hash of that accepted requester's independent claim credential.
    pub fn claim_pairing_invitation(
        &self,
        token_hash: &[u8; 32],
        claim_token_hash: &[u8; 32],
        device_name: &str,
        system_account: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found = tx
            .query_row(
                "SELECT id, status, expires_at FROM pairing_invitations WHERE token_hash = ?1",
                params![token_hash.as_slice()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, status, expires_at)) = found else {
            return Err(StoreError::InvitationNotFound);
        };
        if status != "pending" {
            return Err(StoreError::InvitationUnavailable);
        }
        if expires_at <= now {
            return Err(StoreError::InvitationExpired);
        }
        let changed = tx.execute(
            "UPDATE pairing_invitations
             SET status = 'claimed', device_name = ?1, system_account = ?2,
                 claim_token_hash = ?3, claim_token_issued_at = ?4, claimed_at = ?4
             WHERE id = ?5 AND status = 'pending' AND expires_at > ?4",
            params![
                device_name,
                system_account,
                claim_token_hash.as_slice(),
                now,
                id
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::InvitationUnavailable);
        }
        tx.commit()?;
        Ok(())
    }

    /// Status lookup authenticated only by the accepted requester's claim credential.
    pub fn pairing_status_by_claim(
        &self,
        claim_token_hash: &[u8; 32],
        now: i64,
    ) -> Result<Option<PairingStatus>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let found = conn
            .query_row(
                "SELECT status, expires_at FROM pairing_invitations WHERE claim_token_hash = ?1",
                params![claim_token_hash.as_slice()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        Ok(found.map(|(status, expires_at)| PairingStatus::effective(&status, expires_at, now)))
    }

    /// Approve a claimed candidate. No environment or credential exists until the
    /// approved Daemon completes the exchange while the invitation is still valid.
    pub fn approve_pairing_invitation(&self, id: &str, now: i64) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found = tx
            .query_row(
                "SELECT status, expires_at FROM pairing_invitations WHERE id = ?1",
                params![id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((status, expires_at)) = found else {
            return Err(StoreError::InvitationNotFound);
        };
        if status != "claimed" {
            return Err(StoreError::InvitationUnavailable);
        }
        if expires_at <= now {
            return Err(StoreError::InvitationExpired);
        }
        let changed = tx.execute(
            "UPDATE pairing_invitations
             SET status = 'approved', approved_at = ?1
             WHERE id = ?2 AND status = 'claimed' AND expires_at > ?3",
            params![now, id, now],
        )?;
        if changed != 1 {
            return Err(StoreError::InvitationUnavailable);
        }
        tx.commit()?;
        Ok(())
    }

    /// Reject an open invitation. Consumed invitations must use environment revocation.
    pub fn reject_pairing_invitation(&self, id: &str, now: i64) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found = tx
            .query_row(
                "SELECT status, expires_at FROM pairing_invitations WHERE id = ?1",
                params![id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((status, expires_at)) = found else {
            return Err(StoreError::InvitationNotFound);
        };
        if status == "consumed" {
            return Err(StoreError::InvitationUnavailable);
        }
        if matches!(status.as_str(), "pending" | "claimed" | "approved") && expires_at <= now {
            return Err(StoreError::InvitationExpired);
        }
        let changed = tx.execute(
            "UPDATE pairing_invitations
             SET status = 'rejected', rejected_at = ?1
             WHERE id = ?2 AND status IN ('pending', 'claimed', 'approved')",
            params![now, id],
        )?;
        if changed != 1 {
            return Err(StoreError::InvitationUnavailable);
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically consume an approved invitation authenticated by its bound
    /// claim credential, create the stable environment row and issue its
    /// independent credential hash exactly once.
    pub fn complete_pairing_invitation(
        &self,
        claim_token_hash: &[u8; 32],
        environment_id: &str,
        credential_hash: &[u8; 32],
        now: i64,
    ) -> Result<CompletedInvitation, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found = tx
            .query_row(
                "SELECT id, status, expires_at, device_name, system_account, environment_id
                 FROM pairing_invitations WHERE claim_token_hash = ?1",
                params![claim_token_hash.as_slice()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, status, expires_at, device_name, system_account, existing_environment)) =
            found
        else {
            return Err(StoreError::InvitationNotFound);
        };
        if status == "consumed" {
            return Err(StoreError::InvitationConsumed);
        }
        if status != "approved" {
            return Err(StoreError::InvitationUnavailable);
        }
        if expires_at <= now {
            return Err(StoreError::InvitationExpired);
        }
        if existing_environment.is_some() {
            return Err(StoreError::InvitationUnavailable);
        }
        let (Some(device_name), Some(system_account)) = (device_name, system_account) else {
            return Err(StoreError::InvitationUnavailable);
        };
        tx.execute(
            "INSERT INTO environments (id, name, created_at) VALUES (?1, ?2, ?3)",
            params![environment_id, device_name, now],
        )?;
        tx.execute(
            "INSERT INTO environment_identities
                (environment_id, device_name, system_account, status, credential_hash,
                 credential_issued_at, created_at)
             VALUES (?1, ?2, ?3, 'active', ?4, ?5, ?6)",
            params![
                environment_id,
                device_name,
                system_account,
                credential_hash.as_slice(),
                now,
                now
            ],
        )?;
        let changed = tx.execute(
            "UPDATE pairing_invitations
             SET status = 'consumed', consumed_at = ?1, environment_id = ?2
             WHERE id = ?3 AND status = 'approved'",
            params![now, environment_id, id],
        )?;
        if changed != 1 {
            return Err(StoreError::InvitationUnavailable);
        }
        tx.commit()?;
        Ok(CompletedInvitation {
            environment_id: environment_id.to_owned(),
            device_name,
            system_account,
        })
    }

    pub fn find_daemon_by_credential(
        &self,
        credential_hash: &[u8; 32],
    ) -> Result<Option<DaemonIdentity>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let identity = conn
            .query_row(
                "SELECT environment_id, status, device_name, system_account
                 FROM environment_identities WHERE credential_hash = ?1",
                params![credential_hash.as_slice()],
                |row| {
                    Ok(DaemonIdentity {
                        environment_id: row.get(0)?,
                        status: row.get(1)?,
                        device_name: row.get(2)?,
                        system_account: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(identity)
    }

    pub fn environment_identity_status(
        &self,
        environment_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let status = conn
            .query_row(
                "SELECT status FROM environment_identities WHERE environment_id = ?1",
                params![environment_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(status)
    }

    /// Revoke an environment only when the given login account owns its
    /// consumed pairing invitation. Ownership check and status update share one
    /// IMMEDIATE transaction; unauthorized callers get the same NotFound error.
    pub fn revoke_environment_for_account(
        &self,
        id: &str,
        account_id: i64,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owned: i64 = tx.query_row(
            "SELECT COUNT(*) FROM environments e
             WHERE e.id = ?1
               AND EXISTS (
                   SELECT 1 FROM pairing_invitations p
                   WHERE p.environment_id = e.id
                     AND p.created_by_account_id = ?2
                     AND p.status = 'consumed'
               )",
            params![id, account_id],
            |row| row.get(0),
        )?;
        if owned == 0 {
            return Err(StoreError::EnvironmentNotFound);
        }
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM environment_identities WHERE environment_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        match status.as_deref() {
            Some("active") => {
                tx.execute(
                    "UPDATE environment_identities
                     SET status = 'revoked', revoked_at = ?1
                     WHERE environment_id = ?2 AND status = 'active'",
                    params![now, id],
                )?;
            }
            Some("revoked") => {}
            _ => return Err(StoreError::EnvironmentNotFound),
        }
        tx.commit()?;
        Ok(())
    }

    pub fn revoke_environment(&self, id: &str, now: i64) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM environments WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        if exists == 0 {
            return Err(StoreError::EnvironmentNotFound);
        }
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM environment_identities WHERE environment_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        match status.as_deref() {
            Some("active") => {
                tx.execute(
                    "UPDATE environment_identities
                     SET status = 'revoked', revoked_at = ?1
                     WHERE environment_id = ?2 AND status = 'active'",
                    params![now, id],
                )?;
            }
            Some("revoked") => {}
            _ => return Err(StoreError::EnvironmentNotFound),
        }
        tx.commit()?;
        Ok(())
    }

    fn read_chat_request(
        conn: &Connection,
        request_id: &str,
        account_id: Option<i64>,
    ) -> Result<Option<ChatRequestRecord>, StoreError> {
        let sql = if account_id.is_some() {
            "SELECT request_id, session_id, account_id, environment_id, instance_id,
                    directory, canonical_directory, provider_id, model_id, variant,
                    text, references_json, state, error, attempt_id, created_at, updated_at
             FROM chat_requests WHERE request_id = ?1 AND account_id = ?2"
        } else {
            "SELECT request_id, session_id, account_id, environment_id, instance_id,
                    directory, canonical_directory, provider_id, model_id, variant,
                    text, references_json, state, error, attempt_id, created_at, updated_at
             FROM chat_requests WHERE request_id = ?1"
        };
        let row = |row: &rusqlite::Row<'_>| {
            Ok(ChatRequestRecord {
                request_id: row.get(0)?,
                session_id: row.get(1)?,
                account_id: row.get(2)?,
                environment_id: row.get(3)?,
                instance_id: row.get(4)?,
                directory: row.get(5)?,
                canonical_directory: row.get(6)?,
                provider_id: row.get(7)?,
                model_id: row.get(8)?,
                variant: row.get(9)?,
                text: row.get(10)?,
                references_json: row.get(11)?,
                state: row.get(12)?,
                error: row.get(13)?,
                attempt_id: row.get(14)?,
                created_at: row.get(15)?,
                updated_at: row.get(16)?,
            })
        };
        let record = if let Some(account_id) = account_id {
            conn.query_row(sql, params![request_id, account_id], row)
                .optional()?
        } else {
            conn.query_row(sql, params![request_id], row).optional()?
        };
        Ok(record)
    }

    pub fn find_chat_request_for_account(
        &self,
        request_id: &str,
        account_id: i64,
    ) -> Result<Option<ChatRequestRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        Self::read_chat_request(&conn, request_id, Some(account_id))
    }

    pub fn find_chat_idempotency_for_account(
        &self,
        account_id: i64,
        client_key: &str,
    ) -> Result<Option<(String, String)>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        Ok(conn
            .query_row(
                "SELECT fingerprint, request_id FROM chat_idempotency
                 WHERE account_id = ?1 AND client_key = ?2",
                params![account_id, client_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Bind a new client key to an already persisted request without changing
    /// request state or dispatching another turn.
    fn bind_chat_idempotency_tx(
        tx: &rusqlite::Transaction<'_>,
        account_id: i64,
        client_key: &str,
        fingerprint: &str,
        request_id: &str,
        now: i64,
        authorization: Option<BearerControlAuth<'_>>,
    ) -> Result<(), StoreError> {
        let token_id = authorization.as_ref().map(|auth| auth.token_id);
        Self::authorize_bearer_control_tx(tx, account_id, authorization, now)?;
        let existing = Self::read_chat_request(tx, request_id, Some(account_id))?
            .ok_or(StoreError::RequestConflict)?;
        let mapped = tx
            .query_row(
                "SELECT fingerprint, request_id FROM chat_idempotency
                 WHERE account_id = ?1 AND client_key = ?2",
                params![account_id, client_key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((stored, mapped_request)) = mapped {
            if stored != fingerprint || mapped_request != request_id {
                let mapped_existing =
                    Self::read_chat_request(tx, &mapped_request, Some(account_id))?
                        .ok_or(StoreError::RequestConflict)?;
                Self::authorize_existing_chat_scope_tx(
                    tx,
                    account_id,
                    token_id,
                    &mapped_existing,
                    now,
                )?;
                return Err(StoreError::IdempotencyConflict);
            }
        } else {
            let already_bound: Option<String> = tx
                .query_row(
                    "SELECT client_key FROM chat_idempotency
                     WHERE account_id = ?1 AND request_id = ?2",
                    params![account_id, request_id],
                    |row| row.get(0),
                )
                .optional()?;
            if already_bound.is_some() {
                return Err(StoreError::RequestConflict);
            }
            tx.execute(
                "INSERT INTO chat_idempotency
                    (account_id, client_key, fingerprint, request_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    account_id,
                    client_key,
                    fingerprint,
                    existing.request_id,
                    now
                ],
            )?;
        }
        Ok(())
    }

    pub fn bind_chat_idempotency(
        &self,
        account_id: i64,
        client_key: &str,
        fingerprint: &str,
        request_id: &str,
        now: i64,
        authorization: Option<BearerControlAuth<'_>>,
    ) -> Result<(), StoreError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::bind_chat_idempotency_tx(
            &tx,
            account_id,
            client_key,
            fingerprint,
            request_id,
            now,
            authorization,
        )?;
        tx.commit()?;
        Ok(())
    }
    /// Find the oldest accepted request of a session that has no terminal event.
    /// Stop requests target this active turn only; completed or rejected
    /// requests are never treated as stoppable.
    pub fn active_chat_request_for_account(
        &self,
        session_id: &str,
        account_id: i64,
    ) -> Result<Option<ChatRequestRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let row = |row: &rusqlite::Row<'_>| {
            Ok(ChatRequestRecord {
                request_id: row.get(0)?,
                session_id: row.get(1)?,
                account_id: row.get(2)?,
                environment_id: row.get(3)?,
                instance_id: row.get(4)?,
                directory: row.get(5)?,
                canonical_directory: row.get(6)?,
                provider_id: row.get(7)?,
                model_id: row.get(8)?,
                variant: row.get(9)?,
                text: row.get(10)?,
                references_json: row.get(11)?,
                state: row.get(12)?,
                error: row.get(13)?,
                attempt_id: row.get(14)?,
                created_at: row.get(15)?,
                updated_at: row.get(16)?,
            })
        };
        Ok(conn
            .query_row(
                "SELECT r.request_id, r.session_id, r.account_id, r.environment_id,
                        r.instance_id, r.directory, r.canonical_directory, r.provider_id,
                        r.model_id, r.variant, r.text, r.references_json, r.state, r.error,
                        r.attempt_id, r.created_at, r.updated_at
                 FROM chat_requests r
                 JOIN chat_sessions s ON s.id = r.session_id
                 WHERE r.session_id = ?1 AND s.account_id = ?2 AND r.account_id = ?2
                   AND r.state = 'accepted'
                   AND NOT EXISTS (
                       SELECT 1 FROM chat_events e
                       WHERE e.session_id = r.session_id AND e.request_id = r.request_id
                         AND e.kind = 'terminal'
                   )
                 ORDER BY r.rowid ASC LIMIT 1",
                params![session_id, account_id],
                row,
            )
            .optional()?)
    }

    /// Persist the Server-authoritative stop-request marker before dispatching
    /// `chat_stop`. Repeated calls for an already pending stop are idempotent;
    /// a terminal event racing ahead rejects the stop without faking one.
    fn begin_chat_stop_tx(
        tx: &rusqlite::Transaction<'_>,
        session_id: &str,
        request_id: &str,
        account_id: i64,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
    ) -> Result<BeginChatStopResult, StoreError> {
        Self::authorize_bearer_control_tx(tx, account_id, authorization, now)?;
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM chat_requests
                 WHERE request_id = ?1 AND session_id = ?2 AND account_id = ?3",
                params![request_id, session_id, account_id],
                |row| row.get(0),
            )
            .optional()?;
        if state.as_deref() != Some("accepted") {
            return Ok(BeginChatStopResult::NoActiveTurn);
        }
        let terminal_exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chat_events
             WHERE session_id = ?1 AND request_id = ?2 AND kind = 'terminal'",
            params![session_id, request_id],
            |row| row.get(0),
        )?;
        if terminal_exists > 0 {
            return Ok(BeginChatStopResult::NoActiveTurn);
        }
        let last_stop: Option<String> = tx
            .query_row(
                "SELECT kind FROM chat_events
                 WHERE session_id = ?1 AND request_id = ?2
                   AND kind IN ('stop_requested', 'stop_failed')
                 ORDER BY seq DESC LIMIT 1",
                params![session_id, request_id],
                |row| row.get(0),
            )
            .optional()?;
        if last_stop.as_deref() == Some("stop_requested") {
            return Ok(BeginChatStopResult::AlreadyPending);
        }
        let payload = serde_json::json!({"kind": "stop_requested"}).to_string();
        let event =
            Self::append_event_tx(tx, session_id, request_id, "stop_requested", &payload, now)?;
        Ok(BeginChatStopResult::Created(event))
    }

    pub fn begin_chat_stop(
        &self,
        session_id: &str,
        request_id: &str,
        account_id: i64,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
    ) -> Result<BeginChatStopResult, StoreError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result =
            Self::begin_chat_stop_tx(&tx, session_id, request_id, account_id, authorization, now)?;
        tx.commit()?;
        Ok(result)
    }
    /// Record a whitelist stop failure only while the stop marker is still the
    /// latest stop lifecycle event and no terminal has arrived.
    pub fn fail_chat_stop(
        &self,
        session_id: &str,
        request_id: &str,
        account_id: i64,
        error: &str,
        now: i64,
    ) -> Result<Option<ChatEventRecord>, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM chat_requests
                 WHERE request_id = ?1 AND session_id = ?2 AND account_id = ?3",
                params![request_id, session_id, account_id],
                |row| row.get(0),
            )
            .optional()?;
        if state.as_deref() != Some("accepted") {
            tx.commit()?;
            return Ok(None);
        }
        let terminal_exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chat_events
             WHERE session_id = ?1 AND request_id = ?2 AND kind = 'terminal'",
            params![session_id, request_id],
            |row| row.get(0),
        )?;
        if terminal_exists > 0 {
            tx.commit()?;
            return Ok(None);
        }
        let last_stop: Option<String> = tx
            .query_row(
                "SELECT kind FROM chat_events
                 WHERE session_id = ?1 AND request_id = ?2
                   AND kind IN ('stop_requested', 'stop_failed')
                 ORDER BY seq DESC LIMIT 1",
                params![session_id, request_id],
                |row| row.get(0),
            )
            .optional()?;
        if last_stop.as_deref() != Some("stop_requested") {
            tx.commit()?;
            return Ok(None);
        }
        let payload = serde_json::json!({"kind": "stop_failed", "error": error}).to_string();
        let event =
            Self::append_event_tx(&tx, session_id, request_id, "stop_failed", &payload, now)?;
        tx.commit()?;
        Ok(Some(event))
    }

    /// Persist the request (and, for a first message, its single session row)
    /// atomically. Idempotency hits are distinct from request-id retransmits so
    /// callers can return the original request without dispatching again.
    fn validate_bot_session_tx(
        tx: &rusqlite::Transaction<'_>,
        session: &ChatSessionRecord,
        create_session: bool,
    ) -> Result<(), StoreError> {
        let Some(bot_id) = session.bot_id.as_deref() else {
            if session.bot_snapshot.is_some() {
                return Err(StoreError::BotSessionInvalid);
            }
            return Ok(());
        };
        let snapshot = session
            .bot_snapshot
            .as_deref()
            .ok_or(StoreError::BotSessionInvalid)?;
        let snapshot_value = serde_json::from_str::<serde_json::Value>(snapshot)
            .map_err(|_| StoreError::BotSessionInvalid)?;
        let expected_version = snapshot_value
            .get("version")
            .and_then(|version| version.as_i64())
            .filter(|version| *version >= 1)
            .ok_or(StoreError::BotSessionInvalid)?;
        let snapshot_bot_id = snapshot_value
            .get("bot_id")
            .and_then(|value| value.as_str())
            .ok_or(StoreError::BotSessionInvalid)?;
        if snapshot_bot_id != bot_id {
            return Err(StoreError::BotSessionInvalid);
        }
        let snapshot_environment_id = snapshot_value
            .get("environment_id")
            .and_then(|value| value.as_str())
            .ok_or(StoreError::BotSessionInvalid)?;
        if snapshot_environment_id != session.environment_id {
            return Err(StoreError::BotSessionInvalid);
        }
        let generation = snapshot_value
            .get("connection_generation")
            .and_then(|value| value.as_i64())
            .filter(|generation| *generation > 0)
            .ok_or(StoreError::BotSessionInvalid)?;
        let required_strings = [
            "instance_id",
            "directory",
            "canonical_directory",
            "provider_id",
            "model_id",
            "variant",
        ];
        if required_strings.iter().any(|key| {
            snapshot_value
                .get(key)
                .and_then(|value| value.as_str())
                .is_none_or(str::is_empty)
        }) || generation <= 0
        {
            return Err(StoreError::BotSessionInvalid);
        }
        let snapshot_string = |key: &str| {
            snapshot_value
                .get(key)
                .and_then(|value| value.as_str())
                .unwrap_or_default()
        };
        if snapshot_string("instance_id") != session.instance_id
            || snapshot_string("directory") != session.directory
            || snapshot_string("canonical_directory") != session.canonical_directory
            || snapshot_string("provider_id") != session.provider_id
            || snapshot_string("model_id") != session.model_id
            || snapshot_string("variant") != session.variant
        {
            return Err(StoreError::BotSessionInvalid);
        }
        let bot = tx
            .query_row(
                "SELECT status, deleted_at, version, environment_id, prompt
                 FROM bots WHERE id = ?1 AND account_id = ?2",
                params![bot_id, session.account_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?
            .ok_or(StoreError::BotSessionInvalid)?;
        if bot.1.is_some() || bot.0 == "deleted" {
            return Err(StoreError::BotDeleted);
        }
        if bot.0 != "enabled" {
            return Err(StoreError::BotDisabled);
        }
        if create_session && bot.2 != expected_version {
            return Err(StoreError::BotSessionConflict);
        }
        if create_session && bot.3 != session.environment_id {
            return Err(StoreError::BotSessionInvalid);
        }
        if snapshot_value
            .get("prompt")
            .and_then(|value| value.as_str())
            .is_none()
            || (create_session && snapshot_string("prompt") != bot.4)
        {
            return Err(StoreError::BotSessionInvalid);
        }
        let owned_active: i64 = tx.query_row(
            "SELECT COUNT(*) FROM environments e
             JOIN environment_identities i ON i.environment_id = e.id
             WHERE e.id = ?1 AND i.status = 'active' AND i.system_account = ?3
               AND EXISTS (SELECT 1 FROM pairing_invitations p
                           WHERE p.environment_id = e.id
                             AND p.created_by_account_id = ?2
                             AND p.system_account = i.system_account
                             AND p.status = 'consumed')",
            params![
                session.environment_id,
                session.account_id,
                session.system_account
            ],
            |row| row.get(0),
        )?;
        if owned_active == 0 {
            return Err(StoreError::EnvironmentNotFound);
        }
        if !create_session {
            let unchanged: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM chat_sessions
                  WHERE id = ?1 AND account_id = ?2 AND bot_id = ?3
                    AND bot_snapshot = ?4 AND directory = ?5)",
                params![
                    session.id,
                    session.account_id,
                    bot_id,
                    snapshot,
                    session.directory
                ],
                |row| row.get(0),
            )?;
            if !unchanged {
                return Err(StoreError::BotSessionInvalid);
            }
        }
        Ok(())
    }

    fn validate_request_bot_lifecycle_tx(
        tx: &rusqlite::Transaction<'_>,
        request_id: &str,
        account_id: i64,
    ) -> Result<(), StoreError> {
        let bot_state: Option<(Option<String>, Option<i64>)> = tx
            .query_row(
                "SELECT b.status, b.deleted_at
                 FROM chat_requests r
                 JOIN chat_sessions s ON s.id = r.session_id AND s.account_id = r.account_id
                 LEFT JOIN bots b ON b.id = s.bot_id AND b.account_id = s.account_id
                 WHERE r.request_id = ?1 AND r.account_id = ?2 AND s.bot_id IS NOT NULL",
                params![request_id, account_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((status, deleted_at)) = bot_state {
            let Some(status) = status else {
                return Err(StoreError::BotSessionInvalid);
            };
            if deleted_at.is_some() || status == "deleted" {
                return Err(StoreError::BotDeleted);
            }
            if status != "enabled" {
                return Err(StoreError::BotDisabled);
            }
        }
        Ok(())
    }

    pub(crate) fn find_concurrent_chat(
        &self,
        account_id: i64,
        request_id: &str,
        authorization: Option<BearerControlAuth<'_>>,
        idempotency: Option<(&str, &str)>,
        controller: crate::delegation_db::ControllerExpectation<'_>,
    ) -> Result<Option<StartChatRequestResult>, ControlWriteError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let result = Self::find_concurrent_chat_tx(
            &tx,
            account_id,
            request_id,
            authorization,
            idempotency,
            Some(Some(controller)),
            crate::auth::now_unix_secs(),
        )?;
        tx.commit()?;
        Ok(result)
    }

    fn find_concurrent_chat_tx(
        tx: &rusqlite::Transaction<'_>,
        account_id: i64,
        request_id: &str,
        authorization: Option<BearerControlAuth<'_>>,
        idempotency: Option<(&str, &str)>,
        enforce_controller: Option<Option<crate::delegation_db::ControllerExpectation<'_>>>,
        now: i64,
    ) -> Result<Option<StartChatRequestResult>, ControlWriteError> {
        let token_id = authorization.as_ref().map(|auth| auth.token_id);
        Self::authorize_bearer_control_tx(tx, account_id, authorization, now)?;
        let mapped = if let Some((client_key, _)) = idempotency {
            tx.query_row(
                "SELECT fingerprint, request_id FROM chat_idempotency
                 WHERE account_id = ?1 AND client_key = ?2",
                params![account_id, client_key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        } else {
            None
        };
        let id = mapped.as_ref().map_or(request_id, |(_, id)| id.as_str());
        let Some(existing) = Self::read_chat_request(tx, id, None)? else {
            if mapped.is_some() {
                return Err(StoreError::RequestConflict.into());
            }
            return Ok(None);
        };
        if existing.account_id != account_id {
            return Err(StoreError::RequestConflict.into());
        }
        Self::authorize_existing_chat_scope_tx(tx, account_id, token_id, &existing, now)?;
        if let Some(expectation) = enforce_controller {
            crate::delegation_db::ensure_session_controller_tx(
                tx,
                &existing.session_id,
                account_id,
                expectation,
                now,
            )?;
        }
        if let (Some((stored, _)), Some((_, fingerprint))) = (mapped, idempotency) {
            if stored != fingerprint {
                return Err(StoreError::IdempotencyConflict.into());
            }
            return Ok(Some(StartChatRequestResult::IdempotencyHit(existing)));
        }
        Ok(Some(StartChatRequestResult::RequestIdHit(existing)))
    }

    fn start_chat_request_tx(
        tx: &rusqlite::Transaction<'_>,
        session: &ChatSessionRecord,
        request: &ChatRequestRecord,
        create_session: bool,
        authorization: Option<BearerControlAuth<'_>>,
        idempotency: Option<(&str, &str)>,
        enforce_controller: Option<Option<crate::delegation_db::ControllerExpectation<'_>>>,
    ) -> Result<StartChatRequestResult, ControlWriteError> {
        // The Bot probe, generation gate and SQLite writer can all delay a
        // submit. Check both the requested and any matched session as of this
        // transaction, independently of the request's creation timestamp.
        let now = if enforce_controller.is_some() && session.bot_id.is_some() {
            crate::auth::now_unix_secs()
        } else {
            request.updated_at
        };
        if let Some(expectation) = enforce_controller {
            crate::delegation_db::ensure_session_controller_tx(
                tx,
                &session.id,
                request.account_id,
                expectation,
                now,
            )?;
        }
        if let Some(hit) = Self::find_concurrent_chat_tx(
            tx,
            request.account_id,
            &request.request_id,
            authorization,
            idempotency,
            enforce_controller,
            now,
        )? {
            return Ok(hit);
        }
        // The current Bot version and lifecycle govern new writes only.
        Self::validate_bot_session_tx(tx, session, create_session)?;
        if create_session {
            tx.execute(
                "INSERT INTO chat_sessions
                    (id, account_id, environment_id, instance_id, directory,
                     canonical_directory, provider_id, model_id, variant,
                     created_at, updated_at, bot_id, bot_snapshot)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    session.id,
                    session.account_id,
                    session.environment_id,
                    session.instance_id,
                    session.directory,
                    session.canonical_directory,
                    session.provider_id,
                    session.model_id,
                    session.variant,
                    session.created_at,
                    session.updated_at,
                    session.bot_id,
                    session.bot_snapshot
                ],
            )?;
        } else {
            let exists: i64 = tx.query_row(
                "SELECT COUNT(*) FROM chat_sessions
                 WHERE id = ?1 AND account_id = ?2 AND environment_id = ?3
                   AND instance_id = ?4 AND canonical_directory = ?5
                   AND provider_id = ?6 AND model_id = ?7 AND variant = ?8",
                params![
                    session.id,
                    session.account_id,
                    session.environment_id,
                    session.instance_id,
                    session.canonical_directory,
                    session.provider_id,
                    session.model_id,
                    session.variant
                ],
                |row| row.get(0),
            )?;
            if exists == 0 {
                return Err(StoreError::EnvironmentNotFound.into());
            }
        }
        tx.execute(
            "INSERT INTO chat_requests
                (request_id, session_id, account_id, environment_id, instance_id,
                 directory, canonical_directory, provider_id, model_id, variant,
                 text, references_json, state, error, attempt_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'submitting', NULL, ?13, ?14, ?15)",
            params![
                request.request_id,
                request.session_id,
                request.account_id,
                request.environment_id,
                request.instance_id,
                request.directory,
                request.canonical_directory,
                request.provider_id,
                request.model_id,
                request.variant,
                request.text,
                request.references_json,
                request.attempt_id,
                request.created_at,
                request.updated_at
            ],
        )?;
        if let Some((client_key, fingerprint)) = idempotency {
            tx.execute(
                "INSERT INTO chat_idempotency
                    (account_id, client_key, fingerprint, request_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    request.account_id,
                    client_key,
                    fingerprint,
                    request.request_id,
                    request.created_at
                ],
            )?;
        }
        Ok(StartChatRequestResult::Created(request.clone()))
    }

    pub fn start_chat_request(
        &self,
        session: &ChatSessionRecord,
        request: &ChatRequestRecord,
        create_session: bool,
        authorization: Option<BearerControlAuth<'_>>,
        idempotency: Option<(&str, &str)>,
    ) -> Result<StartChatRequestResult, StoreError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = match Self::start_chat_request_tx(
            &tx,
            session,
            request,
            create_session,
            authorization,
            idempotency,
            None,
        ) {
            Ok(result) => result,
            Err(ControlWriteError::Store(err)) => return Err(err),
            Err(ControlWriteError::Delegation(err)) => return Err(err.into()),
        };
        tx.commit()?;
        Ok(result)
    }
    /// Conditional state transition bound to the current dispatch attempt;
    /// only that attempt's sending state may move to accepted.
    /// When a request transitions into `accepted`, only a continuation failure
    /// that this adoption actually resolves is cleared. Historical verification
    /// findings remain until their own request is verified by a snapshot.
    pub fn accept_chat_request(
        &self,
        request_id: &str,
        account_id: i64,
        attempt_id: &str,
        now: i64,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE chat_requests SET state = 'accepted', error = NULL, updated_at = ?1
             WHERE request_id = ?2 AND account_id = ?3 AND attempt_id = ?4
               AND state IN ('submitting', 'uncertain')",
            params![now, request_id, account_id, attempt_id],
        )?;
        if changed == 1
            && let Some(session_id) = tx
                .query_row(
                    "SELECT session_id FROM chat_requests
                     WHERE request_id = ?1 AND account_id = ?2",
                    params![request_id, account_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
        {
            tx.execute(
                "UPDATE chat_session_recovery
                 SET continuation_unavailable_reason = NULL,
                     updated_at = ?2
                 WHERE session_id = ?1
                   AND continuation_unavailable_reason IN ('session_mapping_missing', 'session_binding_changed')",
                params![session_id, now],
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    pub fn fail_chat_request(
        &self,
        request_id: &str,
        account_id: i64,
        attempt_id: &str,
        error: &str,
        now: i64,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE chat_requests SET state = 'failed', error = ?1, updated_at = ?2
             WHERE request_id = ?3 AND account_id = ?4 AND attempt_id = ?5
               AND state = 'submitting'",
            params![error, now, request_id, account_id, attempt_id],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    pub fn mark_chat_request_uncertain(
        &self,
        request_id: &str,
        account_id: i64,
        attempt_id: &str,
        error: &str,
        now: i64,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE chat_requests SET state = 'uncertain', error = ?1, updated_at = ?2
             WHERE request_id = ?3 AND account_id = ?4 AND attempt_id = ?5
               AND state = 'submitting'",
            params![error, now, request_id, account_id, attempt_id],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Converge a submitting row whose dispatch attempt is proven inactive.
    /// Conditional on request id, account, attempt id and submitting state so
    /// an active attempt can never be stolen merely by waiting.
    fn recover_stale_chat_request_tx(
        tx: &rusqlite::Transaction<'_>,
        request_id: &str,
        account_id: i64,
        attempt_id: &str,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
    ) -> Result<bool, StoreError> {
        Self::authorize_bearer_control_tx(tx, account_id, authorization, now)?;
        Self::validate_request_bot_lifecycle_tx(tx, request_id, account_id)?;
        let changed = tx.execute(
            "UPDATE chat_requests
             SET state = 'uncertain', error = 'request_settlement_failed', updated_at = ?1
             WHERE request_id = ?2 AND account_id = ?3 AND attempt_id = ?4
               AND state = 'submitting'",
            params![now, request_id, account_id, attempt_id],
        )?;
        Ok(changed == 1)
    }

    pub fn recover_stale_chat_request(
        &self,
        request_id: &str,
        account_id: i64,
        attempt_id: &str,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
    ) -> Result<bool, StoreError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::recover_stale_chat_request_tx(
            &tx,
            request_id,
            account_id,
            attempt_id,
            authorization,
            now,
        )?;
        tx.commit()?;
        Ok(result)
    }
    /// Atomically claim the single retry right for an uncertain request with a
    /// fresh dispatch attempt id. Other concurrent retries observe the current
    /// stored state and do not dispatch a second Daemon request.
    fn claim_chat_retry_tx(
        tx: &rusqlite::Transaction<'_>,
        request_id: &str,
        account_id: i64,
        expected: Option<&ChatRequestRecord>,
        attempt_id: Option<&str>,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
    ) -> Result<Option<(bool, ChatRequestRecord)>, StoreError> {
        let token_id = authorization.as_ref().map(|auth| auth.token_id);
        Self::authorize_bearer_control_tx(tx, account_id, authorization, now)?;
        let Some(mut existing) = Self::read_chat_request(tx, request_id, Some(account_id))? else {
            return Ok(None);
        };
        Self::authorize_existing_chat_scope_tx(tx, account_id, token_id, &existing, now)?;
        // HTTP already matched the original text and canonical reference bytes.
        // A retry cannot adopt a different payload while waiting on a probe.
        if expected.is_some_and(|prior| {
            prior.session_id != existing.session_id
                || prior.text != existing.text
                || prior.references_json != existing.references_json
        }) {
            return Err(StoreError::RequestConflict);
        }
        if existing.state != "uncertain"
            || expected.is_some_and(|prior| prior.attempt_id != existing.attempt_id)
        {
            return Ok(Some((false, existing)));
        }
        // A failed probe still requires an authorized, current result, but it
        // never grants the right to create an attempt.
        let Some(attempt_id) = attempt_id else {
            return Ok(Some((false, existing)));
        };
        Self::validate_request_bot_lifecycle_tx(tx, request_id, account_id)?;
        let changed = tx.execute(
            "UPDATE chat_requests
             SET state = 'submitting', error = NULL, attempt_id = ?1, updated_at = ?2
             WHERE request_id = ?3 AND account_id = ?4 AND state = 'uncertain' AND attempt_id = ?5",
            params![attempt_id, now, request_id, account_id, existing.attempt_id],
        )?;
        if changed == 1 {
            existing.state = "submitting".to_owned();
            existing.error = None;
            existing.attempt_id = attempt_id.to_owned();
            existing.updated_at = now;
            Ok(Some((true, existing)))
        } else {
            let current = Self::read_chat_request(tx, request_id, Some(account_id))?;
            Ok(current.map(|row| (false, row)))
        }
    }

    pub fn claim_chat_retry(
        &self,
        request_id: &str,
        account_id: i64,
        attempt_id: &str,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
    ) -> Result<Option<(bool, ChatRequestRecord)>, StoreError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::claim_chat_retry_tx(
            &tx,
            request_id,
            account_id,
            None,
            Some(attempt_id),
            authorization,
            now,
        )?;
        tx.commit()?;
        Ok(result)
    }
    fn read_chat_session_row(
        row: &rusqlite::Row<'_>,
    ) -> Result<ChatSessionRecord, rusqlite::Error> {
        Ok(ChatSessionRecord {
            id: row.get(0)?,
            account_id: row.get(1)?,
            environment_id: row.get(2)?,
            instance_id: row.get(3)?,
            directory: row.get(4)?,
            canonical_directory: row.get(5)?,
            provider_id: row.get(6)?,
            model_id: row.get(7)?,
            variant: row.get(8)?,
            created_at: row.get(9)?,
            updated_at: row.get(10)?,
            device_name: row.get(11)?,
            system_account: row.get(12)?,
            first_message: row.get(13)?,
            needs_verification: row.get::<_, i64>(14)? != 0,
            verification_reason: row.get(15)?,
            continuation_unavailable_reason: row.get(16)?,
            bot_id: row.get(17)?,
            bot_snapshot: row.get(18)?,
        })
    }

    const CHAT_SESSION_SELECT: &'static str =
        "SELECT s.id, s.account_id, s.environment_id, s.instance_id,
                s.directory, s.canonical_directory, s.provider_id, s.model_id,
                s.variant, s.created_at, s.updated_at,
                COALESCE(i.device_name, e.name), COALESCE(i.system_account, ''),
                (SELECT r.text FROM chat_requests r WHERE r.session_id = s.id
                 ORDER BY r.rowid LIMIT 1),
                COALESCE(rec.needs_verification, 0),
                rec.verification_reason,
                rec.continuation_unavailable_reason,
                s.bot_id, s.bot_snapshot";

    const CHAT_SESSION_FROM: &'static str = "FROM chat_sessions s
         JOIN environments e ON e.id = s.environment_id
         LEFT JOIN environment_identities i ON i.environment_id = s.environment_id
         LEFT JOIN chat_session_recovery rec ON rec.session_id = s.id";

    pub(crate) fn session_directory(
        &self,
        account_id: i64,
        bot_id: Option<&str>,
    ) -> Result<Vec<SessionDirectoryEntry>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let sql = format!(
            "{}, d.reserved_child_session_id IS NULL AS is_root, o.title, coalesce(o.revision, 0) AS revision,
                coalesce(o.pinned, 0) AS pinned, coalesce(o.archived, 0) AS archived
             {}
             LEFT JOIN delegations d ON d.reserved_child_session_id = s.id
             LEFT JOIN session_organization o ON o.session_id = s.id
             WHERE s.account_id = ?1 AND (?2 IS NULL OR s.bot_id = ?2) AND NOT (s.id GLOB 'dev_*' AND s.provider_id='codex' AND s.model_id='')
               AND EXISTS (SELECT 1 FROM chat_requests r
                           WHERE r.session_id = s.id AND r.state != 'failed')
             ORDER BY s.updated_at DESC, s.rowid DESC",
            Self::CHAT_SESSION_SELECT, Self::CHAT_SESSION_FROM
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![account_id, bot_id], |row| {
            Ok(SessionDirectoryEntry {
                session: Self::read_chat_session_row(row)?,
                organization: if row.get("is_root")? {
                    Some(SessionOrganization {
                        title: row.get("title")?,
                        revision: row.get("revision")?,
                        pinned: row.get("pinned")?,
                        archived: row.get("archived")?,
                    })
                } else {
                    None
                },
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn list_chat_sessions_for_account(
        &self,
        account_id: i64,
    ) -> Result<Vec<ChatSessionRecord>, StoreError> {
        Ok(self
            .session_directory(account_id, None)?
            .into_iter()
            .map(|entry| entry.session)
            .collect())
    }

    pub fn list_bot_sessions_for_account(
        &self,
        bot_id: &str,
        account_id: i64,
    ) -> Result<Vec<ChatSessionRecord>, StoreError> {
        Ok(self
            .session_directory(account_id, Some(bot_id))?
            .into_iter()
            .map(|entry| entry.session)
            .collect())
    }

    pub fn find_chat_session_for_account(
        &self,
        session_id: &str,
        account_id: i64,
    ) -> Result<Option<ChatSessionRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        Self::read_chat_session(&conn, session_id, account_id)
    }

    /// Read a request and its owning session from one SQLite snapshot.
    pub fn chat_request_state_for_account(
        &self,
        request_id: &str,
        account_id: i64,
    ) -> Result<Option<(ChatRequestRecord, ChatSessionRecord)>, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let Some(request) = Self::read_chat_request(&tx, request_id, Some(account_id))? else {
            return Ok(None);
        };
        let Some(session) = Self::read_chat_session(&tx, &request.session_id, account_id)? else {
            return Ok(None);
        };
        tx.commit()?;
        Ok(Some((request, session)))
    }

    /// Read ownership, request states, interactions and the latest bounded
    /// event page from the same SQLite read snapshot. Active/stop state is
    /// derived from persisted history rather than only from the returned page.
    pub fn chat_session_detail(
        &self,
        session_id: &str,
        account_id: i64,
    ) -> Result<Option<ChatSessionDetail>, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let Some(session) = Self::read_chat_session(&tx, session_id, account_id)? else {
            return Ok(None);
        };
        let delegation = Self::child_delegation_tx(&tx, session_id)?;
        let is_delegation_child = delegation.is_some();
        let requests = Self::read_session_requests(&tx, session_id)?;
        let initial_delegation = if let Some(source) = delegation
            && requests.iter().any(|request| {
                request.request_id == source.child_request_id && request.attempt_id == source.id
            }) {
            Some(serde_json::json!({
                "request_id": source.child_request_id, "delegation_id":source.id,
                "parent_session_id":source.parent_session_id, "can_reply":source.may_answer_first_turn(&tx)?,
            }))
        } else {
            None
        };
        let page = Self::read_event_page(
            &tx,
            session_id,
            ChatEventCursor::Latest,
            CHAT_EVENTS_DEFAULT_LIMIT,
        )?;
        let interactions = Self::read_session_interactions(&tx, session_id)?;
        let pending_interaction_count = interactions
            .iter()
            .filter(|interaction| {
                matches!(
                    interaction.state.as_str(),
                    "pending" | "claimed" | "uncertain"
                )
            })
            .count();
        let active_request_id: Option<String> = tx
            .query_row(
                "SELECT r.request_id FROM chat_requests r
                 WHERE r.session_id = ?1 AND r.state = 'accepted'
                   AND NOT EXISTS (
                       SELECT 1 FROM chat_events e
                       WHERE e.session_id = r.session_id
                         AND e.request_id = r.request_id
                         AND e.kind = 'terminal'
                   )
                 ORDER BY r.rowid LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        let stop_pending = match active_request_id.as_deref() {
            Some(request_id) => {
                let last_kind: Option<String> = tx
                    .query_row(
                        "SELECT kind FROM chat_events
                         WHERE session_id = ?1 AND request_id = ?2
                           AND kind IN ('stop_requested', 'stop_failed', 'terminal')
                         ORDER BY seq DESC LIMIT 1",
                        params![session_id, request_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                last_kind.as_deref() == Some("stop_requested")
            }
            None => false,
        };
        tx.commit()?;
        let needs_verification = session.needs_verification;
        let verification_reason = session.verification_reason.clone();
        let continuation_unavailable_reason = session.continuation_unavailable_reason.clone();
        let continuation_available = continuation_unavailable_reason.is_none();
        Ok(Some(ChatSessionDetail {
            is_delegation_child,
            initial_delegation,
            session,
            requests,
            events: page.events,
            interactions,
            latest_seq: page.latest_seq,
            last_seq: page.last_seq,
            event_has_more: page.has_more,
            next_cursor: page.next_cursor,
            pending_interaction_count,
            active_request_id,
            stop_pending,
            needs_verification,
            verification_reason,
            continuation_available,
            continuation_unavailable_reason,
        }))
    }

    /// Read one bounded event page for an owned session in a single read
    /// snapshot, together with the session's authoritative latest sequence.
    pub fn chat_session_event_page(
        &self,
        session_id: &str,
        account_id: i64,
        cursor: ChatEventCursor,
        limit: usize,
    ) -> Result<Option<ChatEventPage>, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        if Self::read_chat_session(&tx, session_id, account_id)?.is_none() {
            return Ok(None);
        }
        let limit = limit.clamp(1, CHAT_EVENTS_MAX_LIMIT);
        let page = Self::read_event_page(&tx, session_id, cursor, limit)?;
        tx.commit()?;
        Ok(Some(page))
    }

    fn read_chat_session(
        conn: &Connection,
        session_id: &str,
        account_id: i64,
    ) -> Result<Option<ChatSessionRecord>, StoreError> {
        let sql = format!(
            // Reserved development roots have no ordinary model or chat entry point.
            "{} {} WHERE s.id = ?1 AND s.account_id = ?2
             AND (s.id NOT GLOB 'dev_*' OR NOT EXISTS (
               SELECT 1 FROM development_requests d WHERE d.account_id=s.account_id
                 AND d.snapshot->>'$.target.binding.session_id'=s.id
                 AND (d.snapshot->>'$.authorization' IS NOT NULL OR d.snapshot->>'$.creation' IS NOT NULL)))",
            Self::CHAT_SESSION_SELECT,
            Self::CHAT_SESSION_FROM
        );
        let session = conn
            .query_row(
                &sql,
                params![session_id, account_id],
                Self::read_chat_session_row,
            )
            .optional()?;
        Ok(session)
    }

    /// True when a persisted session already has at least one non-failed
    /// request (a valid continuation target rather than a first-turn ghost).
    pub fn chat_session_has_effective_request(
        &self,
        session_id: &str,
        account_id: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let exists: i64 = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM chat_sessions s
                 JOIN chat_requests r ON r.session_id = s.id AND r.account_id = s.account_id
                 WHERE s.id = ?1 AND s.account_id = ?2 AND r.state != 'failed'
             )",
            params![session_id, account_id],
            |row| row.get(0),
        )?;
        Ok(exists != 0)
    }

    /// True only for the first request persisted for a session; Server uses
    /// this to decide whether the Daemon may create the initial native mapping.
    pub fn is_first_chat_request(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let first: Option<String> = conn
            .query_row(
                "SELECT request_id FROM chat_requests
                 WHERE session_id = ?1 ORDER BY rowid LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        match first {
            Some(first) => Ok(first == request_id),
            None => Err(StoreError::EnvironmentNotFound),
        }
    }

    fn read_session_requests(
        conn: &Connection,
        session_id: &str,
    ) -> Result<Vec<ChatRequestRecord>, StoreError> {
        let mut stmt = conn.prepare(
            "SELECT request_id, session_id, account_id, environment_id, instance_id,
                    directory, canonical_directory, provider_id, model_id, variant,
                    text, references_json, state, error, attempt_id, created_at, updated_at
             FROM chat_requests WHERE session_id = ?1 ORDER BY rowid",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(ChatRequestRecord {
                request_id: row.get(0)?,
                session_id: row.get(1)?,
                account_id: row.get(2)?,
                environment_id: row.get(3)?,
                instance_id: row.get(4)?,
                directory: row.get(5)?,
                canonical_directory: row.get(6)?,
                provider_id: row.get(7)?,
                model_id: row.get(8)?,
                variant: row.get(9)?,
                text: row.get(10)?,
                references_json: row.get(11)?,
                state: row.get(12)?,
                error: row.get(13)?,
                attempt_id: row.get(14)?,
                created_at: row.get(15)?,
                updated_at: row.get(16)?,
            })
        })?;
        let mut requests = Vec::new();
        for row in rows {
            requests.push(row?);
        }
        Ok(requests)
    }

    fn read_chat_event_row(row: &rusqlite::Row<'_>) -> Result<ChatEventRecord, rusqlite::Error> {
        Ok(ChatEventRecord {
            session_id: row.get(0)?,
            request_id: row.get(1)?,
            seq: row.get(2)?,
            kind: row.get(3)?,
            payload: row.get(4)?,
            created_at: row.get(5)?,
        })
    }

    /// Read a bounded page in ascending `seq` order. The `(session_id, seq)`
    /// primary key already provides the ordered index for every cursor mode.
    fn read_event_page(
        conn: &Connection,
        session_id: &str,
        cursor: ChatEventCursor,
        limit: usize,
    ) -> Result<ChatEventPage, StoreError> {
        let fetch_limit = i64::try_from(limit).unwrap_or(i64::MAX).saturating_add(1);
        let mut events = Vec::new();
        let (has_more, next_cursor) = match cursor {
            ChatEventCursor::After(after_seq) => {
                let mut stmt = conn.prepare(
                    "SELECT session_id, request_id, seq, kind, payload, created_at
                     FROM chat_events
                     WHERE session_id = ?1 AND seq > ?2
                     ORDER BY seq ASC LIMIT ?3",
                )?;
                let rows = stmt.query_map(
                    params![session_id, after_seq, fetch_limit],
                    Self::read_chat_event_row,
                )?;
                for row in rows {
                    events.push(row?);
                }
                let has_more = events.len() > limit;
                if has_more {
                    events.truncate(limit);
                }
                let next_cursor = if has_more {
                    events.last().map(|event| event.seq)
                } else {
                    None
                };
                (has_more, next_cursor)
            }
            ChatEventCursor::Before(before_seq) => {
                let mut stmt = conn.prepare(
                    "SELECT session_id, request_id, seq, kind, payload, created_at
                     FROM chat_events
                     WHERE session_id = ?1 AND seq < ?2
                     ORDER BY seq DESC LIMIT ?3",
                )?;
                let rows = stmt.query_map(
                    params![session_id, before_seq, fetch_limit],
                    Self::read_chat_event_row,
                )?;
                for row in rows {
                    events.push(row?);
                }
                let has_more = events.len() > limit;
                if has_more {
                    events.truncate(limit);
                }
                events.reverse();
                let next_cursor = if has_more {
                    events.first().map(|event| event.seq)
                } else {
                    None
                };
                (has_more, next_cursor)
            }
            ChatEventCursor::Latest => {
                let mut stmt = conn.prepare(
                    "SELECT session_id, request_id, seq, kind, payload, created_at
                     FROM chat_events
                     WHERE session_id = ?1
                     ORDER BY seq DESC LIMIT ?2",
                )?;
                let rows =
                    stmt.query_map(params![session_id, fetch_limit], Self::read_chat_event_row)?;
                for row in rows {
                    events.push(row?);
                }
                let has_more = events.len() > limit;
                if has_more {
                    events.truncate(limit);
                }
                events.reverse();
                let next_cursor = if has_more {
                    events.first().map(|event| event.seq)
                } else {
                    None
                };
                (has_more, next_cursor)
            }
        };
        let latest_seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM chat_events WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        let last_seq = events.last().map_or(0, |event| event.seq);
        Ok(ChatEventPage {
            events,
            latest_seq,
            last_seq,
            has_more,
            next_cursor,
        })
    }

    const CHAT_INTERACTION_SELECT: &'static str =
        "SELECT i.session_id, i.interaction_id, i.request_id, i.environment_id,
                i.connection_generation, i.kind, i.item_id, i.state, i.spec_json,
                i.decision, i.answer_summary, i.outcome, i.created_at, i.updated_at
         FROM chat_interactions i";

    fn read_chat_interaction_row(
        row: &rusqlite::Row<'_>,
    ) -> Result<ChatInteractionRecord, rusqlite::Error> {
        Ok(ChatInteractionRecord {
            session_id: row.get(0)?,
            interaction_id: row.get(1)?,
            request_id: row.get(2)?,
            environment_id: row.get(3)?,
            connection_generation: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
            kind: row.get(5)?,
            item_id: row.get(6)?,
            state: row.get(7)?,
            spec_json: row.get(8)?,
            decision: row.get(9)?,
            answer_summary: row.get(10)?,
            outcome: row.get(11)?,
            created_at: row.get(12)?,
            updated_at: row.get(13)?,
        })
    }

    fn read_session_interactions(
        conn: &Connection,
        session_id: &str,
    ) -> Result<Vec<ChatInteractionRecord>, StoreError> {
        let sql = format!(
            "{} WHERE i.session_id = ?1 ORDER BY i.rowid",
            Self::CHAT_INTERACTION_SELECT
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![session_id], Self::read_chat_interaction_row)?;
        let mut interactions = Vec::new();
        for row in rows {
            interactions.push(row?);
        }
        Ok(interactions)
    }

    fn read_interaction_for_account(
        conn: &Connection,
        session_id: &str,
        interaction_id: &str,
        account_id: i64,
    ) -> Result<Option<ChatInteractionRecord>, StoreError> {
        let sql = format!(
            "{} JOIN chat_sessions s ON s.id = i.session_id
             JOIN chat_requests r ON r.request_id = i.request_id
             WHERE i.session_id = ?1 AND i.interaction_id = ?2
               AND s.account_id = ?3 AND r.account_id = ?3
               AND r.session_id = i.session_id
               AND r.environment_id = i.environment_id
               AND s.environment_id = i.environment_id",
            Self::CHAT_INTERACTION_SELECT
        );
        Ok(conn
            .query_row(
                &sql,
                params![session_id, interaction_id, account_id],
                Self::read_chat_interaction_row,
            )
            .optional()?)
    }

    pub fn find_chat_interaction_for_account(
        &self,
        session_id: &str,
        interaction_id: &str,
        account_id: i64,
    ) -> Result<Option<ChatInteractionRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        Self::read_interaction_for_account(&conn, session_id, interaction_id, account_id)
    }

    fn claim_chat_interaction_tx(
        tx: &rusqlite::Transaction<'_>,
        expected: &ChatInteractionRecord,
        account_id: i64,
        decision: &str,
        answer_summary: Option<&str>,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
    ) -> Result<ClaimInteractionResult, StoreError> {
        let session_id = expected.session_id.as_str();
        let interaction_id = expected.interaction_id.as_str();
        let generation = expected.connection_generation;
        Self::authorize_bearer_control_tx(tx, account_id, authorization, now)?;
        let Some(interaction) =
            Self::read_interaction_for_account(tx, session_id, interaction_id, account_id)?
        else {
            return Ok(ClaimInteractionResult::NotFound);
        };
        if interaction.state != "pending" || interaction.connection_generation != generation {
            return Ok(ClaimInteractionResult::Conflict(interaction));
        }
        let terminal_exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chat_events
             WHERE session_id = ?1 AND request_id = ?2 AND kind = 'terminal'",
            params![session_id, interaction.request_id],
            |row| row.get(0),
        )?;
        if terminal_exists > 0 {
            return Ok(ClaimInteractionResult::Conflict(interaction));
        }
        let changed = tx.execute(
            "UPDATE chat_interactions
             SET state = 'claimed', decision = ?1, answer_summary = ?2,
                 outcome = NULL, updated_at = ?3
             WHERE session_id = ?4 AND interaction_id = ?5 AND state = 'pending'
               AND connection_generation = ?6",
            params![
                decision,
                answer_summary,
                now,
                session_id,
                interaction_id,
                generation as i64
            ],
        )?;
        if changed != 1 {
            let current =
                Self::read_interaction_for_account(tx, session_id, interaction_id, account_id)?
                    .ok_or(StoreError::EnvironmentNotFound)?;
            return Ok(ClaimInteractionResult::Conflict(current));
        }
        let event = Self::append_event_tx(
            tx,
            session_id,
            &interaction.request_id,
            "interaction_claimed",
            &serde_json::json!({
                "kind": "interaction_claimed",
                "interaction_kind": interaction.kind,
                "item_id": interaction.item_id,
                "by": format!("account:{account_id}"),
            })
            .to_string(),
            now,
        )?;
        let mut claimed = interaction;
        claimed.state = "claimed".to_owned();
        claimed.decision = Some(decision.to_owned());
        claimed.answer_summary = answer_summary.map(str::to_owned);
        claimed.updated_at = now;
        Ok(ClaimInteractionResult::Claimed(claimed, event))
    }

    pub fn claim_chat_interaction(
        &self,
        expected: &ChatInteractionRecord,
        account_id: i64,
        decision: &str,
        answer_summary: Option<&str>,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
    ) -> Result<ClaimInteractionResult, StoreError> {
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::claim_chat_interaction_tx(
            &tx,
            expected,
            account_id,
            decision,
            answer_summary,
            authorization,
            now,
        )?;
        tx.commit()?;
        Ok(result)
    }
    pub fn settle_chat_interaction(
        &self,
        expected: &ChatInteractionRecord,
        account_id: i64,
        state: &str,
        outcome: &str,
        now: i64,
    ) -> Result<Option<(ChatInteractionRecord, ChatEventRecord)>, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result =
            Self::settle_chat_interaction_tx(&tx, expected, account_id, state, outcome, now)?;
        tx.commit()?;
        Ok(result)
    }

    fn settle_chat_interaction_tx(
        tx: &rusqlite::Transaction<'_>,
        expected: &ChatInteractionRecord,
        account_id: i64,
        state: &str,
        outcome: &str,
        now: i64,
    ) -> Result<Option<(ChatInteractionRecord, ChatEventRecord)>, StoreError> {
        let session_id = expected.session_id.as_str();
        let interaction_id = expected.interaction_id.as_str();
        let generation = expected.connection_generation;
        let Some(interaction) =
            Self::read_interaction_for_account(tx, session_id, interaction_id, account_id)?
        else {
            return Ok(None);
        };
        if interaction.state != "claimed" || interaction.connection_generation != generation {
            return Ok(None);
        }
        let state = if state == "failed" && outcome == "failed"
            && tx.query_row("SELECT EXISTS(SELECT 1 FROM delegations WHERE child_request_id=?1 AND child_session_id=?2)",params![interaction.request_id,session_id],|r|r.get::<_,bool>(0))?
        {
            // An upstream write may already have happened. Never re-open the prompt.
            "uncertain"
        } else { state };
        let changed = tx.execute(
            "UPDATE chat_interactions SET state = ?1, outcome = ?2, updated_at = ?3
             WHERE session_id = ?4 AND interaction_id = ?5 AND state = 'claimed'
               AND connection_generation = ?6",
            params![
                state,
                outcome,
                now,
                session_id,
                interaction_id,
                generation as i64
            ],
        )?;
        if changed != 1 {
            return Ok(None);
        }
        let mut payload = serde_json::json!({
            "kind": "interaction_resolved",
            "interaction_kind": interaction.kind,
            "item_id": interaction.item_id,
            "state": state,
            "outcome": outcome,
        });
        if let Some(decision) = interaction.decision.as_deref() {
            payload["decision"] = serde_json::Value::String(decision.to_owned());
        }
        if let Some(summary) = interaction.answer_summary.as_deref() {
            payload["answer_summary"] = serde_json::Value::String(summary.to_owned());
        }
        let event = Self::append_event_tx(
            tx,
            session_id,
            &interaction.request_id,
            "interaction_resolved",
            &payload.to_string(),
            now,
        )?;
        if state == "applied" {
            tx.execute(
                "UPDATE delegations SET state='running',updated_at=?1
                 WHERE child_session_id=?2 AND child_request_id=?3 AND state='waiting'
                   AND id=(SELECT attempt_id FROM chat_requests WHERE request_id=?3)
                   AND NOT EXISTS(SELECT 1 FROM chat_interactions WHERE session_id=?2 AND request_id=?3
                      AND state IN ('pending','claimed','uncertain'))",
                params![now,session_id,interaction.request_id])?;
        }
        let mut settled = interaction;
        settled.state = state.to_owned();
        settled.outcome = Some(outcome.to_owned());
        settled.updated_at = now;
        Ok(Some((settled, event)))
    }

    /// Verify that an incoming Daemon event belongs to the persisted request
    /// and session, and return the owning account, environment and request state.
    pub fn chat_event_target(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<Option<(i64, String, String)>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let found = conn
            .query_row(
                "SELECT s.account_id, s.environment_id, r.state
                 FROM chat_sessions s
                 JOIN chat_requests r ON r.session_id = s.id
                 WHERE s.id = ?1 AND r.request_id = ?2
                   AND NOT (s.id GLOB 'dev_*' AND s.provider_id='codex' AND s.model_id='')
                   AND NOT EXISTS(SELECT 1 FROM delegations d
                       WHERE d.child_session_id = s.id AND d.child_request_id = r.request_id AND r.attempt_id = d.id)
                   AND r.account_id = s.account_id
                   AND r.environment_id = s.environment_id",
                params![session_id, request_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        Ok(found)
    }

    fn append_event_tx(
        tx: &Connection,
        session_id: &str,
        request_id: &str,
        kind: &str,
        payload: &str,
        now: i64,
    ) -> Result<ChatEventRecord, StoreError> {
        Self::append_event_with_identity_tx(
            tx, session_id, request_id, None, None, kind, payload, now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn append_event_with_identity_tx(
        tx: &Connection,
        session_id: &str,
        request_id: &str,
        daemon_seq: Option<i64>,
        event_id: Option<&str>,
        kind: &str,
        payload: &str,
        now: i64,
    ) -> Result<ChatEventRecord, StoreError> {
        let seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_events WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO chat_events
                (session_id, request_id, seq, daemon_seq, event_id, kind, payload, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                session_id, request_id, seq, daemon_seq, event_id, kind, payload, now
            ],
        )?;
        tx.execute(
            "UPDATE chat_sessions SET updated_at = ?1 WHERE id = ?2",
            params![now, session_id],
        )?;
        Ok(ChatEventRecord {
            session_id: session_id.to_owned(),
            request_id: request_id.to_owned(),
            seq,
            kind: kind.to_owned(),
            payload: payload.to_owned(),
            created_at: now,
        })
    }

    fn max_daemon_seq_tx(tx: &Connection, session_id: &str) -> Result<i64, StoreError> {
        Ok(tx.query_row(
            "SELECT COALESCE(MAX(daemon_seq), 0) FROM chat_events WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?)
    }

    /// Converge stale in-flight `submitting` requests and `claimed` (submitting)
    /// interactions left over from a previous Server process to `uncertain` with
    /// reason `server_restarted`. Mark in-flight development operations unknown
    /// in the same IMMEDIATE transaction before accepting external traffic.
    pub fn recover_on_startup(&self, now: i64) -> Result<StartupRecoveryReport, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        development::recover(&tx, now)?;
        let converged_requests = tx.execute(
            "UPDATE chat_requests
             SET state = 'uncertain', error = 'server_restarted', updated_at = ?1
             WHERE state = 'submitting'",
            params![now],
        )?;
        let claimed_interactions = {
            let sql = format!(
                "{} WHERE i.state = 'claimed' ORDER BY i.rowid",
                Self::CHAT_INTERACTION_SELECT
            );
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt.query_map([], Self::read_chat_interaction_row)?;
            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            items
        };
        let mut converged_interactions = 0usize;
        for interaction in claimed_interactions {
            let changed = tx.execute(
                "UPDATE chat_interactions
                 SET state = 'uncertain', outcome = 'server_restarted', updated_at = ?1
                 WHERE session_id = ?2 AND interaction_id = ?3 AND state = 'claimed'",
                params![now, interaction.session_id, interaction.interaction_id],
            )?;
            if changed != 1 {
                continue;
            }
            let mut payload = serde_json::json!({
                "kind": "interaction_resolved",
                "interaction_kind": interaction.kind,
                "item_id": interaction.item_id,
                "state": "uncertain",
                "outcome": "server_restarted",
            });
            if let Some(decision) = interaction.decision.as_deref() {
                payload["decision"] = serde_json::Value::String(decision.to_owned());
            }
            if let Some(summary) = interaction.answer_summary.as_deref() {
                payload["answer_summary"] = serde_json::Value::String(summary.to_owned());
            }
            Self::append_event_tx(
                &tx,
                &interaction.session_id,
                &interaction.request_id,
                "interaction_resolved",
                &payload.to_string(),
                now,
            )?;
            converged_interactions += 1;
        }
        tx.commit()?;
        Ok(StartupRecoveryReport {
            converged_requests,
            converged_interactions,
        })
    }

    /// Read persisted session cursors for one environment in a single read
    /// transaction so the Server can initiate reconnect synchronization.
    pub fn sync_cursors_for_environment(
        &self,
        environment_id: &str,
    ) -> Result<Vec<SyncSessionCursorRecord>, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let mut stmt = tx.prepare(
            "SELECT s.id,
                    COALESCE((SELECT MAX(e.daemon_seq) FROM chat_events e WHERE e.session_id = s.id), 0),
                    (SELECT r.request_id FROM chat_requests r
                     WHERE r.session_id = s.id AND r.state = 'accepted'
                       AND NOT EXISTS (
                           SELECT 1 FROM chat_events e
                           WHERE e.session_id = r.session_id
                             AND e.request_id = r.request_id
                             AND e.kind = 'terminal'
                       )
                     ORDER BY r.rowid LIMIT 1),
                    (SELECT r.request_id FROM chat_requests r
                     JOIN chat_session_recovery rec ON rec.session_id = r.session_id
                     WHERE r.session_id = s.id AND rec.needs_verification = 1
                       AND EXISTS (
                           SELECT 1 FROM chat_events e
                           WHERE e.session_id = r.session_id
                             AND e.request_id = r.request_id
                             AND e.kind = 'terminal'
                             AND e.payload LIKE '%\"error\":\"needs_verification\"%'
                       )
                     ORDER BY r.rowid DESC LIMIT 1),
                    EXISTS (
                        SELECT 1 FROM chat_requests r
                        WHERE r.session_id = s.id AND r.state = 'accepted'
                    )
             FROM chat_sessions s
             WHERE s.environment_id = ?1 AND NOT (s.id GLOB 'dev_*' AND s.provider_id='codex' AND s.model_id='')
             ORDER BY
                 CASE WHEN EXISTS (
                     SELECT 1 FROM chat_requests r
                     WHERE r.session_id = s.id AND r.state = 'accepted'
                       AND NOT EXISTS (
                           SELECT 1 FROM chat_events e
                           WHERE e.session_id = r.session_id
                             AND e.request_id = r.request_id
                             AND e.kind = 'terminal'
                       )
                 ) THEN 0 ELSE 1 END,
                 s.updated_at DESC,
                 s.rowid DESC",
        )?;
        let rows = stmt.query_map(params![environment_id], |row| {
            let last_seq = row.get::<_, i64>(1)?;
            Ok(SyncSessionCursorRecord {
                session_id: row.get(0)?,
                last_daemon_seq: u64::try_from(last_seq).unwrap_or(0),
                active_request_id: row.get(2)?,
                unverified_request_id: row.get(3)?,
                has_accepted_request: row.get::<_, i64>(4)? != 0,
            })
        })?;
        let mut cursors = Vec::new();
        for row in rows {
            cursors.push(row?);
        }
        drop(stmt);
        tx.commit()?;
        Ok(cursors)
    }

    pub(crate) fn expire_open_interactions_tx(
        tx: &Connection,
        session_id: &str,
        request_id: &str,
        now: i64,
    ) -> Result<Vec<ChatEventRecord>, StoreError> {
        let interactions = Self::read_session_interactions(tx, session_id)?
            .into_iter()
            .filter(|item| {
                item.request_id == request_id
                    && matches!(item.state.as_str(), "pending" | "claimed" | "uncertain")
            })
            .collect::<Vec<_>>();
        let mut records = Vec::new();
        for mut interaction in interactions {
            let changed = tx.execute(
                "UPDATE chat_interactions SET state = 'expired', outcome = 'expired', updated_at = ?1
                 WHERE session_id = ?2 AND interaction_id = ?3
                   AND state IN ('pending', 'claimed', 'uncertain')",
                params![now, session_id, interaction.interaction_id],
            )?;
            if changed != 1 {
                continue;
            }
            interaction.state = "expired".to_owned();
            interaction.outcome = Some("expired".to_owned());
            let mut payload = serde_json::json!({
                "kind": "interaction_resolved",
                "interaction_kind": interaction.kind,
                "item_id": interaction.item_id,
                "state": "expired",
                "outcome": "expired",
            });
            if let Some(decision) = interaction.decision.as_deref() {
                payload["decision"] = serde_json::Value::String(decision.to_owned());
            }
            if let Some(summary) = interaction.answer_summary.as_deref() {
                payload["answer_summary"] = serde_json::Value::String(summary.to_owned());
            }
            let event = Self::append_event_tx(
                tx,
                session_id,
                request_id,
                "interaction_resolved",
                &payload.to_string(),
                now,
            )?;
            records.push(event);
        }
        Ok(records)
    }

    fn clear_session_recovery_tx(
        tx: &Connection,
        session_id: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        tx.execute(
            "UPDATE chat_session_recovery
             SET needs_verification = 0,
                 verification_reason = NULL,
                 updated_at = ?2
             WHERE session_id = ?1",
            params![session_id, now],
        )?;
        Ok(())
    }

    /// Apply Daemon-reported per-session reconnect sync status within one
    /// IMMEDIATE transaction: re-bind confirmed live `pending` interactions to
    /// the current connection generation, conservatively record
    /// `needs_verification` / `terminal(incomplete, needs_verification)` when
    /// Daemon could not confirm an open turn, or clear `chat_session_recovery`
    /// when Daemon reports `synced`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_sync_session_status(
        &self,
        environment_id: &str,
        generation: u64,
        session_id: &str,
        needs_verification: bool,
        verification_reason: Option<&str>,
        unverified_request_id: Option<&str>,
        active_interactions: &[String],
        now: i64,
    ) -> Result<Option<AppliedSyncStatus>, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner: Option<(i64, String)> = tx
            .query_row(
                "SELECT account_id, instance_id FROM chat_sessions
                 WHERE id = ?1 AND environment_id = ?2",
                params![session_id, environment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((account_id, instance_id)) = owner else {
            tx.commit()?;
            return Ok(None);
        };
        let mut rebound_pending = false;
        for interaction_id in active_interactions {
            rebound_pending |= tx.execute(
                "UPDATE chat_interactions
                 SET connection_generation = ?1, updated_at = ?2
                 WHERE session_id = ?3 AND environment_id = ?4
                   AND interaction_id = ?5 AND state = 'pending'",
                params![
                    generation as i64,
                    now,
                    session_id,
                    environment_id,
                    interaction_id
                ],
            )? > 0;
        }
        let mut events = Vec::new();
        let continuation_failure = matches!(
            verification_reason,
            Some("session_mapping_missing" | "session_binding_changed")
        );
        if needs_verification {
            tx.execute(
                "INSERT INTO chat_session_recovery
                    (session_id, needs_verification, verification_reason, continuation_unavailable_reason, updated_at)
                 VALUES (?1, 1, ?2, NULL, ?3)
                 ON CONFLICT(session_id) DO UPDATE SET
                     needs_verification = 1,
                     verification_reason = excluded.verification_reason,
                     updated_at = excluded.updated_at
                 WHERE chat_session_recovery.needs_verification = 0",
                params![session_id, verification_reason, now],
            )?;
        }
        if continuation_failure {
            tx.execute(
                "INSERT INTO chat_session_recovery
                    (session_id, needs_verification, verification_reason, continuation_unavailable_reason, updated_at)
                 VALUES (?1, 0, NULL, ?2, ?3)
                 ON CONFLICT(session_id) DO UPDATE SET
                     continuation_unavailable_reason = excluded.continuation_unavailable_reason,
                     updated_at = excluded.updated_at",
                params![session_id, verification_reason, now],
            )?;
        }
        if needs_verification || continuation_failure {
            if let Some(request_id) = unverified_request_id {
                let state: Option<String> = tx
                    .query_row(
                        "SELECT state FROM chat_requests
                         WHERE request_id = ?1 AND session_id = ?2 AND environment_id = ?3",
                        params![request_id, session_id, environment_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if state.as_deref() == Some("accepted") {
                    let terminal_exists: i64 = tx.query_row(
                        "SELECT COUNT(*) FROM chat_events
                         WHERE session_id = ?1 AND request_id = ?2 AND kind = 'terminal'",
                        params![session_id, request_id],
                        |row| row.get(0),
                    )?;
                    if terminal_exists == 0 {
                        let payload = serde_json::json!({
                            "kind": "terminal",
                            "status": "incomplete",
                            "error": "needs_verification",
                        })
                        .to_string();
                        let terminal = Self::append_event_tx(
                            &tx, session_id, request_id, "terminal", &payload, now,
                        )?;
                        events.push(terminal);
                        events.extend(Self::expire_open_interactions_tx(
                            &tx, session_id, request_id, now,
                        )?);
                    }
                }
            }
        } else {
            // A plain `synced` report carries no proof for an older recovery
            // finding. Only a snapshot result echoing that exact request may
            // clear the row. Mapping/binding reasons are cleared by adoption.
            let verified_request: Option<String> = tx
                .query_row(
                    "SELECT r.request_id FROM chat_requests r
                     JOIN chat_session_recovery rec ON rec.session_id = r.session_id
                     WHERE r.session_id = ?1 AND rec.needs_verification = 1
                       AND EXISTS (
                           SELECT 1 FROM chat_events e
                           WHERE e.session_id = r.session_id
                             AND e.request_id = r.request_id
                             AND e.kind = 'terminal'
                             AND e.daemon_seq IS NOT NULL
                             AND e.event_id IS NOT NULL
                             AND e.payload NOT LIKE '%\"error\":\"needs_verification\"%'
                       )
                     ORDER BY r.rowid DESC LIMIT 1",
                    params![session_id],
                    |row| row.get(0),
                )
                .optional()?;
            if verification_reason.is_none()
                && verified_request
                    .as_deref()
                    .is_some_and(|request_id| Some(request_id) == unverified_request_id)
            {
                Self::clear_session_recovery_tx(&tx, session_id, now)?;
            }
        }
        tx.commit()?;
        Ok(Some(AppliedSyncStatus {
            rebound_pending,
            account_id,
            instance_id,
            events,
        }))
    }

    /// Record a machine-readable reason when continuation on a session is
    /// rejected due to missing native mapping or drifted session binding.
    pub fn mark_session_continuation_unavailable(
        &self,
        session_id: &str,
        reason: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chat_sessions WHERE id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        if exists == 1 {
            Self::mark_session_continuation_unavailable_tx(&tx, session_id, reason, now)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn mark_session_continuation_unavailable_tx(
        tx: &Connection,
        session_id: &str,
        reason: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        tx.execute(
            "INSERT INTO chat_session_recovery
                (session_id, needs_verification, verification_reason, continuation_unavailable_reason, updated_at)
             VALUES (?1, 0, NULL, ?2, ?3)
             ON CONFLICT(session_id) DO UPDATE SET
                 continuation_unavailable_reason = excluded.continuation_unavailable_reason,
                 updated_at = excluded.updated_at",
            params![session_id, reason, now],
        )?;
        Ok(())
    }

    pub fn append_chat_event(
        &self,
        event: NewChatEvent,
    ) -> Result<AppendChatEventResult, StoreError> {
        self.append_chat_event_with_recovery(event, None)
    }

    /// Append a Daemon sync event with the narrowly-scoped proof that it came
    /// from snapshot verification of `verified_request_id`. This is the only
    /// path allowed to replace a conservative recovery terminal.
    pub fn append_verified_chat_event(
        &self,
        event: NewChatEvent,
        verified_request_id: &str,
    ) -> Result<AppendChatEventResult, StoreError> {
        self.append_chat_event_with_recovery(event, Some(verified_request_id))
    }

    fn append_chat_event_with_recovery(
        &self,
        event: NewChatEvent,
        verified_request_id: Option<&str>,
    ) -> Result<AppendChatEventResult, StoreError> {
        let NewChatEvent {
            session_id,
            request_id,
            daemon_seq,
            event_id,
            kind,
            payload,
            interaction,
            expire_interactions,
            now,
        } = event;
        let session_id = session_id.as_str();
        let request_id = request_id.as_str();
        let kind = kind.as_str();
        let payload = payload.as_str();
        if daemon_seq.is_some() != event_id.is_some() {
            return Err(StoreError::EnvironmentNotFound);
        }
        if let Some(seq) = daemon_seq
            && seq <= 0
        {
            return Err(StoreError::EnvironmentNotFound);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM chat_requests WHERE request_id = ?1 AND session_id = ?2",
                params![request_id, session_id],
                |row| row.get(0),
            )
            .optional()?;
        match state.as_deref() {
            Some("failed") | None => return Err(StoreError::EnvironmentNotFound),
            Some(_) => {}
        }
        // Check idempotent deduplication BEFORE terminal monotonicity checks so
        // replaying an already-persisted event (including a terminal or earlier
        // permission) settles as Duplicate and can be ACKed without writing or
        // broadcasting again.
        if let (Some(dseq), Some(eid)) = (daemon_seq, event_id.as_deref()) {
            let existing_by_seq: Option<(String, Option<String>, String, String)> = tx
                .query_row(
                    "SELECT request_id, event_id, kind, payload FROM chat_events
                     WHERE session_id = ?1 AND daemon_seq = ?2",
                    params![session_id, dseq],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            if let Some((existing_req, existing_eid, existing_kind, existing_payload)) =
                existing_by_seq
            {
                if existing_req != request_id
                    || existing_eid.as_deref() != Some(eid)
                    || existing_kind != kind
                    || existing_payload != payload
                {
                    return Err(StoreError::EnvironmentNotFound);
                }
                let max_daemon_seq = Self::max_daemon_seq_tx(&tx, session_id)?;
                tx.commit()?;
                return Ok(AppendChatEventResult::Duplicate { max_daemon_seq });
            }
            let existing_by_id: Option<(String, Option<i64>, String, String)> = tx
                .query_row(
                    "SELECT request_id, daemon_seq, kind, payload FROM chat_events
                     WHERE session_id = ?1 AND event_id = ?2",
                    params![session_id, eid],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            if let Some((existing_req, existing_seq, existing_kind, existing_payload)) =
                existing_by_id
            {
                if existing_req != request_id
                    || existing_seq != Some(dseq)
                    || existing_kind != kind
                    || existing_payload != payload
                {
                    return Err(StoreError::EnvironmentNotFound);
                }
                let max_daemon_seq = Self::max_daemon_seq_tx(&tx, session_id)?;
                tx.commit()?;
                return Ok(AppendChatEventResult::Duplicate { max_daemon_seq });
            }
        }
        let mut replaced_conservative_terminal = false;
        if kind == "terminal" {
            let terminal_exists: i64 = tx.query_row(
                "SELECT COUNT(*) FROM chat_events
                 WHERE session_id = ?1 AND request_id = ?2 AND kind = 'terminal'",
                params![session_id, request_id],
                |row| row.get(0),
            )?;
            if terminal_exists > 0 {
                let can_replace = verified_request_id == Some(request_id)
                    && tx.query_row(
                        "SELECT COUNT(*) FROM chat_session_recovery rec
                         JOIN chat_events e ON e.session_id = rec.session_id
                         WHERE rec.session_id = ?1 AND rec.needs_verification = 1
                           AND e.request_id = ?2 AND e.kind = 'terminal'
                           AND e.payload LIKE '%\"error\":\"needs_verification\"%'",
                        params![session_id, request_id],
                        |row| row.get::<_, i64>(0),
                    )? > 0;
                if !can_replace {
                    return Err(StoreError::EnvironmentNotFound);
                }
                tx.execute(
                    "DELETE FROM chat_events
                     WHERE session_id = ?1 AND request_id = ?2 AND kind = 'terminal'
                       AND payload LIKE '%\"error\":\"needs_verification\"%'",
                    params![session_id, request_id],
                )?;
                replaced_conservative_terminal = true;
            }
        }
        if let Some(interaction) = interaction {
            if interaction.session_id != session_id || interaction.request_id != request_id {
                return Err(StoreError::EnvironmentNotFound);
            }
            let terminal_exists: i64 = tx.query_row(
                "SELECT COUNT(*) FROM chat_events
                 WHERE session_id = ?1 AND request_id = ?2 AND kind = 'terminal'",
                params![session_id, request_id],
                |row| row.get(0),
            )?;
            if terminal_exists > 0 {
                return Err(StoreError::EnvironmentNotFound);
            }
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO chat_interactions
                    (session_id, interaction_id, request_id, environment_id,
                     connection_generation, kind, item_id, state, spec_json,
                     decision, answer_summary, outcome, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, NULL, NULL, NULL, ?9, ?9)",
                params![
                    interaction.session_id,
                    interaction.interaction_id,
                    interaction.request_id,
                    interaction.environment_id,
                    interaction.connection_generation as i64,
                    interaction.kind,
                    interaction.item_id,
                    interaction.spec_json,
                    now,
                ],
            )?;
            if inserted == 0 {
                let existing = tx.query_row(
                    "SELECT request_id, kind, item_id FROM chat_interactions
                     WHERE session_id = ?1 AND interaction_id = ?2",
                    params![session_id, interaction.interaction_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )?;
                if existing
                    != (
                        interaction.request_id,
                        interaction.kind,
                        interaction.item_id,
                    )
                {
                    return Err(StoreError::EnvironmentNotFound);
                }
            }
        }
        let primary = Self::append_event_with_identity_tx(
            &tx,
            session_id,
            request_id,
            daemon_seq,
            event_id.as_deref(),
            kind,
            payload,
            now,
        )?;
        if replaced_conservative_terminal {
            Self::clear_session_recovery_tx(&tx, session_id, now)?;
        }
        // A persisted Daemon execution event proves the request was accepted.
        tx.execute(
            "UPDATE chat_requests SET state = 'accepted', error = NULL, updated_at = ?1
             WHERE request_id = ?2 AND session_id = ?3
               AND state IN ('submitting', 'uncertain')",
            params![now, request_id, session_id],
        )?;
        let mut records = vec![primary];
        if expire_interactions {
            records.extend(Self::expire_open_interactions_tx(
                &tx, session_id, request_id, now,
            )?);
        }
        let max_daemon_seq = Self::max_daemon_seq_tx(&tx, session_id)?;
        tx.commit()?;
        Ok(AppendChatEventResult::Inserted {
            records,
            max_daemon_seq,
        })
    }
}

#[cfg(test)]
pub(crate) mod test_control_sync {
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use crate::db::Store;

    /// Bounded timeout constants (EVERY wait on both worker and test threads is strictly bounded).
    pub(crate) const HOOK_ENTER_TIMEOUT: Duration = Duration::from_secs(2);
    pub(crate) const HOOK_RELEASE_TIMEOUT: Duration = Duration::from_secs(2);
    pub(crate) const WORKER_RECLAIM_TIMEOUT: Duration = Duration::from_secs(2);
    /// Short timeout used by failure-path unit test `hook_timeout_does_not_leak_worker`.
    pub(crate) const TEST_SHORT_HOOK_TIMEOUT: Duration = Duration::from_millis(50);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum HookWaitOutcome {
        Released,
        Cancelled,
        TimedOut,
    }

    #[derive(Debug)]
    struct GateState {
        released: bool,
        cancelled: bool,
        active_entries: usize,
        last_outcome: Option<HookWaitOutcome>,
        enter_count: usize,
    }

    pub(crate) struct ControlHookGate {
        state: Mutex<GateState>,
        cv: Condvar,
    }

    impl ControlHookGate {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(GateState {
                    released: false,
                    cancelled: false,
                    active_entries: 0,
                    last_outcome: None,
                    enter_count: 0,
                }),
                cv: Condvar::new(),
            })
        }

        /// Executed inside the Store's `control_authorization_hook` closure on the worker thread.
        /// Guaranteed to return within `release_timeout` OR immediately on `release()`/`cancel()`.
        pub(crate) fn on_hook_enter(&self, release_timeout: Duration) -> HookWaitOutcome {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.enter_count += 1;
            guard.active_entries += 1;
            self.cv.notify_all();

            let deadline = Instant::now() + release_timeout;
            let outcome = loop {
                if guard.cancelled {
                    break HookWaitOutcome::Cancelled;
                }
                if guard.released {
                    break HookWaitOutcome::Released;
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break HookWaitOutcome::TimedOut;
                };
                guard = self
                    .cv
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            };
            guard.active_entries -= 1;
            guard.last_outcome = Some(outcome);
            self.cv.notify_all();
            outcome
        }

        /// Bounded wait on the test thread until the worker enters the hook closure.
        pub(crate) fn wait_entered(&self, timeout: Duration) -> Result<(), &'static str> {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + timeout;
            while guard.enter_count == 0 && !guard.cancelled {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err("control hook enter timeout");
                };
                let (next_guard, wait_res) = self
                    .cv
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
                if wait_res.timed_out() && guard.enter_count == 0 && !guard.cancelled {
                    return Err("control hook enter timeout");
                }
            }
            if guard.enter_count > 0 {
                Ok(())
            } else {
                Err("control hook cancelled before entry")
            }
        }

        /// Normal path: release the paused worker.
        pub(crate) fn release(&self) {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.released = true;
            self.cv.notify_all();
        }

        /// Abort/cleanup path: wake any paused worker immediately and prevent late entries from blocking.
        pub(crate) fn cancel(&self) {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.cancelled = true;
            self.cv.notify_all();
        }

        /// Bounded wait until all active entries have exited.
        pub(crate) fn wait_hook_exited(&self, timeout: Duration) -> bool {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + timeout;
            while guard.active_entries > 0 {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let (next_guard, wait_res) = self
                    .cv
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
                if wait_res.timed_out() && guard.active_entries > 0 {
                    return false;
                }
            }
            true
        }

        pub(crate) fn last_outcome(&self) -> Option<HookWaitOutcome> {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_outcome
        }

        pub(crate) fn enter_count(&self) -> usize {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .enter_count
        }
    }

    #[derive(Clone)]
    pub(crate) struct WorkerExitSignal(Arc<(Mutex<bool>, Condvar)>);

    pub(crate) struct WorkerExitMark(Arc<(Mutex<bool>, Condvar)>);

    impl WorkerExitSignal {
        pub(crate) fn pair() -> (Self, WorkerExitMark) {
            let inner = Arc::new((Mutex::new(false), Condvar::new()));
            (Self(Arc::clone(&inner)), WorkerExitMark(inner))
        }

        pub(crate) fn is_done(&self) -> bool {
            *self.0.0.lock().unwrap_or_else(|e| e.into_inner())
        }

        pub(crate) fn wait_done(&self, timeout: Duration) -> bool {
            let (lock, cv) = &*self.0;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + timeout;
            while !*done {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let (next_done, wait_res) = cv
                    .wait_timeout(done, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                done = next_done;
                if wait_res.timed_out() && !*done {
                    return false;
                }
            }
            true
        }
    }

    impl Drop for WorkerExitMark {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            *done = true;
            cv.notify_all();
        }
    }

    pub(crate) struct ControlHookResetGuard<'a> {
        store: &'a Store,
        gate: Arc<ControlHookGate>,
        additional_gates: Vec<Arc<ControlHookGate>>,
        workers: Vec<WorkerExitSignal>,
        reclaim_timeout: Duration,
        cleaned: bool,
    }

    impl<'a> ControlHookResetGuard<'a> {
        pub(crate) fn install(store: &'a Store, release_timeout: Duration) -> Self {
            let gate = ControlHookGate::new();
            let hook_gate = Arc::clone(&gate);
            store.set_control_authorization_hook(Some(Arc::new(move || {
                let _ = hook_gate.on_hook_enter(release_timeout);
            })));
            Self {
                store,
                gate,
                additional_gates: Vec::new(),
                workers: Vec::new(),
                reclaim_timeout: WORKER_RECLAIM_TIMEOUT,
                cleaned: false,
            }
        }

        pub(crate) fn gate(&self) -> Arc<ControlHookGate> {
            Arc::clone(&self.gate)
        }

        /// Track a gate used by another worker for cancellation and exit waiting.
        pub(crate) fn register_gate(&mut self, gate: Arc<ControlHookGate>) {
            self.additional_gates.push(gate);
        }

        pub(crate) fn attach_worker(&mut self) -> (WorkerExitSignal, WorkerExitMark) {
            let (signal, mark) = WorkerExitSignal::pair();
            self.workers.push(signal.clone());
            (signal, mark)
        }

        pub(crate) fn wait_entered(&self, timeout: Duration) -> Result<(), &'static str> {
            self.gate.wait_entered(timeout)
        }

        pub(crate) async fn wait_entered_async(
            &self,
            timeout: Duration,
        ) -> Result<(), &'static str> {
            let gate = Arc::clone(&self.gate);
            tokio::task::spawn_blocking(move || gate.wait_entered(timeout))
                .await
                .map_err(|_| "wait_entered blocking task panicked")?
        }

        pub(crate) fn release(&self) {
            self.gate.release();
        }

        pub(crate) fn finish(mut self) -> (bool, bool) {
            self.cleanup_in_order()
        }

        fn cleanup_in_order(&mut self) -> (bool, bool) {
            if self.cleaned {
                return (true, true);
            }
            self.cleaned = true;
            let gates = std::iter::once(&self.gate).chain(&self.additional_gates);
            for gate in gates.clone() {
                gate.cancel();
            }
            // Each gate and worker gets its own bounded wait, even after a timeout.
            let mut hooks_exited = true;
            for gate in gates {
                hooks_exited &= gate.wait_hook_exited(self.reclaim_timeout);
            }
            let mut workers_reclaimed = true;
            for worker in self.workers.drain(..) {
                workers_reclaimed &= worker.wait_done(self.reclaim_timeout);
            }
            self.store.set_control_authorization_hook(None);
            (hooks_exited, workers_reclaimed)
        }
    }

    impl Drop for ControlHookResetGuard<'_> {
        fn drop(&mut self) {
            let _ = self.cleanup_in_order();
        }
    }

    mod tests {
        use super::*;
        use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
        use std::thread;

        fn open_store() -> (tempfile::TempDir, Arc<Store>) {
            let dir = tempfile::tempdir().unwrap();
            let (store, _) = Store::open_for_init(&dir.path().join("db.sqlite")).unwrap();
            (dir, Arc::new(store))
        }

        fn poison<T>(lock: &Mutex<T>) {
            assert!(
                catch_unwind(AssertUnwindSafe(|| {
                    let _guard = lock.lock().unwrap();
                    panic!("simulated mutex poisoning");
                }))
                .is_err()
            );
            assert!(lock.is_poisoned());
        }

        #[test]
        fn hook_guard_finishes_when_worker_panics_and_locks_are_poisoned() {
            let (_dir, store) = open_store();
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = ControlHookGate::new();
            guard.register_gate(Arc::clone(&gate));
            let (normal_signal, normal_mark) = guard.attach_worker();
            let (panic_signal, panic_mark) = guard.attach_worker();
            poison(&store.control_authorization_hook);
            poison(&gate.state);
            let (exit_lock, _) = &*panic_signal.0;
            poison(exit_lock);

            let worker_store = Arc::clone(&store);
            let normal_worker = thread::spawn(move || {
                let _mark = normal_mark;
                worker_store.run_control_authorization_hook();
            });
            let worker_gate = Arc::clone(&gate);
            let panic_worker = thread::spawn(move || {
                let _mark = panic_mark;
                panic_any(worker_gate.on_hook_enter(HOOK_RELEASE_TIMEOUT));
            });
            guard.wait_entered(HOOK_ENTER_TIMEOUT).unwrap();
            gate.wait_entered(HOOK_ENTER_TIMEOUT).unwrap();

            assert_eq!(guard.finish(), (true, true));
            assert!(normal_signal.is_done());
            assert!(panic_signal.is_done());
            normal_worker.join().unwrap();
            let panic = panic_worker.join().unwrap_err();
            assert_eq!(panic.downcast_ref(), Some(&HookWaitOutcome::Cancelled));
            assert!(
                store
                    .control_authorization_hook
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none()
            );
        }

        #[test]
        fn hook_guard_drop_cancels_multiple_gates_and_reclaims_workers() {
            let (_dir, store) = open_store();
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let primary = guard.gate();
            let secondary = ControlHookGate::new();
            let late = ControlHookGate::new();
            guard.register_gate(Arc::clone(&secondary));
            guard.register_gate(Arc::clone(&late));
            let (primary_signal, primary_mark) = guard.attach_worker();
            let (secondary_signal, secondary_mark) = guard.attach_worker();

            let worker_store = Arc::clone(&store);
            let primary_worker = thread::spawn(move || {
                let _mark = primary_mark;
                worker_store.run_control_authorization_hook();
            });
            let worker_gate = Arc::clone(&secondary);
            let secondary_worker = thread::spawn(move || {
                let _mark = secondary_mark;
                worker_gate.on_hook_enter(HOOK_RELEASE_TIMEOUT)
            });
            guard.wait_entered(HOOK_ENTER_TIMEOUT).unwrap();
            secondary.wait_entered(HOOK_ENTER_TIMEOUT).unwrap();
            assert!(!primary_signal.is_done());
            assert!(!secondary_signal.is_done());

            let panic = catch_unwind(AssertUnwindSafe(move || {
                let _guard = guard;
                panic!("simulated test failure with multiple workers");
            }))
            .unwrap_err();
            assert_eq!(
                panic.downcast_ref::<&str>(),
                Some(&"simulated test failure with multiple workers")
            );
            assert!(primary_signal.is_done());
            assert!(secondary_signal.is_done());
            primary_worker.join().unwrap();
            assert_eq!(secondary_worker.join().unwrap(), HookWaitOutcome::Cancelled);
            assert_eq!(primary.last_outcome(), Some(HookWaitOutcome::Cancelled));
            assert_eq!(
                late.on_hook_enter(Duration::ZERO),
                HookWaitOutcome::Cancelled
            );

            store.run_control_authorization_hook();
            assert_eq!(primary.enter_count(), 1);
        }

        #[test]
        fn hook_guard_gives_each_stalled_worker_a_bounded_wait() {
            let (_dir, store) = open_store();
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            guard.reclaim_timeout = TEST_SHORT_HOOK_TIMEOUT;

            let (first, _first_mark) = guard.attach_worker();
            let (second, _second_mark) = guard.attach_worker();
            let (finished, finished_mark) = guard.attach_worker();
            drop(finished_mark);

            let started = Instant::now();
            assert_eq!(guard.finish(), (true, false));
            let elapsed = started.elapsed();
            assert!(elapsed >= 2 * TEST_SHORT_HOOK_TIMEOUT, "took {elapsed:?}");
            assert!(elapsed < WORKER_RECLAIM_TIMEOUT, "took {elapsed:?}");
            assert!(!first.is_done());
            assert!(!second.is_done());
            assert!(finished.is_done());
            assert!(store.control_authorization_hook.lock().unwrap().is_none());
        }
    }
}

#[cfg(test)]
mod control_sync_tests {
    use super::{Store, test_control_sync::*};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn seeded_plain_stop_store() -> (tempfile::TempDir, Arc<Store>) {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open_for_init(&dir.path().join("db.sqlite")).unwrap();
        store.create_initial_account("alice", "hash", 1).unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO environments (id, name, created_at) VALUES ('env_sync_1', 'sync', 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO chat_sessions (
                    id, account_id, environment_id, instance_id, directory,
                    canonical_directory, provider_id, model_id, variant, created_at, updated_at
                 ) VALUES (
                    'ses_sync_plain_0123456789ab', 1, 'env_sync_1', 'opencode-work',
                    '/work', '/work', 'anthropic', 'claude-sonnet', '', 1, 1
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO chat_requests (
                    request_id, session_id, account_id, environment_id, instance_id,
                    directory, canonical_directory, provider_id, model_id, variant,
                    text, references_json, state, attempt_id, created_at, updated_at
                 ) VALUES (
                    'req_sync_plain_0123456789ab', 'ses_sync_plain_0123456789ab', 1,
                    'env_sync_1', 'opencode-work', '/work', '/work',
                    'anthropic', 'claude-sonnet', '', 'hi', '[]', 'accepted',
                    'att_sync_plain_0123456789ab', 1, 1
                 )",
                [],
            )
            .unwrap();
        }
        (dir, Arc::new(store))
    }

    #[test]
    fn hook_exit_wait_tracks_all_workers_sharing_a_gate() {
        let gate = ControlHookGate::new();
        let worker_gate = Arc::clone(&gate);
        let (signal, mark) = WorkerExitSignal::pair();
        let worker = thread::spawn(move || {
            let _mark = mark;
            worker_gate.on_hook_enter(HOOK_RELEASE_TIMEOUT)
        });

        gate.wait_entered(HOOK_ENTER_TIMEOUT).unwrap();
        assert_eq!(
            gate.on_hook_enter(Duration::ZERO),
            HookWaitOutcome::TimedOut
        );
        let all_exited_before_release = gate.wait_hook_exited(Duration::ZERO);
        gate.release();
        assert!(signal.wait_done(WORKER_RECLAIM_TIMEOUT));
        assert_eq!(worker.join().unwrap(), HookWaitOutcome::Released);
        assert!(!all_exited_before_release);
        assert!(gate.wait_hook_exited(Duration::ZERO));
        assert_eq!(gate.enter_count(), 2);
    }

    #[test]
    fn hook_timeout_does_not_leak_worker() {
        let (_dir, store) = seeded_plain_stop_store();
        // Keep the real stop transaction but isolate the worker deadline from disk
        // flush latency on this test's private connection.
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("PRAGMA synchronous = OFF;")
            .unwrap();
        let mut guard = ControlHookResetGuard::install(&store, TEST_SHORT_HOOK_TIMEOUT);
        let gate = guard.gate();
        let (sig, mark) = guard.attach_worker();
        let worker_store = Arc::clone(&store);
        let started = Instant::now();
        let join = thread::spawn(move || {
            let _mark = mark;
            worker_store
                .begin_chat_stop_with_controller(
                    "ses_sync_plain_0123456789ab",
                    "req_sync_plain_0123456789ab",
                    1,
                    None,
                    10,
                    None,
                )
                .unwrap()
        });
        assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
        // Deliberately DO NOT call `guard.release()` or `cancel()`.
        assert!(
            sig.wait_done(WORKER_RECLAIM_TIMEOUT),
            "worker must exit automatically after short hook timeout"
        );
        let elapsed = started.elapsed();
        assert!(matches!(
            join.join().unwrap(),
            super::BeginChatStopResult::Created(_)
        ));
        assert!(elapsed >= TEST_SHORT_HOOK_TIMEOUT);
        assert!(
            elapsed < Duration::from_secs(1),
            "expected short timeout exit <1s, took {elapsed:?}"
        );
        assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::TimedOut));
        assert_eq!(gate.enter_count(), 1);
        assert!(sig.is_done());

        drop(guard);
        // Subsequent control write must NOT enter the cleared hook.
        let followup = store
            .begin_chat_stop_with_controller(
                "ses_sync_plain_0123456789ab",
                "req_sync_plain_0123456789ab",
                1,
                None,
                11,
                None,
            )
            .unwrap();
        assert!(matches!(
            followup,
            super::BeginChatStopResult::AlreadyPending
        ));
        assert_eq!(gate.enter_count(), 1);
    }

    #[test]
    fn hook_guard_drop_cancels_and_reclaims_worker_on_panic() {
        let (_dir, store) = seeded_plain_stop_store();
        let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
        let gate = guard.gate();
        let (sig, mark) = guard.attach_worker();
        let worker_store = Arc::clone(&store);
        let worker = thread::spawn(move || {
            let _mark = mark;
            worker_store
                .begin_chat_stop_with_controller(
                    "ses_sync_plain_0123456789ab",
                    "req_sync_plain_0123456789ab",
                    1,
                    None,
                    20,
                    None,
                )
                .unwrap()
        });
        guard.wait_entered(HOOK_ENTER_TIMEOUT).unwrap();
        assert!(!sig.is_done());

        // Time panic and cleanup only. Worker startup has its own bounded wait above.
        let started = Instant::now();
        let panic_result = catch_unwind(AssertUnwindSafe(move || {
            let _guard = guard;
            panic!("simulated test failure");
        }));
        let elapsed = started.elapsed();
        let reclaimed = sig.is_done();

        assert_eq!(
            panic_result.unwrap_err().downcast_ref::<&str>(),
            Some(&"simulated test failure")
        );
        assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Cancelled));
        assert!(reclaimed, "Drop must reclaim worker before returning");
        assert!(
            elapsed < Duration::from_millis(500),
            "Drop must cancel immediately (<500ms) instead of waiting 2s, took {elapsed:?}"
        );
        assert!(matches!(
            worker.join().unwrap(),
            super::BeginChatStopResult::Created(_)
        ));

        // Subsequent control write must run immediately without touching cleared hook.
        let followup = store
            .begin_chat_stop_with_controller(
                "ses_sync_plain_0123456789ab",
                "req_sync_plain_0123456789ab",
                1,
                None,
                21,
                None,
            )
            .unwrap();
        assert!(matches!(
            followup,
            super::BeginChatStopResult::AlreadyPending
        ));
        assert_eq!(gate.enter_count(), 1);
    }
}

#[cfg(test)]
mod chat_state_tests {
    use super::*;

    fn bot_fixture() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let (store, _) = Store::open_for_init(&path).unwrap();
        store.create_initial_account("alice", "hash", 1).unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO accounts (username, password_hash, created_at) VALUES ('bob', 'hash', 1)",
                [],
            )
            .unwrap();
            conn.execute_batch(
                "INSERT INTO environments (id, name, created_at) VALUES
                    ('env', 'alice-env', 1), ('env_b', 'bob-env', 1);
                 INSERT INTO environment_identities
                    (environment_id, device_name, system_account, status,
                     credential_hash, credential_issued_at, created_at)
                 VALUES
                    ('env', 'alice-device', 'alice-os', 'active', X'01', 1, 1),
                    ('env_b', 'bob-device', 'bob-os', 'active', X'02', 1, 1);
                 INSERT INTO pairing_invitations
                    (id, token_hash, created_by_account_id, created_at, expires_at,
                     status, environment_id, consumed_at, system_account)
                 VALUES
                    ('pair-a', X'11', 1, 1, 100, 'consumed', 'env', 1, 'alice-os'),
                    ('pair-b', X'12', 2, 1, 100, 'consumed', 'env_b', 1, 'bob-os');",
            )
            .unwrap();
        }
        (dir, store)
    }

    fn new_bot<'a>(id: &'a str, account_id: i64, name: &'a str) -> NewBot<'a> {
        NewBot {
            id,
            account_id,
            name,
            environment_id: if account_id == 1 { "env" } else { "env_b" },
            instance_id: "opencode-work",
            directory: "/work",
            canonical_directory: "/work",
            connection_generation: 1,
            provider_id: "openai",
            model_id: "gpt",
            variant: "default",
            prompt: "",
            authorization: None,
            now: 1,
        }
    }

    #[test]
    fn daily_reminder_uses_server_midnight_and_only_changes_with_its_own_revision() {
        let (dir, store) = bot_fixture();
        let bot = store.create_bot(new_bot("bot_a", 1, "ops")).unwrap();
        assert!(bot.reminder.is_none());
        store.create_bot(new_bot("bot_b", 1, "other")).unwrap();
        let write = |version, minute, enabled, now| {
            store.set_bot_reminder(1, "bot_a", version, minute, enabled, || now)
        };
        let saved = write(1, 0, true, 86_399).unwrap();
        let plan = saved.reminder.unwrap();
        assert_eq!(
            (saved.version, plan.revision, plan.effective_at),
            (2, 2, 86_399)
        );
        assert_eq!(plan.due_at(86_399), None);
        assert_eq!(plan.due_at(86_400), Some(86_400));
        assert_eq!(plan.due_at(900_000), Some(864_000));
        assert_eq!(plan.next_at(86_399), Some(86_400));
        assert_eq!(plan.next_at(86_400), Some(172_800));
        assert_eq!(plan.next_at(900_000), Some(950_400));
        let reopened = Store::open_initialized(&dir.path().join("db.sqlite")).unwrap();
        let items = reopened.list_bots_for_account(1).unwrap();
        assert_eq!(items[0].reminder, Some(plan));
        assert!(items[1].reminder.is_none());
        assert_eq!(write(2, 0, true, 90_000).unwrap().reminder, Some(plan));
        let paused = write(2, 0, false, 90_001).unwrap();
        assert_eq!(paused.reminder.unwrap().next_at(90_001), None);
        assert_eq!(paused.reminder.unwrap().due_at(172_800), None);
        let resumed = write(3, 1439, true, 172_799).unwrap().reminder.unwrap();
        assert_eq!((resumed.revision, resumed.effective_at), (4, 172_799));
        assert_eq!(resumed.next_at(172_799), Some(259_140));
        assert_eq!(resumed.due_at(259_139), None);
        assert_eq!(resumed.due_at(259_140), Some(259_140));
        let changed = write(4, 0, true, 259_200).unwrap().reminder.unwrap();
        assert_eq!(changed.due_at(259_201), None);
        assert_eq!(changed.due_at(345_599), None);
        assert_eq!(changed.due_at(345_600), Some(345_600));
    }

    #[test]
    fn bot_owner_isolation_and_name_uniqueness() {
        let (_dir, store) = bot_fixture();
        let first = store.create_bot(new_bot("bot_a", 1, "ops")).unwrap();
        assert_eq!(store.list_bots_for_account(1).unwrap().len(), 1);
        assert_eq!(
            store
                .find_bot_for_account(&first.id, 1)
                .unwrap()
                .unwrap()
                .name,
            "ops"
        );
        assert!(store.find_bot_for_account(&first.id, 2).unwrap().is_none());
        assert!(store.list_bots_for_account(2).unwrap().is_empty());
        assert!(matches!(
            store.create_bot(new_bot("bot_b", 1, "ops")),
            Err(StoreError::BotNameTaken)
        ));
        let bob = store.create_bot(new_bot("bot_bob", 2, "ops")).unwrap();
        assert_eq!(store.list_bots_for_account(1).unwrap().len(), 1);
        assert_eq!(store.list_bots_for_account(2).unwrap().len(), 1);
        assert!(store.find_bot_for_account(&bob.id, 1).unwrap().is_none());
        assert_eq!(
            store
                .find_bot_for_account(&bob.id, 2)
                .unwrap()
                .unwrap()
                .name,
            "ops"
        );
    }

    #[test]
    fn bot_create_rechecks_bearer_revocation_and_owner_capability_in_write_transaction() {
        let (_dir, store) = bot_fixture();
        let scopes = std::collections::BTreeSet::from([crate::token::Capability::Bot]);
        let hash = [7u8; 32];
        store
            .create_external_token(NewExternalToken {
                id: "tok_bot",
                token_hash: &hash,
                account_id: 1,
                name: "bot token",
                selection: &crate::token::ScopeSelection::Explicit(scopes.clone()),
                caller_token_id: None,
                now: 1,
            })
            .unwrap();
        store.revoke_external_token("tok_bot", 1, 2).unwrap();
        let revoked = store.create_bot(NewBot {
            authorization: Some(BearerControlAuth {
                token_id: "tok_bot",
                capabilities: vec![crate::token::Capability::Bot],
            }),
            ..new_bot("bot_revoked", 1, "revoked")
        });
        assert!(matches!(revoked, Err(StoreError::TokenNotFound)));

        let hash = [8u8; 32];
        store
            .create_external_token(NewExternalToken {
                id: "tok_reduced",
                token_hash: &hash,
                account_id: 1,
                name: "reduced token",
                selection: &crate::token::ScopeSelection::Explicit(scopes),
                caller_token_id: None,
                now: 1,
            })
            .unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute("UPDATE accounts SET capabilities = '[]' WHERE id = 1", [])
                .unwrap();
        }
        let reduced = store.create_bot(NewBot {
            authorization: Some(BearerControlAuth {
                token_id: "tok_reduced",
                capabilities: vec![crate::token::Capability::Bot],
            }),
            ..new_bot("bot_reduced", 1, "reduced")
        });
        assert!(matches!(reduced, Err(StoreError::TokenScopeExceeded)));
        assert!(store.list_bots_for_account(1).unwrap().is_empty());
    }

    #[test]
    fn bot_session_association_snapshot_and_owner_list_are_persisted_atomically() {
        let (_dir, store) = bot_fixture();
        let bot = store.create_bot(new_bot("bot_a", 1, "ops")).unwrap();
        let session = ChatSessionRecord {
            id: "ses_bot_a".into(),
            account_id: 1,
            environment_id: "env".into(),
            instance_id: bot.instance_id.clone(),
            directory: bot.directory.clone(),
            canonical_directory: bot.canonical_directory.clone(),
            provider_id: bot.provider_id.clone(),
            model_id: bot.model_id.clone(),
            variant: bot.variant.clone(),
            created_at: 2,
            updated_at: 2,
            device_name: "alice-device".into(),
            system_account: "alice-os".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: Some(bot.id.clone()),
            bot_snapshot: Some(
                serde_json::json!({
                    "bot_id": bot.id,
                    "version": 1,
                    "environment_id": bot.environment_id,
                    "instance_id": bot.instance_id,
                    "directory": bot.directory,
                    "canonical_directory": bot.canonical_directory,
                    "connection_generation": bot.connection_generation,
                    "provider_id": bot.provider_id,
                    "model_id": bot.model_id,
                    "variant": bot.variant,
                    "prompt": bot.prompt
                })
                .to_string(),
            ),
        };
        let request = ChatRequestRecord {
            request_id: "req_bot_a_00000001".into(),
            session_id: session.id.clone(),
            account_id: 1,
            environment_id: session.environment_id.clone(),
            instance_id: session.instance_id.clone(),
            directory: session.directory.clone(),
            canonical_directory: session.canonical_directory.clone(),
            provider_id: session.provider_id.clone(),
            model_id: session.model_id.clone(),
            variant: session.variant.clone(),
            text: "hello".into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_bot_a".into(),
            created_at: 2,
            updated_at: 2,

            references_json: "[]".to_owned(),
        };
        store
            .start_chat_request(&session, &request, true, None, None)
            .unwrap();
        let listed = store.list_bot_sessions_for_account(&bot.id, 1).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].bot_id.as_deref(), Some(bot.id.as_str()));
        assert_eq!(
            listed[0].bot_snapshot.as_deref(),
            session.bot_snapshot.as_deref()
        );
        assert!(
            store
                .list_bot_sessions_for_account(&bot.id, 2)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn v6_database_missing_bots_table_is_rejected_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let (store, _) = Store::open_for_init(&path).unwrap();
        store.create_initial_account("alice", "hash", 1).unwrap();
        drop(store);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("DROP TABLE bots;").unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            Store::open_initialized(&path),
            Err(StoreError::InvalidSchema)
        ));
        assert!(matches!(
            Store::open_for_init(&path),
            Err(StoreError::InvalidSchema)
        ));
        assert_eq!(before, std::fs::read(&path).unwrap());
    }

    #[test]
    fn v6_database_rejects_invalid_bot_indexes_without_mutation() {
        for replacement in [
            "DROP INDEX idx_bots_account_name;",
            "DROP INDEX idx_bots_account_name; CREATE INDEX idx_bots_account_name ON bots(account_id, name);",
            "DROP INDEX idx_bots_account_name; CREATE UNIQUE INDEX idx_bots_account_name ON bots(account_id, name) WHERE name <> '';",
            "DROP INDEX idx_bots_account;",
            "DROP INDEX idx_bots_account; CREATE UNIQUE INDEX idx_bots_account ON bots(account_id, created_at);",
            "DROP INDEX idx_bots_account; CREATE INDEX idx_bots_account ON bots(account_id, created_at) WHERE account_id > 0;",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db.sqlite");
            let (store, _) = Store::open_for_init(&path).unwrap();
            store.create_initial_account("alice", "hash", 1).unwrap();
            drop(store);
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(replacement).unwrap();
            drop(conn);
            let before = std::fs::read(&path).unwrap();
            assert!(matches!(
                Store::open_initialized(&path),
                Err(StoreError::InvalidSchema)
            ));
            assert!(matches!(
                Store::open_for_init(&path),
                Err(StoreError::InvalidSchema)
            ));
            assert_eq!(before, std::fs::read(&path).unwrap());
        }
    }

    #[test]
    fn v6_database_missing_bot_session_index_is_rejected_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let (store, _) = Store::open_for_init(&path).unwrap();
        store.create_initial_account("alice", "hash", 1).unwrap();
        drop(store);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("DROP INDEX idx_chat_sessions_bot;")
            .unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            Store::open_initialized(&path),
            Err(StoreError::InvalidSchema)
        ));
        assert_eq!(before, std::fs::read(&path).unwrap());
    }

    #[test]
    fn v6_database_missing_bot_session_snapshot_column_is_rejected_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let (store, _) = Store::open_for_init(&path).unwrap();
        store.create_initial_account("alice", "hash", 1).unwrap();
        drop(store);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema
             SET sql = replace(sql, '    bot_snapshot TEXT,\n', '')
             WHERE name = 'chat_sessions';
             PRAGMA writable_schema = OFF;",
        )
        .unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            Store::open_initialized(&path),
            Err(StoreError::InvalidSchema)
        ));
        assert_eq!(before, std::fs::read(&path).unwrap());
    }

    #[test]
    fn v6_database_missing_bot_session_id_column_is_rejected_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let (store, _) = Store::open_for_init(&path).unwrap();
        store.create_initial_account("alice", "hash", 1).unwrap();
        drop(store);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema
             SET sql = replace(sql, '    bot_id TEXT REFERENCES bots(id) ON DELETE SET NULL,\n', '')
             WHERE name = 'chat_sessions';
             DELETE FROM sqlite_schema WHERE name = 'idx_chat_sessions_bot';
             PRAGMA writable_schema = OFF;",
        )
        .unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            Store::open_initialized(&path),
            Err(StoreError::InvalidSchema)
        ));
        assert_eq!(before, std::fs::read(&path).unwrap());
    }

    fn store_with_outdated_session() -> (tempfile::TempDir, Store, crate::db::ChatRequestRecord) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let (store, _) = Store::open_for_init(&path).unwrap();
        store.create_initial_account("alice", "hash", 1).unwrap();
        let now = 10;
        let session = ChatSessionRecord {
            id: "clw_ses_test".into(),
            account_id: 1,
            environment_id: "env_test".into(),
            instance_id: "opencode-work".into(),
            directory: "/tmp/work".into(),
            canonical_directory: "/tmp/work".into(),
            provider_id: "litellm".into(),
            model_id: "glm--glm-5.4".into(),
            variant: "default".into(),
            created_at: now,
            updated_at: now,
            device_name: "laptop".into(),
            system_account: "alice".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        let request = ChatRequestRecord {
            request_id: "req_transition_0000001".into(),
            session_id: session.id.clone(),
            account_id: 1,
            environment_id: session.environment_id.clone(),
            instance_id: session.instance_id.clone(),
            directory: session.directory.clone(),
            canonical_directory: session.canonical_directory.clone(),
            provider_id: session.provider_id.clone(),
            model_id: session.model_id.clone(),
            variant: session.variant.clone(),
            text: "hello".into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_initial".into(),
            created_at: now,
            updated_at: now,

            references_json: "[]".to_owned(),
        };
        let result = store
            .start_chat_request(&session, &request, true, None, None)
            .unwrap();
        let row = match result {
            StartChatRequestResult::Created(row) => row,
            _ => panic!("expected a newly created request"),
        };
        assert_eq!(row.state, "submitting");
        (dir, store, row)
    }

    #[test]
    fn cross_account_request_id_conflict_preserves_owner_and_reports_conflict() {
        let (_dir, store, row) = store_with_outdated_session();
        let bob_id: i64 = {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO accounts (username, password_hash, created_at)
                 VALUES ('bob', 'hash', 1)",
                [],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        let bob_session = ChatSessionRecord {
            id: "clw_ses_bob".into(),
            account_id: bob_id,
            environment_id: row.environment_id.clone(),
            instance_id: row.instance_id.clone(),
            directory: row.directory.clone(),
            canonical_directory: row.canonical_directory.clone(),
            provider_id: row.provider_id.clone(),
            model_id: row.model_id.clone(),
            variant: row.variant.clone(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            device_name: "desktop".into(),
            system_account: "bob".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        let bob_request = ChatRequestRecord {
            request_id: row.request_id.clone(),
            session_id: bob_session.id.clone(),
            account_id: bob_id,
            environment_id: row.environment_id.clone(),
            instance_id: row.instance_id.clone(),
            directory: row.directory.clone(),
            canonical_directory: row.canonical_directory.clone(),
            provider_id: row.provider_id.clone(),
            model_id: row.model_id.clone(),
            variant: row.variant.clone(),
            text: "bob tries to reuse alice request id".into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_bob".into(),
            created_at: row.created_at,
            updated_at: row.updated_at,

            references_json: "[]".to_owned(),
        };
        let err = store
            .start_chat_request(&bob_session, &bob_request, true, None, None)
            .unwrap_err();
        assert!(matches!(err, StoreError::RequestConflict));
        assert!(
            store
                .find_chat_request_for_account(&row.request_id, bob_id)
                .unwrap()
                .is_none()
        );
        let owner = store
            .find_chat_request_for_account(&row.request_id, row.account_id)
            .unwrap()
            .unwrap();
        assert_eq!(owner.account_id, row.account_id);
        assert_eq!(owner.text, row.text);
        assert_eq!(owner.session_id, row.session_id);
        let bob_sessions: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_sessions WHERE id = ?1",
                params![bob_session.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(bob_sessions, 0);
    }

    #[test]
    fn idempotency_key_is_scoped_to_account() {
        let (_dir, store, alice) = store_with_outdated_session();
        let bob_id: i64 = {
            let conn = store.conn.lock().unwrap();
            conn.execute("INSERT INTO accounts (username, password_hash, created_at) VALUES ('bob_key', 'hash', 1)", []).unwrap();
            conn.last_insert_rowid()
        };
        let session = ChatSessionRecord {
            id: "clw_ses_bob_key".into(),
            account_id: bob_id,
            environment_id: alice.environment_id.clone(),
            instance_id: alice.instance_id.clone(),
            directory: alice.directory.clone(),
            canonical_directory: alice.canonical_directory.clone(),
            provider_id: alice.provider_id.clone(),
            model_id: alice.model_id.clone(),
            variant: alice.variant.clone(),
            created_at: 2,
            updated_at: 2,
            device_name: "desktop".into(),
            system_account: "bob".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        let bob = ChatRequestRecord {
            request_id: "req_bob_key_0000001".into(),
            session_id: session.id.clone(),
            account_id: bob_id,
            text: "bob".into(),
            attempt_id: "att_bob_key".into(),
            created_at: 2,
            updated_at: 2,
            ..alice.clone()
        };
        store
            .bind_chat_idempotency(1, "same-key", "fp-a", &alice.request_id, 3, None)
            .unwrap();
        store
            .bind_chat_idempotency(1, "same-key", "fp-a", &alice.request_id, 4, None)
            .unwrap();
        assert!(matches!(
            store.bind_chat_idempotency(1, "same-key", "fp-b", &alice.request_id, 5, None),
            Err(StoreError::IdempotencyConflict)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(1, "other-key", "fp-a", &alice.request_id, 6, None),
            Err(StoreError::RequestConflict)
        ));
        assert!(matches!(
            store
                .start_chat_request(&session, &bob, true, None, Some(("same-key", "fp-b")))
                .unwrap(),
            StartChatRequestResult::Created(_)
        ));
        assert_eq!(
            store
                .find_chat_idempotency_for_account(1, "same-key")
                .unwrap()
                .unwrap()
                .1,
            alice.request_id
        );
        assert_eq!(
            store
                .find_chat_idempotency_for_account(bob_id, "same-key")
                .unwrap()
                .unwrap()
                .1,
            bob.request_id
        );
    }

    #[test]
    fn accepted_state_cannot_be_downgraded_by_late_failure_or_timeout() {
        let (_dir, store, row) = store_with_outdated_session();
        assert!(
            store
                .accept_chat_request(&row.request_id, 1, "att_initial", 20)
                .unwrap()
        );
        assert!(
            !store
                .fail_chat_request(&row.request_id, 1, "att_initial", "invalid_directory", 21)
                .unwrap()
        );
        assert!(
            !store
                .mark_chat_request_uncertain(
                    &row.request_id,
                    1,
                    "att_initial",
                    "request_timeout",
                    22
                )
                .unwrap()
        );
        let current = store
            .find_chat_request_for_account(&row.request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "accepted");
        assert_eq!(current.error, None);
        let (claimed, existing) = store
            .claim_chat_retry(&row.request_id, 1, "att_retry", None, 23)
            .unwrap()
            .unwrap();
        assert!(!claimed);
        assert_eq!(existing.state, "accepted");
    }

    #[test]
    fn uncertain_retry_claim_has_a_single_winner_and_old_attempt_cannot_update() {
        let (_dir, store, row) = store_with_outdated_session();
        assert!(
            store
                .mark_chat_request_uncertain(
                    &row.request_id,
                    1,
                    "att_initial",
                    "request_timeout",
                    20
                )
                .unwrap()
        );
        let first = store
            .claim_chat_retry(&row.request_id, 1, "att_retry_one", None, 21)
            .unwrap()
            .unwrap();
        assert!(first.0);
        assert_eq!(first.1.state, "submitting");
        assert_eq!(first.1.attempt_id, "att_retry_one");
        let second = store
            .claim_chat_retry(&row.request_id, 1, "att_retry_two", None, 22)
            .unwrap()
            .unwrap();
        assert!(!second.0);
        assert_eq!(second.1.state, "submitting");
        assert_eq!(second.1.attempt_id, "att_retry_one");
        // Old attempt and losing retry attempt cannot cancel or settle the new one.
        assert!(
            !store
                .mark_chat_request_uncertain(
                    &row.request_id,
                    1,
                    "att_initial",
                    "request_cancelled",
                    23
                )
                .unwrap()
        );
        assert!(
            !store
                .mark_chat_request_uncertain(
                    &row.request_id,
                    1,
                    "att_retry_two",
                    "request_cancelled",
                    24
                )
                .unwrap()
        );
        assert!(
            !store
                .accept_chat_request(&row.request_id, 1, "att_initial", 25)
                .unwrap()
        );
        assert!(
            store
                .accept_chat_request(&row.request_id, 1, "att_retry_one", 26)
                .unwrap()
        );
        assert!(
            !store
                .fail_chat_request(&row.request_id, 1, "att_retry_one", "query_failed", 27)
                .unwrap()
        );
        let current = store
            .find_chat_request_for_account(&row.request_id, 13)
            .unwrap();
        assert!(current.is_none());
        let current = store
            .find_chat_request_for_account(&row.request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "accepted");
        assert_eq!(current.attempt_id, "att_retry_one");
    }

    #[test]
    fn interaction_cas_has_one_claim_and_one_settlement_winner() {
        let (_dir, store, request) = store_with_outdated_session();
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO environments (id, name, created_at) VALUES (?1, 'test', 1)",
                params![request.environment_id],
            )
            .unwrap();
        let interaction = NewChatInteraction {
            session_id: request.session_id.clone(),
            interaction_id: "permission:per_cas".into(),
            request_id: request.request_id.clone(),
            environment_id: request.environment_id.clone(),
            connection_generation: 7,
            kind: "permission".into(),
            item_id: "per_cas".into(),
            spec_json: "{\"kind\":\"permission\"}".into(),
        };
        let spec_json = interaction.spec_json.clone();
        store
            .append_chat_event(NewChatEvent {
                session_id: request.session_id.clone(),
                request_id: request.request_id.clone(),
                daemon_seq: None,
                event_id: None,
                kind: "permission".into(),
                payload: spec_json,
                interaction: Some(interaction),
                expire_interactions: false,
                now: 20,
            })
            .unwrap();
        let pending = store
            .find_chat_interaction_for_account(&request.session_id, "permission:per_cas", 1)
            .unwrap()
            .unwrap();
        let first = store
            .claim_chat_interaction(&pending, 1, "once", None, None, 21)
            .unwrap();
        assert!(matches!(first, ClaimInteractionResult::Claimed(_, _)));
        let second = store
            .claim_chat_interaction(&pending, 1, "reject", None, None, 22)
            .unwrap();
        assert!(matches!(
            second,
            ClaimInteractionResult::Conflict(ref current) if current.state == "claimed"
        ));
        let settled = store
            .settle_chat_interaction(&pending, 1, "uncertain", "timeout", 23)
            .unwrap()
            .unwrap();
        assert_eq!(settled.0.state, "uncertain");
        assert_eq!(settled.1.kind, "interaction_resolved");
        assert!(
            store
                .settle_chat_interaction(&pending, 1, "applied", "applied", 24)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .find_chat_interaction_for_account(&request.session_id, "permission:per_cas", 13)
                .unwrap()
                .is_none()
        );
        let detail = store
            .chat_session_detail(&request.session_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(detail.latest_seq, 3);
        assert_eq!(detail.pending_interaction_count, 1);
        assert_eq!(detail.interactions[0].state, "uncertain");
    }

    #[test]
    fn startup_recovery_rolls_back_atomically_on_storage_failure() {
        let (dir, store, first_request) = store_with_outdated_session();
        let db_path = dir.path().join("db.sqlite");
        assert!(
            store
                .accept_chat_request(&first_request.request_id, 1, "att_initial", 15)
                .unwrap()
        );
        let interaction = NewChatInteraction {
            session_id: first_request.session_id.clone(),
            interaction_id: "permission:per_rollback".into(),
            request_id: first_request.request_id.clone(),
            environment_id: first_request.environment_id.clone(),
            connection_generation: 3,
            kind: "permission".into(),
            item_id: "per_rollback".into(),
            spec_json: "{\"kind\":\"permission\"}".into(),
        };
        store
            .append_chat_event(NewChatEvent {
                session_id: first_request.session_id.clone(),
                request_id: first_request.request_id.clone(),
                daemon_seq: Some(1),
                event_id: Some(format!("{}:1", first_request.request_id)),
                kind: "permission".into(),
                payload: interaction.spec_json.clone(),
                interaction: Some(interaction),
                expire_interactions: false,
                now: 16,
            })
            .unwrap();
        let pending = store
            .find_chat_interaction_for_account(
                &first_request.session_id,
                "permission:per_rollback",
                1,
            )
            .unwrap()
            .unwrap();
        assert!(matches!(
            store
                .claim_chat_interaction(&pending, 1, "once", None, None, 17)
                .unwrap(),
            ClaimInteractionResult::Claimed(_, _)
        ));
        let second_request = ChatRequestRecord {
            request_id: "req_rollback_sub_0001".into(),
            attempt_id: "att_second".into(),
            state: "submitting".into(),
            ..first_request.clone()
        };
        let session = ChatSessionRecord {
            id: first_request.session_id.clone(),
            account_id: 1,
            environment_id: first_request.environment_id.clone(),
            instance_id: first_request.instance_id.clone(),
            directory: first_request.directory.clone(),
            canonical_directory: first_request.canonical_directory.clone(),
            provider_id: first_request.provider_id.clone(),
            model_id: first_request.model_id.clone(),
            variant: first_request.variant.clone(),
            created_at: 10,
            updated_at: 10,
            device_name: "laptop".into(),
            system_account: "alice".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        assert!(matches!(
            store
                .start_chat_request(&session, &second_request, false, None, None)
                .unwrap(),
            StartChatRequestResult::Created(_)
        ));

        // Fail the second half of startup recovery (updating chat_interactions)
        // via a real SQLite trigger and prove chat_requests rolled back too.
        {
            let raw = Connection::open(&db_path).unwrap();
            raw.execute_batch(
                "CREATE TRIGGER fail_interaction_recovery
                 BEFORE UPDATE OF state ON chat_interactions
                 BEGIN
                     SELECT RAISE(ABORT, 'injected_recovery_failure');
                 END;",
            )
            .unwrap();
        }
        assert!(store.recover_on_startup(50).is_err());
        let req_after_fail = store
            .find_chat_request_for_account(&second_request.request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(req_after_fail.state, "submitting");
        assert_eq!(req_after_fail.error, None);
        let inter_after_fail = store
            .find_chat_interaction_for_account(
                &first_request.session_id,
                "permission:per_rollback",
                1,
            )
            .unwrap()
            .unwrap();
        assert_eq!(inter_after_fail.state, "claimed");

        // Dropping the trigger allows atomic convergence of both in one transaction.
        {
            let raw = Connection::open(&db_path).unwrap();
            raw.execute_batch("DROP TRIGGER fail_interaction_recovery;")
                .unwrap();
        }
        let report = store.recover_on_startup(51).unwrap();
        assert_eq!(
            report,
            StartupRecoveryReport {
                converged_requests: 1,
                converged_interactions: 1,
            }
        );
        let req_recovered = store
            .find_chat_request_for_account(&second_request.request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(req_recovered.state, "uncertain");
        assert_eq!(req_recovered.error.as_deref(), Some("server_restarted"));
        let inter_recovered = store
            .find_chat_interaction_for_account(
                &first_request.session_id,
                "permission:per_rollback",
                1,
            )
            .unwrap()
            .unwrap();
        assert_eq!(inter_recovered.state, "uncertain");
        assert_eq!(inter_recovered.outcome.as_deref(), Some("server_restarted"));
    }

    #[test]
    fn append_chat_event_deduplicates_by_daemon_seq_and_event_id_and_rejects_conflicts() {
        let (_dir, store, request) = store_with_outdated_session();
        assert!(
            store
                .accept_chat_request(&request.request_id, 1, "att_initial", 15)
                .unwrap()
        );
        let first = store
            .append_chat_event(NewChatEvent {
                session_id: request.session_id.clone(),
                request_id: request.request_id.clone(),
                daemon_seq: Some(10),
                event_id: Some(format!("{}:10", request.request_id)),
                kind: "terminal".into(),
                payload: "{\"kind\":\"terminal\",\"status\":\"succeeded\"}".into(),
                interaction: None,
                expire_interactions: true,
                now: 20,
            })
            .unwrap();
        assert!(matches!(
            first,
            AppendChatEventResult::Inserted {
                ref records,
                max_daemon_seq: 10
            } if records.len() == 1
        ));
        // Exact replay of an already-persisted terminal is idempotent Duplicate.
        let replay = store
            .append_chat_event(NewChatEvent {
                session_id: request.session_id.clone(),
                request_id: request.request_id.clone(),
                daemon_seq: Some(10),
                event_id: Some(format!("{}:10", request.request_id)),
                kind: "terminal".into(),
                payload: "{\"kind\":\"terminal\",\"status\":\"succeeded\"}".into(),
                interaction: None,
                expire_interactions: true,
                now: 21,
            })
            .unwrap();
        assert!(matches!(
            replay,
            AppendChatEventResult::Duplicate { max_daemon_seq: 10 }
        ));
        // Conflicting event_id for same daemon_seq is rejected.
        assert!(
            store
                .append_chat_event(NewChatEvent {
                    session_id: request.session_id.clone(),
                    request_id: request.request_id.clone(),
                    daemon_seq: Some(10),
                    event_id: Some(format!("{}:99", request.request_id)),
                    kind: "delta".into(),
                    payload: "{\"kind\":\"delta\",\"message_id\":\"m\",\"delta\":\"x\"}".into(),
                    interaction: None,
                    expire_interactions: false,
                    now: 22,
                })
                .is_err()
        );
        // A matching deduplication key with different content is a conflict,
        // never a Duplicate ACK that could advance the cleanup watermark.
        assert!(
            store
                .append_chat_event(NewChatEvent {
                    session_id: request.session_id.clone(),
                    request_id: request.request_id.clone(),
                    daemon_seq: Some(10),
                    event_id: Some(format!("{}:10", request.request_id)),
                    kind: "terminal".into(),
                    payload: "{\"kind\":\"terminal\",\"status\":\"failed\"}".into(),
                    interaction: None,
                    expire_interactions: true,
                    now: 22,
                })
                .is_err()
        );
        // A second distinct terminal is still rejected by terminal monotonicity.
        assert!(
            store
                .append_chat_event(NewChatEvent {
                    session_id: request.session_id.clone(),
                    request_id: request.request_id.clone(),
                    daemon_seq: Some(11),
                    event_id: Some(format!("{}:11", request.request_id)),
                    kind: "terminal".into(),
                    payload: "{\"kind\":\"terminal\",\"status\":\"failed\"}".into(),
                    interaction: None,
                    expire_interactions: true,
                    now: 23,
                })
                .is_err()
        );
    }

    #[test]
    fn snapshot_verified_terminal_replaces_conservative_terminal_and_only_then_clears_recovery() {
        let (_dir, store, request) = store_with_outdated_session();
        assert!(
            store
                .accept_chat_request(&request.request_id, 1, "att_initial", 15)
                .unwrap()
        );
        store
            .apply_sync_session_status(
                "env_test",
                7,
                &request.session_id,
                true,
                Some("history_incomplete"),
                Some(&request.request_id),
                &[],
                20,
            )
            .unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE chat_session_recovery SET continuation_unavailable_reason = 'native_missing' WHERE session_id = ?1",
                params![request.session_id],
            )
            .unwrap();
        let conservative: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT payload FROM chat_events WHERE request_id = ?1 AND kind = 'terminal'",
                params![request.request_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(conservative.contains("needs_verification"));

        store
            .append_verified_chat_event(
                NewChatEvent {
                    session_id: request.session_id.clone(),
                    request_id: request.request_id.clone(),
                    daemon_seq: Some(10),
                    event_id: Some(format!("{}:10", request.request_id)),
                    kind: "terminal".into(),
                    payload: "{\"kind\":\"terminal\",\"status\":\"succeeded\"}".into(),
                    interaction: None,
                    expire_interactions: true,
                    now: 21,
                },
                &request.request_id,
            )
            .unwrap();
        let (terminals, needs, reason): (i64, i64, Option<String>) = store.conn.lock().unwrap().query_row(
            "SELECT (SELECT COUNT(*) FROM chat_events WHERE request_id = ?1 AND kind = 'terminal'),
                    (SELECT needs_verification FROM chat_session_recovery WHERE session_id = ?2),
                    (SELECT verification_reason FROM chat_session_recovery WHERE session_id = ?2)",
            params![request.request_id, request.session_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!((terminals, needs, reason), (1, 0, None));

        let retry = store
            .append_verified_chat_event(
                NewChatEvent {
                    session_id: request.session_id.clone(),
                    request_id: request.request_id.clone(),
                    daemon_seq: Some(10),
                    event_id: Some(format!("{}:10", request.request_id)),
                    kind: "terminal".into(),
                    payload: "{\"kind\":\"terminal\",\"status\":\"succeeded\"}".into(),
                    interaction: None,
                    expire_interactions: true,
                    now: 22,
                },
                &request.request_id,
            )
            .unwrap();
        assert!(matches!(retry, AppendChatEventResult::Duplicate { .. }));

        // A Server restart after the replacement commit must observe the
        // already-consistent state without a follow-up sync-done callback.
        drop(store);
        let reopened = Store::open_initialized(&_dir.path().join("db.sqlite")).unwrap();
        reopened
            .apply_sync_session_status(
                "env_test",
                8,
                &request.session_id,
                false,
                None,
                None,
                &[],
                22,
            )
            .unwrap();
        let (terminals, needs, reason, continuation): (i64, i64, Option<String>, Option<String>) = reopened.conn.lock().unwrap().query_row(
            "SELECT (SELECT COUNT(*) FROM chat_events WHERE request_id = ?1 AND kind = 'terminal'),
                    (SELECT needs_verification FROM chat_session_recovery WHERE session_id = ?2),
                    (SELECT verification_reason FROM chat_session_recovery WHERE session_id = ?2),
                    (SELECT continuation_unavailable_reason FROM chat_session_recovery WHERE session_id = ?2)",
            params![request.request_id, request.session_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(
            (terminals, needs, reason, continuation),
            (1, 0, None, Some("native_missing".to_owned()))
        );
    }

    #[test]
    fn failed_snapshot_terminal_persistence_keeps_conservative_recovery() {
        let (_dir, store, request) = store_with_outdated_session();
        assert!(
            store
                .accept_chat_request(&request.request_id, 1, "att_initial", 15)
                .unwrap()
        );
        store
            .apply_sync_session_status(
                "env_test",
                7,
                &request.session_id,
                true,
                Some("history_incomplete"),
                Some(&request.request_id),
                &[],
                20,
            )
            .unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE chat_session_recovery SET continuation_unavailable_reason = 'native_missing' WHERE session_id = ?1",
                params![request.session_id],
            )
            .unwrap();
        store
            .append_chat_event(NewChatEvent {
                session_id: request.session_id.clone(),
                request_id: request.request_id.clone(),
                daemon_seq: Some(10),
                event_id: Some(format!("{}:10", request.request_id)),
                kind: "text".into(),
                payload: "{\"kind\":\"text\",\"message_id\":\"m\",\"text\":\"x\"}".into(),
                interaction: None,
                expire_interactions: false,
                now: 21,
            })
            .unwrap();
        assert!(
            store
                .append_verified_chat_event(
                    NewChatEvent {
                        session_id: request.session_id.clone(),
                        request_id: request.request_id.clone(),
                        daemon_seq: Some(11),
                        event_id: Some(format!("{}:11", request.request_id)),
                        kind: "terminal".into(),
                        payload: "{\"kind\":\"terminal\",\"status\":\"succeeded\"}".into(),
                        interaction: Some(crate::db::NewChatInteraction {
                            session_id: "wrong_session".into(),
                            request_id: request.request_id.clone(),
                            environment_id: "env_test".into(),
                            connection_generation: 7,
                            interaction_id: "interaction_failure_0001".into(),
                            kind: "permission".into(),
                            item_id: "item".into(),
                            spec_json: "{}".into(),
                        }),
                        expire_interactions: true,
                        now: 22,
                    },
                    &request.request_id
                )
                .is_err()
        );
        let (payload, needs, reason, real_terminal_count): (String, i64, Option<String>, i64) = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT e.payload, r.needs_verification, r.continuation_unavailable_reason,
                        (SELECT COUNT(*) FROM chat_events WHERE request_id = ?1 AND kind = 'terminal'
                         AND payload NOT LIKE '%needs_verification%')
                 FROM chat_events e
             JOIN chat_session_recovery r ON r.session_id = e.session_id
             WHERE e.request_id = ?1 AND e.kind = 'terminal'",
                params![request.request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert!(payload.contains("needs_verification"));
        assert_eq!(needs, 1);
        assert_eq!(reason.as_deref(), Some("native_missing"));
        assert_eq!(real_terminal_count, 0);
    }
    #[test]
    fn empty_bearer_capabilities_fail_closed_with_scope_exceeded() {
        let (_dir, store) = bot_fixture();
        let result = store.create_bot(NewBot {
            authorization: Some(BearerControlAuth {
                token_id: "missing_token",
                capabilities: Vec::new(),
            }),
            ..new_bot("bot_empty_caps", 1, "empty-caps")
        });
        assert!(matches!(result, Err(StoreError::TokenScopeExceeded)));
        assert!(store.list_bots_for_account(1).unwrap().is_empty());
    }

    #[test]
    fn idempotency_and_request_id_hits_recheck_live_files_scope_before_fingerprint() {
        let (_dir, store) = bot_fixture();
        let write_only =
            std::collections::BTreeSet::from([crate::token::Capability::WriteSessions]);
        let files_scopes = std::collections::BTreeSet::from([
            crate::token::Capability::WriteSessions,
            crate::token::Capability::Files,
        ]);
        for (id, hash, scopes) in [
            ("tok_write_only", [21u8; 32], write_only),
            ("tok_files_ok", [22u8; 32], files_scopes),
        ] {
            store
                .create_external_token(NewExternalToken {
                    id,
                    token_hash: &hash,
                    account_id: 1,
                    name: id,
                    selection: &crate::token::ScopeSelection::Explicit(scopes),
                    caller_token_id: None,
                    now: 1,
                })
                .unwrap();
        }
        let session = ChatSessionRecord {
            id: "ses_scope_files_01".into(),
            account_id: 1,
            environment_id: "env".into(),
            instance_id: "opencode-work".into(),
            directory: "/work".into(),
            canonical_directory: "/work".into(),
            provider_id: "openai".into(),
            model_id: "gpt".into(),
            variant: "default".into(),
            created_at: 2,
            updated_at: 2,
            device_name: "alice-device".into(),
            system_account: "alice-os".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        let references_json = "[{\"kind\":\"file\"}]";
        let seed = ChatRequestRecord {
            request_id: "req_scope_files_seed1".into(),
            session_id: session.id.clone(),
            account_id: 1,
            environment_id: "env".into(),
            instance_id: "opencode-work".into(),
            directory: "/work".into(),
            canonical_directory: "/work".into(),
            provider_id: "openai".into(),
            model_id: "gpt".into(),
            variant: "default".into(),
            text: "seed".into(),
            references_json: references_json.into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_scope_seed".into(),
            created_at: 2,
            updated_at: 2,
        };
        assert!(matches!(
            store
                .start_chat_request(&session, &seed, true, None, Some(("file-key", "fp-A")))
                .unwrap(),
            StartChatRequestResult::Created(_)
        ));
        let retry = ChatRequestRecord {
            request_id: "req_scope_files_retry1".into(),
            attempt_id: "att_scope_retry".into(),
            ..seed.clone()
        };
        let denied = store.start_chat_request(
            &session,
            &retry,
            false,
            Some(BearerControlAuth {
                token_id: "tok_write_only",
                capabilities: vec![crate::token::Capability::WriteSessions],
            }),
            Some(("file-key", "fp-B")),
        );
        assert!(matches!(denied, Err(StoreError::TokenScopeExceeded)));

        let allowed_conflict = store.start_chat_request(
            &session,
            &retry,
            false,
            Some(BearerControlAuth {
                token_id: "tok_files_ok",
                capabilities: vec![crate::token::Capability::WriteSessions],
            }),
            Some(("file-key", "fp-B")),
        );
        assert!(matches!(
            allowed_conflict,
            Err(StoreError::IdempotencyConflict)
        ));
        let allowed_hit = store
            .start_chat_request(
                &session,
                &retry,
                false,
                Some(BearerControlAuth {
                    token_id: "tok_files_ok",
                    capabilities: vec![crate::token::Capability::WriteSessions],
                }),
                Some(("file-key", "fp-A")),
            )
            .unwrap();
        match allowed_hit {
            StartChatRequestResult::IdempotencyHit(record) => {
                assert_eq!(record.request_id, seed.request_id);
            }
            other => panic!("expected idempotency hit, got {other:?}"),
        }

        // RequestIdHit also rechecks Files scope on the persisted references.
        let existing_retry = ChatRequestRecord {
            attempt_id: "att_scope_request_hit".into(),
            ..seed.clone()
        };
        let denied_request_id = store.start_chat_request(
            &session,
            &existing_retry,
            false,
            Some(BearerControlAuth {
                token_id: "tok_write_only",
                capabilities: vec![crate::token::Capability::WriteSessions],
            }),
            None,
        );
        assert!(matches!(
            denied_request_id,
            Err(StoreError::TokenScopeExceeded)
        ));
    }

    #[test]
    fn idempotency_and_request_id_hits_recheck_live_bot_scope_for_bot_sessions() {
        let (_dir, store) = bot_fixture();
        let bot = store
            .create_bot(new_bot("bot_scope", 1, "scope-bot"))
            .unwrap();
        let write_only =
            std::collections::BTreeSet::from([crate::token::Capability::WriteSessions]);
        let bot_scopes = std::collections::BTreeSet::from([
            crate::token::Capability::WriteSessions,
            crate::token::Capability::Bot,
        ]);
        for (id, hash, scopes) in [
            ("tok_bot_write_only", [23u8; 32], write_only),
            ("tok_bot_ok", [24u8; 32], bot_scopes),
        ] {
            store
                .create_external_token(NewExternalToken {
                    id,
                    token_hash: &hash,
                    account_id: 1,
                    name: id,
                    selection: &crate::token::ScopeSelection::Explicit(scopes),
                    caller_token_id: None,
                    now: 1,
                })
                .unwrap();
        }
        let snapshot = serde_json::json!({
            "bot_id": bot.id,
            "version": bot.version,
            "environment_id": bot.environment_id,
            "instance_id": bot.instance_id,
            "directory": bot.directory,
            "canonical_directory": bot.canonical_directory,
            "connection_generation": bot.connection_generation,
            "provider_id": bot.provider_id,
            "model_id": bot.model_id,
            "variant": bot.variant,
            "prompt": bot.prompt
        })
        .to_string();
        let session = ChatSessionRecord {
            id: "ses_scope_bot_01".into(),
            account_id: 1,
            environment_id: bot.environment_id.clone(),
            instance_id: bot.instance_id.clone(),
            directory: bot.directory.clone(),
            canonical_directory: bot.canonical_directory.clone(),
            provider_id: bot.provider_id.clone(),
            model_id: bot.model_id.clone(),
            variant: bot.variant.clone(),
            created_at: 2,
            updated_at: 2,
            device_name: "alice-device".into(),
            system_account: "alice-os".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: Some(bot.id.clone()),
            bot_snapshot: Some(snapshot),
        };
        let seed = ChatRequestRecord {
            request_id: "req_scope_bot_seed0001".into(),
            session_id: session.id.clone(),
            account_id: 1,
            environment_id: bot.environment_id.clone(),
            instance_id: bot.instance_id.clone(),
            directory: bot.directory.clone(),
            canonical_directory: bot.canonical_directory.clone(),
            provider_id: bot.provider_id.clone(),
            model_id: bot.model_id.clone(),
            variant: bot.variant.clone(),
            text: "seed bot".into(),
            references_json: "[]".into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_bot_scope_seed".into(),
            created_at: 2,
            updated_at: 2,
        };
        assert!(matches!(
            store
                .start_chat_request(&session, &seed, true, None, Some(("bot-key", "fp-A")))
                .unwrap(),
            StartChatRequestResult::Created(_)
        ));
        let retry = ChatRequestRecord {
            request_id: "req_scope_bot_retry001".into(),
            attempt_id: "att_bot_scope_retry".into(),
            ..seed.clone()
        };
        let denied = store.start_chat_request(
            &session,
            &retry,
            false,
            Some(BearerControlAuth {
                token_id: "tok_bot_write_only",
                capabilities: vec![crate::token::Capability::WriteSessions],
            }),
            Some(("bot-key", "fp-B")),
        );
        assert!(matches!(denied, Err(StoreError::TokenScopeExceeded)));

        let allowed_conflict = store.start_chat_request(
            &session,
            &retry,
            false,
            Some(BearerControlAuth {
                token_id: "tok_bot_ok",
                capabilities: vec![crate::token::Capability::WriteSessions],
            }),
            Some(("bot-key", "fp-B")),
        );
        assert!(matches!(
            allowed_conflict,
            Err(StoreError::IdempotencyConflict)
        ));
        let allowed_hit = store
            .start_chat_request(
                &session,
                &retry,
                false,
                Some(BearerControlAuth {
                    token_id: "tok_bot_ok",
                    capabilities: vec![crate::token::Capability::WriteSessions],
                }),
                Some(("bot-key", "fp-A")),
            )
            .unwrap();
        assert!(matches!(
            allowed_hit,
            StartChatRequestResult::IdempotencyHit(_)
        ));

        let existing_retry = ChatRequestRecord {
            attempt_id: "att_bot_scope_request_hit".into(),
            ..seed.clone()
        };
        let denied_request_id = store.start_chat_request(
            &session,
            &existing_retry,
            false,
            Some(BearerControlAuth {
                token_id: "tok_bot_write_only",
                capabilities: vec![crate::token::Capability::WriteSessions],
            }),
            None,
        );
        assert!(matches!(
            denied_request_id,
            Err(StoreError::TokenScopeExceeded)
        ));
        let request_id_hit = store
            .start_chat_request(
                &session,
                &existing_retry,
                false,
                Some(BearerControlAuth {
                    token_id: "tok_bot_ok",
                    capabilities: vec![crate::token::Capability::WriteSessions],
                }),
                None,
            )
            .unwrap();
        assert!(matches!(
            request_id_hit,
            StartChatRequestResult::RequestIdHit(_)
        ));
    }

    #[test]
    fn bind_chat_idempotency_conflict_rechecks_live_scope() {
        let (_dir, store) = bot_fixture();
        let bot = store
            .create_bot(new_bot("bot_bind_scope", 1, "bind-scope-bot"))
            .unwrap();
        let write_only =
            std::collections::BTreeSet::from([crate::token::Capability::WriteSessions]);
        let high_scopes = std::collections::BTreeSet::from([
            crate::token::Capability::WriteSessions,
            crate::token::Capability::Files,
            crate::token::Capability::Bot,
        ]);
        for (id, hash, scopes) in [
            ("tok_bind_low", [31u8; 32], write_only.clone()),
            ("tok_bind_high", [32u8; 32], high_scopes.clone()),
            ("tok_bind_revoked", [33u8; 32], high_scopes.clone()),
        ] {
            store
                .create_external_token(NewExternalToken {
                    id,
                    token_hash: &hash,
                    account_id: 1,
                    name: id,
                    selection: &crate::token::ScopeSelection::Explicit(scopes),
                    caller_token_id: None,
                    now: 1,
                })
                .unwrap();
        }
        store
            .revoke_external_token("tok_bind_revoked", 1, 2)
            .unwrap();

        let files_session = ChatSessionRecord {
            id: "ses_bind_files_0001".into(),
            account_id: 1,
            environment_id: "env".into(),
            instance_id: "opencode-work".into(),
            directory: "/work".into(),
            canonical_directory: "/work".into(),
            provider_id: "openai".into(),
            model_id: "gpt".into(),
            variant: "default".into(),
            created_at: 2,
            updated_at: 2,
            device_name: "alice-device".into(),
            system_account: "alice-os".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        let files_request = ChatRequestRecord {
            request_id: "req_bind_files_0001".into(),
            session_id: files_session.id.clone(),
            account_id: 1,
            environment_id: "env".into(),
            instance_id: "opencode-work".into(),
            directory: "/work".into(),
            canonical_directory: "/work".into(),
            provider_id: "openai".into(),
            model_id: "gpt".into(),
            variant: "default".into(),
            text: "bind files seed".into(),
            references_json: "[{\"kind\":\"file\"}]".into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_bind_files_seed".into(),
            created_at: 2,
            updated_at: 2,
        };
        assert!(matches!(
            store
                .start_chat_request(
                    &files_session,
                    &files_request,
                    true,
                    None,
                    Some(("bind-file-key", "fp-A")),
                )
                .unwrap(),
            StartChatRequestResult::Created(_)
        ));

        let snapshot = serde_json::json!({
            "bot_id": bot.id,
            "version": bot.version,
            "environment_id": bot.environment_id,
            "instance_id": bot.instance_id,
            "directory": bot.directory,
            "canonical_directory": bot.canonical_directory,
            "connection_generation": bot.connection_generation,
            "provider_id": bot.provider_id,
            "model_id": bot.model_id,
            "variant": bot.variant,
            "prompt": bot.prompt
        })
        .to_string();
        let bot_session = ChatSessionRecord {
            id: "ses_bind_bot_000001".into(),
            account_id: 1,
            environment_id: bot.environment_id.clone(),
            instance_id: bot.instance_id.clone(),
            directory: bot.directory.clone(),
            canonical_directory: bot.canonical_directory.clone(),
            provider_id: bot.provider_id.clone(),
            model_id: bot.model_id.clone(),
            variant: bot.variant.clone(),
            created_at: 2,
            updated_at: 2,
            device_name: "alice-device".into(),
            system_account: "alice-os".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: Some(bot.id.clone()),
            bot_snapshot: Some(snapshot),
        };
        let bot_request = ChatRequestRecord {
            request_id: "req_bind_bot_000001".into(),
            session_id: bot_session.id.clone(),
            account_id: 1,
            environment_id: bot.environment_id.clone(),
            instance_id: bot.instance_id.clone(),
            directory: bot.directory.clone(),
            canonical_directory: bot.canonical_directory.clone(),
            provider_id: bot.provider_id.clone(),
            model_id: bot.model_id.clone(),
            variant: bot.variant.clone(),
            text: "bind bot seed".into(),
            references_json: "[]".into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_bind_bot_seed".into(),
            created_at: 2,
            updated_at: 2,
        };
        assert!(matches!(
            store
                .start_chat_request(
                    &bot_session,
                    &bot_request,
                    true,
                    None,
                    Some(("bind-bot-key", "fp-A")),
                )
                .unwrap(),
            StartChatRequestResult::Created(_)
        ));

        let plain_session = ChatSessionRecord {
            id: "ses_bind_plain_0001".into(),
            account_id: 1,
            environment_id: "env".into(),
            instance_id: "opencode-work".into(),
            directory: "/work".into(),
            canonical_directory: "/work".into(),
            provider_id: "openai".into(),
            model_id: "gpt".into(),
            variant: "default".into(),
            created_at: 2,
            updated_at: 2,
            device_name: "alice-device".into(),
            system_account: "alice-os".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        let plain_request = ChatRequestRecord {
            request_id: "req_bind_plain_0001".into(),
            session_id: plain_session.id.clone(),
            account_id: 1,
            environment_id: "env".into(),
            instance_id: "opencode-work".into(),
            directory: "/work".into(),
            canonical_directory: "/work".into(),
            provider_id: "openai".into(),
            model_id: "gpt".into(),
            variant: "default".into(),
            text: "bind plain seed".into(),
            references_json: "[]".into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_bind_plain_seed".into(),
            created_at: 2,
            updated_at: 2,
        };
        assert!(matches!(
            store
                .start_chat_request(
                    &plain_session,
                    &plain_request,
                    true,
                    None,
                    Some(("bind-plain-key", "fp-A")),
                )
                .unwrap(),
            StartChatRequestResult::Created(_)
        ));

        let table_counts = |store: &Store| -> (i64, i64, i64, i64, i64) {
            let conn = store.conn.lock().unwrap();
            let chat_requests: i64 = conn
                .query_row("SELECT COUNT(*) FROM chat_requests", [], |row| row.get(0))
                .unwrap();
            let idempotency: i64 = conn
                .query_row("SELECT COUNT(*) FROM chat_idempotency", [], |row| {
                    row.get(0)
                })
                .unwrap();
            let chat_events: i64 = conn
                .query_row("SELECT COUNT(*) FROM chat_events", [], |row| row.get(0))
                .unwrap();
            let delegation_events: i64 = conn
                .query_row("SELECT COUNT(*) FROM delegation_events", [], |row| {
                    row.get(0)
                })
                .unwrap();
            let supplements: i64 = conn
                .query_row("SELECT COUNT(*) FROM queued_supplements", [], |row| {
                    row.get(0)
                })
                .unwrap();
            (
                chat_requests,
                idempotency,
                chat_events,
                delegation_events,
                supplements,
            )
        };
        let before = table_counts(&store);

        let low_auth = || {
            Some(BearerControlAuth {
                token_id: "tok_bind_low",
                capabilities: vec![crate::token::Capability::WriteSessions],
            })
        };
        let high_auth = || {
            Some(BearerControlAuth {
                token_id: "tok_bind_high",
                capabilities: vec![crate::token::Capability::WriteSessions],
            })
        };

        // Files request: low-privilege tokens get 403 scope, high-privilege get
        // the existing 409 conflict for mapped-request and fingerprint branches.
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-file-key",
                "fp-B",
                &plain_request.request_id,
                10,
                low_auth(),
            ),
            Err(StoreError::TokenScopeExceeded)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-file-key",
                "fp-A",
                &plain_request.request_id,
                10,
                low_auth(),
            ),
            Err(StoreError::TokenScopeExceeded)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-file-key",
                "fp-B",
                &files_request.request_id,
                10,
                low_auth(),
            ),
            Err(StoreError::TokenScopeExceeded)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-file-key",
                "fp-B",
                &plain_request.request_id,
                10,
                high_auth(),
            ),
            Err(StoreError::IdempotencyConflict)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-file-key",
                "fp-A",
                &plain_request.request_id,
                10,
                high_auth(),
            ),
            Err(StoreError::IdempotencyConflict)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-file-key",
                "fp-B",
                &files_request.request_id,
                10,
                high_auth(),
            ),
            Err(StoreError::IdempotencyConflict)
        ));

        // Bot request: same live Bot-scope recheck on both conflict branches.
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-bot-key",
                "fp-B",
                &plain_request.request_id,
                11,
                low_auth(),
            ),
            Err(StoreError::TokenScopeExceeded)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-bot-key",
                "fp-A",
                &plain_request.request_id,
                11,
                low_auth(),
            ),
            Err(StoreError::TokenScopeExceeded)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-bot-key",
                "fp-B",
                &bot_request.request_id,
                11,
                low_auth(),
            ),
            Err(StoreError::TokenScopeExceeded)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-bot-key",
                "fp-B",
                &plain_request.request_id,
                11,
                high_auth(),
            ),
            Err(StoreError::IdempotencyConflict)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-bot-key",
                "fp-A",
                &plain_request.request_id,
                11,
                high_auth(),
            ),
            Err(StoreError::IdempotencyConflict)
        ));

        // A mapped request with no Files/Bot resources still yields 409 for
        // every token that passes the bearer baseline check.
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-plain-key",
                "fp-A",
                &files_request.request_id,
                12,
                low_auth(),
            ),
            Err(StoreError::IdempotencyConflict)
        ));
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-plain-key",
                "fp-B",
                &plain_request.request_id,
                12,
                high_auth(),
            ),
            Err(StoreError::IdempotencyConflict)
        ));

        // Revoked tokens remain unauthenticated on the conflict branch.
        assert!(matches!(
            store.bind_chat_idempotency(
                1,
                "bind-file-key",
                "fp-B",
                &plain_request.request_id,
                13,
                Some(BearerControlAuth {
                    token_id: "tok_bind_revoked",
                    capabilities: vec![crate::token::Capability::WriteSessions],
                }),
            ),
            Err(StoreError::TokenNotFound)
        ));

        // Same request + same fingerprint stays idempotently successful.
        store
            .bind_chat_idempotency(
                1,
                "bind-file-key",
                "fp-A",
                &files_request.request_id,
                14,
                high_auth(),
            )
            .unwrap();
        store
            .bind_chat_idempotency(
                1,
                "bind-bot-key",
                "fp-A",
                &bot_request.request_id,
                14,
                high_auth(),
            )
            .unwrap();
        store
            .bind_chat_idempotency(
                1,
                "bind-plain-key",
                "fp-A",
                &plain_request.request_id,
                14,
                None,
            )
            .unwrap();

        assert_eq!(table_counts(&store), before);
        assert_eq!(
            store
                .find_chat_idempotency_for_account(1, "bind-file-key")
                .unwrap()
                .unwrap()
                .1,
            files_request.request_id
        );
        assert_eq!(
            store
                .find_chat_idempotency_for_account(1, "bind-bot-key")
                .unwrap()
                .unwrap()
                .1,
            bot_request.request_id
        );
    }
}
