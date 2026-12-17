use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

/// Current Clowder database schema version stored in SQLite `user_version`.
///
/// Version 2 is the single current schema: it contains the accounts, login
/// sessions, environments, environment identities, pairing invitations and
/// their indexes. Databases with any other version are rejected as-is; there
/// is no migration or rollback path between schema versions.
pub const SCHEMA_VERSION: i64 = 2;

const V1_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS accounts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        username TEXT NOT NULL UNIQUE,
        password_hash TEXT NOT NULL,
        created_at INTEGER NOT NULL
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
        "拒绝打开数据库 {}：检测到 SQLite WAL 模式（主文件 header 的读写版本为 WAL，或存在相邻 -wal/-shm 文件）。当前 Clowder Server 只支持默认回滚日志模式的 SQLite 数据库，不支持 WAL 模式；现有数据库文件、WAL 侧车与权限保持不变，请使用尚不存在的新路径重新运行 clowder-server init 创建新数据库。",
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
    if found > SCHEMA_VERSION {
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

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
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

    fn validate_v2_schema(conn: &Connection) -> Result<(), StoreError> {
        Self::check_objects(
            conn,
            &[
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
            ],
        )?;
        Self::validate_core_schema(conn)?;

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
        Ok(())
    }

    fn check_table(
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

    fn check_foreign_keys(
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
                tx.execute_batch(V1_SCHEMA_SQL)?;
                tx.execute_batch(V2_SCHEMA_SQL)?;
                tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
                Self::validate_v2_schema(&tx)?;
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
                Self::validate_v2_schema(conn)?;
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
            SCHEMA_VERSION => Self::validate_v2_schema(conn)?,
            other => return Err(StoreError::UnsupportedSchema(other)),
        }
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))?;
        if count == 0 {
            return Err(StoreError::Uninitialized);
        }
        Ok(())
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
}
