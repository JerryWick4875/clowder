mod common;

use std::path::Path;
use std::time::Duration;

use common::*;
use futures_util::SinkExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const V1_SCHEMA_SQL: &str = "
    CREATE TABLE accounts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        username TEXT NOT NULL UNIQUE,
        password_hash TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE login_sessions (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        token_hash BLOB NOT NULL UNIQUE,
        account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        csrf_token TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL
    );
    CREATE INDEX idx_login_sessions_account
        ON login_sessions(account_id);
    CREATE TABLE environments (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );
    PRAGMA user_version = 1;
";

async fn browser_post(
    server: &TestServer,
    client: &reqwest::Client,
    path: &str,
    cookie: Option<&str>,
    csrf: Option<&str>,
    origin: Option<&str>,
) -> reqwest::Response {
    let mut request = client.post(server.url(path));
    if let Some(cookie) = cookie {
        request = request.header("Cookie", cookie);
    }
    if let Some(csrf) = csrf {
        request = request.header("X-CSRF-Token", csrf);
    }
    if let Some(origin) = origin {
        request = request.header("Origin", origin);
    }
    request.send().await.unwrap()
}

async fn browser_get(
    server: &TestServer,
    client: &reqwest::Client,
    path: &str,
    cookie: Option<&str>,
) -> reqwest::Response {
    let mut request = client.get(server.url(path));
    if let Some(cookie) = cookie {
        request = request.header("Cookie", cookie);
    }
    request.send().await.unwrap()
}

async fn create_invitation(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
) -> (String, String, Value) {
    let response = browser_post(
        server,
        client,
        "/api/pairing/invitations",
        Some(cookie),
        Some(csrf),
        Some(&server.origin()),
    )
    .await;
    assert_eq!(response.status(), 201);
    let body: Value = response.json().await.unwrap();
    let id = body["invitation"]["id"].as_str().unwrap().to_owned();
    let code = body["code"].as_str().unwrap().to_owned();
    assert!(code.len() >= 40, "invitation code must be random 256-bit");
    assert_eq!(body["invitation"]["status"], json!("pending"));
    (id, code, body)
}

async fn daemon_post(
    server: &TestServer,
    client: &reqwest::Client,
    path: &str,
    payload: Value,
) -> reqwest::Response {
    client
        .post(server.url(path))
        .json(&payload)
        .send()
        .await
        .unwrap()
}

async fn claim(
    server: &TestServer,
    client: &reqwest::Client,
    code: &str,
    device: &str,
    account: &str,
) -> reqwest::Response {
    daemon_post(
        server,
        client,
        "/api/daemon/pairing/claim",
        json!({ "invite": code, "device_name": device, "system_account": account }),
    )
    .await
}

async fn approve(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    id: &str,
) -> reqwest::Response {
    browser_post(
        server,
        client,
        &format!("/api/pairing/{id}/approve"),
        Some(cookie),
        Some(csrf),
        Some(&server.origin()),
    )
    .await
}

async fn reject(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    id: &str,
) -> reqwest::Response {
    browser_post(
        server,
        client,
        &format!("/api/pairing/{id}/reject"),
        Some(cookie),
        Some(csrf),
        Some(&server.origin()),
    )
    .await
}

async fn revoke(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    id: &str,
) -> reqwest::Response {
    browser_post(
        server,
        client,
        &format!("/api/environments/{id}/revoke"),
        Some(cookie),
        Some(csrf),
        Some(&server.origin()),
    )
    .await
}

async fn complete(
    server: &TestServer,
    client: &reqwest::Client,
    claim_credential: &str,
) -> reqwest::Response {
    daemon_post(
        server,
        client,
        "/api/daemon/pairing/complete",
        json!({ "claim_credential": claim_credential }),
    )
    .await
}

async fn daemon_status(
    server: &TestServer,
    client: &reqwest::Client,
    claim_credential: &str,
) -> reqwest::Response {
    daemon_post(
        server,
        client,
        "/api/daemon/pairing/status",
        json!({ "claim_credential": claim_credential }),
    )
    .await
}

async fn claim_ok(
    server: &TestServer,
    client: &reqwest::Client,
    code: &str,
    device: &str,
    account: &str,
) -> String {
    let claimed = claim(server, client, code, device, account).await;
    assert_eq!(claimed.status(), 200);
    let body: Value = claimed.json().await.unwrap();
    assert_eq!(body["status"], json!("claimed"));
    let credential = body["claim_credential"].as_str().unwrap().to_owned();
    assert!(
        credential.len() >= 40,
        "claim credential must be random 256-bit"
    );
    assert_ne!(credential, code);
    credential
}

async fn pair_with_daemon(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    device: &str,
    account: &str,
) -> (String, String, String) {
    let (id, code, _) = create_invitation(server, client, cookie, csrf).await;
    let claim_credential = claim_ok(server, client, &code, device, account).await;
    let approved = approve(server, client, cookie, csrf, &id).await;
    assert_eq!(approved.status(), 200);
    let completed = complete(server, client, &claim_credential).await;
    assert_eq!(completed.status(), 200);
    let body: Value = completed.json().await.unwrap();
    assert_eq!(body["device_name"], json!(device));
    assert_eq!(body["system_account"], json!(account));
    (
        id,
        body["environment_id"].as_str().unwrap().to_owned(),
        body["credential"].as_str().unwrap().to_owned(),
    )
}

async fn list_environments(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
) -> Vec<Value> {
    let response = browser_get(server, client, "/api/environments", Some(cookie)).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    body["environments"].as_array().unwrap().clone()
}

async fn list_invitations(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
) -> Vec<Value> {
    let response = browser_get(server, client, "/api/pairing", Some(cookie)).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    body["invitations"].as_array().unwrap().clone()
}

async fn schedulability(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    id: &str,
) -> (reqwest::StatusCode, Value) {
    let response = browser_get(
        server,
        client,
        &format!("/api/environments/{id}/schedulability"),
        Some(cookie),
    )
    .await;
    let status = response.status();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

type WsResult = (
    WsStream,
    tokio_tungstenite::tungstenite::handshake::client::Response,
);

async fn daemon_ws_connect(
    server: &TestServer,
    ca_der: &rustls::pki_types::CertificateDer<'static>,
    credential: Option<&str>,
) -> Result<WsResult, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = format!("wss://{}/api/daemon/ws", server.addr);
    let mut request = url.into_client_request().unwrap();
    if let Some(credential) = credential {
        request.headers_mut().insert(
            "Authorization",
            tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!(
                "Bearer {credential}"
            ))
            .unwrap(),
        );
    }
    let config = rustls_client_config(ca_der);
    let connector = tokio_tungstenite::Connector::Rustls(config);
    tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector)).await
}

async fn ws_expect_type(stream: &mut WsStream, expected: &str) -> Value {
    loop {
        let value = ws_receive_json(stream).await;
        if value["type"] == json!(expected) {
            return value;
        }
    }
}

fn assert_db_lacks(db: &Path, secret: &str, category: &str) {
    let bytes = std::fs::read(db).unwrap();
    assert!(
        !bytes
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()),
        "raw {category} must not be persisted in SQLite"
    );
    let mut sidecar = db.as_os_str().to_os_string();
    sidecar.push(".pairing");
    assert!(
        !Path::new(&sidecar).exists(),
        "single-database mode must not create a .pairing sidecar"
    );
}

fn create_v1_database(db: &Path, password: &str, session_token: &str) {
    let hash = clowder_server::auth::hash_password(password).unwrap();
    let token_hash = clowder_server::auth::hash_token(session_token);
    let now = clowder_server::auth::now_unix_secs();
    let conn = Connection::open(db).unwrap();
    conn.execute_batch(V1_SCHEMA_SQL).unwrap();
    conn.execute(
        "INSERT INTO accounts (username, password_hash, created_at) VALUES ('alice', ?1, ?2)",
        rusqlite::params![hash, now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO login_sessions (token_hash, account_id, csrf_token, created_at, expires_at)
         VALUES (?1, 1, 'legacy-csrf', ?2, ?3)",
        rusqlite::params![token_hash.as_slice(), now, now + 3600],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO environments (id, name, created_at) VALUES ('legacy-env', 'Legacy device', 1)",
        [],
    )
    .unwrap();
}

fn run_init_process(db: &Path, username: &str, password: &str) -> std::process::Output {
    use std::io::Write;
    let mut child = std::process::Command::new(BIN)
        .args([
            "init",
            "--database",
            db.to_str().unwrap(),
            "--username",
            username,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(password.as_bytes());
    child.wait_with_output().unwrap()
}

fn run_serve_process(db: &Path, cert: &Path, key: &Path, web: &Path) -> std::process::Output {
    std::process::Command::new(BIN)
        .args([
            "serve",
            "--database",
            db.to_str().unwrap(),
            "--port",
            "0",
            "--cert",
            cert.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "--web-dir",
            web.to_str().unwrap(),
        ])
        .output()
        .unwrap()
}

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn current_v12_schema_is_created_by_init_with_auth_chat_token_tables_indexes_and_no_sidecar()
{
    let fixture = Fixture::new();
    let db = &fixture.db;
    #[cfg(unix)]
    assert_eq!(file_mode(db), 0o600, "fresh database must be private 0600");

    let (version, tables, indexes) = {
        let conn = Connection::open(db).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_schema
                 WHERE type = 'table' AND name NOT GLOB 'sqlite_*' ORDER BY name",
            )
            .unwrap();
        let tables = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_schema
                 WHERE type = 'index' AND name NOT GLOB 'sqlite_*' ORDER BY name",
            )
            .unwrap();
        let indexes = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let has_claim_token: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('pairing_invitations')
                 WHERE name IN ('claim_token_hash', 'claim_token_issued_at')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(has_claim_token, 2);
        (version, tables, indexes)
    };
    assert_eq!(version, 12);
    assert_eq!(
        tables,
        vec![
            "accounts",
            "bot_memory",
            "bot_reminders",
            "bots",
            "cancel_operation_targets",
            "cancel_operations",
            "chat_events",
            "chat_idempotency",
            "chat_interactions",
            "chat_requests",
            "chat_session_recovery",
            "chat_sessions",
            "delegation_events",
            "delegations",
            "development_requests",
            "device_codes",
            "environment_identities",
            "environments",
            "external_tokens",
            "login_sessions",
            "pairing_invitations",
            "queued_supplements",
            "session_organization",
        ]
    );
    assert_eq!(
        indexes,
        vec![
            "active_branch",
            "active_worktree",
            "current_task",
            "current_ticket",
            "idx_bots_account",
            "idx_bots_account_name",
            "idx_cancel_operation_targets_delegation",
            "idx_cancel_operations_idem",
            "idx_cancel_operations_root",
            "idx_cancel_operations_target",
            "idx_chat_events_session_daemon_seq",
            "idx_chat_events_session_event_id",
            "idx_chat_idempotency_account",
            "idx_chat_idempotency_request",
            "idx_chat_interactions_session_state",
            "idx_chat_requests_session",
            "idx_chat_sessions_account",
            "idx_chat_sessions_bot",
            "idx_delegation_events_daemon_seq",
            "idx_delegation_events_event_id",
            "idx_delegations_account_parent",
            "idx_delegations_account_root",
            "idx_delegations_child_session",
            "idx_delegations_idempotency",
            "idx_delegations_parent_delegation",
            "idx_delegations_result_event_id",
            "idx_delegations_target_env_state",
            "idx_device_codes_expires",
            "idx_environment_identities_credential",
            "idx_external_tokens_account",
            "idx_login_sessions_account",
            "idx_pairing_invitations_claim_token",
            "idx_pairing_invitations_created",
            "idx_pairing_invitations_token",
            "idx_queued_supplements_child_session",
            "idx_queued_supplements_fifo",
            "idx_queued_supplements_idem",
            "idx_queued_supplements_materialized_request",
            "idx_queued_supplements_state",
        ]
    );
    assert!(!fixture.dir.path().join("clowder.db.pairing").exists());

    // The same single file holds both auth and pairing state during serving.
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (_, env_id, credential) = pair_with_daemon(
        &server,
        &client,
        &cookie,
        &csrf,
        "single-db-device",
        "single-db-account",
    )
    .await;
    let environments = list_environments(&server, &client, &cookie).await;
    assert_eq!(environments.len(), 1);
    assert_eq!(environments[0]["id"], json!(env_id));
    assert_db_lacks(db, &credential, "daemon credential");

    let conn = Connection::open(db).unwrap();
    let accounts: i64 = conn
        .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
        .unwrap();
    let identities: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM environment_identities WHERE environment_id = ?1",
            [&env_id],
            |row| row.get(0),
        )
        .unwrap();
    let consumed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pairing_invitations WHERE status = 'consumed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let sessions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM login_sessions WHERE account_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(accounts, 1);
    assert_eq!(identities, 1);
    assert_eq!(consumed, 1);
    assert!(sessions >= 1);
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 12);
    drop(conn);
    assert!(!fixture.dir.path().join("clowder.db.pairing").exists());
}

#[tokio::test]
async fn old_v1_database_is_rejected_by_serve_and_init_without_rewrite_or_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let (_ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);

    let db = dir.path().join("legacy-v1.db");
    let legacy_token = "legacy-session-token-0123456789abcdefghijklmnopqrstuvwxyz";
    create_v1_database(&db, "correct horse battery", legacy_token);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let bytes_before = std::fs::read(&db).unwrap();
    #[cfg(unix)]
    let mode_before = file_mode(&db);

    let output = run_serve_process(&db, &cert, &key, &web);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("拒绝") && stderr.contains("版本") && stderr.contains("1"),
        "serve stderr: {stderr}"
    );
    assert!(!stderr.contains("listening on"));
    assert_eq!(std::fs::read(&db).unwrap(), bytes_before);
    #[cfg(unix)]
    assert_eq!(file_mode(&db), mode_before);
    assert!(!dir.path().join("legacy-v1.db.pairing").exists());

    let output = run_init_process(&db, "bob", "another valid password\n");
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("拒绝") && stderr.contains("版本") && stderr.contains("保持不变"),
        "init stderr: {stderr}"
    );
    assert!(!stderr.contains("已初始化"));
    assert_eq!(std::fs::read(&db).unwrap(), bytes_before);
    #[cfg(unix)]
    assert_eq!(file_mode(&db), mode_before);
    assert!(!dir.path().join("legacy-v1.db.pairing").exists());

    let conn = Connection::open(&db).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1, "old database header must stay unchanged");
    let accounts: i64 = conn
        .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(accounts, 1);
    let bob: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM accounts WHERE username = 'bob'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(bob, 0);
    let legacy_env: String = conn
        .query_row(
            "SELECT name FROM environments WHERE id = 'legacy-env'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_env, "Legacy device");
    let extra_tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema
             WHERE type = 'table'
               AND name IN ('pairing_invitations', 'environment_identities', 'pairing_meta')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(extra_tables, 0, "old database must not be migrated");
}

#[tokio::test]
async fn foreign_malformed_and_unsafe_database_paths_are_rejected_without_writing_or_chmod() {
    let dir = tempfile::tempdir().unwrap();
    let (_ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);

    // Unrelated SQLite database (user_version 0) is rejected untouched.
    let foreign = dir.path().join("foreign.db");
    {
        let conn = Connection::open(&foreign).unwrap();
        conn.execute_batch(
            "CREATE TABLE keep_me (id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO keep_me (note) VALUES ('untouched');",
        )
        .unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&foreign, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let foreign_before = std::fs::read(&foreign).unwrap();
    #[cfg(unix)]
    let foreign_mode = file_mode(&foreign);
    let output = run_serve_process(&foreign, &cert, &key, &web);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("拒绝"), "stderr: {stderr}");
    assert_eq!(std::fs::read(&foreign).unwrap(), foreign_before);
    #[cfg(unix)]
    assert_eq!(file_mode(&foreign), foreign_mode);
    assert!(!dir.path().join("foreign.db.pairing").exists());

    // Current version header with a non-Clowder schema is rejected untouched.
    let malformed = dir.path().join("malformed-v2.db");
    {
        let conn = Connection::open(&malformed).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id INTEGER PRIMARY KEY, username TEXT);
             INSERT INTO accounts (id, username) VALUES (1, 'keep');
             PRAGMA user_version = 12;",
        )
        .unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&malformed, std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    let malformed_before = std::fs::read(&malformed).unwrap();
    #[cfg(unix)]
    let malformed_mode = file_mode(&malformed);
    let output = run_serve_process(&malformed, &cert, &key, &web);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("拒绝") && stderr.contains("不匹配"),
        "stderr: {stderr}"
    );
    assert_eq!(std::fs::read(&malformed).unwrap(), malformed_before);
    #[cfg(unix)]
    assert_eq!(file_mode(&malformed), malformed_mode);
    assert!(!dir.path().join("malformed-v2.db.pairing").exists());

    let output = run_init_process(&malformed, "bob", "another valid password\n");
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("拒绝"), "stderr: {stderr}");
    assert_eq!(std::fs::read(&malformed).unwrap(), malformed_before);
    #[cfg(unix)]
    assert_eq!(file_mode(&malformed), malformed_mode);

    // A directory is not a database file.
    let directory = dir.path().join("database-dir");
    std::fs::create_dir_all(&directory).unwrap();
    let output = run_serve_process(&directory, &cert, &key, &web);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("拒绝"), "stderr: {stderr}");
    assert!(directory.is_dir());
    assert!(!dir.path().join("database-dir.pairing").exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // A symlinked database path is rejected without touching its target.
        let target = dir.path().join("target.db");
        init_account(&target, "alice", "correct horse battery");
        let target_before = std::fs::read(&target).unwrap();
        let target_mode = file_mode(&target);
        let link = dir.path().join("linked.db");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let output = run_serve_process(&link, &cert, &key, &web);
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("拒绝") && stderr.contains("符号链接"),
            "stderr: {stderr}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), target_before);
        assert_eq!(file_mode(&target), target_mode);
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!dir.path().join("linked.db.pairing").exists());

        let output = run_init_process(&link, "bob", "another valid password\n");
        assert_ne!(output.status.code(), Some(0));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("拒绝"), "stderr: {stderr}");
        assert_eq!(std::fs::read(&target).unwrap(), target_before);
        assert_eq!(file_mode(&target), target_mode);
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[tokio::test]
async fn browser_pairing_mutations_require_session_origin_and_csrf() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();

    // Unauthenticated access denies by default, including new paths.
    for (method, path) in [
        ("GET", "/api/pairing"),
        ("POST", "/api/pairing/invitations"),
        ("POST", "/api/pairing/inv_x/approve"),
        ("POST", "/api/pairing/inv_x/reject"),
        ("POST", "/api/environments/env_x/revoke"),
        ("GET", "/api/environments/env_x/schedulability"),
    ] {
        let response = if method == "GET" {
            browser_get(&server, &client, path, None).await
        } else {
            browser_post(&server, &client, path, None, None, Some(&server.origin())).await
        };
        assert_eq!(response.status(), 401, "{method} {path}");
    }

    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    // GET listing requires only a session.
    assert_eq!(
        browser_get(&server, &client, "/api/pairing", Some(&cookie))
            .await
            .status(),
        200
    );
    // Mutations reject missing/cross origin and missing/wrong CSRF.
    for (path, origin, provided_csrf) in [
        ("/api/pairing/invitations", None, Some(csrf.as_str())),
        (
            "/api/pairing/invitations",
            Some("https://evil.example"),
            Some(csrf.as_str()),
        ),
        (
            "/api/pairing/invitations",
            Some(server.origin().as_str()),
            None,
        ),
        (
            "/api/pairing/invitations",
            Some(server.origin().as_str()),
            Some("wrong-csrf"),
        ),
        ("/api/pairing/inv_x/approve", None, Some(csrf.as_str())),
        (
            "/api/pairing/inv_x/reject",
            Some(server.origin().as_str()),
            None,
        ),
        ("/api/environments/env_x/revoke", None, Some(csrf.as_str())),
    ] {
        let response =
            browser_post(&server, &client, path, Some(&cookie), provided_csrf, origin).await;
        assert_eq!(
            response.status(),
            403,
            "path={path} origin={origin:?} csrf={provided_csrf:?}"
        );
    }
    // None of those failed calls may create an invitation.
    assert!(list_invitations(&server, &client, &cookie).await.is_empty());
}

#[tokio::test]
async fn invitation_is_claimed_verified_approved_then_consumed_once() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let (inv_id, code, _) = create_invitation(&server, &client, &cookie, &csrf).await;
    assert_db_lacks(&fixture.db, &code, "invitation code");

    // Before a daemon claims it, nothing can be approved and no scheduling target exists.
    assert!(
        list_environments(&server, &client, &cookie)
            .await
            .is_empty()
    );
    assert_eq!(
        approve(&server, &client, &cookie, &csrf, &inv_id)
            .await
            .status(),
        409
    );
    let (status, _) = schedulability(&server, &client, &cookie, "inv_inv").await;
    assert_eq!(status, 404);

    // Daemon claim reserves the invitation and returns an independent one-time
    // claim credential only to the accepted requester.
    let claimed = claim(&server, &client, &code, "workstation", "alice").await;
    assert_eq!(claimed.status(), 200);
    let claimed_body: Value = claimed.json().await.unwrap();
    assert_eq!(claimed_body["status"], json!("claimed"));
    let claim_credential = claimed_body["claim_credential"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(claim_credential.len() >= 40);
    assert_ne!(claim_credential, code);
    assert_db_lacks(&fixture.db, &claim_credential, "claim credential");
    let invitations = list_invitations(&server, &client, &cookie).await;
    let candidate = invitations
        .iter()
        .find(|item| item["id"] == json!(inv_id))
        .unwrap();
    assert_eq!(candidate["status"], json!("claimed"));
    assert_eq!(candidate["device_name"], json!("workstation"));
    assert_eq!(candidate["system_account"], json!("alice"));
    assert!(
        candidate.get("code").is_none(),
        "listing must never return invitation code"
    );

    // Pending/claimed invitations grant no environment and no scheduling permission.
    assert!(
        list_environments(&server, &client, &cookie)
            .await
            .is_empty()
    );

    // Approval records the decision; the environment and credential are only issued at completion.
    let approved = approve(&server, &client, &cookie, &csrf, &inv_id).await;
    assert_eq!(approved.status(), 200);
    assert_eq!(
        approved.json::<Value>().await.unwrap()["invitation"]["status"],
        json!("approved")
    );
    assert!(
        list_environments(&server, &client, &cookie)
            .await
            .is_empty()
    );
    let status = daemon_status(&server, &client, &claim_credential).await;
    assert_eq!(status.status(), 200);
    assert_eq!(
        status.json::<Value>().await.unwrap(),
        json!({ "status": "approved" })
    );

    // The original invitation code cannot be used for status or completion.
    let by_invite = daemon_post(
        &server,
        &client,
        "/api/daemon/pairing/status",
        json!({ "invite": code }),
    )
    .await;
    assert_eq!(by_invite.status(), 400);
    let by_invite = daemon_post(
        &server,
        &client,
        "/api/daemon/pairing/complete",
        json!({ "invite": code }),
    )
    .await;
    assert_eq!(by_invite.status(), 400);
    let wrong_claim =
        daemon_status(&server, &client, "wrong-claim-credential-0123456789abcdef").await;
    assert_eq!(wrong_claim.status(), 404);

    let completed = complete(&server, &client, &claim_credential).await;
    assert_eq!(completed.status(), 200);
    let completed_body: Value = completed.json().await.unwrap();
    let env_id = completed_body["environment_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let credential = completed_body["credential"].as_str().unwrap().to_owned();
    assert!(credential.len() >= 40);
    assert_ne!(credential, code);
    assert_db_lacks(&fixture.db, &credential, "daemon credential");
    assert_db_lacks(&fixture.db, &code, "invitation code");

    // The invitation and credential delivery are strictly single-use.
    assert_eq!(
        complete(&server, &client, &claim_credential).await.status(),
        409
    );
    assert_eq!(
        claim(&server, &client, &code, "other", "bob")
            .await
            .status(),
        409
    );
    assert_eq!(
        approve(&server, &client, &cookie, &csrf, &inv_id)
            .await
            .status(),
        409
    );
    assert_eq!(
        daemon_status(&server, &client, &claim_credential)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({ "status": "consumed" })
    );

    // The environment exists with stable id and is offline (never connected) until WSS connects.
    let listed = list_environments(&server, &client, &cookie).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], json!(env_id));
    assert_eq!(listed[0]["device_name"], json!("workstation"));
    assert_eq!(listed[0]["system_account"], json!("alice"));
    assert_eq!(listed[0]["status"], json!("offline"));
    assert_eq!(listed[0]["schedulable"], json!(false));
    let (sched_status, sched_body) = schedulability(&server, &client, &cookie, &env_id).await;
    assert_eq!(sched_status, 200);
    assert_eq!(sched_body["schedulable"], json!(false));
    assert_eq!(sched_body["status"], json!("offline"));

    // Connect over WSS with the issued credential.
    let (mut daemon_ws, _) = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential))
        .await
        .unwrap();
    let ready = ws_receive_json(&mut daemon_ws).await;
    assert_eq!(ready["type"], json!("daemon_ready"));
    assert_eq!(ready["protocol"], json!(1));
    assert_eq!(ready["environment_id"], json!(env_id));

    let online = list_environments(&server, &client, &cookie).await;
    assert_eq!(online[0]["status"], json!("online"));
    assert_eq!(online[0]["schedulable"], json!(true));
    let (_, sched_body) = schedulability(&server, &client, &cookie, &env_id).await;
    assert_eq!(sched_body["schedulable"], json!(true));
    assert_eq!(sched_body["status"], json!("online"));

    // Closing the active socket marks the environment offline and non-schedulable.
    daemon_ws.close(None).await.unwrap();
    let offline = wait_for_environment_status(
        &server,
        &client,
        &cookie,
        &env_id,
        "offline",
        Duration::from_secs(3),
    )
    .await;
    assert_eq!(offline["schedulable"], json!(false));
    let (_, sched_body) = schedulability(&server, &client, &cookie, &env_id).await;
    assert_eq!(sched_body["schedulable"], json!(false));
}

fn expire_pairing_invitation(db: &Path, id: &str) {
    let conn = Connection::open(db).unwrap();
    let changed = conn
        .execute(
            "UPDATE pairing_invitations SET expires_at = 0 WHERE id = ?1",
            rusqlite::params![id],
        )
        .unwrap();
    assert_eq!(changed, 1, "invitation {id} must exist to be expired");
}

async fn wait_for_environment_status(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    env_id: &str,
    expected: &str,
    timeout: Duration,
) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let listed = list_environments(server, client, cookie).await;
        if let Some(found) = listed.iter().find(|item| item["id"] == json!(env_id))
            && found["status"] == json!(expected)
        {
            return found.clone();
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("environment {env_id} did not reach status {expected}: {listed:?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn rejected_expired_and_raced_invitations_never_grant_environment_or_scheduling() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    // Rejected candidate cannot later be approved or completed.
    let (reject_id, reject_code, _) = create_invitation(&server, &client, &cookie, &csrf).await;
    let reject_claim = claim_ok(&server, &client, &reject_code, "rejected-device", "alice").await;
    assert_eq!(
        reject(&server, &client, &cookie, &csrf, &reject_id)
            .await
            .status(),
        200
    );
    assert_eq!(
        approve(&server, &client, &cookie, &csrf, &reject_id)
            .await
            .status(),
        409
    );
    assert_eq!(
        complete(&server, &client, &reject_claim).await.status(),
        409
    );
    assert_eq!(
        daemon_status(&server, &client, &reject_claim)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({ "status": "rejected" })
    );
    assert!(
        list_environments(&server, &client, &cookie)
            .await
            .is_empty()
    );

    // Concurrent claims: exactly one daemon can reserve an invitation.
    let (race_id, race_code, _) = create_invitation(&server, &client, &cookie, &csrf).await;
    let claim_a = claim(&server, &client, &race_code, "device-a", "alice");
    let claim_b = claim(&server, &client, &race_code, "device-b", "bob");
    let (result_a, result_b) = tokio::join!(claim_a, claim_b);
    let statuses_a = result_a.status();
    let statuses_b = result_b.status();
    assert!(
        (statuses_a == 200 && statuses_b == 409) || (statuses_a == 409 && statuses_b == 200),
        "concurrent claim statuses: {statuses_a} {statuses_b}"
    );
    let body_a: Value = result_a.json().await.unwrap();
    let body_b: Value = result_b.json().await.unwrap();
    let winner_body = if statuses_a == 200 { &body_a } else { &body_b };
    let loser_body = if statuses_a == 200 { &body_b } else { &body_a };
    assert_eq!(winner_body["status"], json!("claimed"));
    assert!(
        loser_body.get("claim_credential").is_none(),
        "losing claim must not receive a claim credential"
    );
    let race_claim = winner_body["claim_credential"].as_str().unwrap().to_owned();
    assert!(race_claim.len() >= 40);
    let invitations = list_invitations(&server, &client, &cookie).await;
    let raced = invitations
        .iter()
        .find(|item| item["id"] == json!(race_id))
        .unwrap();
    let winner_device = raced["device_name"].as_str().unwrap().to_owned();
    assert!(winner_device == "device-a" || winner_device == "device-b");
    assert_eq!(
        approve(&server, &client, &cookie, &csrf, &race_id)
            .await
            .status(),
        200
    );
    // Concurrent completion with the winner's credential: exactly one request
    // issues the single environment/credential.
    let complete_a = complete(&server, &client, &race_claim);
    let complete_b = complete(&server, &client, &race_claim);
    let (complete_a, complete_b) = tokio::join!(complete_a, complete_b);
    let codes = [complete_a.status(), complete_b.status()];
    assert_eq!(
        codes.iter().filter(|code| **code == 200).count(),
        1,
        "only one completion may succeed: {codes:?}"
    );
    assert_eq!(
        codes.iter().filter(|code| **code == 409).count(),
        1,
        "the competing completion must fail: {codes:?}"
    );
    let winner_body: Value = if complete_a.status() == 200 {
        complete_a.json().await.unwrap()
    } else {
        complete_b.json().await.unwrap()
    };
    let winner_env = winner_body["environment_id"].as_str().unwrap().to_owned();
    let listed = list_environments(&server, &client, &cookie).await;
    assert_eq!(listed.len(), 1, "only one environment may be created");
    assert_eq!(listed[0]["id"], json!(winner_env));
    assert_eq!(listed[0]["device_name"], json!(winner_device));

    // Expired invitation: claimed but not approved in time cannot create any identity.
    const EXPIRING_TTL_SECS: i64 = 600;
    let mut expiring = fixture.start_with(
        None,
        vec![(
            "CLOWDER_PAIRING_TTL_SECS".to_owned(),
            EXPIRING_TTL_SECS.to_string(),
        )],
    );
    let expiring_client = fixture.client();
    let (expiring_cookie, expiring_csrf, _) = login_ok(
        &expiring,
        &expiring_client,
        &fixture.username,
        &fixture.password,
    )
    .await;
    let (expired_id, expired_code, expired_created) = create_invitation(
        &expiring,
        &expiring_client,
        &expiring_cookie,
        &expiring_csrf,
    )
    .await;
    assert_eq!(
        expired_created["invitation"]["expires_at"]
            .as_i64()
            .unwrap()
            - expired_created["invitation"]["created_at"]
                .as_i64()
                .unwrap(),
        EXPIRING_TTL_SECS
    );
    let expired_claim = claim_ok(
        &expiring,
        &expiring_client,
        &expired_code,
        "late-device",
        "alice",
    )
    .await;
    expire_pairing_invitation(&fixture.db, &expired_id);
    assert_eq!(
        approve(
            &expiring,
            &expiring_client,
            &expiring_cookie,
            &expiring_csrf,
            &expired_id
        )
        .await
        .status(),
        409
    );
    assert_eq!(
        complete(&expiring, &expiring_client, &expired_claim)
            .await
            .status(),
        409
    );
    assert_eq!(
        daemon_status(&expiring, &expiring_client, &expired_claim)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({ "status": "expired" })
    );
    let expired_list = list_invitations(&expiring, &expiring_client, &expiring_cookie).await;
    let expired_item = expired_list
        .iter()
        .find(|item| item["id"] == json!(expired_id))
        .unwrap();
    assert_eq!(expired_item["status"], json!("expired"));
    let expiring_envs = list_environments(&expiring, &expiring_client, &expiring_cookie).await;
    assert_eq!(
        expiring_envs.len(),
        1,
        "only the earlier raced environment exists"
    );
    assert!(
        expiring_envs
            .iter()
            .all(|item| item["device_name"] != json!("late-device")),
        "expired invitation must not create an environment"
    );

    // A pending invitation cannot be claimed after expiry either.
    let (pending_id, pending_code, _) = create_invitation(
        &expiring,
        &expiring_client,
        &expiring_cookie,
        &expiring_csrf,
    )
    .await;
    expire_pairing_invitation(&fixture.db, &pending_id);
    assert_eq!(
        claim(
            &expiring,
            &expiring_client,
            &pending_code,
            "too-late",
            "alice"
        )
        .await
        .status(),
        409
    );
    let pending_list = list_invitations(&expiring, &expiring_client, &expiring_cookie).await;
    assert!(
        pending_list
            .iter()
            .all(|item| item["status"] != json!("pending") && item["status"] != json!("claimed"))
    );
    expiring.stop();
}

#[tokio::test]
async fn daemon_credentials_are_independent_revocable_and_not_browser_sessions() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let (_, same_account_device_a, credential_a) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let (_, same_account_device_b, credential_b) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "desktop", "alice").await;
    let (_, other_account_same_device, credential_c) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "bob").await;
    assert_ne!(same_account_device_a, same_account_device_b);
    assert_ne!(same_account_device_a, other_account_same_device);
    assert_ne!(credential_a, credential_b);
    assert_ne!(credential_c, credential_a);

    // Cookie sessions cannot open the daemon socket; daemon credentials cannot call browser APIs.
    let err = daemon_ws_connect(&server, &fixture.ca.ca_der, None)
        .await
        .expect_err("daemon websocket requires a credential");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }
    let err = daemon_ws_connect(&server, &fixture.ca.ca_der, Some("not-a-real-credential"))
        .await
        .expect_err("unknown credential must be rejected");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }
    assert_eq!(
        browser_get(
            &server,
            &client,
            "/api/environments",
            Some(&format!("clowder_session={credential_a}")),
        )
        .await
        .status(),
        401,
        "daemon credential must not authenticate as a browser session"
    );

    let (mut ws_a, _) = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential_a))
        .await
        .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws_a).await["type"],
        json!("daemon_ready")
    );
    let (mut ws_b, _) = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential_b))
        .await
        .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws_b).await["type"],
        json!("daemon_ready")
    );
    let (mut ws_c, _) = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential_c))
        .await
        .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws_c).await["type"],
        json!("daemon_ready")
    );

    // Revoking one identity closes only its connection and blocks only its credential.
    let revoked = revoke(&server, &client, &cookie, &csrf, &same_account_device_a).await;
    assert_eq!(revoked.status(), 200);
    ws_expect_close(&mut ws_a, 4403).await;
    let err = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential_a))
        .await
        .expect_err("revoked credential cannot reconnect");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }
    let (_, sched_a) = schedulability(&server, &client, &cookie, &same_account_device_a).await;
    assert_eq!(sched_a["schedulable"], json!(false));
    assert_eq!(sched_a["status"], json!("revoked"));

    // Other environments (including same device, different system account) stay usable.
    for (env_id, status) in [
        (&same_account_device_b, "online"),
        (&other_account_same_device, "online"),
    ] {
        let (_, sched) = schedulability(&server, &client, &cookie, env_id).await;
        assert_eq!(sched["schedulable"], json!(true), "{env_id}");
        assert_eq!(sched["status"], json!(status), "{env_id}");
    }
    ws_b.send(Message::text("ping")).await.unwrap();
    assert_eq!(ws_receive_json(&mut ws_b).await, json!({ "type": "pong" }));
    ws_c.send(Message::text("ping")).await.unwrap();
    assert_eq!(ws_receive_json(&mut ws_c).await, json!({ "type": "pong" }));

    // Revocation persists across server restart; unrevoked credentials reconnect.
    let mut server = server;
    server.stop();
    let restarted = fixture.start();
    let client = fixture.client();
    let (cookie2, _, _) = login_ok(&restarted, &client, &fixture.username, &fixture.password).await;
    let listed = list_environments(&restarted, &client, &cookie2).await;
    let a = listed
        .iter()
        .find(|item| item["id"] == json!(same_account_device_a))
        .unwrap();
    assert_eq!(a["status"], json!("revoked"));
    assert_eq!(a["schedulable"], json!(false));
    let err = daemon_ws_connect(&restarted, &fixture.ca.ca_der, Some(&credential_a))
        .await
        .expect_err("revocation must survive restart");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }
    let (mut ws_b2, _) = daemon_ws_connect(&restarted, &fixture.ca.ca_der, Some(&credential_b))
        .await
        .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws_b2).await["type"],
        json!("daemon_ready")
    );
    let (_, sched_b) = schedulability(&restarted, &client, &cookie2, &same_account_device_b).await;
    assert_eq!(sched_b["schedulable"], json!(true));
}

#[tokio::test]
async fn directory_updates_reach_two_independent_browsers_and_stale_connections_do_not_override() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = fixture.client();
    let (cookie_a, csrf_a, _) =
        login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (cookie_b, _, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let (mut browser_a, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_a),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    let (mut browser_b, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_b),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        ws_receive_json(&mut browser_a).await,
        json!({ "type": "ready" })
    );
    assert_eq!(
        ws_receive_json(&mut browser_b).await,
        json!({ "type": "ready" })
    );
    for browser in [&mut browser_a, &mut browser_b] {
        let initial = ws_receive_json(browser).await;
        assert_eq!(initial["type"], json!("directory"));
        assert_eq!(initial["environments"], json!([]));
    }

    let (_, env_id, credential) =
        pair_with_daemon(&server, &client, &cookie_a, &csrf_a, "studio", "alice").await;

    // Both browsers see the same directory snapshot after pairing (invitation create/claim/etc.
    // may broadcast intermediate directory frames first).
    let dir_a = ws_expect_type(&mut browser_a, "directory").await;
    let dir_b = ws_expect_type(&mut browser_b, "directory").await;
    let found_a = wait_browser_directory_entry(&mut browser_a, dir_a, &env_id, "offline").await;
    let found_b = wait_browser_directory_entry(&mut browser_b, dir_b, &env_id, "offline").await;
    assert_eq!(found_a["device_name"], json!("studio"));
    assert_eq!(found_a["system_account"], json!("alice"));
    assert_eq!(found_b["device_name"], json!("studio"));

    // Daemon connects; both browsers learn about online state.
    let (mut ws1, _) = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential))
        .await
        .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws1).await["type"],
        json!("daemon_ready")
    );
    let found_a = wait_browser_directory_entry_any(&mut browser_a, &env_id, "online").await;
    let found_b = wait_browser_directory_entry_any(&mut browser_b, &env_id, "online").await;
    assert_eq!(found_a["schedulable"], json!(true));
    assert_eq!(found_b["schedulable"], json!(true));

    // A second, newer connection replaces the old one. The old connection's close must not
    // overwrite the status of the newer active connection.
    let (mut ws2, _) = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential))
        .await
        .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws2).await["type"],
        json!("daemon_ready")
    );
    ws_expect_close(&mut ws1, 4409).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let (_, sched) = schedulability(&server, &client, &cookie_a, &env_id).await;
    assert_eq!(sched["schedulable"], json!(true));
    assert_eq!(sched["status"], json!("online"));
    let dir = wait_browser_directory_entry_any(&mut browser_b, &env_id, "online").await;
    assert_eq!(
        dir["schedulable"],
        json!(true),
        "stale close must keep online state"
    );

    // Closing the current connection marks offline and broadcasts to both browsers.
    ws2.close(None).await.unwrap();
    let dir_a = wait_browser_directory_entry_any(&mut browser_a, &env_id, "offline").await;
    let dir_b = wait_browser_directory_entry_any(&mut browser_b, &env_id, "offline").await;
    assert_eq!(dir_a["schedulable"], json!(false));
    assert_eq!(dir_b["schedulable"], json!(false));

    // A reconnecting browser receives a fresh directory snapshot immediately
    // after ready, without relying on a REST race.
    browser_b.close(None).await.unwrap();
    let (mut browser_b2, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_b),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        ws_receive_json(&mut browser_b2).await,
        json!({ "type": "ready" })
    );
    let reconnected_snapshot = ws_expect_type(&mut browser_b2, "directory").await;
    let reconnected =
        wait_browser_directory_entry(&mut browser_b2, reconnected_snapshot, &env_id, "offline")
            .await;
    assert_eq!(reconnected["schedulable"], json!(false));

    // Revocation updates both browsers and blocks scheduling.
    let revoked = revoke(&server, &client, &cookie_a, &csrf_a, &env_id).await;
    assert_eq!(revoked.status(), 200);
    let dir_a = wait_browser_directory_entry_any(&mut browser_a, &env_id, "revoked").await;
    let dir_b = wait_browser_directory_entry_any(&mut browser_b2, &env_id, "revoked").await;
    assert_eq!(dir_a["schedulable"], json!(false));
    assert_eq!(dir_b["schedulable"], json!(false));

    // A re-login in a fresh browser builds the same stable directory from SQLite.
    let (fresh_cookie, _, _) =
        login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let listed = list_environments(&server, &client, &fresh_cookie).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], json!(env_id));
    assert_eq!(listed[0]["status"], json!("revoked"));
    let _ = &mut server;
}

async fn wait_browser_directory_entry(
    stream: &mut WsStream,
    mut snapshot: Value,
    env_id: &str,
    expected: &str,
) -> Value {
    loop {
        if let Some(found) = snapshot["environments"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["id"] == json!(env_id)))
            .filter(|item| item["status"] == json!(expected))
        {
            return found.clone();
        }
        snapshot = ws_expect_type(stream, "directory").await;
    }
}

async fn wait_browser_directory_entry_any(
    stream: &mut WsStream,
    env_id: &str,
    expected: &str,
) -> Value {
    loop {
        let snapshot = ws_expect_type(stream, "directory").await;
        if let Some(found) = snapshot["environments"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["id"] == json!(env_id)))
            .filter(|item| item["status"] == json!(expected))
        {
            return found.clone();
        }
    }
}

#[tokio::test]
async fn candidate_claims_and_invitations_appear_for_open_browsers() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (mut browser, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        ws_receive_json(&mut browser).await,
        json!({ "type": "ready" })
    );

    let (inv_id, code, _) = create_invitation(&server, &client, &cookie, &csrf).await;
    let after_create = wait_invitation_status(&mut browser, &inv_id, "pending").await;
    assert_eq!(after_create["device_name"], Value::Null);

    assert_eq!(
        claim(&server, &client, &code, "candidate-host", "operator")
            .await
            .status(),
        200
    );
    let after_claim = wait_invitation_status(&mut browser, &inv_id, "claimed").await;
    assert_eq!(after_claim["device_name"], json!("candidate-host"));
    assert_eq!(after_claim["system_account"], json!("operator"));
    assert!(after_claim.get("code").is_none());

    assert_eq!(
        reject(&server, &client, &cookie, &csrf, &inv_id)
            .await
            .status(),
        200
    );
    let after_reject = wait_invitation_status(&mut browser, &inv_id, "rejected").await;
    assert_eq!(after_reject["device_name"], json!("candidate-host"));
}

async fn wait_invitation_status(stream: &mut WsStream, inv_id: &str, expected: &str) -> Value {
    loop {
        let snapshot = ws_expect_type(stream, "directory").await;
        if let Some(found) = snapshot["invitations"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["id"] == json!(inv_id)))
            .filter(|item| item["status"] == json!(expected))
        {
            return found.clone();
        }
    }
}

#[tokio::test]
async fn claim_credentials_are_bound_to_the_accepted_claim_and_environment() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let (inv_a, code_a, _) = create_invitation(&server, &client, &cookie, &csrf).await;
    let (inv_b, code_b, _) = create_invitation(&server, &client, &cookie, &csrf).await;
    let claim_a = claim_ok(&server, &client, &code_a, "laptop-a", "alice").await;
    let claim_b = claim_ok(&server, &client, &code_b, "laptop-b", "alice").await;
    assert_ne!(claim_a, claim_b);
    assert_ne!(claim_a, code_a);
    assert_ne!(claim_b, code_b);
    assert_db_lacks(&fixture.db, &claim_a, "claim credential A");
    assert_db_lacks(&fixture.db, &claim_b, "claim credential B");

    // Wrong/cross-session credentials and the original invitation codes never
    // authenticate status or completion.
    let wrong = "wrong-claim-credential-0123456789abcdefghijklmnopqrstuvwxyz";
    assert_eq!(daemon_status(&server, &client, wrong).await.status(), 404);
    assert_eq!(complete(&server, &client, wrong).await.status(), 404);
    for code in [&code_a, &code_b] {
        for path in ["/api/daemon/pairing/status", "/api/daemon/pairing/complete"] {
            let response = daemon_post(&server, &client, path, json!({ "invite": code })).await;
            assert_eq!(
                response.status(),
                400,
                "{path} must reject invitation reuse"
            );
        }
    }
    assert_eq!(
        daemon_status(&server, &client, &claim_a)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({ "status": "claimed" })
    );
    assert_eq!(
        complete(&server, &client, &claim_a).await.status(),
        409,
        "claim cannot complete before approval"
    );

    // Approving invitation A does not let claim B complete or inspect A.
    assert_eq!(
        approve(&server, &client, &cookie, &csrf, &inv_a)
            .await
            .status(),
        200
    );
    assert_eq!(
        complete(&server, &client, &claim_b).await.status(),
        409,
        "claim credential for another claim cannot complete A"
    );
    assert_eq!(complete(&server, &client, &claim_a).await.status(), 200);
    let after_envs = list_environments(&server, &client, &cookie).await;
    assert_eq!(
        after_envs.len(),
        1,
        "cross-session completion created no env"
    );
    let env_id = after_envs[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(after_envs[0]["device_name"], json!("laptop-a"));
    assert_eq!(
        daemon_status(&server, &client, &claim_a)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({ "status": "consumed" })
    );
    assert_eq!(
        daemon_status(&server, &client, &claim_b)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({ "status": "claimed" }),
        "claim B remains scoped to its own claim"
    );
    assert_eq!(
        complete(&server, &client, &claim_a).await.status(),
        409,
        "repeated completion grants nothing"
    );
    assert_eq!(
        complete(&server, &client, &claim_b).await.status(),
        409,
        "claim B still cannot complete A's consumed or its unapproved claim"
    );
    assert_eq!(list_environments(&server, &client, &cookie).await.len(), 1);
    let (_, sched) = schedulability(&server, &client, &cookie, &env_id).await;
    assert_eq!(sched["schedulable"], json!(false));
    let _ = inv_b;
}

async fn ws_wait_close_without_pong(stream: &mut WsStream, expected_code: u16) {
    use futures_util::StreamExt;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            panic!("silent connection was not closed with {expected_code}");
        }
        let frame = tokio::time::timeout(remaining, stream.next())
            .await
            .expect("silent connection close timeout")
            .expect("silent connection ended without close frame")
            .expect("silent connection read error");
        match frame {
            Message::Close(Some(close)) => {
                assert_eq!(u16::from(close.code), expected_code);
                return;
            }
            Message::Close(None) => panic!("close frame without code"),
            // Deliberately ignore server ping frames and send no pong/data.
            _ => {}
        }
    }
}

async fn ws_respond_for(stream: &mut WsStream, duration: Duration) {
    use futures_util::StreamExt;
    let deadline = tokio::time::Instant::now() + duration;
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, stream.next()).await {
            Ok(Some(Ok(Message::Text(text)))) if text.trim() == "ping" => {
                stream
                    .send(Message::Text(r#"{"type":"pong"}"#.into()))
                    .await
                    .unwrap();
            }
            Ok(Some(Ok(_))) => {}
            Ok(None) => panic!("connection closed while ponging"),
            Ok(Some(Err(error))) => panic!("connection error while ponging: {error}"),
            Err(_) => break,
        }
    }
}

#[tokio::test]
async fn daemon_wss_liveness_detects_silence_keeps_pong_and_survives_generation_replacement() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (_, env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "live-device", "alice").await;

    // Normal connectivity: server pings and client pongs keep the environment online.
    let (mut ws1, _) = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential))
        .await
        .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws1).await["type"],
        json!("daemon_ready")
    );
    ws_respond_for(&mut ws1, Duration::from_millis(1600)).await;
    let (_, sched) = schedulability(&server, &client, &cookie, &env_id).await;
    assert_eq!(sched["status"], json!("online"));
    assert_eq!(sched["schedulable"], json!(true));

    // A newer generation replaces the older socket; closing the old generation
    // must not clear the newer generation's online state.
    let (mut ws2, _) = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential))
        .await
        .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws2).await["type"],
        json!("daemon_ready")
    );
    ws_expect_close(&mut ws1, 4409).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, sched) = schedulability(&server, &client, &cookie, &env_id).await;
    assert_eq!(
        sched["schedulable"],
        json!(true),
        "old generation close must not affect new"
    );
    assert_eq!(sched["status"], json!("online"));

    // Silent connection: ignore all server pings/data; the server must close it
    // and remove it from the schedulable directory within a bounded time.
    ws_wait_close_without_pong(&mut ws2, 4408).await;
    let offline = wait_for_environment_status(
        &server,
        &client,
        &cookie,
        &env_id,
        "offline",
        Duration::from_secs(3),
    )
    .await;
    assert_eq!(offline["schedulable"], json!(false));
    let (_, sched) = schedulability(&server, &client, &cookie, &env_id).await;
    assert_eq!(sched["schedulable"], json!(false));

    // Reconnect after the silent close becomes online again with the same id.
    let (mut ws3, _) = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential))
        .await
        .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws3).await["type"],
        json!("daemon_ready")
    );
    let (_, sched) = schedulability(&server, &client, &cookie, &env_id).await;
    assert_eq!(sched["status"], json!("online"));
    assert_eq!(sched["schedulable"], json!(true));

    // Normal disconnect marks offline and non-schedulable.
    ws3.close(None).await.unwrap();
    let offline = wait_for_environment_status(
        &server,
        &client,
        &cookie,
        &env_id,
        "offline",
        Duration::from_secs(3),
    )
    .await;
    assert_eq!(offline["schedulable"], json!(false));
}

#[tokio::test]
async fn secrets_never_appear_in_logs_listings_or_urls() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let (inv_id, code, _) = create_invitation(&server, &client, &cookie, &csrf).await;
    let claim_credential = claim_ok(&server, &client, &code, "log-device", "alice").await;
    assert_db_lacks(&fixture.db, &claim_credential, "claim credential");
    assert_eq!(
        approve(&server, &client, &cookie, &csrf, &inv_id)
            .await
            .status(),
        200
    );
    let completed = complete(&server, &client, &claim_credential).await;
    assert_eq!(completed.status(), 200);
    let body: Value = completed.json().await.unwrap();
    let credential = body["credential"].as_str().unwrap().to_owned();
    let env_id = body["environment_id"].as_str().unwrap().to_owned();
    let (mut daemon, _) = daemon_ws_connect(&server, &fixture.ca.ca_der, Some(&credential))
        .await
        .unwrap();
    assert_eq!(
        ws_receive_json(&mut daemon).await["type"],
        json!("daemon_ready")
    );

    // Authenticated listings never expose the code or credential.
    let invitations_http = browser_get(&server, &client, "/api/pairing", Some(&cookie))
        .await
        .text()
        .await
        .unwrap();
    let environments_http = browser_get(&server, &client, "/api/environments", Some(&cookie))
        .await
        .text()
        .await
        .unwrap();
    for leaked in [&code, &credential, &claim_credential] {
        assert!(!invitations_http.contains(leaked.as_str()));
        assert!(!environments_http.contains(leaked.as_str()));
        assert!(!format!("{}{}", server.url("/api/pairing"), env_id).contains(leaked.as_str()));
    }

    tokio::time::sleep(Duration::from_millis(150)).await;
    let logs = server.logs();
    for (category, secret) in [
        ("invitation code", code.as_str()),
        ("claim credential", claim_credential.as_str()),
        ("credential", credential.as_str()),
    ] {
        assert!(!logs.contains(secret), "server logs leaked {category}");
    }
}

#[test]
fn server_v4_rejects_replaced_or_missing_chat_check_and_wrong_chat_index_preserving_files() {
    let dir = tempfile::tempdir().unwrap();
    let (_ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);

    type SchemaMutation = Box<dyn Fn(&Connection)>;
    let cases: Vec<(&str, SchemaMutation)> = vec![
        (
            "interaction-check-replaced.db",
            Box::new(|conn| {
                let changed = conn
                    .execute(
                        "UPDATE sqlite_schema
                         SET sql = replace(sql, '''uncertain''', '''unknown''')
                         WHERE type = 'table' AND name = 'chat_interactions'",
                        [],
                    )
                    .unwrap();
                assert_eq!(changed, 1);
            }),
        ),
        (
            "interaction-index-unique.db",
            Box::new(|conn| {
                conn.execute_batch(
                    "DROP INDEX idx_chat_interactions_session_state;
                     CREATE UNIQUE INDEX idx_chat_interactions_session_state
                         ON chat_interactions(session_id, state);",
                )
                .unwrap();
            }),
        ),
        (
            "check-replaced.db",
            Box::new(|conn| {
                let changed = conn
                    .execute(
                        "UPDATE sqlite_schema
                         SET sql = replace(sql, '''uncertain''', '''unknown''')
                         WHERE type = 'table' AND name = 'chat_requests'",
                        [],
                    )
                    .unwrap();
                assert_eq!(changed, 1);
            }),
        ),
        (
            "check-missing.db",
            Box::new(|conn| {
                let changed = conn
                    .execute(
                        "UPDATE sqlite_schema
                         SET sql = replace(replace(sql,
                             ' CHECK (state IN (''submitting'', ''accepted'', ''failed'', ''uncertain''))',
                             ''),
                             ' CHECK (length(references_json) <= 32768)', '')
                         WHERE type = 'table' AND name = 'chat_requests'",
                        [],
                    )
                    .unwrap();
                assert_eq!(changed, 1);
                let sql: String = conn
                    .query_row(
                        "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'chat_requests'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert!(!sql.contains("CHECK"), "fixture must remove CHECK: {sql}");
            }),
        ),
        (
            "unique-chat-index.db",
            Box::new(|conn| {
                conn.execute_batch(
                    "DROP INDEX idx_chat_sessions_account;
                     CREATE UNIQUE INDEX idx_chat_sessions_account
                         ON chat_sessions(account_id, created_at);",
                )
                .unwrap();
            }),
        ),
        (
            "partial-chat-index.db",
            Box::new(|conn| {
                conn.execute_batch(
                    "DROP INDEX idx_chat_requests_session;
                     CREATE INDEX idx_chat_requests_session
                         ON chat_requests(session_id, created_at)
                         WHERE session_id IS NOT NULL;",
                )
                .unwrap();
            }),
        ),
    ];

    for (name, mutate) in cases {
        let db = dir.path().join(name);
        init_account(&db, "admin", "a valid password");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch("PRAGMA writable_schema = ON;").unwrap();
            mutate(&conn);
            conn.execute_batch("PRAGMA writable_schema = OFF;").unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let before = std::fs::read(&db).unwrap();
        #[cfg(unix)]
        let mode_before = file_mode(&db);

        let serve = run_serve_process(&db, &cert, &key, &web);
        assert_eq!(serve.status.code(), Some(2), "{name} serve must reject");
        let stderr = String::from_utf8_lossy(&serve.stderr);
        assert!(stderr.contains("拒绝"), "{name} stderr: {stderr}");
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before,
            "{name} serve modified bytes"
        );
        #[cfg(unix)]
        assert_eq!(file_mode(&db), mode_before, "{name} serve modified mode");

        let init = run_init_process(&db, "bob", "another valid password\n");
        assert_ne!(init.status.code(), Some(0), "{name} init must reject");
        let stderr = String::from_utf8_lossy(&init.stderr);
        assert!(stderr.contains("拒绝"), "{name} init stderr: {stderr}");
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before,
            "{name} init modified bytes"
        );
        #[cfg(unix)]
        assert_eq!(file_mode(&db), mode_before, "{name} init modified mode");
    }
}
