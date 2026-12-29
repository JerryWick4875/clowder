mod common;

use std::path::Path;
use std::time::Duration;

use clowder_server::db::{BotLifecycle, NewBot, Store, StoreError, UpdateBot};
use common::*;
use futures_util::SinkExt;
use reqwest::Method;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone)]
enum Caller {
    Browser {
        cookie: String,
        csrf: String,
        origin: String,
    },
    Bearer {
        secret: String,
    },
}

impl Caller {
    fn browser(server: &TestServer, cookie: &str, csrf: &str) -> Self {
        Self::Browser {
            cookie: cookie.to_owned(),
            csrf: csrf.to_owned(),
            origin: server.origin(),
        }
    }

    fn bearer(secret: &str) -> Self {
        Self::Bearer {
            secret: secret.to_owned(),
        }
    }
}

fn spawn_json(
    server: &TestServer,
    client: &reqwest::Client,
    caller: Caller,
    method: Method,
    path: String,
    body: Value,
) -> JoinHandle<reqwest::Response> {
    let client = client.clone();
    let url = server.url(&path);
    tokio::spawn(async move {
        let builder = client.request(method, url).json(&body);
        let builder = match caller {
            Caller::Browser {
                cookie,
                csrf,
                origin,
            } => builder
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin),
            Caller::Bearer { secret } => builder.bearer_auth(secret),
        };
        builder.send().await.unwrap()
    })
}

async fn json_response(
    server: &TestServer,
    client: &reqwest::Client,
    caller: Caller,
    method: Method,
    path: &str,
    body: Value,
) -> reqwest::Response {
    spawn_json(server, client, caller, method, path.to_owned(), body)
        .await
        .unwrap()
}

async fn pair_with_daemon(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
) -> (String, String) {
    let invitation = client
        .post(server.url("/api/pairing/invitations"))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(invitation.status(), 201);
    let invitation: Value = invitation.json().await.unwrap();
    let invitation_id = invitation["invitation"]["id"].as_str().unwrap();
    let claimed = client
        .post(server.url("/api/daemon/pairing/claim"))
        .json(&json!({
            "invite": invitation["code"],
            "device_name": "laptop",
            "system_account": "alice"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(claimed.status(), 200);
    let claimed: Value = claimed.json().await.unwrap();
    let approved = client
        .post(server.url(&format!("/api/pairing/{invitation_id}/approve")))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(approved.status(), 200);
    let completed = client
        .post(server.url("/api/daemon/pairing/complete"))
        .json(&json!({"claim_credential": claimed["claim_credential"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(completed.status(), 200);
    let completed: Value = completed.json().await.unwrap();
    (
        completed["environment_id"].as_str().unwrap().to_owned(),
        completed["credential"].as_str().unwrap().to_owned(),
    )
}

async fn daemon_ws_connect(
    server: &TestServer,
    ca_der: &rustls::pki_types::CertificateDer<'static>,
    credential: &str,
) -> WsStream {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("wss://{}/api/daemon/ws", server.addr)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {credential}").parse().unwrap(),
    );
    request.headers_mut().insert(
        "X-Clowder-Daemon-Capabilities",
        "bot_prompt,bot_memory".parse().unwrap(),
    );
    let connector = tokio_tungstenite::Connector::Rustls(rustls_client_config(ca_der));
    let (stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
            .await
            .unwrap();
    stream
}

async fn receive(ws: &mut WsStream) -> Value {
    ws_receive_json(ws).await
}

async fn send(ws: &mut WsStream, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn next_target(ws: &mut WsStream) -> Value {
    loop {
        let value = timeout(Duration::from_secs(3), receive(ws))
            .await
            .expect("target request timeout");
        if value["type"] == "target_request" {
            return value;
        }
    }
}

async fn next_submit(ws: &mut WsStream) -> Value {
    loop {
        let value = timeout(Duration::from_secs(3), receive(ws))
            .await
            .expect("chat submit timeout");
        if value["type"] == "chat_submit" {
            return value;
        }
    }
}

fn default_models() -> Value {
    json!([
        {"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low","high"],"tools":true},
        {"provider_id":"litellm","id":"other-model","name":"Other","variants":["default"],"tools":true}
    ])
}

async fn answer_target_ok(ws: &mut WsStream, target: &Value, environment_id: &str, models: Value) {
    answer_target_with_memory(ws, target, environment_id, models, Some("a".repeat(64))).await;
}

async fn answer_target_with_memory(
    ws: &mut WsStream,
    target: &Value,
    environment_id: &str,
    models: Value,
    proof: Option<String>,
) {
    let instance_id = target["instance_id"].as_str().unwrap_or("opencode-work");
    let directory = target["directory"].as_str().unwrap_or("/work");
    let canonical = format!("/real{directory}");
    send(
        ws,
        json!({
            "type":"target_response",
            "request_id":target["request_id"],
            "environment_id":environment_id,
            "action":"check_directory",
            "ok":true,
            "instance_id":instance_id,
            "directory":directory,
            "canonical_directory":canonical,
            "models":models,
            "interactions":[],
            "supports_bot_prompt":true,
            "bot_memory_proof":proof,
            "supports_interrupt":false
        }),
    )
    .await;
}

async fn answer_target_error(ws: &mut WsStream, target: &Value, environment_id: &str, error: &str) {
    send(
        ws,
        json!({
            "type":"target_response",
            "request_id":target["request_id"],
            "environment_id":environment_id,
            "action":"check_directory",
            "ok":false,
            "instance_id":target["instance_id"],
            "directory":target["directory"],
            "error":error
        }),
    )
    .await;
}

// Explicit fixture arguments keep each lifecycle scenario self-contained.
#[allow(clippy::too_many_arguments)]
async fn create_bot(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    daemon: &mut WsStream,
    environment_id: &str,
    generation: u64,
    name: &str,
) -> Value {
    let body = json!({
        "name": name,
        "environment_id": environment_id,
        "instance_id": "opencode-work",
        "directory": "/work",
        "connection_generation": generation,
        "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "low"},
        "prompt": "initial prompt"
    });
    let pending = spawn_json(
        server,
        client,
        Caller::browser(server, cookie, csrf),
        Method::POST,
        "/api/bots".to_owned(),
        body,
    );
    let target = next_target(daemon).await;
    assert_eq!(target["action"], "check_directory");
    answer_target_ok(daemon, &target, environment_id, default_models()).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 201);
    let response: Value = response.json().await.unwrap();
    response["bot"].clone()
}

fn create_body(environment_id: &str, generation: u64, name: &str, prompt: &str) -> Value {
    json!({
        "name": name,
        "environment_id": environment_id,
        "instance_id": "opencode-work",
        "directory": "/work",
        "connection_generation": generation,
        "model": {"provider_id":"litellm","id":"glm--glm-5.4","variant":"low"},
        "prompt": prompt
    })
}

fn edit_body(
    environment_id: &str,
    generation: u64,
    expected_version: u64,
    name: &str,
    prompt: &str,
) -> Value {
    json!({
        "expected_version": expected_version,
        "name": name,
        "environment_id": environment_id,
        "instance_id": "opencode-work",
        "directory": "/work",
        "connection_generation": generation,
        "model": {"provider_id":"litellm","id":"glm--glm-5.4","variant":"low"},
        "prompt": prompt
    })
}

// Explicit fixture arguments keep each lifecycle scenario self-contained.
#[allow(clippy::too_many_arguments)]
async fn edit_ok(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    daemon: &mut WsStream,
    environment_id: &str,
    bot_id: &str,
    body: Value,
) -> Value {
    let pending = spawn_json(
        server,
        client,
        Caller::browser(server, cookie, csrf),
        Method::PATCH,
        format!("/api/bots/{bot_id}"),
        body,
    );
    let target = next_target(daemon).await;
    answer_target_ok(daemon, &target, environment_id, default_models()).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 200);
    let response: Value = response.json().await.unwrap();
    response["bot"].clone()
}

// Explicit fixture arguments keep each lifecycle scenario self-contained.
#[allow(clippy::too_many_arguments)]
async fn submit_bot_new(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    daemon: &mut WsStream,
    environment_id: &str,
    bot_id: &str,
    request_id: &str,
    text: &str,
) -> (Value, Value) {
    let body = json!({"request_id":request_id,"bot_id":bot_id,"choice":"new_session","text":text});
    let pending = spawn_json(
        server,
        client,
        Caller::browser(server, cookie, csrf),
        Method::POST,
        "/api/sessions".to_owned(),
        body,
    );
    let probe = next_target(daemon).await;
    answer_target_ok(daemon, &probe, environment_id, default_models()).await;
    let submit = next_submit(daemon).await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    send(
        daemon,
        json!({"type":"chat_ack","request_id":request_id,"environment_id":environment_id,"session_id":session_id,"ok":true}),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    let body: Value = response.json().await.unwrap();
    (body, submit)
}

// Explicit fixture arguments keep each lifecycle scenario self-contained.
#[allow(clippy::too_many_arguments)]
async fn submit_bot_recent(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    daemon: &mut WsStream,
    environment_id: &str,
    bot_id: &str,
    session_id: &str,
    request_id: &str,
    text: &str,
) -> Value {
    let body = json!({
        "request_id":request_id,
        "bot_id":bot_id,
        "choice":"recent_session",
        "session_id":session_id,
        "text":text
    });
    let pending = spawn_json(
        server,
        client,
        Caller::browser(server, cookie, csrf),
        Method::POST,
        "/api/sessions".to_owned(),
        body,
    );
    let probe = next_target(daemon).await;
    assert_eq!(probe["directory"], "/work");
    answer_target_ok(daemon, &probe, environment_id, default_models()).await;
    let submit = next_submit(daemon).await;
    assert_eq!(submit["session_id"], session_id);
    send(
        daemon,
        json!({"type":"chat_ack","request_id":request_id,"environment_id":environment_id,"session_id":session_id,"ok":true}),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    response.json::<Value>().await.unwrap()
}

// Explicit fixture arguments keep each lifecycle scenario self-contained.
#[allow(clippy::too_many_arguments)]
async fn submit_session_only(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    daemon: &mut WsStream,
    environment_id: &str,
    session_id: &str,
    request_id: &str,
    text: &str,
) -> Value {
    let body = json!({"request_id":request_id,"session_id":session_id,"text":text});
    let pending = spawn_json(
        server,
        client,
        Caller::browser(server, cookie, csrf),
        Method::POST,
        "/api/sessions".to_owned(),
        body,
    );
    let probe = next_target(daemon).await;
    assert_eq!(probe["directory"], "/work");
    answer_target_ok(daemon, &probe, environment_id, default_models()).await;
    let submit = next_submit(daemon).await;
    assert_eq!(submit["session_id"], session_id);
    send(
        daemon,
        json!({"type":"chat_ack","request_id":request_id,"environment_id":environment_id,"session_id":session_id,"ok":true}),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    response.json::<Value>().await.unwrap()
}

async fn create_bot_token(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    scopes: Value,
) -> (String, String) {
    let response = client
        .post(server.url("/api/tokens"))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", server.origin())
        .json(&json!({"name": "lifecycle token", "scopes": scopes}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let response: Value = response.json().await.unwrap();
    (
        response["token"]["id"].as_str().unwrap().to_owned(),
        response["secret"].as_str().unwrap().to_owned(),
    )
}

fn set_owner_capabilities(db: &Path, capabilities: &[&str]) {
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "UPDATE accounts SET capabilities = ?1 WHERE id = 1",
        rusqlite::params![serde_json::to_string(capabilities).unwrap()],
    )
    .unwrap();
}

fn insert_account(db: &Path, username: &str, password: &str) {
    let hash = clowder_server::auth::hash_password(password).unwrap();
    let now = clowder_server::auth::now_unix_secs();
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO accounts (username, password_hash, created_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![username, hash, now],
    )
    .unwrap();
}

const DEFAULT_CAPABILITIES: [&str; 7] = [
    "read_targets",
    "write_sessions",
    "control_interactions",
    "control_stop",
    "manage_tokens",
    "files",
    "bot",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredBot {
    name: String,
    environment_id: String,
    instance_id: String,
    directory: String,
    canonical_directory: String,
    connection_generation: i64,
    provider_id: String,
    model_id: String,
    variant: String,
    prompt: String,
    status: String,
    version: i64,
    deleted_at: Option<i64>,
}

fn stored_bot(db: &Path, id: &str) -> StoredBot {
    let conn = Connection::open(db).unwrap();
    conn.query_row(
        "SELECT name, environment_id, instance_id, directory, canonical_directory,
                connection_generation, provider_id, model_id, variant, prompt,
                status, version, deleted_at
         FROM bots WHERE id = ?1",
        [id],
        |row| {
            Ok(StoredBot {
                name: row.get(0)?,
                environment_id: row.get(1)?,
                instance_id: row.get(2)?,
                directory: row.get(3)?,
                canonical_directory: row.get(4)?,
                connection_generation: row.get(5)?,
                provider_id: row.get(6)?,
                model_id: row.get(7)?,
                variant: row.get(8)?,
                prompt: row.get(9)?,
                status: row.get(10)?,
                version: row.get(11)?,
                deleted_at: row.get(12)?,
            })
        },
    )
    .unwrap()
}

fn table_count(db: &Path, table: &str) -> i64 {
    let conn = Connection::open(db).unwrap();
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn bot_count_by_name(db: &Path, name: &str) -> i64 {
    let conn = Connection::open(db).unwrap();
    conn.query_row("SELECT COUNT(*) FROM bots WHERE name = ?1", [name], |row| {
        row.get(0)
    })
    .unwrap()
}

fn request_state(db: &Path, request_id: &str) -> (String, Option<String>) {
    let conn = Connection::open(db).unwrap();
    conn.query_row(
        "SELECT state, error FROM chat_requests WHERE request_id = ?1",
        [request_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn session_bot_link(db: &Path, session_id: &str) -> (Option<String>, Option<String>) {
    let conn = Connection::open(db).unwrap();
    conn.query_row(
        "SELECT bot_id, bot_snapshot FROM chat_sessions WHERE id = ?1",
        [session_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

async fn wait_for_environment_status(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    environment_id: &str,
    expected: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let response = client
            .get(server.url("/api/environments"))
            .header("Cookie", cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        let status = body["environments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == environment_id)
            .and_then(|item| item["status"].as_str())
            .map(str::to_owned);
        if status.as_deref() == Some(expected) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "environment {environment_id} did not become {expected}, last status {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn edit_version_conflict_preserves_newer_config() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let generation = ready["connection_generation"].as_u64().unwrap();
    let created = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        generation,
        "ops",
    )
    .await;
    let bot_id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["version"], 1);

    let changed = json!({
        "expected_version": 1,
        "name": "ops-renamed",
        "environment_id": environment_id,
        "instance_id": "opencode-work",
        "directory": "/new-work",
        "connection_generation": generation,
        "model": {"provider_id":"litellm","id":"other-model","variant":"default"},
        "prompt": "edited prompt"
    });
    let pending = spawn_json(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        format!("/api/bots/{bot_id}"),
        changed,
    );
    let target = next_target(&mut daemon).await;
    assert_eq!(target["directory"], "/new-work");
    answer_target_ok(&mut daemon, &target, &environment_id, default_models()).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 200);
    let edited: Value = response.json().await.unwrap();
    assert_eq!(edited["bot"]["name"], "ops-renamed");
    assert_eq!(edited["bot"]["directory"], "/new-work");
    assert_eq!(edited["bot"]["canonical_directory"], "/real/new-work");
    assert_eq!(edited["bot"]["model"]["id"], "other-model");
    assert_eq!(edited["bot"]["model"]["variant"], "default");
    assert_eq!(edited["bot"]["prompt"], "edited prompt");
    assert_eq!(edited["bot"]["status"], "enabled");
    assert_eq!(edited["bot"]["version"], 2);
    let newer = stored_bot(&fixture.db, &bot_id);
    assert_eq!(newer.version, 2);
    assert_eq!(newer.name, "ops-renamed");
    assert_eq!(newer.prompt, "edited prompt");

    let stale = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        edit_body(
            &environment_id,
            generation,
            1,
            "ops-renamed",
            "stale overwrite",
        ),
    )
    .await;
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.json::<Value>().await.unwrap(),
        json!({"error":"bot_version_conflict"})
    );
    assert_eq!(stored_bot(&fixture.db, &bot_id), newer);

    let body_a = edit_body(&environment_id, generation, 2, "ops-a", "winner a");
    let body_b = edit_body(&environment_id, generation, 2, "ops-b", "winner b");
    let pending_a = spawn_json(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        format!("/api/bots/{bot_id}"),
        body_a,
    );
    let pending_b = spawn_json(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        format!("/api/bots/{bot_id}"),
        body_b,
    );
    let first_target = next_target(&mut daemon).await;
    let second_target = next_target(&mut daemon).await;
    answer_target_ok(
        &mut daemon,
        &first_target,
        &environment_id,
        default_models(),
    )
    .await;
    answer_target_ok(
        &mut daemon,
        &second_target,
        &environment_id,
        default_models(),
    )
    .await;
    let response_a = pending_a.await.unwrap();
    let response_b = pending_b.await.unwrap();
    let status_a = response_a.status();
    let status_b = response_b.status();
    let json_a: Value = response_a.json().await.unwrap();
    let json_b: Value = response_b.json().await.unwrap();
    let mut statuses = vec![status_a, status_b];
    statuses.sort_by_key(|status| status.as_u16());
    assert_eq!(
        statuses,
        vec![reqwest::StatusCode::OK, reqwest::StatusCode::CONFLICT]
    );
    let (winner_status, winner_body, loser_body) = if status_a == reqwest::StatusCode::OK {
        (status_a, json_a, json_b)
    } else {
        (status_b, json_b, json_a)
    };
    assert_eq!(winner_status, reqwest::StatusCode::OK);
    assert_eq!(loser_body, json!({"error":"bot_version_conflict"}));
    let winner_name = winner_body["bot"]["name"].as_str().unwrap().to_owned();
    let winner_prompt = winner_body["bot"]["prompt"].as_str().unwrap().to_owned();
    assert!(matches!(winner_name.as_str(), "ops-a" | "ops-b"));
    assert_eq!(winner_body["bot"]["version"], 3);
    let final_bot = stored_bot(&fixture.db, &bot_id);
    assert_eq!(final_bot.version, 3);
    assert_eq!(final_bot.name, winner_name);
    assert_eq!(final_bot.prompt, winner_prompt);
    assert_eq!(
        final_bot.name == "ops-a",
        final_bot.prompt == "winner a",
        "winning config must be whole, never partially overwritten"
    );
}

#[tokio::test]
async fn edit_failure_modes_are_no_save() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let generation = ready["connection_generation"].as_u64().unwrap();
    let created = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        generation,
        "stable",
    )
    .await;
    let bot_id = created["id"].as_str().unwrap().to_owned();
    let edited = edit_ok(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &bot_id,
        edit_body(&environment_id, generation, 1, "stable", "v2 baseline"),
    )
    .await;
    assert_eq!(edited["version"], 2);
    let baseline = stored_bot(&fixture.db, &bot_id);
    let sessions_before = table_count(&fixture.db, "chat_sessions");
    let requests_before = table_count(&fixture.db, "chat_requests");

    let pending = spawn_json(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        format!("/api/bots/{bot_id}"),
        edit_body(&environment_id, generation, 2, "stable", "unvalidated"),
    );
    let target = next_target(&mut daemon).await;
    answer_target_error(&mut daemon, &target, &environment_id, "invalid_directory").await;
    let failed = pending.await.unwrap();
    assert_eq!(failed.status(), 422);
    assert_eq!(
        failed.json::<Value>().await.unwrap(),
        json!({"error":"invalid_directory"})
    );
    assert_eq!(stored_bot(&fixture.db, &bot_id), baseline);

    let pending = spawn_json(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        format!("/api/bots/{bot_id}"),
        edit_body(&environment_id, generation, 2, "stable", "model missing"),
    );
    let target = next_target(&mut daemon).await;
    answer_target_ok(
        &mut daemon,
        &target,
        &environment_id,
        json!([{"provider_id":"litellm","id":"other-model","name":"Other","variants":["default"],"tools":true}]),
    )
    .await;
    let failed = pending.await.unwrap();
    assert_eq!(failed.status(), 422);
    assert_eq!(
        failed.json::<Value>().await.unwrap(),
        json!({"error":"model_unavailable"})
    );
    assert_eq!(stored_bot(&fixture.db, &bot_id), baseline);

    let (token_id, token_secret) =
        create_bot_token(&server, &client, &cookie, &csrf, json!(["bot"])).await;
    let pending = spawn_json(
        &server,
        &client,
        Caller::bearer(&token_secret),
        Method::PATCH,
        format!("/api/bots/{bot_id}"),
        edit_body(
            &environment_id,
            generation,
            2,
            "stable",
            "revoked during probe",
        ),
    );
    let target = next_target(&mut daemon).await;
    let revoked = client
        .post(server.url(&format!("/api/tokens/{token_id}/revoke")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 204);
    answer_target_ok(&mut daemon, &target, &environment_id, default_models()).await;
    let failed = pending.await.unwrap();
    assert_eq!(failed.status(), 401);
    assert_eq!(
        failed.json::<Value>().await.unwrap(),
        json!({"error":"unauthenticated"})
    );
    assert_eq!(stored_bot(&fixture.db, &bot_id), baseline);

    let (_reduced_token_id, reduced_secret) =
        create_bot_token(&server, &client, &cookie, &csrf, json!(["bot"])).await;
    let pending = spawn_json(
        &server,
        &client,
        Caller::bearer(&reduced_secret),
        Method::PATCH,
        format!("/api/bots/{bot_id}"),
        edit_body(
            &environment_id,
            generation,
            2,
            "stable",
            "capability removed during probe",
        ),
    );
    let target = next_target(&mut daemon).await;
    set_owner_capabilities(&fixture.db, &["read_targets", "write_sessions"]);
    answer_target_ok(&mut daemon, &target, &environment_id, default_models()).await;
    let failed = pending.await.unwrap();
    assert_eq!(failed.status(), 403);
    assert_eq!(
        failed.json::<Value>().await.unwrap(),
        json!({"error":"forbidden"})
    );
    set_owner_capabilities(&fixture.db, &DEFAULT_CAPABILITIES);
    assert_eq!(stored_bot(&fixture.db, &bot_id), baseline);

    let mut missing_field = edit_body(&environment_id, generation, 2, "stable", "missing");
    missing_field.as_object_mut().unwrap().remove("name");
    let failed = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        missing_field,
    )
    .await;
    assert_eq!(failed.status(), 400);
    assert_eq!(
        failed.json::<Value>().await.unwrap(),
        json!({"error":"invalid_bot"})
    );
    let mut unknown_field = edit_body(&environment_id, generation, 2, "stable", "unknown field");
    unknown_field
        .as_object_mut()
        .unwrap()
        .insert("unknown_field".to_owned(), json!(true));
    let failed = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        unknown_field,
    )
    .await;
    assert_eq!(failed.status(), 400);
    assert_eq!(
        failed.json::<Value>().await.unwrap(),
        json!({"error":"invalid_bot"})
    );
    let failed = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        edit_body(&environment_id, generation, 2, " leading", "bad name"),
    )
    .await;
    assert_eq!(failed.status(), 422);
    assert_eq!(
        failed.json::<Value>().await.unwrap(),
        json!({"error":"invalid_name"})
    );
    let failed = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        edit_body(&environment_id, generation, 2, "stable", &"x".repeat(4097)),
    )
    .await;
    assert_eq!(failed.status(), 422);
    assert_eq!(
        failed.json::<Value>().await.unwrap(),
        json!({"error":"invalid_prompt"})
    );
    let failed = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        edit_body(&environment_id, generation, 0, "stable", "zero version"),
    )
    .await;
    assert_eq!(failed.status(), 400);
    assert_eq!(
        failed.json::<Value>().await.unwrap(),
        json!({"error":"invalid_bot"})
    );
    assert_eq!(stored_bot(&fixture.db, &bot_id), baseline);

    drop(daemon);
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let new_generation = ready["connection_generation"].as_u64().unwrap();
    assert!(new_generation > generation);
    let drift = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        edit_body(
            &environment_id,
            generation,
            2,
            "stable",
            "drifted generation must not save",
        ),
    )
    .await;
    assert_eq!(drift.status(), 409);
    assert_eq!(
        drift.json::<Value>().await.unwrap(),
        json!({"error":"target_generation_mismatch"})
    );
    assert_eq!(stored_bot(&fixture.db, &bot_id), baseline);

    drop(daemon);
    wait_for_environment_status(&server, &client, &cookie, &environment_id, "offline").await;
    let offline = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        edit_body(
            &environment_id,
            new_generation,
            2,
            "stable",
            "offline environment must not save",
        ),
    )
    .await;
    assert_eq!(offline.status(), 409);
    assert_eq!(
        offline.json::<Value>().await.unwrap(),
        json!({"error":"environment_offline"})
    );
    assert_eq!(stored_bot(&fixture.db, &bot_id), baseline);

    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE environment_identities SET status = 'revoked' WHERE environment_id = ?1",
            [environment_id.clone()],
        )
        .unwrap();
    }
    let revoked_environment = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        edit_body(
            &environment_id,
            new_generation,
            2,
            "stable",
            "revoked environment must not save",
        ),
    )
    .await;
    assert_eq!(revoked_environment.status(), 409);
    assert_eq!(
        revoked_environment.json::<Value>().await.unwrap(),
        json!({"error":"environment_revoked"})
    );
    assert_eq!(stored_bot(&fixture.db, &bot_id), baseline);
    assert_eq!(table_count(&fixture.db, "chat_sessions"), sessions_before);
    assert_eq!(table_count(&fixture.db, "chat_requests"), requests_before);
}

#[tokio::test]
async fn disabled_bot_rejects_without_side_effect_and_keeps_accepted_turn() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let generation = ready["connection_generation"].as_u64().unwrap();
    let created = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        generation,
        "lifecycle",
    )
    .await;
    let bot_id = created["id"].as_str().unwrap().to_owned();
    let request_id = "req_bot_accepted_turn_1";
    let (accepted, submit) = submit_bot_new(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &bot_id,
        request_id,
        "accepted turn",
    )
    .await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    let snapshot = accepted["session"]["bot_snapshot"].clone();
    assert_eq!(accepted["request"]["state"], "accepted");
    let accepted_state = request_state(&fixture.db, request_id);
    assert_eq!(accepted_state, ("accepted".to_owned(), None));
    let session_link = session_bot_link(&fixture.db, &session_id);
    assert_eq!(session_link.0.as_deref(), Some(bot_id.as_str()));
    let sessions_before = table_count(&fixture.db, "chat_sessions");
    let requests_before = table_count(&fixture.db, "chat_requests");

    let disabled = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        &format!("/api/bots/{bot_id}/disable"),
        json!({"expected_version": 1}),
    )
    .await;
    assert_eq!(disabled.status(), 200);
    let disabled: Value = disabled.json().await.unwrap();
    assert_eq!(disabled["bot"]["status"], "disabled");
    assert_eq!(disabled["bot"]["version"], 2);
    assert_eq!(disabled["bot"]["deleted_at"], Value::Null);
    assert_eq!(request_state(&fixture.db, request_id), accepted_state);
    assert_eq!(session_bot_link(&fixture.db, &session_id), session_link);
    let detail = client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), 200);
    let detail: Value = detail.json().await.unwrap();
    assert_eq!(detail["session"]["bot_snapshot"], snapshot);
    assert_eq!(detail["requests"][0]["state"], "accepted");

    for body in [
        json!({"request_id":"req_disabled_new_0001","bot_id":bot_id,"choice":"new_session","text":"blocked"}),
        json!({"request_id":"req_disabled_recent_1","bot_id":bot_id,"choice":"recent_session","session_id":session_id,"text":"blocked"}),
        json!({"request_id":"req_disabled_sid_0001","session_id":session_id,"text":"blocked"}),
    ] {
        let response = json_response(
            &server,
            &client,
            Caller::browser(&server, &cookie, &csrf),
            Method::POST,
            "/api/sessions",
            body,
        )
        .await;
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"bot_disabled","state":"failed"})
        );
    }
    assert_eq!(table_count(&fixture.db, "chat_sessions"), sessions_before);
    assert_eq!(table_count(&fixture.db, "chat_requests"), requests_before);
    assert_eq!(request_state(&fixture.db, request_id), accepted_state);

    let history = client
        .get(server.url(&format!("/api/bots/{bot_id}/sessions")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(history.status(), 200);
    let history: Value = history.json().await.unwrap();
    assert_eq!(history["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(history["sessions"][0]["id"], session_id);

    let repeated = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        &format!("/api/bots/{bot_id}/disable"),
        json!({"expected_version": 2}),
    )
    .await;
    assert_eq!(repeated.status(), 200);
    let repeated: Value = repeated.json().await.unwrap();
    assert_eq!(repeated["bot"]["status"], "disabled");
    assert_eq!(repeated["bot"]["version"], 2);

    let enabled = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        &format!("/api/bots/{bot_id}/enable"),
        json!({"expected_version": 2}),
    )
    .await;
    assert_eq!(enabled.status(), 200);
    let enabled: Value = enabled.json().await.unwrap();
    assert_eq!(enabled["bot"]["status"], "enabled");
    assert_eq!(enabled["bot"]["version"], 3);
    let repeated_enable = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        &format!("/api/bots/{bot_id}/enable"),
        json!({"expected_version": 3}),
    )
    .await;
    assert_eq!(repeated_enable.status(), 200);
    assert_eq!(
        repeated_enable.json::<Value>().await.unwrap()["bot"]["version"],
        3
    );

    let continued = submit_session_only(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &session_id,
        "req_after_enable_0001",
        "after enable",
    )
    .await;
    assert_eq!(continued["request"]["state"], "accepted");
    assert_eq!(continued["session"]["id"], session_id);
    assert_eq!(continued["session"]["bot_snapshot"], snapshot);
    let recent = submit_bot_recent(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &bot_id,
        &session_id,
        "req_after_enable_0002",
        "after enable recent",
    )
    .await;
    assert_eq!(recent["request"]["state"], "accepted");
    assert_eq!(recent["session"]["id"], session_id);
}

#[tokio::test]
async fn disabled_bot_can_be_edited_and_remains_disabled() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let generation = ready["connection_generation"].as_u64().unwrap();
    let created = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        generation,
        "editable",
    )
    .await;
    let bot_id = created["id"].as_str().unwrap().to_owned();
    let request_id = "req_disabled_edit_hist_1";
    let (accepted, submit) = submit_bot_new(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &bot_id,
        request_id,
        "history before disabled edit",
    )
    .await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    let snapshot = accepted["session"]["bot_snapshot"].clone();

    let disabled = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        &format!("/api/bots/{bot_id}/disable"),
        json!({"expected_version": 1}),
    )
    .await;
    assert_eq!(disabled.status(), 200);
    let disabled: Value = disabled.json().await.unwrap();
    assert_eq!(disabled["bot"]["status"], "disabled");
    assert_eq!(disabled["bot"]["version"], 2);
    let disabled_row = stored_bot(&fixture.db, &bot_id);
    assert_eq!(disabled_row.status, "disabled");
    assert_eq!(disabled_row.version, 2);

    let stale = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        edit_body(
            &environment_id,
            generation,
            1,
            "editable",
            "stale disabled edit",
        ),
    )
    .await;
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.json::<Value>().await.unwrap(),
        json!({"error":"bot_version_conflict"})
    );
    assert_eq!(stored_bot(&fixture.db, &bot_id), disabled_row);

    let edited = edit_ok(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &bot_id,
        edit_body(
            &environment_id,
            generation,
            2,
            "editable-renamed",
            "disabled edit applied",
        ),
    )
    .await;
    assert_eq!(edited["status"], "disabled");
    assert_eq!(edited["version"], 3);
    assert_eq!(edited["name"], "editable-renamed");
    assert_eq!(edited["prompt"], "disabled edit applied");
    let edited_row = stored_bot(&fixture.db, &bot_id);
    assert_eq!(edited_row.status, "disabled");
    assert_eq!(edited_row.version, 3);
    assert_eq!(edited_row.name, "editable-renamed");
    assert_eq!(edited_row.prompt, "disabled edit applied");

    let stale_after = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        edit_body(
            &environment_id,
            generation,
            2,
            "editable-renamed",
            "stale after disabled edit",
        ),
    )
    .await;
    assert_eq!(stale_after.status(), 409);
    assert_eq!(
        stale_after.json::<Value>().await.unwrap(),
        json!({"error":"bot_version_conflict"})
    );
    assert_eq!(stored_bot(&fixture.db, &bot_id), edited_row);

    let sessions_before = table_count(&fixture.db, "chat_sessions");
    let requests_before = table_count(&fixture.db, "chat_requests");
    for body in [
        json!({"request_id":"req_disabled_edit_new_1","bot_id":bot_id,"choice":"new_session","text":"blocked"}),
        json!({"request_id":"req_disabled_edit_rec_1","bot_id":bot_id,"choice":"recent_session","session_id":session_id,"text":"blocked"}),
        json!({"request_id":"req_disabled_edit_sid_1","session_id":session_id,"text":"blocked"}),
    ] {
        let response = json_response(
            &server,
            &client,
            Caller::browser(&server, &cookie, &csrf),
            Method::POST,
            "/api/sessions",
            body,
        )
        .await;
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"bot_disabled","state":"failed"})
        );
    }
    assert_eq!(table_count(&fixture.db, "chat_sessions"), sessions_before);
    assert_eq!(table_count(&fixture.db, "chat_requests"), requests_before);
    assert_eq!(
        request_state(&fixture.db, request_id),
        ("accepted".to_owned(), None)
    );
    let history = client
        .get(server.url(&format!("/api/bots/{bot_id}/sessions")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(history.status(), 200);
    let history: Value = history.json().await.unwrap();
    assert_eq!(history["sessions"][0]["id"], session_id);
    assert_eq!(history["sessions"][0]["bot_snapshot"], snapshot);
    let detail = client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), 200);
    assert_eq!(
        detail.json::<Value>().await.unwrap()["session"]["bot_snapshot"],
        snapshot
    );

    let deleted = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::DELETE,
        &format!("/api/bots/{bot_id}"),
        json!({"expected_version": 3}),
    )
    .await;
    assert_eq!(deleted.status(), 200);
    let deleted: Value = deleted.json().await.unwrap();
    assert_eq!(deleted["bot"]["status"], "deleted");
    assert_eq!(deleted["bot"]["version"], 4);
    let deleted_edit = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{bot_id}"),
        edit_body(
            &environment_id,
            generation,
            4,
            "editable-renamed",
            "deleted edit rejected",
        ),
    )
    .await;
    assert_eq!(deleted_edit.status(), 409);
    assert_eq!(
        deleted_edit.json::<Value>().await.unwrap(),
        json!({"error":"bot_deleted"})
    );
}

#[tokio::test]
async fn edited_bot_continuation_uses_snapshot_and_new_session_uses_new_version() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let generation = ready["connection_generation"].as_u64().unwrap();
    let created = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        generation,
        "snapshot-bot",
    )
    .await;
    let bot_id = created["id"].as_str().unwrap().to_owned();
    let (first, first_submit) = submit_bot_new(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &bot_id,
        "req_snapshot_first_01",
        "first turn",
    )
    .await;
    let session_id = first_submit["session_id"].as_str().unwrap().to_owned();
    let snapshot_v1 = first["session"]["bot_snapshot"].clone();
    assert_eq!(snapshot_v1["version"], 1);
    assert_eq!(snapshot_v1["prompt"], "initial prompt");
    assert_eq!(first["request"]["state"], "accepted");

    let mut edit = edit_body(&environment_id, generation, 1, "snapshot-bot", "v2 prompt");
    edit["directory"] = json!("/new-work");
    edit["model"] = json!({"provider_id":"litellm","id":"other-model","variant":"default"});
    let pending = spawn_json(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        format!("/api/bots/{bot_id}"),
        edit,
    );
    let target = next_target(&mut daemon).await;
    assert_eq!(target["directory"], "/new-work");
    answer_target_ok(&mut daemon, &target, &environment_id, default_models()).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 200);
    let edited: Value = response.json().await.unwrap();
    assert_eq!(edited["bot"]["version"], 2);
    assert_eq!(edited["bot"]["prompt"], "v2 prompt");
    assert_eq!(edited["bot"]["model"]["id"], "other-model");
    assert_eq!(edited["bot"]["canonical_directory"], "/real/new-work");

    let sid_continuation = submit_session_only(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &session_id,
        "req_snapshot_sid_001",
        "continue by session id",
    )
    .await;
    assert_eq!(sid_continuation["request"]["state"], "accepted");
    assert_eq!(sid_continuation["session"]["id"], session_id);
    assert_eq!(sid_continuation["session"]["bot_snapshot"], snapshot_v1);
    assert_eq!(sid_continuation["session"]["bot_snapshot"]["version"], 1);

    let recent_continuation = submit_bot_recent(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &bot_id,
        &session_id,
        "req_snapshot_recent_1",
        "continue by recent session",
    )
    .await;
    assert_eq!(recent_continuation["request"]["state"], "accepted");
    assert_eq!(recent_continuation["session"]["id"], session_id);
    assert_eq!(recent_continuation["session"]["bot_snapshot"], snapshot_v1);

    let (new_session, new_submit) = submit_bot_new(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &bot_id,
        "req_snapshot_new_0001",
        "new session after edit",
    )
    .await;
    let new_session_id = new_submit["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_session_id, session_id);
    assert_eq!(new_session["request"]["state"], "accepted");
    assert_eq!(new_session["session"]["id"], new_session_id);
    let snapshot_v2 = new_session["session"]["bot_snapshot"].clone();
    assert_eq!(snapshot_v2["version"], 2);
    assert_eq!(snapshot_v2["prompt"], "v2 prompt");
    assert_eq!(snapshot_v2["model_id"], "other-model");
    assert_eq!(snapshot_v2["directory"], "/new-work");
    assert_eq!(snapshot_v2["canonical_directory"], "/real/new-work");
    let old_detail = client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(old_detail.status(), 200);
    assert_eq!(
        old_detail.json::<Value>().await.unwrap()["session"]["bot_snapshot"],
        snapshot_v1
    );

    let sessions_before = table_count(&fixture.db, "chat_sessions");
    let requests_before = table_count(&fixture.db, "chat_requests");
    let disabled = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        &format!("/api/bots/{bot_id}/disable"),
        json!({"expected_version": 2}),
    )
    .await;
    assert_eq!(disabled.status(), 200);
    assert_eq!(
        disabled.json::<Value>().await.unwrap()["bot"]["status"],
        "disabled"
    );
    for body in [
        json!({"request_id":"req_snapshot_disabled_n1","bot_id":bot_id,"choice":"new_session","text":"blocked"}),
        json!({"request_id":"req_snapshot_disabled_r1","bot_id":bot_id,"choice":"recent_session","session_id":session_id,"text":"blocked"}),
        json!({"request_id":"req_snapshot_disabled_s1","session_id":session_id,"text":"blocked"}),
    ] {
        let response = json_response(
            &server,
            &client,
            Caller::browser(&server, &cookie, &csrf),
            Method::POST,
            "/api/sessions",
            body,
        )
        .await;
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"bot_disabled","state":"failed"})
        );
    }
    assert_eq!(table_count(&fixture.db, "chat_sessions"), sessions_before);
    assert_eq!(table_count(&fixture.db, "chat_requests"), requests_before);
    let history = client
        .get(server.url(&format!("/api/bots/{bot_id}/sessions")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(history.status(), 200);
    let history: Value = history.json().await.unwrap();
    let sessions = history["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    let old_history = sessions
        .iter()
        .find(|session| session["id"] == session_id)
        .unwrap();
    assert_eq!(old_history["bot_snapshot"], snapshot_v1);
    let new_history = sessions
        .iter()
        .find(|session| session["id"] == new_session_id)
        .unwrap();
    assert_eq!(new_history["bot_snapshot"], snapshot_v2);
}

#[tokio::test]
async fn deleted_bot_history_remains_readable_and_id_name_never_reused() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let generation = ready["connection_generation"].as_u64().unwrap();
    let created = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        generation,
        "reserved",
    )
    .await;
    let bot_id = created["id"].as_str().unwrap().to_owned();
    let request_id = "req_deleted_history_01";
    let (accepted, submit) = submit_bot_new(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        &bot_id,
        request_id,
        "history turn",
    )
    .await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    let snapshot = accepted["session"]["bot_snapshot"].clone();
    let sessions_before = table_count(&fixture.db, "chat_sessions");
    let requests_before = table_count(&fixture.db, "chat_requests");
    let link_before = session_bot_link(&fixture.db, &session_id);

    let deleted = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::DELETE,
        &format!("/api/bots/{bot_id}"),
        json!({"expected_version": 1}),
    )
    .await;
    assert_eq!(deleted.status(), 200);
    let deleted_body: Value = deleted.json().await.unwrap();
    assert_eq!(deleted_body["bot"]["id"], bot_id);
    assert_eq!(deleted_body["bot"]["status"], "deleted");
    assert_eq!(deleted_body["bot"]["version"], 2);
    assert!(deleted_body["bot"]["deleted_at"].as_i64().is_some());
    let stored = stored_bot(&fixture.db, &bot_id);
    assert_eq!(stored.status, "deleted");
    assert_eq!(stored.version, 2);
    assert!(stored.deleted_at.is_some());
    assert_eq!(table_count(&fixture.db, "chat_sessions"), sessions_before);
    assert_eq!(table_count(&fixture.db, "chat_requests"), requests_before);
    assert_eq!(session_bot_link(&fixture.db, &session_id), link_before);

    for body in [
        json!({"request_id":"req_deleted_new_0001","bot_id":bot_id,"choice":"new_session","text":"blocked"}),
        json!({"request_id":"req_deleted_recent_1","bot_id":bot_id,"choice":"recent_session","session_id":session_id,"text":"blocked"}),
        json!({"request_id":"req_deleted_sid_0001","session_id":session_id,"text":"blocked"}),
    ] {
        let response = json_response(
            &server,
            &client,
            Caller::browser(&server, &cookie, &csrf),
            Method::POST,
            "/api/sessions",
            body,
        )
        .await;
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"bot_deleted","state":"failed"})
        );
    }
    assert_eq!(table_count(&fixture.db, "chat_sessions"), sessions_before);
    assert_eq!(table_count(&fixture.db, "chat_requests"), requests_before);

    let detail = client
        .get(server.url(&format!("/api/bots/{bot_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), 200);
    let detail: Value = detail.json().await.unwrap();
    assert_eq!(detail["bot"]["id"], bot_id);
    assert_eq!(detail["bot"]["name"], "reserved");
    assert_eq!(detail["bot"]["status"], "deleted");
    assert_eq!(
        detail["bot"]["deleted_at"],
        deleted_body["bot"]["deleted_at"]
    );
    let listed = client
        .get(server.url("/api/bots"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    let listed: Value = listed.json().await.unwrap();
    assert!(
        listed["bots"]
            .as_array()
            .unwrap()
            .iter()
            .any(|bot| bot["id"] == bot_id && bot["status"] == "deleted")
    );
    let history = client
        .get(server.url(&format!("/api/bots/{bot_id}/sessions")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(history.status(), 200);
    let history: Value = history.json().await.unwrap();
    assert_eq!(history["sessions"][0]["id"], session_id);
    assert_eq!(history["sessions"][0]["bot_snapshot"], snapshot);
    let session_detail = client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(session_detail.status(), 200);
    let session_detail: Value = session_detail.json().await.unwrap();
    assert_eq!(session_detail["session"]["bot_snapshot"], snapshot);
    assert_eq!(session_detail["requests"][0]["state"], "accepted");

    for (method, path, body) in [
        (
            Method::PATCH,
            format!("/api/bots/{bot_id}"),
            edit_body(&environment_id, generation, 2, "reserved", "deleted edit"),
        ),
        (
            Method::POST,
            format!("/api/bots/{bot_id}/reminder"),
            json!({"hour":0,"minute":0,"enabled":true,"expected_version":2}),
        ),
        (
            Method::POST,
            format!("/api/bots/{bot_id}/disable"),
            json!({"expected_version": 2}),
        ),
        (
            Method::POST,
            format!("/api/bots/{bot_id}/enable"),
            json!({"expected_version": 2}),
        ),
        (
            Method::DELETE,
            format!("/api/bots/{bot_id}"),
            json!({"expected_version": 2}),
        ),
    ] {
        let response = json_response(
            &server,
            &client,
            Caller::browser(&server, &cookie, &csrf),
            method,
            &path,
            body,
        )
        .await;
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"bot_deleted"})
        );
    }
    assert_eq!(stored_bot(&fixture.db, &bot_id), stored);

    let duplicate_name = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        "/api/bots",
        json!({
            "name":"reserved",
            "environment_id":environment_id,
            "instance_id":"opencode-work",
            "directory":"/work",
            "connection_generation":generation,
            "model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"low"}
        }),
    )
    .await;
    assert_eq!(duplicate_name.status(), 409);
    assert_eq!(
        duplicate_name.json::<Value>().await.unwrap(),
        json!({"error":"name_taken"})
    );
    assert_eq!(table_count(&fixture.db, "bots"), 1);

    let fresh = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        generation,
        "fresh",
    )
    .await;
    let fresh_id = fresh["id"].as_str().unwrap().to_owned();
    assert_ne!(fresh_id, bot_id);
    assert_eq!(fresh["version"], 1);
    assert_eq!(table_count(&fixture.db, "bots"), 2);
    let old_detail = client
        .get(server.url(&format!("/api/bots/{bot_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(old_detail.status(), 200);
    let old_detail: Value = old_detail.json().await.unwrap();
    assert_eq!(old_detail["bot"]["id"], bot_id);
    assert_eq!(old_detail["bot"]["status"], "deleted");
    assert_eq!(old_detail["bot"]["name"], "reserved");
    let fresh_detail = client
        .get(server.url(&format!("/api/bots/{fresh_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(fresh_detail.status(), 200);
    assert_eq!(
        fresh_detail.json::<Value>().await.unwrap()["bot"]["status"],
        "enabled"
    );

    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO accounts (username, password_hash, created_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                "bob",
                clowder_server::auth::hash_password("bob password").unwrap(),
                clowder_server::auth::now_unix_secs()
            ],
        )
        .unwrap();
    }
    let (bob_cookie, bob_csrf, _) = login_ok(&server, &client, "bob", "bob password").await;
    for (method, path, body) in [
        (Method::GET, format!("/api/bots/{bot_id}"), None),
        (Method::GET, format!("/api/bots/{bot_id}/sessions"), None),
        (
            Method::PATCH,
            format!("/api/bots/{bot_id}"),
            Some(edit_body(
                &environment_id,
                generation,
                2,
                "hijack",
                "cross owner",
            )),
        ),
        (
            Method::POST,
            format!("/api/bots/{bot_id}/disable"),
            Some(json!({"expected_version": 2})),
        ),
        (
            Method::POST,
            format!("/api/bots/{bot_id}/enable"),
            Some(json!({"expected_version": 2})),
        ),
        (
            Method::DELETE,
            format!("/api/bots/{bot_id}"),
            Some(json!({"expected_version": 2})),
        ),
    ] {
        let response = match (method.clone(), body) {
            (Method::GET, None) => client
                .get(server.url(&path))
                .header("Cookie", &bob_cookie)
                .send()
                .await
                .unwrap(),
            (_, Some(body)) => {
                json_response(
                    &server,
                    &client,
                    Caller::browser(&server, &bob_cookie, &bob_csrf),
                    method,
                    &path,
                    body,
                )
                .await
            }
            _ => unreachable!(),
        };
        assert_eq!(response.status(), 404, "{path}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"not_found"})
        );
    }
    assert_eq!(stored_bot(&fixture.db, &bot_id), stored);
    let bob_list = client
        .get(server.url("/api/bots"))
        .header("Cookie", &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(bob_list.status(), 200);
    assert_eq!(bob_list.json::<Value>().await.unwrap()["bots"], json!([]));
    let fresh_before = stored_bot(&fixture.db, &fresh_id);
    for (method, path, body) in [
        (Method::GET, format!("/api/bots/{fresh_id}"), None),
        (
            Method::PATCH,
            format!("/api/bots/{fresh_id}"),
            Some(edit_body(
                &environment_id,
                generation,
                1,
                "hijack",
                "cross owner",
            )),
        ),
        (
            Method::POST,
            format!("/api/bots/{fresh_id}/disable"),
            Some(json!({"expected_version": 1})),
        ),
        (
            Method::DELETE,
            format!("/api/bots/{fresh_id}"),
            Some(json!({"expected_version": 1})),
        ),
    ] {
        let response = match (method.clone(), body) {
            (Method::GET, None) => client
                .get(server.url(&path))
                .header("Cookie", &bob_cookie)
                .send()
                .await
                .unwrap(),
            (_, Some(body)) => {
                json_response(
                    &server,
                    &client,
                    Caller::browser(&server, &bob_cookie, &bob_csrf),
                    method,
                    &path,
                    body,
                )
                .await
            }
            _ => unreachable!(),
        };
        assert_eq!(response.status(), 404, "{path}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"not_found"})
        );
    }
    assert_eq!(stored_bot(&fixture.db, &fresh_id), fresh_before);

    let (bob_environment, bob_credential) =
        pair_with_daemon(&server, &client, &bob_cookie, &bob_csrf).await;
    let mut bob_daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &bob_credential).await;
    let bob_ready = receive(&mut bob_daemon).await;
    assert_eq!(bob_ready["type"], "daemon_ready");
    let bob_generation = bob_ready["connection_generation"].as_u64().unwrap();
    let bob_bot = create_bot(
        &server,
        &client,
        &bob_cookie,
        &bob_csrf,
        &mut bob_daemon,
        &bob_environment,
        bob_generation,
        "reserved",
    )
    .await;
    assert_eq!(bob_bot["name"], "reserved");
    assert_ne!(bob_bot["id"].as_str().unwrap(), bot_id);
    assert_eq!(bob_bot["status"], "enabled");
}

#[tokio::test]
async fn bot_lifecycle_tokens_require_bot_scope_and_reject_revoked_or_expired() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let generation = ready["connection_generation"].as_u64().unwrap();
    let created = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        generation,
        "scoped",
    )
    .await;
    let bot_id = created["id"].as_str().unwrap().to_owned();
    let (_bot_token_id, bot_secret) =
        create_bot_token(&server, &client, &cookie, &csrf, json!(["bot"])).await;
    let (_write_token_id, write_secret) =
        create_bot_token(&server, &client, &cookie, &csrf, json!(["write_sessions"])).await;

    for (method, path, body) in [
        (
            Method::PATCH,
            format!("/api/bots/{bot_id}"),
            edit_body(&environment_id, generation, 1, "scoped", "wrong scope"),
        ),
        (
            Method::POST,
            format!("/api/bots/{bot_id}/disable"),
            json!({"expected_version": 1}),
        ),
        (
            Method::POST,
            format!("/api/bots/{bot_id}/enable"),
            json!({"expected_version": 1}),
        ),
        (
            Method::DELETE,
            format!("/api/bots/{bot_id}"),
            json!({"expected_version": 1}),
        ),
    ] {
        let response = json_response(
            &server,
            &client,
            Caller::bearer(&write_secret),
            method,
            &path,
            body,
        )
        .await;
        assert_eq!(response.status(), 403, "{path}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"forbidden"})
        );
    }
    let denied = json_response(
        &server,
        &client,
        Caller::bearer(&bot_secret),
        Method::POST,
        &format!("/api/bots/{bot_id}/reminder"),
        json!({"hour":0,"minute":0,"enabled":true,"expected_version":1}),
    )
    .await;
    assert_eq!(denied.status(), 403);
    let forbidden = json_response(
        &server,
        &client,
        Caller::bearer(&bot_secret),
        Method::POST,
        &format!("/api/bots/{bot_id}/memory"),
        json!({"mode":"native","expected_version":1,"connection_generation":generation}),
    )
    .await;
    assert_eq!(forbidden.status(), 403);
    let baseline = stored_bot(&fixture.db, &bot_id);
    assert_eq!(baseline.version, 1);

    let pending = spawn_json(
        &server,
        &client,
        Caller::bearer(&bot_secret),
        Method::PATCH,
        format!("/api/bots/{bot_id}"),
        edit_body(&environment_id, generation, 1, "scoped", "bot scope edit"),
    );
    let target = next_target(&mut daemon).await;
    answer_target_ok(&mut daemon, &target, &environment_id, default_models()).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["bot"]["version"], 2);
    for (path, body) in [
        (
            format!("/api/bots/{bot_id}/disable"),
            json!({"expected_version": 2}),
        ),
        (
            format!("/api/bots/{bot_id}/enable"),
            json!({"expected_version": 3}),
        ),
        (
            format!("/api/bots/{bot_id}"),
            json!({"expected_version": 4}),
        ),
    ] {
        let method = if path.ends_with("/disable") || path.ends_with("/enable") {
            Method::POST
        } else {
            Method::DELETE
        };
        let response = json_response(
            &server,
            &client,
            Caller::bearer(&bot_secret),
            method,
            &path,
            body,
        )
        .await;
        assert_eq!(response.status(), 200, "{path}");
        let body: Value = response.json().await.unwrap();
        let expected_status = if path.ends_with("/disable") {
            "disabled"
        } else if path.ends_with("/enable") {
            "enabled"
        } else {
            "deleted"
        };
        assert_eq!(body["bot"]["status"], expected_status);
    }
    let deleted = stored_bot(&fixture.db, &bot_id);
    assert_eq!(deleted.status, "deleted");
    assert_eq!(deleted.version, 5);
    let chat_denied = json_response(
        &server,
        &client,
        Caller::bearer(&bot_secret),
        Method::POST,
        "/api/sessions",
        json!({"request_id":"req_bot_only_denied_1","bot_id":bot_id,"choice":"new_session","text":"x"}),
    )
    .await;
    assert_eq!(chat_denied.status(), 403);
    assert_eq!(
        chat_denied.json::<Value>().await.unwrap(),
        json!({"error":"forbidden"})
    );

    let second = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        generation,
        "scoped-two",
    )
    .await;
    let second_id = second["id"].as_str().unwrap().to_owned();

    let (revoked_token_id, revoked_secret) =
        create_bot_token(&server, &client, &cookie, &csrf, json!(["bot"])).await;
    let revoked = client
        .post(server.url(&format!("/api/tokens/{revoked_token_id}/revoke")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 204);
    for (method, path, body) in [
        (Method::GET, format!("/api/bots/{second_id}"), None),
        (
            Method::PATCH,
            format!("/api/bots/{second_id}"),
            Some(edit_body(
                &environment_id,
                generation,
                1,
                "scoped-two",
                "revoked",
            )),
        ),
        (
            Method::POST,
            format!("/api/bots/{second_id}/disable"),
            Some(json!({"expected_version": 1})),
        ),
        (
            Method::DELETE,
            format!("/api/bots/{second_id}"),
            Some(json!({"expected_version": 1})),
        ),
    ] {
        let response = match (method.clone(), body) {
            (Method::GET, None) => client
                .get(server.url(&path))
                .bearer_auth(&revoked_secret)
                .send()
                .await
                .unwrap(),
            (_, Some(body)) => {
                json_response(
                    &server,
                    &client,
                    Caller::bearer(&revoked_secret),
                    method,
                    &path,
                    body,
                )
                .await
            }
            _ => unreachable!(),
        };
        assert_eq!(response.status(), 401, "{path}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"unauthenticated"})
        );
    }
    assert_eq!(stored_bot(&fixture.db, &second_id).version, 1);

    let (expired_token_id, expired_secret) =
        create_bot_token(&server, &client, &cookie, &csrf, json!(["bot"])).await;
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE external_tokens SET expires_at = 1 WHERE id = ?1",
            [expired_token_id],
        )
        .unwrap();
    }
    for (method, path, body) in [
        (Method::GET, format!("/api/bots/{second_id}"), None),
        (
            Method::PATCH,
            format!("/api/bots/{second_id}"),
            Some(edit_body(
                &environment_id,
                generation,
                1,
                "scoped-two",
                "expired",
            )),
        ),
        (
            Method::POST,
            format!("/api/bots/{second_id}/disable"),
            Some(json!({"expected_version": 1})),
        ),
    ] {
        let response = match (method.clone(), body) {
            (Method::GET, None) => client
                .get(server.url(&path))
                .bearer_auth(&expired_secret)
                .send()
                .await
                .unwrap(),
            (_, Some(body)) => {
                json_response(
                    &server,
                    &client,
                    Caller::bearer(&expired_secret),
                    method,
                    &path,
                    body,
                )
                .await
            }
            _ => unreachable!(),
        };
        assert_eq!(response.status(), 401, "{path}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"unauthenticated"})
        );
    }
    assert_eq!(stored_bot(&fixture.db, &second_id).version, 1);

    let (_active_token_id, active_secret) =
        create_bot_token(&server, &client, &cookie, &csrf, json!(["bot"])).await;
    let conflict = client
        .patch(server.url(&format!("/api/bots/{second_id}")))
        .bearer_auth(&active_secret)
        .header("Cookie", &cookie)
        .json(&edit_body(
            &environment_id,
            generation,
            1,
            "scoped-two",
            "cookie conflict",
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 401);
    assert_eq!(
        conflict.json::<Value>().await.unwrap(),
        json!({"error":"bearer_cookie_conflict"})
    );

    set_owner_capabilities(&fixture.db, &["read_targets", "write_sessions"]);
    let reduced = json_response(
        &server,
        &client,
        Caller::bearer(&active_secret),
        Method::PATCH,
        &format!("/api/bots/{second_id}"),
        edit_body(
            &environment_id,
            generation,
            1,
            "scoped-two",
            "owner reduced",
        ),
    )
    .await;
    assert_eq!(reduced.status(), 403);
    assert_eq!(
        reduced.json::<Value>().await.unwrap(),
        json!({"error":"forbidden"})
    );
    set_owner_capabilities(&fixture.db, &DEFAULT_CAPABILITIES);

    for (method, path, body) in [
        (Method::GET, "/api/bots/bot_missing".to_owned(), None),
        (
            Method::PATCH,
            "/api/bots/bot_missing".to_owned(),
            Some(edit_body(
                &environment_id,
                generation,
                1,
                "ghost",
                "missing",
            )),
        ),
        (
            Method::POST,
            "/api/bots/bot_missing/disable".to_owned(),
            Some(json!({"expected_version": 1})),
        ),
        (
            Method::POST,
            "/api/bots/bot_missing/enable".to_owned(),
            Some(json!({"expected_version": 1})),
        ),
        (
            Method::DELETE,
            "/api/bots/bot_missing".to_owned(),
            Some(json!({"expected_version": 1})),
        ),
    ] {
        let response = match (method.clone(), body) {
            (Method::GET, None) => client
                .get(server.url(&path))
                .bearer_auth(&active_secret)
                .send()
                .await
                .unwrap(),
            (_, Some(body)) => {
                json_response(
                    &server,
                    &client,
                    Caller::bearer(&active_secret),
                    method,
                    &path,
                    body,
                )
                .await
            }
            _ => unreachable!(),
        };
        assert_eq!(response.status(), 404, "{path}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"not_found"})
        );
    }

    for (method, path, body) in [
        (
            Method::PATCH,
            format!("/api/bots/{second_id}"),
            edit_body(&environment_id, generation, 1, "scoped-two", "csrf"),
        ),
        (
            Method::POST,
            format!("/api/bots/{second_id}/disable"),
            json!({"expected_version": 1}),
        ),
        (
            Method::POST,
            format!("/api/bots/{second_id}/enable"),
            json!({"expected_version": 1}),
        ),
        (
            Method::DELETE,
            format!("/api/bots/{second_id}"),
            json!({"expected_version": 1}),
        ),
    ] {
        let response = client
            .request(method, server.url(&path))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403, "{path}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"invalid_csrf"})
        );
    }
    let wrong_origin = client
        .patch(server.url(&format!("/api/bots/{second_id}")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", "https://evil.example")
        .json(&edit_body(
            &environment_id,
            generation,
            1,
            "scoped-two",
            "origin",
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_origin.status(), 403);
    assert_eq!(
        wrong_origin.json::<Value>().await.unwrap(),
        json!({"error":"cross_origin"})
    );
    assert_eq!(stored_bot(&fixture.db, &second_id).version, 1);
}

#[tokio::test]
async fn bot_create_http_hardening_covers_auth_prompt_and_target_races() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let generation = ready["connection_generation"].as_u64().unwrap();
    let mut bot_count = table_count(&fixture.db, "bots");

    let no_csrf = client
        .post(server.url("/api/bots"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .json(&create_body(
            &environment_id,
            generation,
            "csrf-missing",
            "prompt",
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(no_csrf.status(), 403);
    assert_eq!(
        no_csrf.json::<Value>().await.unwrap(),
        json!({"error":"invalid_csrf"})
    );
    assert!(
        timeout(Duration::from_millis(150), next_target(&mut daemon))
            .await
            .is_err()
    );
    assert_eq!(table_count(&fixture.db, "bots"), bot_count);

    let wrong_origin = client
        .post(server.url("/api/bots"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", "https://evil.example")
        .json(&create_body(
            &environment_id,
            generation,
            "wrong-origin",
            "prompt",
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_origin.status(), 403);
    assert_eq!(
        wrong_origin.json::<Value>().await.unwrap(),
        json!({"error":"cross_origin"})
    );
    assert!(
        timeout(Duration::from_millis(150), next_target(&mut daemon))
            .await
            .is_err()
    );
    assert_eq!(table_count(&fixture.db, "bots"), bot_count);

    let (_token_id, bot_secret) =
        create_bot_token(&server, &client, &cookie, &csrf, json!(["bot"])).await;
    let conflict = client
        .post(server.url("/api/bots"))
        .bearer_auth(&bot_secret)
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&create_body(
            &environment_id,
            generation,
            "bearer-cookie",
            "prompt",
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 401);
    assert_eq!(
        conflict.json::<Value>().await.unwrap(),
        json!({"error":"bearer_cookie_conflict"})
    );
    assert!(
        timeout(Duration::from_millis(150), next_target(&mut daemon))
            .await
            .is_err()
    );
    assert_eq!(table_count(&fixture.db, "bots"), bot_count);

    let multiline_prompt = "line one\r\nline two\tend\n";
    let pending = spawn_json(
        &server,
        &client,
        Caller::bearer(&bot_secret),
        Method::POST,
        "/api/bots".to_owned(),
        create_body(&environment_id, generation, "multiline", multiline_prompt),
    );
    let target = next_target(&mut daemon).await;
    answer_target_ok(&mut daemon, &target, &environment_id, default_models()).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 201);
    let created: Value = response.json().await.unwrap();
    let multiline_id = created["bot"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["bot"]["prompt"], json!(multiline_prompt));
    assert_eq!(
        stored_bot(&fixture.db, &multiline_id).prompt,
        multiline_prompt
    );
    bot_count += 1;
    assert_eq!(table_count(&fixture.db, "bots"), bot_count);

    let max_prompt = "m".repeat(4096);
    let pending = spawn_json(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        "/api/bots".to_owned(),
        create_body(&environment_id, generation, "max-prompt", &max_prompt),
    );
    let target = next_target(&mut daemon).await;
    answer_target_ok(&mut daemon, &target, &environment_id, default_models()).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 201);
    let created: Value = response.json().await.unwrap();
    assert_eq!(created["bot"]["prompt"], json!(max_prompt));
    bot_count += 1;
    assert_eq!(table_count(&fixture.db, "bots"), bot_count);

    let overlong_prompt = "x".repeat(4097);
    let overlong = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        "/api/bots",
        create_body(&environment_id, generation, "overlong", &overlong_prompt),
    )
    .await;
    assert_eq!(overlong.status(), 422);
    assert_eq!(
        overlong.json::<Value>().await.unwrap(),
        json!({"error":"invalid_prompt"})
    );
    assert!(
        timeout(Duration::from_millis(150), next_target(&mut daemon))
            .await
            .is_err()
    );
    let nul = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        "/api/bots",
        create_body(&environment_id, generation, "nul-prompt", "safe\u{0000}bad"),
    )
    .await;
    assert_eq!(nul.status(), 422);
    assert_eq!(
        nul.json::<Value>().await.unwrap(),
        json!({"error":"invalid_prompt"})
    );
    assert!(
        timeout(Duration::from_millis(150), next_target(&mut daemon))
            .await
            .is_err()
    );
    assert_eq!(table_count(&fixture.db, "bots"), bot_count);

    let (revoked_token_id, revoked_secret) =
        create_bot_token(&server, &client, &cookie, &csrf, json!(["bot"])).await;
    let pending = spawn_json(
        &server,
        &client,
        Caller::bearer(&revoked_secret),
        Method::POST,
        "/api/bots".to_owned(),
        create_body(&environment_id, generation, "revoked-in-probe", "prompt"),
    );
    let target = next_target(&mut daemon).await;
    let revoked = client
        .post(server.url(&format!("/api/tokens/{revoked_token_id}/revoke")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 204);
    answer_target_ok(&mut daemon, &target, &environment_id, default_models()).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"unauthenticated"})
    );
    assert_eq!(table_count(&fixture.db, "bots"), bot_count);
    assert_eq!(bot_count_by_name(&fixture.db, "revoked-in-probe"), 0);

    drop(daemon);
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let new_generation = ready["connection_generation"].as_u64().unwrap();
    assert!(new_generation > generation);
    let stale = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        "/api/bots",
        create_body(&environment_id, generation, "stale-generation", "prompt"),
    )
    .await;
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.json::<Value>().await.unwrap(),
        json!({"error":"target_generation_mismatch"})
    );
    assert!(
        timeout(Duration::from_millis(200), next_target(&mut daemon))
            .await
            .is_err()
    );
    assert_eq!(table_count(&fixture.db, "bots"), bot_count);

    drop(daemon);
    wait_for_environment_status(&server, &client, &cookie, &environment_id, "offline").await;
    let offline = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::POST,
        "/api/bots",
        create_body(&environment_id, new_generation, "offline-create", "prompt"),
    )
    .await;
    assert_eq!(offline.status(), 409);
    assert_eq!(
        offline.json::<Value>().await.unwrap(),
        json!({"error":"environment_offline"})
    );
    assert_eq!(table_count(&fixture.db, "bots"), bot_count);
    assert_eq!(bot_count_by_name(&fixture.db, "offline-create"), 0);
}

#[tokio::test]
async fn bot_owner_only_reminder_and_cross_owner_get_and_foreign_environment_create() {
    let fixture = Fixture::new();
    insert_account(&fixture.db, "bob", "bob correct horse battery");
    let server = fixture.start();
    let client = fixture.client();
    let (alice_cookie, alice_csrf, _) =
        login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (bob_cookie, bob_csrf, _) =
        login_ok(&server, &client, "bob", "bob correct horse battery").await;
    let (environment_id, credential) =
        pair_with_daemon(&server, &client, &alice_cookie, &alice_csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = receive(&mut daemon).await;
    assert_eq!(ready["type"], "daemon_ready");
    let generation = ready["connection_generation"].as_u64().unwrap();
    let created = create_bot(
        &server,
        &client,
        &alice_cookie,
        &alice_csrf,
        &mut daemon,
        &environment_id,
        generation,
        "alice-bot",
    )
    .await;
    let bot_id = created["id"].as_str().unwrap().to_owned();
    let bot_count = table_count(&fixture.db, "bots");

    let path = format!("/api/bots/{bot_id}/reminder");
    let save = |caller, body| json_response(&server, &client, caller, Method::POST, &path, body);
    let owner = Caller::browser(&server, &alice_cookie, &alice_csrf);
    let plan = json!({"hour": 23, "minute": 59, "enabled": true, "expected_version": 1});
    for (key, invalid) in [
        ("hour", json!(24)),
        ("minute", json!(60)),
        ("minute", json!(-1)),
        ("hour", json!(1.5)),
        ("text", json!("task")),
        ("expected_version", json!(0)),
    ] {
        let mut body = plan.clone();
        body[key] = invalid;
        assert_eq!(save(owner.clone(), body).await.status(), 400);
    }
    let foreign = Caller::browser(&server, &bob_cookie, &bob_csrf);
    assert_eq!(save(foreign, plan.clone()).await.status(), 404);
    let no_csrf = Caller::browser(&server, &alice_cookie, "");
    assert_eq!(save(no_csrf, plan.clone()).await.status(), 403);
    let saved = save(owner.clone(), plan.clone()).await;
    assert_eq!(saved.status(), 200);
    let saved = saved.json::<Value>().await.unwrap();
    assert_eq!(saved["bot"]["version"], 2);
    let next = saved["bot"]["reminder"]["next_at"].as_i64().unwrap();
    assert_eq!(next % 86_400, 86_340);
    let mut pause = plan;
    pause["enabled"] = json!(false);
    let stale = save(owner.clone(), pause.clone()).await;
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.json::<Value>().await.unwrap()["error"],
        "bot_version_conflict"
    );
    let list = client
        .get(server.url("/api/bots"))
        .header("Cookie", &alice_cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(list["bots"][0]["reminder"]["enabled"], true);

    // Make the plan effective before yesterday, independently of the test run's UTC date.
    Connection::open(&fixture.db)
        .unwrap()
        .execute(
            "UPDATE bot_reminders SET effective_at = 1 WHERE bot_id = ?1",
            [&bot_id],
        )
        .unwrap();
    let activity = |cookie: &str| {
        let request = client
            .get(server.url("/api/session-activity"))
            .header("Cookie", cookie);
        async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
    };
    let snapshot = activity(&alice_cookie).await;
    let at = snapshot["due_reminders"][0]["due_at"].as_i64().unwrap();
    assert_eq!(at % 86_400, 86_340);
    assert_eq!(
        snapshot,
        json!({"items": [], "due_reminders": [{
            "bot_id": bot_id, "name": "alice-bot", "environment_id": environment_id,
            "status": "enabled", "revision": 2, "due_at": at
        }]})
    );
    assert_eq!(activity(&bob_cookie).await, json!({"items": []}));
    pause["expected_version"] = json!(2);
    let paused = save(owner, pause).await;
    assert_eq!(paused.status(), 200);
    assert_eq!(
        paused.json::<Value>().await.unwrap()["bot"]["reminder"],
        json!({"hour":23, "minute":59, "enabled":false, "next_at":null})
    );
    assert_eq!(activity(&alice_cookie).await, json!({"items": []}));
    assert_eq!(table_count(&fixture.db, "chat_requests"), 0);

    let foreign_get = client
        .get(server.url(&format!("/api/bots/{bot_id}")))
        .header("Cookie", &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_get.status(), 404);
    assert_eq!(
        foreign_get.json::<Value>().await.unwrap(),
        json!({"error":"not_found"})
    );
    assert!(
        timeout(Duration::from_millis(150), next_target(&mut daemon))
            .await
            .is_err()
    );

    let foreign_create = json_response(
        &server,
        &client,
        Caller::browser(&server, &bob_cookie, &bob_csrf),
        Method::POST,
        "/api/bots",
        create_body(&environment_id, generation, "bob-steal", "prompt"),
    )
    .await;
    assert_eq!(foreign_create.status(), 404);
    assert_eq!(
        foreign_create.json::<Value>().await.unwrap(),
        json!({"error":"not_found"})
    );
    assert!(
        timeout(Duration::from_millis(200), next_target(&mut daemon))
            .await
            .is_err()
    );
    assert_eq!(table_count(&fixture.db, "bots"), bot_count);
    assert_eq!(bot_count_by_name(&fixture.db, "bob-steal"), 0);
    let bob_list = client
        .get(server.url("/api/bots"))
        .header("Cookie", &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(bob_list.status(), 200);
    assert_eq!(bob_list.json::<Value>().await.unwrap()["bots"], json!([]));
}

fn execute_sql(db: &Path, sql: &str) {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch(sql).unwrap();
}

fn log_offset(server: &TestServer) -> usize {
    server.logs().len()
}

fn log_message_count(server: &TestServer, message: &str) -> usize {
    server.logs().matches(message).count()
}

async fn wait_for_log_message_count(server: &TestServer, message: &str, target: usize) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let logs = server.logs();
        if logs.matches(message).count() >= target {
            return logs;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {target} occurrences of {message:?}; logs: {logs}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn assert_log_line_contains(delta: &str, required: &[&str]) {
    let matching: Vec<&str> = delta
        .lines()
        .filter(|line| required.iter().all(|part| line.contains(part)))
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "expected one log line containing {required:?} in delta {delta:?}"
    );
    let line = matching[0];
    for ch in line.chars() {
        assert!(
            !ch.is_control(),
            "log line contains raw control U+{:04X}: {line:?}",
            ch as u32
        );
        assert!(
            ch != '\u{2028}' && ch != '\u{2029}',
            "log line contains raw Unicode separator U+{:04X}: {line:?}",
            ch as u32
        );
    }
}

const CONTROL_PATH_ENCODED: &str =
    "S%0AM%0DT%09N%00E%1BX%01Y%7FC%C2%80D%C2%85L%E2%80%A8P%E2%80%A9Z";
const CONTROL_PATH_ESCAPED: &str =
    "S\\nM\\rT\\tN\\x00E\\x1bX\\x01Y\\x7fC\\u{80}D\\u{85}L\\u{2028}P\\u{2029}Z";

fn control_bot_path(prefix: &str) -> (String, String) {
    (
        format!("{prefix}{CONTROL_PATH_ENCODED}"),
        format!("{prefix}{CONTROL_PATH_ESCAPED}"),
    )
}

struct BotScenario {
    server: TestServer,
    daemon: WsStream,
    client: reqwest::Client,
    cookie: String,
    csrf: String,
    environment_id: String,
    generation: u64,
    bot_id: String,
    fixture: Fixture,
}

impl BotScenario {
    async fn start(name: &str) -> Self {
        let fixture = Fixture::new();
        let server = fixture.start_with(None, vec![("RUST_LOG".to_owned(), "info".to_owned())]);
        let client = fixture.client();
        let (cookie, csrf, _) =
            login_ok(&server, &client, &fixture.username, &fixture.password).await;
        let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
        let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
        let ready = receive(&mut daemon).await;
        assert_eq!(ready["type"], "daemon_ready");
        let generation = ready["connection_generation"].as_u64().unwrap();
        let created = create_bot(
            &server,
            &client,
            &cookie,
            &csrf,
            &mut daemon,
            &environment_id,
            generation,
            name,
        )
        .await;
        let bot_id = created["id"].as_str().unwrap().to_owned();
        assert_eq!(created["version"], 1);
        Self {
            server,
            daemon,
            client,
            cookie,
            csrf,
            environment_id,
            generation,
            bot_id,
            fixture,
        }
    }
}

fn storage_error_counts(server: &TestServer) -> Vec<usize> {
    const MESSAGES: [&str; 11] = [
        "bot listing failed",
        "bot session owner lookup failed",
        "bot session listing failed",
        "bot lookup failed",
        "bot creation failed",
        "bot lifecycle operation failed",
        "invalid bot session snapshot",
        "chat session lookup failed",
        "chat session listing failed",
        "chat request lookup failed",
        "chat event ownership lookup failed",
    ];
    let logs = server.logs();
    MESSAGES
        .iter()
        .map(|message| logs.matches(message).count())
        .collect()
}

#[tokio::test]
async fn bot_lookup_errors_stay_on_one_line() {
    let fixture = Fixture::new();
    let server = fixture.start_with(None, vec![("RUST_LOG".to_owned(), "info".to_owned())]);
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    execute_sql(&fixture.db, "ALTER TABLE bots RENAME TO bots_offline");

    let (encoded, escaped) = control_bot_path("owner-");
    let before = log_offset(&server);
    let count_before = log_message_count(&server, "bot session owner lookup failed");
    let response = client
        .get(server.url(&format!("/api/bots/{encoded}/sessions")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"internal_error"})
    );
    let logs =
        wait_for_log_message_count(&server, "bot session owner lookup failed", count_before + 1)
            .await;
    let delta = &logs[before..];
    assert_log_line_contains(
        delta,
        &[
            "ERROR",
            "bot session owner lookup failed",
            "account_id=1",
            &format!("bot_id={escaped}"),
        ],
    );

    let (encoded, escaped) = control_bot_path("get-");
    let before = log_offset(&server);
    let count_before = log_message_count(&server, "bot lookup failed");
    let response = client
        .get(server.url(&format!("/api/bots/{encoded}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"internal_error"})
    );
    let logs = wait_for_log_message_count(&server, "bot lookup failed", count_before + 1).await;
    let delta = &logs[before..];
    assert_log_line_contains(
        delta,
        &[
            "ERROR",
            "bot lookup failed",
            "account_id=1",
            &format!("bot_id={escaped}"),
        ],
    );

    let (encoded, escaped) = control_bot_path("patch-");
    let before = log_offset(&server);
    let count_before = log_message_count(&server, "bot lookup failed");
    let response = json_response(
        &server,
        &client,
        Caller::browser(&server, &cookie, &csrf),
        Method::PATCH,
        &format!("/api/bots/{encoded}"),
        edit_body("env-placeholder", 1, 1, "valid-name", "valid prompt"),
    )
    .await;
    assert_eq!(response.status(), 500);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"internal_error"})
    );
    let logs = wait_for_log_message_count(&server, "bot lookup failed", count_before + 1).await;
    let delta = &logs[before..];
    assert_log_line_contains(
        delta,
        &[
            "ERROR",
            "bot lookup failed",
            "account_id=1",
            &format!("bot_id={escaped}"),
        ],
    );
    assert!(
        server.stdout.lock().unwrap().is_empty(),
        "stdout mixed into logs"
    );
}

#[tokio::test]
async fn bot_list_and_lifecycle_errors_keep_context() {
    {
        let scenario = BotScenario::start("list-target").await;
        execute_sql(
            &scenario.fixture.db,
            "ALTER TABLE chat_sessions RENAME TO chat_sessions_offline",
        );
        let before = log_offset(&scenario.server);
        let count_before = log_message_count(&scenario.server, "bot session listing failed");
        let response = scenario
            .client
            .get(
                scenario
                    .server
                    .url(&format!("/api/bots/{}/sessions", scenario.bot_id)),
            )
            .header("Cookie", &scenario.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 500);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"internal_error"})
        );
        let logs = wait_for_log_message_count(
            &scenario.server,
            "bot session listing failed",
            count_before + 1,
        )
        .await;
        let delta = &logs[before..];
        assert_log_line_contains(
            delta,
            &[
                "ERROR",
                "bot session listing failed",
                "account_id=1",
                &format!("bot_id={}", scenario.bot_id),
            ],
        );
        assert!(scenario.server.stdout.lock().unwrap().is_empty());
    }

    {
        let mut scenario = BotScenario::start("update-target").await;
        let stored_before = stored_bot(&scenario.fixture.db, &scenario.bot_id);
        let before = log_offset(&scenario.server);
        let count_before = log_message_count(&scenario.server, "bot lifecycle operation failed");
        let pending = spawn_json(
            &scenario.server,
            &scenario.client,
            Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
            Method::PATCH,
            format!("/api/bots/{}", scenario.bot_id),
            edit_body(
                &scenario.environment_id,
                scenario.generation,
                1,
                "update-target",
                "updated prompt",
            ),
        );
        let target = next_target(&mut scenario.daemon).await;
        assert_eq!(target["action"], "check_directory");
        execute_sql(
            &scenario.fixture.db,
            "CREATE TRIGGER fail_bot_update BEFORE UPDATE ON bots BEGIN SELECT RAISE(ABORT, 'injected update failure'); END;",
        );
        answer_target_ok(
            &mut scenario.daemon,
            &target,
            &scenario.environment_id,
            default_models(),
        )
        .await;
        let response = pending.await.unwrap();
        assert_eq!(response.status(), 500);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"internal_error"})
        );
        let logs = wait_for_log_message_count(
            &scenario.server,
            "bot lifecycle operation failed",
            count_before + 1,
        )
        .await;
        let delta = &logs[before..];
        assert_log_line_contains(
            delta,
            &[
                "ERROR",
                "bot lifecycle operation failed",
                "account_id=1",
                &format!("bot_id={}", scenario.bot_id),
                "error_kind=\"sqlite\"",
            ],
        );
        assert_eq!(
            stored_bot(&scenario.fixture.db, &scenario.bot_id),
            stored_before
        );
        assert!(scenario.server.stdout.lock().unwrap().is_empty());
    }

    {
        let scenario = BotScenario::start("disable-target").await;
        let stored_before = stored_bot(&scenario.fixture.db, &scenario.bot_id);
        execute_sql(
            &scenario.fixture.db,
            "CREATE TRIGGER fail_bot_disable BEFORE UPDATE ON bots WHEN NEW.status = 'disabled' BEGIN SELECT RAISE(ABORT, 'injected disable failure'); END;",
        );
        let before = log_offset(&scenario.server);
        let count_before = log_message_count(&scenario.server, "bot lifecycle operation failed");
        let response = json_response(
            &scenario.server,
            &scenario.client,
            Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
            Method::POST,
            &format!("/api/bots/{}/disable", scenario.bot_id),
            json!({"expected_version": 1}),
        )
        .await;
        assert_eq!(response.status(), 500);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"internal_error"})
        );
        let logs = wait_for_log_message_count(
            &scenario.server,
            "bot lifecycle operation failed",
            count_before + 1,
        )
        .await;
        let delta = &logs[before..];
        assert_log_line_contains(
            delta,
            &[
                "ERROR",
                "bot lifecycle operation failed",
                "account_id=1",
                &format!("bot_id={}", scenario.bot_id),
                "error_kind=\"sqlite\"",
            ],
        );
        assert_eq!(
            stored_bot(&scenario.fixture.db, &scenario.bot_id),
            stored_before
        );
        assert!(scenario.server.stdout.lock().unwrap().is_empty());
    }

    {
        let scenario = BotScenario::start("enable-target").await;
        let disabled = json_response(
            &scenario.server,
            &scenario.client,
            Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
            Method::POST,
            &format!("/api/bots/{}/disable", scenario.bot_id),
            json!({"expected_version": 1}),
        )
        .await;
        assert_eq!(disabled.status(), 200);
        let stored_before = stored_bot(&scenario.fixture.db, &scenario.bot_id);
        assert_eq!(stored_before.status, "disabled");
        assert_eq!(stored_before.version, 2);
        execute_sql(
            &scenario.fixture.db,
            "CREATE TRIGGER fail_bot_enable BEFORE UPDATE ON bots WHEN NEW.status = 'enabled' BEGIN SELECT RAISE(ABORT, 'injected enable failure'); END;",
        );
        let before = log_offset(&scenario.server);
        let count_before = log_message_count(&scenario.server, "bot lifecycle operation failed");
        let response = json_response(
            &scenario.server,
            &scenario.client,
            Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
            Method::POST,
            &format!("/api/bots/{}/enable", scenario.bot_id),
            json!({"expected_version": 2}),
        )
        .await;
        assert_eq!(response.status(), 500);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"internal_error"})
        );
        let logs = wait_for_log_message_count(
            &scenario.server,
            "bot lifecycle operation failed",
            count_before + 1,
        )
        .await;
        let delta = &logs[before..];
        assert_log_line_contains(
            delta,
            &[
                "ERROR",
                "bot lifecycle operation failed",
                "account_id=1",
                &format!("bot_id={}", scenario.bot_id),
                "error_kind=\"sqlite\"",
            ],
        );
        assert_eq!(
            stored_bot(&scenario.fixture.db, &scenario.bot_id),
            stored_before
        );
        assert!(scenario.server.stdout.lock().unwrap().is_empty());
    }

    {
        let scenario = BotScenario::start("delete-target").await;
        let stored_before = stored_bot(&scenario.fixture.db, &scenario.bot_id);
        execute_sql(
            &scenario.fixture.db,
            "CREATE TRIGGER fail_bot_delete BEFORE UPDATE ON bots WHEN NEW.status = 'deleted' BEGIN SELECT RAISE(ABORT, 'injected delete failure'); END;",
        );
        let before = log_offset(&scenario.server);
        let count_before = log_message_count(&scenario.server, "bot lifecycle operation failed");
        let response = json_response(
            &scenario.server,
            &scenario.client,
            Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
            Method::DELETE,
            &format!("/api/bots/{}", scenario.bot_id),
            json!({"expected_version": 1}),
        )
        .await;
        assert_eq!(response.status(), 500);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"internal_error"})
        );
        let logs = wait_for_log_message_count(
            &scenario.server,
            "bot lifecycle operation failed",
            count_before + 1,
        )
        .await;
        let delta = &logs[before..];
        assert_log_line_contains(
            delta,
            &[
                "ERROR",
                "bot lifecycle operation failed",
                "account_id=1",
                &format!("bot_id={}", scenario.bot_id),
                "error_kind=\"sqlite\"",
            ],
        );
        assert_eq!(
            stored_bot(&scenario.fixture.db, &scenario.bot_id),
            stored_before
        );
        assert!(scenario.server.stdout.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn rejected_inputs_are_not_echoed() {
    const QUERY_SENTINEL: &str = "SENTINEL_QUERY_NON_SECRET_151";
    const HEADER_SENTINEL: &str = "SENTINEL_HEADER_NON_SECRET_151";
    const NAME_SENTINEL: &str = "SENTINEL_NAME_NON_SECRET_151";
    const PROMPT_SENTINEL: &str = "SENTINEL_PROMPT_NON_SECRET_151";
    const ERROR_SENTINEL: &str = "SENTINEL_UPSTREAM_ERROR_NON_SECRET_151";
    const SESSION_SENTINEL: &str = "SENTINEL_SESSION_NON_SECRET_151";
    const INTERACTION_SENTINEL: &str = "SENTINEL_INTERACTION_NON_SECRET_151";
    const REQUEST_ID_SENTINEL: &str = "SENTINEL REQUEST ID";
    const INSTANCE_ID_SENTINEL: &str = "SENTINEL INSTANCE ID";

    let mut scenario = BotScenario::start("normal-bot").await;
    let edited = edit_ok(
        &scenario.server,
        &scenario.client,
        &scenario.cookie,
        &scenario.csrf,
        &mut scenario.daemon,
        &scenario.environment_id,
        &scenario.bot_id,
        edit_body(
            &scenario.environment_id,
            scenario.generation,
            1,
            "normal-bot",
            "normal prompt v2",
        ),
    )
    .await;
    assert_eq!(edited["version"], 2);
    let disabled = json_response(
        &scenario.server,
        &scenario.client,
        Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
        Method::POST,
        &format!("/api/bots/{}/disable", scenario.bot_id),
        json!({"expected_version": 2}),
    )
    .await;
    assert_eq!(disabled.status(), 200);
    let enabled = json_response(
        &scenario.server,
        &scenario.client,
        Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
        Method::POST,
        &format!("/api/bots/{}/enable", scenario.bot_id),
        json!({"expected_version": 3}),
    )
    .await;
    assert_eq!(enabled.status(), 200);
    let (accepted, submit) = submit_bot_new(
        &scenario.server,
        &scenario.client,
        &scenario.cookie,
        &scenario.csrf,
        &mut scenario.daemon,
        &scenario.environment_id,
        &scenario.bot_id,
        "req_sentinel_negative_001",
        "normal accepted turn",
    )
    .await;
    assert_eq!(accepted["request"]["state"], "accepted");
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    let baseline_counts = storage_error_counts(&scenario.server);

    let unknown_bot = format!("bot_missing_{NAME_SENTINEL}");
    let query_url = scenario
        .server
        .url(&format!("/api/bots/{unknown_bot}?probe={QUERY_SENTINEL}"));
    let response = scenario
        .client
        .get(&query_url)
        .header("Cookie", &scenario.cookie)
        .header("X-Sentinel-Check", HEADER_SENTINEL)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"not_found"})
    );

    let response = json_response(
        &scenario.server,
        &scenario.client,
        Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
        Method::PATCH,
        &format!("/api/bots/{unknown_bot}?probe={QUERY_SENTINEL}"),
        json!({
            "expected_version": 1,
            "name": NAME_SENTINEL,
            "environment_id": scenario.environment_id,
            "instance_id": "opencode-work",
            "directory": "/work",
            "connection_generation": scenario.generation,
            "model": {"provider_id":"litellm","id":"glm--glm-5.4","variant":"low"},
            "prompt": PROMPT_SENTINEL
        }),
    )
    .await;
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"not_found"})
    );

    execute_sql(
        &scenario.fixture.db,
        "INSERT INTO accounts (username, password_hash, created_at) VALUES ('bob', 'placeholder-hash', 1)",
    );
    {
        let hash = clowder_server::auth::hash_password("bob password").unwrap();
        let conn = Connection::open(&scenario.fixture.db).unwrap();
        conn.execute(
            "UPDATE accounts SET password_hash = ?1 WHERE username = 'bob'",
            [hash],
        )
        .unwrap();
    }
    let (bob_cookie, bob_csrf, _) =
        login_ok(&scenario.server, &scenario.client, "bob", "bob password").await;
    let response = scenario
        .client
        .get(scenario.server.url(&format!(
            "/api/bots/{}?probe={QUERY_SENTINEL}",
            scenario.bot_id
        )))
        .header("Cookie", &bob_cookie)
        .header("X-Sentinel-Check", HEADER_SENTINEL)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"not_found"})
    );
    let response = json_response(
        &scenario.server,
        &scenario.client,
        Caller::browser(&scenario.server, &bob_cookie, &bob_csrf),
        Method::PATCH,
        &format!("/api/bots/{}", scenario.bot_id),
        edit_body(
            &scenario.environment_id,
            scenario.generation,
            4,
            "hijack-name",
            PROMPT_SENTINEL,
        ),
    )
    .await;
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"not_found"})
    );

    let response = json_response(
        &scenario.server,
        &scenario.client,
        Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
        Method::PATCH,
        &format!("/api/bots/{}?probe={QUERY_SENTINEL}", scenario.bot_id),
        edit_body(
            &scenario.environment_id,
            scenario.generation,
            1,
            "normal-bot",
            PROMPT_SENTINEL,
        ),
    )
    .await;
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"bot_version_conflict"})
    );

    let response = scenario
        .client
        .get(scenario.server.url(&format!(
            "/api/bots/{}?probe={QUERY_SENTINEL}",
            scenario.bot_id
        )))
        .header("X-Sentinel-Check", HEADER_SENTINEL)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"unauthenticated"})
    );

    let malformed = scenario
        .client
        .post(scenario.server.url("/api/bots"))
        .header("Cookie", &scenario.cookie)
        .header("X-CSRF-Token", &scenario.csrf)
        .header("Origin", scenario.server.origin())
        .header("Content-Type", "application/json")
        .header("X-Sentinel-Check", HEADER_SENTINEL)
        .body(format!(
            "{{\"name\":\"{NAME_SENTINEL}\",\"prompt\":\"{PROMPT_SENTINEL}\""
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 400);
    assert_eq!(
        malformed.json::<Value>().await.unwrap(),
        json!({"error":"invalid_bot"})
    );

    let response = json_response(
        &scenario.server,
        &scenario.client,
        Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
        Method::POST,
        "/api/sessions",
        json!({
            "request_id": REQUEST_ID_SENTINEL,
            "environment_id": scenario.environment_id,
            "instance_id": "opencode-work",
            "directory": "/work",
            "canonical_directory": "/work",
            "connection_generation": scenario.generation,
            "model": {"provider_id":"litellm","id":"glm--glm-5.4","variant":"low"},
            "text": "invalid request id"
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"invalid_request","state":"failed"})
    );

    let response = json_response(
        &scenario.server,
        &scenario.client,
        Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
        Method::POST,
        "/api/sessions",
        json!({
            "request_id": "req_valid_instance_bad_001",
            "environment_id": scenario.environment_id,
            "instance_id": INSTANCE_ID_SENTINEL,
            "directory": "/work",
            "canonical_directory": "/work",
            "connection_generation": scenario.generation,
            "model": {"provider_id":"litellm","id":"glm--glm-5.4","variant":"low"},
            "text": "invalid instance id"
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"invalid_target","state":"failed"})
    );

    let response = scenario
        .client
        .get(scenario.server.url(&format!(
            "/api/sessions/{SESSION_SENTINEL}?probe={QUERY_SENTINEL}"
        )))
        .header("Cookie", &scenario.cookie)
        .header("X-Sentinel-Check", HEADER_SENTINEL)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"not_found"})
    );

    let response = json_response(
        &scenario.server,
        &scenario.client,
        Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
        Method::POST,
        &format!("/api/sessions/{session_id}/interactions/{INTERACTION_SENTINEL}/reply"),
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"not_found"})
    );

    let before = log_offset(&scenario.server);
    let pending = spawn_json(
        &scenario.server,
        &scenario.client,
        Caller::browser(&scenario.server, &scenario.cookie, &scenario.csrf),
        Method::POST,
        "/api/bots".to_owned(),
        json!({
            "name": "upstream-error-bot",
            "environment_id": scenario.environment_id,
            "instance_id": "opencode-work",
            "directory": "/work",
            "connection_generation": scenario.generation,
            "model": {"provider_id":"litellm","id":"glm--glm-5.4","variant":"low"},
            "prompt": PROMPT_SENTINEL
        }),
    );
    let target = next_target(&mut scenario.daemon).await;
    answer_target_error(
        &mut scenario.daemon,
        &target,
        &scenario.environment_id,
        ERROR_SENTINEL,
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 502);
    let body = response.text().await.unwrap();
    assert!(
        !body.contains(ERROR_SENTINEL),
        "upstream error echoed in response: {body}"
    );
    assert_eq!(body, "{\"error\":\"query_failed\"}");

    let login_count = log_message_count(&scenario.server, "login succeeded");
    let (_, _, _) = login_ok(
        &scenario.server,
        &scenario.client,
        &scenario.fixture.username,
        &scenario.fixture.password,
    )
    .await;
    let logs =
        wait_for_log_message_count(&scenario.server, "login succeeded", login_count + 1).await;
    let delta = &logs[before..];
    assert!(
        !delta.contains(ERROR_SENTINEL),
        "upstream error leaked into lifecycle delta: {delta:?}"
    );
    assert_eq!(storage_error_counts(&scenario.server), baseline_counts);
    let logs = scenario.server.logs();
    for sentinel in [
        QUERY_SENTINEL,
        HEADER_SENTINEL,
        NAME_SENTINEL,
        PROMPT_SENTINEL,
        ERROR_SENTINEL,
        SESSION_SENTINEL,
        INTERACTION_SENTINEL,
        REQUEST_ID_SENTINEL,
        INSTANCE_ID_SENTINEL,
    ] {
        assert!(
            !logs.contains(sentinel),
            "rejected input sentinel {sentinel} leaked into logs: {logs}"
        );
    }
    assert!(scenario.server.stdout.lock().unwrap().is_empty());
}

#[test]
fn store_lifecycle_owner_scope_version_cas_and_soft_delete_name_reservation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let (store, _) = Store::open_for_init(&path).unwrap();
    store.create_initial_account("alice", "hash", 1).unwrap();
    {
        let conn = Connection::open(&path).unwrap();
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
                 status, environment_id, consumed_at)
             VALUES
                ('pair-a', X'11', 1, 1, 100, 'consumed', 'env', 1),
                ('pair-b', X'12', 2, 1, 100, 'consumed', 'env_b', 1);",
        )
        .unwrap();
    }
    let new_bot =
        |id: &'static str, account_id: i64, name: &'static str, env: &'static str| NewBot {
            id,
            account_id,
            name,
            environment_id: env,
            instance_id: "opencode-work",
            directory: "/work",
            canonical_directory: "/work",
            connection_generation: 1,
            provider_id: "litellm",
            model_id: "glm--glm-5.4",
            variant: "low",
            prompt: "",
            authorization: None,
            now: 1,
        };
    let alice = store.create_bot(new_bot("bot_a", 1, "ops", "env")).unwrap();
    let bob = store
        .create_bot(new_bot("bot_b", 2, "ops", "env_b"))
        .unwrap();
    assert_eq!(alice.version, 1);
    assert_eq!(bob.version, 1);

    let cross = store.update_bot(UpdateBot {
        id: &alice.id,
        account_id: 2,
        expected_version: 1,
        name: "hijack",
        environment_id: "env_b",
        instance_id: "opencode-work",
        directory: "/work",
        canonical_directory: "/work",
        connection_generation: 1,
        provider_id: "litellm",
        model_id: "other-model",
        variant: "default",
        prompt: "hijack",
        authorization: None,
        now: 10,
    });
    assert!(matches!(cross, Err(StoreError::BotNotFound)));

    let stale = store.update_bot(UpdateBot {
        id: &alice.id,
        account_id: 1,
        expected_version: 99,
        name: "stale",
        environment_id: "env",
        instance_id: "opencode-work",
        directory: "/work",
        canonical_directory: "/work",
        connection_generation: 1,
        provider_id: "litellm",
        model_id: "glm--glm-5.4",
        variant: "low",
        prompt: "stale",
        authorization: None,
        now: 10,
    });
    assert!(matches!(stale, Err(StoreError::BotVersionConflict)));
    assert_eq!(
        store
            .find_bot_for_account(&alice.id, 1)
            .unwrap()
            .unwrap()
            .version,
        1
    );

    let updated = store
        .update_bot(UpdateBot {
            id: &alice.id,
            account_id: 1,
            expected_version: 1,
            name: "ops-renamed",
            environment_id: "env",
            instance_id: "opencode-work",
            directory: "/new-work",
            canonical_directory: "/new-work",
            connection_generation: 1,
            provider_id: "litellm",
            model_id: "other-model",
            variant: "default",
            prompt: "v2",
            authorization: None,
            now: 11,
        })
        .unwrap();
    assert_eq!(updated.version, 2);
    assert_eq!(updated.name, "ops-renamed");
    assert_eq!(updated.prompt, "v2");
    assert_eq!(updated.directory, "/new-work");

    let cross_status = store.set_bot_status(
        BotLifecycle {
            id: &alice.id,
            account_id: 2,
            expected_version: 2,
            authorization: None,
            now: 12,
        },
        false,
    );
    assert!(matches!(cross_status, Err(StoreError::BotNotFound)));
    let stale_status = store.set_bot_status(
        BotLifecycle {
            id: &alice.id,
            account_id: 1,
            expected_version: 1,
            authorization: None,
            now: 12,
        },
        false,
    );
    assert!(matches!(stale_status, Err(StoreError::BotVersionConflict)));
    let disabled = store
        .set_bot_status(
            BotLifecycle {
                id: &alice.id,
                account_id: 1,
                expected_version: 2,
                authorization: None,
                now: 12,
            },
            false,
        )
        .unwrap();
    assert_eq!(disabled.status, "disabled");
    assert_eq!(disabled.version, 3);
    let repeated_disable = store
        .set_bot_status(
            BotLifecycle {
                id: &alice.id,
                account_id: 1,
                expected_version: 3,
                authorization: None,
                now: 13,
            },
            false,
        )
        .unwrap();
    assert_eq!(repeated_disable.status, "disabled");
    assert_eq!(repeated_disable.version, 3);
    let edit_disabled = store
        .update_bot(UpdateBot {
            id: &alice.id,
            account_id: 1,
            expected_version: 3,
            name: "ops-renamed",
            environment_id: "env",
            instance_id: "opencode-work",
            directory: "/disabled-work",
            canonical_directory: "/disabled-work",
            connection_generation: 1,
            provider_id: "litellm",
            model_id: "other-model",
            variant: "default",
            prompt: "disabled edit",
            authorization: None,
            now: 14,
        })
        .unwrap();
    assert_eq!(edit_disabled.status, "disabled");
    assert_eq!(edit_disabled.version, 4);
    assert_eq!(edit_disabled.directory, "/disabled-work");
    assert_eq!(edit_disabled.prompt, "disabled edit");
    let stale_disabled_edit = store.update_bot(UpdateBot {
        id: &alice.id,
        account_id: 1,
        expected_version: 3,
        name: "ops-renamed",
        environment_id: "env",
        instance_id: "opencode-work",
        directory: "/stale-disabled-work",
        canonical_directory: "/stale-disabled-work",
        connection_generation: 1,
        provider_id: "litellm",
        model_id: "other-model",
        variant: "default",
        prompt: "stale disabled edit",
        authorization: None,
        now: 15,
    });
    assert!(matches!(
        stale_disabled_edit,
        Err(StoreError::BotVersionConflict)
    ));
    let enabled = store
        .set_bot_status(
            BotLifecycle {
                id: &alice.id,
                account_id: 1,
                expected_version: 4,
                authorization: None,
                now: 15,
            },
            true,
        )
        .unwrap();
    assert_eq!(enabled.status, "enabled");
    assert_eq!(enabled.version, 5);

    let stale_delete = store.soft_delete_bot(BotLifecycle {
        id: &alice.id,
        account_id: 1,
        expected_version: 4,
        authorization: None,
        now: 16,
    });
    assert!(matches!(stale_delete, Err(StoreError::BotVersionConflict)));
    let deleted = store
        .soft_delete_bot(BotLifecycle {
            id: &alice.id,
            account_id: 1,
            expected_version: 5,
            authorization: None,
            now: 16,
        })
        .unwrap();
    assert_eq!(deleted.status, "deleted");
    assert_eq!(deleted.deleted_at, Some(16));
    assert_eq!(deleted.version, 6);
    let still_present = store.find_bot_for_account(&alice.id, 1).unwrap().unwrap();
    assert_eq!(still_present.status, "deleted");
    assert!(store.find_bot_for_account(&alice.id, 2).unwrap().is_none());

    for result in [
        store.soft_delete_bot(BotLifecycle {
            id: &alice.id,
            account_id: 1,
            expected_version: 6,
            authorization: None,
            now: 17,
        }),
        store.set_bot_status(
            BotLifecycle {
                id: &alice.id,
                account_id: 1,
                expected_version: 6,
                authorization: None,
                now: 17,
            },
            true,
        ),
        store.set_bot_status(
            BotLifecycle {
                id: &alice.id,
                account_id: 1,
                expected_version: 6,
                authorization: None,
                now: 17,
            },
            false,
        ),
        store.update_bot(UpdateBot {
            id: &alice.id,
            account_id: 1,
            expected_version: 6,
            name: "resurrected",
            environment_id: "env",
            instance_id: "opencode-work",
            directory: "/disabled-work",
            canonical_directory: "/disabled-work",
            connection_generation: 1,
            provider_id: "litellm",
            model_id: "other-model",
            variant: "default",
            prompt: "deleted",
            authorization: None,
            now: 17,
        }),
    ] {
        assert!(matches!(result, Err(StoreError::BotDeleted)));
    }
    assert!(matches!(
        store.create_bot(new_bot("bot_a2", 1, "ops-renamed", "env")),
        Err(StoreError::BotNameTaken)
    ));
    assert_eq!(
        store
            .find_bot_for_account(&alice.id, 1)
            .unwrap()
            .unwrap()
            .version,
        6
    );
    let fresh = store
        .create_bot(new_bot("bot_a3", 1, "fresh", "env"))
        .unwrap();
    assert_ne!(fresh.id, alice.id);
    assert_eq!(store.list_bots_for_account(1).unwrap().len(), 2);
    let rename_to_deleted = store.update_bot(UpdateBot {
        id: &fresh.id,
        account_id: 1,
        expected_version: 1,
        name: "ops-renamed",
        environment_id: "env",
        instance_id: "opencode-work",
        directory: "/work",
        canonical_directory: "/work",
        connection_generation: 1,
        provider_id: "litellm",
        model_id: "glm--glm-5.4",
        variant: "low",
        prompt: "",
        authorization: None,
        now: 20,
    });
    assert!(matches!(rename_to_deleted, Err(StoreError::BotNameTaken)));
    assert_eq!(
        store
            .find_bot_for_account(&fresh.id, 1)
            .unwrap()
            .unwrap()
            .name,
        "fresh"
    );
    let bob_rename = store
        .update_bot(UpdateBot {
            id: &bob.id,
            account_id: 2,
            expected_version: 1,
            name: "ops-renamed",
            environment_id: "env_b",
            instance_id: "opencode-work",
            directory: "/work",
            canonical_directory: "/work",
            connection_generation: 1,
            provider_id: "litellm",
            model_id: "glm--glm-5.4",
            variant: "low",
            prompt: "",
            authorization: None,
            now: 20,
        })
        .unwrap();
    assert_eq!(bob_rename.name, "ops-renamed");
    assert_eq!(bob_rename.version, 2);
    assert_eq!(
        store
            .find_bot_for_account(&alice.id, 1)
            .unwrap()
            .unwrap()
            .version,
        6
    );
}

#[tokio::test]
async fn bot_memory_changes_require_fresh_proof_and_preserve_session_choice() {
    let mut s = BotScenario::start("memory").await;
    let path = format!("/api/bots/{}/memory", s.bot_id);
    let request = |path: &str, body| {
        spawn_json(
            &s.server,
            &s.client,
            Caller::browser(&s.server, &s.cookie, &s.csrf),
            Method::POST,
            path.to_owned(),
            body,
        )
    };
    let choice = |version, mode: &str| json!({"expected_version":version,"connection_generation":s.generation,"mode":mode});
    let check = request(
        &format!("{path}/check"),
        json!({"expected_version":1,"connection_generation":s.generation}),
    );
    let target = next_target(&mut s.daemon).await;
    answer_target_with_memory(
        &mut s.daemon,
        &target,
        &s.environment_id,
        default_models(),
        None,
    )
    .await;
    assert_eq!(check.await.unwrap().status(), 422);
    let racing = request(&path, choice(1, "off"));
    let delayed = next_target(&mut s.daemon).await;
    let pending = request(&path, choice(1, "native"));
    let target = next_target(&mut s.daemon).await;
    answer_target_ok(&mut s.daemon, &target, &s.environment_id, default_models()).await;
    let saved = pending.await.unwrap();
    assert_eq!(saved.status(), 200);
    let value: Value = saved.json().await.unwrap();
    assert_eq!(value["bot"]["memory_mode"], "native");
    assert_eq!(value["bot"]["version"], 2);
    answer_target_ok(&mut s.daemon, &delayed, &s.environment_id, default_models()).await;
    assert_eq!(racing.await.unwrap().status(), 409);

    let stale = request(
        "/api/sessions",
        json!({"request_id":"req_memory_expired_01","bot_id":s.bot_id,"choice":"new_session","text":"hello"}),
    );
    let target = next_target(&mut s.daemon).await;
    answer_target_with_memory(
        &mut s.daemon,
        &target,
        &s.environment_id,
        default_models(),
        Some("b".repeat(64)),
    )
    .await;
    let denied = stale.await.unwrap();
    assert_eq!(denied.status(), 422);
    assert_eq!(
        denied.json::<Value>().await.unwrap()["error"],
        "capability_unsupported"
    );

    let (first, submit) = submit_bot_new(
        &s.server,
        &s.client,
        &s.cookie,
        &s.csrf,
        &mut s.daemon,
        &s.environment_id,
        &s.bot_id,
        "req_memory_first_001",
        "remember",
    )
    .await;
    assert_eq!(submit["bot_memory"]["mode"], "native");
    assert_eq!(submit["bot_memory"]["proof"], "a".repeat(64));
    let snapshot = &first["session"]["bot_snapshot"];
    assert_eq!(snapshot["memory_mode"], "native");
    assert!(snapshot.get("memory").is_none());

    let pending = request(&path, choice(2, "off"));
    let target = next_target(&mut s.daemon).await;
    answer_target_ok(&mut s.daemon, &target, &s.environment_id, default_models()).await;
    assert_eq!(pending.await.unwrap().status(), 200);
    let old = submit_session_only(
        &s.server,
        &s.client,
        &s.cookie,
        &s.csrf,
        &mut s.daemon,
        &s.environment_id,
        submit["session_id"].as_str().unwrap(),
        "req_memory_old_0001",
        "still here",
    )
    .await;
    assert_eq!(old["session"]["bot_snapshot"], *snapshot);
    let (_, off) = submit_bot_new(
        &s.server,
        &s.client,
        &s.cookie,
        &s.csrf,
        &mut s.daemon,
        &s.environment_id,
        &s.bot_id,
        "req_memory_after_001",
        "hello",
    )
    .await;
    assert_eq!(off["bot_memory"]["mode"], "off");
    assert_eq!(off["bot_memory"]["scope"], submit["bot_memory"]["scope"]);
}
