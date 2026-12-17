use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

/// Current Clowder database schema version stored in SQLite `user_version`.
pub const SCHEMA_VERSION: i64 = 1;

const SCHEMA_SQL: &str = "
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

#[derive(Debug)]
pub enum StoreError {
    AlreadyInitialized,
    Uninitialized,
    UnsupportedSchema(i64),
    ForeignObjects,
    InvalidSchema,
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyInitialized => f.write_str("database already has an account"),
            Self::Uninitialized => f.write_str("database is not initialized"),
            Self::UnsupportedSchema(found) => {
                write!(
                    f,
                    "unsupported database schema version {found} (expected {SCHEMA_VERSION})"
                )
            }
            Self::ForeignObjects => f.write_str("database contains non-Clowder objects"),
            Self::InvalidSchema => f.write_str("database schema does not match Clowder"),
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

/// Operator-facing message for a current-version header whose schema is not Clowder's.
pub fn invalid_schema_message(path: &Path) -> String {
    format!(
        "拒绝打开数据库 {}：schema 版本为 {SCHEMA_VERSION}，但表结构与 Clowder 不匹配，无法识别为当前版本的 Clowder 数据库。现有数据库文件、表和权限保持不变；请确认 --database 指向 Clowder 数据库。",
        path.display()
    )
}

/// Operator-facing message for databases whose schema version is not the current one.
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

    fn validate_clowder_schema(conn: &Connection) -> Result<(), StoreError> {
        let extra: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_schema
             WHERE name NOT GLOB 'sqlite_*'
               AND name NOT IN ('accounts', 'login_sessions', 'environments', 'idx_login_sessions_account')",
            [],
            |row| row.get(0),
        )?;
        if extra > 0 {
            return Err(StoreError::InvalidSchema);
        }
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

        let mut fk_stmt = conn.prepare("PRAGMA foreign_key_list(\"login_sessions\")")?;
        let fks = fk_stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if fks.len() != 1
            || fks[0].0 != "accounts"
            || fks[0].1 != "account_id"
            || fks[0].2 != "id"
            || !fks[0].3.eq_ignore_ascii_case("CASCADE")
        {
            return Err(StoreError::InvalidSchema);
        }

        if !Self::has_index(conn, "accounts", &["username"], Some(true))?
            || !Self::has_index(conn, "login_sessions", &["token_hash"], Some(true))?
            || !Self::has_index(conn, "login_sessions", &["account_id"], Some(false))?
        {
            return Err(StoreError::InvalidSchema);
        }
        let named_index: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_schema
             WHERE type = 'index' AND tbl_name = 'login_sessions'
               AND name = 'idx_login_sessions_account'",
            [],
            |row| row.get(0),
        )?;
        if named_index != 1 {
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

    /// Open or create a database for local first-run initialization.
    ///
    /// The schema version is written only when initializing a fresh database
    /// (`user_version = 0` with no user objects), inside the same IMMEDIATE
    /// transaction that creates the schema. Existing current-version databases
    /// are validated and never rewritten; unsupported headers are rejected.
    pub fn open_for_init(path: &Path) -> Result<(Self, bool), StoreError> {
        let mut conn = Self::connect(path, true)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = Self::schema_version(&tx)?;
        let freshly_initialized = match current {
            0 => {
                if Self::has_user_objects(&tx)? {
                    return Err(StoreError::ForeignObjects);
                }
                tx.execute_batch(SCHEMA_SQL)?;
                tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
                tx.commit()?;
                true
            }
            SCHEMA_VERSION => {
                Self::validate_clowder_schema(&tx)?;
                tx.commit()?;
                false
            }
            other => return Err(StoreError::UnsupportedSchema(other)),
        };
        Ok((
            Self {
                conn: Mutex::new(conn),
            },
            freshly_initialized,
        ))
    }

    /// Open an existing initialized database for serving; never creates, migrates or
    /// rewrites the schema header on any success or failure path.
    pub fn open_initialized(path: &Path) -> Result<Self, StoreError> {
        if !path.exists() {
            return Err(StoreError::Uninitialized);
        }
        let conn = Self::connect(path, false)?;
        let version = Self::schema_version(&conn)?;
        match version {
            0 => return Err(StoreError::Uninitialized),
            SCHEMA_VERSION => Self::validate_clowder_schema(&conn)?,
            other => return Err(StoreError::UnsupportedSchema(other)),
        }
        let store = Self {
            conn: Mutex::new(conn),
        };
        if !store.has_any_account()? {
            return Err(StoreError::Uninitialized);
        }
        Ok(store)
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
}
